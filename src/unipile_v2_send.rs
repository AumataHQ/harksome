//! Unipile API v2 outbound email, LinkedIn messaging, user resolution, and reconciliation
//! methods for `UnipileClient`.
//!
//! Included as a child module of `src/unipile_http.rs` (`#[path = "unipile_v2_send.rs"] mod v2_send;`).
//! Each `pub(super) async fn v2_*` method mirrors the exact parameter and return types of its
//! corresponding v1 method on `UnipileClient` so the caller can dispatch via `if self.is_v2()`.
//!
//! # Verified Official Unipile v2 Endpoints (OpenAPI 3.1.0 / v2.87.0)
//! - Email submit: `POST /v2/{account_id}/emails/send` (`application/json`)
//! - Email Sent folder discovery: `GET /v2/{account_id}/folders` (`role == "SENT"`)
//! - Email reconciliation list: `GET /v2/{account_id}/folders/{folder_id}/emails?meta_only=true`
//! - LinkedIn user resolution: `GET /v2/{account_id}/users/{user_id}?variant=linkedin_classic`
//! - LinkedIn InMail credits: `GET /v2/{account_id}/linkedin/inmail-credits`
//! - LinkedIn inbox discovery: `GET /v2/{account_id}/inboxes`
//! - LinkedIn start 1:1 chat: `POST /v2/{account_id}/inboxes/{inbox_id}/chats/send` (`application/json`)
//! - LinkedIn get single chat (peer validation): `GET /v2/{account_id}/chats/{chat_id}`
//! - LinkedIn send chat message: `POST /v2/{account_id}/chats/{chat_id}/messages/send` (`application/json`)
//! - LinkedIn list inbox chats: `GET /v2/{account_id}/inboxes/{inbox_id}/chats`
//! - LinkedIn list chat messages: `GET /v2/{account_id}/chats/{chat_id}/messages`
//!
//! # Security & Minimal-Exposure Guardrails
//! - Production live requests permit `https://api.unipile.com` (standard HTTPS port 443) ONLY;
//!   v1 shard hosts (`apiXX.unipile.com:PORT`), custom ports, embedded credentials, paths, queries,
//!   and redirects are rejected fail-closed before any HTTP call. Test mode (`LoopbackHttpOnly`)
//!   permits loopback `http://` mocks only.
//! - Email sends accept exactly one validated `to` recipient (never `cc`/`bcc`) and block custom
//!   headers that Unipile v2 allows to override routing/envelope headers (`To`, `Cc`, `Bcc`,
//!   `From`, `Sender`, `Reply-To`, `Resent-*`, `Return-Path`, `Subject`, `Date`, `Message-ID`,
//!   etc.).
//! - LinkedIn starts always pass `users_ids` as a single JSON string (1:1 chat) rather than an
//!   array (group chat) and reject `"me"` as a recipient identifier.
//! - Email reconciliation reads ONLY a `SENT`-role folder with `meta_only=true` and
//!   `Cache-Control: no-cache`, never falls back to `/v2/{account_id}/emails` (all folders), and
//!   returns only messages carrying `X-Comet-Correlation-Id` with all unrelated headers stripped.
//! - LinkedIn reconciliation queries ONLY enabled primary outbound inboxes (`CLASSIC_PRIMARY`,
//!   `SALES_NAVIGATOR_PRIMARY`), ignores group/channel chats, omits chat preview content, and
//!   returns ONLY outbound (`is_sender == true`) non-deleted, non-event messages.
//! - Ambiguous POST failures (500/502/504, `503 provider/*`, client timeouts, I/O errors,
//!   malformed 2xx JSON, or 2xx missing outbound IDs) classify as `ProviderCallError::Uncertain`
//!   so callers reconcile rather than blind-resend.
//!
//! # Known Limitations
//! 1. **Account ID on `v2_list_chat_messages`**: Unipile v2 requires `account_id` in the path
//!    (`GET /v2/{account_id}/chats/{chat_id}/messages`), whereas the v1 signature takes only
//!    `(chat_id, limit)`. This module resolves `account_id` strictly from an API-key-and-DSN-scoped
//!    bounded in-memory cache populated by `v2_list_chats`, `v2_start_chat`, and
//!    `v2_send_chat_message` (covering all `start_chat` reconciliations and same-process
//!    `send_chat_message` reconciliations). After a cold process restart for an existing-chat reply
//!    where `list_chats` is not called first, `v2_list_chat_messages` fails closed
//!    (`v2/missing_account_id_for_chat_messages`, leaving reconciliation `StillUncertain`) rather
//!    than probing `/v2/accounts`. Callers that already hold `provider_account_id` can use
//!    `v2_list_chat_messages_for_account`.
//! 2. **Plain-text email body only**: `SendEmailPayload` carries a single `body: String`, which
//!    `v2_send_email` sends as `plain_text`. HTML formatting and open/click `tracking_options` are
//!    not emitted through this seam.
//! 3. **Outlook threaded-reply custom headers**: `SendEmailPayload.reply_to` maps to v2
//!    `reply_to_provider_id`. Per Unipile v2 docs, Outlook rejects custom headers other than
//!    `Reply-To` when replying via `reply_to_provider_id`, which can prevent
//!    `X-Comet-Correlation-Id` reconciliation on Outlook threaded replies.
//! 4. **IMAP Sent folder role requirement**: `v2_list_sent_emails` requires a folder with
//!    Special-Use `role == "SENT"`. IMAP servers that do not expose RFC 6154 `\Sent` fail closed
//!    (`v2/sent_folder_not_found`) rather than scanning non-Sent or all-folder endpoints.
//! 5. **LinkedIn Recruiter `start_chat`**: Unipile v2 requires `specifics.linkedin.recruiter.signature`
//!    in addition to `subject`. Because `StartChatPayload` carries no sender signature, Recruiter
//!    `start_chat` fails closed (`v2/linkedin_recruiter_signature_required`).
//! 6. **LinkedIn Sales Navigator profile IDs**: `v2_resolve_linkedin_user` resolves the Classic
//!    profile `id` (`ACo...`) into `RemoteUserProfile.provider_id`. Per Unipile v2 docs, Sales
//!    Navigator sends may require the full `ACw...` `sales_profile_id` token when available.
//! 7. **LinkedIn Classic InMail subject**: `specifics.linkedin.classic` forbids additional
//!    properties and has no `subject` key; per the v1->v2 migration guide, `subject` is sent in
//!    top-level `name` when `inmail == true` and should be verified on an authorized account.
//! 8. **EmailSent IDs**: Unipile v2 `EmailSent` returns `id` (which may be empty `""` when the
//!    provider did not retain a sent copy) and optional RFC 822 `message_id`; v1 `tracking_id` and
//!    `provider_immutable_id` are not returned by v2.

use super::*;
use reqwest::header::CACHE_CONTROL;
use sha2::Digest;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Mutex, OnceLock};

const V2_PRODUCTION_HOST: &str = "api.unipile.com";
const V2_CORRELATION_HEADER: &str = "X-Comet-Correlation-Id";
const V2_DEFAULT_THROTTLE_BACKOFF_SECS: i64 = 60;
const V2_MAX_PAGINATION_PAGES: usize = 10;
const V2_MAX_CHAT_ACCOUNT_CACHE: usize = 4_096;
const V2_MAX_CUSTOM_HEADERS: usize = 32;

const LINKEDIN_CLASSIC_PRIMARY_INBOX: &str = "CLASSIC_PRIMARY";
const LINKEDIN_SALES_NAV_PRIMARY_INBOX: &str = "SALES_NAVIGATOR_PRIMARY";
const LINKEDIN_PRIMARY_OUTBOUND_INBOXES: [&str; 2] = [
    LINKEDIN_CLASSIC_PRIMARY_INBOX,
    LINKEDIN_SALES_NAV_PRIMARY_INBOX,
];

/// Email headers that Unipile v2 `custom_headers` could otherwise override to redirect recipients,
/// spoof envelope metadata, or tamper with message threading.
const V2_PROTECTED_EMAIL_HEADERS: [&str; 23] = [
    "to",
    "cc",
    "bcc",
    "from",
    "sender",
    "reply-to",
    "return-path",
    "subject",
    "date",
    "message-id",
    "resent-to",
    "resent-cc",
    "resent-bcc",
    "resent-from",
    "resent-sender",
    "resent-reply-to",
    "resent-date",
    "resent-message-id",
    "in-reply-to",
    "references",
    "delivered-to",
    "envelope-to",
    "x-original-to",
];

// ---------------------------------------------------------------------------
// Scoped bounded in-memory chat_id -> account_id cache for v2_list_chat_messages
// ---------------------------------------------------------------------------

#[derive(Default)]
struct ScopedChatAccountCache {
    map: HashMap<([u8; 32], String), String>,
    order: VecDeque<([u8; 32], String)>,
}

impl ScopedChatAccountCache {
    fn insert(&mut self, scope: [u8; 32], chat_id: &str, account_id: &str) {
        let key = (scope, chat_id.to_owned());
        if let Some(existing) = self.map.get_mut(&key) {
            existing.clear();
            existing.push_str(account_id);
            return;
        }
        while self.map.len() >= V2_MAX_CHAT_ACCOUNT_CACHE {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            } else {
                break;
            }
        }
        self.order.push_back(key.clone());
        self.map.insert(key, account_id.to_owned());
    }

    fn get(&self, scope: [u8; 32], chat_id: &str) -> Option<String> {
        self.map.get(&(scope, chat_id.to_owned())).cloned()
    }
}

fn chat_account_cache() -> &'static Mutex<ScopedChatAccountCache> {
    static CACHE: OnceLock<Mutex<ScopedChatAccountCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(ScopedChatAccountCache::default()))
}

// ---------------------------------------------------------------------------
// V2 wire request / response types
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct V2ErrorBody {
    #[serde(rename = "type")]
    error_type: Option<String>,
    title: Option<String>,
    detail: Option<String>,
    req_id: Option<String>,
    message: Option<String>,
}

#[derive(Serialize)]
struct V2EmailAttendeeReq<'a> {
    email: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    display_name: Option<&'a str>,
}

#[derive(Serialize)]
struct V2EmailHeaderReq<'a> {
    name: &'a str,
    value: &'a str,
}

#[derive(Serialize)]
struct V2SendEmailBody<'a> {
    to: [V2EmailAttendeeReq<'a>; 1],
    subject: &'a str,
    plain_text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    from: Option<V2EmailAttendeeReq<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_to_provider_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    custom_headers: Vec<V2EmailHeaderReq<'a>>,
}

#[derive(Debug, Deserialize)]
struct V2EmailSentResp {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    message_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct V2FolderItem {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    role: Option<String>,
}

#[derive(Debug, Deserialize)]
struct V2FolderListResp {
    #[serde(default)]
    data: Vec<V2FolderItem>,
    #[serde(default)]
    next_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct V2EmailAttendeeResp {
    #[serde(default)]
    email: Option<String>,
}

#[derive(Debug, Deserialize)]
struct V2EmailHeaderResp {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    value: Option<String>,
}

#[derive(Debug, Deserialize)]
struct V2EmailItemResp {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    message_id: Option<String>,
    #[serde(default)]
    to: Vec<V2EmailAttendeeResp>,
    #[serde(default)]
    headers: Vec<V2EmailHeaderResp>,
}

#[derive(Debug, Deserialize)]
struct V2EmailListResp {
    #[serde(default)]
    data: Vec<V2EmailItemResp>,
}

#[derive(Debug, Deserialize)]
struct V2UserProfileResp {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    public_identifier: Option<String>,
    #[serde(default)]
    sales_profile_id: Option<String>,
    #[serde(default)]
    specifics: Value,
}

#[derive(Debug, Deserialize)]
struct V2InmailCreditsBody {
    #[serde(default)]
    classic: Option<u64>,
    #[serde(default)]
    sales_navigator: Option<u64>,
    #[serde(default)]
    recruiter: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct V2InmailCreditsResp {
    credits: V2InmailCreditsBody,
}

#[derive(Serialize)]
struct V2StartChatBody<'a> {
    users_ids: &'a str,
    text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    specifics: Option<V2StartChatSpecifics<'a>>,
}

#[derive(Serialize)]
struct V2StartChatSpecifics<'a> {
    linkedin: V2LinkedinStartChatSpecifics<'a>,
}

#[derive(Serialize)]
struct V2LinkedinStartChatSpecifics<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    classic: Option<V2LinkedinClassicStartChat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sales_navigator: Option<V2LinkedinSalesNavigatorStartChat<'a>>,
}

#[derive(Serialize)]
struct V2LinkedinClassicStartChat {
    inmail: bool,
}

#[derive(Serialize)]
struct V2LinkedinSalesNavigatorStartChat<'a> {
    subject: &'a str,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum V2MessageIdValue {
    Single(String),
    Multiple(Vec<String>),
}

impl V2MessageIdValue {
    fn into_first_non_empty(self) -> Option<String> {
        match self {
            Self::Single(s) => non_empty_trimmed(Some(s)),
            Self::Multiple(items) => items
                .into_iter()
                .find_map(|item| non_empty_trimmed(Some(item))),
        }
    }
}

#[derive(Debug, Deserialize)]
struct V2ChatStartedResp {
    #[serde(default)]
    chat_id: Option<String>,
    #[serde(default)]
    message_id: Option<V2MessageIdValue>,
}

#[derive(Serialize)]
struct V2SendMessageBody<'a> {
    text: &'a str,
}

