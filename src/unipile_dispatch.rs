//! Bridges the delivery worker's `Provider` contract (`src/provider.rs`) to the typed
//! `UnipileOutboundAdapter` (`src/unipile.rs`) for both:
//! - Production routing (`ProductionProvider`), where `simulation` senders always run through
//!   `Simulation` and explicitly live-authorized enabled `unipile` senders run through Unipile V2
//!   (`https://api.unipile.com`, `LiveDeliveryGate::AuthorizedLive`) ONLY when `crate::live::enabled()`
//!   and `crate::live::allowed(workspace_id, sender_id, channel, recipient)` both allow the exact
//!   route. Disabled or unauthorized accounts are never simulated.
//! - Disabled-by-default and local loopback integration seams (`UnipileDispatchProvider::disabled`,
//!   `loopback_with_env_lookup`, `loopback_with_client`), preserving all V1 loopback invariants.

use super::provider::{Answer, DispatchMode, Lookup, Message, Provider, Simulation};
use crate::unipile::{
    AccountBindingSnapshot, CredentialProvisioningStatus, DeliveryOutcome, DsnPolicy, EmailMessage,
    LinkedinInmail, LinkedinMessage, LiveDeliveryGate, OutboundPayload, OutboundRequest,
    ReconcileOutcome, SelfServiceUnipileConfig, UnipileClient, UnipileConfig,
    UnipileOutboundAdapter, WorkspaceCredentialAllowlist, account_type_matches_channel,
    compute_sender_readiness, evaluate_credential_status, is_self_service_credential_ref,
    linkedin_authorized, linkedin_inmail_authorized, parse_unipile_credential_alias,
    verify_linkedin_human_approval, verify_linkedin_touch_human_approval,
};
use anyhow::{Result, ensure};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const DISABLED_REASON: &str =
    "Live Unipile delivery is disabled in this release (live_providers_disabled).";
const PRODUCTION_V2_DSN: &str = "https://api.unipile.com";
const DEFAULT_STALE_IN_FLIGHT_SECS: i64 = 30;
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

type EnvLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;
type LiveEnabledFn = Arc<dyn Fn() -> bool + Send + Sync>;
type LiveAllowedFn = Arc<dyn Fn(Uuid, Uuid, &str, &str) -> bool + Send + Sync>;

/// Runtime gate controlling live Unipile V2 dispatch.
/// Production uses `LiveGate::runtime()`, delegating directly to `crate::live::enabled()`,
/// `crate::live::allowed(workspace_id, sender_id, channel, recipient)`,
/// `crate::unipile::linkedin_authorized()` (`COMET_LINKEDIN_AUTHORIZED=enabled`), and
/// `crate::unipile::linkedin_inmail_authorized()` (`COMET_LINKEDIN_INMAIL=enabled`).
#[derive(Clone)]
pub(super) struct LiveGate {
    enabled: LiveEnabledFn,
    allowed: LiveAllowedFn,
    linkedin_authorized: LiveEnabledFn,
    linkedin_inmail_authorized: LiveEnabledFn,
}

impl LiveGate {
    pub(super) fn runtime() -> Self {
        Self {
            enabled: Arc::new(crate::live::enabled),
            allowed: Arc::new(crate::live::allowed),
            linkedin_authorized: Arc::new(linkedin_authorized),
            linkedin_inmail_authorized: Arc::new(linkedin_inmail_authorized),
        }
    }

