//! Unipile account lifecycle, sender capability/readiness reporting, webhook verification and
//! narrow typed outbound adapter for integration.
//!
//! Safety boundaries:
//! - Credentials stay server-side via `sender_accounts.credential_ref` (`env:<VAR>`).
//! - `sender_accounts.live_providers_disabled` remains intact until separate authorization.
//! - Outbound delivery is NOT wired to a live worker in this release.
//! - HTTP calls never execute inside a PostgreSQL transaction or advisory lock.

#[path = "unipile_http.rs"]
pub mod http;

use crate::Actor;
use anyhow::{Result, anyhow, bail, ensure};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool, Row};
use std::fmt;
use std::net::IpAddr;
use url::{Host, Url};
use uuid::Uuid;

#[allow(unused_imports)]
pub use http::{
    DeleteAccountOutcome, DsnPolicy, HostedAuthLinkRequest, HostedAuthLinkResponse,
    LinkedinInmailCredits, ProviderCallError, RateLimitInfo, RemoteAccount, RemoteChatDetail,
    SELF_SERVICE_ACCOUNT_SCOPE_ID_ENV, SELF_SERVICE_API_KEY_ENV, SELF_SERVICE_CREDENTIAL_REF,
    SELF_SERVICE_DSN_ENV, SelfServiceUnipileConfig, SendEmailPayload, StartChatPayload,
    UNIPILE_ALIAS_PREFIX, UnipileClient, UnipileConfig, WORKSPACE_ALLOWLIST_ENV,
    WorkspaceCredentialAllowlist, is_self_service_credential_ref, parse_credential_ref,
    parse_unipile_credential_alias, verify_custom_auth_header, verify_unipile_signature,
};

/// Server opt-in flag required at final production LinkedIn dispatch (exact value `"enabled"`).
pub const LINKEDIN_AUTHORIZED_ENV: &str = "COMET_LINKEDIN_AUTHORIZED";
/// Server opt-in flag required for LinkedIn InMail sends (exact value `"enabled"`).
/// InMail credits are never auto-spent or inferred solely from a message subject.
pub const LINKEDIN_INMAIL_ENV: &str = "COMET_LINKEDIN_INMAIL";

/// Custom email header carrying Comet's stable correlation ID for uncertain-send reconciliation.
pub const CORRELATION_HEADER: &str = "X-Comet-Correlation-Id";
/// Custom email header carrying Comet's newsletter topic on per-recipient small-batch editions.
pub const TOPIC_HEADER: &str = "X-Comet-Topic";
/// Explicit upper bound for per-recipient email newsletter editions over personal/workspace
/// mailboxes connected via Unipile. Larger broadcasts require a dedicated bulk ESP.
pub const MAX_UNIPILE_EMAIL_NEWSLETTER_BATCH: u32 = 50;

#[path = "unipile_import.rs"]
pub(crate) mod import;

/// Owner-only `/api/command` operations handled by this module outside `crm::run`'s DB transaction.
pub const OWNER_COMMANDS: [&str; 9] = [
    "unipile_account_import",
    "unipile_account_list",
    "unipile_account_get",
    "unipile_delivery_list",
    "unipile_connect_start",
    "unipile_connect_complete",
    "unipile_reconnect_start",
    "unipile_account_sync",
    "unipile_account_disconnect",
];

const RESERVED_EMAIL_HEADERS: [&str; 9] = [
    "from",
    "to",
    "cc",
    "bcc",
    "subject",
    "date",
    "message-id",
    "x-comet-correlation-id",
    "x-comet-topic",
];

const DEFAULT_CONNECT_TTL_MINUTES: i64 = 30;
const MIN_CONNECT_TTL_MINUTES: i64 = 5;
const MAX_CONNECT_TTL_MINUTES: i64 = 24 * 60;

/// Normalized lifecycle state of a connected Unipile account.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountStatus {
    Connecting,
    Ok,
    CredentialsRequired,
    Stopped,
    Restricted,
    Disconnected,
    Deleted,
}

impl AccountStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Ok => "ok",
            Self::CredentialsRequired => "credentials_required",
            Self::Stopped => "stopped",
            Self::Restricted => "restricted",
            Self::Disconnected => "disconnected",
            Self::Deleted => "deleted",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw {
            "connecting" => Ok(Self::Connecting),
            "ok" => Ok(Self::Ok),
            "credentials_required" => Ok(Self::CredentialsRequired),
            "stopped" => Ok(Self::Stopped),
            "restricted" => Ok(Self::Restricted),
            "disconnected" => Ok(Self::Disconnected),
            "deleted" => Ok(Self::Deleted),
            other => bail!("Unknown Unipile account status: {other}"),
        }
    }

    pub fn from_unipile_status(raw: &str) -> Self {
        match raw.trim().to_ascii_uppercase().as_str() {
            "OK"
            | "RECONNECTED"
            | "SYNC_SUCCESS"
            | "SYNC_DONE"
            | "RUNNING"
            | "ACCOUNT.ADD"
            | "ACCOUNT.RECONNECT"
            | "ACCOUNT.STATUS.RUNNING" => Self::Ok,
            "CREDENTIALS"
            | "INVALID_CREDENTIALS"
            | "CHECKPOINT"
            | "ACCOUNT.STATUS.DISCONNECTED" => Self::CredentialsRequired,
            "STOPPED"
            | "ERROR"
            | "ERRORED"
            | "DEGRADED"
            | "PARTIAL"
            | "CREATION_FAIL"
            | "ACCOUNT.STATUS.ERRORED"
            | "ACCOUNT.STATUS.DEGRADED"
            | "ACCOUNT.STATUS.PARTIAL" => Self::Stopped,
            "RESTRICTED" | "LOCKED" | "SUSPENDED" | "ACCOUNT.LOCKED" => Self::Restricted,
            "DELETED" | "ACCOUNT.REMOVE" => Self::Deleted,
            "DISCONNECTED" => {
                if crate::live::v2() {
                    Self::CredentialsRequired
                } else {
                    Self::Disconnected
                }
            }
            "CREATION_SUCCESS" | "CONNECTING" | "PENDING" | "" => Self::Connecting,
            _ => Self::Stopped,
        }
    }
}

/// Explicitly unsupported action and concrete reason surfaced to owners, agents and workers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsupportedCapability {
    pub action: String,
    pub reason: String,
}

/// Server-side credential provisioning state for a Unipile sender.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialProvisioningStatus {
    Missing,
    InvalidNamespace,
    NotAllowlisted,
    Allowlisted,
    SelfServiceDisabled,
    SelfServiceConfigured,
}

/// Evaluate whether `credential_ref` is either a dedicated `env:UNIPILE_*` alias explicitly
/// authorized for `workspace_id` in the server allowlist, or the reserved opt-in self-service
/// mailbox setup reference (`env:UNIPILE_SELF_SERVICE`). Fails closed when unconfigured.
pub fn evaluate_credential_status(
    workspace_id: Uuid,
    credential_ref: Option<&str>,
    allowlist: Option<&WorkspaceCredentialAllowlist>,
) -> CredentialProvisioningStatus {
    let Some(raw) = credential_ref.map(str::trim).filter(|s| !s.is_empty()) else {
        return CredentialProvisioningStatus::Missing;
    };
    if is_self_service_credential_ref(Some(raw)) {
        return if self_service_config_available() {
            CredentialProvisioningStatus::SelfServiceConfigured
        } else {
            CredentialProvisioningStatus::SelfServiceDisabled
        };
    }
    if parse_unipile_credential_alias(raw).is_err() {
        return CredentialProvisioningStatus::InvalidNamespace;
    }
    if allowlist.is_some_and(|a| a.is_allowed(workspace_id, raw)) {
        CredentialProvisioningStatus::Allowlisted
    } else {
        CredentialProvisioningStatus::NotAllowlisted
    }
}

/// Snapshot of a sender's active (or latest) `unipile_accounts` row used to compute readiness.
#[derive(Clone, Debug)]
pub struct AccountBindingSnapshot {
    pub status: String,
    pub provider_type: String,
    pub capabilities: Value,
    pub disconnected_at: Option<DateTime<Utc>>,
}

/// Computed capability and readiness profile for a Comet sender.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SenderReadiness {
    pub connection_status: String,
    pub account_ready: bool,
    pub ready_for_delivery: bool,
    pub credentials_configured: bool,
    pub blockers: Vec<String>,
    pub supported_actions: Vec<String>,
    pub unsupported_actions: Vec<UnsupportedCapability>,
    pub limits: Value,
}

/// Compute explicit capabilities, channel limits and readiness for any Comet sender.
/// Never includes secret values, environment variable names or raw `provider_account_id`.
pub fn compute_sender_readiness(
    channel: &str,
    provider: &str,
    sender_address: &str,
    enabled: bool,
    credential_status: CredentialProvisioningStatus,
    account: Option<&AccountBindingSnapshot>,
) -> SenderReadiness {
    let credentials_configured = match credential_status {
        CredentialProvisioningStatus::Allowlisted => true,
        CredentialProvisioningStatus::SelfServiceConfigured => channel == "email",
        _ => false,
    };
    if provider == "simulation" {
        let mut blockers = Vec::new();
        if !enabled {
            blockers.push("sender_disabled".into());
        }
        return SenderReadiness {
            connection_status: "simulation_only".into(),
            account_ready: false,
            ready_for_delivery: false,
            credentials_configured: false,
            blockers,
            supported_actions: if enabled {
                vec![format!("simulate_{channel}")]
            } else {
                vec![]
            },
            unsupported_actions: vec![UnsupportedCapability {
                action: "live_external_delivery".into(),
                reason: "Simulation sender records simulated outcomes in PostgreSQL only and never contacts an external provider.".into(),
            }],
            limits: json!({"mode": "simulation_only", "external_delivery": false}),
        };
    }

    let active_account = account.filter(|a| a.disconnected_at.is_none());
    let (connection_status, account_ready, status_blocker) = match active_account {
        None => match account {
            Some(prev) if prev.disconnected_at.is_some() => (
                "disconnected".to_owned(),
                false,
                Some("account_disconnected".to_owned()),
            ),
            _ => (
                "not_connected".to_owned(),
                false,
                Some("account_not_connected".to_owned()),
            ),
        },
        Some(acc) => match AccountStatus::parse(&acc.status).unwrap_or(AccountStatus::Stopped) {
            AccountStatus::Ok => ("connected".to_owned(), true, None),
            AccountStatus::Connecting => (
                "connecting".to_owned(),
                false,
                Some("account_connecting".to_owned()),
            ),
            AccountStatus::CredentialsRequired => (
                "reconnect_required".to_owned(),
                false,
                Some("account_credentials_required".to_owned()),
            ),
            AccountStatus::Stopped => (
                "reconnect_required".to_owned(),
                false,
                Some("account_stopped".to_owned()),
            ),
            AccountStatus::Restricted => (
                "reconnect_required".to_owned(),
                false,
                Some("account_restricted".to_owned()),
            ),
            AccountStatus::Disconnected | AccountStatus::Deleted => (
                "disconnected".to_owned(),
                false,
                Some("account_disconnected".to_owned()),
            ),
        },
    };

    let mut supported_actions = Vec::new();
    let mut unsupported_actions = Vec::new();
    let mut blockers = Vec::new();

    let live_enabled = crate::live::enabled();
    if !live_enabled {
        blockers.push("live_providers_disabled".into());
    } else if !enabled {
        blockers.push("sender_disabled".into());
    }
    match credential_status {
        CredentialProvisioningStatus::Allowlisted => {}
        CredentialProvisioningStatus::SelfServiceConfigured => {
            if channel != "email" {
                blockers.push("self_service_email_only".into());
            }
        }
        CredentialProvisioningStatus::SelfServiceDisabled => {
            blockers.push("self_service_mailbox_disabled".into());
        }
        CredentialProvisioningStatus::Missing => blockers.push("credential_ref_missing".into()),
        CredentialProvisioningStatus::InvalidNamespace => {
            blockers.push("credential_ref_not_unipile_alias".into());
        }
        CredentialProvisioningStatus::NotAllowlisted => {
            blockers.push("credential_ref_not_allowlisted".into());
        }
    }
    if let Some(b) = status_blocker {
        blockers.push(b);
    }

    let limits = match channel {
        "email" => {
            supported_actions.push("email_send".into());
            supported_actions.push("email_newsletter_recipient".into());
            unsupported_actions.push(UnsupportedCapability {
                action: "bulk_newsletter_broadcast".into(),
                reason: format!(
                    "Unipile connects personal/workspace mailboxes (Gmail, Outlook, IMAP), not bulk ESP infrastructure. Per-recipient email editions are capped at {} recipients per batch; use a dedicated ESP for mass newsletters.",
                    MAX_UNIPILE_EMAIL_NEWSLETTER_BATCH
                ),
            });
            unsupported_actions.push(UnsupportedCapability {
                action: "newsletter_list_and_unsubscribe_management".into(),
                reason: "Unipile does not provide mailing-list management, double opt-in workflows, RFC 8058 one-click unsubscribe endpoints, or dedicated sending-domain warmup.".into(),
            });
            let flavor = active_account
                .and_then(|a| a.capabilities["provider_flavor"].as_str())
                .unwrap_or("unverified");
            json!({
                "provider_flavor": flavor,
                "recommended_daily_gmail": {"min": 50, "max": 100, "warming_max": 50, "hard_ceiling_approx": 150},
                "recommended_daily_google_workspace": {"min": 100, "max": 150, "strong_reputation_ceiling_approx": 300},
                "email_newsletter_recipient_max_batch": MAX_UNIPILE_EMAIL_NEWSLETTER_BATCH,
                "concurrency_note": "Pace sends across working hours; Gmail and Outlook throttle concurrent mailbox API bursts."
            })
        }
        "linkedin" => {
            supported_actions.push("linkedin_message".into());
            let inmail_supported = active_account
                .and_then(|a| a.capabilities["inmail_supported"].as_bool())
                .unwrap_or(false);
            let li_authorized = linkedin_authorized();
            let inmail_server_authorized = linkedin_inmail_authorized();
            if live_enabled && !li_authorized {
                blockers.push("linkedin_delivery_not_authorized".into());
            }
            if inmail_supported && (!live_enabled || inmail_server_authorized) {
                supported_actions.push("linkedin_inmail".into());
            } else if inmail_supported {
                unsupported_actions.push(UnsupportedCapability {
                    action: "linkedin_inmail".into(),
                    reason: format!(
                        "LinkedIn InMail requires explicit server approval ({LINKEDIN_INMAIL_ENV}=enabled); credits are never auto-spent from a message subject."
                    ),
                });
            } else {
                unsupported_actions.push(UnsupportedCapability {
                    action: "linkedin_inmail".into(),
                    reason: "Connected LinkedIn account has not reported Premium, Sales Navigator, or Recruiter InMail capability.".into(),
                });
            }
            unsupported_actions.push(UnsupportedCapability {
                action: "linkedin_newsletter_publish".into(),
                reason: "Unipile provides no API endpoint for native LinkedIn Newsletters or long-form LinkedIn Articles; native LinkedIn Newsletters are restricted to LinkedIn's web Creator/Page UI.".into(),
            });
            unsupported_actions.push(UnsupportedCapability {
                action: "linkedin_bulk_message".into(),
                reason: "LinkedIn restricts automated bulk outreach and enforces conservative per-account daily limits.".into(),
            });
            unsupported_actions.push(UnsupportedCapability {
                action: "linkedin_cold_message_without_connection".into(),
                reason: "Direct LinkedIn messages require an existing connection or chat thread unless InMail is enabled and funded with LinkedIn credits.".into(),
            });
            json!({
                "pre_emptive_rate_limit_default_per_minute": 10,
                "recommended_daily_actions_max": 100,
                "inmail_supported": inmail_supported,
                "linkedin_authorized": li_authorized,
                "inmail_server_authorized": inmail_server_authorized,
                "native_linkedin_newsletter_supported": false,
                "pacing_note": "Spread requests with randomized delays across working hours; avoid fixed intervals."
            })
        }
        _ => {
            blockers.push("channel_unsupported".into());
            unsupported_actions.push(UnsupportedCapability {
                action: format!("{channel}_outbound_delivery"),
                reason: "integration scopes Unipile outbound delivery to authorized email and linkedin channels only; whatsapp and sms are not enabled on this adapter.".into(),
            });
            json!({"supported": false, "channel": channel})
        }
    };

    let mut identity_ok = true;
    if let Some(acc) = active_account {
        if acc.provider_type.trim().is_empty() || acc.provider_type.eq_ignore_ascii_case("unknown")
        {
            blockers.push("provider_type_unverified".into());
            identity_ok = false;
        } else if !account_type_matches_channel(channel, &acc.provider_type) {
            blockers.push("provider_type_channel_mismatch".into());
            identity_ok = false;
        }
        match inspect_verified_identity(channel, sender_address, &acc.capabilities) {
            VerifiedIdentityState::Verified => {}
            VerifiedIdentityState::Mismatch => {
                blockers.push("sender_identity_mismatch".into());
                identity_ok = false;
            }
            VerifiedIdentityState::Missing => {
                blockers.push("sender_identity_unverified".into());
                identity_ok = false;
            }
        }
        if channel == "email"
            && acc.capabilities["oauth_capabilities"]["evaluated"].as_bool() == Some(true)
            && acc.capabilities["oauth_capabilities"]["can_send_email"].as_bool() == Some(false)
        {
            blockers.push("oauth_send_scope_missing".into());
            identity_ok = false;
        }
    }

    let effective_account_ready = account_ready && !supported_actions.is_empty() && identity_ok;
    let linkedin_gate_ok = channel != "linkedin" || !live_enabled || linkedin_authorized();
    let ready_for_delivery = live_enabled
        && enabled
        && credentials_configured
        && effective_account_ready
        && linkedin_gate_ok;

    SenderReadiness {
        connection_status,
        account_ready: effective_account_ready,
        ready_for_delivery,
        credentials_configured,
        blockers,
        supported_actions,
        unsupported_actions,
        limits,
    }
}

/// Compute sender readiness including exact per-sender route authorization in
/// `COMET_UNIPILE_TEST_ROUTES` when runtime live delivery is enabled.
#[allow(clippy::too_many_arguments)]
pub fn compute_sender_readiness_for_sender(
    workspace_id: Uuid,
    sender_id: Uuid,
    channel: &str,
    provider: &str,
    sender_address: &str,
    enabled: bool,
    credential_status: CredentialProvisioningStatus,
    account: Option<&AccountBindingSnapshot>,
) -> SenderReadiness {
    let mut readiness = compute_sender_readiness(
        channel,
        provider,
        sender_address,
        enabled,
        credential_status,
        account,
    );
    if provider == "unipile"
        && crate::live::enabled()
        && !crate::live::sender_channel_allowed(workspace_id, sender_id, channel)
    {
        readiness
            .blockers
            .push("sender_route_not_authorized".into());
        readiness.ready_for_delivery = false;
    }
    readiness
}

/// Build the additive readiness/capability fields merged into each `sender_list` entry.
pub(crate) fn sender_readiness_json(
    (w, sender): (Uuid, Uuid),
    channel: &str,
    provider: &str,
    sender_address: &str,
    enabled: bool,
    cred_status: CredentialProvisioningStatus,
    account: Option<&AccountBindingSnapshot>,
) -> Value {
    let r = compute_sender_readiness_for_sender(
        w,
        sender,
        channel,
        provider,
        sender_address,
        enabled,
        cred_status,
        account,
    );
    json!({
        "connection_status": r.connection_status,
        "account_ready": r.account_ready,
        "ready_for_delivery": r.ready_for_delivery,
        "credentials_configured": r.credentials_configured,
        "blockers": r.blockers,
        "supported_actions": r.supported_actions,
        "unsupported_actions": r.unsupported_actions,
        "limits": r.limits,
    })
}

enum RemoteIdentityOutcome {
    Verified(String),
    Missing(anyhow::Error),
    Mismatch(anyhow::Error),
}

fn check_remote_account_identity(
    channel: &str,
    sender_address: &str,
    remote: &RemoteAccount,
) -> RemoteIdentityOutcome {
    match channel {
        "email" => {
            let expected = sender_address.trim().to_ascii_lowercase();
            if expected.is_empty() {
                return RemoteIdentityOutcome::Mismatch(anyhow!("Sender email address is empty"));
            }
            let candidates = [
                remote.connection_params["mail"]["username"].as_str(),
                remote.connection_params["mail"]["email"].as_str(),
                remote.connection_params["im"]["email"].as_str(),
                remote.connection_params["email"].as_str(),
                remote.connection_params["user_id"].as_str(),
                remote.connection_params["v2"]["user_id"].as_str(),
            ];
            let Some(verified) = candidates
                .into_iter()
                .flatten()
                .map(|s| s.trim().to_ascii_lowercase())
                .find(|s| is_valid_email_str(s))
            else {
                return RemoteIdentityOutcome::Missing(anyhow!(
                    "Unipile account did not report a verified mailbox email in connection_params"
                ));
            };
            if verified == expected {
                RemoteIdentityOutcome::Verified(verified)
            } else {
                RemoteIdentityOutcome::Mismatch(anyhow!(
                    "Verified Unipile mailbox identity does not match the intended sender address"
                ))
            }
        }
        "linkedin" => {
            let im = &remote.connection_params["im"];
            let verified_pid = im["id"]
                .as_str()
                .or_else(|| im["provider_id"].as_str())
                .or_else(|| remote.connection_params["user_id"].as_str())
                .or_else(|| remote.connection_params["v2"]["user_id"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let verified_public = im["publicIdentifier"]
                .as_str()
                .or_else(|| im["public_identifier"].as_str())
                .or_else(|| remote.connection_params["public_identifier"].as_str())
                .or_else(|| remote.connection_params["v2"]["public_identifier"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());

            if looks_like_linkedin_provider_id(sender_address) {
                let expected_pid = sender_address.trim();
                let Some(reported_pid) = verified_pid else {
                    return RemoteIdentityOutcome::Missing(anyhow!(
                        "Unipile LinkedIn account did not report a verified provider id in connection_params.im.id"
                    ));
                };
                if reported_pid == expected_pid {
                    RemoteIdentityOutcome::Verified(reported_pid.to_owned())
                } else {
                    RemoteIdentityOutcome::Mismatch(anyhow!(
                        "Verified Unipile LinkedIn provider id does not match the intended sender address"
                    ))
                }
            } else {
                let expected_slug =
                    extract_linkedin_public_identifier(sender_address).to_ascii_lowercase();
                if expected_slug.is_empty() {
                    return RemoteIdentityOutcome::Mismatch(anyhow!(
                        "Sender LinkedIn handle is empty"
                    ));
                }
                let Some(reported_slug) = verified_public
                    .map(|p| extract_linkedin_public_identifier(p).to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
                else {
                    return RemoteIdentityOutcome::Missing(anyhow!(
                        "Unipile LinkedIn account did not report a verified publicIdentifier in connection_params.im"
                    ));
                };
                if reported_slug == expected_slug {
                    RemoteIdentityOutcome::Verified(reported_slug)
                } else {
                    RemoteIdentityOutcome::Mismatch(anyhow!(
                        "Verified Unipile LinkedIn profile identity does not match the intended sender address"
                    ))
                }
            }
        }
        other => RemoteIdentityOutcome::Mismatch(anyhow!(
            "Identity verification is unsupported for channel '{other}'"
        )),
    }
}

/// Verify that a remote Unipile account's authoritative identity in `connection_params` matches
/// the intended Comet `sender_accounts.address`. Fails closed if identity evidence is absent or
/// disagrees with `sender_address`; never trusts unverified display `name`.
pub fn verify_remote_account_identity(
    channel: &str,
    sender_address: &str,
    remote: &RemoteAccount,
) -> Result<String> {
    match check_remote_account_identity(channel, sender_address, remote) {
        RemoteIdentityOutcome::Verified(v) => Ok(v),
        RemoteIdentityOutcome::Missing(e) | RemoteIdentityOutcome::Mismatch(e) => Err(e),
    }
}

enum ClientIdentityVerification {
    Verified(String),
    IdentityError(anyhow::Error),
    TemporaryProviderError(ProviderCallError),
}

/// Verify remote account identity, falling back to `GET /v2/{account_id}/users/me` ONLY in V2
/// mode for LinkedIn accounts whose `GET /v2/accounts/{id}` response omitted `connection_params`.
async fn verify_remote_account_identity_with_client(
    client: &UnipileClient,
    channel: &str,
    sender_address: &str,
    remote: &RemoteAccount,
) -> ClientIdentityVerification {
    match check_remote_account_identity(channel, sender_address, remote) {
        RemoteIdentityOutcome::Verified(v) => ClientIdentityVerification::Verified(v),
        RemoteIdentityOutcome::Mismatch(err) => ClientIdentityVerification::IdentityError(err),
        RemoteIdentityOutcome::Missing(err) => {
            if !(crate::live::v2() && channel == "linkedin") {
                return ClientIdentityVerification::IdentityError(err);
            }
            match client.resolve_linkedin_user(&remote.id, "me").await {
                Ok(profile) => {
                    let mut im = serde_json::Map::new();
                    let pid = profile.provider_id.trim();
                    if !pid.is_empty() {
                        im.insert("id".into(), json!(pid));
                    }
                    if let Some(slug) = profile
                        .public_identifier
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        im.insert("publicIdentifier".into(), json!(slug));
                    }
                    let mut enriched = remote.clone();
                    enriched.connection_params = json!({"im": Value::Object(im)});
                    match verify_remote_account_identity(channel, sender_address, &enriched) {
                        Ok(v) => ClientIdentityVerification::Verified(v),
                        Err(e) => ClientIdentityVerification::IdentityError(e),
                    }
                }
                Err(
                    e @ (ProviderCallError::Transient { .. }
                    | ProviderCallError::Throttled { .. }
                    | ProviderCallError::Uncertain { .. }),
                ) => ClientIdentityVerification::TemporaryProviderError(e),
                Err(_) => ClientIdentityVerification::IdentityError(err),
            }
        }
    }
}

fn is_valid_email_str(s: &str) -> bool {
    let parts: Vec<_> = s.split('@').collect();
    parts.len() == 2
        && !parts[0].is_empty()
        && parts[1].contains('.')
        && s.len() <= 320
        && !s.chars().any(char::is_whitespace)
        && !s.contains('\0')
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VerifiedIdentityState {
    Verified,
    Missing,
    Mismatch,
}

fn inspect_verified_identity(
    channel: &str,
    sender_address: &str,
    capabilities: &Value,
) -> VerifiedIdentityState {
    if capabilities["identity_mismatch"].as_bool() == Some(true) {
        return VerifiedIdentityState::Mismatch;
    }
    let Some(verified) = capabilities["verified_identity"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return VerifiedIdentityState::Missing;
    };
    let matched = match channel {
        "email" => verified.eq_ignore_ascii_case(sender_address.trim()),
        "linkedin" => {
            if looks_like_linkedin_provider_id(sender_address) {
                verified == sender_address.trim()
            } else {
                verified.eq_ignore_ascii_case(&extract_linkedin_public_identifier(sender_address))
            }
        }
        _ => false,
    };
    if matched {
        VerifiedIdentityState::Verified
    } else {
        VerifiedIdentityState::Mismatch
    }
}

fn strict_verified_identity_matches_sender(
    channel: &str,
    sender_address: &str,
    capabilities: &Value,
) -> bool {
    inspect_verified_identity(channel, sender_address, capabilities)
        == VerifiedIdentityState::Verified
}

fn verified_identity_matches_sender(
    channel: &str,
    sender_address: &str,
    capabilities: &Value,
) -> bool {
    inspect_verified_identity(channel, sender_address, capabilities)
        != VerifiedIdentityState::Mismatch
}

pub fn account_type_matches_channel(channel: &str, provider_type: &str) -> bool {
    let upper = provider_type.trim().to_ascii_uppercase();
    match channel {
        "email" => matches!(
            upper.as_str(),
            "GOOGLE_OAUTH"
                | "GOOGLE"
                | "OUTLOOK"
                | "MICROSOFT"
                | "MAIL"
                | "IMAP"
                | "MESSAGING_MAIL"
        ),
        "linkedin" => upper == "LINKEDIN",
        _ => false,
    }
}

fn default_hosted_providers_for_channel(
    channel: &str,
    requested: Option<&[String]>,
) -> Result<Vec<String>> {
    if crate::live::v2() {
        let allowed: &[&str] = match channel {
            "email" => &["google", "outlook", "imap"],
            "linkedin" => &["linkedin"],
            other => bail!(
                "Channel '{other}' is unsupported on the Unipile adapter (supported: email, linkedin)"
            ),
        };
        let Some(req) = requested else {
            return Ok(allowed.iter().map(|s| (*s).to_owned()).collect());
        };
        ensure!(!req.is_empty(), "providers must not be empty");
        let mut out = Vec::with_capacity(req.len());
        for item in req {
            let lowered = item.trim().to_ascii_lowercase();
            let normalized = if channel == "email" && lowered == "mail" {
                "imap".to_owned()
            } else {
                lowered
            };
            ensure!(
                allowed.contains(&normalized.as_str()),
                "Provider '{normalized}' is not valid for channel '{channel}'"
            );
            if !out.contains(&normalized) {
                out.push(normalized);
            }
        }
        return Ok(out);
    }
    let allowed: &[&str] = match channel {
        "email" => &["GOOGLE", "OUTLOOK", "MAIL"],
        "linkedin" => &["LINKEDIN"],
        other => bail!(
            "Channel '{other}' is unsupported on the Unipile adapter (supported: email, linkedin)"
        ),
    };
    let Some(req) = requested else {
        return Ok(allowed.iter().map(|s| (*s).to_owned()).collect());
    };
    ensure!(!req.is_empty(), "providers must not be empty");
    let mut out = Vec::with_capacity(req.len());
    for item in req {
        let upper = item.trim().to_ascii_uppercase();
        ensure!(
            allowed.contains(&upper.as_str()),
            "Provider '{upper}' is not valid for channel '{channel}'"
        );
        if !out.contains(&upper) {
            out.push(upper);
        }
    }
    Ok(out)
}

/// Normalize remote Unipile account status and inspect observed channel capabilities.
pub fn normalize_remote_account(remote: &RemoteAccount) -> (AccountStatus, String, Value) {
    let mut statuses: Vec<String> = remote
        .sources
        .iter()
        .filter_map(|s| s.status.as_deref())
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty())
        .collect();
    if let Some(top) = remote
        .status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        statuses.push(top.to_ascii_uppercase());
    }

    let is_locked = remote.connection_params["is_locked"].as_bool() == Some(true)
        || remote.connection_params["v2"]["is_locked"].as_bool() == Some(true);
    let raw_status = statuses.first().cloned().unwrap_or_default();
    let normalized = if statuses.iter().any(|s| s == "DELETED") {
        AccountStatus::Deleted
    } else if is_locked
        || statuses
            .iter()
            .any(|s| matches!(s.as_str(), "RESTRICTED" | "LOCKED" | "SUSPENDED"))
    {
        AccountStatus::Restricted
    } else if statuses.iter().any(|s| {
        matches!(
            s.as_str(),
            "CREDENTIALS" | "INVALID_CREDENTIALS" | "CHECKPOINT"
        )
    }) {
        AccountStatus::CredentialsRequired
    } else if statuses.iter().any(|s| {
        matches!(
            s.as_str(),
            "STOPPED" | "ERROR" | "ERRORED" | "DEGRADED" | "PARTIAL"
        )
    }) {
        AccountStatus::Stopped
    } else if statuses.iter().any(|s| s == "DISCONNECTED") {
        if crate::live::v2() {
            AccountStatus::CredentialsRequired
        } else {
            AccountStatus::Disconnected
        }
    } else if statuses.iter().any(|s| {
        matches!(
            s.as_str(),
            "OK" | "RECONNECTED" | "SYNC_SUCCESS" | "SYNC_DONE" | "RUNNING"
        )
    }) {
        AccountStatus::Ok
    } else {
        AccountStatus::Connecting
    };

    let upper_type = remote.account_type.trim().to_ascii_uppercase();
    let mut capabilities = if upper_type == "LINKEDIN" {
        let features = extract_linkedin_premium_features(&remote.connection_params);
        let inmail_supported = features.iter().any(|f| {
            matches!(
                f.as_str(),
                "premium" | "sales_navigator" | "recruiter" | "inmail"
            )
        });
        json!({
            "provider_type": upper_type,
            "premium_features": features,
            "inmail_supported": inmail_supported,
            "native_linkedin_newsletter_supported": false,
            "linkedin_newsletter_limitation": "Unipile does not expose native LinkedIn Newsletter publishing."
        })
    } else {
        let flavor = match upper_type.as_str() {
            "GOOGLE_OAUTH" | "GOOGLE" => "google_oauth",
            "OUTLOOK" | "MICROSOFT" => "outlook",
            "MAIL" | "IMAP" | "MESSAGING_MAIL" => "imap",
            _ => "unknown",
        };
        let mailbox = remote.connection_params["mail"]["username"]
            .as_str()
            .or_else(|| remote.connection_params["im"]["username"].as_str())
            .or_else(|| {
                remote.connection_params["user_id"]
                    .as_str()
                    .filter(|s| is_valid_email_str(s.trim()))
            })
            .or_else(|| {
                remote.connection_params["v2"]["user_id"]
                    .as_str()
                    .filter(|s| is_valid_email_str(s.trim()))
            })
            .or(remote.name.as_deref());
        json!({
            "provider_type": upper_type,
            "provider_flavor": flavor,
            "mailbox_hint": mailbox,
            "bulk_newsletter_supported": false,
            "email_newsletter_recipient_max_batch": MAX_UNIPILE_EMAIL_NEWSLETTER_BATCH
        })
    };

    if let (Some(caps_obj), Some(v2_obj)) = (
        capabilities.as_object_mut(),
        remote
            .connection_params
            .get("v2")
            .and_then(Value::as_object),
    ) {
        if let Some(scope_id) = v2_obj
            .get("account_scope_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            caps_obj.insert("account_scope_id".into(), json!(scope_id));
        }
        if let Some(oauth) = v2_obj.get("oauth_capabilities")
            && oauth.get("evaluated").and_then(Value::as_bool) == Some(true)
        {
            caps_obj.insert("oauth_capabilities".into(), oauth.clone());
        }
        if let Some(sync) = v2_obj.get("initial_sync")
            && sync.is_object()
        {
            caps_obj.insert("initial_sync".into(), sync.clone());
        }
    }

    (normalized, raw_status, capabilities)
}

fn extract_linkedin_premium_features(params: &Value) -> Vec<String> {
    let arr = params["im"]["premiumFeatures"]
        .as_array()
        .or_else(|| params["im"]["premium_features"].as_array())
        .or_else(|| params["premiumFeatures"].as_array())
        .or_else(|| params["premium_features"].as_array());
    let mut out = Vec::new();
    if let Some(items) = arr {
        for item in items {
            if let Some(s) = item.as_str() {
                let norm = s.trim().to_ascii_lowercase();
                if !norm.is_empty() && !out.contains(&norm) {
                    out.push(norm);
                }
            }
        }
    }
    let products = params["metadata"]["products_connection_status"]
        .as_object()
        .or_else(|| params["products_connection_status"].as_object())
        .or_else(|| params["v2"]["metadata"]["products_connection_status"].as_object());
    if let Some(map) = products {
        for (product, status) in map {
            if status
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("running"))
            {
                let norm = product.trim().to_ascii_lowercase();
                if matches!(norm.as_str(), "sales_navigator" | "recruiter") && !out.contains(&norm)
                {
                    out.push(norm);
                }
            }
        }
    }
    out
}

/// Persisted `unipile_accounts` row.
#[derive(Clone, Debug, Serialize, Deserialize, sqlx::FromRow)]
pub struct UnipileAccountRecord {
    pub workspace_id: Uuid,
    pub id: Uuid,
    pub sender_id: Uuid,
    pub provider_account_id: String,
    pub provider_type: String,
    pub status: String,
    pub provider_status: String,
    pub capabilities: Value,
    pub last_error_code: Option<String>,
    pub last_error_detail: Option<String>,
    pub connected_at: DateTime<Utc>,
    pub reconnected_at: Option<DateTime<Utc>>,
    pub last_synced_at: Option<DateTime<Utc>>,
    pub disconnected_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

impl UnipileAccountRecord {
    // Account status alone cannot prove that a replacement mailbox belongs to this sender.
    pub(crate) fn blocks_identity_promotion(&self, incoming: AccountStatus) -> bool {
        incoming == AccountStatus::Ok
            && (self.capabilities["identity_mismatch"].as_bool() == Some(true)
                || matches!(
                    self.last_error_code.as_deref(),
                    Some(
                        "sender_identity_mismatch"
                            | "provider_type_channel_mismatch"
                            | "account_scope_mismatch"
                    )
                ))
    }

    pub fn snapshot(&self) -> AccountBindingSnapshot {
        AccountBindingSnapshot {
            status: self.status.clone(),
            provider_type: self.provider_type.clone(),
            capabilities: self.capabilities.clone(),
            disconnected_at: self.disconnected_at,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ConnectStartOptions {
    pub providers: Option<Vec<String>>,
    pub ttl_minutes: Option<i64>,
    pub success_redirect_url: Option<String>,
    pub failure_redirect_url: Option<String>,
    pub notify_url: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct ReconnectStartOptions {
    pub ttl_minutes: Option<i64>,
    pub success_redirect_url: Option<String>,
    pub failure_redirect_url: Option<String>,
    pub notify_url: Option<String>,
}

/// Returned to the workspace owner when starting a Hosted Auth connect/reconnect flow.
/// `url` is transient and must not be stored in plain text or exposed to agents.
/// The single-use `state_token` is never returned to callers; only Unipile receives it and
/// echoes it back via the authenticated Hosted Auth `notify_url` callback.
#[derive(Clone, Serialize)]
pub struct ConnectSessionStarted {
    pub session_id: Uuid,
    pub sender_id: Uuid,
    pub flow_type: String,
    pub url: String,
    pub expires_at: DateTime<Utc>,
}

impl fmt::Debug for ConnectSessionStarted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectSessionStarted")
            .field("session_id", &self.session_id)
            .field("sender_id", &self.sender_id)
            .field("flow_type", &self.flow_type)
            .field("url", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// Incoming Unipile `AccountStatus` webhook event payload.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AccountStatusWebhook {
    pub account_id: String,
    pub status: String,
    #[serde(default)]
    pub account_type: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
}

/// Incoming Unipile Hosted Auth `notify_url` callback payload.
#[derive(Clone, Deserialize, Serialize)]
pub struct HostedAuthNotifyPayload {
    pub status: String,
    pub account_id: String,
    pub name: String,
}

impl fmt::Debug for HostedAuthNotifyPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostedAuthNotifyPayload")
            .field("status", &self.status)
            .field("account_id", &self.account_id)
            .field("name", &"[REDACTED]")
            .finish()
    }
}

#[derive(sqlx::FromRow)]
struct SenderRow {
    id: Uuid,
    channel: String,
    address: String,
    provider: String,
    credential_ref: Option<String>,
    enabled: bool,
}

pub(crate) async fn workspace_lock(t: &mut PgConnection, workspace_id: Uuid) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::uuid::text, 17))")
        .bind(workspace_id)
        .execute(t)
        .await?;
    Ok(())
}

pub(crate) async fn emit_event(
    t: &mut PgConnection,
    workspace_id: Uuid,
    actor_id: Uuid,
    kind: &str,
    contact_id: Option<Uuid>,
    detail: Value,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO events(workspace_id,actor_id,kind,contact_id,detail) VALUES($1,$2,$3,$4,$5)",
    )
    .bind(workspace_id)
    .bind(actor_id)
    .bind(kind)
    .bind(contact_id)
    .bind(detail)
    .execute(t)
    .await?;
    Ok(())
}