#[derive(Debug, Deserialize)]
struct V2MessageSentResp {
    #[serde(default)]
    message_id: Option<V2MessageIdValue>,
}

#[derive(Debug, Deserialize)]
struct V2InboxItem {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    disabled: bool,
}

#[derive(Debug, Deserialize)]
struct V2InboxListResp {
    #[serde(default)]
    data: Vec<V2InboxItem>,
    #[serde(default)]
    next_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct V2ChatUserResp {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    public_identifier: Option<String>,
}

#[derive(Debug, Deserialize)]
struct V2ChatItemResp {
    #[serde(default)]
    id: Option<String>,
    #[serde(rename = "type", default)]
    chat_type: Option<String>,
    #[serde(default)]
    inbox_id: Option<String>,
    #[serde(default)]
    is_1to1: Option<bool>,
    #[serde(default)]
    is_group: Option<bool>,
    #[serde(default)]
    is_channel: Option<bool>,
    #[serde(default)]
    read_only: Option<bool>,
    #[serde(default)]
    disabled: Option<bool>,
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default)]
    user: Option<V2ChatUserResp>,
    #[serde(default)]
    attendees: Vec<V2ChatUserResp>,
}

#[derive(Debug, Deserialize)]
struct V2ChatListResp {
    #[serde(default)]
    data: Vec<V2ChatItemResp>,
}

#[derive(Debug, Deserialize)]
struct V2ChatMessageResp {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    is_sender: Option<bool>,
    #[serde(default)]
    is_deleted: Option<bool>,
    #[serde(default)]
    is_event: Option<bool>,
    #[serde(default)]
    timestamp: Option<String>,
}

#[derive(Debug, Deserialize)]
struct V2ChatMessageListResp {
    #[serde(default)]
    data: Vec<V2ChatMessageResp>,
}

// ---------------------------------------------------------------------------
// UnipileClient v2 outbound & reconciliation implementation
// ---------------------------------------------------------------------------

impl UnipileClient {
    pub(super) async fn v2_send_email(
        &self,
        payload: &SendEmailPayload,
    ) -> Result<EmailSentResponse, ProviderCallError> {
        let account_id = validate_v2_account_id(&payload.account_id)?;
        let to_email = validate_v2_email_address(&payload.to_email, "to_email")?;
        let to_name = validate_optional_single_line(payload.to_name.as_deref(), "to_name", 200)?;
        let subject = validate_required_single_line(&payload.subject, "subject", 300)?;
        if payload.body.trim().is_empty() || payload.body.contains('\0') {
            return Err(v2_bad_request(
                "v2/invalid_body",
                "Email body must be non-empty and must not contain NUL bytes",
            )
            .into());
        }
        let reply_to_provider_id =
            validate_optional_single_line(payload.reply_to.as_deref(), "reply_to", 512)?;
        let from = match payload
            .from_alias
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(alias) => Some(V2EmailAttendeeReq {
                email: validate_v2_email_address(alias, "from_alias")?,
                display_name: None,
            }),
            None => None,
        };
        let custom_headers = validate_v2_custom_headers(&payload.custom_headers)?;

        let url = self.v2_endpoint(&format!(
            "/v2/{}/emails/send",
            v2_encode_path_segment(account_id)
        ))?;

        let body = V2SendEmailBody {
            to: [V2EmailAttendeeReq {
                email: to_email,
                display_name: to_name,
            }],
            subject,
            plain_text: &payload.body,
            from,
            reply_to_provider_id,
            custom_headers,
        };

        let resp = self
            .http
            .post(url)
            .json(&body)
            .send()
            .await
            .map_err(|e| classify_transport_error(e, HttpOpKind::Write))?;
        let (status, req_id, parsed): (u16, Option<String>, V2EmailSentResp) =
            parse_v2_json_response(resp, HttpOpKind::Write).await?;

        let provider_id = non_empty_trimmed(parsed.id);
        let message_id = non_empty_trimmed(parsed.message_id);
        if provider_id.is_none() && message_id.is_none() {
            return Err(ProviderCallError::Uncertain {
                http_status: Some(status),
                code: "provider/missing_outbound_id".into(),
                detail: "Unipile v2 EmailSent 2xx response contained empty id and no message_id; reconcile before retrying.".into(),
                req_id,
            });
        }