    #[cfg(test)]
    pub(super) fn custom<E, A>(enabled: E, allowed: A) -> Self
    where
        E: Fn() -> bool + Send + Sync + 'static,
        A: Fn(Uuid, Uuid, &str, &str) -> bool + Send + Sync + 'static,
    {
        Self {
            enabled: Arc::new(enabled),
            allowed: Arc::new(allowed),
            linkedin_authorized: Arc::new(linkedin_authorized),
            linkedin_inmail_authorized: Arc::new(linkedin_inmail_authorized),
        }
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(super) fn with_linkedin_authorized<F>(mut self, f: F) -> Self
    where
        F: Fn() -> bool + Send + Sync + 'static,
    {
        self.linkedin_authorized = Arc::new(f);
        self
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(super) fn with_linkedin_inmail_authorized<F>(mut self, f: F) -> Self
    where
        F: Fn() -> bool + Send + Sync + 'static,
    {
        self.linkedin_inmail_authorized = Arc::new(f);
        self
    }

    pub(super) fn is_enabled(&self) -> bool {
        (self.enabled)()
    }

    pub(super) fn is_allowed(
        &self,
        workspace_id: Uuid,
        sender_id: Uuid,
        channel: &str,
        recipient: &str,
    ) -> bool {
        self.is_enabled() && (self.allowed)(workspace_id, sender_id, channel, recipient)
    }

    pub(super) fn is_linkedin_authorized(&self) -> bool {
        (self.linkedin_authorized)()
    }

    pub(super) fn is_linkedin_inmail_authorized(&self) -> bool {
        (self.linkedin_inmail_authorized)()
    }
}

/// Stable workspace-scoped correlation ID tying a `plan_touches.id` to `unipile_deliveries`.
pub(super) fn touch_correlation_id(touch_id: Uuid) -> String {
    format!("comet:touch:{touch_id}")
}

enum DispatchTarget {
    /// Default: all external dispatch disabled. No HTTP client can be built or dialed.
    #[allow(dead_code)] // Exercised by unit tests and disabled-mode safety invariants.
    Disabled,
    /// Explicit local loopback integration: resolves each sender's `credential_ref` from
    /// PostgreSQL through an explicit per-workspace `WorkspaceCredentialAllowlist` and a
    /// caller-supplied lookup under `DsnPolicy::LoopbackHttpOnly`.
    #[allow(dead_code)]
    LoopbackEnvLookup {
        allowlist: WorkspaceCredentialAllowlist,
        lookup: EnvLookup,
        connect_timeout: Duration,
        request_timeout: Duration,
    },
    /// Explicit local loopback integration with a pre-validated loopback `UnipileClient`.
    #[allow(dead_code)]
    LoopbackClient(Box<UnipileClient>),
    /// Production live Unipile V2 dispatch under `LiveDeliveryGate::AuthorizedLive`,
    /// `DsnPolicy::ProductionHttpsOnly`, and `https://api.unipile.com`, strictly gated by
    /// `LiveGate` (`crate::live::enabled` + `crate::live::allowed`) and per-workspace
    /// `WorkspaceCredentialAllowlist`.
    AuthorizedLiveV2 {
        gate: LiveGate,
        allowlist_override: Option<WorkspaceCredentialAllowlist>,
        lookup: EnvLookup,
        connect_timeout: Duration,
        request_timeout: Duration,
    },
    /// Test-only loopback harness exercising live worker semantics (`delivery_jobs.provider='unipile'`,
    /// `actions.status='accepted'|'delivered'|'unknown'`, `LiveGate`, `live_authorized=true`,
    /// bounce checks, reconciliation) against an ephemeral `127.0.0.1` mock server.
    #[cfg(test)]
    LiveLoopbackForTesting {
        gate: LiveGate,
        allowlist: WorkspaceCredentialAllowlist,
        lookup: EnvLookup,
        connect_timeout: Duration,
        request_timeout: Duration,
    },
}

/// Delivery-worker `Provider` backed by `UnipileOutboundAdapter`.
pub(super) struct UnipileDispatchProvider {
    db: PgPool,
    adapter: UnipileOutboundAdapter,
    target: DispatchTarget,
    stale_in_flight_after: ChronoDuration,
}

enum ClientResolveError {
    Refused(String),
    Transient,
}

impl UnipileDispatchProvider {
    /// Default constructor: strictly disabled (`LiveDeliveryGate::Disabled`), zero HTTP calls,
    /// `DispatchMode::SimulationOnly`, no silent simulation fallback.
    #[allow(dead_code)]
    pub(super) fn disabled(db: PgPool) -> Self {
        Self {
            adapter: UnipileOutboundAdapter::new(db.clone(), LiveDeliveryGate::Disabled),
            db,
            target: DispatchTarget::Disabled,
            stale_in_flight_after: ChronoDuration::seconds(DEFAULT_STALE_IN_FLIGHT_SECS),
        }
    }

    /// Production live Unipile V2 dispatch provider using `LiveDeliveryGate::AuthorizedLive`,
    /// `LiveGate::runtime()` (`crate::live::enabled` + `crate::live::allowed`),
    /// `WorkspaceCredentialAllowlist::from_env()`, and production V2 DSN `https://api.unipile.com`.
    pub(super) fn authorized_live_v2_from_env(db: PgPool) -> Self {
        Self {
            adapter: UnipileOutboundAdapter::new(db.clone(), LiveDeliveryGate::AuthorizedLive),
            db,
            target: DispatchTarget::AuthorizedLiveV2 {
                gate: LiveGate::runtime(),
                allowlist_override: None,
                lookup: Arc::new(|k| std::env::var(k).ok()),
                connect_timeout: DEFAULT_CONNECT_TIMEOUT,
                request_timeout: DEFAULT_REQUEST_TIMEOUT,
            },
            stale_in_flight_after: ChronoDuration::seconds(DEFAULT_STALE_IN_FLIGHT_SECS),
        }
    }

    /// Injectable live V2 provider for deterministic unit tests without mutating process env.
    #[cfg(test)]
    pub(super) fn authorized_live_v2_with_lookup<F>(
        db: PgPool,
        gate: LiveGate,
        allowlist: Option<WorkspaceCredentialAllowlist>,
        lookup: F,
    ) -> Self
    where
        F: Fn(&str) -> Option<String> + Send + Sync + 'static,
    {
        let mut adapter = UnipileOutboundAdapter::new(db.clone(), LiveDeliveryGate::AuthorizedLive);
        if let Some(ref al) = allowlist {
            adapter = adapter.with_allowlist(al.clone());
        }
        Self {
            adapter,
            db,
            target: DispatchTarget::AuthorizedLiveV2 {
                gate,
                allowlist_override: allowlist,
                lookup: Arc::new(lookup),
                connect_timeout: DEFAULT_CONNECT_TIMEOUT,
                request_timeout: DEFAULT_REQUEST_TIMEOUT,
            },
            stale_in_flight_after: ChronoDuration::seconds(DEFAULT_STALE_IN_FLIGHT_SECS),
        }
    }

    /// Test-only loopback live provider exercising live worker state transitions and `LiveGate`
    /// enforcement against an ephemeral `127.0.0.1` mock Unipile server.
    #[cfg(test)]
    pub(super) fn live_loopback_for_testing<F>(
        db: PgPool,
        gate: LiveGate,
        allowlist: WorkspaceCredentialAllowlist,
        lookup: F,
    ) -> Self
    where
        F: Fn(&str) -> Option<String> + Send + Sync + 'static,
    {
        Self {
            adapter: UnipileOutboundAdapter::new(
                db.clone(),
                LiveDeliveryGate::SimulatedLoopbackOnly,
            )
            .with_allowlist(allowlist.clone()),
            db,
            target: DispatchTarget::LiveLoopbackForTesting {
                gate,
                allowlist,
                lookup: Arc::new(lookup),
                connect_timeout: DEFAULT_CONNECT_TIMEOUT,
                request_timeout: DEFAULT_REQUEST_TIMEOUT,
            },
            stale_in_flight_after: ChronoDuration::seconds(DEFAULT_STALE_IN_FLIGHT_SECS),
        }
    }

    /// Explicit local loopback integration seam resolving each sender's `credential_ref` from
    /// PostgreSQL through `allowlist` and `lookup` under `DsnPolicy::LoopbackHttpOnly`.
    /// Refuses unallowlisted aliases, non-Unipile env names, and any non-loopback or HTTPS DSN
    /// before making any HTTP call.
    #[allow(dead_code)]
    pub(super) fn loopback_with_env_lookup<F>(
        db: PgPool,
        allowlist: WorkspaceCredentialAllowlist,
        lookup: F,
    ) -> Self
    where
        F: Fn(&str) -> Option<String> + Send + Sync + 'static,
    {
        Self {
            adapter: UnipileOutboundAdapter::new(
                db.clone(),
                LiveDeliveryGate::SimulatedLoopbackOnly,
            )
            .with_allowlist(allowlist.clone()),
            db,
            target: DispatchTarget::LoopbackEnvLookup {
                allowlist,
                lookup: Arc::new(lookup),
                connect_timeout: DEFAULT_CONNECT_TIMEOUT,
                request_timeout: DEFAULT_REQUEST_TIMEOUT,
            },
            stale_in_flight_after: ChronoDuration::seconds(DEFAULT_STALE_IN_FLIGHT_SECS),
        }
    }

    /// Explicit local loopback integration seam using a pre-validated loopback `UnipileClient`.
    /// Rejects any non-loopback or production client immediately at construction time.
    #[allow(dead_code)]
    pub(super) fn loopback_with_client(db: PgPool, client: UnipileClient) -> Result<Self> {
        ensure_loopback_client(&client)?;
        Ok(Self {
            adapter: UnipileOutboundAdapter::new(
                db.clone(),
                LiveDeliveryGate::SimulatedLoopbackOnly,
            ),
            db,
            target: DispatchTarget::LoopbackClient(Box::new(client)),
            stale_in_flight_after: ChronoDuration::seconds(DEFAULT_STALE_IN_FLIGHT_SECS),
        })
    }

    /// Attach an explicit per-workspace credential allowlist to the underlying adapter.
    #[allow(dead_code)]
    pub(super) fn with_allowlist(mut self, allowlist: WorkspaceCredentialAllowlist) -> Self {
        self.adapter = self.adapter.with_allowlist(allowlist.clone());
        match &mut self.target {
            DispatchTarget::LoopbackEnvLookup {
                allowlist: target_allowlist,
                ..
            } => *target_allowlist = allowlist,
            DispatchTarget::AuthorizedLiveV2 {
                allowlist_override, ..
            } => *allowlist_override = Some(allowlist),
            #[cfg(test)]
            DispatchTarget::LiveLoopbackForTesting {
                allowlist: target_allowlist,
                ..
            } => *target_allowlist = allowlist,
            DispatchTarget::Disabled | DispatchTarget::LoopbackClient(_) => {}
        }
        self
    }

    /// Override HTTP connect/request timeouts for tests.
    #[allow(dead_code)]
    pub(super) fn with_loopback_timeouts(mut self, connect: Duration, request: Duration) -> Self {
        match &mut self.target {
            DispatchTarget::LoopbackEnvLookup {
                connect_timeout,
                request_timeout,
                ..
            }
            | DispatchTarget::AuthorizedLiveV2 {
                connect_timeout,
                request_timeout,
                ..
            } => {
                *connect_timeout = connect;
                *request_timeout = request;
            }
            #[cfg(test)]
            DispatchTarget::LiveLoopbackForTesting {
                connect_timeout,
                request_timeout,
                ..
            } => {
                *connect_timeout = connect;
                *request_timeout = request;
            }
            DispatchTarget::Disabled | DispatchTarget::LoopbackClient(_) => {}
        }
        self
    }

    /// Override how old an abandoned `in_flight` delivery row must be before `lookup_in`
    /// transitions it to `uncertain` and reconciles it against Unipile.
    #[allow(dead_code)]
    pub(super) fn with_stale_in_flight_after(mut self, after: ChronoDuration) -> Self {
        self.stale_in_flight_after = after;
        self
    }

    fn is_live_mode(&self) -> bool {
        match &self.target {
            DispatchTarget::AuthorizedLiveV2 { .. } => true,
            #[cfg(test)]
            DispatchTarget::LiveLoopbackForTesting { .. } => true,
            DispatchTarget::Disabled
            | DispatchTarget::LoopbackEnvLookup { .. }
            | DispatchTarget::LoopbackClient(_) => false,
        }
    }

    fn live_gate(&self) -> Option<&LiveGate> {
        match &self.target {
            DispatchTarget::AuthorizedLiveV2 { gate, .. } => Some(gate),
            #[cfg(test)]
            DispatchTarget::LiveLoopbackForTesting { gate, .. } => Some(gate),
            DispatchTarget::Disabled
            | DispatchTarget::LoopbackEnvLookup { .. }
            | DispatchTarget::LoopbackClient(_) => None,
        }
    }

    fn effective_live_allowlist(&self) -> Option<WorkspaceCredentialAllowlist> {
        match &self.target {
            DispatchTarget::AuthorizedLiveV2 {
                allowlist_override, ..
            } => allowlist_override
                .clone()
                .or_else(|| WorkspaceCredentialAllowlist::from_env().ok()),
            #[cfg(test)]
            DispatchTarget::LiveLoopbackForTesting { allowlist, .. } => Some(allowlist.clone()),
            DispatchTarget::Disabled
            | DispatchTarget::LoopbackEnvLookup { .. }
            | DispatchTarget::LoopbackClient(_) => None,
        }
    }

    async fn resolve_client(
        &self,
        workspace_id: Uuid,
        sender_id: Uuid,
        channel: &str,
        recipient: &str,
    ) -> std::result::Result<UnipileClient, ClientResolveError> {
        match &self.target {
            DispatchTarget::Disabled => {
                Err(ClientResolveError::Refused(DISABLED_REASON.to_owned()))
            }
            DispatchTarget::LoopbackClient(client) => {
                ensure_loopback_client(client)
                    .map_err(|e| ClientResolveError::Refused(e.to_string()))?;
                // Still verify sender belongs to workspace, uses provider='unipile', and has credential_ref.
                let sender: Option<(String, Option<String>)> = sqlx::query_as(
                    "SELECT provider,credential_ref FROM sender_accounts WHERE workspace_id=$1 AND id=$2",
                )
                .bind(workspace_id)
                .bind(sender_id)
                .fetch_optional(&self.db)
                .await
                .map_err(|_| ClientResolveError::Transient)?;
                let (provider, cred_ref) = sender.ok_or_else(|| {
                    ClientResolveError::Refused("Sender does not exist in this workspace.".into())
                })?;
                if provider != "unipile" {
                    return Err(ClientResolveError::Refused(
                        "Sender does not use the Unipile provider.".into(),
                    ));
                }
                let Some(cred_ref) = cred_ref.as_deref() else {
                    return Err(ClientResolveError::Refused(
                        "Sender has no server-side credential_ref configured.".into(),
                    ));
                };
                parse_unipile_credential_alias(cred_ref)
                    .map_err(|e| ClientResolveError::Refused(e.to_string()))?;
                Ok(client.as_ref().clone())
            }
            DispatchTarget::LoopbackEnvLookup {
                allowlist,
                lookup,
                connect_timeout,
                request_timeout,
            } => {
                let sender: Option<(String, Option<String>)> = sqlx::query_as(
                    "SELECT provider,credential_ref FROM sender_accounts WHERE workspace_id=$1 AND id=$2",
                )
                .bind(workspace_id)
                .bind(sender_id)
                .fetch_optional(&self.db)
                .await
                .map_err(|_| ClientResolveError::Transient)?;
                let (provider, cred_ref) = sender.ok_or_else(|| {
                    ClientResolveError::Refused("Sender does not exist in this workspace.".into())
                })?;
                if provider != "unipile" {
                    return Err(ClientResolveError::Refused(
                        "Sender does not use the Unipile provider.".into(),
                    ));
                }
                let cred_ref = cred_ref.as_deref().ok_or_else(|| {
                    ClientResolveError::Refused(
                        "Sender has no server-side credential_ref configured.".into(),
                    )
                })?;
                let cfg = UnipileConfig::from_workspace_credential_ref_with_lookup(
                    workspace_id,
                    cred_ref,
                    allowlist,
                    DsnPolicy::LoopbackHttpOnly,
                    |key| (lookup)(key),
                )
                .map_err(|e| ClientResolveError::Refused(e.to_string()))?
                .with_timeouts(*connect_timeout, *request_timeout);
                let client = UnipileClient::new(cfg)
                    .map_err(|e| ClientResolveError::Refused(e.to_string()))?;
                ensure_loopback_client(&client)
                    .map_err(|e| ClientResolveError::Refused(e.to_string()))?;
                Ok(client)
            }
            DispatchTarget::AuthorizedLiveV2 {
                gate,
                allowlist_override,
                lookup,
                connect_timeout,
                request_timeout,
            } => {
                if !gate.is_enabled() {
                    return Err(ClientResolveError::Refused(
                        "live delivery disabled".to_owned(),
                    ));
                }
                if !gate.is_allowed(workspace_id, sender_id, channel, recipient) {
                    return Err(ClientResolveError::Refused(
                        "live route not authorized".to_owned(),
                    ));
                }
                let sender = self
                    .load_live_sender(workspace_id, sender_id, channel)
                    .await?;
                let cfg = if is_self_service_credential_ref(Some(&sender.credential_ref)) {
                    if channel != "email" {
                        return Err(ClientResolveError::Refused(
                            "Self-service Unipile mailboxes are restricted to email senders."
                                .into(),
                        ));
                    }
                    let ss = SelfServiceUnipileConfig::parse_with_v2(
                        true,
                        DsnPolicy::ProductionHttpsOnly,
                        |key| (lookup)(key),
                    )
                    .map_err(|e| ClientResolveError::Refused(e.to_string()))?
                    .ok_or_else(|| {
                        ClientResolveError::Refused(
                            "Self-service Unipile mailbox setup is disabled on this server.".into(),
                        )
                    })?;
                    let cfg = ss
                        .into_unipile_config()
                        .with_timeouts(*connect_timeout, *request_timeout);
                    ensure_live_v2_config(&cfg)
                        .map_err(|e| ClientResolveError::Refused(e.to_string()))?;
                    cfg
                } else {
                    let allowlist = match allowlist_override {
                        Some(al) => al.clone(),
                        None => WorkspaceCredentialAllowlist::from_env()
                            .map_err(|e| ClientResolveError::Refused(e.to_string()))?,
                    };
                    resolve_live_v2_config(
                        workspace_id,
                        &sender.credential_ref,
                        &allowlist,
                        |key| (lookup)(key),
                    )
                    .map_err(|e| ClientResolveError::Refused(e.to_string()))?
                    .with_timeouts(*connect_timeout, *request_timeout)
                };
                let client = UnipileClient::new(cfg)
                    .map_err(|e| ClientResolveError::Refused(e.to_string()))?;
                ensure_live_v2_client(&client)
                    .map_err(|e| ClientResolveError::Refused(e.to_string()))?;
                Ok(client)
            }
            #[cfg(test)]
            DispatchTarget::LiveLoopbackForTesting {
                gate,
                allowlist,
                lookup,
                connect_timeout,
                request_timeout,
            } => {
                if !gate.is_enabled() {
                    return Err(ClientResolveError::Refused(
                        "live delivery disabled".to_owned(),
                    ));
                }
                if !gate.is_allowed(workspace_id, sender_id, channel, recipient) {
                    return Err(ClientResolveError::Refused(
                        "live route not authorized".to_owned(),
                    ));
                }
                let sender = self
                    .load_live_sender(workspace_id, sender_id, channel)
                    .await?;
                let cfg = if is_self_service_credential_ref(Some(&sender.credential_ref)) {
                    if channel != "email" {
                        return Err(ClientResolveError::Refused(
                            "Self-service Unipile mailboxes are restricted to email senders."
                                .into(),
                        ));
                    }
                    let ss = SelfServiceUnipileConfig::parse_with_v2(
                        true,
                        DsnPolicy::LoopbackHttpOnly,
                        |key| (lookup)(key),
                    )
                    .map_err(|e| ClientResolveError::Refused(e.to_string()))?
                    .ok_or_else(|| {
                        ClientResolveError::Refused(
                            "Self-service Unipile mailbox setup is disabled on this server.".into(),
                        )
                    })?;
                    ss.into_unipile_config()
                        .with_timeouts(*connect_timeout, *request_timeout)
                } else {
                    UnipileConfig::from_workspace_credential_ref_with_lookup(
                        workspace_id,
                        &sender.credential_ref,
                        allowlist,
                        DsnPolicy::LoopbackHttpOnly,
                        |key| (lookup)(key),
                    )
                    .map_err(|e| ClientResolveError::Refused(e.to_string()))?
                    .with_timeouts(*connect_timeout, *request_timeout)
                };
                let client = UnipileClient::new(cfg)
                    .map_err(|e| ClientResolveError::Refused(e.to_string()))?;
                ensure_loopback_client(&client)
                    .map_err(|e| ClientResolveError::Refused(e.to_string()))?;
                Ok(client)
            }
        }
    }

    async fn load_live_sender(
        &self,
        workspace_id: Uuid,
        sender_id: Uuid,
        channel: &str,
    ) -> std::result::Result<LiveSenderInfo, ClientResolveError> {
        let sender: Option<(String, String, Option<String>, bool, bool)> = sqlx::query_as(
            "SELECT provider,channel,credential_ref,enabled,live_authorized FROM sender_accounts WHERE workspace_id=$1 AND id=$2",
        )
        .bind(workspace_id)
        .bind(sender_id)
        .fetch_optional(&self.db)
        .await
        .map_err(|_| ClientResolveError::Transient)?;
        let (provider, sender_channel, cred_ref, enabled, live_authorized) =
            sender.ok_or_else(|| {
                ClientResolveError::Refused("Sender does not exist in this workspace.".into())
            })?;
        if provider != "unipile" {
            return Err(ClientResolveError::Refused(
                "Sender does not use the Unipile provider.".into(),
            ));
        }
        if !enabled || !live_authorized {
            return Err(ClientResolveError::Refused("sender disabled".into()));
        }
        if sender_channel != channel {
            return Err(ClientResolveError::Refused(
                "Sender channel does not match message channel.".into(),
            ));
        }
        if !matches!(channel, "email" | "linkedin") {
            return Err(ClientResolveError::Refused(
                "Sender channel is unsupported on Unipile live dispatch.".into(),
            ));
        }
        let Some(cred_ref) = cred_ref else {
            return Err(ClientResolveError::Refused(
                "Sender has no server-side credential_ref configured.".into(),
            ));
        };
        Ok(LiveSenderInfo {
            credential_ref: cred_ref,
        })
    }

    async fn send_inner(&self, m: &Message) -> Answer {
        if matches!(self.target, DispatchTarget::Disabled) {
            return Answer::Refused(DISABLED_REASON.to_owned());
        }
        let is_live = self.is_live_mode();
        if let Some(gate) = self.live_gate() {
            if !gate.is_enabled() {
                return Answer::Refused("live delivery disabled".to_owned());
            }
            if !gate.is_allowed(m.workspace_id, m.sender_id, &m.channel, &m.recipient) {
                return Answer::Refused("live route not authorized".to_owned());
            }
            if m.channel == "linkedin" {
                if !gate.is_linkedin_authorized() {
                    return Answer::Refused("linkedin delivery not authorized".to_owned());
                }
                if !m.subject.trim().is_empty() && !gate.is_linkedin_inmail_authorized() {
                    return Answer::Refused("linkedin inmail not authorized".to_owned());
                }
            }
        }
        if is_live && m.channel == "linkedin" {
            let mut conn = match self.db.acquire().await {
                Ok(c) => c,
                Err(_) => return Answer::Unknown,
            };
            if let Err(reason) =
                verify_linkedin_human_approval(&mut conn, m.workspace_id, m.sender_id, m.action_id)
                    .await
            {
                return Answer::Refused(reason);
            }
        }
        let payload = match build_outbound_payload(m) {
            Ok(p) => p,
            Err(reason) => return Answer::Refused(reason),
        };
        let actual_recipient = outbound_payload_recipient(&payload);
        let is_inmail_payload = matches!(payload, OutboundPayload::LinkedinInmail(_));
        let client = match self
            .resolve_client(m.workspace_id, m.sender_id, &m.channel, actual_recipient)
            .await
        {
            Ok(c) => c,
            Err(ClientResolveError::Refused(reason)) => return Answer::Refused(reason),
            Err(ClientResolveError::Transient) => return Answer::Unknown,
        };
        // Recheck the exact runtime allowlist and LinkedIn gates against the actual outbound
        // payload right before calling UnipileOutboundAdapter::deliver.
        if let Some(gate) = self.live_gate() {
            if !gate.is_enabled() {
                return Answer::Refused("live delivery disabled".to_owned());
            }
            if !gate.is_allowed(m.workspace_id, m.sender_id, &m.channel, actual_recipient) {
                return Answer::Refused("live route not authorized".to_owned());
            }
            if m.channel == "linkedin" {
                if !gate.is_linkedin_authorized() {
                    return Answer::Refused("linkedin delivery not authorized".to_owned());
                }
                if is_inmail_payload && !gate.is_linkedin_inmail_authorized() {
                    return Answer::Refused("linkedin inmail not authorized".to_owned());
                }
            }
        }
        let req = OutboundRequest {
            correlation_id: touch_correlation_id(m.key),
            sender_id: m.sender_id,
            action_id: Some(m.action_id),
            payload,
        };
        match self.adapter.deliver(m.workspace_id, &client, req).await {
            Ok(outcome) => map_delivery_outcome(outcome, is_live),
            Err(_) => Answer::Unknown,
        }
    }

    async fn lookup_inner(&self, l: &Lookup) -> Answer {
        if matches!(self.target, DispatchTarget::Disabled) {
            return Answer::Refused(DISABLED_REASON.to_owned());
        }
        let is_live = self.is_live_mode();
        if is_live {
            // An asynchronously ingested bounce for this action resolves an accepted send to failed.
            let bounced: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM inbound_events WHERE workspace_id=$1 AND related_action_id=$2 AND event_kind='bounce' AND association_status='matched')",
            )
            .bind(l.workspace_id)
            .bind(l.action_id)
            .fetch_one(&self.db)
            .await
            .unwrap_or(false);
            if bounced {
                return Answer::Refused("message bounced".into());
            }
        }
        let correlation_id = touch_correlation_id(l.key);
        let row = match sqlx::query_as::<_, DeliveryLedgerRow>(
            r#"SELECT sender_id,action_id,channel,recipient,status,
                      provider_message_id,provider_chat_id,provider_tracking_id,provider_immutable_id,
                      error_code,error_detail,retry_after_at,updated_at
               FROM unipile_deliveries
               WHERE workspace_id=$1 AND correlation_id=$2"#,
        )
        .bind(l.workspace_id)
        .bind(&correlation_id)
        .fetch_optional(&self.db)
        .await
        {
            Ok(row) => row,
            Err(_) => return Answer::Unknown,
        };

        let Some(row) = row else {
            // UnipileOutboundAdapter always commits `unipile_deliveries` in `in_flight` before
            // dialing HTTP, so absence of a row proves no provider send was attempted.
            return Answer::NotReceived;
        };

        if row.sender_id != l.sender_id || row.action_id.is_some_and(|aid| aid != l.action_id) {
            return Answer::Refused(
                "unipile delivery correlation_id belongs to a different sender or action".into(),
            );
        }

        match row.status.as_str() {
            "sent" => {
                if row.has_any_outbound_id() {
                    if is_live {
                        Answer::Accepted
                    } else {
                        Answer::Delivered
                    }
                } else {
                    Answer::Unknown
                }
            }
            "permanent_failure" => Answer::Refused(format_error(
                row.error_code.as_deref(),
                row.error_detail.as_deref(),
                "permanent provider failure",
            )),
            "disconnected" => {
                let reconnected: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM unipile_accounts WHERE workspace_id=$1 AND sender_id=$2 AND disconnected_at IS NULL AND status='ok')",
                )
                .bind(l.workspace_id)
                .bind(l.sender_id)
                .fetch_one(&self.db)
                .await
                .unwrap_or(false);
                if reconnected {
                    Answer::NotReceived
                } else {
                    Answer::Refused(format_error(
                        row.error_code.as_deref(),
                        row.error_detail.as_deref(),
                        "sender account disconnected",
                    ))
                }
            }
            "transient_failure" | "throttled" => {
                if let Some(until) = row.retry_after_at
                    && until > Utc::now()
                {
                    Answer::Unknown
                } else {
                    Answer::NotReceived
                }
            }
            "in_flight" => {
                let stale_before = Utc::now() - self.stale_in_flight_after;
                if row.updated_at >= stale_before {
                    return Answer::Unknown;
                }
                // Transition stale in_flight rows to uncertain and immediately reconcile without resending.
                if self
                    .adapter
                    .mark_stale_in_flight_uncertain(l.workspace_id, stale_before)
                    .await
                    .is_err()
                {
                    return Answer::Unknown;
                }
                self.reconcile_uncertain(l, &correlation_id, &row.channel, &row.recipient)
                    .await
            }
            "uncertain" => {
                self.reconcile_uncertain(l, &correlation_id, &row.channel, &row.recipient)
                    .await
            }
            _ => Answer::Unknown,
        }
    }

    async fn reconcile_uncertain(
        &self,
        l: &Lookup,
        correlation_id: &str,
        channel: &str,
        recipient: &str,
    ) -> Answer {
        let is_live = self.is_live_mode();
        let Ok(client) = self
            .resolve_client(l.workspace_id, l.sender_id, channel, recipient)
            .await
        else {
            // Never return NotReceived on an uncertain row: blind resend is forbidden.
            return Answer::Unknown;
        };
        let confirmed_answer = if is_live {
            Answer::Accepted
        } else {
            Answer::Delivered
        };
        match self
            .adapter
            .reconcile(l.workspace_id, &client, correlation_id)
            .await
        {
            Ok(ReconcileOutcome::ConfirmedSent { outbound_ids, .. }) if outbound_ids.has_any() => {
                confirmed_answer
            }
            Ok(ReconcileOutcome::AlreadyResolved {
                status,
                outbound_ids,
                ..
            }) if status == "sent" && outbound_ids.has_any() => confirmed_answer,
            Ok(
                ReconcileOutcome::ConfirmedSent { .. }
                | ReconcileOutcome::AlreadyResolved { .. }
                | ReconcileOutcome::StillUncertain { .. }
                | ReconcileOutcome::RetryReconcileLater { .. },
            )
            | Err(_) => Answer::Unknown,
        }
    }
}

