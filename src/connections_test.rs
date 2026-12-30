//! Unit and disposable-PostgreSQL tests for human-operated LinkedIn invitation management,
//! MCP connection status reads, and signed Unipile V2 `relation.new` webhook ingestion.
//! All fixtures are strictly fictional and run locally against loopback HTTP only.

use super::*;
use axum::http::HeaderValue;
use hmac::{Hmac, Mac};

type HmacSha256 = Hmac<Sha256>;

const TEST_RELATION_SECRET: &str = "fictional-unipile-relation-secret-01";
const WRONG_RELATION_SECRET: &str = "fictional-unipile-relation-secret-99";

fn sign_v2(secret: &str, timestamp: i64, raw_body: &[u8]) -> String {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(raw_body);
    let digest = hex::encode(mac.finalize().into_bytes());
    format!("t={timestamp},v0={digest}")
}

fn enabled_relation_config() -> RelationWebhookConfig {
    RelationWebhookConfig::parse(Some("1"), Some(TEST_RELATION_SECRET), Some("300")).unwrap()
}

fn signed_headers(secret: &str, ts: i64, raw_body: &[u8]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        "unipile-signature",
        HeaderValue::from_str(&sign_v2(secret, ts, raw_body)).unwrap(),
    );
    headers
}

struct WorkspaceFixture {
    db: PgPool,
    workspace_id: Uuid,
    owner: Actor,
    agent: Actor,
    readonly_agent: Actor,
}

impl WorkspaceFixture {
    async fn new(db: &PgPool, label: &str) -> Self {
        let workspace_id: Uuid =
            sqlx::query_scalar("INSERT INTO workspaces(name) VALUES($1) RETURNING id")
                .bind(label)
                .fetch_one(db)
                .await
                .unwrap();
        let owner = insert_actor(db, workspace_id, "Fictional Owner", true, true, "deny").await;
        let agent = insert_actor(db, workspace_id, "Fictional Agent", false, true, "review").await;
        let readonly_agent =
            insert_actor(db, workspace_id, "Readonly Agent", false, false, "deny").await;
        Self {
            db: db.clone(),
            workspace_id,
            owner,
            agent,
            readonly_agent,
        }
    }

    async fn exec(&self, actor: &Actor, name: &str, v: Value) -> Result<Value> {
        let mut tx = self.db.begin().await?;
        let out = run(&mut tx, actor, name, &v).await?;
        tx.commit().await?;
        Ok(out)
    }

    async fn create_contact(&self, name: &str, email_addr: &str, linkedin_address: &str) -> Value {
        let row: Value = sqlx::query_scalar(
            "INSERT INTO contacts(workspace_id, name, email, company, notes) \
             VALUES($1, $2, $3, 'Fictional Corp', '') \
             RETURNING jsonb_build_object('id', id, 'version', version)",
        )
        .bind(self.workspace_id)
        .bind(name)
        .bind(email_addr)
        .fetch_one(&self.db)
        .await
        .unwrap();
        let contact_id: Uuid = row["id"].as_str().unwrap().parse().unwrap();
        if !linkedin_address.is_empty() {
            sqlx::query(
                "INSERT INTO contact_addresses(workspace_id, contact_id, channel, address) \
                 VALUES($1, $2, 'linkedin', $3)",
            )
            .bind(self.workspace_id)
            .bind(contact_id)
            .bind(linkedin_address)
            .execute(&self.db)
            .await
            .unwrap();
        }
        row
    }

    async fn create_sender(&self, channel: &str, name: &str, address: &str) -> Uuid {
        sqlx::query_scalar(
            "INSERT INTO sender_accounts(workspace_id, name, channel, address, provider, enabled) \
             VALUES($1, $2, $3, $4, 'unipile', false) RETURNING id",
        )
        .bind(self.workspace_id)
        .bind(name)
        .bind(channel)
        .bind(address)
        .fetch_one(&self.db)
        .await
        .unwrap()
    }

    async fn bind_unipile_account(
        &self,
        sender_id: Uuid,
        provider_account_id: &str,
        provider_type: &str,
        disconnected: bool,
    ) {
        sqlx::query(
            "INSERT INTO unipile_accounts( \
                workspace_id, sender_id, provider_account_id, provider_type, status, provider_status, disconnected_at \
             ) VALUES($1, $2, $3, $4, $5, $6, CASE WHEN $7 THEN now() ELSE NULL END)",
        )
        .bind(self.workspace_id)
        .bind(sender_id)
        .bind(provider_account_id)
        .bind(provider_type)
        .bind(if disconnected { "disconnected" } else { "ok" })
        .bind(if disconnected { "DISCONNECTED" } else { "OK" })
        .bind(disconnected)
        .execute(&self.db)
        .await
        .unwrap();
    }
}

async fn insert_actor(
    db: &PgPool,
    workspace_id: Uuid,
    name: &str,
    human: bool,
    can_write: bool,
    send_mode: &str,
) -> Actor {
    sqlx::query_as(
        "INSERT INTO actors(workspace_id, name, key_hash, human, enabled, can_write, send_mode) \
         VALUES($1, $2, $3, $4, true, $5, $6) RETURNING *",
    )
    .bind(workspace_id)
    .bind(name)
    .bind(Uuid::new_v4().as_bytes().to_vec())
    .bind(human)
    .bind(can_write)
    .bind(send_mode)
    .fetch_one(db)
    .await
    .unwrap()
}

fn v2_relation_new_payload(
    event_id: Option<&str>,
    account_id: &str,
    member_id: &str,
    created_at: &str,
) -> Vec<u8> {
    let mut envelope = json!({
        "created_at": created_at,
        "account_id": account_id,
        "account_provider": "LINKEDIN",
        "account_name": "Fictional Owner Account",
        "application_id": "app_fictional_01",
        "application_production": false,
        "type": "relation.new",
        "payload": {
            "id": member_id,
            "provider_id": member_id,
            "public_identifier": "fictional-person-slug",
            "full_name": "Fictional Sensitive Name",
            "headline": "Confidential Fictional Headline",
            "email": "sensitive-profile@example.invalid",
            "profile_url": "https://www.linkedin.com/in/fictional-person-slug/",
            "picture_url": "https://example.invalid/avatar.jpg",
            "created_at": created_at
        }
    });
    if let Some(eid) = event_id {
        envelope["id"] = json!(eid);
    }
    serde_json::to_vec(&envelope).unwrap()
}

// ---------------------------------------------------------------------------
// Pure Unit Tests
// ---------------------------------------------------------------------------