        Ok(EmailSentResponse {
            tracking_id: None,
            provider_id: provider_id.clone(),
            provider_immutable_id: None,
            message_id,
            id: provider_id,
        })
    }

    pub(super) async fn v2_list_sent_emails(
        &self,
        provider_account_id: &str,
        limit: u32,
    ) -> Result<Vec<RemoteEmailItem>, ProviderCallError> {
        let account_id = validate_v2_account_id(provider_account_id)?;
        let sent_folder_id = self.v2_find_sent_folder_id(account_id).await?;
        let limit_str = limit.clamp(1, 100).to_string();

        let url = self.v2_endpoint(&format!(
            "/v2/{}/folders/{}/emails",
            v2_encode_path_segment(account_id),
            v2_encode_path_segment(&sent_folder_id),
        ))?;

        let resp = self
            .http
            .get(url)
            .header(CACHE_CONTROL, HeaderValue::from_static("no-cache"))
            .query(&[("limit", limit_str.as_str()), ("meta_only", "true")])
            .send()
            .await
            .map_err(|e| classify_transport_error(e, HttpOpKind::Read))?;
        let (_, _, list): (u16, Option<String>, V2EmailListResp) =
            parse_v2_json_response(resp, HttpOpKind::Read).await?;

        let mut items = Vec::new();
        for email in list.data {
            let correlation_headers: Vec<RemoteEmailHeader> = email
                .headers
                .into_iter()
                .filter_map(|h| {
                    let name = non_empty_trimmed(h.name)?;
                    if !name.eq_ignore_ascii_case(V2_CORRELATION_HEADER) {
                        return None;
                    }
                    let value = non_empty_trimmed(h.value)?;
                    Some(RemoteEmailHeader { name, value })
                })
                .collect();
            // Do not expose unrelated personal/work Sent emails that lack Comet's correlation header.
            if correlation_headers.is_empty() {
                continue;
            }
            let resolved_id =
                non_empty_trimmed(email.id).or_else(|| non_empty_trimmed(email.message_id));
            let to: Vec<RemoteEmailRecipient> = email
                .to
                .into_iter()
                .filter_map(|r| {
                    let addr = non_empty_trimmed(r.email)?;
                    Some(RemoteEmailRecipient {
                        identifier: None,
                        email: Some(addr),
                    })
                })
                .collect();
            items.push(RemoteEmailItem {
                id: resolved_id.clone(),
                provider_id: resolved_id,
                provider_immutable_id: None,
                tracking_id: None,
                to_attendees: Vec::new(),
                to,
                headers: correlation_headers,
            });
        }
        Ok(items)
    }

    pub(super) async fn v2_resolve_linkedin_user(
        &self,
        provider_account_id: &str,
        identifier: &str,
    ) -> Result<RemoteUserProfile, ProviderCallError> {
        let account_id = validate_v2_account_id(provider_account_id)?;
        let user_id = validate_v2_linkedin_identifier(identifier)?;

        let url = self.v2_endpoint(&format!(
            "/v2/{}/users/{}",
            v2_encode_path_segment(account_id),
            v2_encode_path_segment(user_id),
        ))?;

        let resp = self
            .http
            .get(url)
            .query(&[("variant", "linkedin_classic")])
            .send()
            .await
            .map_err(|e| classify_transport_error(e, HttpOpKind::Read))?;
        let (_, req_id, profile): (u16, Option<String>, V2UserProfileResp) =
            parse_v2_json_response(resp, HttpOpKind::Read).await?;

        let Some(provider_id) = non_empty_trimmed(profile.id) else {
            return Err(ProviderCallError::Permanent {
                http_status: 404,
                code: "recipient_provider_id_missing".into(),
                detail: "Unipile v2 user profile lookup returned an empty id".into(),
                req_id,
            });
        };

        let sales_profile_id = non_empty_trimmed(profile.sales_profile_id)
            .or_else(|| {
                non_empty_trimmed(
                    profile.specifics["sales_profile_id"]
                        .as_str()
                        .map(str::to_owned),
                )
            })
            .or_else(|| {
                non_empty_trimmed(
                    profile.specifics["linkedin"]["sales_profile_id"]
                        .as_str()
                        .map(str::to_owned),
                )
            });

        Ok(RemoteUserProfile {
            provider_id,
            public_identifier: non_empty_trimmed(profile.public_identifier),
            sales_profile_id,
        })
    }

    pub(super) async fn v2_linkedin_inmail_credits(
        &self,
        provider_account_id: &str,
    ) -> Result<LinkedinInmailCredits, ProviderCallError> {
        let account_id = validate_v2_account_id(provider_account_id)?;
        let url = self.v2_endpoint(&format!(
            "/v2/{}/linkedin/inmail-credits",
            v2_encode_path_segment(account_id),
        ))?;
        let resp = self
            .http
            .get(url)
            .header(CACHE_CONTROL, HeaderValue::from_static("no-cache"))
            .send()
            .await
            .map_err(|e| classify_transport_error(e, HttpOpKind::Read))?;
        let (_, _, parsed): (u16, Option<String>, V2InmailCreditsResp) =
            parse_v2_json_response(resp, HttpOpKind::Read).await?;
        Ok(LinkedinInmailCredits {
            classic: parsed.credits.classic,
            sales_navigator: parsed.credits.sales_navigator,
            recruiter: parsed.credits.recruiter,
        })
    }

    pub(super) async fn v2_get_chat(
        &self,
        provider_account_id: &str,
        chat_id: &str,
    ) -> Result<RemoteChatDetail, ProviderCallError> {
        let account_id = validate_v2_account_id(provider_account_id)?;
        let chat_id = validate_v2_chat_id(chat_id)?;
        let url = self.v2_endpoint(&format!(
            "/v2/{}/chats/{}",
            v2_encode_path_segment(account_id),
            v2_encode_path_segment(chat_id),
        ))?;
        let resp = self
            .http
            .get(url)
            .header(CACHE_CONTROL, HeaderValue::from_static("no-cache"))
            .send()
            .await
            .map_err(|e| classify_transport_error(e, HttpOpKind::Read))?;
        let (_, req_id, chat): (u16, Option<String>, V2ChatItemResp) =
            parse_v2_json_response(resp, HttpOpKind::Read).await?;

        let returned_id = non_empty_trimmed(chat.id.clone());
        if let Some(ref rid) = returned_id
            && rid != chat_id
        {
            return Err(ProviderCallError::Permanent {
                http_status: 422,
                code: "v2/chat_id_mismatch".into(),
                detail: "Unipile v2 GET chat returned a different chat id than requested".into(),
                req_id,
            });
        }

        let distinct_attendees: Vec<&V2ChatUserResp> = chat
            .attendees
            .iter()
            .filter(|a| {
                a.id.as_deref().is_some_and(|s| !s.trim().is_empty())
                    || a.public_identifier
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty())
            })
            .collect();
        let is_1to1 = is_v2_1to1_chat(&chat) && distinct_attendees.len() <= 1;
        let read_only = chat.read_only == Some(true) || chat.disabled == Some(true);
        let single_attendee = if distinct_attendees.len() == 1 {
            distinct_attendees.first().copied()
        } else {
            None
        };
        let attendee_provider_id = non_empty_trimmed(chat.user_id)
            .or_else(|| {
                chat.user
                    .as_ref()
                    .and_then(|u| non_empty_trimmed(u.id.clone()))
            })
            .or_else(|| single_attendee.and_then(|u| non_empty_trimmed(u.id.clone())));
        let attendee_public_identifier = chat
            .user
            .as_ref()
            .and_then(|u| non_empty_trimmed(u.public_identifier.clone()))
            .or_else(|| {
                single_attendee.and_then(|u| non_empty_trimmed(u.public_identifier.clone()))
            });
        let resolved_id = returned_id.unwrap_or_else(|| chat_id.to_owned());
        self.remember_v2_chat_account(&resolved_id, account_id);

        Ok(RemoteChatDetail {
            id: resolved_id,
            is_1to1,
            read_only,
            attendee_provider_id,
            attendee_public_identifier,
            inbox_id: non_empty_trimmed(chat.inbox_id),
        })
    }

    pub(super) async fn v2_start_chat(
        &self,
        payload: &StartChatPayload,
    ) -> Result<ChatStartedResponse, ProviderCallError> {
        let account_id = validate_v2_account_id(&payload.account_id)?;
        let recipient_id = validate_v2_linkedin_recipient_id(&payload.attendee_provider_id)?;
        if payload.text.trim().is_empty() || payload.text.contains('\0') {
            return Err(v2_bad_request(
                "v2/invalid_text",
                "LinkedIn message text must be non-empty and must not contain NUL bytes",
            )
            .into());
        }

        let api_flavor = payload
            .linkedin_api
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);

        let (inbox_id, name, specifics) = match api_flavor.as_deref() {
            None | Some("classic") => {
                if payload.inmail {
                    let inmail_subject =
                        validate_optional_single_line(payload.subject.as_deref(), "subject", 200)?;
                    (
                        LINKEDIN_CLASSIC_PRIMARY_INBOX,
                        inmail_subject,
                        Some(V2StartChatSpecifics {
                            linkedin: V2LinkedinStartChatSpecifics {
                                classic: Some(V2LinkedinClassicStartChat { inmail: true }),
                                sales_navigator: None,
                            },
                        }),
                    )
                } else {
                    (LINKEDIN_CLASSIC_PRIMARY_INBOX, None, None)
                }
            }
            Some("sales_navigator") => {
                let subject = match payload.subject.as_deref() {
                    Some(raw) if !raw.trim().is_empty() => {
                        validate_required_single_line(raw, "subject", 200)?
                    }
                    _ => {
                        return Err(v2_bad_request(
                            "v2/missing_sales_navigator_subject",
                            "Unipile v2 LinkedIn Sales Navigator start-chat requires specifics.linkedin.sales_navigator.subject",
                        )
                        .into());
                    }
                };
                (
                    LINKEDIN_SALES_NAV_PRIMARY_INBOX,
                    None,
                    Some(V2StartChatSpecifics {
                        linkedin: V2LinkedinStartChatSpecifics {
                            classic: None,
                            sales_navigator: Some(V2LinkedinSalesNavigatorStartChat { subject }),
                        },
                    }),
                )
            }
            Some("recruiter") => {
                return Err(v2_bad_request(
                    "v2/linkedin_recruiter_signature_required",
                    "Unipile v2 LinkedIn Recruiter start-chat requires specifics.linkedin.recruiter.signature, which StartChatPayload does not carry",
                )
                .into());
            }
            Some(_) => {
                return Err(v2_bad_request(
                    "v2/unsupported_linkedin_api",
                    "Unsupported linkedin_api flavor for Unipile v2 start-chat (expected classic or sales_navigator)",
                )
                .into());
            }
        };

        let url = self.v2_endpoint(&format!(
            "/v2/{}/inboxes/{}/chats/send",
            v2_encode_path_segment(account_id),
            v2_encode_path_segment(inbox_id),
        ))?;

        let body = V2StartChatBody {
            users_ids: recipient_id,
            text: &payload.text,
            name,
            specifics,
        };

        let resp = self
            .http
            .post(url)
            .json(&body)
            .send()
            .await
            .map_err(|e| classify_transport_error(e, HttpOpKind::Write))?;
        let (status, req_id, parsed): (u16, Option<String>, V2ChatStartedResp) =
            parse_v2_json_response(resp, HttpOpKind::Write).await?;

        let chat_id = non_empty_trimmed(parsed.chat_id);
        let message_id = parsed
            .message_id
            .and_then(V2MessageIdValue::into_first_non_empty);
        if chat_id.is_none() && message_id.is_none() {
            return Err(ProviderCallError::Uncertain {
                http_status: Some(status),
                code: "provider/missing_outbound_id".into(),
                detail: "Unipile v2 ChatStarted 2xx response omitted chat_id and message_id; reconcile before retrying.".into(),
                req_id,
            });
        }

        if let Some(cid) = chat_id.as_deref() {
            self.remember_v2_chat_account(cid, account_id);
        }

        Ok(ChatStartedResponse {
            chat_id,
            message_id,
        })
    }

    pub(super) async fn v2_send_chat_message(
        &self,
        chat_id: &str,
        provider_account_id: &str,
        text: &str,
    ) -> Result<MessageSentResponse, ProviderCallError> {
        let account_id = validate_v2_account_id(provider_account_id)?;
        let chat_id = validate_v2_chat_id(chat_id)?;
        if text.trim().is_empty() || text.contains('\0') {
            return Err(v2_bad_request(
                "v2/invalid_text",
                "LinkedIn message text must be non-empty and must not contain NUL bytes",
            )
            .into());
        }

        let url = self.v2_endpoint(&format!(
            "/v2/{}/chats/{}/messages/send",
            v2_encode_path_segment(account_id),
            v2_encode_path_segment(chat_id),
        ))?;

        // Remember chat_id -> account_id BEFORE sending so same-process reconciliation can still
        // inspect outbound messages if the POST times out or returns an ambiguous 5xx.
        self.remember_v2_chat_account(chat_id, account_id);

        let resp = self
            .http
            .post(url)
            .json(&V2SendMessageBody { text })
            .send()
            .await
            .map_err(|e| classify_transport_error(e, HttpOpKind::Write))?;
        let (status, req_id, parsed): (u16, Option<String>, V2MessageSentResp) =
            parse_v2_json_response(resp, HttpOpKind::Write).await?;

        let Some(message_id) = parsed
            .message_id
            .and_then(V2MessageIdValue::into_first_non_empty)
        else {
            return Err(ProviderCallError::Uncertain {
                http_status: Some(status),
                code: "provider/missing_outbound_id".into(),
                detail: "Unipile v2 MessageSent 2xx response omitted message_id; reconcile before retrying.".into(),
                req_id,
            });
        };

        Ok(MessageSentResponse {
            message_id: Some(message_id),
        })
    }

    pub(super) async fn v2_list_chats(
        &self,
        provider_account_id: &str,
        limit: u32,
    ) -> Result<Vec<RemoteChatItem>, ProviderCallError> {
        let account_id = validate_v2_account_id(provider_account_id)?;
        let clamped_limit = limit.clamp(1, 100);
        let inboxes = self.v2_find_primary_outbound_inboxes(account_id).await?;
        if inboxes.is_empty() {
            return Ok(Vec::new());
        }

        let mut results = Vec::new();
        let mut seen_chat_ids = HashSet::new();
        let total_inboxes = inboxes.len();

        for (idx, inbox_id) in inboxes.into_iter().enumerate() {
            let remaining = (clamped_limit as usize).saturating_sub(results.len());
            if remaining == 0 {
                break;
            }
            let remaining_inboxes = total_inboxes - idx;
            let inbox_quota = remaining.div_ceil(remaining_inboxes).clamp(1, 100);
            let limit_str = inbox_quota.to_string();

            let url = self.v2_endpoint(&format!(
                "/v2/{}/inboxes/{}/chats",
                v2_encode_path_segment(account_id),
                v2_encode_path_segment(&inbox_id),
            ))?;
            // Do not pass `type`, `is_archived`, or `is_unread` query parameters: LinkedIn rejects
            // them per official v2 docs; filter non-1:1 chats client-side below.
            let resp = self
                .http
                .get(url)
                .header(CACHE_CONTROL, HeaderValue::from_static("no-cache"))
                .query(&[("limit", limit_str.as_str())])
                .send()
                .await
                .map_err(|e| classify_transport_error(e, HttpOpKind::Read))?;
            let (_, _, list): (u16, Option<String>, V2ChatListResp) =
                parse_v2_json_response(resp, HttpOpKind::Read).await?;

            let mut added_from_inbox = 0usize;
            for chat in list.data {
                if added_from_inbox >= inbox_quota || results.len() >= clamped_limit as usize {
                    break;
                }
                if !is_v2_1to1_chat(&chat) {
                    continue;
                }
                let Some(chat_id) = non_empty_trimmed(chat.id) else {
                    continue;
                };
                if !seen_chat_ids.insert(chat_id.clone()) {
                    continue;
                }
                let attendee_id = non_empty_trimmed(chat.user_id)
                    .or_else(|| chat.user.and_then(|u| non_empty_trimmed(u.id)));
                self.remember_v2_chat_account(&chat_id, account_id);
                let attendees = attendee_id
                    .as_ref()
                    .map(|pid| {
                        vec![RemoteChatAttendee {
                            provider_id: Some(pid.clone()),
                        }]
                    })
                    .unwrap_or_default();
                results.push(RemoteChatItem {
                    id: chat_id,
                    attendee_provider_id: attendee_id,
                    attendees,
                });
                added_from_inbox += 1;
            }
        }
        Ok(results)
    }

    pub(super) async fn v2_list_chat_messages(
        &self,
        chat_id: &str,
        limit: u32,
    ) -> Result<Vec<RemoteChatMessage>, ProviderCallError> {
        let chat_id = validate_v2_chat_id(chat_id)?;
        let Some(account_id) = self.lookup_v2_chat_account(chat_id) else {
            return Err(v2_bad_request(
                "v2/missing_account_id_for_chat_messages",
                "Unipile v2 GET /v2/{account_id}/chats/{chat_id}/messages requires account_id in the path; call v2_list_chats first or use v2_list_chat_messages_for_account",
            )
            .into());
        };
        self.v2_list_chat_messages_for_account(&account_id, chat_id, limit)
            .await
    }

    pub(super) async fn v2_list_chat_messages_for_account(
        &self,
        provider_account_id: &str,
        chat_id: &str,
        limit: u32,
    ) -> Result<Vec<RemoteChatMessage>, ProviderCallError> {
        let account_id = validate_v2_account_id(provider_account_id)?;
        let chat_id = validate_v2_chat_id(chat_id)?;
        let limit_str = limit.clamp(1, 100).to_string();

        let url = self.v2_endpoint(&format!(
            "/v2/{}/chats/{}/messages",
            v2_encode_path_segment(account_id),
            v2_encode_path_segment(chat_id),
        ))?;

        let resp = self
            .http
            .get(url)
            .header(CACHE_CONTROL, HeaderValue::from_static("no-cache"))
            .query(&[("limit", limit_str.as_str())])
            .send()
            .await
            .map_err(|e| classify_transport_error(e, HttpOpKind::Read))?;
        let (_, _, list): (u16, Option<String>, V2ChatMessageListResp) =
            parse_v2_json_response(resp, HttpOpKind::Read).await?;

        let mut messages = Vec::new();
        for msg in list.data {
            // Only return outbound messages sent by the connected account; never expose inbound
            // recipient replies, deleted entries, or system events during outbound reconciliation.
            if msg.is_sender != Some(true)
                || msg.is_deleted == Some(true)
                || msg.is_event == Some(true)
            {
                continue;
            }
            let Some(id) = non_empty_trimmed(msg.id) else {
                continue;
            };
            let timestamp = msg
                .timestamp
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
                .map(|dt| dt.with_timezone(&Utc));
            messages.push(RemoteChatMessage {
                id,
                text: msg.text,
                is_sender: Value::Bool(true),
                timestamp,
            });
        }
        Ok(messages)
    }

    // -----------------------------------------------------------------------
    // Internal v2 helpers
    // -----------------------------------------------------------------------

    fn v2_endpoint(&self, path: &str) -> Result<String, V2BadRequest> {
        if !path.starts_with("/v2/") {
            return Err(v2_bad_request(
                "v2/invalid_endpoint_path",
                "Unipile v2 endpoint path must start with /v2/",
            ));
        }
        let base = self.config().dsn_base();
        let url = Url::parse(&base)
            .map_err(|_| v2_bad_request("v2/invalid_base_url", "Invalid Unipile v2 base URL"))?;
        if !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || !matches!(url.path(), "" | "/")
        {
            return Err(v2_bad_request(
                "v2/invalid_base_url",
                "Unipile v2 base URL must be a bare origin without credentials, path, query or fragment",
            ));
        }
        match self.config().policy() {
            DsnPolicy::ProductionHttpsOnly => {
                let host_ok = url
                    .host_str()
                    .is_some_and(|h| h.eq_ignore_ascii_case(V2_PRODUCTION_HOST));
                let port_ok = url.port_or_known_default() == Some(443);
                if url.scheme() != "https" || !host_ok || !port_ok {
                    return Err(v2_bad_request(
                        "v2/invalid_base_url",
                        "Production Unipile v2 live traffic requires exact https://api.unipile.com origin only",
                    ));
                }
            }
            DsnPolicy::LoopbackHttpOnly => {
                if url.scheme() != "http" || !is_v2_loopback_host(&url) {
                    return Err(v2_bad_request(
                        "v2/invalid_base_url",
                        "Loopback test policy permits http:// loopback mocks only",
                    ));
                }
            }
        }
        Ok(format!("{base}{path}"))
    }

    fn v2_cache_scope(&self) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(self.config().dsn_base().as_bytes());
        hasher.update(b"\0");
        hasher.update(self.config.api_key.as_bytes());
        hasher.finalize().into()
    }

    fn remember_v2_chat_account(&self, chat_id: &str, account_id: &str) {
        let scope = self.v2_cache_scope();
        if let Ok(mut guard) = chat_account_cache().lock() {
            guard.insert(scope, chat_id, account_id);
        }
    }

    fn lookup_v2_chat_account(&self, chat_id: &str) -> Option<String> {
        let scope = self.v2_cache_scope();
        chat_account_cache()
            .lock()
            .ok()
            .and_then(|guard| guard.get(scope, chat_id))
    }

    async fn v2_find_sent_folder_id(&self, account_id: &str) -> Result<String, ProviderCallError> {
        let url = self.v2_endpoint(&format!(
            "/v2/{}/folders",
            v2_encode_path_segment(account_id)
        ))?;
        let mut cursor: Option<String> = None;
        let mut seen_cursors = HashSet::new();

        for _ in 0..V2_MAX_PAGINATION_PAGES {
            let mut req = self.http.get(&url).query(&[("limit", "100")]);
            if let Some(c) = cursor.as_deref() {
                req = req.query(&[("cursor", c)]);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| classify_transport_error(e, HttpOpKind::Read))?;
            let (_, _, page): (u16, Option<String>, V2FolderListResp) =
                parse_v2_json_response(resp, HttpOpKind::Read).await?;

            for folder in page.data {
                let is_sent = folder
                    .role
                    .as_deref()
                    .is_some_and(|r| r.trim().eq_ignore_ascii_case("SENT"));
                if is_sent && let Some(id) = validate_v2_folder_id(folder.id.as_deref()) {
                    return Ok(id);
                }
            }

            let Some(next) = non_empty_trimmed(page.next_cursor) else {
                break;
            };
            if !seen_cursors.insert(next.clone()) {
                break;
            }
            cursor = Some(next);
        }

        Err(ProviderCallError::Permanent {
            http_status: 404,
            code: "v2/sent_folder_not_found".into(),
            detail: "No SENT-role folder was returned by GET /v2/{account_id}/folders; refusing to scan unrelated mailbox folders.".into(),
            req_id: None,
        })
    }

    async fn v2_find_primary_outbound_inboxes(
        &self,
        account_id: &str,
    ) -> Result<Vec<String>, ProviderCallError> {
        let url = self.v2_endpoint(&format!(
            "/v2/{}/inboxes",
            v2_encode_path_segment(account_id)
        ))?;
        let mut discovered: HashMap<String, String> = HashMap::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors = HashSet::new();

        for _ in 0..V2_MAX_PAGINATION_PAGES {
            let mut req = self.http.get(&url);
            if let Some(c) = cursor.as_deref() {
                req = req.query(&[("cursor", c)]);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| classify_transport_error(e, HttpOpKind::Read))?;
            let (_, _, page): (u16, Option<String>, V2InboxListResp) =
                parse_v2_json_response(resp, HttpOpKind::Read).await?;

            for inbox in page.data {
                if inbox.disabled {
                    continue;
                }
                let Some(id) = non_empty_trimmed(inbox.id) else {
                    continue;
                };
                if id == "." || id == ".." || id.len() > 128 || has_control_chars(&id) {
                    continue;
                }
                let upper = id.to_ascii_uppercase();
                if LINKEDIN_PRIMARY_OUTBOUND_INBOXES.contains(&upper.as_str()) {
                    discovered.entry(upper).or_insert(id);
                }
            }

            let Some(next) = non_empty_trimmed(page.next_cursor) else {
                break;
            };
            if !seen_cursors.insert(next.clone()) {
                break;
            }
            cursor = Some(next);
        }

        let mut ordered = Vec::new();
        for key in LINKEDIN_PRIMARY_OUTBOUND_INBOXES {
            if let Some(id) = discovered.remove(key) {
                ordered.push(id);
            }
        }
        Ok(ordered)
    }
}