impl Provider for UnipileDispatchProvider {
    async fn send(&self, m: &Message) -> Answer {
        self.send_inner(m).await
    }

    async fn lookup(&self, _key: Uuid) -> Answer {
        // Tenant-scoped context (`lookup_in`) is required for Unipile lookups.
        if matches!(self.target, DispatchTarget::Disabled) {
            Answer::Refused(DISABLED_REASON.to_owned())
        } else {
            Answer::Unknown
        }
    }

    async fn lookup_in(&self, l: &Lookup) -> Answer {
        self.lookup_inner(l).await
    }

    fn dispatch_mode(&self) -> DispatchMode {
        match self.target {
            DispatchTarget::Disabled => DispatchMode::SimulationOnly,
            DispatchTarget::LoopbackEnvLookup { .. } | DispatchTarget::LoopbackClient(_) => {
                DispatchMode::UnipileLoopbackOnly
            }
            DispatchTarget::AuthorizedLiveV2 { .. } => DispatchMode::SimulationAndAuthorizedLive,
            #[cfg(test)]
            DispatchTarget::LiveLoopbackForTesting { .. } => {
                DispatchMode::SimulationAndAuthorizedLive
            }
        }
    }

    fn live_enabled(&self) -> bool {
        self.live_gate().is_some_and(LiveGate::is_enabled)
    }