#[test]
fn config_stays_disabled_unless_enabled_is_1_with_valid_secret() {
    for raw in [None, Some(""), Some("0"), Some("false")] {
        let cfg = RelationWebhookConfig::parse(raw, Some(TEST_RELATION_SECRET), None).unwrap();
        assert!(!cfg.is_active());
        assert!(!cfg.enabled);
        assert!(cfg.webhook_secret.is_none());
    }

    // Must literally require COMET_UNIPILE_RELATION_ENABLED=1.
    assert!(RelationWebhookConfig::parse(Some("true"), Some(TEST_RELATION_SECRET), None).is_err());
    assert!(RelationWebhookConfig::parse(Some("yes"), Some(TEST_RELATION_SECRET), None).is_err());

    // Missing, short, or control-character secrets fail closed.
    assert!(RelationWebhookConfig::parse(Some("1"), None, None).is_err());
    assert!(RelationWebhookConfig::parse(Some("1"), Some("too-short"), None).is_err());
    assert!(
        RelationWebhookConfig::parse(Some("1"), Some("line1\nline2-secret-value"), None).is_err()
    );
    assert!(RelationWebhookConfig::parse(Some("1"), Some("nul\0byte-secret-value"), None).is_err());

    // Skew bounds.
    assert!(
        RelationWebhookConfig::parse(Some("1"), Some(TEST_RELATION_SECRET), Some("0")).is_err()
    );
    assert!(
        RelationWebhookConfig::parse(Some("1"), Some(TEST_RELATION_SECRET), Some("86401")).is_err()
    );
    assert!(
        RelationWebhookConfig::parse(Some("1"), Some(TEST_RELATION_SECRET), Some("abc")).is_err()
    );

    let active =
        RelationWebhookConfig::parse(Some("1"), Some(TEST_RELATION_SECRET), Some("120")).unwrap();
    assert!(active.is_active());
    assert_eq!(active.max_skew_secs, 120);
    let debug = format!("{active:?}");
    assert!(debug.contains("[REDACTED]"));
    assert!(!debug.contains(TEST_RELATION_SECRET));
}

#[test]
fn canonical_member_id_and_linkedin_url_validation() {
    assert_eq!(
        canonicalize_linkedin_member_id("ACoAAAFictional01_a-B").as_deref(),
        Some("ACoAAAFictional01_a-B")
    );
    assert_eq!(
        canonicalize_linkedin_member_id("urn:li:fsd_profile:ACoAAAFictional01").as_deref(),
        Some("ACoAAAFictional01")
    );
    assert_eq!(
        canonicalize_linkedin_member_id("urn:li:fs_miniProfile:ACwAAAFictional02").as_deref(),
        Some("ACwAAAFictional02")
    );
    assert_eq!(
        canonicalize_linkedin_member_id("ADoAAAFictional03").as_deref(),
        Some("ADoAAAFictional03")
    );
    assert_eq!(
        canonicalize_linkedin_member_id("AEAAAFictional04").as_deref(),
        Some("AEAAAFictional04")
    );

    for bad in [
        "",
        "ACo",
        "acoAAAFictional01",
        "fictional-slug",
        "https://www.linkedin.com/in/fictional-slug/",
        "owner@example.invalid",
        "ACoAAA with space",
        "ACoAAA/traversal",
        "ACoAAA?x=1",
    ] {
        assert!(
            canonicalize_linkedin_member_id(bad).is_none(),
            "unexpectedly accepted {bad}"
        );
    }

    assert_eq!(
        normalize_linkedin_public_identifier("https://www.linkedin.com/in/fictional-alex/")
            .as_deref(),
        Some("fictional-alex")
    );
    assert_eq!(
        normalize_linkedin_public_identifier("https://linkedin.com/in/fictional.alex_1").as_deref(),
        Some("fictional.alex_1")
    );
    assert_eq!(
        normalize_linkedin_public_identifier("fictional-alex").as_deref(),
        Some("fictional-alex")
    );
    for bad in [
        "",
        "me",
        "ME",
        "../admin",
        ".hidden",
        "trailing.",
        "https://evil.example/in/fictional-alex",
        "http://www.linkedin.com/in/fictional-alex",
        "https://www.linkedin.com/in/fictional-alex?trk=1",
        "https://www.linkedin.com/company/fictional",
        "a/b",
    ] {
        assert!(
            normalize_linkedin_public_identifier(bad).is_none(),
            "unexpectedly accepted slug {bad}"
        );
    }

    assert_eq!(
        build_linkedin_profile_url("ACoAAAFictional01", Some("fictional-alex")),
        "https://www.linkedin.com/in/fictional-alex/"
    );
    assert_eq!(
        build_linkedin_profile_url("ACoAAAFictional01", None),
        "https://www.linkedin.com/in/ACoAAAFictional01/"
    );
}

#[test]
fn tools_exposes_only_mcp_tools_with_strict_schemas() {
    let list = tools();
    let names: Vec<&str> = list.iter().map(|t| t.name.as_ref()).collect();
    assert_eq!(
        names,
        vec!["linkedin_invitation_prepare", "linkedin_connection_list"]
    );
    for tool in &list {
        assert_eq!(
            tool.input_schema.get("additionalProperties"),
            Some(&Value::Bool(false))
        );
    }
    let prepare_schema = &list[0].input_schema;
    assert_eq!(prepare_schema["required"], json!(["request_id"]));
    let list_schema = &list[1].input_schema;
    assert_eq!(list_schema["required"], json!([]));
}

