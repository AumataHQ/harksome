//! Focused disposable-DB tests for official Unipile v2 webhook payloads, signature enforcement,
//! nested `email.new`, comma-separated / delivery-correlated `email.new.bounce`, and `message.new`.
use super::*;
use crate::{Actor, crm};
use axum::http::HeaderValue;

const TEST_V2_SECRET: &str = "fictional-unipile-v2-hmac-secret-1";
const TEST_V1_AUTH: &str = "fictional-unipile-v1-auth-token-01";

struct V2Fixture {
    db: PgPool,
    owner: Actor,
    agent: Actor,
}

impl V2Fixture {
    async fn new(db: &PgPool) -> Self {
        let w: Uuid =
            sqlx::query_scalar("INSERT INTO workspaces(name) VALUES('V2 Fictional') RETURNING id")
                .fetch_one(db)
                .await
                .unwrap();
        Self {
            db: db.clone(),
            owner: make_v2_actor(db, w, "Owner", true).await,
            agent: make_v2_actor(db, w, "Planner", false).await,
        }
    }

    async fn send(&self, a: &Actor, name: &str, mut v: Value) -> Result<Value> {
        let key = Uuid::new_v4().to_string();
        if !a.human {
            v["request_id"] = json!(key);
        }
        crm::run(&self.db, a, name, v, Some(&key)).await
    }

    async fn own(&self, name: &str, v: Value) -> Value {
        self.send(&self.owner, name, v).await.unwrap()
    }

    async fn ask(&self, name: &str, v: Value) -> Value {
        self.send(&self.agent, name, v).await.unwrap()
    }

    async fn person(&self, name: &str, email: &str) -> Value {
        self.ask("contact_create", json!({"name": name, "email": email}))
            .await
    }

    async fn sender(&self, channel: &str, address: &str) -> Value {
        self.own(
            "sender_save",
            json!({"name": format!("V2 {channel}"), "channel": channel, "address": address}),
        )
        .await
    }

    async fn campaign(&self, contacts: &[&Value]) -> Value {
        let ids: Vec<_> = contacts.iter().map(|c| &c["id"]).collect();
        let audience = self
            .ask(
                "audience_save",
                json!({"name": "V2 Pilot", "contact_ids": ids}),
            )
            .await;
        self.ask(
            "campaign_save",
            json!({"name": "V2 Spring", "audience_id": audience["id"], "status": "active"}),
        )
        .await
    }

    async fn approve(&self, plan: &Value) -> Value {
        self.own(
            "plan_decide",
            json!({"id": plan["id"], "version": plan["version"], "approve": true}),
        )
        .await
    }
}

async fn make_v2_actor(db: &PgPool, w: Uuid, name: &str, human: bool) -> Actor {
    sqlx::query_as(
        "INSERT INTO actors(workspace_id,name,key_hash,human,can_write,send_mode) VALUES($1,$2,$3,$4,true,$5) RETURNING *",
    )
    .bind(w)
    .bind(name)
    .bind(Uuid::new_v4().as_bytes().to_vec())
    .bind(human)
    .bind(if human { "deny" } else { "review" })
    .fetch_one(db)
    .await
    .unwrap()
}

async fn bind_v2_account(db: &PgPool, workspace_id: Uuid, sender: &Value, provider_id: &str) {
    let sender_id: Uuid = sender["id"].as_str().unwrap().parse().unwrap();
    sqlx::query(
        "INSERT INTO unipile_accounts(workspace_id, sender_id, provider_account_id, provider_type, status, provider_status) \
         VALUES($1, $2, $3, 'GOOGLE', 'ok', 'OK')",
    )
    .bind(workspace_id)
    .bind(sender_id)
    .bind(provider_id)
    .execute(db)
    .await
    .unwrap();
}

fn v2_hmac_config() -> InboundConfig {
    InboundConfig::parse_full_for_v2(
        Some("1"),
        Some("300"),
        Some("0"),
        Some(TEST_V2_SECRET),
        None,
        true,
    )
    .unwrap()
}

fn sign_v2(secret: &str, raw_body: &[u8], ts: DateTime<Utc>) -> HeaderMap {
    let t_str = ts.timestamp().to_string();
    let mac = hmac_sha256(secret.as_bytes(), &[t_str.as_bytes(), b".", raw_body]);
    let value = format!("t={t_str},v0={}", hex_encode(&mac));
    let mut headers = HeaderMap::new();
    headers.insert("unipile-signature", HeaderValue::from_str(&value).unwrap());
    headers
}

async fn deliver_v2(
    db: &PgPool,
    cfg: &InboundConfig,
    payload: &Value,
    now: DateTime<Utc>,
) -> WebhookResponse {
    let raw = serde_json::to_vec(payload).unwrap();
    let headers = sign_v2(cfg.webhook_secret.as_deref().unwrap(), &raw, now);
    ingest_webhook(db, cfg, &headers, &raw, now).await
}