    async fn evaluate_live_hold(
        &self,
        t: &mut PgConnection,
        now: DateTime<Utc>,
        w: Uuid,
        touch: Uuid,
        current_hold: Option<String>,
    ) -> Result<Option<String>> {
        let Some(gate) = self.live_gate() else {
            return Ok(current_hold);
        };
        let allowlist = self.effective_live_allowlist();
        evaluate_live_hold_with(t, now, w, touch, current_hold, gate, allowlist.as_ref()).await
    }
}

/// Production delivery provider routing each job strictly by its recorded `delivery_jobs.provider`
/// and `sender_accounts` state:
/// - `simulation` senders (`enabled = true`) -> `Simulation`
/// - Live-authorized `unipile` senders (`enabled = true`, `live_authorized = true`) -> `UnipileDispatchProvider`
/// - Disabled or live Unipile senders are NEVER simulated; simulation senders NEVER call Unipile.
pub(super) struct ProductionProvider {
    db: PgPool,
    simulation: Simulation,
    unipile: UnipileDispatchProvider,
}

impl ProductionProvider {
    pub(super) fn from_env(db: PgPool) -> Self {
        Self {
            simulation: Simulation(db.clone()),
            unipile: UnipileDispatchProvider::authorized_live_v2_from_env(db.clone()),
            db,
        }
    }