#[test]
fn parse_relation_webhook_enforces_v2_envelope_and_canonical_member_id() {
    let now = Utc::now();

    // Direct V2 payload with `id`.
    let raw = v2_relation_new_payload(
        Some("evt_01fictional"),
        "acc_li_01",
        "ACoAAAFictional01",
        "2031-03-04T09:00:00Z",
    );
    match parse_relation_webhook(&raw, now).unwrap() {
        ParsedRelationWebhook::RelationNew {
            provider_event_id,
            dedup_key,
            provider_account_id,
            canonical_member_id,
            ..
        } => {
            assert_eq!(provider_event_id.as_deref(), Some("evt_01fictional"));
            assert_eq!(dedup_key, "evt:evt_01fictional");
            assert_eq!(provider_account_id, "acc_li_01");
            assert_eq!(canonical_member_id, "ACoAAAFictional01");
        }
        other => panic!("expected RelationNew, got {other:?}"),
    }

    // Nested `payload.relation` with opaque relation id (`rel_...`) and canonical `member_id`.
    let nested = serde_json::to_vec(&json!({
        "id": "evt_02fictional",
        "account_id": "acc_li_01",
        "account_provider": "linkedin",
        "type": "relation.new",
        "payload": {
            "relation": {
                "id": "rel_01opaque",
                "member_id": "urn:li:fsd_profile:ACoAAAFictional02"
            }
        }
    }))
    .unwrap();
    match parse_relation_webhook(&nested, now).unwrap() {
        ParsedRelationWebhook::RelationNew {
            canonical_member_id,
            ..
        } => assert_eq!(canonical_member_id, "ACoAAAFictional02"),
        other => panic!("expected RelationNew, got {other:?}"),
    }

    // Non-relation V2 events are ignored cleanly.
    let follower = serde_json::to_vec(&json!({
        "id": "evt_03fictional",
        "account_id": "acc_li_01",
        "account_provider": "LINKEDIN",
        "type": "follower.new",
        "payload": {"id": "ACoAAAFictional01"}
    }))
    .unwrap();
    assert!(matches!(
        parse_relation_webhook(&follower, now).unwrap(),
        ParsedRelationWebhook::Ignored
    ));

    // Non-LinkedIn provider is ignored.
    let google = serde_json::to_vec(&json!({
        "id": "evt_04fictional",
        "account_id": "acc_g_01",
        "account_provider": "GOOGLE",
        "type": "relation.new",
        "payload": {"id": "ACoAAAFictional01"}
    }))
    .unwrap();
    assert!(matches!(
        parse_relation_webhook(&google, now).unwrap(),
        ParsedRelationWebhook::Ignored
    ));

    // Slug-only relation without canonical member ID fails closed as Ignored.
    let slug_only = serde_json::to_vec(&json!({
        "id": "evt_05fictional",
        "account_id": "acc_li_01",
        "account_provider": "LINKEDIN",
        "type": "relation.new",
        "payload": {
            "public_identifier": "fictional-person",
            "profile_url": "https://www.linkedin.com/in/fictional-person/",
            "full_name": "Fictional Person"
        }
    }))
    .unwrap();
    assert!(matches!(
        parse_relation_webhook(&slug_only, now).unwrap(),
        ParsedRelationWebhook::Ignored
    ));

    // Conflicting canonical member IDs fail closed as Ignored.
    let conflicting = serde_json::to_vec(&json!({
        "id": "evt_06fictional",
        "account_id": "acc_li_01",
        "account_provider": "LINKEDIN",
        "type": "relation.new",
        "payload": {
            "member_id": "ACoAAAFictional01",
            "provider_id": "ACoAAAFictional99"
        }
    }))
    .unwrap();
    assert!(matches!(
        parse_relation_webhook(&conflicting, now).unwrap(),
        ParsedRelationWebhook::Ignored
    ));

    // Legacy V1 flat format missing V2 `type`/`payload` returns 400 error.
    let legacy_v1 = serde_json::to_vec(&json!({
        "event": "new_relation",
        "account_id": "acc_li_01",
        "user_provider_id": "ACoAAAFictional01"
    }))
    .unwrap();
    assert!(parse_relation_webhook(&legacy_v1, now).is_err());
}

// ---------------------------------------------------------------------------
// Disposable PostgreSQL + Loopback HTTP Integration Tests
// ---------------------------------------------------------------------------