pub(crate) async fn invalidate_sender_plans(
    t: &mut PgConnection,
    workspace_id: Uuid,
    actor_id: Uuid,
    sender_id: Uuid,
    reason: &str,
) -> Result<()> {
    let plans: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT plan_id FROM plan_touches WHERE workspace_id=$1 AND sender_id=$2",
    )
    .bind(workspace_id)
    .bind(sender_id)
    .fetch_all(&mut *t)
    .await?;
    if plans.is_empty() {
        return Ok(());
    }
    sqlx::query(r#"WITH voided AS (
 UPDATE plan_decisions d SET invalidated_at=now(),invalidated_reason=$3 FROM outreach_plans p
 WHERE d.workspace_id=$1 AND d.plan_id=ANY($4) AND d.approved AND d.invalidated_at IS NULL AND p.workspace_id=d.workspace_id AND p.id=d.plan_id
 RETURNING d.plan_id,d.plan_version,p.contact_id)
 INSERT INTO events(workspace_id,actor_id,kind,contact_id,detail)
 SELECT $1,$2,'plan.approval_invalidated',contact_id,jsonb_build_object('id',plan_id,'version',plan_version,'reason',$3::text) FROM voided"#)
        .bind(workspace_id)
        .bind(actor_id)
        .bind(reason)
        .bind(plans)
        .execute(t)
        .await?;
    Ok(())
}

async fn load_unipile_sender(
    db: &PgPool,
    workspace_id: Uuid,
    sender_id: Uuid,
) -> Result<SenderRow> {
    let sender = sqlx::query_as::<_, SenderRow>(
        "SELECT id,channel,address,provider,credential_ref,enabled FROM sender_accounts WHERE workspace_id=$1 AND id=$2",
    )
    .bind(workspace_id)
    .bind(sender_id)
    .fetch_one(db)
    .await?;
    ensure!(
        sender.provider == "unipile",
        "Sender must use provider 'unipile'"
    );
    Ok(sender)
}

/// Resolve a workspace-scoped `UnipileClient` strictly through the server-configured per-workspace
/// credential allowlist. Rejects unconfigured allowlists, non-Unipile names, and cross-workspace
/// aliases before any environment lookup or network call.
pub async fn resolve_sender_client(
    db: &PgPool,
    workspace_id: Uuid,
    sender_id: Uuid,
    allowlist: &WorkspaceCredentialAllowlist,
    policy: DsnPolicy,
) -> Result<UnipileClient> {
    resolve_sender_client_with_lookup(db, workspace_id, sender_id, allowlist, policy, |k| {
        std::env::var(k).ok()
    })
    .await
}

#[cfg(test)]
tokio::task_local! {
    static TEST_ALLOWLIST_OVERRIDE: Option<WorkspaceCredentialAllowlist>;
    static TEST_SELF_SERVICE_OVERRIDE: Option<Option<SelfServiceUnipileConfig>>;
    static TEST_HOSTED_AUTH_READY_OVERRIDE: Option<bool>;
    static TEST_HOSTED_REDIRECT_URL_OVERRIDE: Option<Option<String>>;
    static TEST_LINKEDIN_AUTHORIZED_OVERRIDE: Option<bool>;
    static TEST_LINKEDIN_INMAIL_OVERRIDE: Option<bool>;
}

#[cfg(test)]
pub(crate) async fn with_test_allowlist<F, T>(allowlist: WorkspaceCredentialAllowlist, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    TEST_ALLOWLIST_OVERRIDE
        .scope(Some(allowlist), Box::pin(fut))
        .await
}

/// Scope a deterministic `SelfServiceUnipileConfig` to the current async task during tests without
/// mutating process-wide environment variables.
#[cfg(test)]
pub(crate) async fn with_test_self_service<F, T>(cfg: Option<SelfServiceUnipileConfig>, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    TEST_SELF_SERVICE_OVERRIDE
        .scope(Some(cfg), Box::pin(fut))
        .await
}

/// Scope deterministic hosted-auth callback readiness and redirect URL for self-service command tests.
#[cfg(test)]
pub(crate) async fn with_test_self_service_callbacks<F, T>(
    hosted_auth_ready: bool,
    redirect_url: Option<String>,
    fut: F,
) -> T
where
    F: std::future::Future<Output = T>,
{
    TEST_HOSTED_AUTH_READY_OVERRIDE
        .scope(
            Some(hosted_auth_ready),
            TEST_HOSTED_REDIRECT_URL_OVERRIDE.scope(Some(redirect_url), Box::pin(fut)),
        )
        .await
}

/// Scope a deterministic `COMET_LINKEDIN_AUTHORIZED` flag to the current async task during tests.
#[cfg(test)]
pub(crate) async fn with_test_linkedin_authorized<F, T>(enabled: bool, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    TEST_LINKEDIN_AUTHORIZED_OVERRIDE
        .scope(Some(enabled), Box::pin(fut))
        .await
}

/// Scope a deterministic `COMET_LINKEDIN_INMAIL` flag to the current async task during tests.
#[cfg(test)]
pub(crate) async fn with_test_linkedin_inmail<F, T>(enabled: bool, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    TEST_LINKEDIN_INMAIL_OVERRIDE
        .scope(Some(enabled), Box::pin(fut))
        .await
}

/// Exact fail-closed parser for server LinkedIn opt-in flags (`"enabled"` only).
pub fn parse_linkedin_flag(raw: Option<&str>) -> bool {
    raw == Some("enabled")
}

/// Returns `true` only when `COMET_LINKEDIN_AUTHORIZED=enabled` is explicitly configured on the
/// server. Required at final production LinkedIn dispatch.
pub fn linkedin_authorized() -> bool {
    #[cfg(test)]
    if let Ok(Some(enabled)) = TEST_LINKEDIN_AUTHORIZED_OVERRIDE.try_with(|v| *v) {
        return enabled;
    }
    parse_linkedin_flag(std::env::var(LINKEDIN_AUTHORIZED_ENV).ok().as_deref())
}

/// Returns `true` only when `COMET_LINKEDIN_INMAIL=enabled` is explicitly configured on the
/// server. Required before any V2 or live LinkedIn InMail preflight or send.
pub fn linkedin_inmail_authorized() -> bool {
    #[cfg(test)]
    if let Ok(Some(enabled)) = TEST_LINKEDIN_INMAIL_OVERRIDE.try_with(|v| *v) {
        return enabled;
    }
    parse_linkedin_flag(std::env::var(LINKEDIN_INMAIL_ENV).ok().as_deref())
}

/// Select the preferred V2 LinkedIn InMail API from a fresh credit balance.
/// Prefers Sales Navigator before Classic; Recruiter is excluded because Unipile V2 requires a
/// Recruiter signature not carried by Comet.
pub fn preferred_inmail_api(credits: &LinkedinInmailCredits) -> Option<LinkedinApiFlavor> {
    if credits.has_sales_navigator() {
        Some(LinkedinApiFlavor::SalesNavigator)
    } else if credits.has_classic() {
        Some(LinkedinApiFlavor::Classic)
    } else {
        None
    }
}

/// Verify that a claimed LinkedIn action belongs to a currently approved plan whose latest
/// decision was approved by an enabled human actor (`actors.human = true`) and whose content
/// matches the approved `plan_touches` row.
pub(crate) async fn verify_linkedin_human_approval(
    t: &mut PgConnection,
    workspace_id: Uuid,
    sender_id: Uuid,
    action_id: Uuid,
) -> std::result::Result<(), String> {
    let ok: bool = sqlx::query_scalar(
        r#"SELECT EXISTS(
            SELECT 1
            FROM actions a
            JOIN plan_touches pt
              ON pt.workspace_id = a.workspace_id
             AND pt.id = a.touch_id
             AND pt.plan_id = a.plan_id
             AND pt.contact_id = a.contact_id
            JOIN plan_details p
              ON p.workspace_id = a.workspace_id
             AND p.id = a.plan_id
            JOIN LATERAL (
                SELECT d.approved, d.invalidated_at, d.plan_version, d.actor_id
                FROM plan_decisions d
                WHERE d.workspace_id = p.workspace_id
                  AND d.plan_id = p.id
                ORDER BY d.id DESC
                LIMIT 1
            ) ld ON true
            JOIN actors decider
              ON decider.workspace_id = p.workspace_id
             AND decider.id = ld.actor_id
            WHERE a.workspace_id = $1
              AND a.id = $2
              AND a.sender_id = $3
              AND a.channel = 'linkedin'
              AND a.plan_id IS NOT NULL
              AND a.touch_id IS NOT NULL
              AND a.recipient = pt.recipient
              AND a.subject = pt.subject
              AND a.body = pt.body
              AND p.approval = 'approved'
              AND ld.approved = true
              AND ld.invalidated_at IS NULL
              AND ld.plan_version >= p.content_version
              AND decider.human = true
              AND decider.enabled = true
        )"#,
    )
    .bind(workspace_id)
    .bind(action_id)
    .bind(sender_id)
    .fetch_one(t)
    .await
    .map_err(|_| "unable to verify human approval for linkedin delivery".to_owned())?;
    if ok {
        Ok(())
    } else {
        Err("human approval required for linkedin delivery".to_owned())
    }
}

/// Verify that a pending LinkedIn touch belongs to a currently approved plan whose latest
/// decision was approved by an enabled human actor (`actors.human = true`).
pub(crate) async fn verify_linkedin_touch_human_approval(
    t: &mut PgConnection,
    workspace_id: Uuid,
    touch_id: Uuid,
) -> Result<bool> {
    let ok: bool = sqlx::query_scalar(
        r#"SELECT EXISTS(
            SELECT 1
            FROM plan_touches pt
            JOIN plan_details p
              ON p.workspace_id = pt.workspace_id
             AND p.id = pt.plan_id
            JOIN LATERAL (
                SELECT d.approved, d.invalidated_at, d.plan_version, d.actor_id
                FROM plan_decisions d
                WHERE d.workspace_id = p.workspace_id
                  AND d.plan_id = p.id
                ORDER BY d.id DESC
                LIMIT 1
            ) ld ON true
            JOIN actors decider
              ON decider.workspace_id = p.workspace_id
             AND decider.id = ld.actor_id
            WHERE pt.workspace_id = $1
              AND pt.id = $2
              AND pt.channel = 'linkedin'
              AND p.approval = 'approved'
              AND ld.approved = true
              AND ld.invalidated_at IS NULL
              AND ld.plan_version >= p.content_version
              AND decider.human = true
              AND decider.enabled = true
        )"#,
    )
    .bind(workspace_id)
    .bind(touch_id)
    .fetch_one(t)
    .await?;
    Ok(ok)
}

/// Fetch remaining LinkedIn InMail credits for an owner's active verified LinkedIn sender using
/// its workspace-allowlisted scoped credential, returning limited sanitized JSON with no secrets
/// or raw `provider_account_id`.
#[allow(dead_code)] // Wired by owner command / console handlers in shared modules.
pub(crate) async fn linkedin_credits(db: &PgPool, w: Uuid, sender_id: Uuid) -> Result<Value> {
    let allowlist = workspace_allowlist_from_env()?;
    let policy = dsn_policy_from_env();
    linkedin_credits_with_lookup(db, w, sender_id, &allowlist, policy, |k| {
        std::env::var(k).ok()
    })
    .await
}

/// Deterministic testable variant of `linkedin_credits` accepting an explicit allowlist, DSN
/// policy, and environment lookup without mutating process-wide environment variables.
pub(crate) async fn linkedin_credits_with_lookup<F>(
    db: &PgPool,
    w: Uuid,
    sender_id: Uuid,
    allowlist: &WorkspaceCredentialAllowlist,
    policy: DsnPolicy,
    lookup: F,
) -> Result<Value>
where
    F: Fn(&str) -> Option<String>,
{
    ensure!(
        crate::live::v2(),
        "LinkedIn InMail credits require Unipile V2 (COMET_UNIPILE_V2=1)."
    );
    let sender = load_unipile_sender(db, w, sender_id).await?;
    ensure!(
        sender.channel == "linkedin",
        "LinkedIn InMail credits require a linkedin sender."
    );
    let account = sqlx::query_as::<_, UnipileAccountRecord>(
        "SELECT * FROM unipile_accounts WHERE workspace_id=$1 AND sender_id=$2 AND disconnected_at IS NULL",
    )
    .bind(w)
    .bind(sender_id)
    .fetch_optional(db)
    .await?
    .ok_or_else(|| anyhow!("Sender has no active connected Unipile account."))?;
    let status = AccountStatus::parse(&account.status).unwrap_or(AccountStatus::Stopped);
    ensure!(
        status == AccountStatus::Ok,
        "Connected Unipile account is not healthy (status: {}); reconnect or sync first.",
        status.as_str()
    );
    ensure!(
        !account.blocks_identity_promotion(AccountStatus::Ok),
        "Connected Unipile account has an unresolved identity or channel mismatch."
    );
    ensure!(
        !account.provider_type.trim().is_empty()
            && !account.provider_type.eq_ignore_ascii_case("unknown")
            && account_type_matches_channel("linkedin", &account.provider_type),
        "Connected Unipile account type is unverified or does not match linkedin channel."
    );
    ensure!(
        strict_verified_identity_matches_sender("linkedin", &sender.address, &account.capabilities),
        "Connected Unipile account identity is not verified for this sender address."
    );

    let client =
        resolve_sender_client_with_lookup(db, w, sender_id, allowlist, policy, lookup).await?;
    let credits = client
        .linkedin_inmail_credits(&account.provider_account_id)
        .await?;
    let inmail_supported = account.capabilities["inmail_supported"]
        .as_bool()
        .unwrap_or(false);
    let inmail_authorized = linkedin_inmail_authorized();
    let preferred_api = preferred_inmail_api(&credits);
    Ok(json!({
        "sender_id": sender.id,
        "channel": "linkedin",
        "inmail_supported": inmail_supported,
        "inmail_authorized": inmail_authorized,
        "credits": {
            "sales_navigator": credits.sales_navigator,
            "classic": credits.classic,
            "recruiter": credits.recruiter,
        },
        "preferred_api": preferred_api.map(LinkedinApiFlavor::as_unipile_str),
        "can_send_inmail": inmail_supported && inmail_authorized && preferred_api.is_some(),
    }))
}

fn workspace_allowlist_from_env() -> Result<WorkspaceCredentialAllowlist> {
    #[cfg(test)]
    if let Ok(Some(allowlist)) = TEST_ALLOWLIST_OVERRIDE.try_with(Clone::clone) {
        return Ok(allowlist);
    }
    WorkspaceCredentialAllowlist::from_env()
}

pub(crate) fn self_service_config_from_env(
    policy: DsnPolicy,
) -> Result<Option<SelfServiceUnipileConfig>> {
    if !crate::live::self_service_mailboxes() {
        return Ok(None);
    }
    #[cfg(test)]
    if let Ok(Some(override_cfg)) = TEST_SELF_SERVICE_OVERRIDE.try_with(Clone::clone) {
        return Ok(override_cfg);
    }
    SelfServiceUnipileConfig::from_env(policy)
}

fn self_service_config_available() -> bool {
    self_service_config_from_env(dsn_policy_from_env())
        .ok()
        .flatten()
        .is_some()
}

fn self_service_hosted_auth_ready(policy: DsnPolicy) -> Result<bool> {
    #[cfg(test)]
    if let Ok(Some(ready)) = TEST_HOSTED_AUTH_READY_OVERRIDE.try_with(|v| *v) {
        return Ok(ready);
    }
    crate::account_callbacks::self_service_hosted_auth_ready_from_env(policy)
}

fn resolve_self_service_client(policy: DsnPolicy) -> Result<UnipileClient> {
    ensure!(
        crate::live::v2() && crate::live::self_service_mailboxes(),
        "Self-service Unipile mailbox onboarding is not enabled on this server (requires COMET_UNIPILE_V2=1 and COMET_UNIPILE_SELF_SERVICE_MAILBOXES=enabled)"
    );
    let cfg = self_service_config_from_env(policy)?.ok_or_else(|| {
        anyhow!("Self-service Unipile mailbox onboarding is not configured on this server")
    })?;
    UnipileClient::new(cfg.into_unipile_config())
}

/// Strictly verify that a live Unipile sender is authorized for live delivery on this workspace:
/// runtime live policy enabled, exact sender/channel route present in `COMET_UNIPILE_TEST_ROUTES`,
/// dedicated `env:UNIPILE_<ALIAS>` allowlisted in `COMET_UNIPILE_WORKSPACE_ALLOWLIST` (or valid
/// opt-in `env:UNIPILE_SELF_SERVICE` email sender), and an active connected `unipile_accounts` row
/// (`status='ok'`, matching non-unknown `provider_type`, strict verified identity matching
/// `sender_address`, valid V2 account scope and OAuth send scopes).
pub(crate) async fn ensure_live_sender_verified(
    t: &mut PgConnection,
    workspace_id: Uuid,
    sender_id: Uuid,
    channel: &str,
    sender_address: &str,
    credential_ref: Option<&str>,
) -> Result<UnipileAccountRecord> {
    ensure!(
        matches!(channel, "email" | "linkedin"),
        "Live Unipile delivery supports email and linkedin senders only."
    );
    ensure!(
        crate::live::enabled(),
        "Live providers are disabled. Save this sender with enabled set to false."
    );
    ensure!(
        crate::live::sender_channel_allowed(workspace_id, sender_id, channel),
        "Sender is not authorized in COMET_UNIPILE_TEST_ROUTES for live delivery."
    );
    let cred_ref = credential_ref
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            anyhow!("Live sender requires an allowlisted env:UNIPILE_<ALIAS> credential_ref.")
        })?;
    let expected_self_service_scope = if is_self_service_credential_ref(Some(cred_ref)) {
        ensure!(
            channel == "email",
            "Self-service Unipile mailbox setup supports email senders only."
        );
        ensure!(
            crate::live::self_service_mailboxes(),
            "Self-service Unipile mailbox onboarding is disabled on this server."
        );
        let cfg = self_service_config_from_env(dsn_policy_from_env())?.ok_or_else(|| {
            anyhow!("Self-service Unipile mailbox onboarding is not configured on this server.")
        })?;
        Some(cfg.account_scope_id().to_owned())
    } else {
        parse_unipile_credential_alias(cred_ref)?;
        let allowlist = workspace_allowlist_from_env()?;
        allowlist.authorize(workspace_id, cred_ref)?;
        None
    };

    let account = sqlx::query_as::<_, UnipileAccountRecord>(
        "SELECT * FROM unipile_accounts WHERE workspace_id=$1 AND sender_id=$2 AND disconnected_at IS NULL",
    )
    .bind(workspace_id)
    .bind(sender_id)
    .fetch_optional(&mut *t)
    .await?
    .ok_or_else(|| anyhow!("Live sender has no active connected Unipile account."))?;
    let status = AccountStatus::parse(&account.status).unwrap_or(AccountStatus::Stopped);
    ensure!(
        status == AccountStatus::Ok,
        "Connected Unipile account is not healthy (status: {}); reconnect or sync first.",
        status.as_str()
    );
    ensure!(
        !account.blocks_identity_promotion(AccountStatus::Ok),
        "Connected Unipile account has an unresolved identity or channel mismatch."
    );
    ensure!(
        !account.provider_type.trim().is_empty()
            && !account.provider_type.eq_ignore_ascii_case("unknown")
            && account_type_matches_channel(channel, &account.provider_type),
        "Connected Unipile account type is unverified or does not match sender channel."
    );
    ensure!(
        strict_verified_identity_matches_sender(channel, sender_address, &account.capabilities),
        "Connected Unipile account identity is not verified for this sender address."
    );
    if channel == "email"
        && account.capabilities["oauth_capabilities"]["evaluated"].as_bool() == Some(true)
    {
        ensure!(
            account.capabilities["oauth_capabilities"]["can_send_email"].as_bool() == Some(true),
            "Connected mailbox OAuth grant is missing required email send permissions."
        );
    }
    if let Some(expected_scope) = expected_self_service_scope {
        ensure!(
            account.capabilities["imported"].as_bool() != Some(true),
            "Imported Unipile accounts cannot use self-service credentials."
        );
        ensure!(
            account.capabilities["account_scope_id"].as_str() == Some(expected_scope.as_str()),
            "Connected self-service Unipile account does not match the configured self-service account scope."
        );
    }
    Ok(account)
}

/// Strictly verify live sender readiness AND exact `(workspace_id, sender_id, channel, recipient)`
/// authorization in `COMET_UNIPILE_TEST_ROUTES`.
pub(crate) async fn ensure_live_route_authorized(
    t: &mut PgConnection,
    workspace_id: Uuid,
    sender_id: Uuid,
    channel: &str,
    sender_address: &str,
    credential_ref: Option<&str>,
    recipient: &str,
) -> Result<UnipileAccountRecord> {
    ensure!(
        crate::live::enabled(),
        "Live Unipile delivery is disabled on this server."
    );
    ensure!(
        crate::live::allowed(workspace_id, sender_id, channel, recipient),
        "Recipient is not authorized for live Unipile delivery on this sender and channel."
    );
    ensure_live_sender_verified(
        t,
        workspace_id,
        sender_id,
        channel,
        sender_address,
        credential_ref,
    )
    .await
}