    #[cfg(test)]
    pub(super) fn new(db: PgPool, unipile: UnipileDispatchProvider) -> Self {
        Self {
            simulation: Simulation(db.clone()),
            unipile,
            db,
        }
    }
}

impl Provider for ProductionProvider {
    async fn send(&self, m: &Message) -> Answer {
        let row: std::result::Result<Option<(String, String, bool, bool)>, _> = sqlx::query_as(
            r#"SELECT j.provider, s.provider, s.enabled, s.live_authorized
               FROM delivery_jobs j
               JOIN actions a ON a.workspace_id = j.workspace_id AND a.id = j.action_id
               JOIN sender_accounts s ON s.workspace_id = a.workspace_id AND s.id = a.sender_id
               WHERE j.workspace_id = $1 AND j.action_id = $2 AND a.sender_id = $3"#,
        )
        .bind(m.workspace_id)
        .bind(m.action_id)
        .bind(m.sender_id)
        .fetch_optional(&self.db)
        .await;

        let Ok(Some((job_provider, sender_provider, sender_enabled, live_authorized))) = row else {
            return match row {
                Ok(None) => Answer::Refused("delivery job or sender not found".into()),
                Err(_) => Answer::Unknown,
                Ok(Some(_)) => unreachable!(),
            };
        };

        if !sender_enabled {
            return Answer::Refused("sender disabled".into());
        }

        match (job_provider.as_str(), sender_provider.as_str()) {
            ("simulation", "simulation") => self.simulation.send(m).await,
            ("unipile", "unipile") => {
                if !live_authorized {
                    return Answer::Refused("sender not live-authorized".into());
                }
                self.unipile.send(m).await
            }
            ("simulation", "unipile") => {
                Answer::Refused("Unipile senders cannot be dispatched via simulation".into())
            }
            ("unipile", "simulation") => {
                Answer::Refused("Simulation senders cannot be dispatched via Unipile".into())
            }
            _ => Answer::Refused("delivery job provider mismatch".into()),
        }
    }

    async fn lookup(&self, _key: Uuid) -> Answer {
        // Tenant- and action-scoped lookup (`lookup_in`) is required to route between
        // simulation and Unipile ledgers safely.
        Answer::Unknown
    }