#[sqlx::test]
async fn prepare_revise_record_and_list_full_human_operated_lifecycle(db: PgPool) {
    let ws = WorkspaceFixture::new(&db, "Fictional Workspace A").await;
    let li_sender = ws
        .create_sender("linkedin", "Owner LinkedIn", "ACoAAAOwnerSender01")
        .await;
    let email_sender = ws
        .create_sender("email", "Owner Email", "owner@example.invalid")
        .await;
    let alice = ws
        .create_contact(
            "Fictional Alice",
            "alice@example.invalid",
            "ACoAAAAliceMember01",
        )
        .await;
    let bob = ws
        .create_contact("Fictional Bob", "bob@example.invalid", "ACoAAABobMember02")
        .await;

    // Readonly agent cannot prepare.
    let err = ws
        .exec(
            &ws.readonly_agent,
            "linkedin_invitation_prepare",
            json!({
                "contact_id": alice["id"],
                "contact_version": alice["version"],
                "sender_id": li_sender,
            }),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Write access denied"), "{err}");

    // Email sender is rejected.
    let err = ws
        .exec(
            &ws.agent,
            "linkedin_invitation_prepare",
            json!({
                "contact_id": alice["id"],
                "contact_version": alice["version"],
                "sender_id": email_sender,
            }),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("LinkedIn sender"), "{err}");

    // Stale contact version is rejected.
    let err = ws
        .exec(
            &ws.agent,
            "linkedin_invitation_prepare",
            json!({
                "contact_id": alice["id"],
                "contact_version": 99,
                "sender_id": li_sender,
            }),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Contact version changed"), "{err}");

    // Note draft over 300 characters is rejected.
    let err = ws
        .exec(
            &ws.agent,
            "linkedin_invitation_prepare",
            json!({
                "contact_id": alice["id"],
                "contact_version": alice["version"],
                "sender_id": li_sender,
                "note_draft": "a".repeat(301),
            }),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("300 characters"), "{err}");

    // Agent prepares invitation with manual drafts + public slug -> safe LinkedIn link.
    let prepared = ws
        .exec(
            &ws.agent,
            "linkedin_invitation_prepare",
            json!({
                "contact_id": alice["id"],
                "contact_version": alice["version"],
                "sender_id": li_sender,
                "public_identifier": "fictional-alice",
                "note_draft": "Hi Alice, enjoyed your fictional engineering post.",
                "message_draft": "Thanks for connecting — sharing the draft notes here.",
                "reason": "Met at fictional conference",
            }),
        )
        .await
        .unwrap();
    assert_eq!(prepared["status"], "prepared");
    assert_eq!(prepared["version"], 1);
    assert_eq!(prepared["canonical_member_id"], "ACoAAAAliceMember01");
    assert_eq!(
        prepared["linkedin_url"],
        "https://www.linkedin.com/in/fictional-alice/"
    );
    assert_eq!(prepared["manual_send_required"], true);
    assert_eq!(prepared["automated_send"], false);
    assert_eq!(prepared["connected"], false);
    assert_eq!(prepared["messaging_blocked"], true);
    let prep_event_id = prepared["event_id"].as_i64().unwrap();
    assert_eq!(prepared["timeline_event_ids"]["prepared"], prep_event_id);
    assert_eq!(prepared["timeline_event_ids"]["last"], prep_event_id);

    // Duplicate active preparation for the same sender + contact is refused.
    let dup = ws
        .exec(
            &ws.agent,
            "linkedin_invitation_prepare",
            json!({
                "contact_id": alice["id"],
                "contact_version": alice["version"],
                "sender_id": li_sender,
            }),
        )
        .await
        .unwrap_err();
    assert!(dup.to_string().contains("already exists"), "{dup}");

    // Agent revises prepared draft with optimistic concurrency.
    let revised = ws
        .exec(
            &ws.agent,
            "linkedin_invitation_prepare",
            json!({
                "id": prepared["id"],
                "version": 1,
                "note_draft": "Hi Alice — updated concise manual invite note.",
            }),
        )
        .await
        .unwrap();
    assert_eq!(revised["version"], 2);
    assert_eq!(
        revised["note_draft"],
        "Hi Alice — updated concise manual invite note."
    );
    assert!(revised["event_id"].as_i64().unwrap() > prep_event_id);

    // Agent CANNOT call human-only linkedin_invitation_record.
    let err = ws
        .exec(
            &ws.agent,
            "linkedin_invitation_record",
            json!({"id": revised["id"], "version": 2, "status": "sent"}),
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("Human authority required"),
        "{err}"
    );

    // Owner cannot mark a prepared (unsent) invitation declined.
    let err = ws
        .exec(
            &ws.owner,
            "linkedin_invitation_record",
            json!({"id": revised["id"], "version": 2, "status": "declined"}),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Only a sent invitation"), "{err}");

    // Owner records manual send.
    let sent = ws
        .exec(
            &ws.owner,
            "linkedin_invitation_record",
            json!({
                "id": revised["id"],
                "version": 2,
                "status": "sent",
                "note": "Sent manually in LinkedIn web",
            }),
        )
        .await
        .unwrap();
    assert_eq!(sent["status"], "sent");
    assert_eq!(sent["version"], 3);
    assert!(sent["sent_at"].is_string());
    let sent_event_id = sent["event_id"].as_i64().unwrap();
    assert_eq!(sent["timeline_event_ids"]["sent"], sent_event_id);

    // Agent cannot revise once sent.
    let err = ws
        .exec(
            &ws.agent,
            "linkedin_invitation_prepare",
            json!({"id": sent["id"], "version": 3, "note_draft": "Too late"}),
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("Only a prepared invitation"),
        "{err}"
    );

    // Owner manually records acceptance.
    let accepted = ws
        .exec(
            &ws.owner,
            "linkedin_invitation_record",
            json!({
                "id": sent["id"],
                "version": 3,
                "status": "accepted",
                "note": "Confirmed accepted in LinkedIn notifications",
            }),
        )
        .await
        .unwrap();
    assert_eq!(accepted["status"], "accepted");
    assert_eq!(accepted["version"], 4);
    assert_eq!(accepted["connected"], true);
    assert_eq!(accepted["messaging_blocked"], false);
    assert_eq!(accepted["accepted_source"], "owner_recorded");
    assert_eq!(
        accepted["timeline_event_ids"]["accepted"],
        accepted["event_id"]
    );

    // Terminal accepted state cannot transition again.
    let err = ws
        .exec(
            &ws.owner,
            "linkedin_invitation_record",
            json!({"id": accepted["id"], "version": 4, "status": "cancelled"}),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("already accepted"), "{err}");

    // Prepare Bob, cancel, then re-prepare, send, decline, and verify fresh prepare is allowed.
    let bob_p1 = ws
        .exec(
            &ws.agent,
            "linkedin_invitation_prepare",
            json!({
                "contact_id": bob["id"],
                "contact_version": bob["version"],
                "sender_id": li_sender,
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        bob_p1["linkedin_url"],
        "https://www.linkedin.com/in/ACoAAABobMember02/"
    );
    let bob_cancelled = ws
        .exec(
            &ws.owner,
            "linkedin_invitation_record",
            json!({"id": bob_p1["id"], "version": 1, "status": "cancelled"}),
        )
        .await
        .unwrap();
    assert_eq!(bob_cancelled["status"], "cancelled");
    assert!(bob_cancelled["decided_at"].is_string());
    assert!(bob_cancelled["timeline_event_ids"]["outcome"].is_i64());

    let bob_p2 = ws
        .exec(
            &ws.agent,
            "linkedin_invitation_prepare",
            json!({
                "contact_id": bob["id"],
                "contact_version": bob["version"],
                "sender_id": li_sender,
            }),
        )
        .await
        .unwrap();
    let bob_sent = ws
        .exec(
            &ws.owner,
            "linkedin_invitation_record",
            json!({"id": bob_p2["id"], "version": 1, "status": "sent"}),
        )
        .await
        .unwrap();
    let bob_declined = ws
        .exec(
            &ws.owner,
            "linkedin_invitation_record",
            json!({"id": bob_sent["id"], "version": 2, "status": "declined"}),
        )
        .await
        .unwrap();
    assert_eq!(bob_declined["status"], "declined");

    // MCP read: filtering and pagination.
    let accepted_only = ws
        .exec(
            &ws.readonly_agent,
            "linkedin_connection_list",
            json!({"status": "accepted"}),
        )
        .await
        .unwrap();
    assert_eq!(accepted_only["automated_invitations"], false);
    assert_eq!(accepted_only["connections"].as_array().unwrap().len(), 1);
    assert_eq!(accepted_only["connections"][0]["id"], accepted["id"]);

    let page1 = ws
        .exec(
            &ws.readonly_agent,
            "linkedin_connection_list",
            json!({"limit": 2}),
        )
        .await
        .unwrap();
    assert_eq!(page1["connections"].as_array().unwrap().len(), 2);
    let page2 = ws
        .exec(
            &ws.readonly_agent,
            "linkedin_connection_list",
            json!({"limit": 2, "after_id": page1["after_id"]}),
        )
        .await
        .unwrap();
    assert_eq!(page2["connections"].as_array().unwrap().len(), 1);
    let page3 = ws
        .exec(
            &ws.readonly_agent,
            "linkedin_connection_list",
            json!({"limit": 2, "after_id": page2["after_id"]}),
        )
        .await
        .unwrap();
    assert!(page3["connections"].as_array().unwrap().is_empty());
}

#[sqlx::test]
async fn prepare_with_profile_url_requires_canonical_member_id_and_rejects_mismatch(db: PgPool) {
    let ws = WorkspaceFixture::new(&db, "Fictional URL Workspace").await;
    let sender = ws
        .create_sender("linkedin", "Owner LinkedIn", "ACoAAAOwnerSender02")
        .await;
    let maya = ws
        .create_contact(
            "Fictional Maya",
            "maya@example.invalid",
            "https://www.linkedin.com/in/fictional-maya/",
        )
        .await;
    let kai = ws
        .create_contact("Fictional Kai", "kai@example.invalid", "ACoAAAKaiMember01")
        .await;

    // Profile URL without explicit canonical member_id fails closed.
    let err = ws
        .exec(
            &ws.agent,
            "linkedin_invitation_prepare",
            json!({
                "contact_id": maya["id"],
                "contact_version": maya["version"],
                "sender_id": sender,
            }),
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("canonical LinkedIn member_id"),
        "{err}"
    );

    // Profile URL with mismatched public_identifier fails closed.
    let err = ws
        .exec(
            &ws.agent,
            "linkedin_invitation_prepare",
            json!({
                "contact_id": maya["id"],
                "contact_version": maya["version"],
                "sender_id": sender,
                "member_id": "ACoAAAMayaMember01",
                "public_identifier": "different-slug",
            }),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("does not match"), "{err}");

    // Profile URL with valid canonical member_id succeeds and builds clean slug link.
    let maya_inv = ws
        .exec(
            &ws.agent,
            "linkedin_invitation_prepare",
            json!({
                "contact_id": maya["id"],
                "contact_version": maya["version"],
                "sender_id": sender,
                "member_id": "urn:li:fsd_profile:ACoAAAMayaMember01",
            }),
        )
        .await
        .unwrap();
    assert_eq!(maya_inv["canonical_member_id"], "ACoAAAMayaMember01");
    assert_eq!(maya_inv["public_identifier"], "fictional-maya");
    assert_eq!(
        maya_inv["linkedin_url"],
        "https://www.linkedin.com/in/fictional-maya/"
    );

    // Canonical stored address with conflicting supplied member_id fails closed.
    let err = ws
        .exec(
            &ws.agent,
            "linkedin_invitation_prepare",
            json!({
                "contact_id": kai["id"],
                "contact_version": kai["version"],
                "sender_id": sender,
                "member_id": "ACoAAAOtherMember99",
            }),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("does not match"), "{err}");
}

#[sqlx::test]
async fn signed_v2_relation_webhook_accepts_matching_sent_invitation_and_dedupes(db: PgPool) {
    let ws = WorkspaceFixture::new(&db, "Fictional Webhook Workspace").await;
    let sender = ws
        .create_sender("linkedin", "Owner LinkedIn", "ACoAAAOwnerSender03")
        .await;
    ws.bind_unipile_account(sender, "acc_li_fictional_01", "LINKEDIN", false)
        .await;
    let target = ws
        .create_contact(
            "Fictional Target",
            "target@example.invalid",
            "ACoAAATargetMember01",
        )
        .await;
    let manual_target = ws
        .create_contact(
            "Fictional Manual Target",
            "manual@example.invalid",
            "ACoAAAManualMember02",
        )
        .await;

    let prep = ws
        .exec(
            &ws.agent,
            "linkedin_invitation_prepare",
            json!({
                "contact_id": target["id"],
                "contact_version": target["version"],
                "sender_id": sender,
                "note_draft": "Fictional manual note",
                "message_draft": "Fictional post-accept message draft",
            }),
        )
        .await
        .unwrap();
    let sent = ws
        .exec(
            &ws.owner,
            "linkedin_invitation_record",
            json!({"id": prep["id"], "version": 1, "status": "sent"}),
        )
        .await
        .unwrap();

    // Disabled config fails closed with 503.
    let now = Utc::now();
    let raw = v2_relation_new_payload(
        Some("evt_01fictional_accept"),
        "acc_li_fictional_01",
        "ACoAAATargetMember01",
        "2031-03-04T12:00:00Z",
    );
    let headers = signed_headers(TEST_RELATION_SECRET, now.timestamp(), &raw);
    let disabled_reply =
        ingest_relation_webhook(&db, &RelationWebhookConfig::disabled(), &headers, &raw, now).await;
    assert_eq!(disabled_reply.status, StatusCode::SERVICE_UNAVAILABLE);

    let cfg = enabled_relation_config();

    // Missing signature -> 401.
    let missing_sig = ingest_relation_webhook(&db, &cfg, &HeaderMap::new(), &raw, now).await;
    assert_eq!(missing_sig.status, StatusCode::UNAUTHORIZED);

    // Wrong secret -> 401.
    let wrong_hdrs = signed_headers(WRONG_RELATION_SECRET, now.timestamp(), &raw);
    let wrong_sig = ingest_relation_webhook(&db, &cfg, &wrong_hdrs, &raw, now).await;
    assert_eq!(wrong_sig.status, StatusCode::UNAUTHORIZED);

    // Stale timestamp outside skew window -> 401.
    let stale_hdrs = signed_headers(TEST_RELATION_SECRET, now.timestamp() - 600, &raw);
    let stale_sig = ingest_relation_webhook(&db, &cfg, &stale_hdrs, &raw, now).await;
    assert_eq!(stale_sig.status, StatusCode::UNAUTHORIZED);

    // Duplicate unipile-signature header -> 401.
    let mut dup_hdrs = signed_headers(TEST_RELATION_SECRET, now.timestamp(), &raw);
    dup_hdrs.append(
        "unipile-signature",
        HeaderValue::from_str(&sign_v2(TEST_RELATION_SECRET, now.timestamp(), &raw)).unwrap(),
    );
    let dup_sig = ingest_relation_webhook(&db, &cfg, &dup_hdrs, &raw, now).await;
    assert_eq!(dup_sig.status, StatusCode::UNAUTHORIZED);

    // Real loopback HTTP test against router_with_config(db, cfg).
    let app = router_with_config(db.clone(), cfg.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let url = format!("http://{addr}/webhooks/unipile/relations");

    // Oversized body (> 256 KiB) -> 413 Payload Too Large.
    let oversized = vec![b' '; MAX_BODY_BYTES + 128];
    let resp_413 = client
        .post(&url)
        .header("content-type", "application/json")
        .header(
            "unipile-signature",
            sign_v2(TEST_RELATION_SECRET, Utc::now().timestamp(), &oversized),
        )
        .body(oversized)
        .send()
        .await
        .unwrap();
    assert_eq!(resp_413.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);

    // Valid signed V2 relation.new -> 200 processed, transitions sent -> accepted.
    let http_ts = Utc::now().timestamp();
    let resp = client
        .post(&url)
        .header("content-type", "application/json")
        .header(
            "unipile-signature",
            sign_v2(TEST_RELATION_SECRET, http_ts, &raw),
        )
        .body(raw.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let resp_body: Value = resp.json().await.unwrap();
    assert_eq!(resp_body, json!({"ok": true, "outcome": "processed"}));

    // Exact retry with same provider event ID -> 200 duplicate.
    let retry_resp = client
        .post(&url)
        .header("content-type", "application/json")
        .header(
            "unipile-signature",
            sign_v2(TEST_RELATION_SECRET, Utc::now().timestamp(), &raw),
        )
        .body(raw)
        .send()
        .await
        .unwrap();
    assert_eq!(retry_resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        retry_resp.json::<Value>().await.unwrap(),
        json!({"ok": true, "outcome": "duplicate"})
    );

    // Second distinct event ID for the same already-accepted invitation -> 200 duplicate, no extra CRM event.
    let raw_second = v2_relation_new_payload(
        Some("evt_02fictional_repeat"),
        "acc_li_fictional_01",
        "ACoAAATargetMember01",
        "2031-03-04T12:05:00Z",
    );
    let second_resp = client
        .post(&url)
        .header("content-type", "application/json")
        .header(
            "unipile-signature",
            sign_v2(TEST_RELATION_SECRET, Utc::now().timestamp(), &raw_second),
        )
        .body(raw_second)
        .send()
        .await
        .unwrap();
    assert_eq!(second_resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        second_resp.json::<Value>().await.unwrap(),
        json!({"ok": true, "outcome": "duplicate"})
    );

    server.abort();

    // Verify invitation state, timeline event IDs, and zero profile PII retention.
    let listed = ws
        .exec(
            &ws.agent,
            "linkedin_connection_list",
            json!({"contact_id": target["id"]}),
        )
        .await
        .unwrap();
    let item = &listed["connections"][0];
    assert_eq!(item["id"], sent["id"]);
    assert_eq!(item["status"], "accepted");
    assert_eq!(item["connected"], true);
    assert_eq!(item["messaging_blocked"], false);
    assert_eq!(item["version"], 3);
    assert_eq!(item["accepted_source"], "unipile_webhook");
    assert_eq!(item["accepted_provider_event_id"], "evt_01fictional_accept");
    assert!(item["timeline_event_ids"]["accepted"].is_i64());

    // Exactly one linkedin.invitation_accepted event in timeline, authored by disabled system actor.
    let accept_events: Vec<(i64, Value, String, bool, bool)> = sqlx::query_as(
        "SELECT e.id, e.detail, a.name, a.human, a.enabled \
         FROM events e JOIN actors a ON a.id = e.actor_id \
         WHERE e.workspace_id = $1 AND e.contact_id = $2 AND e.kind = 'linkedin.invitation_accepted'",
    )
    .bind(ws.workspace_id)
    .bind(target["id"].as_str().unwrap().parse::<Uuid>().unwrap())
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(accept_events.len(), 1);
    let (ev_id, ev_detail, actor_name, actor_human, actor_enabled) = &accept_events[0];
    assert_eq!(
        *ev_id,
        item["timeline_event_ids"]["accepted"].as_i64().unwrap()
    );
    assert_eq!(actor_name, "Unipile relations");
    assert!(*actor_human);
    assert!(!*actor_enabled);
    let detail_str = ev_detail.to_string();
    assert!(!detail_str.contains("Fictional Sensitive Name"));
    assert!(!detail_str.contains("Confidential Fictional Headline"));
    assert!(!detail_str.contains("sensitive-profile@example.invalid"));
    assert!(!detail_str.contains("avatar.jpg"));

    // Late webhook after owner-recorded acceptance returns duplicate and preserves owner_recorded.
    let m_prep = ws
        .exec(
            &ws.agent,
            "linkedin_invitation_prepare",
            json!({
                "contact_id": manual_target["id"],
                "contact_version": manual_target["version"],
                "sender_id": sender,
            }),
        )
        .await
        .unwrap();
    let m_acc = ws
        .exec(
            &ws.owner,
            "linkedin_invitation_record",
            json!({"id": m_prep["id"], "version": 1, "status": "accepted"}),
        )
        .await
        .unwrap();
    let late_raw = v2_relation_new_payload(
        Some("evt_03fictional_late"),
        "acc_li_fictional_01",
        "ACoAAAManualMember02",
        "2031-03-04T15:00:00Z",
    );
    let late_hdrs = signed_headers(TEST_RELATION_SECRET, now.timestamp(), &late_raw);
    let late_reply = ingest_relation_webhook(&db, &cfg, &late_hdrs, &late_raw, now).await;
    assert_eq!(late_reply.status, StatusCode::OK);
    assert_eq!(late_reply.body["outcome"], "duplicate");

    let m_listed = ws
        .exec(
            &ws.agent,
            "linkedin_connection_list",
            json!({"contact_id": manual_target["id"]}),
        )
        .await
        .unwrap();
    assert_eq!(m_listed["connections"][0]["id"], m_acc["id"]);
    assert_eq!(m_listed["connections"][0]["version"], 2);
    assert_eq!(
        m_listed["connections"][0]["accepted_source"],
        "owner_recorded"
    );
}

#[sqlx::test]
async fn relation_webhook_enforces_workspace_sender_status_canonical_id_and_zero_unrelated_retention(
    db: PgPool,
) {
    let ws_a = WorkspaceFixture::new(&db, "Fictional Workspace A").await;
    let ws_b = WorkspaceFixture::new(&db, "Fictional Workspace B").await;

    let sender_a1 = ws_a
        .create_sender("linkedin", "A Sender 1", "ACoAAAAOwner1")
        .await;
    let sender_a2 = ws_a
        .create_sender("linkedin", "A Sender 2", "ACoAAAAOwner2")
        .await;
    let sender_a_disc = ws_a
        .create_sender("linkedin", "A Disconnected", "ACoAAAAOwner3")
        .await;
    let sender_b1 = ws_b
        .create_sender("linkedin", "B Sender 1", "ACoAAABOwner1")
        .await;

    ws_a.bind_unipile_account(sender_a1, "acc_a1", "LINKEDIN", false)
        .await;
    ws_a.bind_unipile_account(sender_a2, "acc_a2", "LINKEDIN", false)
        .await;
    ws_a.bind_unipile_account(sender_a_disc, "acc_a_disc", "LINKEDIN", true)
        .await;
    ws_b.bind_unipile_account(sender_b1, "acc_b1", "LINKEDIN", false)
        .await;

    let contact_sent = ws_a
        .create_contact("Sent Target", "sent@example.invalid", "ACoAAASent01")
        .await;
    let contact_prep = ws_a
        .create_contact("Prep Target", "prep@example.invalid", "ACoAAAPrep02")
        .await;
    let contact_canc = ws_a
        .create_contact("Canc Target", "canc@example.invalid", "ACoAAACanc03")
        .await;
    let contact_disc = ws_a
        .create_contact("Disc Target", "disc@example.invalid", "ACoAAADisc04")
        .await;

    // 1. Sent invitation on sender_a1.
    let inv_sent = ws_a
        .exec(
            &ws_a.agent,
            "linkedin_invitation_prepare",
            json!({
                "contact_id": contact_sent["id"],
                "contact_version": contact_sent["version"],
                "sender_id": sender_a1,
                "public_identifier": "sent-target-slug",
            }),
        )
        .await
        .unwrap();
    ws_a.exec(
        &ws_a.owner,
        "linkedin_invitation_record",
        json!({"id": inv_sent["id"], "version": 1, "status": "sent"}),
    )
    .await
    .unwrap();

    // 2. Prepared-only (unsent) invitation on sender_a1.
    ws_a.exec(
        &ws_a.agent,
        "linkedin_invitation_prepare",
        json!({
            "contact_id": contact_prep["id"],
            "contact_version": contact_prep["version"],
            "sender_id": sender_a1,
        }),
    )
    .await
    .unwrap();

    // 3. Cancelled invitation on sender_a1.
    let inv_canc = ws_a
        .exec(
            &ws_a.agent,
            "linkedin_invitation_prepare",
            json!({
                "contact_id": contact_canc["id"],
                "contact_version": contact_canc["version"],
                "sender_id": sender_a1,
            }),
        )
        .await
        .unwrap();
    ws_a.exec(
        &ws_a.owner,
        "linkedin_invitation_record",
        json!({"id": inv_canc["id"], "version": 1, "status": "cancelled"}),
    )
    .await
    .unwrap();

    // 4. Sent invitation on disconnected sender_a_disc.
    let inv_disc = ws_a
        .exec(
            &ws_a.agent,
            "linkedin_invitation_prepare",
            json!({
                "contact_id": contact_disc["id"],
                "contact_version": contact_disc["version"],
                "sender_id": sender_a_disc,
            }),
        )
        .await
        .unwrap();
    ws_a.exec(
        &ws_a.owner,
        "linkedin_invitation_record",
        json!({"id": inv_disc["id"], "version": 1, "status": "sent"}),
    )
    .await
    .unwrap();

    let cfg = enabled_relation_config();
    let now = Utc::now();

    let before_contacts: i64 = sqlx::query_scalar("SELECT count(*) FROM contacts")
        .fetch_one(&db)
        .await
        .unwrap();
    let before_events: i64 = sqlx::query_scalar("SELECT count(*) FROM events")
        .fetch_one(&db)
        .await
        .unwrap();
    let before_rel_events: i64 =
        sqlx::query_scalar("SELECT count(*) FROM linkedin_relation_events")
            .fetch_one(&db)
            .await
            .unwrap();

    // A. Cross-workspace spoof (Workspace B account trying to accept Workspace A's invitation,
    //    even with spoofed workspace_id and sender_id in payload).
    let cross_ws = serde_json::to_vec(&json!({
        "id": "evt_cross_ws",
        "account_id": "acc_b1",
        "account_provider": "LINKEDIN",
        "workspace_id": ws_a.workspace_id,
        "sender_id": sender_a1,
        "type": "relation.new",
        "payload": {"id": "ACoAAASent01"}
    }))
    .unwrap();
    let r = ingest_relation_webhook(
        &db,
        &cfg,
        &signed_headers(TEST_RELATION_SECRET, now.timestamp(), &cross_ws),
        &cross_ws,
        now,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["outcome"], "unmatched");

    // B. Same-workspace wrong sender account (sender_a2 cannot accept sender_a1's invitation).
    let wrong_sender = v2_relation_new_payload(
        Some("evt_wrong_sender"),
        "acc_a2",
        "ACoAAASent01",
        "2031-03-04T12:00:00Z",
    );
    let r = ingest_relation_webhook(
        &db,
        &cfg,
        &signed_headers(TEST_RELATION_SECRET, now.timestamp(), &wrong_sender),
        &wrong_sender,
        now,
    )
    .await;
    assert_eq!(r.body["outcome"], "unmatched");

    // C. Disconnected account cannot accept.
    let disc = v2_relation_new_payload(
        Some("evt_disc"),
        "acc_a_disc",
        "ACoAAADisc04",
        "2031-03-04T12:00:00Z",
    );
    let r = ingest_relation_webhook(
        &db,
        &cfg,
        &signed_headers(TEST_RELATION_SECRET, now.timestamp(), &disc),
        &disc,
        now,
    )
    .await;
    assert_eq!(r.body["outcome"], "unmatched");

    // D. Unsent prepared invitation is NOT auto-accepted.
    let prep_only = v2_relation_new_payload(
        Some("evt_prep"),
        "acc_a1",
        "ACoAAAPrep02",
        "2031-03-04T12:00:00Z",
    );
    let r = ingest_relation_webhook(
        &db,
        &cfg,
        &signed_headers(TEST_RELATION_SECRET, now.timestamp(), &prep_only),
        &prep_only,
        now,
    )
    .await;
    assert_eq!(r.body["outcome"], "unmatched");

    // E. Cancelled invitation is NOT matched.
    let canc_ev = v2_relation_new_payload(
        Some("evt_canc"),
        "acc_a1",
        "ACoAAACanc03",
        "2031-03-04T12:00:00Z",
    );
    let r = ingest_relation_webhook(
        &db,
        &cfg,
        &signed_headers(TEST_RELATION_SECRET, now.timestamp(), &canc_ev),
        &canc_ev,
        now,
    )
    .await;
    assert_eq!(r.body["outcome"], "unmatched");

    // F. Slug-only payload matching public_identifier without canonical member ID -> ignored.
    let slug_payload = serde_json::to_vec(&json!({
        "id": "evt_slug_only",
        "account_id": "acc_a1",
        "account_provider": "LINKEDIN",
        "type": "relation.new",
        "payload": {
            "public_identifier": "sent-target-slug",
            "profile_url": "https://www.linkedin.com/in/sent-target-slug/",
            "full_name": "Sent Target"
        }
    }))
    .unwrap();
    let r = ingest_relation_webhook(
        &db,
        &cfg,
        &signed_headers(TEST_RELATION_SECRET, now.timestamp(), &slug_payload),
        &slug_payload,
        now,
    )
    .await;
    assert_eq!(r.body["outcome"], "ignored");

    // G. Completely unrelated stranger profile -> unmatched with ZERO DB retention.
    let unrelated = v2_relation_new_payload(
        Some("evt_unrelated"),
        "acc_a1",
        "ACoAAAUnrelated999",
        "2031-03-04T12:00:00Z",
    );
    let r = ingest_relation_webhook(
        &db,
        &cfg,
        &signed_headers(TEST_RELATION_SECRET, now.timestamp(), &unrelated),
        &unrelated,
        now,
    )
    .await;
    assert_eq!(r.body["outcome"], "unmatched");

    // Verify ZERO unrelated data was persisted anywhere.
    let after_contacts: i64 = sqlx::query_scalar("SELECT count(*) FROM contacts")
        .fetch_one(&db)
        .await
        .unwrap();
    let after_events: i64 = sqlx::query_scalar("SELECT count(*) FROM events")
        .fetch_one(&db)
        .await
        .unwrap();
    let after_rel_events: i64 = sqlx::query_scalar("SELECT count(*) FROM linkedin_relation_events")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(after_contacts, before_contacts);
    assert_eq!(after_events, before_events);
    assert_eq!(after_rel_events, before_rel_events);
    assert_eq!(after_rel_events, 0);

    // Confirm sent invitation is STILL 'sent' (untouched by every mismatched/spoofed call).
    let listed = ws_a
        .exec(
            &ws_a.agent,
            "linkedin_connection_list",
            json!({"contact_id": contact_sent["id"]}),
        )
        .await
        .unwrap();
    assert_eq!(listed["connections"][0]["status"], "sent");
}

#[sqlx::test]
async fn suppression_and_opt_out_are_enforced_across_prepare_record_webhook_and_list(db: PgPool) {
    let ws = WorkspaceFixture::new(&db, "Fictional Suppression Workspace").await;
    let sender = ws
        .create_sender("linkedin", "Owner LinkedIn", "ACoAAAOwnerSupp01")
        .await;
    ws.bind_unipile_account(sender, "acc_li_supp_01", "LINKEDIN", false)
        .await;

    let c_suppressed = ws
        .create_contact("Suppressed Person", "supp@example.invalid", "ACoAAASupp01")
        .await;
    let c_guard = ws
        .create_contact("Guard OptOut", "guard@example.invalid", "ACoAAAGuard02")
        .await;
    let c_sub = ws
        .create_contact("Sub OptOut", "sub@example.invalid", "ACoAAASub03")
        .await;

    // Prepare + send all three while eligible.
    let mut sent_invs = Vec::new();
    for contact in [&c_suppressed, &c_guard, &c_sub] {
        let prep = ws
            .exec(
                &ws.agent,
                "linkedin_invitation_prepare",
                json!({
                    "contact_id": contact["id"],
                    "contact_version": contact["version"],
                    "sender_id": sender,
                }),
            )
            .await
            .unwrap();
        let sent = ws
            .exec(
                &ws.owner,
                "linkedin_invitation_record",
                json!({"id": prep["id"], "version": 1, "status": "sent"}),
            )
            .await
            .unwrap();
        sent_invs.push(sent);
    }

    // 1. Suppress c_suppressed directly on contacts.
    let supp_id: Uuid = c_suppressed["id"].as_str().unwrap().parse().unwrap();
    sqlx::query("UPDATE contacts SET suppressed = true, version = version + 1 WHERE workspace_id = $1 AND id = $2")
        .bind(ws.workspace_id)
        .bind(supp_id)
        .execute(&db)
        .await
        .unwrap();

    // 2. Add active opt-out dispatch guard on c_guard.
    let guard_id: Uuid = c_guard["id"].as_str().unwrap().parse().unwrap();
    let dummy_inbound_id: Uuid = sqlx::query_scalar(
        "INSERT INTO inbound_events( \
            dedup_key, provider_account_id, channel, event_kind, workspace_id, sender_id, \
            contact_id, occurred_at, opt_out, opt_out_reason, association_status, raw_payload \
         ) VALUES('test:guard', 'acc_li_supp_01', 'linkedin', 'opt_out', $1, $2, $3, now(), true, 'stop', 'matched', '{}'::jsonb) \
         RETURNING id",
    )
    .bind(ws.workspace_id)
    .bind(sender)
    .bind(guard_id)
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO dispatch_guards( \
            workspace_id, contact_id, channel, reason, contact_version, inbound_event_id, occurred_at, active \
         ) VALUES($1, $2, 'all', 'opt_out', 1, $3, now(), true)",
    )
    .bind(ws.workspace_id)
    .bind(guard_id)
    .bind(dummy_inbound_id)
    .execute(&db)
    .await
    .unwrap();

    // 3. Add explicit newsletter/topic opt-out row on c_sub.
    let sub_id: Uuid = c_sub["id"].as_str().unwrap().parse().unwrap();
    sqlx::query(
        "INSERT INTO subscriptions(workspace_id, contact_id, topic, subscribed, evidence) \
         VALUES($1, $2, 'updates', false, 'Explicit opt-out')",
    )
    .bind(ws.workspace_id)
    .bind(sub_id)
    .execute(&db)
    .await
    .unwrap();

    // All three refuse owner manual `accepted` while suppressed/opted out.
    for inv in &sent_invs {
        let err = ws
            .exec(
                &ws.owner,
                "linkedin_invitation_record",
                json!({"id": inv["id"], "version": inv["version"], "status": "accepted"}),
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("suppressed") || err.to_string().contains("opt_out"),
            "{err}"
        );
    }

    // Signed V2 relation.new webhooks for all three do NOT transition to accepted and dedupe cleanly.
    let cfg = enabled_relation_config();
    let now = Utc::now();
    for (idx, member_id) in ["ACoAAASupp01", "ACoAAAGuard02", "ACoAAASub03"]
        .iter()
        .enumerate()
    {
        let eid = format!("evt_supp_{idx}");
        let raw = v2_relation_new_payload(
            Some(&eid),
            "acc_li_supp_01",
            member_id,
            "2031-03-04T16:00:00Z",
        );
        let hdrs = signed_headers(TEST_RELATION_SECRET, now.timestamp(), &raw);
        let first = ingest_relation_webhook(&db, &cfg, &hdrs, &raw, now).await;
        assert_eq!(first.status, StatusCode::OK);
        assert_eq!(first.body["outcome"], "ignored");

        let retry = ingest_relation_webhook(&db, &cfg, &hdrs, &raw, now).await;
        assert_eq!(retry.status, StatusCode::OK);
        assert_eq!(retry.body["outcome"], "duplicate");
    }

    // Verify all three remain 'sent', messaging_blocked=true, and audit events recorded.
    let listed = ws
        .exec(&ws.agent, "linkedin_connection_list", json!({}))
        .await
        .unwrap();
    let conns = listed["connections"].as_array().unwrap();
    assert_eq!(conns.len(), 3);
    for c in conns {
        assert_eq!(c["status"], "sent");
        assert_eq!(c["connected"], false);
        assert_eq!(c["messaging_blocked"], true);
        assert!(
            c["contact_suppressed"] == true || c["contact_opted_out"] == true,
            "{c}"
        );
    }

    let suppressed_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events \
         WHERE workspace_id = $1 AND kind = 'linkedin.invitation_acceptance_suppressed'",
    )
    .bind(ws.workspace_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(suppressed_events, 3);

    // Closing out via `cancelled` is still allowed for suppressed contacts, and re-preparing is refused.
    let cancelled = ws
        .exec(
            &ws.owner,
            "linkedin_invitation_record",
            json!({
                "id": sent_invs[0]["id"],
                "version": sent_invs[0]["version"],
                "status": "cancelled",
                "note": "Closed after suppression",
            }),
        )
        .await
        .unwrap();
    assert_eq!(cancelled["status"], "cancelled");

    let err = ws
        .exec(
            &ws.agent,
            "linkedin_invitation_prepare",
            json!({
                "contact_id": c_suppressed["id"],
                "contact_version": 2,
                "sender_id": sender,
            }),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("suppressed"), "{err}");

    // Fresh contact with opt-out also cannot be prepared.
    let c_fresh_optout = ws
        .create_contact("Fresh OptOut", "fresh@example.invalid", "ACoAAAFresh04")
        .await;
    let fresh_id: Uuid = c_fresh_optout["id"].as_str().unwrap().parse().unwrap();
    sqlx::query(
        "INSERT INTO subscriptions(workspace_id, contact_id, topic, subscribed, evidence) \
         VALUES($1, $2, 'general', false, 'Unsubscribed')",
    )
    .bind(ws.workspace_id)
    .bind(fresh_id)
    .execute(&db)
    .await
    .unwrap();
    let err = ws
        .exec(
            &ws.agent,
            "linkedin_invitation_prepare",
            json!({
                "contact_id": c_fresh_optout["id"],
                "contact_version": c_fresh_optout["version"],
                "sender_id": sender,
            }),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("opt_out"), "{err}");
}

#[sqlx::test]
async fn router_defaults_to_disabled_503_when_env_unset(db: PgPool) {
    let app = router(db);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let raw = v2_relation_new_payload(
        Some("evt_disabled_default"),
        "acc_li_fictional_01",
        "ACoAAATargetMember01",
        "2031-03-04T12:00:00Z",
    );
    let resp = client
        .post(format!("http://{addr}/webhooks/unipile/relations"))
        .header("content-type", "application/json")
        .header(
            "unipile-signature",
            sign_v2(TEST_RELATION_SECRET, Utc::now().timestamp(), &raw),
        )
        .body(raw)
        .send()
        .await
        .unwrap();
    server.abort();
    assert_eq!(resp.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        resp.json::<Value>().await.unwrap(),
        json!({"error": "Unipile relation webhook is disabled"})
    );
}