/// Deterministic variant of `resolve_sender_client` accepting a custom env lookup for tests.
pub async fn resolve_sender_client_with_lookup<F>(
    db: &PgPool,
    workspace_id: Uuid,
    sender_id: Uuid,
    allowlist: &WorkspaceCredentialAllowlist,
    policy: DsnPolicy,
    lookup: F,
) -> Result<UnipileClient>
where
    F: Fn(&str) -> Option<String>,
{
    let sender = load_unipile_sender(db, workspace_id, sender_id).await?;
    let cred_ref = sender.credential_ref.as_deref().ok_or_else(|| {
        anyhow!(
            "Sender has no credential_ref. Configure an allowlisted env:UNIPILE_<ALIAS> on the sender first."
        )
    })?;
    let alias = allowlist.authorize(workspace_id, cred_ref)?;
    let v2_prod = crate::live::v2() && policy == DsnPolicy::ProductionHttpsOnly;
    let dsn_key = format!("{alias}_DSN");
    let mut config = UnipileConfig::from_workspace_credential_ref_with_lookup(
        workspace_id,
        cred_ref,
        allowlist,
        policy,
        |key| {
            let val = lookup(key);
            if v2_prod && key == dsn_key && val.as_deref().is_none_or(|s| s.trim().is_empty()) {
                Some(crate::live::PRODUCTION_V2_DSN.to_owned())
            } else {
                val
            }
        },
    )?;
    if crate::live::v2() && !config.is_v2() {
        config = config.with_v2(true)?;
    }
    if v2_prod {
        ensure!(
            config.dsn_base() == crate::live::PRODUCTION_V2_DSN,
            "Unipile V2 production DSN must be {} (do not use a V1 tenant DSN with COMET_UNIPILE_V2=1)",
            crate::live::PRODUCTION_V2_DSN
        );
    }
    UnipileClient::new(config)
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

fn is_ip_literal(url: &Url) -> bool {
    matches!(url.host(), Some(Host::Ipv4(_) | Host::Ipv6(_)))
}

/// Strictly validate a server-configured Hosted Auth `notify_url`.
/// Forbids embedded credentials, query strings, fragments, arbitrary paths, IP literals in
/// production, and non-loopback targets in simulated loopback mode.
pub(crate) fn validate_hosted_notify_url(raw: &str, policy: DsnPolicy) -> Result<Url> {
    let trimmed = raw.trim();
    ensure!(
        !trimmed.is_empty()
            && trimmed.len() <= 500
            && !trimmed.bytes().any(|b| b < 0x20 || b == 0x7f),
        "Invalid notify_url"
    );
    let url = http::validate_callback_url("notify_url", trimmed, policy)?;
    ensure!(
        url.query().is_none(),
        "notify_url must not contain a query string"
    );
    ensure!(
        url.path() == crate::account_callbacks::HOSTED_AUTH_PATH,
        "notify_url path must be {}",
        crate::account_callbacks::HOSTED_AUTH_PATH
    );
    match policy {
        DsnPolicy::ProductionHttpsOnly => {
            ensure!(
                url.scheme() == "https" && !is_loopback_url(&url) && !is_ip_literal(&url),
                "Production notify_url must be a public https:// hostname URL"
            );
        }
        DsnPolicy::LoopbackHttpOnly => {
            ensure!(
                url.scheme() == "http" && is_loopback_url(&url),
                "Simulated loopback notify_url must use loopback http:// only"
            );
        }
    }
    Ok(url)
}

/// Strictly validate a server-configured Hosted Auth redirect URL.
pub(crate) fn validate_hosted_redirect_url(
    label: &str,
    raw: &str,
    policy: DsnPolicy,
) -> Result<Url> {
    let trimmed = raw.trim();
    ensure!(
        !trimmed.is_empty()
            && trimmed.len() <= 500
            && !trimmed.bytes().any(|b| b < 0x20 || b == 0x7f),
        "Invalid {label}"
    );
    let url = http::validate_callback_url(label, trimmed, policy)?;
    match policy {
        DsnPolicy::ProductionHttpsOnly => {
            ensure!(
                url.scheme() == "https" && !is_loopback_url(&url) && !is_ip_literal(&url),
                "Production {label} must be a public https:// hostname URL"
            );
        }
        DsnPolicy::LoopbackHttpOnly => {
            ensure!(
                url.scheme() == "http" && is_loopback_url(&url),
                "Simulated loopback {label} must use loopback http:// only"
            );
        }
    }
    Ok(url)
}

/// Workspace-scoped connect, reconnect, sync and disconnect lifecycle service for Unipile accounts.
pub struct UnipileAccountService;

impl UnipileAccountService {
    /// Start a Hosted Auth connection flow for an unconnected Unipile sender.
    /// Stores only the SHA-256 hash of the single-use state token and never holds a DB transaction
    /// across the Unipile HTTP call.
    pub async fn start_connect(
        db: &PgPool,
        client: &UnipileClient,
        workspace_id: Uuid,
        actor_id: Uuid,
        sender_id: Uuid,
        opts: ConnectStartOptions,
    ) -> Result<ConnectSessionStarted> {
        let sender = load_unipile_sender(db, workspace_id, sender_id).await?;
        if is_self_service_credential_ref(sender.credential_ref.as_deref()) {
            ensure!(
                sender.channel == "email",
                "Self-service mailbox onboarding supports email senders only"
            );
            ensure!(
                !sender.enabled,
                "Disable the sender before connecting a mailbox"
            );
            ensure!(
                client.is_v2() && client.config().account_scope_id().is_some(),
                "Self-service mailbox onboarding requires a scoped Unipile V2 client"
            );
        }
        let providers =
            default_hosted_providers_for_channel(&sender.channel, opts.providers.as_deref())?;
        let ttl = opts
            .ttl_minutes
            .unwrap_or(DEFAULT_CONNECT_TTL_MINUTES)
            .clamp(MIN_CONNECT_TTL_MINUTES, MAX_CONNECT_TTL_MINUTES);
        let expires_at = Utc::now() + ChronoDuration::minutes(ttl);

        let policy = client.config().policy();
        let notify_url = opts
            .notify_url
            .as_deref()
            .or_else(|| client.config().notify_url())
            .map(|u| validate_hosted_notify_url(u, policy).map(|x| x.to_string()))
            .transpose()?;
        let success_redirect_url = opts
            .success_redirect_url
            .as_deref()
            .map(|u| {
                validate_hosted_redirect_url("success_redirect_url", u, policy)
                    .map(|x| x.to_string())
            })
            .transpose()?;
        let failure_redirect_url = opts
            .failure_redirect_url
            .as_deref()
            .map(|u| {
                validate_hosted_redirect_url("failure_redirect_url", u, policy)
                    .map(|x| x.to_string())
            })
            .transpose()?;

        let state_token = format!("uni_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let state_hash = Sha256::digest(state_token.as_bytes()).to_vec();

        // Short tx #1: verify no active binding exists and reserve the single-use connect session.
        let mut tx = db.begin().await?;
        let reserved: Result<Uuid> = async {
            workspace_lock(&mut tx, workspace_id).await?;
            let has_active: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM unipile_accounts WHERE workspace_id=$1 AND sender_id=$2 AND disconnected_at IS NULL)",
            )
            .bind(workspace_id)
            .bind(sender_id)
            .fetch_one(&mut *tx)
            .await?;
            ensure!(
                !has_active,
                "This sender already has an active Unipile account. Use reconnect or disconnect first."
            );
            let session_id: Uuid = sqlx::query_scalar(
                "INSERT INTO unipile_connect_sessions(workspace_id,sender_id,actor_id,flow_type,state_hash,expires_at) VALUES($1,$2,$3,'create',$4,$5) RETURNING id",
            )
            .bind(workspace_id)
            .bind(sender_id)
            .bind(actor_id)
            .bind(&state_hash)
            .bind(expires_at)
            .fetch_one(&mut *tx)
            .await?;
            Ok(session_id)
        }
        .await;
        let session_id = match reserved {
            Ok(id) => {
                tx.commit().await?;
                id
            }
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };

        // Network call strictly outside any DB transaction.
        let link_req = HostedAuthLinkRequest {
            flow_type: "create".into(),
            providers: Some(providers.clone()),
            reconnect_account: None,
            api_url: client.config().dsn_base(),
            expires_on: expires_at.to_rfc3339(),
            name: state_token.clone(),
            notify_url,
            success_redirect_url,
            failure_redirect_url,
        };
        let link_resp = match client.create_hosted_auth_link(&link_req).await {
            Ok(resp) => resp,
            Err(err) => {
                let _ = sqlx::query(
                    "UPDATE unipile_connect_sessions SET cancelled_at=now() WHERE workspace_id=$1 AND id=$2 AND completed_at IS NULL",
                )
                .bind(workspace_id)
                .bind(session_id)
                .execute(db)
                .await;
                return Err(err.into());
            }
        };
        let Some(url) = link_resp.resolved_url().map(str::to_owned) else {
            let _ = sqlx::query(
                "UPDATE unipile_connect_sessions SET cancelled_at=now() WHERE workspace_id=$1 AND id=$2 AND completed_at IS NULL",
            )
            .bind(workspace_id)
            .bind(session_id)
            .execute(db)
            .await;
            bail!("Unipile Hosted Auth response omitted the wizard URL");
        };

        // Short tx #2: record audit event (never storing the raw hosted URL or state token).
        let mut tx = db.begin().await?;
        workspace_lock(&mut tx, workspace_id).await?;
        emit_event(
            &mut tx,
            workspace_id,
            actor_id,
            "unipile.connect_started",
            None,
            json!({
                "session_id": session_id,
                "sender_id": sender_id,
                "channel": sender.channel,
                "providers": providers,
                "expires_at": expires_at,
            }),
        )
        .await?;
        tx.commit().await?;

        Ok(ConnectSessionStarted {
            session_id,
            sender_id,
            flow_type: "create".into(),
            url,
            expires_at,
        })
    }

    /// Start a Hosted Auth reconnection flow for an existing Unipile account linked to `sender_id`.
    /// Sends `reconnect_account` and omits `providers`, matching Unipile's Hosted Auth contract.
    pub async fn start_reconnect(
        db: &PgPool,
        client: &UnipileClient,
        workspace_id: Uuid,
        actor_id: Uuid,
        sender_id: Uuid,
        opts: ReconnectStartOptions,
    ) -> Result<ConnectSessionStarted> {
        let sender = load_unipile_sender(db, workspace_id, sender_id).await?;
        let is_self_service = is_self_service_credential_ref(sender.credential_ref.as_deref());
        if is_self_service {
            ensure!(
                sender.channel == "email",
                "Self-service mailbox onboarding supports email senders only"
            );
            ensure!(
                client.is_v2() && client.config().account_scope_id().is_some(),
                "Self-service mailbox onboarding requires a scoped Unipile V2 client"
            );
        }
        let ttl = opts
            .ttl_minutes
            .unwrap_or(DEFAULT_CONNECT_TTL_MINUTES)
            .clamp(MIN_CONNECT_TTL_MINUTES, MAX_CONNECT_TTL_MINUTES);
        let expires_at = Utc::now() + ChronoDuration::minutes(ttl);

        let policy = client.config().policy();
        let notify_url = opts
            .notify_url
            .as_deref()
            .or_else(|| client.config().notify_url())
            .map(|u| validate_hosted_notify_url(u, policy).map(|x| x.to_string()))
            .transpose()?;
        let success_redirect_url = opts
            .success_redirect_url
            .as_deref()
            .map(|u| {
                validate_hosted_redirect_url("success_redirect_url", u, policy)
                    .map(|x| x.to_string())
            })
            .transpose()?;
        let failure_redirect_url = opts
            .failure_redirect_url
            .as_deref()
            .map(|u| {
                validate_hosted_redirect_url("failure_redirect_url", u, policy)
                    .map(|x| x.to_string())
            })
            .transpose()?;

        let state_token = format!("uni_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let state_hash = Sha256::digest(state_token.as_bytes()).to_vec();

        // Short tx #1: locate the latest non-deleted binding and reserve a reconnect session.
        let mut tx = db.begin().await?;
        let reserved: Result<(UnipileAccountRecord, Uuid)> = async {
            workspace_lock(&mut tx, workspace_id).await?;
            let account = sqlx::query_as::<_, UnipileAccountRecord>(
                "SELECT * FROM unipile_accounts WHERE workspace_id=$1 AND sender_id=$2 ORDER BY (disconnected_at IS NULL) DESC, updated_at DESC LIMIT 1",
            )
            .bind(workspace_id)
            .bind(sender_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| anyhow!("No Unipile account is associated with this sender"))?;
            ensure!(
                account.status != "deleted",
                "The previous Unipile account was deleted; start a new connect flow instead."
            );
            if is_self_service {
                ensure!(
                    account.capabilities["imported"].as_bool() != Some(true),
                    "Imported Unipile accounts cannot be reconnected via self-service onboarding"
                );
            }
            let session_id: Uuid = sqlx::query_scalar(
                "INSERT INTO unipile_connect_sessions(workspace_id,sender_id,actor_id,flow_type,state_hash,target_provider_account_id,expires_at) VALUES($1,$2,$3,'reconnect',$4,$5,$6) RETURNING id",
            )
            .bind(workspace_id)
            .bind(sender_id)
            .bind(actor_id)
            .bind(&state_hash)
            .bind(&account.provider_account_id)
            .bind(expires_at)
            .fetch_one(&mut *tx)
            .await?;
            Ok((account, session_id))
        }
        .await;
        let (account, session_id) = match reserved {
            Ok(pair) => {
                tx.commit().await?;
                pair
            }
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };

        let link_req = HostedAuthLinkRequest {
            flow_type: "reconnect".into(),
            providers: None,
            reconnect_account: Some(account.provider_account_id.clone()),
            api_url: client.config().dsn_base(),
            expires_on: expires_at.to_rfc3339(),
            name: state_token.clone(),
            notify_url,
            success_redirect_url,
            failure_redirect_url,
        };
        let link_resp = match client.create_hosted_auth_link(&link_req).await {
            Ok(resp) => resp,
            Err(err) => {
                let _ = sqlx::query(
                    "UPDATE unipile_connect_sessions SET cancelled_at=now() WHERE workspace_id=$1 AND id=$2 AND completed_at IS NULL",
                )
                .bind(workspace_id)
                .bind(session_id)
                .execute(db)
                .await;
                return Err(err.into());
            }
        };
        let Some(url) = link_resp.resolved_url().map(str::to_owned) else {
            let _ = sqlx::query(
                "UPDATE unipile_connect_sessions SET cancelled_at=now() WHERE workspace_id=$1 AND id=$2 AND completed_at IS NULL",
            )
            .bind(workspace_id)
            .bind(session_id)
            .execute(db)
            .await;
            bail!("Unipile Hosted Auth response omitted the reconnect URL");
        };

        let mut tx = db.begin().await?;
        workspace_lock(&mut tx, workspace_id).await?;
        emit_event(
            &mut tx,
            workspace_id,
            actor_id,
            "unipile.reconnect_started",
            None,
            json!({
                "session_id": session_id,
                "sender_id": sender_id,
                "channel": sender.channel,
                "provider_account_id": account.provider_account_id,
                "expires_at": expires_at,
            }),
        )
        .await?;
        tx.commit().await?;

        Ok(ConnectSessionStarted {
            session_id,
            sender_id,
            flow_type: "reconnect".into(),
            url,
            expires_at,
        })
    }

    /// Internal binding completion strictly reachable ONLY from verified Hosted Auth sign-in
    /// callback flows (`handle_hosted_auth_notify` / `handle_signed_hosted_auth_notify`).
    /// Enforces single-use unexpired `state_token`, reconnect target match, channel compatibility,
    /// and verified mailbox/LinkedIn identity match against `sender_accounts.address`.
    async fn complete_connect_from_verified_notify(
        db: &PgPool,
        client: &UnipileClient,
        workspace_scope: Option<Uuid>,
        sender_scope: Option<Uuid>,
        actor_override: Option<Uuid>,
        expected_flow_type: Option<&str>,
        payload: &HostedAuthNotifyPayload,
    ) -> Result<UnipileAccountRecord> {
        let upper_notify = payload.status.trim().to_ascii_uppercase();
        ensure!(
            matches!(
                upper_notify.as_str(),
                "CREATION_SUCCESS"
                    | "RECONNECTED"
                    | "OK"
                    | "RUNNING"
                    | "ACCOUNT.ADD"
                    | "ACCOUNT.RECONNECT"
            ),
            "Hosted auth notify status '{}' is not a successful completion",
            payload.status
        );
        let provider_account_id = payload.account_id.trim();
        ensure!(
            !provider_account_id.is_empty() && provider_account_id.len() <= 200,
            "Invalid provider_account_id"
        );
        let state_token = payload.name.trim();
        ensure!(
            !state_token.is_empty() && state_token.len() <= 200,
            "Invalid Hosted Auth state token"
        );
        let state_hash = Sha256::digest(state_token.as_bytes()).to_vec();

        // Short read lookup of the single-use connect session.
        #[derive(sqlx::FromRow)]
        struct SessionRow {
            workspace_id: Uuid,
            id: Uuid,
            sender_id: Uuid,
            actor_id: Uuid,
            flow_type: String,
            target_provider_account_id: Option<String>,
            expires_at: DateTime<Utc>,
            completed_at: Option<DateTime<Utc>>,
            cancelled_at: Option<DateTime<Utc>>,
        }
        let session = sqlx::query_as::<_, SessionRow>(
            "SELECT workspace_id,id,sender_id,actor_id,flow_type,target_provider_account_id,expires_at,completed_at,cancelled_at FROM unipile_connect_sessions WHERE state_hash=$1 AND ($2::uuid IS NULL OR workspace_id=$2) AND ($3::uuid IS NULL OR sender_id=$3)",
        )
        .bind(&state_hash)
        .bind(workspace_scope)
        .bind(sender_scope)
        .fetch_optional(db)
        .await?
        .ok_or_else(|| anyhow!("Unknown or foreign Unipile connect session"))?;

        ensure!(
            session.completed_at.is_none(),
            "Unipile connect session was already completed"
        );
        ensure!(
            session.cancelled_at.is_none(),
            "Unipile connect session was cancelled"
        );
        ensure!(
            session.expires_at > Utc::now(),
            "Unipile connect session has expired; start a new link"
        );
        if let Some(expected_flow) = expected_flow_type {
            ensure!(
                session.flow_type == expected_flow,
                "Hosted auth callback flow '{}' does not match session flow '{}'",
                expected_flow,
                session.flow_type
            );
        }
        if session.flow_type == "reconnect" {
            ensure!(
                session.target_provider_account_id.as_deref() == Some(provider_account_id),
                "Reconnected account id does not match the sender's target account"
            );
        }

        let sender = load_unipile_sender(db, session.workspace_id, session.sender_id).await?;
        let cred_ref = sender.credential_ref.as_deref().ok_or_else(|| {
            anyhow!("Sender has no dedicated env:UNIPILE_<ALIAS> credential_ref configured")
        })?;
        parse_unipile_credential_alias(cred_ref)?;
        let is_self_service = is_self_service_credential_ref(Some(cred_ref));
        if is_self_service {
            ensure!(
                sender.channel == "email",
                "Self-service mailbox onboarding supports email senders only"
            );
            ensure!(
                client.is_v2() && client.config().account_scope_id().is_some(),
                "Self-service mailbox onboarding requires a scoped Unipile V2 client"
            );
            if session.flow_type == "create" {
                ensure!(
                    !sender.enabled,
                    "Disable the sender before connecting a mailbox"
                );
            }
        }

        // Authoritative verification against Unipile strictly outside any DB transaction.
        let remote = client.get_account(provider_account_id).await?;
        ensure!(
            remote.id == provider_account_id,
            "Unipile returned a different account id than requested"
        );
        ensure!(
            account_type_matches_channel(&sender.channel, &remote.account_type),
            "Unipile account type '{}' is incompatible with '{}' sender",
            remote.account_type,
            sender.channel
        );
        let verified_identity = match verify_remote_account_identity_with_client(
            client,
            &sender.channel,
            &sender.address,
            &remote,
        )
        .await
        {
            ClientIdentityVerification::Verified(v) => v,
            ClientIdentityVerification::IdentityError(e) => return Err(e),
            ClientIdentityVerification::TemporaryProviderError(e) => return Err(e.into()),
        };
        let (status, raw_status, mut capabilities) = normalize_remote_account(&remote);
        ensure!(
            status != AccountStatus::Deleted,
            "Cannot complete connection for a deleted Unipile account"
        );
        if let Some(obj) = capabilities.as_object_mut() {
            obj.insert("verified_identity".into(), json!(verified_identity));
            if is_self_service {
                obj.insert("self_service".into(), json!(true));
            }
        }

        let event_actor = actor_override.unwrap_or(session.actor_id);

        // Short write tx: atomically claim the single-use session and persist/update unipile_accounts.
        let mut tx = db.begin().await?;
        let bound: Result<UnipileAccountRecord> = async {
            workspace_lock(&mut tx, session.workspace_id).await?;
            let sender_unchanged: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM sender_accounts WHERE workspace_id=$1 AND id=$2 AND provider='unipile' AND channel=$3 AND address=$4 AND credential_ref IS NOT DISTINCT FROM $5 AND ($6 = false OR NOT enabled))",
            )
            .bind(session.workspace_id)
            .bind(session.sender_id)
            .bind(&sender.channel)
            .bind(&sender.address)
            .bind(&sender.credential_ref)
            .bind(is_self_service && session.flow_type == "create")
            .fetch_one(&mut *tx)
            .await?;
            ensure!(sender_unchanged, "Sender changed during verification");

            let claimed = sqlx::query(
                "UPDATE unipile_connect_sessions SET completed_at=now(),provider_account_id=$3 WHERE workspace_id=$1 AND id=$2 AND completed_at IS NULL AND cancelled_at IS NULL AND expires_at>now()",
            )
            .bind(session.workspace_id)
            .bind(session.id)
            .bind(provider_account_id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            ensure!(
                claimed == 1,
                "Unipile connect session is no longer active or has expired"
            );

            let record: UnipileAccountRecord = if session.flow_type == "reconnect" {
                sqlx::query_as::<_, UnipileAccountRecord>(
                    r#"UPDATE unipile_accounts
                    SET provider_type=$4, status=$5, provider_status=$6, capabilities=$7,
                        last_error_code=NULL, last_error_detail=NULL,
                        reconnected_at=now(), last_synced_at=now(), disconnected_at=NULL, updated_at=now()
                    WHERE workspace_id=$1 AND sender_id=$2 AND provider_account_id=$3 AND status<>'deleted'
                      AND ($8 = false OR coalesce((capabilities->>'imported')::boolean, false) = false)
                    RETURNING *"#,
                )
                .bind(session.workspace_id)
                .bind(session.sender_id)
                .bind(provider_account_id)
                .bind(remote.account_type.trim().to_ascii_uppercase())
                .bind(status.as_str())
                .bind(&raw_status)
                .bind(&capabilities)
                .bind(is_self_service)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| anyhow!("Target Unipile account was deleted or unavailable"))?
            } else {
                let inserted = sqlx::query_as::<_, UnipileAccountRecord>(
                    r#"INSERT INTO unipile_accounts(
                        workspace_id, sender_id, provider_account_id, provider_type, status,
                        provider_status, capabilities, last_synced_at
                    ) VALUES($1,$2,$3,$4,$5,$6,$7,now())
                    RETURNING *"#,
                )
                .bind(session.workspace_id)
                .bind(session.sender_id)
                .bind(provider_account_id)
                .bind(remote.account_type.trim().to_ascii_uppercase())
                .bind(status.as_str())
                .bind(&raw_status)
                .bind(&capabilities)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| match &e {
                    sqlx::Error::Database(db_err) if db_err.is_unique_violation() => {
                        anyhow!("Unipile account is already bound or sender already has an active connection")
                    }
                    _ => e.into(),
                })?;
                invalidate_sender_plans(
                    &mut tx,
                    session.workspace_id,
                    event_actor,
                    session.sender_id,
                    "sender account connected",
                )
                .await?;
                inserted
            };

            // Cancel any superseded open connect/reconnect sessions for this sender.
            sqlx::query(
                "UPDATE unipile_connect_sessions SET cancelled_at=now() WHERE workspace_id=$1 AND sender_id=$2 AND id<>$3 AND completed_at IS NULL AND cancelled_at IS NULL",
            )
            .bind(session.workspace_id)
            .bind(session.sender_id)
            .bind(session.id)
            .execute(&mut *tx)
            .await?;

            let event_kind = if session.flow_type == "reconnect" {
                "unipile.account_reconnected"
            } else {
                "unipile.account_connected"
            };
            emit_event(
                &mut tx,
                session.workspace_id,
                event_actor,
                event_kind,
                None,
                json!({
                    "id": record.id,
                    "sender_id": record.sender_id,
                    "provider_account_id": record.provider_account_id,
                    "provider_type": record.provider_type,
                    "status": record.status,
                }),
            )
            .await?;
            Ok(record)
        }
        .await;
        match bound {
            Ok(record) => {
                tx.commit().await?;
                Ok(record)
            }
            Err(err) => {
                let _ = tx.rollback().await;
                Err(err)
            }
        }
    }

    /// Process a verified Hosted Auth `notify_url` callback payload (coordination entrypoint for
    /// separately written authenticated webhook callbacks such as integration).
    ///
    /// Callers MUST authenticate the incoming webhook request before calling this method, or call
    /// `handle_signed_hosted_auth_notify` / `handle_signed_hosted_auth_notify_with_allowlist`.
    #[allow(dead_code)] // Contract surface for webhook ingress integration (integration).
    pub async fn handle_hosted_auth_notify(
        db: &PgPool,
        client: &UnipileClient,
        payload: &HostedAuthNotifyPayload,
    ) -> Result<UnipileAccountRecord> {
        Self::complete_connect_from_verified_notify(db, client, None, None, None, None, payload)
            .await
    }

    /// Cryptographically verify a signed Unipile Hosted Auth notify callback against the client's
    /// server-configured webhook secret (`<ALIAS>_WEBHOOK_SECRET` or `COMET_UNIPILE_HOSTED_AUTH_SECRET`),
    /// then complete account binding with single-use session and verified sender-identity proof.
    #[allow(clippy::too_many_arguments)]
    pub async fn handle_signed_hosted_auth_notify(
        db: &PgPool,
        client: &UnipileClient,
        workspace_scope: Option<Uuid>,
        sender_scope: Option<Uuid>,
        actor_override: Option<Uuid>,
        expected_account_id: Option<&str>,
        signature_header: &str,
        raw_body: &[u8],
        now: DateTime<Utc>,
        max_skew_secs: i64,
    ) -> Result<UnipileAccountRecord> {
        let secret = client.config().webhook_secret().ok_or_else(|| {
            anyhow!(
                "Webhook signing secret (<ALIAS>_WEBHOOK_SECRET or COMET_UNIPILE_HOSTED_AUTH_SECRET) is not configured"
            )
        })?;
        // Verify cryptographic signature BEFORE parsing JSON or making any network call.
        verify_unipile_signature(secret, signature_header, raw_body, now, max_skew_secs)?;
        let parsed = parse_hosted_auth_notify_body(raw_body)?;
        ensure!(
            !parsed.account_blocked,
            "Hosted auth callback reports a locked or deleted Unipile account"
        );
        if let (Some(reported_scope), Some(expected_scope)) = (
            parsed.account_scope_id.as_deref(),
            client.config().account_scope_id(),
        ) {
            ensure!(
                reported_scope == expected_scope,
                "Hosted auth callback account_scope_id does not match the configured scope"
            );
        }
        if let Some(expected_id) = expected_account_id {
            ensure!(
                parsed.payload.account_id.trim() == expected_id.trim(),
                "provider_account_id does not match the signed Hosted Auth callback payload"
            );
        }
        Self::complete_connect_from_verified_notify(
            db,
            client,
            workspace_scope,
            sender_scope,
            actor_override,
            parsed.expected_flow,
            &parsed.payload,
        )
        .await
    }

    /// Resolve the target workspace & allowlisted client for a pending Hosted Auth notify callback
    /// from its `state_token` hash, verify `unipile-signature` BEFORE any Unipile API call, and
    /// complete binding via `handle_hosted_auth_notify` semantics.
    #[allow(dead_code)] // Contract surface for webhook ingress integration (integration).
    pub async fn handle_signed_hosted_auth_notify_with_allowlist(
        db: &PgPool,
        allowlist: &WorkspaceCredentialAllowlist,
        policy: DsnPolicy,
        signature_header: &str,
        raw_body: &[u8],
        now: DateTime<Utc>,
        max_skew_secs: i64,
    ) -> Result<UnipileAccountRecord> {
        Self::handle_signed_hosted_auth_notify_with_allowlist_and_lookup(
            db,
            allowlist,
            policy,
            signature_header,
            raw_body,
            now,
            max_skew_secs,
            |k| std::env::var(k).ok(),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn handle_signed_hosted_auth_notify_with_allowlist_and_lookup<F>(
        db: &PgPool,
        allowlist: &WorkspaceCredentialAllowlist,
        policy: DsnPolicy,
        signature_header: &str,
        raw_body: &[u8],
        now: DateTime<Utc>,
        max_skew_secs: i64,
        lookup: F,
    ) -> Result<UnipileAccountRecord>
    where
        F: Fn(&str) -> Option<String>,
    {
        ensure!(
            !signature_header.trim().is_empty(),
            "Missing unipile-signature header"
        );
        let untrusted = parse_hosted_auth_notify_body(raw_body)?;
        let state_token = untrusted.payload.name.trim();
        ensure!(
            !state_token.is_empty() && state_token.len() <= 200,
            "Invalid Hosted Auth state token"
        );
        let state_hash = Sha256::digest(state_token.as_bytes()).to_vec();
        let (workspace_id, sender_id): (Uuid, Uuid) = sqlx::query_as(
            "SELECT workspace_id,sender_id FROM unipile_connect_sessions WHERE state_hash=$1 AND completed_at IS NULL AND cancelled_at IS NULL AND expires_at>now()",
        )
        .bind(&state_hash)
        .fetch_optional(db)
        .await?
        .ok_or_else(|| anyhow!("Unknown, expired or completed Unipile connect session"))?;
        let client = resolve_sender_client_with_lookup(
            db,
            workspace_id,
            sender_id,
            allowlist,
            policy,
            lookup,
        )
        .await?;
        Self::handle_signed_hosted_auth_notify(
            db,
            &client,
            Some(workspace_id),
            Some(sender_id),
            None,
            None,
            signature_header,
            raw_body,
            now,
            max_skew_secs,
        )
        .await
    }

    /// Refresh an account's connection status and capabilities from Unipile (`GET /api/v1/accounts/{id}`).
    /// Fails closed if the remote account no longer matches the bound account id, sender channel,
    /// or verified sender identity: transitions `unipile_accounts` out of `ok`, clears stale
    /// verified identity, records the mismatch error, invalidates approved plans, and returns an error.
    pub async fn sync_account(
        db: &PgPool,
        client: &UnipileClient,
        workspace_id: Uuid,
        actor_id: Uuid,
        sender_id: Uuid,
    ) -> Result<UnipileAccountRecord> {
        let sender = load_unipile_sender(db, workspace_id, sender_id).await?;
        let current = sqlx::query_as::<_, UnipileAccountRecord>(
            "SELECT * FROM unipile_accounts WHERE workspace_id=$1 AND sender_id=$2 ORDER BY (disconnected_at IS NULL) DESC, updated_at DESC LIMIT 1",
        )
        .bind(workspace_id)
        .bind(sender_id)
        .fetch_optional(db)
        .await?
        .ok_or_else(|| anyhow!("No Unipile account is bound to this sender"))?;
        if is_self_service_credential_ref(sender.credential_ref.as_deref()) {
            ensure!(
                current.capabilities["imported"].as_bool() != Some(true),
                "Imported Unipile accounts cannot be synced via self-service onboarding"
            );
        }

        // Remote read outside DB transaction.
        let remote_result = client.get_account(&current.provider_account_id).await;

        struct SyncOutcome {
            next_status: AccountStatus,
            raw_status: String,
            capabilities: Value,
            provider_type: String,
            mark_disconnected: bool,
            error_code: Option<&'static str>,
            error_detail: Option<String>,
            invalidation_reason: Option<&'static str>,
            return_err: Option<anyhow::Error>,
        }

        let preserve_imported = current.capabilities["imported"].as_bool() == Some(true);
        let preserve_self_service = current.capabilities["self_service"].as_bool() == Some(true)
            || is_self_service_credential_ref(sender.credential_ref.as_deref());
        let apply_provenance = |caps: &mut Value| {
            if let Some(obj) = caps.as_object_mut() {
                if preserve_imported {
                    obj.insert("imported".into(), json!(true));
                }
                if preserve_self_service && !preserve_imported {
                    obj.insert("self_service".into(), json!(true));
                }
            }
        };

        let outcome = match remote_result {
            Ok(remote) => {
                let (st, raw, mut caps) = normalize_remote_account(&remote);
                apply_provenance(&mut caps);
                let is_deleted = st == AccountStatus::Deleted;
                let remote_type = {
                    let t = remote.account_type.trim().to_ascii_uppercase();
                    if t.is_empty() {
                        "UNKNOWN".to_owned()
                    } else {
                        t
                    }
                };
                if is_deleted {
                    if let Some(obj) = caps.as_object_mut() {
                        obj.remove("verified_identity");
                    }
                    SyncOutcome {
                        next_status: AccountStatus::Deleted,
                        raw_status: raw,
                        capabilities: caps,
                        provider_type: remote_type,
                        mark_disconnected: true,
                        error_code: None,
                        error_detail: None,
                        invalidation_reason: Some("sender account deleted at Unipile"),
                        return_err: None,
                    }
                } else if remote.id != current.provider_account_id {
                    let err = anyhow!("Unipile returned a different account id than requested");
                    let detail: String = err.to_string().chars().take(500).collect();
                    if let Some(obj) = caps.as_object_mut() {
                        obj.remove("verified_identity");
                        obj.remove("mailbox_hint");
                        obj.insert("identity_mismatch".into(), json!(true));
                    }
                    SyncOutcome {
                        next_status: AccountStatus::CredentialsRequired,
                        raw_status: raw,
                        capabilities: caps,
                        provider_type: remote_type,
                        mark_disconnected: false,
                        error_code: Some("sender_identity_mismatch"),
                        error_detail: Some(detail),
                        invalidation_reason: Some("sender identity mismatch at Unipile"),
                        return_err: Some(err),
                    }
                } else if !account_type_matches_channel(&sender.channel, &remote.account_type) {
                    let err = anyhow!(
                        "Synced account type '{}' does not match sender channel '{}'",
                        remote.account_type,
                        sender.channel
                    );
                    let detail: String = err.to_string().chars().take(500).collect();
                    if let Some(obj) = caps.as_object_mut() {
                        obj.remove("verified_identity");
                        obj.remove("mailbox_hint");
                    }
                    SyncOutcome {
                        next_status: AccountStatus::CredentialsRequired,
                        raw_status: raw,
                        capabilities: caps,
                        provider_type: remote_type,
                        mark_disconnected: false,
                        error_code: Some("provider_type_channel_mismatch"),
                        error_detail: Some(detail),
                        invalidation_reason: Some("sender account type mismatch at Unipile"),
                        return_err: Some(err),
                    }
                } else {
                    match verify_remote_account_identity_with_client(
                        client,
                        &sender.channel,
                        &sender.address,
                        &remote,
                    )
                    .await
                    {
                        ClientIdentityVerification::Verified(verified_identity) => {
                            if let Some(obj) = caps.as_object_mut() {
                                obj.insert("verified_identity".into(), json!(verified_identity));
                            }
                            SyncOutcome {
                                next_status: st,
                                raw_status: raw,
                                capabilities: caps,
                                provider_type: remote_type,
                                mark_disconnected: false,
                                error_code: None,
                                error_detail: None,
                                invalidation_reason: None,
                                return_err: None,
                            }
                        }
                        ClientIdentityVerification::TemporaryProviderError(err) => {
                            return Err(err.into());
                        }
                        ClientIdentityVerification::IdentityError(err) => {
                            let detail: String = err.to_string().chars().take(500).collect();
                            if let Some(obj) = caps.as_object_mut() {
                                obj.remove("verified_identity");
                                obj.remove("mailbox_hint");
                                obj.insert("identity_mismatch".into(), json!(true));
                            }
                            SyncOutcome {
                                next_status: AccountStatus::CredentialsRequired,
                                raw_status: raw,
                                capabilities: caps,
                                provider_type: remote_type,
                                mark_disconnected: false,
                                error_code: Some("sender_identity_mismatch"),
                                error_detail: Some(detail),
                                invalidation_reason: Some("sender identity mismatch at Unipile"),
                                return_err: Some(err),
                            }
                        }
                    }
                }
            }
            Err(ProviderCallError::Permanent {
                http_status: 403,
                ref code,
                ..
            }) if code == "api/scope_mismatch" => {
                let err = anyhow!(
                    "Synced Unipile V2 account no longer belongs to the configured account scope"
                );
                let detail: String = err.to_string().chars().take(500).collect();
                let mut caps = current.capabilities.clone();
                if let Some(obj) = caps.as_object_mut() {
                    obj.remove("verified_identity");
                    obj.remove("mailbox_hint");
                    obj.insert("identity_mismatch".into(), json!(true));
                }
                SyncOutcome {
                    next_status: AccountStatus::CredentialsRequired,
                    raw_status: "SCOPE_MISMATCH".to_owned(),
                    capabilities: caps,
                    provider_type: current.provider_type.clone(),
                    mark_disconnected: false,
                    error_code: Some("account_scope_mismatch"),
                    error_detail: Some(detail),
                    invalidation_reason: Some("sender account scope mismatch at Unipile"),
                    return_err: Some(err),
                }
            }
            Err(ProviderCallError::Permanent {
                http_status: 404, ..
            }) => {
                let mut caps = current.capabilities.clone();
                if let Some(obj) = caps.as_object_mut() {
                    obj.remove("verified_identity");
                }
                SyncOutcome {
                    next_status: AccountStatus::Deleted,
                    raw_status: "DELETED".to_owned(),
                    capabilities: caps,
                    provider_type: current.provider_type.clone(),
                    mark_disconnected: true,
                    error_code: None,
                    error_detail: None,
                    invalidation_reason: Some("sender account deleted at Unipile"),
                    return_err: None,
                }
            }
            Err(err) => return Err(err.into()),
        };

        let mut tx = db.begin().await?;
        let synced: Result<UnipileAccountRecord> = async {
            workspace_lock(&mut tx, workspace_id).await?;
            // Re-check live disconnected_at under the workspace lock so sync never clears an explicit disconnect.
            let preserve_disconnect: bool = sqlx::query_scalar(
                "SELECT disconnected_at IS NOT NULL FROM unipile_accounts WHERE workspace_id=$1 AND id=$2",
            )
            .bind(workspace_id)
            .bind(current.id)
            .fetch_one(&mut *tx)
            .await?;
            let effective_status =
                if preserve_disconnect && outcome.next_status != AccountStatus::Deleted {
                    AccountStatus::Disconnected
                } else {
                    outcome.next_status
                };
            let record = sqlx::query_as::<_, UnipileAccountRecord>(
                r#"UPDATE unipile_accounts
                SET provider_type=$3, status=$4, provider_status=$5, capabilities=$6,
                    last_synced_at=now(),
                    disconnected_at=CASE WHEN $7 THEN coalesce(disconnected_at, now()) ELSE disconnected_at END,
                    last_error_code=CASE
                        WHEN $8::text IS NOT NULL THEN $8
                        WHEN $4='ok' THEN NULL
                        WHEN last_error_code IN ('sender_identity_mismatch','provider_type_channel_mismatch','account_scope_mismatch') THEN NULL
                        ELSE last_error_code
                    END,
                    last_error_detail=CASE
                        WHEN $8::text IS NOT NULL THEN $9
                        WHEN $4='ok' THEN NULL
                        WHEN last_error_code IN ('sender_identity_mismatch','provider_type_channel_mismatch','account_scope_mismatch') THEN NULL
                        ELSE last_error_detail
                    END,
                    updated_at=now()
                WHERE workspace_id=$1 AND id=$2
                RETURNING *"#,
            )
            .bind(workspace_id)
            .bind(current.id)
            .bind(&outcome.provider_type)
            .bind(effective_status.as_str())
            .bind(&outcome.raw_status)
            .bind(&outcome.capabilities)
            .bind(outcome.mark_disconnected)
            .bind(outcome.error_code)
            .bind(outcome.error_detail.as_deref())
            .fetch_one(&mut *tx)
            .await?;

            if outcome.mark_disconnected {
                sqlx::query(
                    "UPDATE unipile_connect_sessions SET cancelled_at=now() WHERE workspace_id=$1 AND sender_id=$2 AND flow_type='reconnect' AND target_provider_account_id=$3 AND completed_at IS NULL AND cancelled_at IS NULL",
                )
                .bind(workspace_id)
                .bind(sender_id)
                .bind(&record.provider_account_id)
                .execute(&mut *tx)
                .await?;
            }
            if let Some(reason) = outcome.invalidation_reason {
                invalidate_sender_plans(&mut tx, workspace_id, actor_id, sender_id, reason).await?;
            }
            emit_event(
                &mut tx,
                workspace_id,
                actor_id,
                "unipile.account_synced",
                None,
                json!({
                    "id": record.id,
                    "sender_id": record.sender_id,
                    "provider_account_id": record.provider_account_id,
                    "status": record.status,
                    "provider_status": record.provider_status,
                    "error_code": record.last_error_code,
                }),
            )
            .await?;
            Ok(record)
        }
        .await;
        match synced {
            Ok(record) => {
                tx.commit().await?;
                if let Some(err) = outcome.return_err {
                    Err(err)
                } else {
                    Ok(record)
                }
            }
            Err(err) => {
                let _ = tx.rollback().await;
                Err(err)
            }
        }
    }

    /// Disconnect a workspace sender's active Unipile account, optionally revoking/deleting it at
    /// Unipile first, cancelling open connect sessions and invalidating approved plans using it.
    pub async fn disconnect_account(
        db: &PgPool,
        client: Option<&UnipileClient>,
        workspace_id: Uuid,
        actor_id: Uuid,
        sender_id: Uuid,
        revoke_remote: bool,
        revoke_provider_session: bool,
    ) -> Result<UnipileAccountRecord> {
        load_unipile_sender(db, workspace_id, sender_id).await?;
        let active = sqlx::query_as::<_, UnipileAccountRecord>(
            "SELECT * FROM unipile_accounts WHERE workspace_id=$1 AND sender_id=$2 AND disconnected_at IS NULL",
        )
        .bind(workspace_id)
        .bind(sender_id)
        .fetch_optional(db)
        .await?
        .ok_or_else(|| anyhow!("No active Unipile account is bound to this sender"))?;

        let mut remote_outcome = "local_only";
        if revoke_remote {
            let http_client = client
                .ok_or_else(|| anyhow!("Unipile client is required when revoke_remote is true"))?;
            // Defense in depth for scoped V2 clients: verify the target account still belongs to
            // the configured account scope before calling DELETE /v2/accounts/{id}.
            let already_absent =
                if http_client.is_v2() && http_client.config().account_scope_id().is_some() {
                    match http_client.get_account(&active.provider_account_id).await {
                        Ok(remote) => {
                            ensure!(
                                remote.id == active.provider_account_id,
                                "Unipile returned a different account id than requested"
                            );
                            false
                        }
                        Err(ProviderCallError::Permanent {
                            http_status: 404, ..
                        }) => true,
                        Err(err) => return Err(err.into()),
                    }
                } else {
                    false
                };
            if already_absent {
                remote_outcome = "already_absent";
            } else {
                match http_client
                    .delete_account(&active.provider_account_id, revoke_provider_session)
                    .await?
                {
                    DeleteAccountOutcome::Deleted => remote_outcome = "deleted",
                    DeleteAccountOutcome::AlreadyAbsent => remote_outcome = "already_absent",
                }
            }
        }

        let next_status = if revoke_remote {
            AccountStatus::Deleted
        } else {
            AccountStatus::Disconnected
        };

        let mut tx = db.begin().await?;
        let disconnected: Result<UnipileAccountRecord> = async {
            workspace_lock(&mut tx, workspace_id).await?;
            let record = sqlx::query_as::<_, UnipileAccountRecord>(
                "UPDATE unipile_accounts SET status=$3, disconnected_at=now(), updated_at=now() WHERE workspace_id=$1 AND id=$2 AND disconnected_at IS NULL RETURNING *",
            )
            .bind(workspace_id)
            .bind(active.id)
            .bind(next_status.as_str())
            .fetch_one(&mut *tx)
            .await?;

            sqlx::query(
                "UPDATE unipile_connect_sessions SET cancelled_at=now() WHERE workspace_id=$1 AND sender_id=$2 AND completed_at IS NULL AND cancelled_at IS NULL",
            )
            .bind(workspace_id)
            .bind(sender_id)
            .execute(&mut *tx)
            .await?;

            invalidate_sender_plans(
                &mut tx,
                workspace_id,
                actor_id,
                sender_id,
                "sender disconnected",
            )
            .await?;

            emit_event(
                &mut tx,
                workspace_id,
                actor_id,
                "unipile.account_disconnected",
                None,
                json!({
                    "id": record.id,
                    "sender_id": record.sender_id,
                    "provider_account_id": record.provider_account_id,
                    "status": record.status,
                    "remote_outcome": remote_outcome,
                }),
            )
            .await?;
            Ok(record)
        }
        .await;
        match disconnected {
            Ok(record) => {
                tx.commit().await?;
                Ok(record)
            }
            Err(err) => {
                let _ = tx.rollback().await;
                Err(err)
            }
        }
    }

    /// Apply a verified Unipile `AccountStatus` webhook event to the matching `unipile_accounts` row.
    /// Never re-enables an account that an owner explicitly disconnected or deleted.
    #[allow(dead_code)]
    pub async fn apply_account_status_webhook(
        db: &PgPool,
        payload: &AccountStatusWebhook,
    ) -> Result<Option<UnipileAccountRecord>> {
        let Some((workspace_id, account_id)) = sqlx::query_as::<_, (Uuid, Uuid)>(
            "SELECT workspace_id, id FROM unipile_accounts WHERE provider_account_id=$1",
        )
        .bind(payload.account_id.trim())
        .fetch_optional(db)
        .await?
        else {
            return Ok(None);
        };

        let incoming = AccountStatus::from_unipile_status(&payload.status);
        let raw_status = payload.status.trim().to_ascii_uppercase();

        let mut tx = db.begin().await?;
        let applied: Result<Option<UnipileAccountRecord>> = async {
            workspace_lock(&mut tx, workspace_id).await?;
            let Some(existing) = sqlx::query_as::<_, UnipileAccountRecord>(
                "SELECT * FROM unipile_accounts WHERE workspace_id=$1 AND id=$2",
            )
            .bind(workspace_id)
            .bind(account_id)
            .fetch_optional(&mut *tx)
            .await?
            else {
                return Ok(None);
            };

            if let Some(acct_type) = payload
                .account_type
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let channel: String = sqlx::query_scalar(
                    "SELECT channel FROM sender_accounts WHERE workspace_id=$1 AND id=$2",
                )
                .bind(existing.workspace_id)
                .bind(existing.sender_id)
                .fetch_one(&mut *tx)
                .await?;
                if !account_type_matches_channel(&channel, acct_type) {
                    return Ok(Some(existing));
                }
            }

            // Never allow an unsolicited webhook to undo an explicit owner disconnect.
            if (existing.disconnected_at.is_some() && incoming != AccountStatus::Deleted) || existing.blocks_identity_promotion(incoming) {
                return Ok(Some(existing));
            }
            if existing.status == "ok" && raw_status == "CREATION_SUCCESS" {
                return Ok(Some(existing));
            }
            if existing.status == incoming.as_str()
                && (existing.provider_status == raw_status || incoming == AccountStatus::Deleted)
            {
                return Ok(Some(existing));
            }

            let mark_disconnected = incoming == AccountStatus::Deleted;
            let is_reconnect = raw_status == "RECONNECTED";
            let record = sqlx::query_as::<_, UnipileAccountRecord>(
                r#"UPDATE unipile_accounts
                SET status=$3, provider_status=$4,
                    disconnected_at=CASE WHEN $5 THEN coalesce(disconnected_at, now()) ELSE disconnected_at END,
                    reconnected_at=CASE WHEN $6 THEN now() ELSE reconnected_at END,
                    last_synced_at=now(),
                    last_error_code=CASE WHEN $3='ok' THEN NULL ELSE last_error_code END,
                    last_error_detail=CASE WHEN $3='ok' THEN NULL ELSE last_error_detail END,
                    updated_at=now()
                WHERE workspace_id=$1 AND id=$2
                RETURNING *"#,
            )
            .bind(existing.workspace_id)
            .bind(existing.id)
            .bind(incoming.as_str())
            .bind(&raw_status)
            .bind(mark_disconnected)
            .bind(is_reconnect)
            .fetch_one(&mut *tx)
            .await?;

            if mark_disconnected {
                sqlx::query(
                    "UPDATE unipile_connect_sessions SET cancelled_at=now() WHERE workspace_id=$1 AND sender_id=$2 AND flow_type='reconnect' AND target_provider_account_id=$3 AND completed_at IS NULL AND cancelled_at IS NULL",
                )
                .bind(existing.workspace_id)
                .bind(existing.sender_id)
                .bind(&existing.provider_account_id)
                .execute(&mut *tx)
                .await?;
            }

            let owner_id: Option<Uuid> = sqlx::query_scalar(
                "SELECT id FROM actors WHERE workspace_id=$1 AND human ORDER BY id LIMIT 1",
            )
            .bind(existing.workspace_id)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(actor_id) = owner_id {
                if mark_disconnected {
                    invalidate_sender_plans(
                        &mut tx,
                        existing.workspace_id,
                        actor_id,
                        existing.sender_id,
                        "sender account deleted at Unipile",
                    )
                    .await?;
                }
                emit_event(
                    &mut tx,
                    existing.workspace_id,
                    actor_id,
                    "unipile.account_status_changed",
                    None,
                    json!({
                        "id": record.id,
                        "sender_id": record.sender_id,
                        "provider_account_id": record.provider_account_id,
                        "status": record.status,
                        "provider_status": record.provider_status,
                    }),
                )
                .await?;
            }
            Ok(Some(record))
        }
        .await;
        match applied {
            Ok(record) => {
                tx.commit().await?;
                Ok(record)
            }
            Err(err) => {
                let _ = tx.rollback().await;
                Err(err)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Narrow typed outbound adapter (integration contract for delivery worker)
// ---------------------------------------------------------------------------

/// Runtime safety gate layered on top of PostgreSQL's `live_providers_disabled` constraint.
#[allow(dead_code)] // Contract surface for delivery worker delivery worker and contract tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveDeliveryGate {
    /// Default in this release: refuses all outbound calls.
    Disabled,
    /// Sandbox/contract test mode: permits outbound calls ONLY to loopback mock providers
    /// (`DsnPolicy::LoopbackHttpOnly`). Refuses any non-loopback target.
    SimulatedLoopbackOnly,
    /// Future authorized live mode: requires `sender_accounts.enabled = true`, connected
    /// `unipile_accounts.status = 'ok'`, `DsnPolicy::ProductionHttpsOnly`, and explicit
    /// `COMET_UNIPILE_LIVE_DELIVERY=enabled` server authorization.
    AuthorizedLive,
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkedinApiFlavor {
    Classic,
    SalesNavigator,
    Recruiter,
}

impl LinkedinApiFlavor {
    fn as_unipile_str(self) -> &'static str {
        match self {
            Self::Classic => "classic",
            Self::SalesNavigator => "sales_navigator",
            Self::Recruiter => "recruiter",
        }
    }
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct EmailMessage {
    pub to_email: String,
    pub to_name: Option<String>,
    pub subject: String,
    pub body: String,
    pub reply_to_message_id: Option<String>,
    pub from_alias: Option<String>,
    pub extra_headers: Vec<(String, String)>,
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct NewsletterRecipientEmail {
    pub topic: String,
    pub edition_id: Option<Uuid>,
    pub to_email: String,
    pub to_name: Option<String>,
    pub subject: String,
    pub body: String,
    pub recipient_batch_size: u32,
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct LinkedinMessage {
    pub recipient: String,
    pub existing_chat_id: Option<String>,
    pub body: String,
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct LinkedinInmail {
    pub recipient: String,
    pub subject: String,
    pub body: String,
    pub linkedin_api: Option<LinkedinApiFlavor>,
}

/// Narrow typed outbound operation vocabulary.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub enum OutboundPayload {
    Email(EmailMessage),
    EmailNewsletterRecipient(NewsletterRecipientEmail),
    LinkedinMessage(LinkedinMessage),
    LinkedinInmail(LinkedinInmail),
    /// Explicit unsupported variant so callers requesting native LinkedIn newsletters receive a
    /// structured capability refusal rather than silently falling back to posts or DMs.
    LinkedinNewsletterUnsupported {
        topic: String,
    },
}

/// Narrow typed request passed by a future delivery worker (delivery worker) to `UnipileOutboundAdapter`.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct OutboundRequest {
    /// Stable deterministic correlation ID (1–128 chars), scoped to `workspace_id`.
    pub correlation_id: String,
    pub sender_id: Uuid,
    pub action_id: Option<Uuid>,
    pub payload: OutboundPayload,
}

/// Persisted provider outbound identifiers returned by Unipile on accepted sends.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboundIds {
    pub provider_message_id: Option<String>,
    pub provider_chat_id: Option<String>,
    pub provider_tracking_id: Option<String>,
    pub provider_immutable_id: Option<String>,
}

impl OutboundIds {
    pub fn has_any(&self) -> bool {
        self.provider_message_id.is_some()
            || self.provider_chat_id.is_some()
            || self.provider_tracking_id.is_some()
            || self.provider_immutable_id.is_some()
    }
}

/// Exhaustive outcome enum returned by `UnipileOutboundAdapter::deliver`.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum DeliveryOutcome {
    Sent {
        delivery_id: Uuid,
        correlation_id: String,
        replayed: bool,
        outbound_ids: OutboundIds,
        attempt_count: i32,
    },
    LiveDeliveryDisabled {
        reason: String,
    },
    UnsupportedCapability {
        action: String,
        reason: String,
    },
    AlreadyInFlight {
        delivery_id: Uuid,
        correlation_id: String,
        attempt_count: i32,
    },
    Throttled {
        delivery_id: Uuid,
        correlation_id: String,
        retry_after_at: DateTime<Utc>,
        code: String,
        detail: String,
        attempt_count: i32,
    },
    Disconnected {
        delivery_id: Option<Uuid>,
        correlation_id: String,
        account_status: AccountStatus,
        code: String,
        detail: String,
    },
    TransientFailure {
        delivery_id: Uuid,
        correlation_id: String,
        code: String,
        detail: String,
        retry_after_at: Option<DateTime<Utc>>,
        attempt_count: i32,
    },
    PermanentFailure {
        delivery_id: Option<Uuid>,
        correlation_id: String,
        http_status: Option<u16>,
        code: String,
        detail: String,
    },
    Uncertain {
        delivery_id: Uuid,
        correlation_id: String,
        http_status: Option<u16>,
        code: String,
        detail: String,
        reconcilable: bool,
        attempt_count: i32,
    },
}

/// Exhaustive outcome enum returned by `UnipileOutboundAdapter::reconcile`.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ReconcileOutcome {
    ConfirmedSent {
        delivery_id: Uuid,
        correlation_id: String,
        outbound_ids: OutboundIds,
    },
    AlreadyResolved {
        delivery_id: Uuid,
        correlation_id: String,
        status: String,
        outbound_ids: OutboundIds,
    },
    StillUncertain {
        delivery_id: Uuid,
        correlation_id: String,
        reason: String,
    },
    RetryReconcileLater {
        delivery_id: Uuid,
        correlation_id: String,
        code: String,
        detail: String,
        retry_after_at: Option<DateTime<Utc>>,
    },
}

#[derive(sqlx::FromRow)]
struct DeliveryRow {
    id: Uuid,
    correlation_id: String,
    sender_id: Uuid,
    unipile_account_id: Option<Uuid>,
    provider_account_id: String,
    channel: String,
    operation: String,
    recipient: String,
    recipient_provider_id: Option<String>,
    subject: String,
    body_sha256: Vec<u8>,
    status: String,
    attempt_count: i32,
    provider_message_id: Option<String>,
    provider_chat_id: Option<String>,
    provider_tracking_id: Option<String>,
    provider_immutable_id: Option<String>,
    http_status: Option<i16>,
    error_code: Option<String>,
    error_detail: Option<String>,
    retry_after_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
}

impl DeliveryRow {
    fn outbound_ids(&self) -> OutboundIds {
        OutboundIds {
            provider_message_id: self.provider_message_id.clone(),
            provider_chat_id: self.provider_chat_id.clone(),
            provider_tracking_id: self.provider_tracking_id.clone(),
            provider_immutable_id: self.provider_immutable_id.clone(),
        }
    }
}

/// Narrow typed outbound delivery adapter with stable correlation IDs, persisted outbound IDs,
/// explicit capability gating and uncertain-result reconciliation without blind resends.
#[allow(dead_code)] // Contract surface for delivery worker delivery worker and contract tests.
pub struct UnipileOutboundAdapter {
    db: PgPool,
    gate: LiveDeliveryGate,
    allowlist: Option<WorkspaceCredentialAllowlist>,
}

#[allow(dead_code)]
impl UnipileOutboundAdapter {
    pub fn new(db: PgPool, gate: LiveDeliveryGate) -> Self {
        Self {
            db,
            gate,
            allowlist: None,
        }
    }

    pub fn with_allowlist(mut self, allowlist: WorkspaceCredentialAllowlist) -> Self {
        self.allowlist = Some(allowlist);
        self
    }

    /// Inspect a sender's readiness and explicit capabilities in `workspace_id`.
    pub async fn inspect_readiness(
        &self,
        workspace_id: Uuid,
        sender_id: Uuid,
    ) -> Result<SenderReadiness> {
        let sender = sqlx::query_as::<_, SenderRow>(
            "SELECT id,channel,address,provider,credential_ref,enabled FROM sender_accounts WHERE workspace_id=$1 AND id=$2",
        )
        .bind(workspace_id)
        .bind(sender_id)
        .fetch_one(&self.db)
        .await?;
        let account = sqlx::query_as::<_, UnipileAccountRecord>(
            "SELECT * FROM unipile_accounts WHERE workspace_id=$1 AND sender_id=$2 ORDER BY (disconnected_at IS NULL) DESC, updated_at DESC LIMIT 1",
        )
        .bind(workspace_id)
        .bind(sender_id)
        .fetch_optional(&self.db)
        .await?;
        let snap = account.as_ref().map(UnipileAccountRecord::snapshot);
        let env_allowlist = self
            .allowlist
            .clone()
            .or_else(|| workspace_allowlist_from_env().ok());
        let cred_status = evaluate_credential_status(
            workspace_id,
            sender.credential_ref.as_deref(),
            env_allowlist.as_ref(),
        );
        Ok(compute_sender_readiness_for_sender(
            workspace_id,
            sender.id,
            &sender.channel,
            &sender.provider,
            &sender.address,
            sender.enabled,
            cred_status,
            snap.as_ref(),
        ))
    }

    /// Deliver one authorized message through Unipile with idempotent `correlation_id` tracking.
    ///
    /// Guarantees:
    /// - Never sends when `LiveDeliveryGate::Disabled` or when `sender_accounts.enabled = false`
    ///   under `AuthorizedLive`.
    /// - Never performs a blind resend when `correlation_id` is `sent`, `in_flight`, `uncertain`,
    ///   `permanent_failure`, or still inside a `throttled` backoff window.
    /// - Never holds a database transaction during HTTP calls.
    pub async fn deliver(
        &self,
        workspace_id: Uuid,
        client: &UnipileClient,
        req: OutboundRequest,
    ) -> Result<DeliveryOutcome> {
        let correlation_id = req.correlation_id.trim();
        ensure!(
            !correlation_id.is_empty()
                && correlation_id.len() <= 128
                && !correlation_id.bytes().any(|b| b <= 0x20 || b == 0x7f),
            "correlation_id must be 1–128 printable ASCII/UTF-8 bytes without whitespace"
        );

        // 1. Explicit unsupported capability checks before touching DB or network.
        let normalized = match validate_outbound_payload(correlation_id, &req.payload) {
            Ok(p) => p,
            Err(early_outcome) => return Ok(*early_outcome),
        };

        // 2. Runtime live-delivery safety gate.
        match self.gate {
            LiveDeliveryGate::Disabled => {
                return Ok(DeliveryOutcome::LiveDeliveryDisabled {
                    reason: "Live Unipile delivery is disabled in this release (live_providers_disabled).".into(),
                });
            }
            LiveDeliveryGate::SimulatedLoopbackOnly => {
                ensure!(
                    client.config().policy() == DsnPolicy::LoopbackHttpOnly
                        && client.config().is_loopback(),
                    "SimulatedLoopbackOnly gate refuses non-loopback Unipile clients"
                );
            }
            LiveDeliveryGate::AuthorizedLive => {
                ensure!(
                    client.config().policy() == DsnPolicy::ProductionHttpsOnly
                        && !client.config().is_loopback(),
                    "AuthorizedLive gate requires ProductionHttpsOnly Unipile config"
                );
                if !crate::live::v2() {
                    return Ok(DeliveryOutcome::LiveDeliveryDisabled {
                        reason: "COMET_UNIPILE_V2=1 is required on the server for live Unipile V2 sends."
                            .into(),
                    });
                }
                ensure!(
                    client.config().dsn_base() == crate::live::PRODUCTION_V2_DSN,
                    "AuthorizedLive V2 gate requires Production V2 DSN {}",
                    crate::live::PRODUCTION_V2_DSN
                );
                if !crate::live::enabled() {
                    return Ok(DeliveryOutcome::LiveDeliveryDisabled {
                        reason: "COMET_UNIPILE_LIVE_DELIVERY=enabled, COMET_UNIPILE_V2=1, and valid COMET_UNIPILE_TEST_ROUTES are required on the server for live sends."
                            .into(),
                    });
                }
                if !crate::live::allowed(
                    workspace_id,
                    req.sender_id,
                    normalized.channel,
                    &normalized.recipient,
                ) {
                    return Ok(DeliveryOutcome::LiveDeliveryDisabled {
                        reason: "Exact (workspace_id, sender_id, channel, recipient) route is not authorized in COMET_UNIPILE_TEST_ROUTES."
                            .into(),
                    });
                }
                if normalized.channel == "linkedin" && !linkedin_authorized() {
                    return Ok(DeliveryOutcome::LiveDeliveryDisabled {
                        reason: format!(
                            "{LINKEDIN_AUTHORIZED_ENV}=enabled is required on the server for live LinkedIn sends."
                        ),
                    });
                }
            }
        }
        if normalized.operation == "linkedin_inmail"
            && (self.gate == LiveDeliveryGate::AuthorizedLive || client.is_v2())
            && !linkedin_inmail_authorized()
        {
            return Ok(DeliveryOutcome::LiveDeliveryDisabled {
                reason: format!(
                    "{LINKEDIN_INMAIL_ENV}=enabled is required on the server for LinkedIn InMail sends; InMail credits are never auto-spent from a message subject."
                ),
            });
        }

        // 3. Short tx #1: verify sender, active account, capability and idempotency/in-flight slot.
        // Always explicitly commit or rollback so pg_advisory_xact_lock never lingers on a pooled connection.
        enum ReserveSlot {
            Early(Box<DeliveryOutcome>),
            Proceed {
                account_id: Uuid,
                provider_account_id: String,
                delivery_id: Uuid,
                attempt_count: i32,
                cached_recipient_pid: Option<String>,
                known_thread_ids: Vec<String>,
            },
        }

        let mut tx = self.db.begin().await?;
        let reserved: Result<ReserveSlot> = async {
            workspace_lock(&mut tx, workspace_id).await?;

            let sender = sqlx::query_as::<_, SenderRow>(
                "SELECT id,channel,address,provider,credential_ref,enabled FROM sender_accounts WHERE workspace_id=$1 AND id=$2",
            )
            .bind(workspace_id)
            .bind(req.sender_id)
            .fetch_optional(&mut *tx)
            .await?;
            let Some(sender) = sender else {
                return Ok(ReserveSlot::Early(Box::new(DeliveryOutcome::PermanentFailure {
                    delivery_id: None,
                    correlation_id: correlation_id.to_owned(),
                    http_status: None,
                    code: "sender_not_found".into(),
                    detail: "Sender does not exist in this workspace.".into(),
                })));
            };
            if sender.provider != "unipile" {
                return Ok(ReserveSlot::Early(Box::new(
                    DeliveryOutcome::UnsupportedCapability {
                        action: normalized.operation.to_owned(),
                        reason: "Sender does not use the Unipile provider.".into(),
                    },
                )));
            }
            if sender.channel != normalized.channel {
                return Ok(ReserveSlot::Early(Box::new(
                    DeliveryOutcome::UnsupportedCapability {
                        action: normalized.operation.to_owned(),
                        reason: format!(
                            "Sender channel '{}' cannot execute '{}' ({}).",
                            sender.channel, normalized.operation, normalized.channel
                        ),
                    },
                )));
            }
            if self.gate == LiveDeliveryGate::AuthorizedLive && !sender.enabled {
                return Ok(ReserveSlot::Early(Box::new(
                    DeliveryOutcome::LiveDeliveryDisabled {
                        reason: "Sender is disabled (live_providers_disabled constraint or owner toggle)."
                            .into(),
                    },
                )));
            }
            if self.gate == LiveDeliveryGate::AuthorizedLive && normalized.channel == "linkedin" {
                let Some(action_id) = req.action_id else {
                    return Ok(ReserveSlot::Early(Box::new(
                        DeliveryOutcome::LiveDeliveryDisabled {
                            reason: "human approval required for linkedin delivery".into(),
                        },
                    )));
                };
                if let Err(reason) = verify_linkedin_human_approval(
                    &mut tx,
                    workspace_id,
                    req.sender_id,
                    action_id,
                )
                .await
                {
                    return Ok(ReserveSlot::Early(Box::new(
                        DeliveryOutcome::LiveDeliveryDisabled { reason },
                    )));
                }
            }
            let Some(cred_ref) = sender.credential_ref.as_deref() else {
                return Ok(ReserveSlot::Early(Box::new(DeliveryOutcome::PermanentFailure {
                    delivery_id: None,
                    correlation_id: correlation_id.to_owned(),
                    http_status: None,
                    code: "credential_ref_missing".into(),
                    detail: "Sender has no server-side credential_ref configured.".into(),
                })));
            };
            let is_self_service = is_self_service_credential_ref(Some(cred_ref));
            let expected_self_service_scope = if is_self_service {
                if sender.channel != "email" {
                    return Ok(ReserveSlot::Early(Box::new(
                        DeliveryOutcome::UnsupportedCapability {
                            action: normalized.operation.to_owned(),
                            reason: "Self-service Unipile mailbox setup supports email senders only."
                                .into(),
                        },
                    )));
                }
                if self.gate == LiveDeliveryGate::AuthorizedLive {
                    if !crate::live::self_service_mailboxes() {
                        return Ok(ReserveSlot::Early(Box::new(
                            DeliveryOutcome::PermanentFailure {
                                delivery_id: None,
                                correlation_id: correlation_id.to_owned(),
                                http_status: None,
                                code: "self_service_mailbox_disabled".into(),
                                detail: "Self-service Unipile mailbox onboarding is disabled on this server."
                                    .into(),
                            },
                        )));
                    }
                    let Some(ss_cfg) =
                        self_service_config_from_env(DsnPolicy::ProductionHttpsOnly)
                            .ok()
                            .flatten()
                    else {
                        return Ok(ReserveSlot::Early(Box::new(
                            DeliveryOutcome::PermanentFailure {
                                delivery_id: None,
                                correlation_id: correlation_id.to_owned(),
                                http_status: None,
                                code: "self_service_mailbox_disabled".into(),
                                detail: "Self-service Unipile mailbox onboarding is not configured on this server."
                                    .into(),
                            },
                        )));
                    };
                    if client.config().account_scope_id() != Some(ss_cfg.account_scope_id()) {
                        return Ok(ReserveSlot::Early(Box::new(
                            DeliveryOutcome::PermanentFailure {
                                delivery_id: None,
                                correlation_id: correlation_id.to_owned(),
                                http_status: None,
                                code: "account_scope_mismatch".into(),
                                detail: "Unipile client scope does not match configured self-service scope."
                                    .into(),
                            },
                        )));
                    }
                    Some(ss_cfg.account_scope_id().to_owned())
                } else {
                    client.config().account_scope_id().map(str::to_owned)
                }
            } else {
                if parse_unipile_credential_alias(cred_ref).is_err() {
                    return Ok(ReserveSlot::Early(Box::new(DeliveryOutcome::PermanentFailure {
                        delivery_id: None,
                        correlation_id: correlation_id.to_owned(),
                        http_status: None,
                        code: "credential_ref_not_unipile_alias".into(),
                        detail: "Sender credential_ref must use a dedicated env:UNIPILE_<ALIAS> alias."
                            .into(),
                    })));
                }
                if let Some(allowlist) = &self.allowlist {
                    if allowlist.authorize(workspace_id, cred_ref).is_err() {
                        return Ok(ReserveSlot::Early(Box::new(DeliveryOutcome::PermanentFailure {
                            delivery_id: None,
                            correlation_id: correlation_id.to_owned(),
                            http_status: None,
                            code: "credential_ref_not_allowlisted".into(),
                            detail: "Credential alias is not authorized for this workspace.".into(),
                        })));
                    }
                } else if self.gate == LiveDeliveryGate::AuthorizedLive {
                    let env_allowlist = workspace_allowlist_from_env().ok();
                    if env_allowlist
                        .as_ref()
                        .is_none_or(|a| a.authorize(workspace_id, cred_ref).is_err())
                    {
                        return Ok(ReserveSlot::Early(Box::new(DeliveryOutcome::PermanentFailure {
                            delivery_id: None,
                            correlation_id: correlation_id.to_owned(),
                            http_status: None,
                            code: "credential_ref_not_allowlisted".into(),
                            detail: "Credential alias is not authorized for this workspace on the server."
                                .into(),
                        })));
                    }
                }
                None
            };

            let account = sqlx::query_as::<_, UnipileAccountRecord>(
                "SELECT * FROM unipile_accounts WHERE workspace_id=$1 AND sender_id=$2 AND disconnected_at IS NULL",
            )
            .bind(workspace_id)
            .bind(req.sender_id)
            .fetch_optional(&mut *tx)
            .await?;

            let existing = sqlx::query_as::<_, DeliveryRow>(
                "SELECT id,correlation_id,sender_id,unipile_account_id,provider_account_id,channel,operation,recipient,recipient_provider_id,subject,body_sha256,status,attempt_count,provider_message_id,provider_chat_id,provider_tracking_id,provider_immutable_id,http_status,error_code,error_detail,retry_after_at,created_at FROM unipile_deliveries WHERE workspace_id=$1 AND correlation_id=$2",
            )
            .bind(workspace_id)
            .bind(correlation_id)
            .fetch_optional(&mut *tx)
            .await?;

            // Check existing correlation row FIRST so replays of `sent`/`uncertain`/`in_flight`
            // return deterministically even if the account was later disconnected.
            if let Some(prev) = &existing {
                if prev.sender_id != req.sender_id
                    || prev.channel != normalized.channel
                    || prev.operation != normalized.operation
                    || prev.recipient != normalized.recipient
                    || prev.subject != normalized.subject
                    || prev.body_sha256 != normalized.body_sha256
                {
                    return Ok(ReserveSlot::Early(Box::new(DeliveryOutcome::PermanentFailure {
                        delivery_id: Some(prev.id),
                        correlation_id: correlation_id.to_owned(),
                        http_status: None,
                        code: "correlation_id_payload_mismatch".into(),
                        detail: "correlation_id was previously used for a different sender, recipient or message body.".into(),
                    })));
                }
                match prev.status.as_str() {
                    "sent" => {
                        return Ok(ReserveSlot::Early(Box::new(DeliveryOutcome::Sent {
                            delivery_id: prev.id,
                            correlation_id: prev.correlation_id.clone(),
                            replayed: true,
                            outbound_ids: prev.outbound_ids(),
                            attempt_count: prev.attempt_count,
                        })));
                    }
                    "in_flight" => {
                        return Ok(ReserveSlot::Early(Box::new(DeliveryOutcome::AlreadyInFlight {
                            delivery_id: prev.id,
                            correlation_id: prev.correlation_id.clone(),
                            attempt_count: prev.attempt_count,
                        })));
                    }
                    "uncertain" => {
                        return Ok(ReserveSlot::Early(Box::new(DeliveryOutcome::Uncertain {
                            delivery_id: prev.id,
                            correlation_id: prev.correlation_id.clone(),
                            http_status: prev.http_status.map(|s| s as u16),
                            code: prev
                                .error_code
                                .clone()
                                .unwrap_or_else(|| "uncertain_previous_attempt".into()),
                            detail: prev.error_detail.clone().unwrap_or_else(|| {
                                "Previous attempt outcome is uncertain; reconcile before any further action.".into()
                            }),
                            reconcilable: true,
                            attempt_count: prev.attempt_count,
                        })));
                    }
                    "permanent_failure" => {
                        return Ok(ReserveSlot::Early(Box::new(DeliveryOutcome::PermanentFailure {
                            delivery_id: Some(prev.id),
                            correlation_id: prev.correlation_id.clone(),
                            http_status: prev.http_status.map(|s| s as u16),
                            code: prev
                                .error_code
                                .clone()
                                .unwrap_or_else(|| "permanent_failure".into()),
                            detail: prev
                                .error_detail
                                .clone()
                                .unwrap_or_else(|| "Previous attempt failed permanently.".into()),
                        })));
                    }
                    "throttled" => {
                        if let Some(until) = prev.retry_after_at
                            && until > Utc::now()
                        {
                            return Ok(ReserveSlot::Early(Box::new(DeliveryOutcome::Throttled {
                                delivery_id: prev.id,
                                correlation_id: prev.correlation_id.clone(),
                                retry_after_at: until,
                                code: prev
                                    .error_code
                                    .clone()
                                    .unwrap_or_else(|| "errors/too_many_requests".into()),
                                detail: prev.error_detail.clone().unwrap_or_else(|| {
                                    "Rate-limit backoff window is still active.".into()
                                }),
                                attempt_count: prev.attempt_count,
                            })));
                        }
                    }
                    "transient_failure" | "disconnected" => {}
                    other => bail!("Unexpected delivery status: {other}"),
                }
            }

            // Verify connected & healthy account before reserving/re-entering in_flight.
            let Some(account) = account else {
                return Ok(ReserveSlot::Early(Box::new(DeliveryOutcome::Disconnected {
                    delivery_id: existing.as_ref().map(|r| r.id),
                    correlation_id: correlation_id.to_owned(),
                    account_status: AccountStatus::Disconnected,
                    code: "account_not_connected".into(),
                    detail: "No active Unipile account is connected for this sender.".into(),
                })));
            };
            let acc_status = AccountStatus::parse(&account.status).unwrap_or(AccountStatus::Stopped);
            let strict_live = self.gate == LiveDeliveryGate::AuthorizedLive;
            if (strict_live
                && (account.provider_type.trim().is_empty()
                    || account.provider_type.eq_ignore_ascii_case("unknown")
                    || !account_type_matches_channel(&sender.channel, &account.provider_type)))
                || (!strict_live
                    && account.provider_type != "unknown"
                    && !account_type_matches_channel(&sender.channel, &account.provider_type))
            {
                return Ok(ReserveSlot::Early(Box::new(DeliveryOutcome::Disconnected {
                    delivery_id: existing.as_ref().map(|r| r.id),
                    correlation_id: correlation_id.to_owned(),
                    account_status: AccountStatus::CredentialsRequired,
                    code: "provider_type_channel_mismatch".into(),
                    detail: "Connected Unipile account type does not match the sender channel; reconnect required.".into(),
                })));
            }
            let identity_valid = if strict_live {
                !account.blocks_identity_promotion(AccountStatus::Ok)
                    && strict_verified_identity_matches_sender(
                        &sender.channel,
                        &sender.address,
                        &account.capabilities,
                    )
            } else {
                verified_identity_matches_sender(
                    &sender.channel,
                    &sender.address,
                    &account.capabilities,
                )
            };
            if !identity_valid {
                return Ok(ReserveSlot::Early(Box::new(DeliveryOutcome::Disconnected {
                    delivery_id: existing.as_ref().map(|r| r.id),
                    correlation_id: correlation_id.to_owned(),
                    account_status: AccountStatus::CredentialsRequired,
                    code: "sender_identity_mismatch".into(),
                    detail: "Connected Unipile identity does not match the sender's current address; reconnect required.".into(),
                })));
            }
            if sender.channel == "email"
                && account.capabilities["oauth_capabilities"]["evaluated"].as_bool() == Some(true)
                && account.capabilities["oauth_capabilities"]["can_send_email"].as_bool()
                    == Some(false)
            {
                return Ok(ReserveSlot::Early(Box::new(DeliveryOutcome::Disconnected {
                    delivery_id: existing.as_ref().map(|r| r.id),
                    correlation_id: correlation_id.to_owned(),
                    account_status: AccountStatus::CredentialsRequired,
                    code: "oauth_send_scope_missing".into(),
                    detail: "Connected mailbox OAuth grant is missing required email send permissions; reconnect required.".into(),
                })));
            }
            if is_self_service {
                if account.capabilities["imported"].as_bool() == Some(true) {
                    return Ok(ReserveSlot::Early(Box::new(DeliveryOutcome::Disconnected {
                        delivery_id: existing.as_ref().map(|r| r.id),
                        correlation_id: correlation_id.to_owned(),
                        account_status: AccountStatus::CredentialsRequired,
                        code: "account_scope_mismatch".into(),
                        detail: "Imported Unipile accounts cannot send via self-service credentials."
                            .into(),
                    })));
                }
                if let Some(ref expected_scope) = expected_self_service_scope {
                    let bound_scope = account.capabilities["account_scope_id"].as_str();
                    let scope_ok = if strict_live {
                        bound_scope == Some(expected_scope.as_str())
                    } else {
                        bound_scope.is_none_or(|s| s == expected_scope.as_str())
                    };
                    if !scope_ok {
                        return Ok(ReserveSlot::Early(Box::new(DeliveryOutcome::Disconnected {
                            delivery_id: existing.as_ref().map(|r| r.id),
                            correlation_id: correlation_id.to_owned(),
                            account_status: AccountStatus::CredentialsRequired,
                            code: "account_scope_mismatch".into(),
                            detail: "Connected self-service Unipile account does not match the configured account scope."
                                .into(),
                        })));
                    }
                }
            }
            if acc_status != AccountStatus::Ok {
                return Ok(ReserveSlot::Early(Box::new(DeliveryOutcome::Disconnected {
                    delivery_id: existing.as_ref().map(|r| r.id),
                    correlation_id: correlation_id.to_owned(),
                    account_status: acc_status,
                    code: format!("account_{}", acc_status.as_str()),
                    detail: format!(
                        "Unipile account status is '{}'; reconnect or sync before delivering.",
                        acc_status.as_str()
                    ),
                })));
            }
            if normalized.operation == "linkedin_inmail"
                && account.capabilities["inmail_supported"].as_bool() != Some(true)
            {
                return Ok(ReserveSlot::Early(Box::new(
                    DeliveryOutcome::UnsupportedCapability {
                        action: "linkedin_inmail".into(),
                        reason: "Connected LinkedIn account does not report Premium, Sales Navigator, or Recruiter InMail capability.".into(),
                    },
                )));
            }

            let known_thread_ids = if client.is_v2()
                && normalized.operation == "linkedin_message"
                && normalized.existing_chat_id.is_none()
            {
                if let Some(action_id) = req.action_id {
                    lookup_known_linkedin_threads(
                        &mut tx,
                        workspace_id,
                        req.sender_id,
                        action_id,
                        &account.provider_account_id,
                    )
                    .await?
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };

            let (delivery_id, attempt_count, cached_recipient_pid) = if let Some(prev) = existing {
                let next_attempt: i32 = sqlx::query_scalar(
                    "UPDATE unipile_deliveries SET status='in_flight', unipile_account_id=$3, provider_account_id=$4, attempt_count=attempt_count+1, updated_at=now() WHERE workspace_id=$1 AND id=$2 RETURNING attempt_count",
                )
                .bind(workspace_id)
                .bind(prev.id)
                .bind(account.id)
                .bind(&account.provider_account_id)
                .fetch_one(&mut *tx)
                .await?;
                (prev.id, next_attempt, prev.recipient_provider_id)
            } else {
                let initial_pid = (normalized.channel == "linkedin"
                    && looks_like_linkedin_provider_id(&normalized.recipient))
                .then(|| normalized.recipient.clone());
                let new_id: Uuid = sqlx::query_scalar(
                    r#"INSERT INTO unipile_deliveries(
                        workspace_id, correlation_id, sender_id, unipile_account_id, provider_account_id,
                        action_id, channel, operation, recipient, recipient_provider_id, subject, body_sha256,
                        status, attempt_count, provider_chat_id
                    ) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,'in_flight',1,$13)
                    RETURNING id"#,
                )
                .bind(workspace_id)
                .bind(correlation_id)
                .bind(req.sender_id)
                .bind(account.id)
                .bind(&account.provider_account_id)
                .bind(req.action_id)
                .bind(normalized.channel)
                .bind(normalized.operation)
                .bind(&normalized.recipient)
                .bind(&initial_pid)
                .bind(&normalized.subject)
                .bind(&normalized.body_sha256)
                .bind(&normalized.existing_chat_id)
                .fetch_one(&mut *tx)
                .await?;
                (new_id, 1, initial_pid)
            };
            Ok(ReserveSlot::Proceed {
                account_id: account.id,
                provider_account_id: account.provider_account_id,
                delivery_id,
                attempt_count,
                cached_recipient_pid,
                known_thread_ids,
            })
        }
        .await;
        let (
            account_id,
            provider_account_id,
            delivery_id,
            attempt_count,
            cached_recipient_pid,
            known_thread_ids,
        ) = match reserved {
            Ok(ReserveSlot::Proceed {
                account_id,
                provider_account_id,
                delivery_id,
                attempt_count,
                cached_recipient_pid,
                known_thread_ids,
            }) => {
                tx.commit().await?;
                (
                    account_id,
                    provider_account_id,
                    delivery_id,
                    attempt_count,
                    cached_recipient_pid,
                    known_thread_ids,
                )
            }
            Ok(ReserveSlot::Early(outcome)) => {
                tx.rollback().await?;
                return Ok(*outcome);
            }
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };

        // 4. Execute provider HTTP calls strictly outside any DB transaction.
        let dispatch = Box::pin(execute_provider_dispatch(
            client,
            &provider_account_id,
            correlation_id,
            &req.payload,
            cached_recipient_pid.as_deref(),
            &known_thread_ids,
        ))
        .await;

        // 5. Short tx #2: persist outcome, outbound IDs and account disconnection state.
        let mut tx = self.db.begin().await?;
        let finalized: Result<DeliveryOutcome> = async {
            workspace_lock(&mut tx, workspace_id).await?;
            match dispatch {
                Ok(sent) => {
                    sqlx::query(
                        r#"UPDATE unipile_deliveries
                        SET status='sent',
                            recipient_provider_id=coalesce($3, recipient_provider_id),
                            provider_message_id=$4,
                            provider_chat_id=coalesce($5, provider_chat_id),
                            provider_tracking_id=$6,
                            provider_immutable_id=$7,
                            http_status=201,
                            error_code=NULL,
                            error_detail=NULL,
                            retry_after_at=NULL,
                            updated_at=now()
                        WHERE workspace_id=$1 AND id=$2"#,
                    )
                    .bind(workspace_id)
                    .bind(delivery_id)
                    .bind(&sent.recipient_provider_id)
                    .bind(&sent.ids.provider_message_id)
                    .bind(&sent.ids.provider_chat_id)
                    .bind(&sent.ids.provider_tracking_id)
                    .bind(&sent.ids.provider_immutable_id)
                    .execute(&mut *tx)
                    .await?;
                    Ok(DeliveryOutcome::Sent {
                        delivery_id,
                        correlation_id: correlation_id.to_owned(),
                        replayed: false,
                        outbound_ids: sent.ids,
                        attempt_count,
                    })
                }
                Err(failure) => {
                    persist_provider_failure(
                        &mut tx,
                        workspace_id,
                        delivery_id,
                        account_id,
                        correlation_id,
                        attempt_count,
                        failure,
                    )
                    .await
                }
            }
        }
        .await;
        match finalized {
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

    /// Reconcile an `uncertain` delivery against Unipile read endpoints without resending.
    ///
    /// - For email: queries `GET /api/v1/emails?folder=SENT&include_headers=true` and matches
    ///   `X-Comet-Correlation-Id` + recipient address.
    /// - For LinkedIn: queries the recipient's chat + recent outbound messages matching body hash
    ///   within the send time window.
    /// - If proof is not found, returns `StillUncertain` and never initiates a blind resend.
    pub async fn reconcile(
        &self,
        workspace_id: Uuid,
        client: &UnipileClient,
        correlation_id: &str,
    ) -> Result<ReconcileOutcome> {
        let row = sqlx::query_as::<_, DeliveryRow>(
            "SELECT id,correlation_id,sender_id,unipile_account_id,provider_account_id,channel,operation,recipient,recipient_provider_id,subject,body_sha256,status,attempt_count,provider_message_id,provider_chat_id,provider_tracking_id,provider_immutable_id,http_status,error_code,error_detail,retry_after_at,created_at FROM unipile_deliveries WHERE workspace_id=$1 AND correlation_id=$2",
        )
        .bind(workspace_id)
        .bind(correlation_id.trim())
        .fetch_one(&self.db)
        .await?;

        if row.status != "uncertain" {
            return Ok(ReconcileOutcome::AlreadyResolved {
                delivery_id: row.id,
                correlation_id: row.correlation_id.clone(),
                status: row.status.clone(),
                outbound_ids: row.outbound_ids(),
            });
        }

        let found = match row.channel.as_str() {
            "email" => reconcile_email(client, &row).await,
            "linkedin" => reconcile_linkedin(client, &row).await,
            other => bail!("Unsupported channel for reconciliation: {other}"),
        };

        match found {
            Ok(Some(ids)) if ids.has_any() => {
                let mut tx = self.db.begin().await?;
                workspace_lock(&mut tx, workspace_id).await?;
                sqlx::query(
                    r#"UPDATE unipile_deliveries
                    SET status='sent',
                        provider_message_id=coalesce($3, provider_message_id),
                        provider_chat_id=coalesce($4, provider_chat_id),
                        provider_tracking_id=coalesce($5, provider_tracking_id),
                        provider_immutable_id=coalesce($6, provider_immutable_id),
                        error_code=NULL,
                        error_detail=NULL,
                        reconciled_at=now(),
                        updated_at=now()
                    WHERE workspace_id=$1 AND id=$2 AND status='uncertain'"#,
                )
                .bind(workspace_id)
                .bind(row.id)
                .bind(&ids.provider_message_id)
                .bind(&ids.provider_chat_id)
                .bind(&ids.provider_tracking_id)
                .bind(&ids.provider_immutable_id)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                Ok(ReconcileOutcome::ConfirmedSent {
                    delivery_id: row.id,
                    correlation_id: row.correlation_id,
                    outbound_ids: ids,
                })
            }
            Ok(_) => Ok(ReconcileOutcome::StillUncertain {
                delivery_id: row.id,
                correlation_id: row.correlation_id,
                reason: "No matching outbound message found at Unipile yet. Keep status uncertain and do not blind-resend.".into(),
            }),
            Err(ProviderCallError::Throttled {
                retry_after_at,
                code,
                detail,
                ..
            }) => Ok(ReconcileOutcome::RetryReconcileLater {
                delivery_id: row.id,
                correlation_id: row.correlation_id,
                code,
                detail,
                retry_after_at: Some(retry_after_at),
            }),
            Err(ProviderCallError::Transient {
                code,
                detail,
                retry_after_at,
                ..
            }) => Ok(ReconcileOutcome::RetryReconcileLater {
                delivery_id: row.id,
                correlation_id: row.correlation_id,
                code,
                detail,
                retry_after_at,
            }),
            Err(ProviderCallError::Disconnected {
                account_status,
                code,
                detail,
                ..
            }) => {
                if let Some(acc_id) = row.unipile_account_id {
                    let _ = sqlx::query(
                        "UPDATE unipile_accounts SET status=$3, last_error_code=$4, last_error_detail=$5, updated_at=now() WHERE workspace_id=$1 AND id=$2 AND disconnected_at IS NULL",
                    )
                    .bind(workspace_id)
                    .bind(acc_id)
                    .bind(account_status.as_str())
                    .bind(&code)
                    .bind(&detail)
                    .execute(&self.db)
                    .await;
                }
                Ok(ReconcileOutcome::RetryReconcileLater {
                    delivery_id: row.id,
                    correlation_id: row.correlation_id,
                    code,
                    detail,
                    retry_after_at: None,
                })
            }
            Err(err) => Ok(ReconcileOutcome::StillUncertain {
                delivery_id: row.id,
                correlation_id: row.correlation_id,
                reason: format!("Reconciliation lookup failed: {err}"),
            }),
        }
    }

    /// Crash-recovery helper for delivery worker: transitions abandoned `in_flight` rows older than
    /// `stale_before` to `uncertain` so the worker reconciles them instead of blind-resending.
    pub async fn mark_stale_in_flight_uncertain(
        &self,
        workspace_id: Uuid,
        stale_before: DateTime<Utc>,
    ) -> Result<u64> {
        let mut tx = self.db.begin().await?;
        workspace_lock(&mut tx, workspace_id).await?;
        let affected = sqlx::query(
            r#"UPDATE unipile_deliveries
            SET status='uncertain',
                error_code='worker/stale_in_flight',
                error_detail='Previous worker attempt did not finalize before lease expiry; reconcile before retrying.',
                updated_at=now()
            WHERE workspace_id=$1 AND status='in_flight' AND updated_at<$2"#,
        )
        .bind(workspace_id)
        .bind(stale_before)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(affected)
    }
}

struct NormalizedRequest {
    channel: &'static str,
    operation: &'static str,
    recipient: String,
    subject: String,
    body_sha256: Vec<u8>,
    existing_chat_id: Option<String>,
}

fn validate_email_addr(correlation_id: &str, raw: &str) -> Result<String, Box<DeliveryOutcome>> {
    let s = raw.trim();
    let parts: Vec<_> = s.split('@').collect();
    if parts.len() != 2
        || parts[0].is_empty()
        || !parts[1].contains('.')
        || s.len() > 320
        || s.chars().any(char::is_whitespace)
        || s.contains('\0')
    {
        return Err(Box::new(DeliveryOutcome::PermanentFailure {
            delivery_id: None,
            correlation_id: correlation_id.to_owned(),
            http_status: None,
            code: "invalid_recipient_email".into(),
            detail: "Recipient must be a single valid email address.".into(),
        }));
    }
    Ok(s.to_ascii_lowercase())
}

fn validate_custom_headers(headers: &[(String, String)]) -> Result<(), String> {
    if headers.len() > 16 {
        return Err("At most 16 custom email headers are allowed.".into());
    }
    for (name, value) in headers {
        let trimmed = name.trim();
        if trimmed.is_empty()
            || trimmed.len() > 80
            || !trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(format!("Invalid email header name: '{name}'"));
        }
        if RESERVED_EMAIL_HEADERS.contains(&trimmed.to_ascii_lowercase().as_str()) {
            return Err(format!(
                "Reserved header '{trimmed}' cannot be supplied in extra_headers"
            ));
        }
        if value.len() > 500 || value.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(format!("Invalid value for header '{trimmed}'"));
        }
    }
    Ok(())
}

fn validate_outbound_payload(
    correlation_id: &str,
    payload: &OutboundPayload,
) -> Result<NormalizedRequest, Box<DeliveryOutcome>> {
    match payload {
        OutboundPayload::LinkedinNewsletterUnsupported { topic } => {
            Err(Box::new(DeliveryOutcome::UnsupportedCapability {
                action: "linkedin_newsletter_publish".into(),
                reason: format!(
                    "Unipile provides no API for native LinkedIn Newsletters (topic '{topic}'). Native LinkedIn Newsletters must be published via LinkedIn's web Creator/Page interface."
                ),
            }))
        }
        OutboundPayload::Email(msg) => {
            let recipient = validate_email_addr(correlation_id, &msg.to_email)?;
            let subject = msg.subject.trim();
            if subject.is_empty() || subject.len() > 300 || subject.contains(['\r', '\n', '\0']) {
                return Err(Box::new(DeliveryOutcome::PermanentFailure {
                    delivery_id: None,
                    correlation_id: correlation_id.to_owned(),
                    http_status: None,
                    code: "invalid_subject".into(),
                    detail: "Email subject must be 1–300 bytes without line breaks.".into(),
                }));
            }
            if msg.body.trim().is_empty() || msg.body.len() > 50_000 || msg.body.contains('\0') {
                return Err(Box::new(DeliveryOutcome::PermanentFailure {
                    delivery_id: None,
                    correlation_id: correlation_id.to_owned(),
                    http_status: None,
                    code: "invalid_body".into(),
                    detail: "Email body must be non-empty and under 50 KiB.".into(),
                }));
            }
            if let Err(detail) = validate_custom_headers(&msg.extra_headers) {
                return Err(Box::new(DeliveryOutcome::PermanentFailure {
                    delivery_id: None,
                    correlation_id: correlation_id.to_owned(),
                    http_status: None,
                    code: "invalid_custom_headers".into(),
                    detail,
                }));
            }
            Ok(NormalizedRequest {
                channel: "email",
                operation: "email_send",
                recipient,
                subject: subject.to_owned(),
                body_sha256: Sha256::digest(msg.body.as_bytes()).to_vec(),
                existing_chat_id: None,
            })
        }
        OutboundPayload::EmailNewsletterRecipient(msg) => {
            if msg.recipient_batch_size == 0
                || msg.recipient_batch_size > MAX_UNIPILE_EMAIL_NEWSLETTER_BATCH
            {
                return Err(Box::new(DeliveryOutcome::UnsupportedCapability {
                    action: "bulk_newsletter_broadcast".into(),
                    reason: format!(
                        "Requested newsletter batch size ({}) exceeds Unipile mailbox cap (1–{}). Use a dedicated bulk ESP for larger newsletter broadcasts.",
                        msg.recipient_batch_size, MAX_UNIPILE_EMAIL_NEWSLETTER_BATCH
                    ),
                }));
            }
            let topic = msg.topic.trim();
            if topic.is_empty() || topic.len() > 80 || topic.chars().any(char::is_control) {
                return Err(Box::new(DeliveryOutcome::PermanentFailure {
                    delivery_id: None,
                    correlation_id: correlation_id.to_owned(),
                    http_status: None,
                    code: "invalid_topic".into(),
                    detail: "Newsletter topic must be 1–80 printable bytes.".into(),
                }));
            }
            let recipient = validate_email_addr(correlation_id, &msg.to_email)?;
            let subject = msg.subject.trim();
            if subject.is_empty() || subject.len() > 300 || subject.contains(['\r', '\n', '\0']) {
                return Err(Box::new(DeliveryOutcome::PermanentFailure {
                    delivery_id: None,
                    correlation_id: correlation_id.to_owned(),
                    http_status: None,
                    code: "invalid_subject".into(),
                    detail: "Newsletter email subject must be 1–300 bytes without line breaks."
                        .into(),
                }));
            }
            if msg.body.trim().is_empty() || msg.body.len() > 50_000 || msg.body.contains('\0') {
                return Err(Box::new(DeliveryOutcome::PermanentFailure {
                    delivery_id: None,
                    correlation_id: correlation_id.to_owned(),
                    http_status: None,
                    code: "invalid_body".into(),
                    detail: "Newsletter email body must be non-empty and under 50 KiB.".into(),
                }));
            }
            Ok(NormalizedRequest {
                channel: "email",
                operation: "email_newsletter_recipient",
                recipient,
                subject: subject.to_owned(),
                body_sha256: Sha256::digest(msg.body.as_bytes()).to_vec(),
                existing_chat_id: None,
            })
        }
        OutboundPayload::LinkedinMessage(msg) => {
            let recipient = msg.recipient.trim();
            if recipient.is_empty() || recipient.len() > 320 || recipient.contains('\0') {
                return Err(Box::new(DeliveryOutcome::PermanentFailure {
                    delivery_id: None,
                    correlation_id: correlation_id.to_owned(),
                    http_status: None,
                    code: "invalid_recipient".into(),
                    detail: "LinkedIn recipient identifier is required.".into(),
                }));
            }
            if msg.body.trim().is_empty() || msg.body.len() > 10_000 || msg.body.contains('\0') {
                return Err(Box::new(DeliveryOutcome::PermanentFailure {
                    delivery_id: None,
                    correlation_id: correlation_id.to_owned(),
                    http_status: None,
                    code: "invalid_body".into(),
                    detail: "LinkedIn message body must be non-empty and at most 10,000 bytes."
                        .into(),
                }));
            }
            Ok(NormalizedRequest {
                channel: "linkedin",
                operation: "linkedin_message",
                recipient: recipient.to_owned(),
                subject: String::new(),
                body_sha256: Sha256::digest(msg.body.as_bytes()).to_vec(),
                existing_chat_id: msg
                    .existing_chat_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
            })
        }
        OutboundPayload::LinkedinInmail(msg) => {
            let recipient = msg.recipient.trim();
            let subject = msg.subject.trim();
            if recipient.is_empty() || recipient.len() > 320 || recipient.contains('\0') {
                return Err(Box::new(DeliveryOutcome::PermanentFailure {
                    delivery_id: None,
                    correlation_id: correlation_id.to_owned(),
                    http_status: None,
                    code: "invalid_recipient".into(),
                    detail: "LinkedIn InMail recipient identifier is required.".into(),
                }));
            }
            if subject.is_empty() || subject.len() > 200 || subject.contains(['\r', '\n', '\0']) {
                return Err(Box::new(DeliveryOutcome::PermanentFailure {
                    delivery_id: None,
                    correlation_id: correlation_id.to_owned(),
                    http_status: None,
                    code: "invalid_subject".into(),
                    detail: "LinkedIn InMail requires a subject (1–200 bytes without line breaks)."
                        .into(),
                }));
            }
            if msg.body.trim().is_empty() || msg.body.len() > 10_000 || msg.body.contains('\0') {
                return Err(Box::new(DeliveryOutcome::PermanentFailure {
                    delivery_id: None,
                    correlation_id: correlation_id.to_owned(),
                    http_status: None,
                    code: "invalid_body".into(),
                    detail: "LinkedIn InMail body must be non-empty and at most 10,000 bytes."
                        .into(),
                }));
            }
            Ok(NormalizedRequest {
                channel: "linkedin",
                operation: "linkedin_inmail",
                recipient: recipient.to_owned(),
                subject: subject.to_owned(),
                body_sha256: Sha256::digest(msg.body.as_bytes()).to_vec(),
                existing_chat_id: None,
            })
        }
    }
}

struct DispatchSuccess {
    ids: OutboundIds,
    recipient_provider_id: Option<String>,
}

struct DispatchFailure {
    err: ProviderCallError,
    recipient_provider_id: Option<String>,
    chat_id: Option<String>,
}

impl DispatchFailure {
    fn new(
        err: ProviderCallError,
        recipient_provider_id: Option<String>,
        chat_id: Option<String>,
    ) -> Self {
        Self {
            err,
            recipient_provider_id,
            chat_id,
        }
    }
}

struct ExpectedLinkedinPeer {
    provider_id: String,
    sales_profile_id: Option<String>,
    public_identifier: Option<String>,
}

fn linkedin_provider_id_matches(expected: &str, observed: &str) -> bool {
    let exp = expected.trim();
    let obs = observed.trim();
    if exp.is_empty() || obs.is_empty() {
        return false;
    }
    if exp == obs {
        return true;
    }
    if exp.starts_with("ACw") && obs.starts_with("ACw") {
        let exp_base = exp.split(',').next().unwrap_or(exp);
        let obs_base = obs.split(',').next().unwrap_or(obs);
        return !exp_base.is_empty() && exp_base == obs_base;
    }
    false
}

fn linkedin_id_product_family(id: &str) -> &'static str {
    let trimmed = id.trim();
    if trimmed.starts_with("ACw") {
        "sales_navigator"
    } else if trimmed.starts_with("ACo") || trimmed.starts_with("ADo") {
        "classic"
    } else if trimmed.starts_with("AE") {
        "recruiter"
    } else {
        "other"
    }
}