    async fn lookup_in(&self, l: &Lookup) -> Answer {
        let job_provider: std::result::Result<Option<String>, _> = sqlx::query_scalar(
            "SELECT provider FROM delivery_jobs WHERE workspace_id=$1 AND action_id=$2",
        )
        .bind(l.workspace_id)
        .bind(l.action_id)
        .fetch_optional(&self.db)
        .await;

        match job_provider {
            Ok(Some(p)) if p == "simulation" => self.simulation.lookup_in(l).await,
            Ok(Some(p)) if p == "unipile" => self.unipile.lookup_in(l).await,
            Ok(Some(_)) => Answer::Refused("unknown delivery job provider".into()),
            Ok(None) | Err(_) => Answer::Unknown,
        }
    }

    fn dispatch_mode(&self) -> DispatchMode {
        DispatchMode::SimulationAndAuthorizedLive
    }

    fn live_enabled(&self) -> bool {
        self.unipile.live_enabled()
    }

    async fn evaluate_live_hold(
        &self,
        t: &mut PgConnection,
        now: DateTime<Utc>,
        w: Uuid,
        touch: Uuid,
        current_hold: Option<String>,
    ) -> Result<Option<String>> {
        self.unipile
            .evaluate_live_hold(t, now, w, touch, current_hold)
            .await
    }
}

struct LiveSenderInfo {
    credential_ref: String,
}

#[derive(sqlx::FromRow)]
struct DeliveryLedgerRow {
    sender_id: Uuid,
    action_id: Option<Uuid>,
    channel: String,
    recipient: String,
    status: String,
    provider_message_id: Option<String>,
    provider_chat_id: Option<String>,
    provider_tracking_id: Option<String>,
    provider_immutable_id: Option<String>,
    error_code: Option<String>,
    error_detail: Option<String>,
    retry_after_at: Option<DateTime<Utc>>,
    updated_at: DateTime<Utc>,
}

impl DeliveryLedgerRow {
    fn has_any_outbound_id(&self) -> bool {
        self.provider_message_id.is_some()
            || self.provider_chat_id.is_some()
            || self.provider_tracking_id.is_some()
            || self.provider_immutable_id.is_some()
    }
}

/// Resolve a live V2 `UnipileConfig` strictly through the per-workspace allowlist under
/// `DsnPolicy::ProductionHttpsOnly`, defaulting an unset `<ALIAS>_DSN` to `https://api.unipile.com`
/// and refusing any non-V2 or loopback DSN.
pub(super) fn resolve_live_v2_config<F>(
    workspace_id: Uuid,
    credential_ref: &str,
    allowlist: &WorkspaceCredentialAllowlist,
    lookup: F,
) -> Result<UnipileConfig>
where
    F: Fn(&str) -> Option<String>,
{
    let alias = allowlist.authorize(workspace_id, credential_ref)?;
    let dsn_var = format!("{alias}_DSN");
    let cfg = UnipileConfig::from_workspace_credential_ref_with_lookup(
        workspace_id,
        credential_ref,
        allowlist,
        DsnPolicy::ProductionHttpsOnly,
        |key| {
            let val = lookup(key);
            if val.as_deref().map(str::trim).is_none_or(str::is_empty) && key == dsn_var {
                Some(PRODUCTION_V2_DSN.to_owned())
            } else {
                val
            }
        },
    )?
    .with_v2(true)?;
    ensure_live_v2_config(&cfg)?;
    Ok(cfg)
}

fn ensure_live_v2_config(cfg: &UnipileConfig) -> Result<()> {
    ensure!(
        cfg.is_v2() && cfg.policy() == DsnPolicy::ProductionHttpsOnly && !cfg.is_loopback(),
        "Authorized live Unipile V2 dispatch requires ProductionHttpsOnly non-loopback config"
    );
    ensure!(
        cfg.dsn_base().eq_ignore_ascii_case(PRODUCTION_V2_DSN),
        "Authorized live Unipile V2 dispatch requires production V2 DSN {PRODUCTION_V2_DSN}"
    );
    Ok(())
}

fn ensure_live_v2_client(client: &UnipileClient) -> Result<()> {
    ensure_live_v2_config(client.config())
}

#[allow(dead_code)]
fn ensure_loopback_client(client: &UnipileClient) -> Result<()> {
    ensure!(
        client.config().policy() == DsnPolicy::LoopbackHttpOnly && client.config().is_loopback(),
        "Local loopback Unipile dispatch refuses non-loopback or production Unipile clients"
    );
    Ok(())
}

/// Map a worker `Message` to a typed Unipile `OutboundPayload`.
///
/// For `linkedin`, the touch's existing `subject` selects only the *requested* message type:
/// - Empty / whitespace subject -> `OutboundPayload::LinkedinMessage` (prefers a peer-validated
///   known thread for the same contact and sender in V2, otherwise starts a 1:1 DM).
/// - Non-empty subject -> `OutboundPayload::LinkedinInmail` (explicit InMail request; never
///   auto-spent without server-configured `COMET_LINKEDIN_INMAIL=enabled`, human approval, exact
///   route authorization, and V2 credit preflight).
fn build_outbound_payload(m: &Message) -> std::result::Result<OutboundPayload, String> {
    match m.channel.as_str() {
        "email" => Ok(OutboundPayload::Email(EmailMessage {
            to_email: m.recipient.clone(),
            to_name: None,
            subject: m.subject.clone(),
            body: m.body.clone(),
            reply_to_message_id: None,
            from_alias: None,
            extra_headers: Vec::new(),
        })),
        "linkedin" => {
            if m.subject.trim().is_empty() {
                Ok(OutboundPayload::LinkedinMessage(LinkedinMessage {
                    recipient: m.recipient.clone(),
                    existing_chat_id: None,
                    body: m.body.clone(),
                }))
            } else {
                Ok(OutboundPayload::LinkedinInmail(LinkedinInmail {
                    recipient: m.recipient.clone(),
                    subject: m.subject.clone(),
                    body: m.body.clone(),
                    linkedin_api: None,
                }))
            }
        }
        other => Err(format!(
            "{other}_outbound_delivery: channel '{other}' is unsupported on the Unipile adapter (supported: email, linkedin)"
        )),
    }
}

fn outbound_payload_recipient(payload: &OutboundPayload) -> &str {
    match payload {
        OutboundPayload::Email(e) => &e.to_email,
        OutboundPayload::EmailNewsletterRecipient(e) => &e.to_email,
        OutboundPayload::LinkedinMessage(m) => &m.recipient,
        OutboundPayload::LinkedinInmail(m) => &m.recipient,
        OutboundPayload::LinkedinNewsletterUnsupported { .. } => "",
    }
}

fn map_delivery_outcome(outcome: DeliveryOutcome, is_live: bool) -> Answer {
    match outcome {
        DeliveryOutcome::Sent { outbound_ids, .. } if outbound_ids.has_any() => {
            if is_live {
                Answer::Accepted
            } else {
                Answer::Delivered
            }
        }
        DeliveryOutcome::Sent { .. } => Answer::Unknown,
        DeliveryOutcome::LiveDeliveryDisabled { reason } => Answer::Refused(reason),
        DeliveryOutcome::UnsupportedCapability { action, reason } => {
            Answer::Refused(format!("{action}: {reason}"))
        }
        DeliveryOutcome::PermanentFailure { code, detail, .. } => {
            Answer::Refused(format!("{code}: {detail}"))
        }
        DeliveryOutcome::Disconnected {
            account_status,
            code,
            detail,
            ..
        } => Answer::Refused(format!(
            "account {}: {code}: {detail}",
            account_status.as_str()
        )),
        DeliveryOutcome::AlreadyInFlight { .. }
        | DeliveryOutcome::Throttled { .. }
        | DeliveryOutcome::TransientFailure { .. }
        | DeliveryOutcome::Uncertain { .. } => Answer::Unknown,
    }
}