// ---------------------------------------------------------------------------
// Validation, encoding & RFC 7807 v2 response/error classification helpers
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct V2BadRequest {
    code: &'static str,
    detail: String,
}

impl From<V2BadRequest> for ProviderCallError {
    fn from(err: V2BadRequest) -> Self {
        Self::Permanent {
            http_status: 400,
            code: err.code.to_owned(),
            detail: truncate_detail(&err.detail),
            req_id: None,
        }
    }
}

fn v2_bad_request(code: &'static str, detail: &str) -> V2BadRequest {
    V2BadRequest {
        code,
        detail: detail.to_owned(),
    }
}

fn non_empty_trimmed(value: Option<String>) -> Option<String> {
    value.and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    })
}

fn has_control_chars(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn is_v2_loopback_host(url: &Url) -> bool {
    match url.host_str() {
        Some("localhost") | Some("127.0.0.1") | Some("::1") | Some("[::1]") => true,
        Some(host) => host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback()),
        None => false,
    }
}

/// RFC 3986 path-segment percent-encoding (encodes space as `%20`, `/` as `%2F`, `+` as `%2B`,
/// etc. rather than form-urlencoded `+`).
fn v2_encode_path_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for &b in raw.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

fn validate_v2_account_id(raw: &str) -> Result<&str, V2BadRequest> {
    let trimmed = raw.trim();
    let Some(suffix) = trimmed.strip_prefix("acc_") else {
        return Err(v2_bad_request(
            "v2/invalid_account_id",
            "Unipile v2 account_id must start with acc_",
        ));
    };
    if suffix.is_empty()
        || trimmed.len() > 128
        || has_control_chars(trimmed)
        || trimmed.chars().any(char::is_whitespace)
        || trimmed.contains(['/', '\\', '?', '#'])
        || trimmed.contains("..")
    {
        return Err(v2_bad_request(
            "v2/invalid_account_id",
            "Unipile v2 account_id contains invalid characters",
        ));
    }
    Ok(trimmed)
}

fn validate_v2_folder_id(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.len() > 512
        || has_control_chars(trimmed)
    {
        return None;
    }
    Some(trimmed.to_owned())
}

fn validate_v2_chat_id(raw: &str) -> Result<&str, V2BadRequest> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.len() > 512
        || has_control_chars(trimmed)
        || trimmed.chars().any(char::is_whitespace)
    {
        return Err(v2_bad_request(
            "v2/invalid_chat_id",
            "Unipile v2 chat_id must be a non-empty identifier without whitespace or control characters",
        ));
    }
    Ok(trimmed)
}

fn validate_v2_linkedin_identifier(raw: &str) -> Result<&str, V2BadRequest> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.eq_ignore_ascii_case("me")
        || trimmed.len() > 320
        || has_control_chars(trimmed)
        || trimmed.chars().any(char::is_whitespace)
        || trimmed.contains(['/', '\\', '?', '#'])
    {
        return Err(v2_bad_request(
            "v2/invalid_recipient_identifier",
            "LinkedIn user identifier must be a non-empty recipient slug or provider ID (not 'me')",
        ));
    }
    Ok(trimmed)
}

fn validate_v2_linkedin_recipient_id(raw: &str) -> Result<&str, V2BadRequest> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.eq_ignore_ascii_case("me")
        || trimmed.len() > 320
        || has_control_chars(trimmed)
        || trimmed.chars().any(char::is_whitespace)
        || trimmed.contains(['/', '\\', '?', '#'])
    {
        return Err(v2_bad_request(
            "v2/invalid_recipient_identifier",
            "LinkedIn recipient provider ID must be a single non-empty recipient identifier (not 'me')",
        ));
    }
    Ok(trimmed)
}

fn validate_v2_email_address<'a>(raw: &'a str, label: &str) -> Result<&'a str, V2BadRequest> {
    let trimmed = raw.trim();
    let mut parts = trimmed.split('@');
    let local = parts.next().unwrap_or("");
    let domain = parts.next().unwrap_or("");
    let extra = parts.next();
    if trimmed.is_empty()
        || trimmed.len() > 320
        || extra.is_some()
        || local.is_empty()
        || domain.is_empty()
        || !domain.contains('.')
        || domain.starts_with('.')
        || domain.ends_with('.')
        || has_control_chars(trimmed)
        || trimmed.chars().any(char::is_whitespace)
        || trimmed.contains([',', ';', '<', '>', '"', '\\'])
    {
        return Err(v2_bad_request(
            "v2/invalid_email_address",
            &format!("{label} must be a single valid email address without delimiters"),
        ));
    }
    Ok(trimmed)
}

fn validate_required_single_line<'a>(
    raw: &'a str,
    label: &str,
    max_len: usize,
) -> Result<&'a str, V2BadRequest> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > max_len || has_control_chars(trimmed) {
        return Err(v2_bad_request(
            "v2/invalid_field",
            &format!("{label} must be 1..={max_len} bytes without control characters"),
        ));
    }
    Ok(trimmed)
}

fn validate_optional_single_line<'a>(
    raw: Option<&'a str>,
    label: &str,
    max_len: usize,
) -> Result<Option<&'a str>, V2BadRequest> {
    match raw {
        None => Ok(None),
        Some(s) => {
            if has_control_chars(s) {
                return Err(v2_bad_request(
                    "v2/invalid_field",
                    &format!("{label} must not contain control characters"),
                ));
            }
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            if trimmed.len() > max_len {
                return Err(v2_bad_request(
                    "v2/invalid_field",
                    &format!("{label} exceeds maximum length ({max_len} bytes)"),
                ));
            }
            Ok(Some(trimmed))
        }
    }
}

fn validate_v2_custom_headers(
    headers: &[(String, String)],
) -> Result<Vec<V2EmailHeaderReq<'_>>, V2BadRequest> {
    if headers.len() > V2_MAX_CUSTOM_HEADERS {
        return Err(v2_bad_request(
            "v2/invalid_custom_headers",
            "Too many custom email headers",
        ));
    }
    let mut out = Vec::with_capacity(headers.len());
    for (name, value) in headers {
        let name = name.trim();
        if name.is_empty()
            || name.len() > 80
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(v2_bad_request(
                "v2/invalid_custom_headers",
                "Custom email header name contains invalid characters",
            ));
        }
        let lower = name.to_ascii_lowercase();
        if V2_PROTECTED_EMAIL_HEADERS.contains(&lower.as_str()) {
            return Err(v2_bad_request(
                "v2/protected_email_header",
                &format!(
                    "Custom header '{name}' is forbidden because Unipile v2 allows custom_headers to override routing/envelope headers"
                ),
            ));
        }
        if value.len() > 500 || has_control_chars(value) {
            return Err(v2_bad_request(
                "v2/invalid_custom_headers",
                "Custom email header value exceeds limit or contains control characters",
            ));
        }
        out.push(V2EmailHeaderReq { name, value });
    }
    Ok(out)
}

fn is_v2_1to1_chat(chat: &V2ChatItemResp) -> bool {
    if chat.is_group == Some(true) || chat.is_channel == Some(true) || chat.is_1to1 == Some(false) {
        return false;
    }
    !matches!(chat.chat_type.as_deref(), Some("group" | "channel"))
}

async fn parse_v2_json_response<T: for<'de> Deserialize<'de>>(
    resp: reqwest::Response,
    op: HttpOpKind,
) -> Result<(u16, Option<String>, T), ProviderCallError> {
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
        return Err(classify_v2_http_error(resp, op).await);
    }
    let req_id = header_str(resp.headers(), "x-request-id");
    let body = resp
        .bytes()
        .await
        .map_err(|e| classify_transport_error(e, op))?;
    let parsed = serde_json::from_slice::<T>(&body).map_err(|e| match op {
        HttpOpKind::Write => ProviderCallError::Uncertain {
            http_status: Some(status.as_u16()),
            code: "provider/malformed_success_response".into(),
            detail: truncate_detail(&format!("Unipile v2 2xx response could not be parsed: {e}")),
            req_id: req_id.clone(),
        },
        HttpOpKind::Read => ProviderCallError::Transient {
            http_status: Some(status.as_u16()),
            code: "provider/malformed_read_response".into(),
            detail: truncate_detail(&format!(
                "Unipile v2 read response could not be parsed: {e}"
            )),
            req_id: req_id.clone(),
            retry_after_at: None,
        },
    })?;
    Ok((status.as_u16(), req_id, parsed))
}