impl ExpectedLinkedinPeer {
    fn matches_chat(&self, chat: &RemoteChatDetail) -> bool {
        if !chat.is_1to1 || chat.read_only {
            return false;
        }
        let Some(peer_id) = chat
            .attendee_provider_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return false;
        };
        if linkedin_provider_id_matches(&self.provider_id, peer_id) {
            return true;
        }
        if self
            .sales_profile_id
            .as_deref()
            .is_some_and(|sp| linkedin_provider_id_matches(sp, peer_id))
        {
            return true;
        }
        // Cross-product match (e.g. Classic ACo... vs Sales Navigator ACw... chat for the same
        // person) is accepted only when public_identifier matches and the two IDs do not disagree
        // within the same product family.
        let exp_family = linkedin_id_product_family(&self.provider_id);
        let obs_family = linkedin_id_product_family(peer_id);
        if exp_family != obs_family
            && let (Some(exp_slug), Some(obs_slug)) = (
                self.public_identifier.as_deref(),
                chat.attendee_public_identifier.as_deref(),
            )
            && !exp_slug.is_empty()
            && exp_slug.eq_ignore_ascii_case(obs_slug.trim())
        {
            return true;
        }
        false
    }
}

/// Look up up to 5 recent known LinkedIn threads for the exact same `(workspace_id, contact_id,
/// sender_id, provider_account_id)` from `inbound_threads` and prior sent `unipile_deliveries`.
async fn lookup_known_linkedin_threads(
    tx: &mut PgConnection,
    workspace_id: Uuid,
    sender_id: Uuid,
    action_id: Uuid,
    provider_account_id: &str,
) -> Result<Vec<String>> {
    let contact_id: Option<Uuid> = sqlx::query_scalar(
        "SELECT contact_id FROM actions WHERE workspace_id=$1 AND id=$2 AND sender_id=$3 AND channel='linkedin'",
    )
    .bind(workspace_id)
    .bind(action_id)
    .bind(sender_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(contact_id) = contact_id else {
        return Ok(Vec::new());
    };

    let rows: Vec<String> = sqlx::query_scalar(
        r#"SELECT provider_thread_id
           FROM (
               SELECT provider_thread_id, last_message_at, 1 AS source_rank
               FROM inbound_threads
               WHERE workspace_id = $1
                 AND channel = 'linkedin'
                 AND sender_id = $2
                 AND contact_id = $3
                 AND provider = 'unipile'
                 AND provider_account_id = $4
                 AND btrim(provider_thread_id) <> ''
               UNION ALL
               SELECT d.provider_chat_id AS provider_thread_id, d.updated_at AS last_message_at, 2 AS source_rank
               FROM unipile_deliveries d
               JOIN actions a
                 ON a.workspace_id = d.workspace_id
                AND a.id = d.action_id
               WHERE d.workspace_id = $1
                 AND d.channel = 'linkedin'
                 AND d.sender_id = $2
                 AND d.provider_account_id = $4
                 AND d.status = 'sent'
                 AND d.provider_chat_id IS NOT NULL
                 AND btrim(d.provider_chat_id) <> ''
                 AND a.contact_id = $3
           ) candidates
           ORDER BY last_message_at DESC, source_rank ASC
           LIMIT 10"#,
    )
    .bind(workspace_id)
    .bind(sender_id)
    .bind(contact_id)
    .bind(provider_account_id)
    .fetch_all(&mut *tx)
    .await?;

    let mut out = Vec::new();
    for raw in rows {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && !out.iter().any(|existing: &String| existing == trimmed) {
            out.push(trimmed.to_owned());
            if out.len() >= 5 {
                break;
            }
        }
    }
    Ok(out)
}

fn select_v2_inmail_api(
    requested: Option<LinkedinApiFlavor>,
    credits: &LinkedinInmailCredits,
    recipient_is_sales_nav_id: bool,
) -> std::result::Result<LinkedinApiFlavor, Box<ProviderCallError>> {
    match requested {
        Some(LinkedinApiFlavor::Recruiter) => Err(Box::new(ProviderCallError::Permanent {
            http_status: 400,
            code: "v2/linkedin_recruiter_signature_required".into(),
            detail: "Unipile v2 LinkedIn Recruiter InMail requires specifics.linkedin.recruiter.signature, which Harksome does not carry.".into(),
            req_id: None,
        })),
        Some(LinkedinApiFlavor::SalesNavigator) => {
            if credits.has_sales_navigator() {
                Ok(LinkedinApiFlavor::SalesNavigator)
            } else {
                Err(Box::new(ProviderCallError::Permanent {
                    http_status: 402,
                    code: "linkedin/insufficient_inmail_credits".into(),
                    detail: "Sales Navigator InMail has no remaining credits.".into(),
                    req_id: None,
                }))
            }
        }
        Some(LinkedinApiFlavor::Classic) => {
            if recipient_is_sales_nav_id {
                return Err(Box::new(ProviderCallError::Permanent {
                    http_status: 400,
                    code: "v2/linkedin_api_recipient_mismatch".into(),
                    detail: "Classic LinkedIn InMail cannot target a Sales Navigator-only (ACw...) recipient identifier.".into(),
                    req_id: None,
                }));
            }
            if credits.has_classic() {
                Ok(LinkedinApiFlavor::Classic)
            } else {
                Err(Box::new(ProviderCallError::Permanent {
                    http_status: 402,
                    code: "linkedin/insufficient_inmail_credits".into(),
                    detail: "Classic LinkedIn InMail has no remaining credits.".into(),
                    req_id: None,
                }))
            }
        }
        None => match preferred_inmail_api(credits) {
            Some(LinkedinApiFlavor::SalesNavigator) => Ok(LinkedinApiFlavor::SalesNavigator),
            Some(LinkedinApiFlavor::Classic) => {
                if recipient_is_sales_nav_id {
                    Err(Box::new(ProviderCallError::Permanent {
                        http_status: 402,
                        code: "linkedin/insufficient_inmail_credits".into(),
                        detail: "Sales Navigator InMail has no remaining credits and recipient uses a Sales Navigator-only identifier.".into(),
                        req_id: None,
                    }))
                } else {
                    Ok(LinkedinApiFlavor::Classic)
                }
            }
            Some(LinkedinApiFlavor::Recruiter) | None => {
                Err(Box::new(ProviderCallError::Permanent {
                    http_status: 402,
                    code: "linkedin/insufficient_inmail_credits".into(),
                    detail: "No remaining Sales Navigator or Classic LinkedIn InMail credits.".into(),
                    req_id: None,
                }))
            }
        },
    }
}

fn looks_like_linkedin_provider_id(recipient: &str) -> bool {
    let trimmed = recipient.trim();
    (trimmed.starts_with("ACo")
        || trimmed.starts_with("ADo")
        || trimmed.starts_with("ACw")
        || trimmed.starts_with("AE"))
        && !trimmed.contains('/')
        && !trimmed.contains(' ')
}

fn extract_linkedin_public_identifier(recipient: &str) -> String {
    let trimmed = recipient.trim().trim_end_matches('/');
    if let Some(after) = trimmed
        .split_once("/in/")
        .map(|(_, rest)| rest)
        .or_else(|| trimmed.split_once("linkedin.com/in/").map(|(_, rest)| rest))
    {
        return after
            .split(['/', '?', '#'])
            .next()
            .unwrap_or(trimmed)
            .to_owned();
    }
    trimmed.to_owned()
}

async fn resolve_linkedin_peer(
    client: &UnipileClient,
    provider_account_id: &str,
    recipient: &str,
    cached: Option<&str>,
) -> std::result::Result<ExpectedLinkedinPeer, ProviderCallError> {
    let fallback_slug = (!looks_like_linkedin_provider_id(recipient))
        .then(|| extract_linkedin_public_identifier(recipient).to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    if let Some(pid) = cached.filter(|s| !s.is_empty()) {
        return Ok(ExpectedLinkedinPeer {
            provider_id: pid.to_owned(),
            sales_profile_id: pid.starts_with("ACw").then(|| pid.to_owned()),
            public_identifier: fallback_slug,
        });
    }
    if looks_like_linkedin_provider_id(recipient) {
        let trimmed = recipient.trim().to_owned();
        return Ok(ExpectedLinkedinPeer {
            sales_profile_id: trimmed.starts_with("ACw").then(|| trimmed.clone()),
            provider_id: trimmed,
            public_identifier: None,
        });
    }
    let slug = extract_linkedin_public_identifier(recipient);
    let profile = client
        .resolve_linkedin_user(provider_account_id, &slug)
        .await?;
    if profile.provider_id.trim().is_empty() {
        return Err(ProviderCallError::Permanent {
            http_status: 404,
            code: "recipient_provider_id_missing".into(),
            detail: "Unipile user lookup returned an empty provider_id".into(),
            req_id: None,
        });
    }
    let public_identifier = profile
        .public_identifier
        .as_deref()
        .map(|s| extract_linkedin_public_identifier(s).to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .or(fallback_slug);
    Ok(ExpectedLinkedinPeer {
        provider_id: profile.provider_id,
        sales_profile_id: profile.sales_profile_id,
        public_identifier,
    })
}

async fn resolve_or_reuse_linkedin_provider_id(
    client: &UnipileClient,
    provider_account_id: &str,
    recipient: &str,
    cached: Option<&str>,
) -> std::result::Result<String, ProviderCallError> {
    Ok(
        resolve_linkedin_peer(client, provider_account_id, recipient, cached)
            .await?
            .provider_id,
    )
}

async fn execute_provider_dispatch(
    client: &UnipileClient,
    provider_account_id: &str,
    correlation_id: &str,
    payload: &OutboundPayload,
    cached_recipient_pid: Option<&str>,
    known_thread_ids: &[String],
) -> std::result::Result<DispatchSuccess, DispatchFailure> {
    match payload {
        OutboundPayload::Email(msg) => {
            let mut headers = vec![(CORRELATION_HEADER.to_owned(), correlation_id.to_owned())];
            headers.extend(msg.extra_headers.clone());
            let resp = client
                .send_email(&SendEmailPayload {
                    account_id: provider_account_id.to_owned(),
                    to_email: msg.to_email.trim().to_ascii_lowercase(),
                    to_name: msg.to_name.clone(),
                    subject: msg.subject.trim().to_owned(),
                    body: msg.body.clone(),
                    reply_to: msg.reply_to_message_id.clone(),
                    from_alias: msg.from_alias.clone(),
                    custom_headers: headers,
                })
                .await
                .map_err(|e| DispatchFailure::new(e, None, None))?;
            let ids = OutboundIds {
                provider_message_id: resp.provider_id.or(resp.message_id).or(resp.id),
                provider_chat_id: None,
                provider_tracking_id: resp.tracking_id,
                provider_immutable_id: resp.provider_immutable_id,
            };
            if !ids.has_any() {
                return Err(DispatchFailure::new(
                    ProviderCallError::Uncertain {
                        http_status: Some(201),
                        code: "provider/missing_outbound_id".into(),
                        detail: "Email 2xx response contained no provider_id, message_id or tracking_id; reconcile before retrying.".into(),
                        req_id: None,
                    },
                    None,
                    None,
                ));
            }
            Ok(DispatchSuccess {
                ids,
                recipient_provider_id: None,
            })
        }
        OutboundPayload::EmailNewsletterRecipient(msg) => {
            let mut headers = vec![
                (CORRELATION_HEADER.to_owned(), correlation_id.to_owned()),
                (TOPIC_HEADER.to_owned(), msg.topic.trim().to_owned()),
            ];
            if let Some(edition_id) = msg.edition_id {
                headers.push(("X-Comet-Edition-Id".to_owned(), edition_id.to_string()));
            }
            let resp = client
                .send_email(&SendEmailPayload {
                    account_id: provider_account_id.to_owned(),
                    to_email: msg.to_email.trim().to_ascii_lowercase(),
                    to_name: msg.to_name.clone(),
                    subject: msg.subject.trim().to_owned(),
                    body: msg.body.clone(),
                    reply_to: None,
                    from_alias: None,
                    custom_headers: headers,
                })
                .await
                .map_err(|e| DispatchFailure::new(e, None, None))?;
            let ids = OutboundIds {
                provider_message_id: resp.provider_id.or(resp.message_id).or(resp.id),
                provider_chat_id: None,
                provider_tracking_id: resp.tracking_id,
                provider_immutable_id: resp.provider_immutable_id,
            };
            if !ids.has_any() {
                return Err(DispatchFailure::new(
                    ProviderCallError::Uncertain {
                        http_status: Some(201),
                        code: "provider/missing_outbound_id".into(),
                        detail: "Newsletter email 2xx response omitted outbound IDs; reconcile before retrying.".into(),
                        req_id: None,
                    },
                    None,
                    None,
                ));
            }
            Ok(DispatchSuccess {
                ids,
                recipient_provider_id: None,
            })
        }
        OutboundPayload::LinkedinMessage(msg) => {
            if !client.is_v2() {
                if let Some(chat_id) = msg
                    .existing_chat_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let resp = client
                        .send_chat_message(chat_id, provider_account_id, &msg.body)
                        .await
                        .map_err(|e| {
                            DispatchFailure::new(
                                e,
                                cached_recipient_pid.map(str::to_owned),
                                Some(chat_id.to_owned()),
                            )
                        })?;
                    let Some(message_id) = resp.message_id.filter(|s| !s.is_empty()) else {
                        return Err(DispatchFailure::new(
                            ProviderCallError::Uncertain {
                                http_status: Some(201),
                                code: "provider/missing_outbound_id".into(),
                                detail: "Chat message 2xx response omitted message_id; reconcile before retrying.".into(),
                                req_id: None,
                            },
                            cached_recipient_pid.map(str::to_owned),
                            Some(chat_id.to_owned()),
                        ));
                    };
                    return Ok(DispatchSuccess {
                        ids: OutboundIds {
                            provider_message_id: Some(message_id),
                            provider_chat_id: Some(chat_id.to_owned()),
                            provider_tracking_id: None,
                            provider_immutable_id: None,
                        },
                        recipient_provider_id: cached_recipient_pid.map(str::to_owned),
                    });
                }

                let recipient_pid = resolve_or_reuse_linkedin_provider_id(
                    client,
                    provider_account_id,
                    &msg.recipient,
                    cached_recipient_pid,
                )
                .await
                .map_err(|e| DispatchFailure::new(e, None, None))?;

                let resp = client
                    .start_chat(&StartChatPayload {
                        account_id: provider_account_id.to_owned(),
                        attendee_provider_id: recipient_pid.clone(),
                        text: msg.body.clone(),
                        subject: None,
                        inmail: false,
                        linkedin_api: None,
                    })
                    .await
                    .map_err(|e| DispatchFailure::new(e, Some(recipient_pid.clone()), None))?;
                let ids = OutboundIds {
                    provider_message_id: resp.message_id.filter(|s| !s.is_empty()),
                    provider_chat_id: resp.chat_id.filter(|s| !s.is_empty()),
                    provider_tracking_id: None,
                    provider_immutable_id: None,
                };
                if !ids.has_any() {
                    return Err(DispatchFailure::new(
                        ProviderCallError::Uncertain {
                            http_status: Some(201),
                            code: "provider/missing_outbound_id".into(),
                            detail: "Start-chat 2xx response omitted chat_id and message_id; reconcile before retrying.".into(),
                            req_id: None,
                        },
                        Some(recipient_pid),
                        None,
                    ));
                }
                return Ok(DispatchSuccess {
                    ids,
                    recipient_provider_id: Some(recipient_pid),
                });
            }

            // Unipile V2 LinkedIn reply / 1:1 DM path: resolve peer, validate any explicit or
            // known thread's peer before replying, and fall back to starting a 1:1 DM only when
            // no valid known thread exists (failing closed on peer mismatch).
            Box::pin(dispatch_v2_linkedin_message(
                client,
                provider_account_id,
                msg,
                cached_recipient_pid,
                known_thread_ids,
            ))
            .await
        }
        OutboundPayload::LinkedinInmail(msg) => {
            if !client.is_v2() {
                let recipient_pid = resolve_or_reuse_linkedin_provider_id(
                    client,
                    provider_account_id,
                    &msg.recipient,
                    cached_recipient_pid,
                )
                .await
                .map_err(|e| DispatchFailure::new(e, None, None))?;

                let resp = client
                    .start_chat(&StartChatPayload {
                        account_id: provider_account_id.to_owned(),
                        attendee_provider_id: recipient_pid.clone(),
                        text: msg.body.clone(),
                        subject: Some(msg.subject.trim().to_owned()),
                        inmail: true,
                        linkedin_api: msg.linkedin_api.map(|f| f.as_unipile_str().to_owned()),
                    })
                    .await
                    .map_err(|e| DispatchFailure::new(e, Some(recipient_pid.clone()), None))?;
                let ids = OutboundIds {
                    provider_message_id: resp.message_id.filter(|s| !s.is_empty()),
                    provider_chat_id: resp.chat_id.filter(|s| !s.is_empty()),
                    provider_tracking_id: None,
                    provider_immutable_id: None,
                };
                if !ids.has_any() {
                    return Err(DispatchFailure::new(
                        ProviderCallError::Uncertain {
                            http_status: Some(201),
                            code: "provider/missing_outbound_id".into(),
                            detail: "InMail 2xx response omitted chat_id and message_id; reconcile before retrying.".into(),
                            req_id: None,
                        },
                        Some(recipient_pid),
                        None,
                    ));
                }
                return Ok(DispatchSuccess {
                    ids,
                    recipient_provider_id: Some(recipient_pid),
                });
            }

            // Unipile V2 InMail path: reject unsupported Recruiter immediately, preflight live
            // credits via GET /v2/{account_id}/linkedin/inmail-credits, prefer Sales Navigator
            // before Classic when appropriate, and fail closed when credits are exhausted.
            Box::pin(dispatch_v2_linkedin_inmail(
                client,
                provider_account_id,
                msg,
                cached_recipient_pid,
            ))
            .await
        }
        OutboundPayload::LinkedinNewsletterUnsupported { .. } => unreachable!(),
    }
}

async fn dispatch_v2_linkedin_message(
    client: &UnipileClient,
    provider_account_id: &str,
    msg: &LinkedinMessage,
    cached_recipient_pid: Option<&str>,
    known_thread_ids: &[String],
) -> std::result::Result<DispatchSuccess, DispatchFailure> {
    let expected_peer = resolve_linkedin_peer(
        client,
        provider_account_id,
        &msg.recipient,
        cached_recipient_pid,
    )
    .await
    .map_err(|e| DispatchFailure::new(e, None, None))?;

    let target_chat_id = if let Some(explicit_chat_id) = msg
        .existing_chat_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let chat = client
            .get_chat(provider_account_id, explicit_chat_id)
            .await
            .map_err(|e| DispatchFailure::new(e, Some(expected_peer.provider_id.clone()), None))?;
        if !chat.is_1to1 {
            return Err(DispatchFailure::new(
                ProviderCallError::Permanent {
                    http_status: 422,
                    code: "v2/chat_not_1to1".into(),
                    detail: "Refusing to reply to a non-1:1 LinkedIn group or channel chat.".into(),
                    req_id: None,
                },
                Some(expected_peer.provider_id),
                None,
            ));
        }
        if chat.read_only {
            return Err(DispatchFailure::new(
                ProviderCallError::Permanent {
                    http_status: 422,
                    code: "v2/chat_read_only".into(),
                    detail: "LinkedIn chat is read-only or disabled.".into(),
                    req_id: None,
                },
                Some(expected_peer.provider_id),
                None,
            ));
        }
        if !expected_peer.matches_chat(&chat) {
            return Err(DispatchFailure::new(
                ProviderCallError::Permanent {
                    http_status: 422,
                    code: "v2/chat_peer_mismatch".into(),
                    detail:
                        "Existing LinkedIn chat peer does not match the intended contact recipient."
                            .into(),
                    req_id: None,
                },
                Some(expected_peer.provider_id),
                None,
            ));
        }
        Some(explicit_chat_id.to_owned())
    } else {
        let mut matched = None;
        let mut saw_peer_mismatch = false;
        for candidate in known_thread_ids {
            match client.get_chat(provider_account_id, candidate).await {
                Ok(chat) => {
                    if chat.is_1to1 && !chat.read_only && expected_peer.matches_chat(&chat) {
                        matched = Some(candidate.clone());
                        break;
                    }
                    if chat.is_1to1 && !chat.read_only {
                        saw_peer_mismatch = true;
                    }
                }
                Err(ProviderCallError::Permanent {
                    http_status: 404, ..
                }) => {}
                Err(err) => {
                    return Err(DispatchFailure::new(
                        err,
                        Some(expected_peer.provider_id),
                        None,
                    ));
                }
            }
        }
        if matched.is_none() && saw_peer_mismatch {
            return Err(DispatchFailure::new(
                ProviderCallError::Permanent {
                    http_status: 422,
                    code: "v2/chat_peer_mismatch".into(),
                    detail: "Known LinkedIn thread for this contact and sender belongs to a different peer; refusing to send.".into(),
                    req_id: None,
                },
                Some(expected_peer.provider_id),
                None,
            ));
        }
        matched
    };

    if let Some(chat_id) = target_chat_id {
        let resp = client
            .send_chat_message(&chat_id, provider_account_id, &msg.body)
            .await
            .map_err(|e| {
                DispatchFailure::new(
                    e,
                    Some(expected_peer.provider_id.clone()),
                    Some(chat_id.clone()),
                )
            })?;
        let Some(message_id) = resp.message_id.filter(|s| !s.is_empty()) else {
            return Err(DispatchFailure::new(
                ProviderCallError::Uncertain {
                    http_status: Some(201),
                    code: "provider/missing_outbound_id".into(),
                    detail:
                        "Chat message 2xx response omitted message_id; reconcile before retrying."
                            .into(),
                    req_id: None,
                },
                Some(expected_peer.provider_id),
                Some(chat_id),
            ));
        };
        return Ok(DispatchSuccess {
            ids: OutboundIds {
                provider_message_id: Some(message_id),
                provider_chat_id: Some(chat_id),
                provider_tracking_id: None,
                provider_immutable_id: None,
            },
            recipient_provider_id: Some(expected_peer.provider_id),
        });
    }

    let resp = client
        .start_chat(&StartChatPayload {
            account_id: provider_account_id.to_owned(),
            attendee_provider_id: expected_peer.provider_id.clone(),
            text: msg.body.clone(),
            subject: None,
            inmail: false,
            linkedin_api: None,
        })
        .await
        .map_err(|e| DispatchFailure::new(e, Some(expected_peer.provider_id.clone()), None))?;
    let ids = OutboundIds {
        provider_message_id: resp.message_id.filter(|s| !s.is_empty()),
        provider_chat_id: resp.chat_id.filter(|s| !s.is_empty()),
        provider_tracking_id: None,
        provider_immutable_id: None,
    };
    if !ids.has_any() {
        return Err(DispatchFailure::new(
            ProviderCallError::Uncertain {
                http_status: Some(201),
                code: "provider/missing_outbound_id".into(),
                detail: "Start-chat 2xx response omitted chat_id and message_id; reconcile before retrying.".into(),
                req_id: None,
            },
            Some(expected_peer.provider_id),
            None,
        ));
    }
    Ok(DispatchSuccess {
        ids,
        recipient_provider_id: Some(expected_peer.provider_id),
    })
}

async fn dispatch_v2_linkedin_inmail(
    client: &UnipileClient,
    provider_account_id: &str,
    msg: &LinkedinInmail,
    cached_recipient_pid: Option<&str>,
) -> std::result::Result<DispatchSuccess, DispatchFailure> {
    if msg.linkedin_api == Some(LinkedinApiFlavor::Recruiter) {
        return Err(DispatchFailure::new(
            ProviderCallError::Permanent {
                http_status: 400,
                code: "v2/linkedin_recruiter_signature_required".into(),
                detail: "Unipile v2 LinkedIn Recruiter InMail requires specifics.linkedin.recruiter.signature, which Harksome does not carry.".into(),
                req_id: None,
            },
            None,
            None,
        ));
    }
    let credits = client
        .linkedin_inmail_credits(provider_account_id)
        .await
        .map_err(|e| DispatchFailure::new(e, None, None))?;
    let recipient_is_sales_nav_id = msg.recipient.trim().starts_with("ACw");
    let chosen_api = select_v2_inmail_api(msg.linkedin_api, &credits, recipient_is_sales_nav_id)
        .map_err(|e| DispatchFailure::new(*e, None, None))?;

    let expected_peer = resolve_linkedin_peer(
        client,
        provider_account_id,
        &msg.recipient,
        cached_recipient_pid,
    )
    .await
    .map_err(|e| DispatchFailure::new(e, None, None))?;
    let send_recipient_id = match chosen_api {
        LinkedinApiFlavor::SalesNavigator => expected_peer
            .sales_profile_id
            .clone()
            .unwrap_or_else(|| expected_peer.provider_id.clone()),
        LinkedinApiFlavor::Classic | LinkedinApiFlavor::Recruiter => {
            expected_peer.provider_id.clone()
        }
    };

    let resp = client
        .start_chat(&StartChatPayload {
            account_id: provider_account_id.to_owned(),
            attendee_provider_id: send_recipient_id.clone(),
            text: msg.body.clone(),
            subject: Some(msg.subject.trim().to_owned()),
            inmail: true,
            linkedin_api: Some(chosen_api.as_unipile_str().to_owned()),
        })
        .await
        .map_err(|e| DispatchFailure::new(e, Some(send_recipient_id.clone()), None))?;
    let ids = OutboundIds {
        provider_message_id: resp.message_id.filter(|s| !s.is_empty()),
        provider_chat_id: resp.chat_id.filter(|s| !s.is_empty()),
        provider_tracking_id: None,
        provider_immutable_id: None,
    };
    if !ids.has_any() {
        return Err(DispatchFailure::new(
            ProviderCallError::Uncertain {
                http_status: Some(201),
                code: "provider/missing_outbound_id".into(),
                detail:
                    "InMail 2xx response omitted chat_id and message_id; reconcile before retrying."
                        .into(),
                req_id: None,
            },
            Some(send_recipient_id),
            None,
        ));
    }
    Ok(DispatchSuccess {
        ids,
        recipient_provider_id: Some(send_recipient_id),
    })
}

#[allow(clippy::too_many_arguments)]
async fn persist_provider_failure(
    tx: &mut PgConnection,
    workspace_id: Uuid,
    delivery_id: Uuid,
    unipile_account_id: Uuid,
    correlation_id: &str,
    attempt_count: i32,
    failure: DispatchFailure,
) -> Result<DeliveryOutcome> {
    let resolved_pid = failure.recipient_provider_id;
    let resolved_chat_id = failure.chat_id;
    match failure.err {
        ProviderCallError::Throttled {
            retry_after_at,
            http_status,
            code,
            detail,
            req_id,
            ..
        } => {
            sqlx::query(
                r#"UPDATE unipile_deliveries
                SET status='throttled', recipient_provider_id=coalesce($3, recipient_provider_id),
                    provider_chat_id=coalesce($9, provider_chat_id),
                    http_status=$4, error_code=$5, error_detail=$6, provider_request_id=$7,
                    retry_after_at=$8, updated_at=now()
                WHERE workspace_id=$1 AND id=$2"#,
            )
            .bind(workspace_id)
            .bind(delivery_id)
            .bind(&resolved_pid)
            .bind(http_status as i16)
            .bind(&code)
            .bind(&detail)
            .bind(&req_id)
            .bind(retry_after_at)
            .bind(&resolved_chat_id)
            .execute(tx)
            .await?;
            Ok(DeliveryOutcome::Throttled {
                delivery_id,
                correlation_id: correlation_id.to_owned(),
                retry_after_at,
                code,
                detail,
                attempt_count,
            })
        }
        ProviderCallError::Disconnected {
            account_status,
            http_status,
            code,
            detail,
            req_id,
        } => {
            sqlx::query(
                r#"UPDATE unipile_deliveries
                SET status='disconnected', recipient_provider_id=coalesce($3, recipient_provider_id),
                    provider_chat_id=coalesce($8, provider_chat_id),
                    http_status=$4, error_code=$5, error_detail=$6, provider_request_id=$7,
                    retry_after_at=NULL, updated_at=now()
                WHERE workspace_id=$1 AND id=$2"#,
            )
            .bind(workspace_id)
            .bind(delivery_id)
            .bind(&resolved_pid)
            .bind(http_status as i16)
            .bind(&code)
            .bind(&detail)
            .bind(&req_id)
            .bind(&resolved_chat_id)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE unipile_accounts SET status=$3, last_error_code=$4, last_error_detail=$5, updated_at=now() WHERE workspace_id=$1 AND id=$2 AND disconnected_at IS NULL",
            )
            .bind(workspace_id)
            .bind(unipile_account_id)
            .bind(account_status.as_str())
            .bind(&code)
            .bind(&detail)
            .execute(tx)
            .await?;
            Ok(DeliveryOutcome::Disconnected {
                delivery_id: Some(delivery_id),
                correlation_id: correlation_id.to_owned(),
                account_status,
                code,
                detail,
            })
        }
        ProviderCallError::Transient {
            http_status,
            code,
            detail,
            req_id,
            retry_after_at,
        } => {
            sqlx::query(
                r#"UPDATE unipile_deliveries
                SET status='transient_failure', recipient_provider_id=coalesce($3, recipient_provider_id),
                    provider_chat_id=coalesce($9, provider_chat_id),
                    http_status=$4, error_code=$5, error_detail=$6, provider_request_id=$7,
                    retry_after_at=$8, updated_at=now()
                WHERE workspace_id=$1 AND id=$2"#,
            )
            .bind(workspace_id)
            .bind(delivery_id)
            .bind(&resolved_pid)
            .bind(http_status.map(|s| s as i16))
            .bind(&code)
            .bind(&detail)
            .bind(&req_id)
            .bind(retry_after_at)
            .bind(&resolved_chat_id)
            .execute(tx)
            .await?;
            Ok(DeliveryOutcome::TransientFailure {
                delivery_id,
                correlation_id: correlation_id.to_owned(),
                code,
                detail,
                retry_after_at,
                attempt_count,
            })
        }
        ProviderCallError::Permanent {
            http_status,
            code,
            detail,
            req_id,
        } => {
            sqlx::query(
                r#"UPDATE unipile_deliveries
                SET status='permanent_failure', recipient_provider_id=coalesce($3, recipient_provider_id),
                    provider_chat_id=coalesce($8, provider_chat_id),
                    http_status=$4, error_code=$5, error_detail=$6, provider_request_id=$7,
                    retry_after_at=NULL, updated_at=now()
                WHERE workspace_id=$1 AND id=$2"#,
            )
            .bind(workspace_id)
            .bind(delivery_id)
            .bind(&resolved_pid)
            .bind(http_status as i16)
            .bind(&code)
            .bind(&detail)
            .bind(&req_id)
            .bind(&resolved_chat_id)
            .execute(tx)
            .await?;
            Ok(DeliveryOutcome::PermanentFailure {
                delivery_id: Some(delivery_id),
                correlation_id: correlation_id.to_owned(),
                http_status: Some(http_status),
                code,
                detail,
            })
        }
        ProviderCallError::Uncertain {
            http_status,
            code,
            detail,
            req_id,
        } => {
            sqlx::query(
                r#"UPDATE unipile_deliveries
                SET status='uncertain', recipient_provider_id=coalesce($3, recipient_provider_id),
                    provider_chat_id=coalesce($8, provider_chat_id),
                    http_status=$4, error_code=$5, error_detail=$6, provider_request_id=$7,
                    retry_after_at=NULL, updated_at=now()
                WHERE workspace_id=$1 AND id=$2"#,
            )
            .bind(workspace_id)
            .bind(delivery_id)
            .bind(&resolved_pid)
            .bind(http_status.map(|s| s as i16))
            .bind(&code)
            .bind(&detail)
            .bind(&req_id)
            .bind(&resolved_chat_id)
            .execute(tx)
            .await?;
            Ok(DeliveryOutcome::Uncertain {
                delivery_id,
                correlation_id: correlation_id.to_owned(),
                http_status,
                code,
                detail,
                reconcilable: true,
                attempt_count,
            })
        }
    }
}