fn format_error(code: Option<&str>, detail: Option<&str>, fallback: &str) -> String {
    match (
        code.filter(|s| !s.is_empty()),
        detail.filter(|s| !s.is_empty()),
    ) {
        (Some(c), Some(d)) => format!("{c}: {d}"),
        (Some(c), None) => c.to_owned(),
        (None, Some(d)) => d.to_owned(),
        (None, None) => fallback.to_owned(),
    }
}

#[derive(sqlx::FromRow)]
struct LiveGateCheck {
    sender_id: Uuid,
    provider: String,
    channel: String,
    sender_address: String,
    credential_ref: Option<String>,
    enabled: bool,
    live_authorized: bool,
    recipient: String,
    touch_subject: String,
    account_status: Option<String>,
    account_provider_type: Option<String>,
    account_capabilities: Option<Value>,
    daily_limit_reached: bool,
}

/// Evaluates runtime live gate, exact route allowlist, credential allowlist, Unipile account
/// readiness, and daily limit using production `LiveGate::runtime()` and env allowlist.
/// Used by `delivery::write` (`delivery_resolve(outcome="retry")`).
pub(super) async fn evaluate_live_hold_runtime(
    t: &mut PgConnection,
    now: DateTime<Utc>,
    w: Uuid,
    touch: Uuid,
    current_hold: Option<String>,
) -> Result<Option<String>> {
    let gate = LiveGate::runtime();
    let allowlist = WorkspaceCredentialAllowlist::from_env().ok();
    evaluate_live_hold_with(t, now, w, touch, current_hold, &gate, allowlist.as_ref()).await
}