#[test]
fn v2_config_requires_hmac_signature_while_v1_preserves_custom_auth() {
    // V1 allows static Unipile-Auth header alone.
    let v1_auth_only =
        InboundConfig::parse_full_for_v2(Some("1"), None, None, None, Some(TEST_V1_AUTH), false)
            .unwrap();
    assert!(v1_auth_only.is_active());

    // V2 rejects Unipile-Auth-only because V2 Webhook Endpoints only sign with `unipile-signature`.
    assert!(
        InboundConfig::parse_full_for_v2(Some("1"), None, None, None, Some(TEST_V1_AUTH), true)
            .is_err()
    );
    assert!(InboundConfig::parse_full_for_v2(Some("1"), None, None, None, None, true).is_err());

    // V2 accepts HMAC secret alone or combined with custom auth (no downgrade).
    let v2_hmac = InboundConfig::parse_full_for_v2(
        Some("1"),
        Some("300"),
        Some("0"),
        Some(TEST_V2_SECRET),
        None,
        true,
    )
    .unwrap();
    assert!(v2_hmac.is_active());
    assert!(v2_hmac.webhook_secret.is_some());

    // Disabled remains allowed even in V2 without secrets.
    let v2_off = InboundConfig::parse_full_for_v2(Some("0"), None, None, None, None, true).unwrap();
    assert!(!v2_off.is_active());
}

#[sqlx::test]
async fn duplicate_signature_and_auth_headers_fail_closed(db: PgPool) {
    let now = Utc::now();
    let cfg = v2_hmac_config();
    let payload = json!({
        "id": "evt_dup_hdr",
        "created_at": now.to_rfc3339(),
        "account_id": "acc_unknown",
        "account_provider": "linkedin",
        "type": "message.new",
        "payload": {
            "object": "Message",
            "id": "m_dup_1",
            "chat_id": "c_dup_1",
            "sender_id": "u_1",
            "is_sender": false,
            "is_event": false,
            "is_deleted": false,
            "text": "hello",
            "timestamp": now.to_rfc3339()
        }
    });
    let raw = serde_json::to_vec(&payload).unwrap();
    let mut headers = sign_v2(TEST_V2_SECRET, &raw, now);
    let sig_clone = headers.get("unipile-signature").unwrap().clone();
    headers.append("unipile-signature", sig_clone);

    let resp = ingest_webhook(&db, &cfg, &headers, &raw, now).await;
    assert_eq!(resp.status, StatusCode::UNAUTHORIZED);
}