async fn reconcile_email(
    client: &UnipileClient,
    row: &DeliveryRow,
) -> Result<Option<OutboundIds>, ProviderCallError> {
    let emails = client
        .list_sent_emails(&row.provider_account_id, 50)
        .await?;
    for item in emails {
        let header_match = item.headers.iter().any(|h| {
            h.name.eq_ignore_ascii_case(CORRELATION_HEADER) && h.value.trim() == row.correlation_id
        });
        if !header_match {
            continue;
        }
        let recipient_match = item.to_attendees.iter().chain(&item.to).any(|r| {
            r.identifier
                .as_deref()
                .or(r.email.as_deref())
                .is_some_and(|addr| addr.trim().eq_ignore_ascii_case(&row.recipient))
        });
        if !recipient_match {
            continue;
        }
        let ids = OutboundIds {
            provider_message_id: item.provider_id.or(item.id),
            provider_chat_id: None,
            provider_tracking_id: item.tracking_id,
            provider_immutable_id: item.provider_immutable_id,
        };
        if ids.has_any() {
            return Ok(Some(ids));
        }
    }
    Ok(None)
}

async fn reconcile_linkedin(
    client: &UnipileClient,
    row: &DeliveryRow,
) -> Result<Option<OutboundIds>, ProviderCallError> {
    let chat_ids: Vec<String> = if let Some(chat_id) = &row.provider_chat_id {
        vec![chat_id.clone()]
    } else {
        let pid = match &row.recipient_provider_id {
            Some(existing) if !existing.is_empty() => existing.clone(),
            _ => {
                resolve_or_reuse_linkedin_provider_id(
                    client,
                    &row.provider_account_id,
                    &row.recipient,
                    None,
                )
                .await?
            }
        };
        let chats = client.list_chats(&row.provider_account_id, 50).await?;
        chats
            .into_iter()
            .filter(|c| {
                c.attendee_provider_id
                    .as_deref()
                    .is_some_and(|obs| linkedin_provider_id_matches(&pid, obs))
                    || c.attendees.iter().any(|a| {
                        a.provider_id
                            .as_deref()
                            .is_some_and(|obs| linkedin_provider_id_matches(&pid, obs))
                    })
            })
            .map(|c| c.id)
            .collect()
    };

    let window_start = row.created_at - ChronoDuration::seconds(60);
    let mut matches = Vec::new();
    for chat_id in chat_ids {
        let messages = client
            .list_chat_messages_for_account(&row.provider_account_id, &chat_id, 25)
            .await?;
        for msg in messages {
            let sent_by_us =
                msg.is_sender.as_bool() == Some(true) || msg.is_sender.as_i64() == Some(1);
            if !sent_by_us {
                continue;
            }
            if let Some(ts) = msg.timestamp
                && ts < window_start
            {
                continue;
            }
            let Some(text) = msg.text.as_deref() else {
                continue;
            };
            if Sha256::digest(text.as_bytes()).to_vec() == row.body_sha256 {
                matches.push(OutboundIds {
                    provider_message_id: Some(msg.id),
                    provider_chat_id: Some(chat_id.clone()),
                    provider_tracking_id: None,
                    provider_immutable_id: None,
                });
            }
        }
    }
    // Only confirm when unambiguously matched to one outbound message.
    if matches.len() == 1 {
        Ok(matches.into_iter().next())
    } else {
        Ok(None)
    }
}