async fn evaluate_live_hold_with(
    t: &mut PgConnection,
    now: DateTime<Utc>,
    w: Uuid,
    touch: Uuid,
    current_hold: Option<String>,
    gate: &LiveGate,
    allowlist: Option<&WorkspaceCredentialAllowlist>,
) -> Result<Option<String>> {
    // Only re-evaluate enabled Unipile touches that passed all plan/campaign/approval/opt-out/
    // recipient/enabled checks in `GATE` and stopped at `'live delivery disabled'`.
    if current_hold.as_deref() != Some("live delivery disabled") {
        return Ok(current_hold);
    }

    let Some(row) = sqlx::query_as::<_, LiveGateCheck>(
        r#"SELECT
            t.sender_id,
            s.provider,
            s.channel,
            s.address AS sender_address,
            s.credential_ref,
            s.enabled,
            s.live_authorized,
            coalesce(m.recipient, t.recipient) AS recipient,
            coalesce(m.subject, t.subject) AS touch_subject,
            ua.status AS account_status,
            ua.provider_type AS account_provider_type,
            ua.capabilities AS account_capabilities,
            (u.attempts >= s.daily_limit) AS daily_limit_reached
        FROM plan_touches t
        JOIN sender_accounts s ON s.workspace_id = t.workspace_id AND s.id = t.sender_id
        LEFT JOIN actions m ON m.workspace_id = t.workspace_id AND m.touch_id = t.id
        LEFT JOIN LATERAL (
            SELECT status, provider_type, capabilities
            FROM unipile_accounts x
            WHERE x.workspace_id = s.workspace_id AND x.sender_id = s.id AND x.disconnected_at IS NULL
            LIMIT 1
        ) ua ON true
        CROSS JOIN LATERAL (
            SELECT coalesce(sum(q.attempts), 0) AS attempts
            FROM actions x
            JOIN delivery_jobs q ON q.workspace_id = x.workspace_id AND q.action_id = x.id
            WHERE x.workspace_id = t.workspace_id AND x.sender_id = t.sender_id AND q.last_attempt_at > $1 - interval '1 day'
        ) u
        WHERE t.workspace_id = $2 AND t.id = $3"#,
    )
    .bind(now)
    .bind(w)
    .bind(touch)
    .fetch_optional(&mut *t)
    .await?
    else {
        return Ok(current_hold);
    };

    if row.provider != "unipile" {
        return Ok(current_hold);
    }
    if !row.enabled || !row.live_authorized {
        return Ok(Some("sender disabled".to_owned()));
    }
    if !gate.is_enabled() {
        return Ok(Some("live delivery disabled".to_owned()));
    }
    if !gate.is_allowed(w, row.sender_id, &row.channel, &row.recipient) {
        return Ok(Some("live route not authorized".to_owned()));
    }
    if !matches!(row.channel.as_str(), "email" | "linkedin") {
        return Ok(Some("sender channel unsupported".to_owned()));
    }
    if row.channel == "linkedin" {
        if !gate.is_linkedin_authorized() {
            return Ok(Some("linkedin delivery not authorized".to_owned()));
        }
        if !verify_linkedin_touch_human_approval(&mut *t, w, touch).await? {
            return Ok(Some("human approval required".to_owned()));
        }
        if !row.touch_subject.trim().is_empty() && !gate.is_linkedin_inmail_authorized() {
            return Ok(Some("linkedin inmail not authorized".to_owned()));
        }
    }

    let cred_status = evaluate_credential_status(w, row.credential_ref.as_deref(), allowlist);
    match cred_status {
        CredentialProvisioningStatus::Missing => {
            return Ok(Some("sender credential_ref missing".to_owned()));
        }
        CredentialProvisioningStatus::InvalidNamespace => {
            return Ok(Some("sender credential_ref invalid".to_owned()));
        }
        CredentialProvisioningStatus::NotAllowlisted => {
            return Ok(Some("sender credential_ref not allowlisted".to_owned()));
        }
        CredentialProvisioningStatus::SelfServiceDisabled => {
            return Ok(Some("self-service mailbox setup disabled".to_owned()));
        }
        CredentialProvisioningStatus::SelfServiceConfigured => {
            if row.channel != "email" {
                return Ok(Some("self-service email only".to_owned()));
            }
            if row
                .account_capabilities
                .as_ref()
                .and_then(|c| c.get("imported"))
                .and_then(Value::as_bool)
                == Some(true)
            {
                return Ok(Some("imported account cannot use self-service".to_owned()));
            }
            if let Ok(Some(ss_cfg)) =
                crate::unipile::self_service_config_from_env(crate::unipile::dsn_policy_from_env())
            {
                let recorded_scope = row
                    .account_capabilities
                    .as_ref()
                    .and_then(|c| c.get("account_scope_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if recorded_scope != Some(ss_cfg.account_scope_id()) {
                    return Ok(Some("sender scope mismatch".to_owned()));
                }
            }
        }
        CredentialProvisioningStatus::Allowlisted => {}
    }

    let Some(account_status) = row.account_status.as_deref() else {
        return Ok(Some("sender not connected".to_owned()));
    };
    if account_status != "ok" {
        return Ok(Some(format!("sender {account_status}")));
    }

    let snap = AccountBindingSnapshot {
        status: account_status.to_owned(),
        provider_type: row
            .account_provider_type
            .clone()
            .unwrap_or_else(|| "unknown".into()),
        capabilities: row
            .account_capabilities
            .clone()
            .unwrap_or_else(|| serde_json::json!({})),
        disconnected_at: None,
    };
    let readiness = compute_sender_readiness(
        &row.channel,
        &row.provider,
        &row.sender_address,
        row.enabled,
        cred_status,
        Some(&snap),
    );
    if readiness
        .blockers
        .iter()
        .any(|b| b == "provider_type_channel_mismatch")
    {
        return Ok(Some("sender provider mismatch".to_owned()));
    }
    if readiness
        .blockers
        .iter()
        .any(|b| b == "sender_identity_mismatch")
    {
        return Ok(Some("sender identity mismatch".to_owned()));
    }
    if !readiness.ready_for_delivery {
        return Ok(Some(
            readiness
                .blockers
                .first()
                .cloned()
                .unwrap_or_else(|| "sender not ready".to_owned()),
        ));
    }
    if row.daily_limit_reached {
        return Ok(Some("daily limit".to_owned()));
    }
    Ok(None)
}

#[derive(sqlx::FromRow)]
struct LoopbackGateCheck {
    provider: String,
    channel: String,
    has_credential_ref: bool,
    account_status: Option<String>,
    account_provider_type: Option<String>,
    loopback_approval: String,
    other_unipile_touch_ineligible: bool,
    recipient_changed: bool,
    daily_limit_reached: bool,
}

/// Evaluates all PostgreSQL approval, recipient, account-readiness and rate-limit guards for
/// `DispatchMode::UnipileLoopbackOnly` while `sender_accounts.live_providers_disabled` remains
/// enforced (`enabled = false` for `provider = 'unipile'`).
///
/// Never called in `DispatchMode::SimulationOnly` or `DispatchMode::SimulationAndAuthorizedLive`.
pub(super) async fn evaluate_loopback_hold(
    t: &mut PgConnection,
    now: DateTime<Utc>,
    w: Uuid,
    touch: Uuid,
    current_hold: Option<String>,
) -> Result<Option<String>> {
    // Only re-evaluate holds that could be caused by `live_providers_disabled` (enabled=false on
    // provider='unipile') or an eligible simulation sender that a Unipile-only worker must not claim.
    if !matches!(
        current_hold.as_deref(),
        None | Some("approval invalidated" | "sender disabled")
    ) {
        return Ok(current_hold);
    }

    let Some(row) = sqlx::query_as::<_, LoopbackGateCheck>(
        r#"SELECT
            s.provider,
            s.channel,
            (s.credential_ref IS NOT NULL) AS has_credential_ref,
            ua.status AS account_status,
            ua.provider_type AS account_provider_type,
            CASE
                WHEN d.id IS NULL OR (NOT d.approved AND d.plan_version < p.content_version) THEN 'pending'
                WHEN NOT d.approved THEN 'rejected'
                WHEN d.invalidated_at IS NULL
                 AND d.plan_version >= p.content_version
                 AND c.version = p.contact_version
                 AND NOT c.suppressed
                 AND am.active
                 AND a.enabled
                 AND (a.human OR a.send_mode <> 'deny')
                 AND EXISTS(SELECT 1 FROM plan_touches pt WHERE pt.workspace_id = p.workspace_id AND pt.plan_id = p.id)
                 AND NOT EXISTS(
                    SELECT 1
                    FROM plan_touches pt
                    JOIN sender_accounts xs ON xs.workspace_id = pt.workspace_id AND xs.id = pt.sender_id
                    WHERE pt.workspace_id = p.workspace_id
                      AND pt.plan_id = p.id
                      AND NOT EXISTS(SELECT 1 FROM actions xm WHERE xm.workspace_id = pt.workspace_id AND xm.touch_id = pt.id)
                      AND (
                        (xs.provider = 'simulation' AND NOT xs.enabled)
                        OR xs.provider NOT IN ('simulation', 'unipile')
                      )
                 )
                THEN 'approved'
                ELSE 'invalidated'
            END AS loopback_approval,
            EXISTS(
                SELECT 1
                FROM plan_touches pt
                JOIN sender_accounts xs ON xs.workspace_id = pt.workspace_id AND xs.id = pt.sender_id
                WHERE pt.workspace_id = p.workspace_id
                  AND pt.plan_id = p.id
                  AND pt.id <> t.id
                  AND xs.provider = 'unipile'
                  AND NOT EXISTS(SELECT 1 FROM actions xm WHERE xm.workspace_id = pt.workspace_id AND xm.touch_id = pt.id)
                  AND (
                    xs.credential_ref IS NULL
                    OR xs.channel NOT IN ('email', 'linkedin')
                    OR NOT EXISTS(
                        SELECT 1 FROM unipile_accounts xua
                        WHERE xua.workspace_id = xs.workspace_id
                          AND xua.sender_id = xs.id
                          AND xua.disconnected_at IS NULL
                          AND xua.status = 'ok'
                    )
                  )
            ) AS other_unipile_touch_ineligible,
            (r.recipient IS DISTINCT FROM coalesce(m.recipient, t.recipient)) AS recipient_changed,
            (u.attempts >= s.daily_limit) AS daily_limit_reached
        FROM plan_touches t
        JOIN outreach_plans p ON p.workspace_id = t.workspace_id AND p.id = t.plan_id
        JOIN contacts c ON c.workspace_id = p.workspace_id AND c.id = p.contact_id
        JOIN audience_members am ON am.workspace_id = p.workspace_id AND am.audience_id = p.audience_id AND am.contact_id = p.contact_id
        JOIN actors a ON a.workspace_id = p.workspace_id AND a.id = p.actor_id
        JOIN sender_accounts s ON s.workspace_id = t.workspace_id AND s.id = t.sender_id
        LEFT JOIN actions m ON m.workspace_id = t.workspace_id AND m.touch_id = t.id
        LEFT JOIN LATERAL (
            SELECT * FROM plan_decisions x
            WHERE x.workspace_id = p.workspace_id AND x.plan_id = p.id
            ORDER BY x.id DESC LIMIT 1
        ) d ON true
        LEFT JOIN LATERAL (
            SELECT status, provider_type FROM unipile_accounts x
            WHERE x.workspace_id = s.workspace_id AND x.sender_id = s.id AND x.disconnected_at IS NULL
            LIMIT 1
        ) ua ON true
        CROSS JOIN LATERAL (
            SELECT CASE
                WHEN t.channel = 'email' THEN c.email
                ELSE (SELECT address FROM contact_addresses ca WHERE ca.workspace_id = t.workspace_id AND ca.contact_id = t.contact_id AND ca.channel = t.channel)
            END AS recipient
        ) r
        CROSS JOIN LATERAL (
            SELECT coalesce(sum(q.attempts), 0) AS attempts
            FROM actions x
            JOIN delivery_jobs q ON q.workspace_id = x.workspace_id AND q.action_id = x.id
            WHERE x.workspace_id = t.workspace_id AND x.sender_id = t.sender_id AND q.last_attempt_at > $1 - interval '1 day'
        ) u
        WHERE t.workspace_id = $2 AND t.id = $3"#,
    )
    .bind(now)
    .bind(w)
    .bind(touch)
    .fetch_optional(t)
    .await?
    else {
        return Ok(current_hold);
    };

    if row.provider != "unipile" {
        // Never allow a Unipile loopback worker to silently simulate a simulation sender,
        // and never relax holds on disabled simulation senders.
        return Ok(current_hold.or_else(|| Some("sender provider is simulation".to_owned())));
    }

    if row.loopback_approval != "approved" {
        return Ok(Some(format!("approval {}", row.loopback_approval)));
    }
    if row.recipient_changed {
        return Ok(Some("recipient changed".to_owned()));
    }
    if !row.has_credential_ref {
        return Ok(Some("sender credential_ref missing".to_owned()));
    }
    if !matches!(row.channel.as_str(), "email" | "linkedin") {
        return Ok(Some("sender channel unsupported".to_owned()));
    }
    let Some(account_status) = row.account_status.as_deref() else {
        return Ok(Some("sender not connected".to_owned()));
    };
    if account_status != "ok" {
        return Ok(Some(format!("sender {account_status}")));
    }
    if let Some(pt) = row.account_provider_type.as_deref()
        && pt != "unknown"
        && !account_type_matches_channel(&row.channel, pt)
    {
        return Ok(Some("sender provider mismatch".to_owned()));
    }
    if row.other_unipile_touch_ineligible {
        return Ok(Some("approval invalidated".to_owned()));
    }
    if row.daily_limit_reached {
        return Ok(Some("daily limit".to_owned()));
    }
    Ok(None)
}

#[cfg(test)]
#[path = "unipile_dispatch_test.rs"]
mod tests;

#[cfg(test)]
#[path = "unipile_live_worker_test.rs"]
mod live_tests;

#[cfg(test)]
#[path = "linkedin_test.rs"]
mod linkedin_tests;