async fn classify_v2_http_error(resp: reqwest::Response, op: HttpOpKind) -> ProviderCallError {
    let now = Utc::now();
    let status = resp.status();
    let code_num = status.as_u16();
    let rate_limit = parse_rate_limit_headers(resp.headers(), now);
    let header_req_id = header_str(resp.headers(), "x-request-id");
    let raw_body = resp.text().await.unwrap_or_default();
    let parsed = serde_json::from_str::<V2ErrorBody>(&raw_body).ok();
    let err_type = parsed
        .as_ref()
        .and_then(|e| e.error_type.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("http/{code_num}"));
    let req_id = parsed
        .as_ref()
        .and_then(|e| e.req_id.clone())
        .filter(|s| !s.trim().is_empty())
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
            .unwrap_or_else(|| now + ChronoDuration::seconds(V2_DEFAULT_THROTTLE_BACKOFF_SECS));
        return ProviderCallError::Throttled {
            retry_after_at,
            http_status: code_num,
            code: err_type,
            detail,
            req_id,
            rate_limit,
        };
    }

    if lowered.contains("account_restricted")
        || lowered.contains("account_locked")
        || lowered.contains("account_suspended")
    {
        return ProviderCallError::Disconnected {
            account_status: AccountStatus::Restricted,
            http_status: code_num,
            code: err_type,
            detail,
            req_id,
        };
    }

    if lowered == "provider/invalid_authorization"
        || lowered == "provider/invalid_credentials"
        || lowered == "provider/unknown_authentication_context"
        || lowered == "provider/invalid_checkpoint_code"
        || lowered == "provider/account_mismatch"
        || lowered.contains("disconnected_account")
        || lowered.contains("account_disconnected")
        || lowered.contains("expired_credentials")
        || lowered.contains("checkpoint_required")
    {
        return ProviderCallError::Disconnected {
            account_status: AccountStatus::CredentialsRequired,
            http_status: code_num,
            code: err_type,
            detail,
            req_id,
        };
    }

    if status == StatusCode::UNAUTHORIZED {
        // Unipile v2 API-key / proxy auth errors (`api/missing_authorization`,
        // `api/expired_authorization`, `api/proxy_auth_error`) are server configuration failures,
        // NOT connected-account disconnections.
        if lowered.starts_with("api/")
            || lowered.contains("api_key")
            || lowered.contains("missing_credentials")
            || lowered.contains("invalid_token")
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

    if status == StatusCode::NOT_IMPLEMENTED || lowered == "api/not_implemented" {
        return ProviderCallError::Permanent {
            http_status: code_num,
            code: err_type,
            detail,
            req_id,
        };
    }

    if status == StatusCode::SERVICE_UNAVAILABLE && lowered.starts_with("api/") {
        return ProviderCallError::Transient {
            http_status: Some(code_num),
            code: err_type,
            detail,
            req_id,
            retry_after_at: rate_limit.retry_after_at.or(rate_limit.reset_at),
        };
    }

    if status.is_server_error() {
        // On writes (POST), any 500/502/504 or `503 provider/*` is ambiguous because the
        // provider may already have sent the message before failing or timing out.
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

// ---------------------------------------------------------------------------
// Self-contained module tests (loopback Axum mocks only, zero live network)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        extract::{Path, Query, State},
        http::{HeaderMap as AxumHeaderMap, StatusCode as AxumStatusCode},
        response::{IntoResponse, Response},
        routing::{get, post},
    };
    use std::sync::Arc;
    use tokio::net::TcpListener;

    const TEST_API_KEY: &str = "fictional_unipile_v2_test_key";

    #[derive(Clone)]
    struct RecordedRequest {
        method: String,
        path: String,
        query: BTreeMap<String, String>,
        content_type: Option<String>,
        cache_control: Option<String>,
        api_key: Option<String>,
        body: Option<Value>,
    }

    #[derive(Clone)]
    enum MockReply {
        Json(AxumStatusCode, Value, Vec<(String, String)>),
        Raw(AxumStatusCode, String),
        Redirect(String),
        DelayJson(Duration, AxumStatusCode, Value),
    }

    impl MockReply {
        async fn into_response(self) -> Response {
            match self {
                Self::Json(status, val, headers) => {
                    let mut resp = (status, Json(val)).into_response();
                    for (k, v) in headers {
                        resp.headers_mut().insert(
                            axum::http::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                            axum::http::header::HeaderValue::from_str(&v).unwrap(),
                        );
                    }
                    resp
                }
                Self::Raw(status, raw) => (status, raw).into_response(),
                Self::Redirect(loc) => {
                    let mut resp = AxumStatusCode::FOUND.into_response();
                    resp.headers_mut().insert(
                        axum::http::header::LOCATION,
                        axum::http::header::HeaderValue::from_str(&loc).unwrap(),
                    );
                    resp
                }
                Self::DelayJson(delay, status, val) => {
                    tokio::time::sleep(delay).await;
                    (status, Json(val)).into_response()
                }
            }
        }
    }

    #[derive(Default)]
    struct MockV2State {
        requests: Vec<RecordedRequest>,
        send_email_replies: VecDeque<MockReply>,
        folders_replies: VecDeque<MockReply>,
        folder_emails_replies: VecDeque<MockReply>,
        all_emails_hits: usize,
        user_replies: VecDeque<MockReply>,
        inboxes_replies: VecDeque<MockReply>,
        start_chat_replies: VecDeque<MockReply>,
        send_message_replies: VecDeque<MockReply>,
        inbox_chats_replies: VecDeque<MockReply>,
        chat_messages_replies: VecDeque<MockReply>,
    }

    struct MockV2Server {
        base_url: String,
        state: Arc<Mutex<MockV2State>>,
        _handle: tokio::task::JoinHandle<()>,
    }

    impl MockV2Server {
        async fn start() -> Self {
            let state = Arc::new(Mutex::new(MockV2State::default()));
            let app = Router::new()
                .route("/v2/{account_id}/emails/send", post(h_send_email))
                .route("/v2/{account_id}/emails", get(h_all_emails))
                .route("/v2/{account_id}/folders", get(h_folders))
                .route(
                    "/v2/{account_id}/folders/{folder_id}/emails",
                    get(h_folder_emails),
                )
                .route("/v2/{account_id}/users/{user_id}", get(h_user))
                .route("/v2/{account_id}/inboxes", get(h_inboxes))
                .route(
                    "/v2/{account_id}/inboxes/{inbox_id}/chats/send",
                    post(h_start_chat),
                )
                .route(
                    "/v2/{account_id}/inboxes/{inbox_id}/chats",
                    get(h_inbox_chats),
                )
                .route(
                    "/v2/{account_id}/chats/{chat_id}/messages/send",
                    post(h_send_message),
                )
                .route(
                    "/v2/{account_id}/chats/{chat_id}/messages",
                    get(h_chat_messages),
                )
                .with_state(state.clone());

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let handle = tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            Self {
                base_url: format!("http://{addr}"),
                state,
                _handle: handle,
            }
        }

        fn client(&self) -> UnipileClient {
            self.client_with_key(TEST_API_KEY)
        }

        fn client_with_key(&self, key: &str) -> UnipileClient {
            let cfg = UnipileConfig::loopback_for_testing(&self.base_url, key, None).unwrap();
            UnipileClient::new(cfg).unwrap()
        }

        fn client_with_timeout(&self, req_timeout: Duration) -> UnipileClient {
            let cfg = UnipileConfig::loopback_for_testing(&self.base_url, TEST_API_KEY, None)
                .unwrap()
                .with_timeouts(Duration::from_secs(2), req_timeout);
            UnipileClient::new(cfg).unwrap()
        }
    }

    fn record(
        state: &Arc<Mutex<MockV2State>>,
        method: &str,
        path: String,
        headers: &AxumHeaderMap,
        query: BTreeMap<String, String>,
        body: Option<Value>,
    ) {
        let mut s = state.lock().unwrap();
        s.requests.push(RecordedRequest {
            method: method.to_owned(),
            path,
            query,
            content_type: headers
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned),
            cache_control: headers
                .get("cache-control")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned),
            api_key: headers
                .get("x-api-key")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned),
            body,
        });
    }

    async fn h_send_email(
        State(state): State<Arc<Mutex<MockV2State>>>,
        Path(account_id): Path<String>,
        headers: AxumHeaderMap,
        Json(body): Json<Value>,
    ) -> Response {
        record(
            &state,
            "POST",
            format!("/v2/{account_id}/emails/send"),
            &headers,
            BTreeMap::new(),
            Some(body),
        );
        let reply = state
            .lock()
            .unwrap()
            .send_email_replies
            .pop_front()
            .unwrap_or_else(|| {
                MockReply::Json(
                    AxumStatusCode::OK,
                    json!({
                        "object": "EmailSent",
                        "id": "v2_eml_001",
                        "message_id": "<v2-eml-001@example.invalid>"
                    }),
                    vec![],
                )
            });
        reply.into_response().await
    }

    async fn h_all_emails(
        State(state): State<Arc<Mutex<MockV2State>>>,
        Path(account_id): Path<String>,
        headers: AxumHeaderMap,
        Query(query): Query<BTreeMap<String, String>>,
    ) -> Response {
        state.lock().unwrap().all_emails_hits += 1;
        record(
            &state,
            "GET",
            format!("/v2/{account_id}/emails"),
            &headers,
            query,
            None,
        );
        (
            AxumStatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"type": "test/forbidden_all_emails_scan"})),
        )
            .into_response()
    }

    async fn h_folders(
        State(state): State<Arc<Mutex<MockV2State>>>,
        Path(account_id): Path<String>,
        headers: AxumHeaderMap,
        Query(query): Query<BTreeMap<String, String>>,
    ) -> Response {
        record(
            &state,
            "GET",
            format!("/v2/{account_id}/folders"),
            &headers,
            query,
            None,
        );
        let reply = state
            .lock()
            .unwrap()
            .folders_replies
            .pop_front()
            .unwrap_or_else(|| MockReply::Json(AxumStatusCode::OK, json!({"data": []}), vec![]));
        reply.into_response().await
    }

    async fn h_folder_emails(
        State(state): State<Arc<Mutex<MockV2State>>>,
        Path((account_id, folder_id)): Path<(String, String)>,
        headers: AxumHeaderMap,
        Query(query): Query<BTreeMap<String, String>>,
    ) -> Response {
        record(
            &state,
            "GET",
            format!("/v2/{account_id}/folders/{folder_id}/emails"),
            &headers,
            query,
            None,
        );
        let reply = state
            .lock()
            .unwrap()
            .folder_emails_replies
            .pop_front()
            .unwrap_or_else(|| MockReply::Json(AxumStatusCode::OK, json!({"data": []}), vec![]));
        reply.into_response().await
    }

    async fn h_user(
        State(state): State<Arc<Mutex<MockV2State>>>,
        Path((account_id, user_id)): Path<(String, String)>,
        headers: AxumHeaderMap,
        Query(query): Query<BTreeMap<String, String>>,
    ) -> Response {
        record(
            &state,
            "GET",
            format!("/v2/{account_id}/users/{user_id}"),
            &headers,
            query,
            None,
        );
        let reply = state
            .lock()
            .unwrap()
            .user_replies
            .pop_front()
            .unwrap_or_else(|| {
                MockReply::Json(
                    AxumStatusCode::OK,
                    json!({
                        "object": "UserProfile",
                        "id": "ACoFictionalAlex01",
                        "public_identifier": user_id,
                        "type": "individual",
                        "display_name": "Alex Fictional",
                        "provider": "linkedin",
                        "is_blocked": false,
                        "specifics": {}
                    }),
                    vec![],
                )
            });
        reply.into_response().await
    }

    async fn h_inboxes(
        State(state): State<Arc<Mutex<MockV2State>>>,
        Path(account_id): Path<String>,
        headers: AxumHeaderMap,
        Query(query): Query<BTreeMap<String, String>>,
    ) -> Response {
        record(
            &state,
            "GET",
            format!("/v2/{account_id}/inboxes"),
            &headers,
            query,
            None,
        );
        let reply = state
            .lock()
            .unwrap()
            .inboxes_replies
            .pop_front()
            .unwrap_or_else(|| {
                MockReply::Json(
                    AxumStatusCode::OK,
                    json!({
                        "data": [
                            {"object": "Inbox", "id": "CLASSIC_PRIMARY", "disabled": false}
                        ]
                    }),
                    vec![],
                )
            });
        reply.into_response().await
    }

    async fn h_start_chat(
        State(state): State<Arc<Mutex<MockV2State>>>,
        Path((account_id, inbox_id)): Path<(String, String)>,
        headers: AxumHeaderMap,
        Json(body): Json<Value>,
    ) -> Response {
        record(
            &state,
            "POST",
            format!("/v2/{account_id}/inboxes/{inbox_id}/chats/send"),
            &headers,
            BTreeMap::new(),
            Some(body),
        );
        let reply = state
            .lock()
            .unwrap()
            .start_chat_replies
            .pop_front()
            .unwrap_or_else(|| {
                MockReply::Json(
                    AxumStatusCode::OK,
                    json!({
                        "object": "ChatStarted",
                        "chat_id": "2-MjAyNjEyMjhfY2hhdA==",
                        "message_id": "li_v2_msg_001"
                    }),
                    vec![],
                )
            });
        reply.into_response().await
    }

    async fn h_inbox_chats(
        State(state): State<Arc<Mutex<MockV2State>>>,
        Path((account_id, inbox_id)): Path<(String, String)>,
        headers: AxumHeaderMap,
        Query(query): Query<BTreeMap<String, String>>,
    ) -> Response {
        record(
            &state,
            "GET",
            format!("/v2/{account_id}/inboxes/{inbox_id}/chats"),
            &headers,
            query,
            None,
        );
        let reply = state
            .lock()
            .unwrap()
            .inbox_chats_replies
            .pop_front()
            .unwrap_or_else(|| MockReply::Json(AxumStatusCode::OK, json!({"data": []}), vec![]));
        reply.into_response().await
    }

    async fn h_send_message(
        State(state): State<Arc<Mutex<MockV2State>>>,
        Path((account_id, chat_id)): Path<(String, String)>,
        headers: AxumHeaderMap,
        Json(body): Json<Value>,
    ) -> Response {
        record(
            &state,
            "POST",
            format!("/v2/{account_id}/chats/{chat_id}/messages/send"),
            &headers,
            BTreeMap::new(),
            Some(body),
        );
        let reply = state
            .lock()
            .unwrap()
            .send_message_replies
            .pop_front()
            .unwrap_or_else(|| {
                MockReply::Json(
                    AxumStatusCode::OK,
                    json!({
                        "object": "MessageSent",
                        "message_id": "li_v2_msg_002"
                    }),
                    vec![],
                )
            });
        reply.into_response().await
    }

    async fn h_chat_messages(
        State(state): State<Arc<Mutex<MockV2State>>>,
        Path((account_id, chat_id)): Path<(String, String)>,
        headers: AxumHeaderMap,
        Query(query): Query<BTreeMap<String, String>>,
    ) -> Response {
        record(
            &state,
            "GET",
            format!("/v2/{account_id}/chats/{chat_id}/messages"),
            &headers,
            query,
            None,
        );
        let reply = state
            .lock()
            .unwrap()
            .chat_messages_replies
            .pop_front()
            .unwrap_or_else(|| MockReply::Json(AxumStatusCode::OK, json!({"data": []}), vec![]));
        reply.into_response().await
    }

    #[test]
    fn v2_host_policy_allows_only_api_unipile_and_loopback() {
        let prod_ok = UnipileClient::new(
            UnipileConfig::new(
                "https://api.unipile.com",
                TEST_API_KEY.into(),
                None,
                None,
                DsnPolicy::ProductionHttpsOnly,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            prod_ok.v2_endpoint("/v2/acc_1/emails/send").unwrap(),
            "https://api.unipile.com/v2/acc_1/emails/send"
        );

        // V1 shard hosts and custom ports MUST be rejected by v2_endpoint.
        for bad_dsn in [
            "https://api12.unipile.com:13443",
            "https://api12.unipile.com",
            "https://api.unipile.com:8443",
            "https://sub.api.unipile.com",
        ] {
            let cfg = UnipileConfig::new(
                bad_dsn,
                TEST_API_KEY.into(),
                None,
                None,
                DsnPolicy::ProductionHttpsOnly,
            )
            .unwrap();
            let client = UnipileClient::new(cfg).unwrap();
            let err: ProviderCallError = client
                .v2_endpoint("/v2/acc_1/emails/send")
                .unwrap_err()
                .into();
            assert!(
                matches!(err, ProviderCallError::Permanent { ref code, .. } if code == "v2/invalid_base_url"),
                "expected v2/invalid_base_url for {bad_dsn}, got {err:?}"
            );
        }

        // Loopback hosts are allowed only under LoopbackHttpOnly.
        for good_loopback in [
            "http://127.0.0.1:4321",
            "http://localhost:4321",
            "http://[::1]:4321",
        ] {
            let cfg =
                UnipileConfig::loopback_for_testing(good_loopback, TEST_API_KEY, None).unwrap();
            let client = UnipileClient::new(cfg).unwrap();
            assert!(client.v2_endpoint("/v2/acc_1/emails/send").is_ok());
        }

        // Non-v2 paths are rejected defensively.
        assert_eq!(
            prod_ok.v2_endpoint("/api/v1/emails").unwrap_err().code,
            "v2/invalid_endpoint_path"
        );

        // RFC 3986 path-segment encoding preserves spaces as %20 and encodes slashes/base64 chars.
        assert_eq!(
            v2_encode_path_segment("[Gmail]/Sent Mail"),
            "%5BGmail%5D%2FSent%20Mail"
        );
        assert_eq!(
            v2_encode_path_segment("2-abc+def/ghi==%"),
            "2-abc%2Bdef%2Fghi%3D%3D%25"
        );
    }

    #[tokio::test]
    async fn v2_send_email_payload_ids_and_recipient_protection() {
        let server = MockV2Server::start().await;
        let client = server.client();

        // 1. Standard JSON email send with reply_to_provider_id, from, and custom correlation header.
        let resp = client
            .v2_send_email(&SendEmailPayload {
                account_id: "acc_mail_01".into(),
                to_email: "jamie@example.invalid".into(),
                to_name: Some("Jamie Fictional".into()),
                subject: "Hello Jamie".into(),
                body: "Plain text outreach body.".into(),
                reply_to: Some("orig_prov_email_99".into()),
                from_alias: Some("desk@example.invalid".into()),
                custom_headers: vec![
                    (
                        "X-Comet-Correlation-Id".into(),
                        "comet:touch:email-1".into(),
                    ),
                    ("X-Comet-Topic".into(), "product-update".into()),
                ],
            })
            .await
            .unwrap();
        assert_eq!(resp.provider_id.as_deref(), Some("v2_eml_001"));
        assert_eq!(resp.id.as_deref(), Some("v2_eml_001"));
        assert_eq!(
            resp.message_id.as_deref(),
            Some("<v2-eml-001@example.invalid>")
        );
        assert!(resp.tracking_id.is_none());
        assert!(resp.provider_immutable_id.is_none());

        {
            let s = server.state.lock().unwrap();
            assert_eq!(s.requests.len(), 1);
            let req = &s.requests[0];
            assert_eq!(req.method, "POST");
            assert_eq!(req.path, "/v2/acc_mail_01/emails/send");
            assert_eq!(req.api_key.as_deref(), Some(TEST_API_KEY));
            assert!(
                req.content_type
                    .as_deref()
                    .is_some_and(|ct| ct.starts_with("application/json"))
            );
            let body = req.body.as_ref().unwrap();
            assert_eq!(
                body["to"],
                json!([{"email": "jamie@example.invalid", "display_name": "Jamie Fictional"}])
            );
            assert_eq!(body["from"], json!({"email": "desk@example.invalid"}));
            assert_eq!(body["subject"], "Hello Jamie");
            assert_eq!(body["plain_text"], "Plain text outreach body.");
            assert_eq!(body["reply_to_provider_id"], "orig_prov_email_99");
            assert!(body.get("reply_to").is_none());
            assert!(body.get("body").is_none());
            assert!(body.get("cc").is_none());
            assert!(body.get("bcc").is_none());
            assert!(body.get("account_id").is_none());
            assert!(body.get("tracking_options").is_none());
            assert_eq!(
                body["custom_headers"],
                json!([
                    {"name": "X-Comet-Correlation-Id", "value": "comet:touch:email-1"},
                    {"name": "X-Comet-Topic", "value": "product-update"}
                ])
            );
        }

        // 2. IMAP-style empty `id: ""` with valid RFC822 `message_id` still succeeds with `message_id`.
        server
            .state
            .lock()
            .unwrap()
            .send_email_replies
            .push_back(MockReply::Json(
                AxumStatusCode::OK,
                json!({
                    "object": "EmailSent",
                    "id": "",
                    "message_id": "<imap-only@example.invalid>"
                }),
                vec![],
            ));
        let imap_resp = client
            .v2_send_email(&SendEmailPayload {
                account_id: "acc_mail_01".into(),
                to_email: "jamie@example.invalid".into(),
                to_name: None,
                subject: "IMAP send".into(),
                body: "Body".into(),
                reply_to: None,
                from_alias: None,
                custom_headers: vec![],
            })
            .await
            .unwrap();
        assert!(imap_resp.id.is_none());
        assert!(imap_resp.provider_id.is_none());
        assert_eq!(
            imap_resp.message_id.as_deref(),
            Some("<imap-only@example.invalid>")
        );

        // 3. 2xx with empty `id` AND absent `message_id` -> Uncertain (never silently succeeds).
        server
            .state
            .lock()
            .unwrap()
            .send_email_replies
            .push_back(MockReply::Json(
                AxumStatusCode::OK,
                json!({"object": "EmailSent", "id": ""}),
                vec![],
            ));
        let missing_id = client
            .v2_send_email(&SendEmailPayload {
                account_id: "acc_mail_01".into(),
                to_email: "jamie@example.invalid".into(),
                to_name: None,
                subject: "Missing ID".into(),
                body: "Body".into(),
                reply_to: None,
                from_alias: None,
                custom_headers: vec![],
            })
            .await
            .unwrap_err();
        assert!(matches!(
            missing_id,
            ProviderCallError::Uncertain {
                http_status: Some(200),
                ref code,
                ..
            } if code == "provider/missing_outbound_id"
        ));

        // 4. Recipient & header override protection (must fail closed with ZERO extra HTTP calls).
        let before_count = server.state.lock().unwrap().requests.len();
        for bad_to in [
            "a@example.invalid, b@example.invalid",
            "a@example.invalid; b@example.invalid",
            "Victim <a@example.invalid>",
            "bad@example.invalid\r\nBcc: evil@example.invalid",
            "no-domain@",
        ] {
            let err = client
                .v2_send_email(&SendEmailPayload {
                    account_id: "acc_mail_01".into(),
                    to_email: bad_to.into(),
                    to_name: None,
                    subject: "Test".into(),
                    body: "Body".into(),
                    reply_to: None,
                    from_alias: None,
                    custom_headers: vec![],
                })
                .await
                .unwrap_err();
            assert!(matches!(
                err,
                ProviderCallError::Permanent { ref code, .. } if code == "v2/invalid_email_address"
            ));
        }

        for protected_header in [
            "To",
            "cc",
            "BCC",
            "From",
            "Reply-To",
            "Resent-To",
            "Sender",
            "Subject",
            "Return-Path",
        ] {
            let err = client
                .v2_send_email(&SendEmailPayload {
                    account_id: "acc_mail_01".into(),
                    to_email: "jamie@example.invalid".into(),
                    to_name: None,
                    subject: "Test".into(),
                    body: "Body".into(),
                    reply_to: None,
                    from_alias: None,
                    custom_headers: vec![(
                        protected_header.into(),
                        "attacker@example.invalid".into(),
                    )],
                })
                .await
                .unwrap_err();
            assert!(
                matches!(err, ProviderCallError::Permanent { ref code, .. } if code == "v2/protected_email_header"),
                "expected protected header rejection for {protected_header}, got {err:?}"
            );
        }

        // Invalid account ID fails closed before HTTP.
        let bad_acc = client
            .v2_send_email(&SendEmailPayload {
                account_id: "v1_plain_id".into(),
                to_email: "jamie@example.invalid".into(),
                to_name: None,
                subject: "Test".into(),
                body: "Body".into(),
                reply_to: None,
                from_alias: None,
                custom_headers: vec![],
            })
            .await
            .unwrap_err();
        assert!(matches!(
            bad_acc,
            ProviderCallError::Permanent { ref code, .. } if code == "v2/invalid_account_id"
        ));
        assert_eq!(server.state.lock().unwrap().requests.len(), before_count);
    }

    #[tokio::test]
    async fn v2_list_sent_emails_uses_sent_folder_meta_only_and_filters_unrelated() {
        let server = MockV2Server::start().await;
        let client = server.client();

        {
            let mut s = server.state.lock().unwrap();
            // Paginated folders: SENT appears on page 2 with IMAP-style space & brackets.
            s.folders_replies.push_back(MockReply::Json(
                AxumStatusCode::OK,
                json!({
                    "data": [
                        {"object": "EmailFolder", "id": "INBOX", "name": "Inbox", "role": "INBOX", "total_count": 100, "unread_count": 3},
                        {"object": "EmailFolder", "id": "DRAFTS", "name": "Drafts", "role": "DRAFTS", "total_count": 2, "unread_count": 0}
                    ],
                    "next_cursor": "cur_page_2"
                }),
                vec![],
            ));
            s.folders_replies.push_back(MockReply::Json(
                AxumStatusCode::OK,
                json!({
                    "data": [
                        {"object": "EmailFolder", "id": "[Gmail] Sent Mail", "name": "Sent Mail", "role": "SENT", "total_count": 50, "unread_count": 0}
                    ]
                }),
                vec![],
            ));
            s.folder_emails_replies.push_back(MockReply::Json(
                AxumStatusCode::OK,
                json!({
                    "data": [
                        {
                            "object": "Email",
                            "id": "personal_sent_1",
                            "message_id": "<personal@example.invalid>",
                            "body": "",
                            "body_plain": "",
                            "snippet": "",
                            "subject": "Private personal email",
                            "to": [{"email": "private@example.invalid"}],
                            "headers": [{"name": "X-Private-Header", "value": "secret-info"}]
                        },
                        {
                            "object": "Email",
                            "id": "v2_sent_comet_77",
                            "message_id": "<comet-77@example.invalid>",
                            "body": "",
                            "body_plain": "",
                            "snippet": "",
                            "subject": "Comet outreach",
                            "to": [{"email": "jamie@example.invalid", "display_name": "Jamie"}],
                            "headers": [
                                {"name": "Received", "value": "internal-relay"},
                                {"name": "x-comet-correlation-id", "value": "comet:touch:rec-77"}
                            ]
                        }
                    ]
                }),
                vec![],
            ));
        }

        let items = client.v2_list_sent_emails("acc_mail_02", 50).await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id.as_deref(), Some("v2_sent_comet_77"));
        assert_eq!(items[0].provider_id.as_deref(), Some("v2_sent_comet_77"));
        assert_eq!(items[0].to.len(), 1);
        assert_eq!(
            items[0].to[0].email.as_deref(),
            Some("jamie@example.invalid")
        );
        // Only the correlation header is kept; unrelated SMTP headers are stripped.
        assert_eq!(items[0].headers.len(), 1);
        assert_eq!(items[0].headers[0].value, "comet:touch:rec-77");

        {
            let s = server.state.lock().unwrap();
            assert_eq!(s.all_emails_hits, 0);
            assert_eq!(s.requests.len(), 3);
            assert_eq!(s.requests[0].path, "/v2/acc_mail_02/folders");
            assert_eq!(
                s.requests[1].query.get("cursor").map(String::as_str),
                Some("cur_page_2")
            );
            assert_eq!(
                s.requests[2].path,
                "/v2/acc_mail_02/folders/[Gmail] Sent Mail/emails"
            );
            assert_eq!(
                s.requests[2].query.get("meta_only").map(String::as_str),
                Some("true")
            );
            assert_eq!(
                s.requests[2].query.get("limit").map(String::as_str),
                Some("50")
            );
            assert_eq!(s.requests[2].cache_control.as_deref(), Some("no-cache"));
        }

        // Missing SENT folder fails closed and never falls back to all-folder listing.
        server
            .state
            .lock()
            .unwrap()
            .folders_replies
            .push_back(MockReply::Json(
                AxumStatusCode::OK,
                json!({"data": [{"object": "EmailFolder", "id": "INBOX", "name": "Inbox", "role": "INBOX"}]}),
                vec![],
            ));
        let missing = client
            .v2_list_sent_emails("acc_mail_02", 20)
            .await
            .unwrap_err();
        assert!(matches!(
            missing,
            ProviderCallError::Permanent {
                http_status: 404,
                ref code,
                ..
            } if code == "v2/sent_folder_not_found"
        ));
        assert_eq!(server.state.lock().unwrap().all_emails_hits, 0);
    }

    #[tokio::test]
    async fn v2_resolve_linkedin_user_uses_classic_variant_and_rejects_me() {
        let server = MockV2Server::start().await;
        let client = server.client();

        let profile = client
            .v2_resolve_linkedin_user("acc_li_01", "fictional-alex")
            .await
            .unwrap();
        assert_eq!(profile.provider_id, "ACoFictionalAlex01");
        assert_eq!(profile.public_identifier.as_deref(), Some("fictional-alex"));

        {
            let s = server.state.lock().unwrap();
            assert_eq!(s.requests.len(), 1);
            assert_eq!(s.requests[0].path, "/v2/acc_li_01/users/fictional-alex");
            assert_eq!(
                s.requests[0].query.get("variant").map(String::as_str),
                Some("linkedin_classic")
            );
            assert!(!s.requests[0].query.contains_key("with_sections"));
        }

        // Rejects "me" (account owner) and path traversal with zero HTTP requests.
        let before = server.state.lock().unwrap().requests.len();
        for bad in ["me", "ME", "../other", "has space", ""] {
            let err = client
                .v2_resolve_linkedin_user("acc_li_01", bad)
                .await
                .unwrap_err();
            assert!(matches!(
                err,
                ProviderCallError::Permanent { ref code, .. } if code == "v2/invalid_recipient_identifier"
            ));
        }
        assert_eq!(server.state.lock().unwrap().requests.len(), before);

        // 502 on read-only profile lookup classifies as Transient (safe to retry).
        server
            .state
            .lock()
            .unwrap()
            .user_replies
            .push_back(MockReply::Json(
                AxumStatusCode::BAD_GATEWAY,
                json!({
                    "object": "Error",
                    "type": "provider/server_error",
                    "status": 502,
                    "detail": "LinkedIn upstream 502",
                    "req_id": "req_li_502"
                }),
                vec![],
            ));
        let err = client
            .v2_resolve_linkedin_user("acc_li_01", "fictional-alex")
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ProviderCallError::Transient {
                http_status: Some(502),
                ref code,
                ..
            } if code == "provider/server_error"
        ));

        // Empty `id` in 200 profile response fails cleanly with recipient_provider_id_missing.
        server
            .state
            .lock()
            .unwrap()
            .user_replies
            .push_back(MockReply::Json(
                AxumStatusCode::OK,
                json!({
                    "object": "UserProfile",
                    "id": "   ",
                    "public_identifier": "fictional-alex"
                }),
                vec![],
            ));
        assert!(matches!(
            client
                .v2_resolve_linkedin_user("acc_li_01", "fictional-alex")
                .await,
            Err(ProviderCallError::Permanent {
                http_status: 404,
                ref code,
                ..
            }) if code == "recipient_provider_id_missing"
        ));
    }

    #[tokio::test]
    async fn v2_linkedin_start_chat_inmail_sales_nav_recruiter_and_send_message() {
        let server = MockV2Server::start().await;
        let client = server.client();

        // 1. Classic 1:1 DM (users_ids MUST be a single JSON string, not an array).
        let started = client
            .v2_start_chat(&StartChatPayload {
                account_id: "acc_li_02".into(),
                attendee_provider_id: "ACoFictionalAlex01".into(),
                text: "Hello Alex".into(),
                subject: None,
                inmail: false,
                linkedin_api: None,
            })
            .await
            .unwrap();
        assert_eq!(started.chat_id.as_deref(), Some("2-MjAyNjEyMjhfY2hhdA=="));
        assert_eq!(started.message_id.as_deref(), Some("li_v2_msg_001"));

        // 2. Classic InMail + array `message_id` response shape.
        server
            .state
            .lock()
            .unwrap()
            .start_chat_replies
            .push_back(MockReply::Json(
                AxumStatusCode::OK,
                json!({
                    "object": "ChatStarted",
                    "chat_id": "chat_inmail_1",
                    "message_id": ["msg_inmail_1", "msg_inmail_att_2"]
                }),
                vec![],
            ));
        let inmail = client
            .v2_start_chat(&StartChatPayload {
                account_id: "acc_li_02".into(),
                attendee_provider_id: "ACoFictionalAlex01".into(),
                text: "InMail body".into(),
                subject: Some("Quick intro".into()),
                inmail: true,
                linkedin_api: Some("classic".into()),
            })
            .await
            .unwrap();
        assert_eq!(inmail.chat_id.as_deref(), Some("chat_inmail_1"));
        assert_eq!(inmail.message_id.as_deref(), Some("msg_inmail_1"));

        // 3. Sales Navigator InMail (accepts full ACw...,NAME_SEARCH,token recipient ID).
        let sn = client
            .v2_start_chat(&StartChatPayload {
                account_id: "acc_li_02".into(),
                attendee_provider_id: "ACwFictional01,NAME_SEARCH,AbCd".into(),
                text: "Sales Nav intro".into(),
                subject: Some("Partnership".into()),
                inmail: true,
                linkedin_api: Some("sales_navigator".into()),
            })
            .await
            .unwrap();
        assert!(sn.chat_id.is_some());

        // 4. Sales Navigator without subject, Recruiter (missing signature), and unknown API fail closed.
        let before_invalid = server.state.lock().unwrap().requests.len();
        assert!(matches!(
            client
                .v2_start_chat(&StartChatPayload {
                    account_id: "acc_li_02".into(),
                    attendee_provider_id: "ACwFictional01".into(),
                    text: "Hi".into(),
                    subject: None,
                    inmail: true,
                    linkedin_api: Some("sales_navigator".into()),
                })
                .await,
            Err(ProviderCallError::Permanent { ref code, .. }) if code == "v2/missing_sales_navigator_subject"
        ));
        assert!(matches!(
            client
                .v2_start_chat(&StartChatPayload {
                    account_id: "acc_li_02".into(),
                    attendee_provider_id: "AEMFictional01".into(),
                    text: "Hi".into(),
                    subject: Some("Role".into()),
                    inmail: true,
                    linkedin_api: Some("recruiter".into()),
                })
                .await,
            Err(ProviderCallError::Permanent { ref code, .. }) if code == "v2/linkedin_recruiter_signature_required"
        ));
        assert!(matches!(
            client
                .v2_start_chat(&StartChatPayload {
                    account_id: "acc_li_02".into(),
                    attendee_provider_id: "ACoFictional01".into(),
                    text: "Hi".into(),
                    subject: None,
                    inmail: false,
                    linkedin_api: Some("unknown_flavor".into()),
                })
                .await,
            Err(ProviderCallError::Permanent { ref code, .. }) if code == "v2/unsupported_linkedin_api"
        ));
        assert_eq!(server.state.lock().unwrap().requests.len(), before_invalid);

        // 5. Follow-up message in existing chat (handles base64 `=` in chat_id + array `message_id`).
        server
            .state
            .lock()
            .unwrap()
            .send_message_replies
            .push_back(MockReply::Json(
                AxumStatusCode::OK,
                json!({"object": "MessageSent", "message_id": ["msg_follow_1"]}),
                vec![],
            ));
        let sent_msg = client
            .v2_send_chat_message("2-MjAyNjEyMjhfY2hhdA==", "acc_li_02", "Following up!")
            .await
            .unwrap();
        assert_eq!(sent_msg.message_id.as_deref(), Some("msg_follow_1"));

        // 6. Null / empty message_id on MessageSent 2xx -> Uncertain (reconcile before retrying).
        server
            .state
            .lock()
            .unwrap()
            .send_message_replies
            .push_back(MockReply::Json(
                AxumStatusCode::OK,
                json!({"object": "MessageSent", "message_id": null}),
                vec![],
            ));
        assert!(matches!(
            client
                .v2_send_chat_message("2-MjAyNjEyMjhfY2hhdA==", "acc_li_02", "Null ID check")
                .await,
            Err(ProviderCallError::Uncertain {
                http_status: Some(200),
                ref code,
                ..
            }) if code == "provider/missing_outbound_id"
        ));

        // Verify exact endpoints and JSON payloads sent to the mock server.
        let s = server.state.lock().unwrap();
        assert_eq!(s.requests.len(), 5);

        assert_eq!(
            s.requests[0].path,
            "/v2/acc_li_02/inboxes/CLASSIC_PRIMARY/chats/send"
        );
        let b0 = s.requests[0].body.as_ref().unwrap();
        assert!(b0["users_ids"].is_string());
        assert_eq!(b0["users_ids"], "ACoFictionalAlex01");
        assert_eq!(b0["text"], "Hello Alex");
        assert!(b0.get("specifics").is_none());
        assert!(b0.get("name").is_none());

        assert_eq!(
            s.requests[1].path,
            "/v2/acc_li_02/inboxes/CLASSIC_PRIMARY/chats/send"
        );
        let b1 = s.requests[1].body.as_ref().unwrap();
        assert_eq!(b1["name"], "Quick intro");
        assert_eq!(b1["specifics"]["linkedin"]["classic"]["inmail"], true);

        assert_eq!(
            s.requests[2].path,
            "/v2/acc_li_02/inboxes/SALES_NAVIGATOR_PRIMARY/chats/send"
        );
        let b2 = s.requests[2].body.as_ref().unwrap();
        assert_eq!(b2["users_ids"], "ACwFictional01,NAME_SEARCH,AbCd");
        assert_eq!(
            b2["specifics"]["linkedin"]["sales_navigator"]["subject"],
            "Partnership"
        );
        assert!(b2.get("name").is_none());

        assert_eq!(
            s.requests[3].path,
            "/v2/acc_li_02/chats/2-MjAyNjEyMjhfY2hhdA==/messages/send"
        );
        assert_eq!(
            s.requests[3].body.as_ref().unwrap(),
            &json!({"text": "Following up!"})
        );
    }

    #[tokio::test]
    async fn v2_linkedin_reconcile_inboxes_filters_groups_inbound_and_isolates_cache() {
        let server = MockV2Server::start().await;
        let client = server.client();

        {
            let mut s = server.state.lock().unwrap();
            s.inboxes_replies.push_back(MockReply::Json(
                AxumStatusCode::OK,
                json!({
                    "data": [
                        {"object": "Inbox", "id": "CLASSIC_ARCHIVED", "disabled": false},
                        {"object": "Inbox", "id": "CLASSIC_OTHER", "disabled": false},
                        {"object": "Inbox", "id": "CLASSIC_PRIMARY", "disabled": false},
                        {"object": "Inbox", "id": "SALES_NAVIGATOR_PRIMARY", "disabled": true}
                    ]
                }),
                vec![],
            ));
            s.inbox_chats_replies.push_back(MockReply::Json(
                AxumStatusCode::OK,
                json!({
                    "data": [
                        {
                            "object": "Chat",
                            "id": "chat_group_skip",
                            "type": "group",
                            "is_1to1": false,
                            "is_group": true,
                            "is_channel": false,
                            "last_message": {"text": "Unrelated group secret"}
                        },
                        {
                            "object": "Chat",
                            "id": "chat_1to1_keep",
                            "type": "1to1",
                            "is_1to1": true,
                            "is_group": false,
                            "is_channel": false,
                            "user_id": "ACoFictionalAlex01",
                            "last_message": {"text": "Should not be exposed on chat list"}
                        },
                        {
                            "object": "Chat",
                            "id": "chat_1to1_nested_user",
                            "type": "1to1",
                            "is_1to1": true,
                            "is_group": false,
                            "is_channel": false,
                            "user": {"id": "ACoFictionalSam02", "display_name": "Sam"}
                        }
                    ]
                }),
                vec![],
            ));
            s.chat_messages_replies.push_back(MockReply::Json(
                AxumStatusCode::OK,
                json!({
                    "data": [
                        {
                            "object": "Message",
                            "id": "msg_inbound_hidden",
                            "text": "Private reply from prospect",
                            "is_sender": false,
                            "is_deleted": false,
                            "is_event": false,
                            "timestamp": "2026-12-28T20:00:00Z"
                        },
                        {
                            "object": "Message",
                            "id": "msg_deleted_hidden",
                            "text": "Deleted outbound",
                            "is_sender": true,
                            "is_deleted": true,
                            "is_event": false,
                            "timestamp": "2026-12-28T20:00:01Z"
                        },
                        {
                            "object": "Message",
                            "id": "msg_event_hidden",
                            "text": "System event",
                            "is_sender": true,
                            "is_deleted": false,
                            "is_event": true,
                            "timestamp": "2026-12-28T20:00:02Z"
                        },
                        {
                            "object": "Message",
                            "id": "msg_outbound_visible",
                            "text": "Our outreach message",
                            "is_sender": true,
                            "is_deleted": false,
                            "is_event": false,
                            "timestamp": "2026-12-28T20:00:03Z"
                        }
                    ]
                }),
                vec![],
            ));
        }

        // 1. Only enabled primary inbox (CLASSIC_PRIMARY) is queried; group chat is excluded.
        let chats = client.v2_list_chats("acc_li_03", 50).await.unwrap();
        assert_eq!(chats.len(), 2);
        assert_eq!(chats[0].id, "chat_1to1_keep");
        assert_eq!(
            chats[0].attendee_provider_id.as_deref(),
            Some("ACoFictionalAlex01")
        );
        assert_eq!(chats[1].id, "chat_1to1_nested_user");
        assert_eq!(
            chats[1].attendee_provider_id.as_deref(),
            Some("ACoFictionalSam02")
        );

        // 2. v2_list_chat_messages resolves acc_li_03 via scoped cache and strips inbound/deleted/event messages.
        let msgs = client
            .v2_list_chat_messages("chat_1to1_keep", 25)
            .await
            .unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].id, "msg_outbound_visible");
        assert_eq!(msgs[0].text.as_deref(), Some("Our outreach message"));
        assert_eq!(msgs[0].is_sender, Value::Bool(true));
        assert!(msgs[0].timestamp.is_some());

        {
            let s = server.state.lock().unwrap();
            assert_eq!(s.requests.len(), 3);
            assert_eq!(s.requests[0].path, "/v2/acc_li_03/inboxes");
            assert_eq!(
                s.requests[1].path,
                "/v2/acc_li_03/inboxes/CLASSIC_PRIMARY/chats"
            );
            assert_eq!(s.requests[1].cache_control.as_deref(), Some("no-cache"));
            assert!(!s.requests[1].query.contains_key("type"));
            assert!(!s.requests[1].query.contains_key("is_archived"));
            assert!(!s.requests[1].query.contains_key("is_unread"));
            assert_eq!(
                s.requests[2].path,
                "/v2/acc_li_03/chats/chat_1to1_keep/messages"
            );
            assert_eq!(s.requests[2].cache_control.as_deref(), Some("no-cache"));
        }

        // 3. Cross-API-key isolation: a different tenant key cannot reuse the cached chat->account mapping.
        let other_client = server.client_with_key("other_workspace_api_key");
        let before = server.state.lock().unwrap().requests.len();
        let iso_err = other_client
            .v2_list_chat_messages("chat_1to1_keep", 25)
            .await
            .unwrap_err();
        assert!(matches!(
            iso_err,
            ProviderCallError::Permanent { ref code, .. } if code == "v2/missing_account_id_for_chat_messages"
        ));
        assert_eq!(server.state.lock().unwrap().requests.len(), before);

        // 4. Ambiguous POST on v2_send_chat_message still remembers chat_id -> account_id so
        //    same-process v2_list_chat_messages reconciliation succeeds without calling v2_list_chats.
        {
            let mut s = server.state.lock().unwrap();
            s.send_message_replies.push_back(MockReply::Json(
                AxumStatusCode::GATEWAY_TIMEOUT,
                json!({
                    "object": "Error",
                    "type": "provider/timeout",
                    "status": 504,
                    "detail": "Provider timed out after write",
                    "req_id": "req_msg_504"
                }),
                vec![],
            ));
            s.chat_messages_replies.push_back(MockReply::Json(
                AxumStatusCode::OK,
                json!({
                    "data": [{
                        "object": "Message",
                        "id": "msg_recovered_after_504",
                        "text": "Ambiguous follow-up",
                        "is_sender": true,
                        "timestamp": "2026-12-28T20:05:00Z"
                    }]
                }),
                vec![],
            ));
        }
        let err = client
            .v2_send_chat_message("chat_existing_504", "acc_li_03", "Ambiguous follow-up")
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ProviderCallError::Uncertain {
                http_status: Some(504),
                ref code,
                ..
            } if code == "provider/timeout"
        ));
        let rec_msgs = client
            .v2_list_chat_messages("chat_existing_504", 25)
            .await
            .unwrap();
        assert_eq!(rec_msgs.len(), 1);
        assert_eq!(rec_msgs[0].id, "msg_recovered_after_504");

        // 5. Multiple enabled primary inboxes (CLASSIC_PRIMARY + SALES_NAVIGATOR_PRIMARY)
        //    are queried in order, deduplicated, and cold-restart callers can pass account_id
        //    directly via v2_list_chat_messages_for_account.
        {
            let mut s = server.state.lock().unwrap();
            s.inboxes_replies.push_back(MockReply::Json(
                AxumStatusCode::OK,
                json!({
                    "data": [
                        {"object": "Inbox", "id": "SALES_NAVIGATOR_PRIMARY", "disabled": false},
                        {"object": "Inbox", "id": "CLASSIC_PRIMARY", "disabled": false},
                        {"object": "Inbox", "id": "RECRUITER_PRIMARY", "disabled": false}
                    ]
                }),
                vec![],
            ));
            s.inbox_chats_replies.push_back(MockReply::Json(
                AxumStatusCode::OK,
                json!({
                    "data": [
                        {"object": "Chat", "id": "chat_shared", "type": "1to1", "user_id": "ACoShared01"},
                        {"object": "Chat", "id": "chat_classic_extra", "type": "1to1", "user_id": "ACoExtra02"}
                    ]
                }),
                vec![],
            ));
            s.inbox_chats_replies.push_back(MockReply::Json(
                AxumStatusCode::OK,
                json!({
                    "data": [
                        {"object": "Chat", "id": "chat_shared", "type": "1to1", "user_id": "ACoShared01"},
                        {"object": "Chat", "id": "chat_sn_only", "type": "1to1", "user_id": "ACwSales02"}
                    ]
                }),
                vec![],
            ));
            s.chat_messages_replies.push_back(MockReply::Json(
                AxumStatusCode::OK,
                json!({
                    "data": [
                        {"object": "Message", "id": "msg_cold_1", "text": "Cold restart check", "is_sender": true}
                    ]
                }),
                vec![],
            ));
        }
        // With limit=2 across 2 enabled primary inboxes, CLASSIC_PRIMARY gets quota 1 so
        // SALES_NAVIGATOR_PRIMARY is still queried and never starved.
        let multi_chats = client.v2_list_chats("acc_li_03", 2).await.unwrap();
        assert_eq!(multi_chats.len(), 2);
        assert_eq!(multi_chats[0].id, "chat_shared");
        assert_eq!(multi_chats[1].id, "chat_sn_only");

        let direct_msgs = other_client
            .v2_list_chat_messages_for_account("acc_li_03", "chat_sn_only", 10)
            .await
            .unwrap();
        assert_eq!(direct_msgs.len(), 1);
        assert_eq!(direct_msgs[0].id, "msg_cold_1");
    }

    #[tokio::test]
    async fn v2_error_semantics_for_ambiguous_post_and_rfc7807_codes() {
        let server = MockV2Server::start().await;
        let client = server.client();

        let make_email = || SendEmailPayload {
            account_id: "acc_err_01".into(),
            to_email: "jamie@example.invalid".into(),
            to_name: None,
            subject: "Error semantics".into(),
            body: "Body".into(),
            reply_to: None,
            from_alias: None,
            custom_headers: vec![],
        };

        // Ambiguous POST errors -> Uncertain (500, 502, 504, 503 provider/*, malformed 2xx).
        for (status, err_type) in [
            (AxumStatusCode::INTERNAL_SERVER_ERROR, "api/internal_error"),
            (AxumStatusCode::BAD_GATEWAY, "provider/server_error"),
            (AxumStatusCode::GATEWAY_TIMEOUT, "provider/timeout"),
            (
                AxumStatusCode::SERVICE_UNAVAILABLE,
                "provider/service_unavailable",
            ),
        ] {
            server
                .state
                .lock()
                .unwrap()
                .send_email_replies
                .push_back(MockReply::Json(
                    status,
                    json!({
                        "object": "Error",
                        "type": err_type,
                        "status": status.as_u16(),
                        "detail": "Ambiguous server error",
                        "req_id": "req_ambig"
                    }),
                    vec![],
                ));
            let err = client.v2_send_email(&make_email()).await.unwrap_err();
            assert!(
                matches!(err, ProviderCallError::Uncertain { http_status: Some(s), ref code, .. } if s == status.as_u16() && code == err_type),
                "expected Uncertain for {status} {err_type}, got {err:?}"
            );
        }

        // Malformed 2xx body on POST -> Uncertain.
        server
            .state
            .lock()
            .unwrap()
            .send_email_replies
            .push_back(MockReply::Raw(AxumStatusCode::OK, "not-json".into()));
        assert!(matches!(
            client.v2_send_email(&make_email()).await,
            Err(ProviderCallError::Uncertain {
                http_status: Some(200),
                ref code,
                ..
            }) if code == "provider/malformed_success_response"
        ));

        // Client timeout after POST -> Uncertain.
        server
            .state
            .lock()
            .unwrap()
            .send_email_replies
            .push_back(MockReply::DelayJson(
                Duration::from_millis(250),
                AxumStatusCode::OK,
                json!({"object": "EmailSent", "id": "late"}),
            ));
        let fast_client = server.client_with_timeout(Duration::from_millis(60));
        assert!(matches!(
            fast_client.v2_send_email(&make_email()).await,
            Err(ProviderCallError::Uncertain {
                http_status: None,
                ref code,
                ..
            }) if code == "transport/timeout_after_send"
        ));

        // Explicit Unipile pre-dispatch 503 api/service_unavailable -> Transient.
        server
            .state
            .lock()
            .unwrap()
            .send_email_replies
            .push_back(MockReply::Json(
                AxumStatusCode::SERVICE_UNAVAILABLE,
                json!({
                    "object": "Error",
                    "type": "api/service_unavailable",
                    "status": 503,
                    "detail": "Gateway busy before dispatch",
                    "req_id": "req_503"
                }),
                vec![("retry-after".into(), "12".into())],
            ));
        assert!(matches!(
            client.v2_send_email(&make_email()).await,
            Err(ProviderCallError::Transient {
                http_status: Some(503),
                ref code,
                retry_after_at: Some(_),
                ..
            }) if code == "api/service_unavailable"
        ));

        // 429 api/too_many_requests -> Throttled with Retry-After + rate-limit headers.
        server
            .state
            .lock()
            .unwrap()
            .send_email_replies
            .push_back(MockReply::Json(
                AxumStatusCode::TOO_MANY_REQUESTS,
                json!({
                    "object": "Error",
                    "type": "api/too_many_requests",
                    "status": 429,
                    "detail": "Rate limit exceeded",
                    "req_id": "req_429"
                }),
                vec![
                    ("retry-after".into(), "18".into()),
                    ("x-ratelimit-limit".into(), "5".into()),
                    ("x-ratelimit-remaining".into(), "0".into()),
                ],
            ));
        assert!(matches!(
            client.v2_send_email(&make_email()).await,
            Err(ProviderCallError::Throttled {
                http_status: 429,
                ref code,
                ref rate_limit,
                ..
            }) if code == "api/too_many_requests"
                && rate_limit.limit == Some(5)
                && rate_limit.remaining == Some(0)
        ));

        // 401 api/expired_authorization & api/missing_authorization -> Permanent (NOT Disconnected).
        for api_auth_err in ["api/missing_authorization", "api/expired_authorization"] {
            server
                .state
                .lock()
                .unwrap()
                .send_email_replies
                .push_back(MockReply::Json(
                    AxumStatusCode::UNAUTHORIZED,
                    json!({
                        "object": "Error",
                        "type": api_auth_err,
                        "status": 401,
                        "detail": "API key invalid",
                        "req_id": "req_401_api"
                    }),
                    vec![],
                ));
            assert!(matches!(
                client.v2_send_email(&make_email()).await,
                Err(ProviderCallError::Permanent {
                    http_status: 401,
                    ref code,
                    ..
                }) if code == api_auth_err
            ));
        }

        // 401 provider/invalid_authorization & 403 provider/unknown_authentication_context -> Disconnected(CredentialsRequired).
        for (status, err_type) in [
            (
                AxumStatusCode::UNAUTHORIZED,
                "provider/invalid_authorization",
            ),
            (
                AxumStatusCode::FORBIDDEN,
                "provider/unknown_authentication_context",
            ),
        ] {
            server
                .state
                .lock()
                .unwrap()
                .send_email_replies
                .push_back(MockReply::Json(
                    status,
                    json!({
                        "object": "Error",
                        "type": err_type,
                        "status": status.as_u16(),
                        "detail": "Account requires re-auth"
                    }),
                    vec![],
                ));
            assert!(matches!(
                client.v2_send_email(&make_email()).await,
                Err(ProviderCallError::Disconnected {
                    account_status: AccountStatus::CredentialsRequired,
                    ref code,
                    ..
                }) if code == err_type
            ));
        }

        // 403 api/account_restricted -> Disconnected(Restricted).
        server
            .state
            .lock()
            .unwrap()
            .send_email_replies
            .push_back(MockReply::Json(
                AxumStatusCode::FORBIDDEN,
                json!({
                    "object": "Error",
                    "type": "api/account_restricted",
                    "status": 403,
                    "detail": "Account restricted"
                }),
                vec![],
            ));
        assert!(matches!(
            client.v2_send_email(&make_email()).await,
            Err(ProviderCallError::Disconnected {
                account_status: AccountStatus::Restricted,
                http_status: 403,
                ref code,
                ..
            }) if code == "api/account_restricted"
        ));

        // 501 api/not_implemented, 405 provider/method_not_allowed, 403 provider/usage_limit_reached,
        // 422 provider/unprocessable_entity, and 302 redirect -> Permanent.
        for (status, err_type) in [
            (AxumStatusCode::NOT_IMPLEMENTED, "api/not_implemented"),
            (
                AxumStatusCode::METHOD_NOT_ALLOWED,
                "provider/method_not_allowed",
            ),
            (AxumStatusCode::FORBIDDEN, "provider/usage_limit_reached"),
            (
                AxumStatusCode::UNPROCESSABLE_ENTITY,
                "provider/unprocessable_entity",
            ),
        ] {
            server
                .state
                .lock()
                .unwrap()
                .send_email_replies
                .push_back(MockReply::Json(
                    status,
                    json!({
                        "object": "Error",
                        "type": err_type,
                        "status": status.as_u16(),
                        "detail": "Permanent error"
                    }),
                    vec![],
                ));
            assert!(matches!(
                client.v2_send_email(&make_email()).await,
                Err(ProviderCallError::Permanent {
                    http_status,
                    ref code,
                    ..
                }) if http_status == status.as_u16() && code == err_type
            ));
        }

        server
            .state
            .lock()
            .unwrap()
            .send_email_replies
            .push_back(MockReply::Redirect("https://evil.example.invalid/".into()));
        assert!(matches!(
            client.v2_send_email(&make_email()).await,
            Err(ProviderCallError::Permanent {
                http_status: 302,
                ref code,
                ..
            }) if code == "http/unexpected_redirect"
        ));
    }
}