// ---------------------------------------------------------------------------
// Minimal owner-only `/api/command` bindings
// ---------------------------------------------------------------------------

pub(crate) fn dsn_policy_from_env() -> DsnPolicy {
    if std::env::var("COMET_UNIPILE_SIMULATED_LOOPBACK").as_deref() == Ok("1") {
        DsnPolicy::LoopbackHttpOnly
    } else {
        DsnPolicy::ProductionHttpsOnly
    }
}

struct ParsedSignedNotify {
    payload: HostedAuthNotifyPayload,
    expected_flow: Option<&'static str>,
    account_scope_id: Option<String>,
    account_blocked: bool,
}

fn parse_hosted_auth_notify_body(raw_body: &[u8]) -> Result<ParsedSignedNotify> {
    if let Ok(v1) = serde_json::from_slice::<HostedAuthNotifyPayload>(raw_body) {
        return Ok(ParsedSignedNotify {
            payload: v1,
            expected_flow: None,
            account_scope_id: None,
            account_blocked: false,
        });
    }
    let root: Value = serde_json::from_slice(raw_body)
        .map_err(|_| anyhow!("Invalid Hosted Auth notify payload JSON"))?;
    let event_type = root
        .get("type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("Invalid Hosted Auth notify payload JSON"))?;
    let (mapped_status, expected_flow) = match event_type.to_ascii_lowercase().as_str() {
        "account.add" => ("CREATION_SUCCESS", Some("create")),
        "account.reconnect" => ("RECONNECTED", Some("reconnect")),
        _ => bail!("Unsupported Hosted Auth webhook event type '{event_type}'"),
    };
    let payload = root
        .get("payload")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("Missing payload object in Hosted Auth webhook event"))?;
    let payload_state = payload
        .get("state")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let root_state = root
        .get("state")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let (Some(ps), Some(rs)) = (payload_state, root_state) {
        ensure!(
            ps == rs,
            "Conflicting state tokens in Hosted Auth webhook event"
        );
    }
    let state = payload_state
        .or(root_state)
        .ok_or_else(|| anyhow!("Missing state token in Hosted Auth webhook event"))?;
    let top_account_id = root
        .get("account_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let payload_account_id = payload
        .get("account_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let inner_account_id = payload
        .get("account")
        .and_then(|a| a.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut resolved_account_id: Option<&str> = None;
    for candidate in [top_account_id, payload_account_id, inner_account_id]
        .into_iter()
        .flatten()
    {
        if let Some(prev) = resolved_account_id {
            ensure!(
                prev == candidate,
                "Conflicting account_id fields in Hosted Auth webhook event"
            );
        } else {
            resolved_account_id = Some(candidate);
        }
    }
    let account_id = resolved_account_id
        .ok_or_else(|| anyhow!("Missing account_id in Hosted Auth webhook event"))?;

    let top_scope = root
        .get("account_scope_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let payload_scope = payload
        .get("account_scope_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let inner_scope = payload
        .get("account")
        .and_then(|a| a.get("account_scope_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut resolved_scope: Option<&str> = None;
    for candidate in [top_scope, payload_scope, inner_scope]
        .into_iter()
        .flatten()
    {
        if let Some(prev) = resolved_scope {
            ensure!(
                prev == candidate,
                "Conflicting account_scope_id fields in Hosted Auth webhook event"
            );
        } else {
            resolved_scope = Some(candidate);
        }
    }
    let nested_locked = payload
        .get("account")
        .and_then(|a| a.get("is_locked"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let nested_deleted = payload
        .get("account")
        .and_then(|a| a.get("status"))
        .and_then(Value::as_str)
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("deleted"));

    Ok(ParsedSignedNotify {
        payload: HostedAuthNotifyPayload {
            status: mapped_status.to_owned(),
            account_id: account_id.to_owned(),
            name: state.to_owned(),
        },
        expected_flow,
        account_scope_id: resolved_scope.map(str::to_owned),
        account_blocked: nested_locked || nested_deleted,
    })
}

fn server_hosted_redirect_url_from_env(policy: DsnPolicy) -> Result<Option<String>> {
    #[cfg(test)]
    if let Ok(Some(override_url)) = TEST_HOSTED_REDIRECT_URL_OVERRIDE.try_with(Clone::clone) {
        return override_url
            .map(|u| {
                validate_hosted_redirect_url("redirect_uri", &u, policy).map(|x| x.to_string())
            })
            .transpose();
    }
    if let Some(url) = server_redirect_url_from_env(
        "COMET_UNIPILE_HOSTED_AUTH_SUCCESS_REDIRECT_URL",
        "success_redirect_url",
        policy,
    )? {
        return Ok(Some(url));
    }
    if crate::live::v2() {
        if let Some(url) = server_redirect_url_from_env(
            "COMET_UNIPILE_HOSTED_AUTH_REDIRECT_URI",
            "redirect_uri",
            policy,
        )? {
            return Ok(Some(url));
        }
        return crate::account_callbacks::configured_hosted_auth_notify_url_from_env(policy);
    }
    Ok(None)
}

fn server_redirect_url_from_env(
    var: &str,
    label: &str,
    policy: DsnPolicy,
) -> Result<Option<String>> {
    match std::env::var(var) {
        Ok(v) if !v.trim().is_empty() => Ok(Some(
            validate_hosted_redirect_url(label, &v, policy)?.to_string(),
        )),
        Ok(_) | Err(std::env::VarError::NotPresent) => Ok(None),
        Err(e) => Err(anyhow!("Invalid {var}: {e}")),
    }
}

fn opt_str<'a>(v: &'a Value, key: &str, max: usize) -> Result<Option<&'a str>> {
    if v.get(key).is_none() || v[key].is_null() {
        return Ok(None);
    }
    let s = v[key]
        .as_str()
        .ok_or_else(|| anyhow!("Expected text for {key}"))?
        .trim();
    ensure!(
        !s.is_empty() && s.len() <= max && !s.contains('\0'),
        "Invalid {key}"
    );
    Ok(Some(s))
}

fn req_str<'a>(v: &'a Value, key: &str, max: usize) -> Result<&'a str> {
    opt_str(v, key, max)?.ok_or_else(|| anyhow!("Missing string: {key}"))
}

fn req_uuid(v: &Value, key: &str) -> Result<Uuid> {
    Ok(req_str(v, key, 36)?.parse()?)
}

fn opt_uuid(v: &Value, key: &str) -> Result<Option<Uuid>> {
    opt_str(v, key, 36)?.map(|s| Ok(s.parse()?)).transpose()
}

/// Execute an owner-only Unipile command routed from `crm::run`.
/// Verifies actor authority in DB and never holds a DB transaction across HTTP requests.
pub(crate) async fn run_owner_command(
    db: &PgPool,
    actor: &Actor,
    name: &str,
    v: Value,
    idempotency_header: Option<&str>,
) -> Result<Value> {
    ensure!(v.is_object(), "Arguments must be an object");
    let a = sqlx::query_as::<_, Actor>(
        "SELECT id,workspace_id,name,human,can_write,can_publish,send_mode FROM actors WHERE id=$1 AND workspace_id=$2 AND enabled",
    )
    .bind(actor.id)
    .bind(actor.workspace_id)
    .fetch_one(db)
    .await?;
    ensure!(a.human, "Human authority required");

    match name {
        "unipile_account_list" => return read_account_list(db, a.workspace_id, &v).await,
        "unipile_account_get" => return read_account_get(db, a.workspace_id, &v).await,
        "unipile_delivery_list" => return read_delivery_list(db, a.workspace_id, &v).await,
        _ => {}
    }

    let key = idempotency_header.unwrap_or("").trim().to_owned();
    ensure!(
        !key.is_empty() && key.len() <= 128,
        "Idempotency key required"
    );
    let hash = Sha256::digest(serde_json::to_vec(&(name, &v))?).to_vec();

    if let Some(prev) = sqlx::query(
        "SELECT request_hash,result FROM commands WHERE workspace_id=$1 AND actor_id=$2 AND request_key=$3",
    )
    .bind(a.workspace_id)
    .bind(a.id)
    .bind(&key)
    .fetch_optional(db)
    .await?
    {
        ensure!(
            prev.get::<Vec<u8>, _>(0) == hash,
            "Idempotency key belongs to a different intent"
        );
        return Ok(prev.get(1));
    }

    let policy = dsn_policy_from_env();
    let (response, stored_response) = match name {
        "unipile_account_import" => return import::existing(db, &a, &v, policy, &key, &hash).await,
        "unipile_connect_start" => {
            ensure!(
                v.get("notify_url").is_none_or(Value::is_null),
                "notify_url must be configured on the server, not supplied per request"
            );
            ensure!(
                v.get("success_redirect_url").is_none_or(Value::is_null)
                    && v.get("failure_redirect_url").is_none_or(Value::is_null)
                    && v.get("redirect_uri").is_none_or(Value::is_null),
                "redirect URLs must be configured on the server, not supplied per request"
            );
            let sender_id = req_uuid(&v, "sender_id")?;
            let sender = load_unipile_sender(db, a.workspace_id, sender_id).await?;
            let is_self_service = is_self_service_credential_ref(sender.credential_ref.as_deref());
            let client = if is_self_service {
                ensure!(
                    crate::live::v2() && crate::live::self_service_mailboxes(),
                    "Self-service Unipile mailbox onboarding is not enabled on this server"
                );
                ensure!(
                    sender.channel == "email",
                    "Self-service mailbox onboarding supports email senders only"
                );
                ensure!(
                    !sender.enabled,
                    "Disable the sender before connecting a mailbox"
                );
                resolve_self_service_client(policy)?
            } else {
                ensure!(
                    !crate::live::v2(),
                    "Use account import for shared Unipile V2 accounts"
                );
                let allowlist = workspace_allowlist_from_env()?;
                resolve_sender_client(db, a.workspace_id, sender_id, &allowlist, policy).await?
            };
            let effective_policy = client.config().policy();
            if is_self_service {
                ensure!(
                    self_service_hosted_auth_ready(effective_policy)?,
                    "Self-service Hosted Auth requires signed callbacks (COMET_UNIPILE_HOSTED_AUTH_ENABLED=1, COMET_UNIPILE_HOSTED_AUTH_NOTIFY_URL, and COMET_UNIPILE_HOSTED_AUTH_SECRET)"
                );
            }
            let providers = v
                .get("providers")
                .filter(|x| !x.is_null())
                .map(|x| serde_json::from_value::<Vec<String>>(x.clone()))
                .transpose()?;
            let success_redirect_url = server_hosted_redirect_url_from_env(effective_policy)?;
            if is_self_service {
                ensure!(
                    success_redirect_url.is_some(),
                    "Self-service Hosted Auth requires a server-configured redirect_uri (COMET_UNIPILE_HOSTED_AUTH_REDIRECT_URI or COMET_UNIPILE_HOSTED_AUTH_NOTIFY_URL)"
                );
            }
            let opts = ConnectStartOptions {
                providers,
                ttl_minutes: v["ttl_minutes"].as_i64(),
                success_redirect_url,
                failure_redirect_url: server_redirect_url_from_env(
                    "COMET_UNIPILE_HOSTED_AUTH_FAILURE_REDIRECT_URL",
                    "failure_redirect_url",
                    effective_policy,
                )?,
                notify_url: if is_self_service {
                    None
                } else {
                    crate::account_callbacks::configured_hosted_auth_notify_url_from_env(
                        effective_policy,
                    )?
                },
            };
            let started = UnipileAccountService::start_connect(
                db,
                &client,
                a.workspace_id,
                a.id,
                sender_id,
                opts,
            )
            .await?;
            let resp = serde_json::to_value(&started)?;
            // Never persist one-time Hosted Auth URLs in `commands`.
            let stored = json!({
                "session_id": started.session_id,
                "sender_id": started.sender_id,
                "flow_type": started.flow_type,
                "expires_at": started.expires_at,
                "url": Value::Null,
                "note": "Hosted auth URL is returned once; start a new session if expired."
            });
            (resp, stored)
        }
        "unipile_reconnect_start" => {
            ensure!(
                v.get("notify_url").is_none_or(Value::is_null),
                "notify_url must be configured on the server, not supplied per request"
            );
            ensure!(
                v.get("success_redirect_url").is_none_or(Value::is_null)
                    && v.get("failure_redirect_url").is_none_or(Value::is_null)
                    && v.get("redirect_uri").is_none_or(Value::is_null),
                "redirect URLs must be configured on the server, not supplied per request"
            );
            let sender_id = req_uuid(&v, "sender_id")?;
            let sender = load_unipile_sender(db, a.workspace_id, sender_id).await?;
            let is_self_service = is_self_service_credential_ref(sender.credential_ref.as_deref());
            let client = if is_self_service {
                ensure!(
                    crate::live::v2() && crate::live::self_service_mailboxes(),
                    "Self-service Unipile mailbox onboarding is not enabled on this server"
                );
                ensure!(
                    sender.channel == "email",
                    "Self-service mailbox onboarding supports email senders only"
                );
                resolve_self_service_client(policy)?
            } else {
                ensure!(
                    !crate::live::v2(),
                    "Use account import for shared Unipile V2 accounts"
                );
                let allowlist = workspace_allowlist_from_env()?;
                resolve_sender_client(db, a.workspace_id, sender_id, &allowlist, policy).await?
            };
            let effective_policy = client.config().policy();
            if is_self_service {
                ensure!(
                    self_service_hosted_auth_ready(effective_policy)?,
                    "Self-service Hosted Auth requires signed callbacks (COMET_UNIPILE_HOSTED_AUTH_ENABLED=1, COMET_UNIPILE_HOSTED_AUTH_NOTIFY_URL, and COMET_UNIPILE_HOSTED_AUTH_SECRET)"
                );
            }
            let success_redirect_url = server_hosted_redirect_url_from_env(effective_policy)?;
            if is_self_service {
                ensure!(
                    success_redirect_url.is_some(),
                    "Self-service Hosted Auth requires a server-configured redirect_uri (COMET_UNIPILE_HOSTED_AUTH_REDIRECT_URI or COMET_UNIPILE_HOSTED_AUTH_NOTIFY_URL)"
                );
            }
            let opts = ReconnectStartOptions {
                ttl_minutes: v["ttl_minutes"].as_i64(),
                success_redirect_url,
                failure_redirect_url: server_redirect_url_from_env(
                    "COMET_UNIPILE_HOSTED_AUTH_FAILURE_REDIRECT_URL",
                    "failure_redirect_url",
                    effective_policy,
                )?,
                notify_url: if is_self_service {
                    None
                } else {
                    crate::account_callbacks::configured_hosted_auth_notify_url_from_env(
                        effective_policy,
                    )?
                },
            };
            let started = UnipileAccountService::start_reconnect(
                db,
                &client,
                a.workspace_id,
                a.id,
                sender_id,
                opts,
            )
            .await?;
            let resp = serde_json::to_value(&started)?;
            let stored = json!({
                "session_id": started.session_id,
                "sender_id": started.sender_id,
                "flow_type": started.flow_type,
                "expires_at": started.expires_at,
                "url": Value::Null,
                "note": "Hosted auth reconnect URL is returned once; start a new session if expired."
            });
            (resp, stored)
        }
        "unipile_connect_complete" => {
            let sender_id = req_uuid(&v, "sender_id")?;
            let notify_body = opt_str(&v, "notify_body", 8192)?;
            let unipile_signature = opt_str(&v, "unipile_signature", 512)?;
            let (Some(notify_body), Some(unipile_signature)) = (notify_body, unipile_signature)
            else {
                bail!(
                    "Authoritative signed Hosted Auth callback proof (notify_body and unipile_signature) is required to complete connection; arbitrary provider_account_id values are not accepted."
                );
            };
            let expected_account_id = opt_str(&v, "provider_account_id", 200)?;
            let sender = load_unipile_sender(db, a.workspace_id, sender_id).await?;
            let client = if is_self_service_credential_ref(sender.credential_ref.as_deref()) {
                ensure!(
                    sender.channel == "email",
                    "Self-service mailbox onboarding supports email senders only"
                );
                resolve_self_service_client(policy)?
            } else {
                let allowlist = workspace_allowlist_from_env()?;
                resolve_sender_client(db, a.workspace_id, sender_id, &allowlist, policy).await?
            };
            let record = UnipileAccountService::handle_signed_hosted_auth_notify(
                db,
                &client,
                Some(a.workspace_id),
                Some(sender_id),
                Some(a.id),
                expected_account_id,
                unipile_signature,
                notify_body.as_bytes(),
                Utc::now(),
                300,
            )
            .await?;
            let out = serde_json::to_value(&record)?;
            (out.clone(), out)
        }
        "unipile_account_sync" => {
            let sender_id = req_uuid(&v, "sender_id")?;
            let sender = load_unipile_sender(db, a.workspace_id, sender_id).await?;
            let client = if is_self_service_credential_ref(sender.credential_ref.as_deref()) {
                ensure!(
                    sender.channel == "email",
                    "Self-service mailbox onboarding supports email senders only"
                );
                resolve_self_service_client(policy)?
            } else {
                let allowlist = workspace_allowlist_from_env()?;
                resolve_sender_client(db, a.workspace_id, sender_id, &allowlist, policy).await?
            };
            let record =
                UnipileAccountService::sync_account(db, &client, a.workspace_id, a.id, sender_id)
                    .await?;
            let out = serde_json::to_value(&record)?;
            (out.clone(), out)
        }
        "unipile_account_disconnect" => {
            let sender_id = req_uuid(&v, "sender_id")?;
            let sender = load_unipile_sender(db, a.workspace_id, sender_id).await?;
            let is_self_service = is_self_service_credential_ref(sender.credential_ref.as_deref());
            let revoke_remote = v["revoke_remote"].as_bool().unwrap_or(if is_self_service {
                true
            } else {
                !crate::live::v2()
            });
            if !is_self_service {
                ensure!(
                    !crate::live::v2() || !revoke_remote,
                    "Shared Unipile accounts can only be disconnected locally"
                );
            }
            let revoke_provider_session = v["revoke_provider_session"].as_bool().unwrap_or(true);
            let client = if revoke_remote {
                if is_self_service {
                    ensure!(
                        sender.channel == "email",
                        "Self-service mailbox onboarding supports email senders only"
                    );
                    let active_caps: Option<Value> = sqlx::query_scalar(
                        "SELECT capabilities FROM unipile_accounts WHERE workspace_id=$1 AND sender_id=$2 AND disconnected_at IS NULL",
                    )
                    .bind(a.workspace_id)
                    .bind(sender_id)
                    .fetch_optional(db)
                    .await?;
                    if let Some(caps) = active_caps {
                        ensure!(
                            caps["imported"].as_bool() != Some(true)
                                && caps["self_service"].as_bool() == Some(true),
                            "Only self-service Unipile accounts can be remotely removed in V2 mode"
                        );
                    }
                    Some(resolve_self_service_client(policy)?)
                } else {
                    let allowlist = workspace_allowlist_from_env()?;
                    Some(
                        resolve_sender_client(db, a.workspace_id, sender_id, &allowlist, policy)
                            .await?,
                    )
                }
            } else {
                None
            };
            let record = UnipileAccountService::disconnect_account(
                db,
                client.as_ref(),
                a.workspace_id,
                a.id,
                sender_id,
                revoke_remote,
                revoke_provider_session,
            )
            .await?;
            let out = serde_json::to_value(&record)?;
            (out.clone(), out)
        }
        _ => bail!("Unsupported Unipile command"),
    };

    sqlx::query(
        "INSERT INTO commands(workspace_id,actor_id,request_key,request_hash,result) VALUES($1,$2,$3,$4,$5) ON CONFLICT(workspace_id,actor_id,request_key) DO NOTHING",
    )
    .bind(a.workspace_id)
    .bind(a.id)
    .bind(&key)
    .bind(&hash)
    .bind(&stored_response)
    .execute(db)
    .await?;

    Ok(response)
}

async fn read_account_list(db: &PgPool, workspace_id: Uuid, v: &Value) -> Result<Value> {
    let limit = v["limit"].as_i64().unwrap_or(25).clamp(1, 100);
    let after = opt_uuid(v, "after_id")?;
    let channel = opt_str(v, "channel", 20)?;

    #[derive(sqlx::FromRow)]
    struct RowData {
        id: Uuid,
        name: String,
        channel: String,
        address: String,
        provider: String,
        credential_ref: Option<String>,
        enabled: bool,
        version: i64,
        account_id: Option<Uuid>,
        provider_account_id: Option<String>,
        provider_type: Option<String>,
        account_status: Option<String>,
        provider_status: Option<String>,
        capabilities: Option<Value>,
        last_error_code: Option<String>,
        last_synced_at: Option<DateTime<Utc>>,
        connected_at: Option<DateTime<Utc>>,
        reconnected_at: Option<DateTime<Utc>>,
        disconnected_at: Option<DateTime<Utc>>,
    }

    let rows = sqlx::query_as::<_, RowData>(
        r#"SELECT s.id,s.name,s.channel,s.address,s.provider,s.credential_ref,s.enabled,s.version,
                  u.id AS account_id,u.provider_account_id,u.provider_type,u.status AS account_status,
                  u.provider_status,u.capabilities,u.last_error_code,u.last_synced_at,
                  u.connected_at,u.reconnected_at,u.disconnected_at
           FROM sender_accounts s
           LEFT JOIN LATERAL (
               SELECT * FROM unipile_accounts ua
               WHERE ua.workspace_id=s.workspace_id AND ua.sender_id=s.id
               ORDER BY (ua.disconnected_at IS NULL) DESC, ua.updated_at DESC
               LIMIT 1
           ) u ON true
           WHERE s.workspace_id=$1 AND s.provider='unipile'
             AND ($2::text IS NULL OR s.channel=$2)
             AND ($3::uuid IS NULL OR s.id>$3)
           ORDER BY s.id LIMIT $4"#,
    )
    .bind(workspace_id)
    .bind(channel)
    .bind(after)
    .bind(limit)
    .fetch_all(db)
    .await?;

    let allowlist = workspace_allowlist_from_env().ok();
    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let snap = r.account_status.as_ref().map(|st| AccountBindingSnapshot {
                status: st.clone(),
                provider_type: r.provider_type.clone().unwrap_or_else(|| "unknown".into()),
                capabilities: r.capabilities.clone().unwrap_or_else(|| json!({})),
                disconnected_at: r.disconnected_at,
            });
            let cred_status = evaluate_credential_status(
                workspace_id,
                r.credential_ref.as_deref(),
                allowlist.as_ref(),
            );
            let readiness = compute_sender_readiness_for_sender(
                workspace_id,
                r.id,
                &r.channel,
                &r.provider,
                &r.address,
                r.enabled,
                cred_status,
                snap.as_ref(),
            );
            json!({
                "sender_id": r.id,
                "name": r.name,
                "channel": r.channel,
                "address": r.address,
                "credential_ref": r.credential_ref,
                "self_service": is_self_service_credential_ref(r.credential_ref.as_deref()),
                "enabled": r.enabled,
                "version": r.version,
                "account": r.account_id.map(|id| json!({
                    "id": id,
                    "provider_account_id": r.provider_account_id,
                    "provider_type": r.provider_type,
                    "status": r.account_status,
                    "provider_status": r.provider_status,
                    "capabilities": r.capabilities,
                    "last_error_code": r.last_error_code,
                    "connected_at": r.connected_at,
                    "reconnected_at": r.reconnected_at,
                    "last_synced_at": r.last_synced_at,
                    "disconnected_at": r.disconnected_at,
                })),
                "readiness": readiness,
            })
        })
        .collect();

    let external_delivery = if crate::live::workspace_allowed(workspace_id) {
        #[derive(sqlx::FromRow)]
        struct EnabledLiveRow {
            id: Uuid,
            channel: String,
            address: String,
            provider: String,
            credential_ref: Option<String>,
            enabled: bool,
            account_status: Option<String>,
            provider_type: Option<String>,
            capabilities: Option<Value>,
            disconnected_at: Option<DateTime<Utc>>,
        }
        let live_rows = sqlx::query_as::<_, EnabledLiveRow>(
            r#"SELECT s.id,s.channel,s.address,s.provider,s.credential_ref,s.enabled,
                      u.status AS account_status,u.provider_type,u.capabilities,u.disconnected_at
               FROM sender_accounts s
               LEFT JOIN LATERAL (
                   SELECT status,provider_type,capabilities,disconnected_at
                   FROM unipile_accounts ua
                   WHERE ua.workspace_id=s.workspace_id AND ua.sender_id=s.id
                   ORDER BY (ua.disconnected_at IS NULL) DESC, ua.updated_at DESC
                   LIMIT 1
               ) u ON true
               WHERE s.workspace_id=$1 AND s.provider='unipile' AND s.enabled"#,
        )
        .bind(workspace_id)
        .fetch_all(db)
        .await?;
        live_rows.into_iter().any(|r| {
            let snap = r.account_status.map(|st| AccountBindingSnapshot {
                status: st,
                provider_type: r.provider_type.unwrap_or_else(|| "unknown".into()),
                capabilities: r.capabilities.unwrap_or_else(|| json!({})),
                disconnected_at: r.disconnected_at,
            });
            let cred_status = evaluate_credential_status(
                workspace_id,
                r.credential_ref.as_deref(),
                allowlist.as_ref(),
            );
            compute_sender_readiness_for_sender(
                workspace_id,
                r.id,
                &r.channel,
                &r.provider,
                &r.address,
                r.enabled,
                cred_status,
                snap.as_ref(),
            )
            .ready_for_delivery
        })
    } else {
        false
    };

    let policy = dsn_policy_from_env();
    let ss_enabled = crate::live::self_service_mailboxes();
    let ss_cfg = self_service_config_from_env(policy).ok().flatten();
    let ss_configured = ss_cfg.is_some();
    let ss_effective_policy = ss_cfg
        .as_ref()
        .map(|c| c.unipile_config().policy())
        .unwrap_or(policy);
    let ss_hosted_auth_ready = ss_configured
        && self_service_hosted_auth_ready(ss_effective_policy).unwrap_or(false)
        && server_hosted_redirect_url_from_env(ss_effective_policy)
            .ok()
            .flatten()
            .is_some();

    Ok(json!({
        "after_id": items.last().map(|x| &x["sender_id"]),
        "accounts": items,
        "external_delivery": external_delivery,
        "self_service": {
            "enabled": ss_enabled,
            "configured": ss_configured,
            "hosted_auth_ready": ss_hosted_auth_ready,
            "credential_ref": SELF_SERVICE_CREDENTIAL_REF,
            "channels": ["email"],
            "providers": ["google", "outlook", "imap"],
            "callback_mode": "signed_webhook_required",
        },
    }))
}

async fn read_account_get(db: &PgPool, workspace_id: Uuid, v: &Value) -> Result<Value> {
    let sender_id = req_uuid(v, "sender_id")?;
    let sender = load_unipile_sender(db, workspace_id, sender_id).await?;
    let account = sqlx::query_as::<_, UnipileAccountRecord>(
        "SELECT * FROM unipile_accounts WHERE workspace_id=$1 AND sender_id=$2 ORDER BY (disconnected_at IS NULL) DESC, updated_at DESC LIMIT 1",
    )
    .bind(workspace_id)
    .bind(sender_id)
    .fetch_optional(db)
    .await?;
    let sessions: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('id',id,'flow_type',flow_type,'expires_at',expires_at,'completed_at',completed_at,'cancelled_at',cancelled_at,'provider_account_id',provider_account_id,'created_at',created_at) FROM unipile_connect_sessions WHERE workspace_id=$1 AND sender_id=$2 ORDER BY created_at DESC LIMIT 10",
    )
    .bind(workspace_id)
    .bind(sender_id)
    .fetch_all(db)
    .await?;
    let allowlist = workspace_allowlist_from_env().ok();
    let snap = account.as_ref().map(UnipileAccountRecord::snapshot);
    let cred_status = evaluate_credential_status(
        workspace_id,
        sender.credential_ref.as_deref(),
        allowlist.as_ref(),
    );
    let readiness = compute_sender_readiness_for_sender(
        workspace_id,
        sender.id,
        &sender.channel,
        &sender.provider,
        &sender.address,
        sender.enabled,
        cred_status,
        snap.as_ref(),
    );
    Ok(json!({
        "sender_id": sender.id,
        "channel": sender.channel,
        "credential_ref": sender.credential_ref,
        "self_service": is_self_service_credential_ref(sender.credential_ref.as_deref()),
        "enabled": sender.enabled,
        "account": account,
        "readiness": readiness,
        "recent_sessions": sessions,
    }))
}

async fn read_delivery_list(db: &PgPool, workspace_id: Uuid, v: &Value) -> Result<Value> {
    let limit = v["limit"].as_i64().unwrap_or(25).clamp(1, 100);
    let sender_id = opt_uuid(v, "sender_id")?;
    let action_id = opt_uuid(v, "action_id")?;
    let status = opt_str(v, "status", 30)?;
    let correlation_id = opt_str(v, "correlation_id", 128)?;

    let rows: Vec<Value> = sqlx::query_scalar(
        r#"SELECT to_jsonb(d) - 'workspace_id' - 'body_sha256'
           FROM unipile_deliveries d
           WHERE workspace_id=$1
             AND ($2::uuid IS NULL OR sender_id=$2)
             AND ($3::uuid IS NULL OR action_id=$3)
             AND ($4::text IS NULL OR status=$4)
             AND ($5::text IS NULL OR correlation_id=$5)
           ORDER BY updated_at DESC, id DESC
           LIMIT $6"#,
    )
    .bind(workspace_id)
    .bind(sender_id)
    .bind(action_id)
    .bind(status)
    .bind(correlation_id)
    .bind(limit)
    .fetch_all(db)
    .await?;

    Ok(json!({"deliveries": rows}))
}

#[cfg(test)]
#[path = "unipile_test.rs"]
mod tests;

#[cfg(test)]
mod live_access_tests {
    use super::*;
    use crate::live::{LivePolicy, PRODUCTION_V2_DSN, with_test_policy};
    use axum::{
        Json, Router,
        extract::{Path, State},
        http::StatusCode,
        routing::{get, post},
    };
    use hmac::{Hmac, Mac};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    type TestHmac = Hmac<Sha256>;
    const SECRET: &str = "fictional-v2-webhook-secret-0123456789";

    fn sign(ts: i64, body: &[u8]) -> String {
        let mut mac = TestHmac::new_from_slice(SECRET.as_bytes()).unwrap();
        mac.update(ts.to_string().as_bytes());
        mac.update(b".");
        mac.update(body);
        format!("t={ts},v0={}", hex::encode(mac.finalize().into_bytes()))
    }

    #[derive(Default)]
    struct V2MockState {
        last_hosted_req: Option<Value>,
        accounts: HashMap<String, Value>,
        me_profiles: HashMap<String, Value>,
    }

    struct V2MockServer {
        base_url: String,
        state: Arc<Mutex<V2MockState>>,
        _task: tokio::task::JoinHandle<()>,
    }

    impl V2MockServer {
        async fn start() -> Self {
            let state = Arc::new(Mutex::new(V2MockState::default()));
            let app = Router::new()
                .route(
                    "/api/v1/hosted/accounts/link",
                    post(
                        |State(st): State<Arc<Mutex<V2MockState>>>, Json(body): Json<Value>| async move {
                            st.lock().unwrap().last_hosted_req = Some(body);
                            Json(json!({"url": "https://account.unipile.com/v2-mock"}))
                        },
                    ),
                )
                .route(
                    "/api/v1/accounts/{id}",
                    get(
                        |State(st): State<Arc<Mutex<V2MockState>>>, Path(id): Path<String>| async move {
                            match st.lock().unwrap().accounts.get(&id).cloned() {
                                Some(v) => (StatusCode::OK, Json(v)),
                                None => (
                                    StatusCode::NOT_FOUND,
                                    Json(json!({"type": "errors/not_found", "detail": "missing"})),
                                ),
                            }
                        },
                    ),
                )
                .route(
                    "/api/v1/users/{id}",
                    get(
                        |State(st): State<Arc<Mutex<V2MockState>>>, Path(id): Path<String>| async move {
                            match st.lock().unwrap().me_profiles.get(&id).cloned() {
                                Some(v) => (StatusCode::OK, Json(v)),
                                None => (
                                    StatusCode::NOT_FOUND,
                                    Json(json!({"type": "errors/not_found", "detail": "missing"})),
                                ),
                            }
                        },
                    ),
                )
                .with_state(state.clone());

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let task = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            Self {
                base_url: format!("http://{addr}"),
                state,
                _task: task,
            }
        }

        fn client(&self) -> UnipileClient {
            let cfg = UnipileConfig::loopback_for_testing(
                &self.base_url,
                "fictional-v2-api-key",
                Some(SECRET.into()),
            )
            .unwrap();
            UnipileClient::new(cfg).unwrap()
        }
    }

    async fn setup_workspace(db: &PgPool) -> (Uuid, Actor) {
        let w: Uuid =
            sqlx::query_scalar("INSERT INTO workspaces(name) VALUES('V2 Access') RETURNING id")
                .fetch_one(db)
                .await
                .unwrap();
        let owner: Actor = sqlx::query_as(
            "INSERT INTO actors(workspace_id,name,key_hash,human,can_write,send_mode) VALUES($1,'Owner',$2,true,true,'deny') RETURNING *",
        )
        .bind(w)
        .bind(Uuid::new_v4().as_bytes().to_vec())
        .fetch_one(db)
        .await
        .unwrap();
        (w, owner)
    }

    #[sqlx::test]
    async fn v2_dsn_resolution_hosted_providers_and_connect_bind_workflow(db: PgPool) {
        let (w, owner) = setup_workspace(&db).await;
        let mail_sender: Uuid = crate::crm::run(
            &db,
            &owner,
            "sender_save",
            json!({
                "name": "Own Mail",
                "channel": "email",
                "address": "owner@example.invalid",
                "provider": "unipile",
                "credential_ref": "env:UNIPILE_V2OWN",
                "enabled": false
            }),
            Some(&Uuid::new_v4().to_string()),
        )
        .await
        .unwrap()["id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let li_sender: Uuid = crate::crm::run(
            &db,
            &owner,
            "sender_save",
            json!({
                "name": "Own LinkedIn",
                "channel": "linkedin",
                "address": "fictional-own-slug",
                "provider": "unipile",
                "credential_ref": "env:UNIPILE_V2OWN",
                "enabled": false
            }),
            Some(&Uuid::new_v4().to_string()),
        )
        .await
        .unwrap()["id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();

        let allowlist = WorkspaceCredentialAllowlist::from_json(
            &json!({ w.to_string(): ["env:UNIPILE_V2OWN"] }).to_string(),
        )
        .unwrap();
        let v2_only = LivePolicy::parse(Some("1"), None, None).unwrap();

        with_test_policy(v2_only, async {
            // 1. V2 production DSN defaults to https://api.unipile.com using existing allowlisted alias.
            let prod_client = resolve_sender_client_with_lookup(
                &db,
                w,
                mail_sender,
                &allowlist,
                DsnPolicy::ProductionHttpsOnly,
                |k| match k {
                    "UNIPILE_V2OWN_API_KEY" => Some("fictional-key".into()),
                    _ => None,
                },
            )
            .await
            .unwrap();
            assert_eq!(prod_client.config().dsn_base(), PRODUCTION_V2_DSN);

            // 2. V2 production rejects a stale V1 tenant DSN.
            let stale_dsn = resolve_sender_client_with_lookup(
                &db,
                w,
                mail_sender,
                &allowlist,
                DsnPolicy::ProductionHttpsOnly,
                |k| match k {
                    "UNIPILE_V2OWN_API_KEY" => Some("fictional-key".into()),
                    "UNIPILE_V2OWN_DSN" => Some("https://api12.unipile.com:14234".into()),
                    _ => None,
                },
            )
            .await
            .unwrap_err();
            assert!(
                stale_dsn.to_string().contains(PRODUCTION_V2_DSN),
                "{stale_dsn}"
            );

            // 3. Loopback policy never defaults to production https://api.unipile.com.
            assert!(
                resolve_sender_client_with_lookup(
                    &db,
                    w,
                    mail_sender,
                    &allowlist,
                    DsnPolicy::LoopbackHttpOnly,
                    |k| match k {
                        "UNIPILE_V2OWN_API_KEY" => Some("fictional-key".into()),
                        _ => None,
                    },
                )
                .await
                .is_err()
            );

            // 4. V2 Hosted Auth connect sends lowercase providers and binds via signed V2 account.add.
            let mock = V2MockServer::start().await;
            let client = mock.client();

            UnipileAccountService::start_connect(
                &db,
                &client,
                w,
                owner.id,
                mail_sender,
                ConnectStartOptions::default(),
            )
            .await
            .unwrap();
            let req = mock.state.lock().unwrap().last_hosted_req.clone().unwrap();
            assert_eq!(req["providers"], json!(["google", "outlook", "imap"]));
            let mail_state = req["name"].as_str().unwrap().to_owned();

            // Email account carrying V2 `user_id` inside connection_params binds cleanly.
            mock.state.lock().unwrap().accounts.insert(
                "acc_v2_mail".into(),
                json!({
                    "id": "acc_v2_mail",
                    "type": "google",
                    "status": "running",
                    "connection_params": {"user_id": "owner@example.invalid"}
                }),
            );
            let now = Utc::now();
            let v2_add_body = serde_json::to_vec(&json!({
                "id": "evt_v2_1",
                "type": "account.add",
                "account_id": "acc_v2_mail",
                "payload": {
                    "account": {"id": "acc_v2_mail", "provider": "google", "status": "running"},
                    "state": mail_state
                }
            }))
            .unwrap();
            let sig = sign(now.timestamp(), &v2_add_body);
            let bound_mail = UnipileAccountService::handle_signed_hosted_auth_notify(
                &db,
                &client,
                Some(w),
                Some(mail_sender),
                Some(owner.id),
                Some("acc_v2_mail"),
                &sig,
                &v2_add_body,
                now,
                300,
            )
            .await
            .unwrap();
            assert_eq!(bound_mail.status, "ok");
            assert_eq!(bound_mail.provider_type, "GOOGLE");
            assert_eq!(
                bound_mail.capabilities["verified_identity"],
                "owner@example.invalid"
            );

            // 5. LinkedIn V2 account with empty connection_params verifies via GET /users/me.
            UnipileAccountService::start_connect(
                &db,
                &client,
                w,
                owner.id,
                li_sender,
                ConnectStartOptions::default(),
            )
            .await
            .unwrap();
            let li_req = mock.state.lock().unwrap().last_hosted_req.clone().unwrap();
            assert_eq!(li_req["providers"], json!(["linkedin"]));
            let li_state = li_req["name"].as_str().unwrap().to_owned();

            mock.state.lock().unwrap().accounts.insert(
                "acc_v2_li".into(),
                json!({
                    "id": "acc_v2_li",
                    "type": "linkedin",
                    "status": "running",
                    "connection_params": {
                        "metadata": {
                            "products_connection_status": {
                                "classic": "running",
                                "sales_navigator": "running"
                            }
                        }
                    }
                }),
            );
            mock.state.lock().unwrap().me_profiles.insert(
                "me".into(),
                json!({
                    "provider_id": "ACoFictionalOwn01",
                    "public_identifier": "fictional-own-slug"
                }),
            );
            let li_body = serde_json::to_vec(&json!({
                "id": "evt_v2_2",
                "type": "account.add",
                "account_id": "acc_v2_li",
                "payload": {
                    "account": {"id": "acc_v2_li", "provider": "linkedin", "status": "running"},
                    "state": li_state
                }
            }))
            .unwrap();
            let li_sig = sign(now.timestamp(), &li_body);
            let bound_li = UnipileAccountService::handle_signed_hosted_auth_notify(
                &db,
                &client,
                Some(w),
                Some(li_sender),
                Some(owner.id),
                Some("acc_v2_li"),
                &li_sig,
                &li_body,
                now,
                300,
            )
            .await
            .unwrap();
            assert_eq!(bound_li.status, "ok");
            assert_eq!(bound_li.capabilities["inmail_supported"], true);
            assert_eq!(
                bound_li.capabilities["verified_identity"],
                "fictional-own-slug"
            );

            // 6. V2 status normalization handles errored, degraded, disconnected, and locked.
            for (raw_status, locked, expected) in [
                ("running", false, AccountStatus::Ok),
                ("disconnected", false, AccountStatus::CredentialsRequired),
                ("errored", false, AccountStatus::Stopped),
                ("degraded", false, AccountStatus::Stopped),
                ("partial", false, AccountStatus::Stopped),
                ("running", true, AccountStatus::Restricted),
            ] {
                let remote = RemoteAccount {
                    id: "acc_norm".into(),
                    account_type: "google".into(),
                    name: None,
                    status: Some(raw_status.into()),
                    sources: vec![],
                    connection_params: json!({"is_locked": locked}),
                };
                assert_eq!(
                    normalize_remote_account(&remote).0,
                    expected,
                    "status={raw_status}, locked={locked}"
                );
            }
        })
        .await;
    }

    #[sqlx::test]
    async fn accurate_sender_readiness_and_authorized_live_delivery_gate(db: PgPool) {
        sqlx::query(
            "ALTER TABLE sender_accounts DROP CONSTRAINT IF EXISTS live_providers_disabled",
        )
        .execute(&db)
        .await
        .unwrap();
        let (w, owner) = setup_workspace(&db).await;
        let sender_id: Uuid = crate::crm::run(
            &db,
            &owner,
            "sender_save",
            json!({
                "name": "Own Mail",
                "channel": "email",
                "address": "owner@example.invalid",
                "provider": "unipile",
                "credential_ref": "env:UNIPILE_OWN",
                "enabled": false
            }),
            Some(&Uuid::new_v4().to_string()),
        )
        .await
        .unwrap()["id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();

        // Seed an UNVERIFIED account row (missing verified_identity + unknown provider_type).
        sqlx::query(
            "INSERT INTO unipile_accounts(workspace_id,sender_id,provider_account_id) VALUES($1,$2,'acc_unverified')",
        )
        .bind(w)
        .bind(sender_id)
        .execute(&db)
        .await
        .unwrap();

        let allowlist = WorkspaceCredentialAllowlist::from_json(
            &json!({ w.to_string(): ["env:UNIPILE_OWN"] }).to_string(),
        )
        .unwrap();
        let adapter = UnipileOutboundAdapter::new(db.clone(), LiveDeliveryGate::AuthorizedLive);

        // Unverified account must NOT claim account_ready=true or ready_for_delivery=true.
        with_test_allowlist(allowlist.clone(), async {
            let unverified = adapter.inspect_readiness(w, sender_id).await.unwrap();
            assert!(!unverified.account_ready);
            assert!(!unverified.ready_for_delivery);
            assert!(
                unverified
                    .blockers
                    .contains(&"provider_type_unverified".into())
            );
            assert!(
                unverified
                    .blockers
                    .contains(&"sender_identity_unverified".into())
            );
        })
        .await;

        // Upgrade account to connected + verified.
        sqlx::query(
            "UPDATE unipile_accounts SET provider_type='GOOGLE', status='ok', capabilities=$2 WHERE sender_id=$1",
        )
        .bind(sender_id)
        .bind(json!({"verified_identity": "owner@example.invalid"}))
        .execute(&db)
        .await
        .unwrap();

        let prod_v2_client = UnipileClient::new(
            UnipileConfig::new(
                PRODUCTION_V2_DSN,
                "fictional-key".into(),
                None,
                None,
                DsnPolicy::ProductionHttpsOnly,
            )
            .unwrap(),
        )
        .unwrap();
        let v1_prod_client = UnipileClient::new(
            UnipileConfig::new(
                "https://api12.unipile.com:14234",
                "fictional-key".into(),
                None,
                None,
                DsnPolicy::ProductionHttpsOnly,
            )
            .unwrap(),
        )
        .unwrap();

        let req_for = |recipient: &str, corr: &str| OutboundRequest {
            correlation_id: corr.into(),
            sender_id,
            action_id: None,
            payload: OutboundPayload::Email(EmailMessage {
                to_email: recipient.into(),
                to_name: None,
                subject: "Own test".into(),
                body: "Never leaves process in unit test".into(),
                reply_to_message_id: None,
                from_alias: None,
                extra_headers: vec![],
            }),
        };

        // 1. Default env (V2 off, live off): AuthorizedLive refuses with LiveDeliveryDisabled.
        let off = adapter
            .deliver(w, &prod_v2_client, req_for("self@example.invalid", "c-off"))
            .await
            .unwrap();
        assert!(matches!(off, DeliveryOutcome::LiveDeliveryDisabled { .. }));

        // 2. Live enabled for a DIFFERENT sender -> readiness reports sender_route_not_authorized.
        let other_route_policy = LivePolicy::parse(
            Some("1"),
            Some("enabled"),
            Some(
                &json!([{
                    "workspace_id": w,
                    "sender_id": Uuid::new_v4(),
                    "channel": "email",
                    "recipient": "self@example.invalid"
                }])
                .to_string(),
            ),
        )
        .unwrap();
        with_test_policy(other_route_policy, async {
            with_test_allowlist(allowlist.clone(), async {
                let r = adapter.inspect_readiness(w, sender_id).await.unwrap();
                assert!(r.account_ready);
                assert!(!r.ready_for_delivery);
                assert!(r.blockers.contains(&"sender_disabled".into()));
                assert!(r.blockers.contains(&"sender_route_not_authorized".into()));
            })
            .await;
        })
        .await;

        // 3. Exact route authorized for this sender.
        let exact_policy = LivePolicy::parse(
            Some("1"),
            Some("enabled"),
            Some(
                &json!([{
                    "workspace_id": w,
                    "sender_id": sender_id,
                    "channel": "email",
                    "recipient": "self@example.invalid"
                }])
                .to_string(),
            ),
        )
        .unwrap();
        with_test_policy(exact_policy, async {
            with_test_allowlist(allowlist.clone(), async {
                // Before owner activates sender, readiness reports sender_disabled and external_delivery=false.
                let before_list =
                    crate::crm::run(&db, &owner, "unipile_account_list", json!({}), None)
                        .await
                        .unwrap();
                assert_eq!(before_list["external_delivery"], false);
                assert_eq!(
                    before_list["accounts"][0]["readiness"]["ready_for_delivery"],
                    false
                );

                // AuthorizedLive refuses disabled sender (zero network call).
                let disabled_send = adapter
                    .deliver(
                        w,
                        &prod_v2_client,
                        req_for("self@example.invalid", "c-disabled"),
                    )
                    .await
                    .unwrap();
                assert!(matches!(
                    disabled_send,
                    DeliveryOutcome::LiveDeliveryDisabled { .. }
                ));

                // Activate sender via sender_save enabled=true -> readiness becomes accurate!
                crate::crm::run(
                    &db,
                    &owner,
                    "sender_save",
                    json!({"id": sender_id, "version": 1, "enabled": true}),
                    Some(&Uuid::new_v4().to_string()),
                )
                .await
                .unwrap();
                let ready_list =
                    crate::crm::run(&db, &owner, "unipile_account_list", json!({}), None)
                        .await
                        .unwrap();
                assert_eq!(ready_list["external_delivery"], true);
                assert_eq!(
                    ready_list["accounts"][0]["readiness"]["ready_for_delivery"],
                    true
                );
                assert_eq!(
                    ready_list["accounts"][0]["readiness"]["blockers"],
                    json!([])
                );

                // AuthorizedLive refuses V1 production DSN before any DB write or network call.
                assert!(
                    adapter
                        .deliver(
                            w,
                            &v1_prod_client,
                            req_for("self@example.invalid", "c-v1-dsn")
                        )
                        .await
                        .is_err()
                );

                // AuthorizedLive refuses unauthorized recipient with zero DB rows or HTTP calls.
                let wrong_rcpt = adapter
                    .deliver(
                        w,
                        &prod_v2_client,
                        req_for("stranger@example.invalid", "c-wrong-rcpt"),
                    )
                    .await
                    .unwrap();
                assert!(matches!(
                    wrong_rcpt,
                    DeliveryOutcome::LiveDeliveryDisabled { .. }
                ));
                let ledger_count: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM unipile_deliveries WHERE workspace_id=$1",
                )
                .bind(w)
                .fetch_one(&db)
                .await
                .unwrap();
                assert_eq!(ledger_count, 0);

                // AuthorizedLive refuses unverified account even when enabled + route authorized.
                sqlx::query("UPDATE unipile_accounts SET capabilities='{}' WHERE sender_id=$1")
                    .bind(sender_id)
                    .execute(&db)
                    .await
                    .unwrap();
                let unverified_send = adapter
                    .deliver(
                        w,
                        &prod_v2_client,
                        req_for("self@example.invalid", "c-unverified"),
                    )
                    .await
                    .unwrap();
                assert!(matches!(
                    unverified_send,
                    DeliveryOutcome::Disconnected {
                        ref code,
                        ..
                    } if code == "sender_identity_mismatch"
                ));
            })
            .await;

            // Without COMET_UNIPILE_WORKSPACE_ALLOWLIST, AuthorizedLive refuses before any HTTP call.
            sqlx::query("UPDATE unipile_accounts SET capabilities=$2 WHERE sender_id=$1")
                .bind(sender_id)
                .bind(json!({"verified_identity": "owner@example.invalid"}))
                .execute(&db)
                .await
                .unwrap();
            let no_allowlist = adapter
                .deliver(
                    w,
                    &prod_v2_client,
                    req_for("self@example.invalid", "c-no-allowlist"),
                )
                .await
                .unwrap();
            assert!(matches!(
                no_allowlist,
                DeliveryOutcome::PermanentFailure {
                    ref code,
                    ..
                } if code == "credential_ref_not_allowlisted"
            ));
        })
        .await;
    }

    #[sqlx::test]
    async fn two_tenant_self_service_mailbox_lifecycle_isolation_and_import_preservation(
        db: PgPool,
    ) {
        const SS_KEY: &str = "fictional-v2-self-service-key-01";
        const SS_SCOPE: &str = "scope_self_service_test";

        #[derive(Default)]
        struct SelfServiceV2MockState {
            accounts: HashMap<String, Value>,
            auth_link_requests: Vec<Value>,
            list_accounts_calls: usize,
            deleted_accounts: Vec<String>,
            force_scope_mismatch: Option<String>,
            next_link: u64,
        }

        let state = Arc::new(Mutex::new(SelfServiceV2MockState::default()));
        let app = Router::new()
            .route(
                "/v2/auth/link",
                post(
                    |State(st): State<Arc<Mutex<SelfServiceV2MockState>>>,
                     headers: axum::http::HeaderMap,
                     Json(body): Json<Value>| async move {
                        if headers.get("x-api-key").and_then(|v| v.to_str().ok()) != Some(SS_KEY) {
                            return (
                                StatusCode::UNAUTHORIZED,
                                Json(json!({"type": "api/invalid_authorization", "detail": "bad key"})),
                            );
                        }
                        let mut s = st.lock().unwrap();
                        s.auth_link_requests.push(body);
                        s.next_link += 1;
                        let n = s.next_link;
                        (
                            StatusCode::CREATED,
                            Json(json!({"object": "AccountHostedLink", "url": format!("https://account.unipile.com/ss-mock-{n}")})),
                        )
                    },
                ),
            )
            .route(
                "/v2/accounts",
                get(
                    |State(st): State<Arc<Mutex<SelfServiceV2MockState>>>| async move {
                        st.lock().unwrap().list_accounts_calls += 1;
                        (StatusCode::OK, Json(json!({"data": [], "has_more": false})))
                    },
                ),
            )
            .route(
                "/v2/accounts/{id}",
                get(
                    |State(st): State<Arc<Mutex<SelfServiceV2MockState>>>,
                     headers: axum::http::HeaderMap,
                     Path(id): Path<String>| async move {
                        if headers.get("x-api-key").and_then(|v| v.to_str().ok()) != Some(SS_KEY) {
                            return (
                                StatusCode::UNAUTHORIZED,
                                Json(json!({"type": "api/invalid_authorization", "detail": "bad key"})),
                            );
                        }
                        let s = st.lock().unwrap();
                        if s.force_scope_mismatch.as_deref() == Some(id.as_str()) {
                            return (
                                StatusCode::FORBIDDEN,
                                Json(json!({
                                    "object": "Error",
                                    "type": "api/scope_mismatch",
                                    "status": 403,
                                    "detail": "Account outside configured scope"
                                })),
                            );
                        }
                        match s.accounts.get(&id).cloned() {
                            Some(v) => (StatusCode::OK, Json(v)),
                            None => (
                                StatusCode::NOT_FOUND,
                                Json(json!({"type": "api/not_found", "detail": "missing"})),
                            ),
                        }
                    },
                )
                .delete(
                    |State(st): State<Arc<Mutex<SelfServiceV2MockState>>>,
                     headers: axum::http::HeaderMap,
                     Path(id): Path<String>| async move {
                        if headers.get("x-api-key").and_then(|v| v.to_str().ok()) != Some(SS_KEY) {
                            return (
                                StatusCode::UNAUTHORIZED,
                                Json(json!({"type": "api/invalid_authorization", "detail": "bad key"})),
                            );
                        }
                        let mut s = st.lock().unwrap();
                        if s.accounts.remove(&id).is_some() {
                            s.deleted_accounts.push(id);
                            (StatusCode::OK, Json(json!({"success": true})))
                        } else {
                            (
                                StatusCode::NOT_FOUND,
                                Json(json!({"type": "api/not_found", "detail": "missing"})),
                            )
                        }
                    },
                ),
            )
            .with_state(state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let base_url = format!("http://{addr}");
        let redirect_uri = format!("{base_url}/webhooks/unipile/hosted-auth");

        let (wa, owner_a) = setup_workspace(&db).await;
        let (wb, owner_b) = setup_workspace(&db).await;
        let (wc, owner_c) = setup_workspace(&db).await;

        let make_sender =
            |owner: Actor, channel: &'static str, address: &'static str, cred: &'static str| {
                let db = db.clone();
                async move {
                    let out = crate::crm::run(
                        &db,
                        &owner,
                        "sender_save",
                        json!({
                            "name": format!("Desk {address}"),
                            "channel": channel,
                            "address": address,
                            "provider": "unipile",
                            "credential_ref": cred,
                            "enabled": false
                        }),
                        Some(&Uuid::new_v4().to_string()),
                    )
                    .await
                    .unwrap();
                    out["id"].as_str().unwrap().parse::<Uuid>().unwrap()
                }
            };

        let sender_a = make_sender(
            owner_a.clone(),
            "email",
            "alice@tenant-a.example",
            SELF_SERVICE_CREDENTIAL_REF,
        )
        .await;
        let sender_a_li = make_sender(
            owner_a.clone(),
            "linkedin",
            "fictional-alice-li",
            SELF_SERVICE_CREDENTIAL_REF,
        )
        .await;
        let sender_b = make_sender(
            owner_b.clone(),
            "email",
            "bob@tenant-b.example",
            SELF_SERVICE_CREDENTIAL_REF,
        )
        .await;
        let sender_c = make_sender(
            owner_c.clone(),
            "email",
            "ops@enterprise-c.example",
            "env:UNIPILE_ENT_C",
        )
        .await;

        // 1. Default policy (self-service disabled): fails closed and reports disabled metadata.
        let list_off = crate::crm::run(&db, &owner_a, "unipile_account_list", json!({}), None)
            .await
            .unwrap();
        assert_eq!(list_off["external_delivery"], false);
        assert_eq!(list_off["self_service"]["enabled"], false);
        assert_eq!(list_off["self_service"]["configured"], false);
        assert_eq!(list_off["self_service"]["hosted_auth_ready"], false);
        assert!(
            crate::crm::run(
                &db,
                &owner_a,
                "unipile_connect_start",
                json!({"sender_id": sender_a}),
                Some(&Uuid::new_v4().to_string()),
            )
            .await
            .is_err()
        );

        let ss_cfg = SelfServiceUnipileConfig::loopback_for_testing(
            &base_url,
            SS_KEY,
            SS_SCOPE,
            Some(SECRET.to_owned()),
        )
        .unwrap();
        let ent_allowlist = WorkspaceCredentialAllowlist::from_json(
            &json!({ wc.to_string(): ["env:UNIPILE_ENT_C"] }).to_string(),
        )
        .unwrap();
        let v2_ss_policy = LivePolicy::parse(Some("1"), None, None)
            .unwrap()
            .with_self_service_mailboxes(true);

        with_test_policy(v2_ss_policy, async {
            with_test_allowlist(ent_allowlist, async {
                with_test_self_service(Some(ss_cfg), async {
                    with_test_self_service_callbacks(true, Some(redirect_uri.clone()), async {
                        // 2. Self-service capability summary & least-privilege checks (email only, delivery off).
                        let list_a = crate::crm::run(
                            &db,
                            &owner_a,
                            "unipile_account_list",
                            json!({}),
                            None,
                        )
                        .await
                        .unwrap();
                        assert_eq!(list_a["external_delivery"], false);
                        assert_eq!(list_a["self_service"]["enabled"], true);
                        assert_eq!(list_a["self_service"]["configured"], true);
                        assert_eq!(list_a["self_service"]["hosted_auth_ready"], true);
                        assert_eq!(
                            list_a["self_service"]["credential_ref"],
                            SELF_SERVICE_CREDENTIAL_REF
                        );
                        assert_eq!(list_a["self_service"]["channels"], json!(["email"]));
                        assert_eq!(
                            list_a["self_service"]["callback_mode"],
                            "signed_webhook_required"
                        );
                        let li_entry = list_a["accounts"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .find(|x| x["sender_id"] == json!(sender_a_li))
                            .unwrap();
                        assert!(
                            li_entry["readiness"]["blockers"]
                                .as_array()
                                .unwrap()
                                .contains(&json!("self_service_email_only"))
                        );

                        // Refuses LinkedIn self-service, refuses import on self-service, refuses caller URLs.
                        assert!(
                            crate::crm::run(
                                &db,
                                &owner_a,
                                "unipile_connect_start",
                                json!({"sender_id": sender_a_li}),
                                Some(&Uuid::new_v4().to_string()),
                            )
                            .await
                            .is_err()
                        );
                        assert!(
                            crate::crm::run(
                                &db,
                                &owner_a,
                                "unipile_account_import",
                                json!({"sender_id": sender_a}),
                                Some(&Uuid::new_v4().to_string()),
                            )
                            .await
                            .is_err()
                        );
                        assert_eq!(state.lock().unwrap().list_accounts_calls, 0);
                        assert!(
                            crate::crm::run(
                                &db,
                                &owner_a,
                                "unipile_connect_start",
                                json!({"sender_id": sender_a, "redirect_uri": "https://evil.example/cb"}),
                                Some(&Uuid::new_v4().to_string()),
                            )
                            .await
                            .is_err()
                        );

                        // 3. Tenant A and Tenant B start Hosted Auth onboarding with zero per-customer aliases.
                        let start_a = crate::crm::run(
                            &db,
                            &owner_a,
                            "unipile_connect_start",
                            json!({"sender_id": sender_a}),
                            Some(&Uuid::new_v4().to_string()),
                        )
                        .await
                        .unwrap();
                        assert_eq!(start_a["flow_type"], "create");
                        assert!(
                            start_a["url"]
                                .as_str()
                                .unwrap()
                                .starts_with("https://account.unipile.com/ss-mock-")
                        );
                        let req_a = state.lock().unwrap().auth_link_requests.last().cloned().unwrap();
                        assert_eq!(req_a["account_scope_id"], SS_SCOPE);
                        assert_eq!(req_a["providers"], json!(["google", "outlook", "imap"]));
                        assert_eq!(req_a["redirect_uri"], redirect_uri);
                        let state_a = req_a["state"].as_str().unwrap().to_owned();

                        let _start_b = crate::crm::run(
                            &db,
                            &owner_b,
                            "unipile_connect_start",
                            json!({"sender_id": sender_b}),
                            Some(&Uuid::new_v4().to_string()),
                        )
                        .await
                        .unwrap();
                        let req_b = state.lock().unwrap().auth_link_requests.last().cloned().unwrap();
                        assert_eq!(req_b["account_scope_id"], SS_SCOPE);
                        let state_b = req_b["state"].as_str().unwrap().to_owned();
                        assert_ne!(state_a, state_b);

                        // Seed simulated V2 accounts in the dedicated self-service scope.
                        {
                            let mut s = state.lock().unwrap();
                            s.accounts.insert(
                                "acc_ss_a".into(),
                                json!({
                                    "object": "Account",
                                    "id": "acc_ss_a",
                                    "account_scope_id": SS_SCOPE,
                                    "provider": "google",
                                    "user_id": "alice@tenant-a.example",
                                    "name": "Alice Desk",
                                    "status": "running",
                                    "is_locked": false,
                                    "oauth_scope": "openid email https://www.googleapis.com/auth/gmail.send https://www.googleapis.com/auth/gmail.readonly",
                                    "metadata": {"products_connection_status": {"gmail": "running"}},
                                    "initial_sync": {"status": "completed"}
                                }),
                            );
                            s.accounts.insert(
                                "acc_ss_b_wrong".into(),
                                json!({
                                    "object": "Account",
                                    "id": "acc_ss_b_wrong",
                                    "account_scope_id": SS_SCOPE,
                                    "provider": "google",
                                    "user_id": "wrong@other.example",
                                    "name": "bob@tenant-b.example",
                                    "status": "running",
                                    "is_locked": false,
                                    "metadata": {}
                                }),
                            );
                            s.accounts.insert(
                                "acc_ss_b".into(),
                                json!({
                                    "object": "Account",
                                    "id": "acc_ss_b",
                                    "account_scope_id": SS_SCOPE,
                                    "provider": "outlook",
                                    "user_id": "bob@tenant-b.example",
                                    "name": "Bob Desk",
                                    "status": "running",
                                    "is_locked": false,
                                    "oauth_scope": "User.Read Mail.ReadWrite Mail.Send",
                                    "metadata": {"products_connection_status": {"mail": "running"}},
                                    "initial_sync": {"status": "completed"}
                                }),
                            );
                        }

                        // Complete Tenant A via signed V2 account.add callback proof.
                        let now = Utc::now();
                        let body_a = serde_json::to_string(&json!({
                            "id": "evt_ss_add_a",
                            "type": "account.add",
                            "account_id": "acc_ss_a",
                            "account_scope_id": SS_SCOPE,
                            "payload": {
                                "account": {"id": "acc_ss_a", "account_scope_id": SS_SCOPE, "provider": "google", "status": "running"},
                                "state": state_a
                            }
                        }))
                        .unwrap();
                        let sig_a = sign(now.timestamp(), body_a.as_bytes());
                        let bound_a = crate::crm::run(
                            &db,
                            &owner_a,
                            "unipile_connect_complete",
                            json!({
                                "sender_id": sender_a,
                                "provider_account_id": "acc_ss_a",
                                "notify_body": body_a,
                                "unipile_signature": sig_a
                            }),
                            Some(&Uuid::new_v4().to_string()),
                        )
                        .await
                        .unwrap();
                        assert_eq!(bound_a["status"], "ok");
                        assert_eq!(bound_a["capabilities"]["self_service"], true);
                        assert_eq!(bound_a["capabilities"]["account_scope_id"], SS_SCOPE);
                        assert_eq!(
                            bound_a["capabilities"]["verified_identity"],
                            "alice@tenant-a.example"
                        );
                        assert_eq!(
                            bound_a["capabilities"]["oauth_capabilities"]["can_send_email"],
                            true
                        );

                        // Cross-tenant account hijack and mailbox spoofing both fail closed on Tenant B.
                        let hijack_body = serde_json::to_string(&json!({
                            "id": "evt_ss_hijack",
                            "type": "account.add",
                            "account_id": "acc_ss_a",
                            "account_scope_id": SS_SCOPE,
                            "payload": {
                                "account": {"id": "acc_ss_a", "account_scope_id": SS_SCOPE, "provider": "google", "status": "running"},
                                "state": state_b
                            }
                        }))
                        .unwrap();
                        let hijack_sig = sign(now.timestamp(), hijack_body.as_bytes());
                        assert!(
                            crate::crm::run(
                                &db,
                                &owner_b,
                                "unipile_connect_complete",
                                json!({
                                    "sender_id": sender_b,
                                    "notify_body": hijack_body,
                                    "unipile_signature": hijack_sig
                                }),
                                Some(&Uuid::new_v4().to_string()),
                            )
                            .await
                            .is_err()
                        );

                        let spoof_body = serde_json::to_string(&json!({
                            "id": "evt_ss_spoof",
                            "type": "account.add",
                            "account_id": "acc_ss_b_wrong",
                            "account_scope_id": SS_SCOPE,
                            "payload": {
                                "account": {"id": "acc_ss_b_wrong", "account_scope_id": SS_SCOPE, "provider": "google", "status": "running"},
                                "state": state_b
                            }
                        }))
                        .unwrap();
                        let spoof_sig = sign(now.timestamp(), spoof_body.as_bytes());
                        assert!(
                            crate::crm::run(
                                &db,
                                &owner_b,
                                "unipile_connect_complete",
                                json!({
                                    "sender_id": sender_b,
                                    "notify_body": spoof_body,
                                    "unipile_signature": spoof_sig
                                }),
                                Some(&Uuid::new_v4().to_string()),
                            )
                            .await
                            .is_err()
                        );

                        // Legitimate Tenant B completion succeeds and stays strictly isolated from Tenant A.
                        let body_b = serde_json::to_string(&json!({
                            "id": "evt_ss_add_b",
                            "type": "account.add",
                            "account_id": "acc_ss_b",
                            "account_scope_id": SS_SCOPE,
                            "payload": {
                                "account": {"id": "acc_ss_b", "account_scope_id": SS_SCOPE, "provider": "outlook", "status": "running"},
                                "state": state_b
                            }
                        }))
                        .unwrap();
                        let sig_b = sign(now.timestamp(), body_b.as_bytes());
                        let bound_b = crate::crm::run(
                            &db,
                            &owner_b,
                            "unipile_connect_complete",
                            json!({
                                "sender_id": sender_b,
                                "notify_body": body_b,
                                "unipile_signature": sig_b
                            }),
                            Some(&Uuid::new_v4().to_string()),
                        )
                        .await
                        .unwrap();
                        assert_eq!(bound_b["status"], "ok");
                        assert_eq!(bound_b["capabilities"]["verified_identity"], "bob@tenant-b.example");

                        // Cross-tenant read/sync/reconnect/disconnect all fail closed.
                        for (cmd, args) in [
                            ("unipile_account_get", json!({"sender_id": sender_a})),
                            ("unipile_account_sync", json!({"sender_id": sender_a})),
                            ("unipile_reconnect_start", json!({"sender_id": sender_a})),
                            ("unipile_account_disconnect", json!({"sender_id": sender_a})),
                        ] {
                            assert!(
                                crate::crm::run(
                                    &db,
                                    &owner_b,
                                    cmd,
                                    args,
                                    Some(&Uuid::new_v4().to_string()),
                                )
                                .await
                                .is_err(),
                                "owner_b must not access owner_a via {cmd}"
                            );
                        }
                        let list_b = crate::crm::run(
                            &db,
                            &owner_b,
                            "unipile_account_list",
                            json!({}),
                            None,
                        )
                        .await
                        .unwrap();
                        assert_eq!(list_b["accounts"].as_array().unwrap().len(), 1);
                        assert_eq!(list_b["accounts"][0]["sender_id"], json!(sender_b));
                        assert_eq!(list_b["accounts"][0]["self_service"], true);
                        assert_eq!(list_b["external_delivery"], false);

                        // Delivery stays OFF by default: sender_save enabled=true MUST fail closed.
                        assert!(
                            crate::crm::run(
                                &db,
                                &owner_a,
                                "sender_save",
                                json!({"id": sender_a, "version": 1, "enabled": true}),
                                Some(&Uuid::new_v4().to_string()),
                            )
                            .await
                            .is_err()
                        );

                        // 4. Verify/sync detects missing OAuth send scope and 403 api/scope_mismatch fail-closed.
                        state.lock().unwrap().accounts.get_mut("acc_ss_a").unwrap()["oauth_scope"] =
                            json!("openid email https://www.googleapis.com/auth/gmail.readonly");
                        crate::crm::run(
                            &db,
                            &owner_a,
                            "unipile_account_sync",
                            json!({"sender_id": sender_a}),
                            Some(&Uuid::new_v4().to_string()),
                        )
                        .await
                        .unwrap();
                        let get_a_ro = crate::crm::run(
                            &db,
                            &owner_a,
                            "unipile_account_get",
                            json!({"sender_id": sender_a}),
                            None,
                        )
                        .await
                        .unwrap();
                        assert_eq!(get_a_ro["self_service"], true);
                        assert_eq!(get_a_ro["readiness"]["account_ready"], false);
                        assert_eq!(get_a_ro["readiness"]["ready_for_delivery"], false);
                        assert!(
                            get_a_ro["readiness"]["blockers"]
                                .as_array()
                                .unwrap()
                                .contains(&json!("oauth_send_scope_missing"))
                        );

                        // Restore full Gmail scopes and verify readiness clears oauth_send_scope_missing.
                        state.lock().unwrap().accounts.get_mut("acc_ss_a").unwrap()["oauth_scope"] =
                            json!("openid email https://www.googleapis.com/auth/gmail.modify");
                        crate::crm::run(
                            &db,
                            &owner_a,
                            "unipile_account_sync",
                            json!({"sender_id": sender_a}),
                            Some(&Uuid::new_v4().to_string()),
                        )
                        .await
                        .unwrap();
                        let get_a_ok = crate::crm::run(
                            &db,
                            &owner_a,
                            "unipile_account_get",
                            json!({"sender_id": sender_a}),
                            None,
                        )
                        .await
                        .unwrap();
                        assert_eq!(get_a_ok["readiness"]["account_ready"], true);
                        assert_eq!(get_a_ok["readiness"]["ready_for_delivery"], false);
                        assert_eq!(
                            get_a_ok["readiness"]["blockers"],
                            json!(["live_providers_disabled"])
                        );

                        // 403 api/scope_mismatch transitions Tenant B out of `ok` fail-closed.
                        state.lock().unwrap().force_scope_mismatch = Some("acc_ss_b".into());
                        assert!(
                            crate::crm::run(
                                &db,
                                &owner_b,
                                "unipile_account_sync",
                                json!({"sender_id": sender_b}),
                                Some(&Uuid::new_v4().to_string()),
                            )
                            .await
                            .is_err()
                        );
                        let (st_b, err_b): (String, Option<String>) = sqlx::query_as(
                            "SELECT status, last_error_code FROM unipile_accounts WHERE workspace_id=$1 AND sender_id=$2",
                        )
                        .bind(wb)
                        .bind(sender_b)
                        .fetch_one(&db)
                        .await
                        .unwrap();
                        assert_eq!(st_b, "credentials_required");
                        assert_eq!(err_b.as_deref(), Some("account_scope_mismatch"));
                        state.lock().unwrap().force_scope_mismatch = None;
                        crate::crm::run(
                            &db,
                            &owner_b,
                            "unipile_account_sync",
                            json!({"sender_id": sender_b}),
                            Some(&Uuid::new_v4().to_string()),
                        )
                        .await
                        .unwrap();

                        // 5. Reconnect flow for Tenant A (`POST /v2/auth/link` with `account_id`, no `providers`).
                        state.lock().unwrap().accounts.get_mut("acc_ss_a").unwrap()["status"] =
                            json!("disconnected");
                        crate::crm::run(
                            &db,
                            &owner_a,
                            "unipile_account_sync",
                            json!({"sender_id": sender_a}),
                            Some(&Uuid::new_v4().to_string()),
                        )
                        .await
                        .unwrap();
                        let reconn_start = crate::crm::run(
                            &db,
                            &owner_a,
                            "unipile_reconnect_start",
                            json!({"sender_id": sender_a}),
                            Some(&Uuid::new_v4().to_string()),
                        )
                        .await
                        .unwrap();
                        assert_eq!(reconn_start["flow_type"], "reconnect");
                        let reconn_req = state.lock().unwrap().auth_link_requests.last().cloned().unwrap();
                        assert_eq!(reconn_req["account_id"], "acc_ss_a");
                        assert!(reconn_req.get("providers").is_none());
                        let reconn_state = reconn_req["state"].as_str().unwrap().to_owned();

                        state.lock().unwrap().accounts.get_mut("acc_ss_a").unwrap()["status"] =
                            json!("running");
                        let reconn_body = serde_json::to_string(&json!({
                            "id": "evt_ss_reconn_a",
                            "type": "account.reconnect",
                            "account_id": "acc_ss_a",
                            "account_scope_id": SS_SCOPE,
                            "payload": {
                                "account": {"id": "acc_ss_a", "account_scope_id": SS_SCOPE, "provider": "google", "status": "running"},
                                "state": reconn_state
                            }
                        }))
                        .unwrap();
                        let reconn_sig = sign(now.timestamp(), reconn_body.as_bytes());
                        let reconn_done = crate::crm::run(
                            &db,
                            &owner_a,
                            "unipile_connect_complete",
                            json!({
                                "sender_id": sender_a,
                                "notify_body": reconn_body,
                                "unipile_signature": reconn_sig
                            }),
                            Some(&Uuid::new_v4().to_string()),
                        )
                        .await
                        .unwrap();
                        assert_eq!(reconn_done["status"], "ok");
                        assert_eq!(reconn_done["capabilities"]["self_service"], true);
                        assert!(reconn_done["reconnected_at"].is_string());

                        // 6. Disconnect: local-only (`revoke_remote: false`) vs default remote revoke (`true`).
                        let disc_a = crate::crm::run(
                            &db,
                            &owner_a,
                            "unipile_account_disconnect",
                            json!({"sender_id": sender_a, "revoke_remote": false}),
                            Some(&Uuid::new_v4().to_string()),
                        )
                        .await
                        .unwrap();
                        assert_eq!(disc_a["status"], "disconnected");
                        assert!(state.lock().unwrap().deleted_accounts.is_empty());

                        // Default disconnect on self-service verifies scope and deletes remote account.
                        let disc_b = crate::crm::run(
                            &db,
                            &owner_b,
                            "unipile_account_disconnect",
                            json!({"sender_id": sender_b}),
                            Some(&Uuid::new_v4().to_string()),
                        )
                        .await
                        .unwrap();
                        assert_eq!(disc_b["status"], "deleted");
                        assert_eq!(
                            state.lock().unwrap().deleted_accounts,
                            vec!["acc_ss_b".to_owned()]
                        );

                        // After remote disconnect, Tenant B can immediately start fresh onboarding.
                        let restart_b = crate::crm::run(
                            &db,
                            &owner_b,
                            "unipile_connect_start",
                            json!({"sender_id": sender_b}),
                            Some(&Uuid::new_v4().to_string()),
                        )
                        .await
                        .unwrap();
                        assert_eq!(restart_b["flow_type"], "create");

                        // 7. Existing enterprise allowlisted V2 rules remain untouched!
                        let ent_connect_err = crate::crm::run(
                            &db,
                            &owner_c,
                            "unipile_connect_start",
                            json!({"sender_id": sender_c}),
                            Some(&Uuid::new_v4().to_string()),
                        )
                        .await
                        .unwrap_err();
                        assert!(
                            ent_connect_err
                                .to_string()
                                .contains("Use account import for shared Unipile V2 accounts"),
                            "{ent_connect_err}"
                        );
                        let ent_disc_err = crate::crm::run(
                            &db,
                            &owner_c,
                            "unipile_account_disconnect",
                            json!({"sender_id": sender_c, "revoke_remote": true}),
                            Some(&Uuid::new_v4().to_string()),
                        )
                        .await
                        .unwrap_err();
                        assert!(
                            ent_disc_err
                                .to_string()
                                .contains("Shared Unipile accounts can only be disconnected locally"),
                            "{ent_disc_err}"
                        );
                    })
                    .await;
                })
                .await;
            })
            .await;
        })
        .await;

        let _ = wa;
        server_task.abort();
    }
}