#[sqlx::test]
async fn v2_nested_email_new_handles_inbox_opaque_folder_outbound_trash_and_opt_out(db: PgPool) {
    let f = V2Fixture::new(&db).await;
    let sender = f.sender("email", "desk@example.invalid").await;
    let c_reply = f.person("Priya", "priya@juniper.example").await;
    let c_outlook = f.person("Noor", "noor@juniper.example").await;
    let c_opt = f.person("Sam", "sam@juniper.example").await;
    bind_v2_account(&db, f.owner.workspace_id, &sender, "acc_v2_mail").await;

    let camp = f.campaign(&[&c_reply, &c_outlook, &c_opt]).await;
    let mut plans = Vec::new();
    for c in [&c_reply, &c_outlook, &c_opt] {
        let p = f
            .ask(
                "plan_save",
                json!({
                    "campaign_id": camp["id"],
                    "contact_id": c["id"],
                    "contact_version": c["version"],
                    "touches": [{"channel":"email","sender_id":sender["id"],"subject":"Intro","body":"Hello","due_at":"2031-03-04T10:00:00Z"}]
                }),
            )
            .await;
        f.approve(&p).await;
        plans.push(p);
    }

    let cfg = v2_hmac_config();
    let now = Utc::now();

    // 1. Official v2 `email.new` SENT echo (nested `payload.email` + `folder_id: "SENT"`):
    //    must be ignored_outbound and leave all plans active.
    let sent_echo = json!({
        "id": "evt_v2_sent_1",
        "created_at": now.to_rfc3339(),
        "account_id": "acc_v2_mail",
        "account_provider": "google",
        "account_name": "desk@example.invalid",
        "type": "email.new",
        "payload": {
            "folder_id": "SENT",
            "email": {
                "object": "Email",
                "id": "em_sent_1",
                "message_id": "<sent1@example.invalid>",
                "thread_id": "th_sent_1",
                "body": "<p>Reply STOP to unsubscribe</p>",
                "body_plain": "Reply STOP to unsubscribe",
                "snippet": "Reply STOP",
                "subject": "Intro",
                "headers": [{"name": "Message-ID", "value": "<sent1@example.invalid>"}],
                "from": [{"email": "desk@example.invalid", "display_name": "Desk"}],
                "to": [{"email": "priya@juniper.example", "display_name": "Priya"}],
                "cc": [],
                "bcc": [],
                "reply_to": [],
                "date": now.to_rfc3339(),
                "attachments": [],
                "folders": ["SENT"],
                "is_unread": false
            }
        }
    });
    assert_eq!(
        deliver_v2(&db, &cfg, &sent_echo, now).await.body["outcome"],
        "ignored"
    );
    assert_eq!(
        f.ask("plan_get", json!({"id": plans[0]["id"]})).await["status"],
        "active"
    );

    // 2. Official v2 `email.new` Trash upsert (email moved to Trash/Spam):
    //    must be ignored_event even when `from` is prospect and `to` is our sender.
    let trash_move = json!({
        "id": "evt_v2_trash_1",
        "created_at": now.to_rfc3339(),
        "account_id": "acc_v2_mail",
        "account_provider": "google",
        "type": "email.new",
        "payload": {
            "folder_id": "TRASH",
            "email": {
                "object": "Email",
                "id": "em_trash_1",
                "message_id": "<trash1@juniper.example>",
                "thread_id": "th_trash_1",
                "body": "<p>STOP</p>",
                "body_plain": "STOP",
                "snippet": "STOP",
                "subject": "Re: Intro",
                "headers": [],
                "from": [{"email": "priya@juniper.example", "display_name": "Priya"}],
                "to": [{"email": "desk@example.invalid", "display_name": "Desk"}],
                "cc": [],
                "bcc": [],
                "reply_to": [],
                "date": now.to_rfc3339(),
                "attachments": [],
                "folders": ["TRASH"],
                "is_unread": false
            }
        }
    });
    assert_eq!(
        deliver_v2(&db, &cfg, &trash_move, now).await.body["outcome"],
        "ignored"
    );
    assert_eq!(
        f.ask("plan_get", json!({"id": plans[0]["id"]})).await["status"],
        "active"
    );

    // 3. Official v2 `email.new` unknown direction (opaque Outlook folder_id, `to` does not
    //    contain our sender address): fails closed as `unknown_direction`, never stops plan.
    let unknown_dir = json!({
        "id": "evt_v2_unk_1",
        "created_at": now.to_rfc3339(),
        "account_id": "acc_v2_mail",
        "account_provider": "outlook",
        "type": "email.new",
        "payload": {
            "folder_id": "AQMkADAwATM0MDAAMS0opaque",
            "email": {
                "object": "Email",
                "id": "em_unk_1",
                "message_id": "<unk1@juniper.example>",
                "body": "<p>Ambiguous folder copy</p>",
                "body_plain": "Ambiguous folder copy",
                "snippet": "Ambiguous",
                "subject": "Fwd: Intro",
                "headers": [],
                "from": [{"email": "priya@juniper.example"}],
                "to": [{"email": "someone-else@other.example"}],
                "cc": [],
                "bcc": [],
                "reply_to": [],
                "date": now.to_rfc3339(),
                "attachments": [],
                "folders": ["AQMkADAwATM0MDAAMS0opaque"],
                "is_unread": true
            }
        }
    });
    assert_eq!(
        deliver_v2(&db, &cfg, &unknown_dir, now).await.body["outcome"],
        "unmatched"
    );
    assert_eq!(
        f.ask("plan_get", json!({"id": plans[0]["id"]})).await["status"],
        "active"
    );

    // 4. Official v2 Gmail `email.new` INBOX reply stops Priya's plan and deduplicates replays.
    let gmail_reply = json!({
        "id": "evt_v2_in_priya",
        "created_at": now.to_rfc3339(),
        "account_id": "acc_v2_mail",
        "account_provider": "google",
        "type": "email.new",
        "payload": {
            "folder_id": "INBOX",
            "email": {
                "object": "Email",
                "id": "em_priya_1",
                "message_id": "<priya1@juniper.example>",
                "thread_id": "th_priya_1",
                "body": "<p>Sounds great, let us talk Thursday.</p>",
                "body_plain": "Sounds great, let us talk Thursday.",
                "snippet": "Sounds great",
                "subject": "Re: Intro",
                "headers": [
                    {"name": "In-Reply-To", "value": "<sent1@example.invalid>"},
                    {"name": "Message-ID", "value": "<priya1@juniper.example>"}
                ],
                "from": [{"email": "priya@juniper.example", "display_name": "Priya"}],
                "to": [{"email": "desk@example.invalid", "display_name": "Desk"}],
                "cc": [],
                "bcc": [],
                "reply_to": [],
                "date": now.to_rfc3339(),
                "attachments": [],
                "folders": ["INBOX"],
                "is_unread": true
            }
        }
    });
    assert_eq!(
        deliver_v2(&db, &cfg, &gmail_reply, now).await.body["outcome"],
        "processed"
    );
    assert_eq!(
        deliver_v2(&db, &cfg, &gmail_reply, now).await.body["outcome"],
        "duplicate"
    );
    assert_eq!(
        f.ask("plan_get", json!({"id": plans[0]["id"]})).await["status"],
        "stopped"
    );

    // 5. Official v2 Outlook `email.new` with opaque folder_id, omitted `thread_id` (derived
    //    from RFC 822 `References` header), and `to` proving inbound direction stops Noor's plan.
    let outlook_reply = json!({
        "id": "evt_v2_in_noor",
        "created_at": now.to_rfc3339(),
        "account_id": "acc_v2_mail",
        "account_provider": "outlook",
        "type": "email.new",
        "payload": {
            "folder_id": "AQMkADAwATM0MDAAMS0inbox",
            "email": {
                "object": "Email",
                "id": "em_noor_1",
                "message_id": "<noor1@juniper.example>",
                "body": "<p>Interested, send details.</p>",
                "body_plain": "Interested, send details.",
                "snippet": "Interested",
                "subject": "Re: Intro",
                "headers": [
                    {"name": "References", "value": "<root-thread@example.invalid> <prev@example.invalid>"},
                    {"name": "In-Reply-To", "value": "<prev@example.invalid>"}
                ],
                "from": [{"email": "noor@juniper.example", "display_name": "Noor"}],
                "to": [{"email": "desk@example.invalid", "display_name": "Desk"}],
                "cc": [],
                "bcc": [],
                "reply_to": [],
                "date": now.to_rfc3339(),
                "attachments": [],
                "folders": ["AQMkADAwATM0MDAAMS0inbox"],
                "is_unread": true
            }
        }
    });
    assert_eq!(
        deliver_v2(&db, &cfg, &outlook_reply, now).await.body["outcome"],
        "processed"
    );
    assert_eq!(
        f.ask("plan_get", json!({"id": plans[1]["id"]})).await["status"],
        "stopped"
    );
    let stored_thread: String = sqlx::query_scalar(
        "SELECT provider_thread_id FROM inbound_events WHERE provider_event_id = 'evt_v2_in_noor'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(stored_thread, "<root-thread@example.invalid>");

    // 6. Official v2 HTML-only opt-out (`body_plain: ""`, `body` HTML) suppresses Sam and stops plan.
    let html_opt_out = json!({
        "id": "evt_v2_opt_sam",
        "created_at": now.to_rfc3339(),
        "account_id": "acc_v2_mail",
        "account_provider": "google",
        "type": "email.new",
        "payload": {
            "folder_id": "INBOX",
            "email": {
                "object": "Email",
                "id": "em_sam_1",
                "message_id": "<sam1@juniper.example>",
                "thread_id": "th_sam_1",
                "body": "<div>Please don&#8217;t email me again.</div><blockquote><p>Prior outreach</p></blockquote>",
                "body_plain": "",
                "snippet": "Please don't email me again.",
                "subject": "Re: Intro",
                "headers": [],
                "from": [{"email": "sam@juniper.example", "display_name": "Sam"}],
                "to": [{"email": "desk@example.invalid", "display_name": "Desk"}],
                "cc": [],
                "bcc": [],
                "reply_to": [],
                "date": now.to_rfc3339(),
                "attachments": [],
                "folders": ["INBOX"],
                "is_unread": true
            }
        }
    });
    assert_eq!(
        deliver_v2(&db, &cfg, &html_opt_out, now).await.body["outcome"],
        "processed"
    );
    assert_eq!(
        f.ask("plan_get", json!({"id": plans[2]["id"]})).await["status"],
        "stopped"
    );
    let sam_suppressed: bool =
        sqlx::query_scalar("SELECT suppressed FROM contacts WHERE email = 'sam@juniper.example'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(sam_suppressed);
}

#[sqlx::test]
async fn v2_email_new_bounce_parses_addresses_and_falls_back_to_delivery_email_id(db: PgPool) {
    let f = V2Fixture::new(&db).await;
    let sender = f.sender("email", "desk@example.invalid").await;
    let sender_id: Uuid = sender["id"].as_str().unwrap().parse().unwrap();
    let c_addr = f.person("Maya", "maya@juniper.example").await;
    let c_deliv = f.person("Liam", "liam@juniper.example").await;
    bind_v2_account(&db, f.owner.workspace_id, &sender, "acc_v2_bnc").await;

    let camp = f.campaign(&[&c_addr, &c_deliv]).await;
    let p_addr = f
        .ask(
            "plan_save",
            json!({
                "campaign_id": camp["id"],
                "contact_id": c_addr["id"],
                "contact_version": c_addr["version"],
                "stop_on": ["bounce"],
                "touches": [{"channel":"email","sender_id":sender["id"],"subject":"Intro","body":"Hi Maya","due_at":"2031-03-04T10:00:00Z"}]
            }),
        )
        .await;
    f.approve(&p_addr).await;

    let p_deliv = f
        .ask(
            "plan_save",
            json!({
                "campaign_id": camp["id"],
                "contact_id": c_deliv["id"],
                "contact_version": c_deliv["version"],
                "stop_on": ["bounce"],
                "touches": [{"channel":"email","sender_id":sender["id"],"subject":"Intro","body":"Hi Liam","due_at":"2031-03-04T10:00:00Z"}]
            }),
        )
        .await;
    f.approve(&p_deliv).await;

    // Record a trusted outbound email delivery for Liam with provider_message_id `orig_em_liam_1`.
    let action_id: Uuid = sqlx::query_scalar(
        "INSERT INTO actions(workspace_id,actor_id,contact_id,contact_version,recipient,subject,body,status,channel,sender_id,plan_id,plan_version,touch_id) \
         SELECT p.workspace_id,p.actor_id,p.contact_id,p.contact_version,t.recipient,t.subject,t.body,'simulated',t.channel,t.sender_id,p.id,p.version,t.id \
         FROM outreach_plans p JOIN plan_touches t ON t.workspace_id=p.workspace_id AND t.plan_id=p.id \
         WHERE p.id=$1 AND t.id=$2 RETURNING id",
    )
    .bind(p_deliv["id"].as_str().unwrap().parse::<Uuid>().unwrap())
    .bind(p_deliv["touches"][0]["id"].as_str().unwrap().parse::<Uuid>().unwrap())
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO unipile_deliveries(workspace_id,correlation_id,sender_id,provider_account_id,action_id,channel,operation,recipient,body_sha256,status,provider_message_id) \
         VALUES($1,'corr_v2_bnc_1',$2,'acc_v2_bnc',$3,'email','email_send','liam@juniper.example',$4,'sent','orig_em_liam_1')",
    )
    .bind(f.owner.workspace_id)
    .bind(sender_id)
    .bind(action_id)
    .bind(vec![0u8; 32])
    .execute(&db)
    .await
    .unwrap();

    let cfg = v2_hmac_config();
    let now = Utc::now();

    // 1. Official v2 `email.new.bounce` with comma-separated `addresses` (including our own sender
    //    address, which must be filtered out before contact lookup).
    let bounce_with_addresses = json!({
        "id": "evt_v2_bnc_addr",
        "created_at": now.to_rfc3339(),
        "account_id": "acc_v2_bnc",
        "account_provider": "google",
        "type": "email.new.bounce",
        "payload": {
            "reason": "550 5.1.1 User unknown",
            "date": now.to_rfc3339(),
            "addresses": "Maya <maya@juniper.example>, desk@example.invalid",
            "type": "no_such_recipient",
            "code": 550,
            "email_id": "orig_em_maya_1",
            "bounce_id": "bnc_maya_1"
        }
    });
    assert_eq!(
        deliver_v2(&db, &cfg, &bounce_with_addresses, now)
            .await
            .body["outcome"],
        "processed"
    );
    assert_eq!(
        f.ask("plan_get", json!({"id": p_addr["id"]})).await["status"],
        "stopped"
    );

    // 2. Official v2 `email.new.bounce` omitting `addresses` correlates via `email_id` -> `unipile_deliveries`.
    let bounce_by_email_id = json!({
        "id": "evt_v2_bnc_deliv",
        "created_at": now.to_rfc3339(),
        "account_id": "acc_v2_bnc",
        "account_provider": "google",
        "type": "email.new.bounce",
        "payload": {
            "reason": "552 mailbox over quota",
            "date": now.to_rfc3339(),
            "type": "mailbox_over_quota",
            "code": 552,
            "email_id": "orig_em_liam_1",
            "bounce_id": "bnc_liam_1"
        }
    });
    assert_eq!(
        crate::live::with_test_policy(
            crate::live::LivePolicy::parse(Some("1"), None, None).unwrap(),
            deliver_v2(&db, &cfg, &bounce_by_email_id, now)
        )
        .await
        .body["outcome"],
        "processed"
    );
    assert_eq!(
        f.ask("plan_get", json!({"id": p_deliv["id"]})).await["status"],
        "stopped"
    );
    let linked_action: Option<Uuid> = sqlx::query_scalar(
        "SELECT related_action_id FROM inbound_events WHERE provider_event_id = 'evt_v2_bnc_deliv'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(linked_action, Some(action_id));
}

#[sqlx::test]
async fn v2_message_new_deleted_attachment_google_messages_and_non_reply_events(db: PgPool) {
    let f = V2Fixture::new(&db).await;
    let li_sender = f.sender("linkedin", "desk-li").await;
    let sms_sender = f.sender("sms", "+15550100000").await;
    let c_li = f.person("Alex", "alex@juniper.example").await;
    let c_sms = f.person("Jordan", "jordan@juniper.example").await;
    let c_li_addr = f
        .own(
            "contact_address_set",
            json!({"contact_id": c_li["id"], "version": c_li["version"], "channel": "linkedin", "address": "ACoAAAlex1"}),
        )
        .await;
    let c_sms_addr = f
        .own(
            "contact_address_set",
            json!({"contact_id": c_sms["id"], "version": c_sms["version"], "channel": "sms", "address": "+15550199999"}),
        )
        .await;

    bind_v2_account(&db, f.owner.workspace_id, &li_sender, "acc_v2_li").await;
    bind_v2_account(&db, f.owner.workspace_id, &sms_sender, "acc_v2_gm").await;

    let camp = f.campaign(&[&c_li, &c_sms]).await;
    let p_li = f
        .ask(
            "plan_save",
            json!({
                "campaign_id": camp["id"],
                "contact_id": c_li["id"],
                "contact_version": c_li_addr["version"],
                "touches": [{"channel":"linkedin","sender_id":li_sender["id"],"body":"Ping","due_at":"2031-03-04T10:00:00Z"}]
            }),
        )
        .await;
    f.approve(&p_li).await;

    let p_sms = f
        .ask(
            "plan_save",
            json!({
                "campaign_id": camp["id"],
                "contact_id": c_sms["id"],
                "contact_version": c_sms_addr["version"],
                "touches": [{"channel":"sms","sender_id":sms_sender["id"],"body":"SMS ping","due_at":"2031-03-04T10:00:00Z"}]
            }),
        )
        .await;
    f.approve(&p_sms).await;

    let cfg = v2_hmac_config();
    let now = Utc::now();

    // 1. Deleted v2 `message.new` (`is_deleted: true`) is ignored and never stops the plan.
    let deleted_msg = json!({
        "id": "evt_v2_msg_del",
        "created_at": now.to_rfc3339(),
        "account_id": "acc_v2_li",
        "account_provider": "linkedin",
        "type": "message.new",
        "payload": {
            "object": "Message",
            "id": "msg_del_1",
            "chat_id": "chat_li_1",
            "sender_id": "ACoAAAlex1",
            "timestamp": now.to_rfc3339(),
            "is_sender": false,
            "is_event": false,
            "is_deleted": true,
            "provider": "linkedin",
            "text": "STOP"
        }
    });
    assert_eq!(
        deliver_v2(&db, &cfg, &deleted_msg, now).await.body["outcome"],
        "ignored"
    );
    assert_eq!(
        f.ask("plan_get", json!({"id": p_li["id"]})).await["status"],
        "active"
    );

    // 2. Non-reply v2 events (account.*, message.receipt.read, relation.new) are safely ignored.
    for (eid, ev_type) in [
        ("evt_ign_1", "account.status.running"),
        ("evt_ign_2", "account.locked"),
        ("evt_ign_3", "message.receipt.read"),
        ("evt_ign_4", "relation.new"),
    ] {
        let ev = json!({
            "id": eid,
            "created_at": now.to_rfc3339(),
            "account_id": "acc_v2_li",
            "account_provider": "linkedin",
            "type": ev_type,
            "payload": {"timestamp": now.to_rfc3339()}
        });
        assert_eq!(
            deliver_v2(&db, &cfg, &ev, now).await.body["outcome"],
            "ignored",
            "{ev_type}"
        );
    }

    // 3. Official v2 attachment-only `message.new` (omitted `text`) stops LinkedIn plan cleanly.
    let attachment_reply = json!({
        "id": "evt_v2_msg_att",
        "created_at": now.to_rfc3339(),
        "account_id": "acc_v2_li",
        "account_provider": "linkedin",
        "type": "message.new",
        "payload": {
            "object": "Message",
            "id": "msg_att_1",
            "chat_id": "chat_li_1",
            "sender_id": "ACoAAAlex1",
            "timestamp": now.to_rfc3339(),
            "is_sender": false,
            "is_event": false,
            "is_deleted": false,
            "provider": "linkedin",
            "attachments": [{"object": "Attachment", "id": "att_1", "type": "img"}]
        }
    });
    assert_eq!(
        deliver_v2(&db, &cfg, &attachment_reply, now).await.body["outcome"],
        "processed"
    );
    assert_eq!(
        f.ask("plan_get", json!({"id": p_li["id"]})).await["status"],
        "stopped"
    );

    // 4. Official v2 `google_messages` maps to `sms` and enforces `STOP` opt-out.
    let gm_stop = json!({
        "id": "evt_v2_gm_stop",
        "created_at": now.to_rfc3339(),
        "account_id": "acc_v2_gm",
        "account_provider": "google_messages",
        "type": "message.new",
        "payload": {
            "object": "Message",
            "id": "msg_gm_1",
            "chat_id": "chat_gm_1",
            "sender_id": "+15550199999",
            "timestamp": now.to_rfc3339(),
            "is_sender": false,
            "is_event": false,
            "is_deleted": false,
            "provider": "google_messages",
            "text": "STOP"
        }
    });
    assert_eq!(
        deliver_v2(&db, &cfg, &gm_stop, now).await.body["outcome"],
        "processed"
    );
    assert_eq!(
        f.ask("plan_get", json!({"id": p_sms["id"]})).await["status"],
        "stopped"
    );
    let jordan_suppressed: bool = sqlx::query_scalar(
        "SELECT suppressed FROM contacts WHERE email = 'jordan@juniper.example'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(jordan_suppressed);
}

#[sqlx::test]
async fn two_tenant_self_service_inbound_isolation_and_scope_guard(db: PgPool) {
    const SS_SCOPE: &str = "scope_ss_inbound_01";

    let fa = V2Fixture::new(&db).await;
    let fb = V2Fixture::new(&db).await;

    let sender_a = fa
        .own(
            "sender_save",
            json!({
                "name": "Tenant A Self-Service",
                "channel": "email",
                "address": "alice@tenant-a.example",
                "provider": "unipile",
                "credential_ref": crate::unipile::SELF_SERVICE_CREDENTIAL_REF,
                "enabled": false
            }),
        )
        .await;
    let sender_b = fb
        .own(
            "sender_save",
            json!({
                "name": "Tenant B Self-Service",
                "channel": "email",
                "address": "bob@tenant-b.example",
                "provider": "unipile",
                "credential_ref": crate::unipile::SELF_SERVICE_CREDENTIAL_REF,
                "enabled": false
            }),
        )
        .await;
    let sa_id: Uuid = sender_a["id"].as_str().unwrap().parse().unwrap();
    let sb_id: Uuid = sender_b["id"].as_str().unwrap().parse().unwrap();

    for (ws, sid, aid, mailbox) in [
        (
            fa.owner.workspace_id,
            sa_id,
            "acc_ss_inb_a",
            "alice@tenant-a.example",
        ),
        (
            fb.owner.workspace_id,
            sb_id,
            "acc_ss_inb_b",
            "bob@tenant-b.example",
        ),
    ] {
        sqlx::query(
            "INSERT INTO unipile_accounts(workspace_id, sender_id, provider_account_id, provider_type, status, provider_status, capabilities) \
             VALUES($1, $2, $3, 'GOOGLE', 'ok', 'OK', $4)",
        )
        .bind(ws)
        .bind(sid)
        .bind(aid)
        .bind(json!({
            "self_service": true,
            "account_scope_id": SS_SCOPE,
            "verified_identity": mailbox
        }))
        .execute(&db)
        .await
        .unwrap();
    }

    // Both tenants have a contact with the exact same external email address and active approved plans.
    let ca = fa
        .person("Shared Prospect", "prospect@client.example")
        .await;
    let cb = fb
        .person("Shared Prospect", "prospect@client.example")
        .await;
    let camp_a = fa.campaign(&[&ca]).await;
    let camp_b = fb.campaign(&[&cb]).await;
    let ss_cfg = crate::unipile::SelfServiceUnipileConfig::loopback_for_testing(
        "http://127.0.0.1:4319",
        "fictional-ss-inbound-key-01",
        SS_SCOPE,
        None,
    )
    .unwrap();
    let setup_routes = json!([
        {"workspace_id": fa.owner.workspace_id, "sender_id": sa_id, "channel": "email", "recipient": "prospect@client.example"},
        {"workspace_id": fb.owner.workspace_id, "sender_id": sb_id, "channel": "email", "recipient": "prospect@client.example"}
    ])
    .to_string();
    let setup_policy =
        crate::live::LivePolicy::parse(Some("1"), Some("enabled"), Some(&setup_routes))
            .unwrap()
            .with_self_service_mailboxes(true);
    let (pa, pb) = crate::live::with_test_policy(setup_policy, async {
        crate::unipile::with_test_self_service(Some(ss_cfg), async {
            fa.own("sender_save", json!({"id": sa_id, "version": 1, "enabled": true}))
                .await;
            fb.own("sender_save", json!({"id": sb_id, "version": 1, "enabled": true}))
                .await;
            let pa = fa
                .ask(
                    "plan_save",
                    json!({
                        "campaign_id": camp_a["id"],
                        "contact_id": ca["id"],
                        "contact_version": ca["version"],
                        "touches": [{"channel":"email","sender_id":sa_id,"subject":"Hi from A","body":"Body A","due_at":"2031-03-04T10:00:00Z"}]
                    }),
                )
                .await;
            fa.approve(&pa).await;
            let pb = fb
                .ask(
                    "plan_save",
                    json!({
                        "campaign_id": camp_b["id"],
                        "contact_id": cb["id"],
                        "contact_version": cb["version"],
                        "touches": [{"channel":"email","sender_id":sb_id,"subject":"Hi from B","body":"Body B","due_at":"2031-03-04T10:00:00Z"}]
                    }),
                )
                .await;
            fb.approve(&pb).await;
            (pa, pb)
        })
        .await
    })
    .await;

    // Only Tenant A has actually sent an email to prospect@client.example.
    let unipile_acct_a: Uuid = sqlx::query_scalar(
        "SELECT id FROM unipile_accounts WHERE workspace_id=$1 AND sender_id=$2",
    )
    .bind(fa.owner.workspace_id)
    .bind(sa_id)
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO unipile_deliveries(
            workspace_id, sender_id, unipile_account_id, provider_account_id,
            correlation_id, channel, operation, recipient, subject, body_sha256,
            status, provider_message_id
        ) VALUES($1, $2, $3, 'acc_ss_inb_a', 'corr-ss-a-1', 'email', 'email_send',
                 'prospect@client.example', 'Hi from A', $4, 'sent', 'em_out_a_1')"#,
    )
    .bind(fa.owner.workspace_id)
    .bind(sa_id)
    .bind(unipile_acct_a)
    .bind(vec![0u8; 32])
    .execute(&db)
    .await
    .unwrap();

    let cfg = v2_hmac_config();
    let now = Utc::now();
    let policy = crate::live::LivePolicy::parse(Some("1"), None, None)
        .unwrap()
        .with_self_service_mailboxes(true);

    crate::live::with_test_policy(policy, async {
        // 1. Conflicting account_scope_id values between root and payload -> 400 Bad Request.
        let conflict_scope = json!({
            "id": "evt_ss_inb_conflict",
            "created_at": now.to_rfc3339(),
            "account_id": "acc_ss_inb_a",
            "account_scope_id": SS_SCOPE,
            "account_provider": "google",
            "type": "email.new",
            "payload": {
                "account_scope_id": "scope_other",
                "folder_id": "INBOX",
                "email": {
                    "id": "em_conflict_1",
                    "from": [{"email": "prospect@client.example"}],
                    "to": [{"email": "alice@tenant-a.example"}],
                    "body_plain": "STOP",
                    "folders": ["INBOX"]
                }
            }
        });
        assert_eq!(
            deliver_v2(&db, &cfg, &conflict_scope, now).await.status,
            StatusCode::BAD_REQUEST
        );

        // 2. Wrong account_scope_id is ignored fail-closed with zero workspace writes.
        let wrong_scope = json!({
            "id": "evt_ss_inb_wrong_scope",
            "created_at": now.to_rfc3339(),
            "account_id": "acc_ss_inb_a",
            "account_scope_id": "scope_foreign_99",
            "account_provider": "google",
            "type": "email.new",
            "payload": {
                "folder_id": "INBOX",
                "email": {
                    "id": "em_wrong_scope_1",
                    "from": [{"email": "prospect@client.example"}],
                    "to": [{"email": "alice@tenant-a.example"}],
                    "subject": "Re: Hi from A",
                    "body_plain": "STOP",
                    "folders": ["INBOX"]
                }
            }
        });
        assert_eq!(
            deliver_v2(&db, &cfg, &wrong_scope, now).await.body["outcome"],
            "ignored"
        );
        assert_eq!(
            fa.ask("plan_get", json!({"id": pa["id"]})).await["status"],
            "active"
        );

        // 3. Inbound mail on Tenant B from prospect@client.example is discarded because Tenant B
        //    never sent to that correspondent (Tenant A's delivery ledger never leaks into Tenant B).
        let tenant_b_unsolicited = json!({
            "id": "evt_ss_inb_b_unsolicited",
            "created_at": now.to_rfc3339(),
            "account_id": "acc_ss_inb_b",
            "account_scope_id": SS_SCOPE,
            "account_provider": "google",
            "type": "email.new",
            "payload": {
                "folder_id": "INBOX",
                "email": {
                    "id": "em_b_unsolicited_1",
                    "from": [{"email": "prospect@client.example"}],
                    "to": [{"email": "bob@tenant-b.example"}],
                    "subject": "Unrelated email",
                    "body_plain": "STOP",
                    "folders": ["INBOX"]
                }
            }
        });
        assert_eq!(
            deliver_v2(&db, &cfg, &tenant_b_unsolicited, now).await.body["outcome"],
            "ignored"
        );
        let b_events: i64 =
            sqlx::query_scalar("SELECT count(*) FROM inbound_events WHERE workspace_id=$1")
                .bind(fb.owner.workspace_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(b_events, 0);

        // 4. Legitimate opt-out reply on Tenant A stops ONLY Tenant A's plan and suppresses ONLY
        //    Tenant A's contact; Tenant B remains completely isolated.
        let tenant_a_stop = json!({
            "id": "evt_ss_inb_a_stop",
            "created_at": now.to_rfc3339(),
            "account_id": "acc_ss_inb_a",
            "account_scope_id": SS_SCOPE,
            "account_provider": "google",
            "type": "email.new",
            "payload": {
                "folder_id": "INBOX",
                "email": {
                    "id": "em_a_stop_1",
                    "thread_id": "th_ss_a_1",
                    "from": [{"email": "prospect@client.example"}],
                    "to": [{"email": "alice@tenant-a.example"}],
                    "subject": "Re: Hi from A",
                    "body_plain": "STOP",
                    "folders": ["INBOX"]
                }
            }
        });
        assert_eq!(
            deliver_v2(&db, &cfg, &tenant_a_stop, now).await.body["outcome"],
            "processed"
        );
        assert_eq!(
            fa.ask("plan_get", json!({"id": pa["id"]})).await["status"],
            "stopped"
        );
        assert_eq!(
            fb.ask("plan_get", json!({"id": pb["id"]})).await["status"],
            "active"
        );
        let ca_suppressed: bool =
            sqlx::query_scalar("SELECT suppressed FROM contacts WHERE workspace_id=$1 AND id=$2")
                .bind(fa.owner.workspace_id)
                .bind(ca["id"].as_str().unwrap().parse::<Uuid>().unwrap())
                .fetch_one(&db)
                .await
                .unwrap();
        let cb_suppressed: bool =
            sqlx::query_scalar("SELECT suppressed FROM contacts WHERE workspace_id=$1 AND id=$2")
                .bind(fb.owner.workspace_id)
                .bind(cb["id"].as_str().unwrap().parse::<Uuid>().unwrap())
                .fetch_one(&db)
                .await
                .unwrap();
        assert!(ca_suppressed);
        assert!(!cb_suppressed);
    })
    .await;
}
