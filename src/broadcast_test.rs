//! Unit and PostgreSQL integration tests for `crate::crm::broadcast`.
//! All fixtures are fictional (`@example.invalid`), zero global env mutation occurs,
//! and no external network requests are made.

use super::*;
use std::collections::{HashMap, VecDeque};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

const DUE: &str = "2031-04-15T14:00:00Z";
const PUBLIC_URL: &str = "https://comet.example.invalid";
const FROM_ADDR: &str = "news@example.invalid";

fn at(s: &str) -> DateTime<Utc> {
    s.parse().unwrap()
}

fn plus(s: &str, secs: i64) -> DateTime<Utc> {
    at(s) + chrono::Duration::seconds(secs)
}

fn policy_from(vars: &[(&str, &str)]) -> BroadcastPolicy {
    let map: HashMap<&str, &str> = vars.iter().copied().collect();
    BroadcastPolicy::from_lookup(|k| map.get(k).map(|v| (*v).to_owned()))
}

#[derive(Clone)]
struct MockResend {
    configured: Arc<AtomicBool>,
    sent: Arc<Mutex<Vec<DispatchMessage>>>,
    scripted: Arc<Mutex<HashMap<String, VecDeque<MockStep>>>>,
    default_prefix: String,
}

#[derive(Clone)]
enum MockStep {
    Immediate(DispatchOutcome),
    Hang,
}

impl MockResend {
    fn new() -> Self {
        Self {
            configured: Arc::new(AtomicBool::new(true)),
            sent: Arc::new(Mutex::new(Vec::new())),
            scripted: Arc::new(Mutex::new(HashMap::new())),
            default_prefix: "resend-msg".to_owned(),
        }
    }

    fn set_configured(&self, val: bool) {
        self.configured.store(val, Ordering::SeqCst);
    }

    fn queue_outcome(&self, recipient: &str, outcome: DispatchOutcome) {
        self.scripted
            .lock()
            .unwrap()
            .entry(recipient.to_ascii_lowercase())
            .or_default()
            .push_back(MockStep::Immediate(outcome));
    }

    fn queue_hang(&self, recipient: &str) {
        self.scripted
            .lock()
            .unwrap()
            .entry(recipient.to_ascii_lowercase())
            .or_default()
            .push_back(MockStep::Hang);
    }

    fn sent_messages(&self) -> Vec<DispatchMessage> {
        self.sent.lock().unwrap().clone()
    }
}

impl BroadcastSender for MockResend {
    fn configured_for(&self, _workspace_id: Uuid) -> bool {
        self.configured.load(Ordering::SeqCst)
    }

    async fn send_for(&self, _workspace_id: Uuid, msg: &DispatchMessage) -> DispatchOutcome {
        let count = {
            let mut sent = self.sent.lock().unwrap();
            sent.push(msg.clone());
            sent.len()
        };
        let next = self
            .scripted
            .lock()
            .unwrap()
            .get_mut(&msg.to.to_ascii_lowercase())
            .and_then(VecDeque::pop_front);
        match next {
            Some(MockStep::Immediate(outcome)) => outcome,
            Some(MockStep::Hang) => std::future::pending().await,
            None => DispatchOutcome::Accepted(format!("{}-{count}", self.default_prefix)),
        }
    }
}

struct Fixture {
    db: PgPool,
    workspace_id: Uuid,
    owner: Actor,
    publisher: Actor,
    no_publish_agent: Actor,
    deny_publish_agent: Actor,
    allow_publish_agent: Actor,
}

impl Fixture {
    async fn new(db: &PgPool) -> Self {
        let w: Uuid = sqlx::query_scalar(
            "INSERT INTO workspaces(name) VALUES('Fictional Broadcast') RETURNING id",
        )
        .fetch_one(db)
        .await
        .unwrap();
        let owner = make_actor(db, w, "Owner", true, true, false, "deny").await;
        let publisher = make_actor(db, w, "Publisher", false, true, true, "review").await;
        let no_publish_agent = make_actor(db, w, "Writer", false, true, false, "allow").await;
        let deny_publish_agent = make_actor(db, w, "DeniedPub", false, true, true, "deny").await;
        let allow_publish_agent = make_actor(db, w, "AutoPub", false, true, true, "allow").await;
        Self {
            db: db.clone(),
            workspace_id: w,
            owner,
            publisher,
            no_publish_agent,
            deny_publish_agent,
            allow_publish_agent,
        }
    }

    async fn contact(&self, name: &str, email_addr: &str, company: &str) -> (Uuid, i64) {
        sqlx::query_as(
            "INSERT INTO contacts(workspace_id, name, email, company) VALUES($1, $2, $3, $4) RETURNING id, version",
        )
        .bind(self.workspace_id)
        .bind(name)
        .bind(email_addr.to_ascii_lowercase())
        .bind(company)
        .fetch_one(&self.db)
        .await
        .unwrap()
    }

    async fn subscribe(&self, contact_id: Uuid, topic: &str, subscribed: bool) {
        sqlx::query(
            r#"INSERT INTO subscriptions(workspace_id, contact_id, topic, subscribed, evidence)
               VALUES($1, $2, $3, $4, 'Fictional opt-in fixture')
               ON CONFLICT(workspace_id, contact_id, topic)
               DO UPDATE SET subscribed = excluded.subscribed, evidence = excluded.evidence, updated_at = now()"#,
        )
        .bind(self.workspace_id)
        .bind(contact_id)
        .bind(topic.to_ascii_lowercase())
        .bind(subscribed)
        .execute(&self.db)
        .await
        .unwrap();
    }

    async fn call(&self, actor: &Actor, name: &str, v: Value) -> Result<Value> {
        let mut tx = self.db.begin().await?;
        if name != "newsletter_report" {
            fence(&mut tx, actor.workspace_id).await?;
        }
        let res = run(&mut tx, actor, name, &v).await;
        if res.is_ok() {
            tx.commit().await?;
        }
        res
    }

    fn policy_test_only(&self, test_recipient: Option<&str>) -> BroadcastPolicy {
        BroadcastPolicy::parse(
            Some("enabled"),
            Some(&self.workspace_id.to_string()),
            None,
            test_recipient,
            Some(FROM_ADDR),
            Some(PUBLIC_URL),
        )
    }

    fn policy_full(&self, test_recipient: Option<&str>) -> BroadcastPolicy {
        BroadcastPolicy::parse(
            Some("enabled"),
            Some(&self.workspace_id.to_string()),
            Some("enabled"),
            test_recipient,
            Some(FROM_ADDR),
            Some(PUBLIC_URL),
        )
    }
}

async fn make_actor(
    db: &PgPool,
    w: Uuid,
    name: &str,
    human: bool,
    can_write: bool,
    can_publish: bool,
    send_mode: &str,
) -> Actor {
    sqlx::query_as(
        r#"INSERT INTO actors(workspace_id, name, key_hash, human, can_write, can_publish, send_mode)
           VALUES($1, $2, $3, $4, $5, $6, $7)
           RETURNING id, workspace_id, name, human, can_write, can_publish, send_mode"#,
    )
    .bind(w)
    .bind(name)
    .bind(Uuid::new_v4().as_bytes().to_vec())
    .bind(human)
    .bind(can_write)
    .bind(can_publish)
    .bind(send_mode)
    .fetch_one(db)
    .await
    .unwrap()
}

#[test]
fn tools_expose_only_schedule_report_and_cancel_without_authorize() {
    let list = tools();
    let names: Vec<&str> = list.iter().map(|t| t.name.as_ref()).collect();
    assert_eq!(
        names,
        vec![
            "newsletter_schedule",
            "newsletter_report",
            "newsletter_cancel"
        ]
    );
    assert!(!names.contains(&"newsletter_authorize"));

    for tool in &list {
        assert_eq!(
            tool.input_schema.get("additionalProperties"),
            Some(&Value::Bool(false)),
            "tool {} must reject unknown arguments",
            tool.name
        );
        let props = tool.input_schema["properties"].as_object().unwrap();
        if tool.name == "newsletter_report" {
            assert!(!props.contains_key("request_id"));
        } else {
            assert!(props.contains_key("request_id"));
        }
    }
}

#[test]
fn policy_defaults_off_and_fails_closed_on_malformed_inputs() {
    let w = Uuid::new_v4();
    let ws = w.to_string();

    let off = BroadcastPolicy::parse(None, None, None, None, None, None);
    assert!(!off.resend_delivery_enabled);
    assert!(!off.newsletter_broadcasts_enabled);
    assert!(!off.workspace_authorized(w));
    assert!(!off.can_send_recipient(w, "a@example.invalid", true));

    // Non-exact flags stay OFF.
    for bad in ["1", "true", "ENABLED", "enabled ", " enabled", ""] {
        let p = BroadcastPolicy::parse(Some(bad), Some(&ws), Some(bad), None, None, None);
        assert!(!p.resend_delivery_enabled, "bad={bad:?}");
        assert!(!p.newsletter_broadcasts_enabled, "bad={bad:?}");
    }

    // Malformed workspace UUID fails closed.
    for bad_ws in ["*", "not-a-uuid", &format!(" {ws}"), &format!("{ws} ")] {
        let p = BroadcastPolicy::parse(Some("enabled"), Some(bad_ws), None, None, None, None);
        assert!(!p.workspace_authorized(w), "bad_ws={bad_ws:?}");
    }

    // Wildcards or multiple recipients fail closed.
    for bad_rec in [
        "*@example.invalid",
        "a@example.invalid,b@example.invalid",
        " a@example.invalid",
        "not-an-email",
        "a@localhost",
    ] {
        let p = BroadcastPolicy::parse(
            Some("enabled"),
            Some(&ws),
            None,
            Some(bad_rec),
            Some("news@example.invalid"),
            Some(PUBLIC_URL),
        );
        assert!(p.test_recipient.is_none(), "bad_rec={bad_rec:?}");
        assert!(!p.can_send_recipient(w, "a@example.invalid", false));
    }

    // COMET_RESEND_FROM accepts a bare address and rejects CRLF/multi-address.
    let p_bare = BroadcastPolicy::parse(
        Some("enabled"),
        Some(&ws),
        None,
        Some("Owner+Test@Example.Invalid"),
        Some("Digest@Example.Invalid"),
        Some("https://comet.example.invalid/"),
    );
    assert_eq!(
        p_bare.resend_from.as_deref(),
        Some("digest@example.invalid")
    );
    assert_eq!(
        p_bare.test_recipient.as_deref(),
        Some("owner+test@example.invalid")
    );
    assert_eq!(
        p_bare.public_url.as_deref(),
        Some("https://comet.example.invalid")
    );
    assert!(p_bare.can_send_recipient(w, "owner+test@example.invalid", false));
    assert!(!p_bare.can_send_recipient(w, "prospect@example.invalid", false));
    // Even if edition_broadcasts_authorized=true, runtime newsletter_broadcasts_enabled=false blocks non-test recipients.
    assert!(!p_bare.can_send_recipient(w, "prospect@example.invalid", true));

    // COMET_PROSPECT_OUTREACH=enabled MUST NOT enable newsletter broadcasts; only
    // COMET_NEWSLETTER_BROADCASTS=enabled does.
    let p_prospect = policy_from(&[
        ("COMET_RESEND_DELIVERY", "enabled"),
        ("COMET_NEWSLETTER_WORKSPACE", ws.as_str()),
        ("COMET_PROSPECT_OUTREACH", "enabled"),
        ("COMET_NEWSLETTER_TEST_RECIPIENT", "owner@example.invalid"),
        ("COMET_RESEND_FROM", "news@example.invalid"),
        ("COMET_PUBLIC_URL", PUBLIC_URL),
    ]);
    assert!(p_prospect.workspace_authorized(w));
    assert!(!p_prospect.newsletter_broadcasts_enabled);
    assert!(p_prospect.can_send_recipient(w, "owner@example.invalid", false));
    assert!(!p_prospect.can_send_recipient(w, "subscriber@example.invalid", false));
    assert!(!p_prospect.can_send_recipient(w, "subscriber@example.invalid", true));

    let p_broadcast = policy_from(&[
        ("COMET_RESEND_DELIVERY", "enabled"),
        ("COMET_NEWSLETTER_WORKSPACE", ws.as_str()),
        ("COMET_NEWSLETTER_BROADCASTS", "enabled"),
        ("COMET_RESEND_FROM", "news@example.invalid"),
        ("COMET_PUBLIC_URL", PUBLIC_URL),
    ]);
    assert!(p_broadcast.workspace_authorized(w));
    assert!(p_broadcast.newsletter_broadcasts_enabled);
    assert!(p_broadcast.can_send_recipient(w, "subscriber@example.invalid", true));
    assert!(!p_broadcast.can_send_recipient(w, "subscriber@example.invalid", false));

    for bad_from in [
        "a@example.invalid\r\nBcc: evil@example.invalid",
        "a@example.invalid, b@example.invalid",
        "Name <bad-email>",
        "Comet Digest <Digest@Example.Invalid>",
        "<>",
        "\"Injected\" <a@example.invalid>",
    ] {
        let p = BroadcastPolicy::parse(None, None, None, None, Some(bad_from), None);
        assert!(p.resend_from.is_none(), "bad_from={bad_from:?}");
    }

    // COMET_PUBLIC_URL rejects non-loopback http, credentials, query, fragment, quotes.
    for bad_url in [
        "http://comet.example.invalid",
        "https://user:pass@comet.example.invalid",
        "https://comet.example.invalid?x=1",
        "https://comet.example.invalid#frag",
        "https://comet.example.invalid/\"xss\"",
        "javascript:alert(1)",
    ] {
        let p = BroadcastPolicy::parse(None, None, None, None, None, Some(bad_url));
        assert!(p.public_url.is_none(), "bad_url={bad_url:?}");
    }
    let loopback =
        BroadcastPolicy::parse(None, None, None, None, None, Some("http://127.0.0.1:4317/"));
    assert_eq!(
        loopback.public_url.as_deref(),
        Some("http://127.0.0.1:4317")
    );
}

#[test]
fn template_validation_escapes_html_and_always_renders_visible_unsubscribe() {
    assert!(validate_template("Hi {{first_name}} at {{company}}", false).is_ok());
    assert!(validate_template("Link: {{unsubscribe_url}}", true).is_ok());
    assert!(validate_template("Link: {{unsubscribe_url}}", false).is_err());
    assert!(validate_template("Hi {{unknown}}", true).is_err());
    assert!(validate_template("Hi {{name", true).is_err());
    assert!(validate_template("Hi name}}", true).is_err());
    assert!(validate_template("Hi {{ name }}", true).is_err());

    let unsub = "https://comet.example.invalid/unsubscribe/11111111-1111-1111-1111-111111111111";
    let ctx = TemplateContext::new(
        "<script>alert('x')</script> Ada",
        "Acme & \"Co\" <Labs>",
        "ada@example.invalid",
        "product",
        unsub,
    );
    let rendered = render_email(
        "Update for {{first_name}} at {{company}}",
        "<b>Hello</b> {{name}}",
        "Preview \"<img onerror=1>\"",
        "Hi {{name}},\nLine two with <script>bad()</script>.\n\nSecond paragraph for {{company}}.",
        &ctx,
    )
    .unwrap();

    assert!(!rendered.subject.contains(['\r', '\n']));
    assert!(rendered.text.contains("Unsubscribe: https://comet.example.invalid/unsubscribe/11111111-1111-1111-1111-111111111111"));
    assert!(!rendered.html.contains("<script>"));
    assert!(!rendered.html.contains("<b>Hello</b>"));
    assert!(!rendered.html.contains("<img"));
    assert!(
        rendered
            .html
            .contains("&lt;script&gt;alert(&#x27;x&#x27;)&lt;/script&gt;")
    );
    assert!(
        rendered
            .html
            .contains("Acme &amp; &quot;Co&quot; &lt;Labs&gt;")
    );
    assert!(rendered.html.contains("&lt;b&gt;Hello&lt;/b&gt;"));
    assert!(rendered.html.contains("<br>\n"));
    assert!(
        rendered
            .html
            .contains(&format!("<a href=\"{unsub}\">Unsubscribe</a> ({unsub})"))
    );
}

#[sqlx::test]
async fn permissions_human_only_authorization_and_separation_from_simulated_editions(db: PgPool) {
    let f = Fixture::new(&db).await;
    let (c1, _) = f
        .contact("Ada Lovelace", "ada@example.invalid", "Analytical")
        .await;
    f.subscribe(c1, "release", true).await;

    let req = json!({
        "topic": "release",
        "subject": "Spring notes for {{first_name}}",
        "body": "Hello {{name}}, welcome to {{topic}}.",
        "scheduled_at": DUE,
        "max_recipients": 10
    });

    // Agent without can_publish is refused on schedule, report, cancel, authorize.
    assert!(
        f.call(&f.no_publish_agent, "newsletter_schedule", req.clone())
            .await
            .is_err()
    );
    assert!(
        f.call(&f.no_publish_agent, "newsletter_report", json!({}))
            .await
            .is_err()
    );
    // Agent with can_publish=true but send_mode=deny cannot schedule, can read report.
    assert!(
        f.call(&f.deny_publish_agent, "newsletter_schedule", req.clone())
            .await
            .is_err()
    );
    assert!(
        f.call(&f.deny_publish_agent, "newsletter_report", json!({}))
            .await
            .is_ok()
    );

    // Even an agent with send_mode="allow" and can_publish=true NEVER bypasses owner authorization.
    let scheduled = f
        .call(&f.allow_publish_agent, "newsletter_schedule", req.clone())
        .await
        .unwrap();
    assert_eq!(scheduled["status"], "pending_authorization");
    assert_eq!(scheduled["requires_owner_authorization"], true);
    assert_eq!(scheduled["recipients"], 1);
    let eid = scheduled["id"].as_str().unwrap().to_owned();

    // Simulated newsletter tables (`editions`, `actions`) remain completely untouched.
    let sim_editions: i64 = sqlx::query_scalar("SELECT count(*) FROM editions")
        .fetch_one(&db)
        .await
        .unwrap();
    let sim_actions: i64 = sqlx::query_scalar("SELECT count(*) FROM actions")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(sim_editions, 0);
    assert_eq!(sim_actions, 0);

    // Agents cannot call newsletter_authorize.
    let policy = f.policy_full(None);
    with_test_policy(policy.clone(), async {
        let err = f
            .call(
                &f.allow_publish_agent,
                "newsletter_authorize",
                json!({"id": eid, "approve": true}),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Human authority required"), "{err}");

        // Agent without can_publish cannot cancel.
        assert!(
            f.call(&f.no_publish_agent, "newsletter_cancel", json!({"id": eid}))
                .await
                .is_err()
        );

        // Revoking the scheduling agent's can_publish blocks owner approval of its pending edition.
        sqlx::query("UPDATE actors SET can_publish = false WHERE id = $1")
            .bind(f.allow_publish_agent.id)
            .execute(&db)
            .await
            .unwrap();
        let revoked_err = f
            .call(
                &f.owner,
                "newsletter_authorize",
                json!({"id": eid, "approve": true}),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(
            revoked_err.contains("no longer holds newsletter publish permission"),
            "{revoked_err}"
        );
    })
    .await;

    // Even owner-scheduled editions start in pending_authorization and require explicit authorize.
    let owner_ed = f.call(&f.owner, "newsletter_schedule", req).await.unwrap();
    assert_eq!(owner_ed["status"], "pending_authorization");
    assert_eq!(owner_ed["requires_owner_authorization"], true);

    // Cross-workspace tenant isolation: another workspace's owner cannot see or authorize it.
    let other = Fixture::new(&db).await;
    with_test_policy(other.policy_full(None), async {
        assert!(
            other
                .call(
                    &other.owner,
                    "newsletter_report",
                    json!({"id": owner_ed["id"]})
                )
                .await
                .is_err()
        );
        assert!(
            other
                .call(
                    &other.owner,
                    "newsletter_authorize",
                    json!({"id": owner_ed["id"], "approve": true})
                )
                .await
                .is_err()
        );
    })
    .await;
}

#[sqlx::test]
async fn approval_and_newsletter_broadcast_gates_default_off_and_allow_only_exact_test_recipient(
    db: PgPool,
) {
    let f = Fixture::new(&db).await;
    let ws = f.workspace_id.to_string();
    let (c_test, _) = f
        .contact("Test Owner", "tester@example.invalid", "Comet")
        .await;
    let (c_prospect, _) = f
        .contact("Real Prospect", "prospect@example.invalid", "Northline")
        .await;
    f.subscribe(c_test, "weekly", true).await;
    f.subscribe(c_prospect, "weekly", true).await;

    let scheduled = f
        .call(
            &f.publisher,
            "newsletter_schedule",
            json!({
                "topic": "weekly",
                "subject": "Weekly update for {{first_name}}",
                "heading": "Weekly Notes",
                "preheader": "Short preview for {{company}}",
                "body": "Hi {{name}},\n\nNews for {{company}}.",
                "scheduled_at": DUE,
                "max_recipients": 10
            }),
        )
        .await
        .unwrap();
    let eid: Uuid = scheduled["id"].as_str().unwrap().parse().unwrap();
    let hash = scheduled["content_sha256"].as_str().unwrap().to_owned();

    // 1. Default OFF refuses approval.
    let off = BroadcastPolicy::parse(None, None, None, None, None, None);
    with_test_policy(off, async {
        let err = f
            .call(
                &f.owner,
                "newsletter_authorize",
                json!({"id": eid, "approve": true}),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("COMET_RESEND_DELIVERY"), "{err}");
    })
    .await;

    // 2. Wrong COMET_NEWSLETTER_WORKSPACE refuses approval.
    let wrong_ws = BroadcastPolicy::parse(
        Some("enabled"),
        Some(&Uuid::new_v4().to_string()),
        None,
        Some("tester@example.invalid"),
        Some(FROM_ADDR),
        Some(PUBLIC_URL),
    );
    with_test_policy(wrong_ws, async {
        let err = f
            .call(
                &f.owner,
                "newsletter_authorize",
                json!({"id": eid, "approve": true}),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("COMET_NEWSLETTER_WORKSPACE"), "{err}");
    })
    .await;

    // 2b. COMET_PROSPECT_OUTREACH=enabled without COMET_NEWSLETTER_BROADCASTS=enabled or
    //     COMET_NEWSLETTER_TEST_RECIPIENT fails closed and refuses approval.
    let prospects_only = policy_from(&[
        ("COMET_RESEND_DELIVERY", "enabled"),
        ("COMET_NEWSLETTER_WORKSPACE", ws.as_str()),
        ("COMET_PROSPECT_OUTREACH", "enabled"),
        ("COMET_RESEND_FROM", FROM_ADDR),
        ("COMET_PUBLIC_URL", PUBLIC_URL),
    ]);
    with_test_policy(prospects_only, async {
        let err = f
            .call(
                &f.owner,
                "newsletter_authorize",
                json!({"id": eid, "approve": true}),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("COMET_NEWSLETTER_BROADCASTS"), "{err}");
    })
    .await;

    // 3. Content hash mismatch and typo arguments fail closed.
    //    Even with COMET_PROSPECT_OUTREACH=enabled, leaving COMET_NEWSLETTER_BROADCASTS unset
    //    keeps delivery restricted strictly to COMET_NEWSLETTER_TEST_RECIPIENT.
    let test_policy = policy_from(&[
        ("COMET_RESEND_DELIVERY", "enabled"),
        ("COMET_NEWSLETTER_WORKSPACE", ws.as_str()),
        ("COMET_PROSPECT_OUTREACH", "enabled"),
        ("COMET_NEWSLETTER_TEST_RECIPIENT", "tester@example.invalid"),
        ("COMET_RESEND_FROM", FROM_ADDR),
        ("COMET_PUBLIC_URL", PUBLIC_URL),
    ]);
    with_test_policy(test_policy, async {
        assert!(
            f.call(
                &f.owner,
                "newsletter_authorize",
                json!({"id": eid, "content_sha256": "0000", "approve": true})
            )
            .await
            .is_err()
        );
        assert!(
            f.call(
                &f.owner,
                "newsletter_authorize",
                json!({"id": eid, "approved": false})
            )
            .await
            .is_err()
        );

        // 4. Approve with COMET_RESEND_DELIVERY=enabled, matching workspace,
        //    COMET_PROSPECT_OUTREACH=enabled, COMET_NEWSLETTER_BROADCASTS OFF.
        let auth = f
            .call(
                &f.owner,
                "newsletter_authorize",
                json!({"id": eid, "content_sha256": hash, "approve": true}),
            )
            .await
            .unwrap();
        assert_eq!(auth["status"], "authorized");
        assert_eq!(auth["queued"], 2);
        assert_eq!(auth["newsletter_broadcasts_authorized"], false);
        assert_eq!(auth["test_recipient_only"], true);
        assert_eq!(auth["allowed_by_current_policy"], 1);
        assert_eq!(auth["blocked_by_broadcast_gate"], 1);
        assert!(auth.get("prospect_outreach_authorized").is_none());
        assert!(auth.get("blocked_by_prospect_gate").is_none());

        // Tick before scheduled_at sends nothing.
        let mock = MockResend::new();
        BroadcastWorker::new(db.clone(), mock.clone())
            .with_clock(plus(DUE, -1))
            .tick()
            .await
            .unwrap();
        assert!(mock.sent_messages().is_empty());

        // Tick at scheduled_at sends ONLY exact COMET_NEWSLETTER_TEST_RECIPIENT; non-test subscriber is blocked.
        BroadcastWorker::new(db.clone(), mock.clone())
            .with_clock(at(DUE))
            .tick()
            .await
            .unwrap();
        let sent = mock.sent_messages();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].to, "tester@example.invalid");
        assert_eq!(sent[0].from, FROM_ADDR);
        assert_eq!(sent[0].subject, "Weekly update for Test");
        assert!(
            sent[0]
                .unsubscribe_url
                .starts_with(&format!("{PUBLIC_URL}/unsubscribe/"))
        );
        assert!(sent[0].text.contains(&sent[0].unsubscribe_url));
        assert!(sent[0].html.contains(&sent[0].unsubscribe_url));

        let rep = f
            .call(&f.publisher, "newsletter_report", json!({"id": eid}))
            .await
            .unwrap();
        assert_eq!(rep["edition"]["status"], "completed");
        assert_eq!(rep["edition"]["newsletter_broadcasts_authorized"], false);
        assert_eq!(rep["runtime"]["newsletter_broadcasts_enabled"], false);
        assert_eq!(rep["counts"]["accepted"], 1);
        assert_eq!(rep["counts"]["blocked"], 1);
        assert_eq!(rep["counts"]["total"], 2);
        let blocked_row = rep["deliveries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["recipient"] == "prospect@example.invalid")
            .unwrap();
        assert_eq!(blocked_row["status"], "blocked");
        let blocked_reason = blocked_row["reason"].as_str().unwrap();
        assert!(blocked_reason.contains("newsletter broadcasts disabled"));
        // Report must never expose raw unsub_token values.
        for item in rep["deliveries"].as_array().unwrap() {
            assert!(item.get("unsub_token").is_none());
        }
    })
    .await;

    // 5. Turning COMET_NEWSLETTER_BROADCASTS=enabled later does NOT retroactively send the blocked subscriber.
    with_test_policy(f.policy_full(Some("tester@example.invalid")), async {
        let mock2 = MockResend::new();
        BroadcastWorker::new(db.clone(), mock2.clone())
            .with_clock(plus(DUE, 60))
            .tick()
            .await
            .unwrap();
        assert!(mock2.sent_messages().is_empty());
    })
    .await;

    // 6. Turning COMET_NEWSLETTER_BROADCASTS=enabled AFTER test-only authorization and BEFORE
    //    scheduled_at still blocks non-test subscribers (no retroactive upgrade).
    let ed_pre_flip = f
        .call(
            &f.publisher,
            "newsletter_schedule",
            json!({
                "topic": "weekly",
                "subject": "Pre-flip edition",
                "body": "Hi {{name}}.",
                "scheduled_at": DUE,
                "max_recipients": 10
            }),
        )
        .await
        .unwrap();
    let eid_pre_flip: Uuid = ed_pre_flip["id"].as_str().unwrap().parse().unwrap();
    with_test_policy(f.policy_test_only(Some("tester@example.invalid")), async {
        let auth = f
            .call(
                &f.owner,
                "newsletter_authorize",
                json!({"id": eid_pre_flip, "approve": true}),
            )
            .await
            .unwrap();
        assert_eq!(auth["newsletter_broadcasts_authorized"], false);
    })
    .await;
    with_test_policy(f.policy_full(Some("tester@example.invalid")), async {
        let mock_flip = MockResend::new();
        BroadcastWorker::new(db.clone(), mock_flip.clone())
            .with_clock(at(DUE))
            .tick()
            .await
            .unwrap();
        let sent = mock_flip.sent_messages();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].to, "tester@example.invalid");
        let rep = f
            .call(&f.owner, "newsletter_report", json!({"id": eid_pre_flip}))
            .await
            .unwrap();
        assert_eq!(rep["edition"]["status"], "completed");
        assert_eq!(rep["counts"]["accepted"], 1);
        assert_eq!(rep["counts"]["blocked"], 1);
    })
    .await;

    // 7. Explicit COMET_NEWSLETTER_BROADCASTS=enabled (without COMET_PROSPECT_OUTREACH or
    //    COMET_NEWSLETTER_TEST_RECIPIENT) allows owner-authorized sends to all opted-in subscribers.
    let ed_broadcast = f
        .call(
            &f.publisher,
            "newsletter_schedule",
            json!({
                "topic": "weekly",
                "subject": "Broadcast edition",
                "body": "Hi {{name}}.",
                "scheduled_at": DUE,
                "max_recipients": 10
            }),
        )
        .await
        .unwrap();
    let eid_broadcast: Uuid = ed_broadcast["id"].as_str().unwrap().parse().unwrap();
    let broadcast_only = policy_from(&[
        ("COMET_RESEND_DELIVERY", "enabled"),
        ("COMET_NEWSLETTER_WORKSPACE", ws.as_str()),
        ("COMET_NEWSLETTER_BROADCASTS", "enabled"),
        ("COMET_RESEND_FROM", FROM_ADDR),
        ("COMET_PUBLIC_URL", PUBLIC_URL),
    ]);
    with_test_policy(broadcast_only, async {
        let auth = f
            .call(
                &f.owner,
                "newsletter_authorize",
                json!({"id": eid_broadcast, "approve": true}),
            )
            .await
            .unwrap();
        assert_eq!(auth["newsletter_broadcasts_authorized"], true);
        assert_eq!(auth["test_recipient_only"], false);
        assert_eq!(auth["allowed_by_current_policy"], 2);
        assert_eq!(auth["blocked_by_broadcast_gate"], 0);

        let mock_broadcast = MockResend::new();
        BroadcastWorker::new(db.clone(), mock_broadcast.clone())
            .with_clock(at(DUE))
            .tick()
            .await
            .unwrap();
        let sent_addrs: Vec<String> = mock_broadcast
            .sent_messages()
            .into_iter()
            .map(|m| m.to)
            .collect();
        assert_eq!(sent_addrs.len(), 2);
        assert!(sent_addrs.contains(&"tester@example.invalid".to_owned()));
        assert!(sent_addrs.contains(&"prospect@example.invalid".to_owned()));

        let rep = f
            .call(&f.owner, "newsletter_report", json!({"id": eid_broadcast}))
            .await
            .unwrap();
        assert_eq!(rep["edition"]["status"], "completed");
        assert_eq!(rep["edition"]["newsletter_broadcasts_authorized"], true);
        assert_eq!(rep["runtime"]["newsletter_broadcasts_enabled"], true);
        assert_eq!(rep["counts"]["accepted"], 2);
        assert_eq!(rep["counts"]["blocked"], 0);
    })
    .await;
}

#[sqlx::test]
async fn immutable_snapshot_consent_recheck_and_suppression_prevent_stale_sends(db: PgPool) {
    let f = Fixture::new(&db).await;
    let (c_ok, _) = f.contact("Sam Ok", "sam@example.invalid", "OkCorp").await;
    let (c_unsub_before_auth, _) = f.contact("Una Pre", "una@example.invalid", "PreCorp").await;
    let (c_ver_changed, _) = f.contact("Vic Ver", "vic@example.invalid", "VerCorp").await;
    let (c_unsub_after_auth, _) = f
        .contact("Zoe Post", "zoe@example.invalid", "PostCorp")
        .await;
    let (c_suppressed_after_auth, _) = f
        .contact("Max Supp", "max@example.invalid", "SuppCorp")
        .await;
    let (c_already_suppressed, _) = f
        .contact("Sup Init", "supinit@example.invalid", "InitCorp")
        .await;

    for cid in [
        c_ok,
        c_unsub_before_auth,
        c_ver_changed,
        c_unsub_after_auth,
        c_suppressed_after_auth,
        c_already_suppressed,
    ] {
        f.subscribe(cid, "digest", true).await;
    }
    sqlx::query("UPDATE contacts SET suppressed = true, version = version + 1 WHERE id = $1")
        .bind(c_already_suppressed)
        .execute(&db)
        .await
        .unwrap();

    // Ceiling violation rolls back atomically.
    assert!(
        f.call(
            &f.publisher,
            "newsletter_schedule",
            json!({
                "topic": "digest",
                "subject": "Too small",
                "body": "Body",
                "scheduled_at": DUE,
                "max_recipients": 4
            })
        )
        .await
        .is_err()
    );
    let ed_count: i64 = sqlx::query_scalar("SELECT count(*) FROM broadcast_editions")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(ed_count, 0);

    // Schedule with cap 5 succeeds and excludes the already-suppressed contact.
    let ed = f
        .call(
            &f.publisher,
            "newsletter_schedule",
            json!({
                "topic": "digest",
                "subject": "Digest for {{name}}",
                "body": "Hello {{first_name}} from {{company}}.",
                "scheduled_at": DUE,
                "max_recipients": 5
            }),
        )
        .await
        .unwrap();
    assert_eq!(ed["recipients"], 5);
    assert_eq!(ed["excluded_by_suppression"], 1);
    let eid: Uuid = ed["id"].as_str().unwrap().parse().unwrap();

    // DB immutability triggers block mutating edition content or recipient snapshot.
    assert!(
        sqlx::query("UPDATE broadcast_editions SET subject = 'Tampered' WHERE id = $1")
            .bind(eid)
            .execute(&db)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("UPDATE broadcast_deliveries SET recipient = 'evil@example.invalid' WHERE edition_id = $1")
            .bind(eid)
            .execute(&db)
            .await
            .is_err()
    );
    assert!(
        sqlx::query(
            "UPDATE broadcast_deliveries SET unsub_token = gen_random_uuid() WHERE edition_id = $1"
        )
        .bind(eid)
        .execute(&db)
        .await
        .is_err()
    );

    // Mutate contacts BEFORE authorization: Una unsubscribes, Vic version changes.
    f.subscribe(c_unsub_before_auth, "digest", false).await;
    sqlx::query("UPDATE contacts SET notes = 'updated', version = version + 1 WHERE id = $1")
        .bind(c_ver_changed)
        .execute(&db)
        .await
        .unwrap();

    let full = f.policy_full(None);
    with_test_policy(full, async {
        let auth = f
            .call(
                &f.owner,
                "newsletter_authorize",
                json!({"id": eid, "approve": true}),
            )
            .await
            .unwrap();
        assert_eq!(auth["queued"], 3);
        assert_eq!(auth["skipped"], 2);

        // Mutate contacts AFTER authorization and BEFORE dispatch: Zoe unsubscribes, Max suppressed.
        f.subscribe(c_unsub_after_auth, "digest", false).await;
        sqlx::query("UPDATE contacts SET suppressed = true, version = version + 1 WHERE id = $1")
            .bind(c_suppressed_after_auth)
            .execute(&db)
            .await
            .unwrap();

        let mock = MockResend::new();
        BroadcastWorker::new(db.clone(), mock.clone())
            .with_clock(at(DUE))
            .tick()
            .await
            .unwrap();

        // Only Sam Ok is sent!
        let sent = mock.sent_messages();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].to, "sam@example.invalid");

        let rep = f
            .call(&f.owner, "newsletter_report", json!({"id": eid}))
            .await
            .unwrap();
        assert_eq!(rep["edition"]["status"], "completed");
        assert_eq!(rep["counts"]["accepted"], 1);
        assert_eq!(rep["counts"]["skipped"], 4);
    })
    .await;
}

#[sqlx::test]
async fn outcomes_unknown_never_retries_throttled_backs_off_and_expired_lease_parks_unknown(
    db: PgPool,
) {
    let f = Fixture::new(&db).await;
    let (c_ok, _) = f
        .contact("Alice Ok", "alice@example.invalid", "Alpha")
        .await;
    let (c_rej, _) = f.contact("Bob Rej", "bob@example.invalid", "Beta").await;
    let (c_unk, _) = f.contact("Cara Unk", "cara@example.invalid", "Gamma").await;
    let (c_hang, _) = f.contact("Dan Hang", "dan@example.invalid", "Delta").await;
    let (c_thr, _) = f.contact("Eve Thr", "eve@example.invalid", "Epsilon").await;
    for cid in [c_ok, c_rej, c_unk, c_hang, c_thr] {
        f.subscribe(cid, "launch", true).await;
    }

    let ed = f
        .call(
            &f.publisher,
            "newsletter_schedule",
            json!({
                "topic": "launch",
                "subject": "Launch notes",
                "body": "Hi {{first_name}}.",
                "scheduled_at": DUE,
                "max_recipients": 10
            }),
        )
        .await
        .unwrap();
    let eid: Uuid = ed["id"].as_str().unwrap().parse().unwrap();

    let mock = MockResend::new();
    mock.queue_outcome(
        "alice@example.invalid",
        DispatchOutcome::Accepted("resend-alice-1".into()),
    );
    mock.queue_outcome(
        "bob@example.invalid",
        DispatchOutcome::Rejected("MessageRejected: suppressed by provider".into()),
    );
    mock.queue_outcome("cara@example.invalid", DispatchOutcome::Unknown);
    mock.queue_hang("dan@example.invalid");
    mock.queue_outcome("eve@example.invalid", DispatchOutcome::Throttled);
    mock.queue_outcome(
        "eve@example.invalid",
        DispatchOutcome::Accepted("resend-eve-2".into()),
    );

    with_test_policy(f.policy_full(None), async {
        f.call(
            &f.owner,
            "newsletter_authorize",
            json!({"id": eid, "approve": true}),
        )
        .await
        .unwrap();

        // Run ticks until everything settles (remember throttle breaks out of a tick early).
        let worker = BroadcastWorker::new(db.clone(), mock.clone())
            .with_clock(at(DUE))
            .with_send_timeout(Duration::from_millis(50));
        worker.tick().await.unwrap();
        // Run another tick at DUE+1s to pick up remaining non-throttled recipients if eve came first.
        BroadcastWorker::new(db.clone(), mock.clone())
            .with_clock(plus(DUE, 1))
            .with_send_timeout(Duration::from_millis(50))
            .tick()
            .await
            .unwrap();

        // Before throttle backoff (30s) expires, eve must NOT be retried yet.
        let eve_calls_before = mock
            .sent_messages()
            .iter()
            .filter(|m| m.to == "eve@example.invalid")
            .count();
        assert_eq!(eve_calls_before, 1);

        // After backoff expires (+35s), eve retries once and succeeds.
        for offset in [35, 120, 600] {
            BroadcastWorker::new(db.clone(), mock.clone())
                .with_clock(plus(DUE, offset))
                .with_send_timeout(Duration::from_millis(50))
                .tick()
                .await
                .unwrap();
        }

        // Verify exact send counts: Unknown (cara), Hang/timeout (dan), Rejected (bob) NEVER retried!
        let sent = mock.sent_messages();
        let count_for = |addr: &str| sent.iter().filter(|m| m.to == addr).count();
        assert_eq!(count_for("alice@example.invalid"), 1);
        assert_eq!(count_for("bob@example.invalid"), 1);
        assert_eq!(count_for("cara@example.invalid"), 1);
        assert_eq!(count_for("dan@example.invalid"), 1);
        assert_eq!(count_for("eve@example.invalid"), 2);

        // Distinct per-recipient unsubscribe tokens and delivery_ids.
        let alice_msg = sent
            .iter()
            .find(|m| m.to == "alice@example.invalid")
            .unwrap();
        let eve_msg = sent.iter().find(|m| m.to == "eve@example.invalid").unwrap();
        assert_ne!(alice_msg.delivery_id, eve_msg.delivery_id);
        assert_ne!(alice_msg.unsubscribe_url, eve_msg.unsubscribe_url);

        let rep = f
            .call(&f.owner, "newsletter_report", json!({"id": eid}))
            .await
            .unwrap();
        assert_eq!(rep["edition"]["status"], "completed");
        assert_eq!(rep["counts"]["accepted"], 2);
        assert_eq!(rep["counts"]["failed"], 1);
        assert_eq!(rep["counts"]["unknown"], 2);
    })
    .await;

    // Crashed worker lease expiration: a row stuck in `dispatching` past `lease_until` becomes `unknown`, NEVER retried.
    let (c_crash, _) = f
        .contact("Crash Case", "crash@example.invalid", "CrashCo")
        .await;
    f.subscribe(c_crash, "crash-topic", true).await;
    let ed2 = f
        .call(
            &f.publisher,
            "newsletter_schedule",
            json!({
                "topic": "crash-topic",
                "subject": "Crash test",
                "body": "Body",
                "scheduled_at": DUE,
                "max_recipients": 5
            }),
        )
        .await
        .unwrap();
    let eid2: Uuid = ed2["id"].as_str().unwrap().parse().unwrap();

    with_test_policy(f.policy_full(None), async {
        f.call(
            &f.owner,
            "newsletter_authorize",
            json!({"id": eid2, "approve": true}),
        )
        .await
        .unwrap();

        // Simulate worker claiming the row and crashing before recording any outcome.
        sqlx::query(
            r#"UPDATE broadcast_deliveries
               SET status = 'dispatching',
                   lease_id = gen_random_uuid(),
                   lease_until = $2,
                   attempts = 1,
                   last_attempt_at = $3
               WHERE edition_id = $1"#,
        )
        .bind(eid2)
        .bind(plus(DUE, 90))
        .bind(at(DUE))
        .execute(&db)
        .await
        .unwrap();
        sqlx::query("UPDATE broadcast_editions SET status = 'sending' WHERE id = $1")
            .bind(eid2)
            .execute(&db)
            .await
            .unwrap();

        let mock_after_crash = MockResend::new();
        // Before lease_until: still dispatching, zero sends.
        BroadcastWorker::new(db.clone(), mock_after_crash.clone())
            .with_clock(plus(DUE, 89))
            .tick()
            .await
            .unwrap();
        assert!(mock_after_crash.sent_messages().is_empty());

        // At lease_until: transitions directly to `unknown`, zero sends, edition completes!
        BroadcastWorker::new(db.clone(), mock_after_crash.clone())
            .with_clock(plus(DUE, 90))
            .tick()
            .await
            .unwrap();
        assert!(mock_after_crash.sent_messages().is_empty());

        let rep2 = f
            .call(&f.owner, "newsletter_report", json!({"id": eid2}))
            .await
            .unwrap();
        assert_eq!(rep2["edition"]["status"], "completed");
        assert_eq!(rep2["counts"]["unknown"], 1);
    })
    .await;
}

#[sqlx::test]
async fn resend_webhook_columns_cancel_reject_fail_closed_config_and_concurrent_workers(
    db: PgPool,
) {
    let f = Fixture::new(&db).await;
    let (c1, _) = f
        .contact("One Person", "one@example.invalid", "OneCo")
        .await;
    let (c2, _) = f
        .contact("Two Person", "two@example.invalid", "TwoCo")
        .await;
    let (c3, _) = f
        .contact("Three Person", "three@example.invalid", "ThreeCo")
        .await;
    for cid in [c1, c2, c3] {
        f.subscribe(cid, "news", true).await;
    }

    // 1. Owner reject works even while COMET_RESEND_DELIVERY is OFF.
    let ed_rej = f
        .call(
            &f.publisher,
            "newsletter_schedule",
            json!({
                "topic": "news",
                "subject": "Draft to reject",
                "body": "Body",
                "scheduled_at": DUE,
                "max_recipients": 10
            }),
        )
        .await
        .unwrap();
    let rej_out = f
        .call(
            &f.owner,
            "newsletter_authorize",
            json!({"id": ed_rej["id"], "approve": false, "reason": "wrong copy"}),
        )
        .await
        .unwrap();
    assert_eq!(rej_out["status"], "rejected");
    assert_eq!(rej_out["rejected"], 3);

    // 2. Cancel stops authorized edition before dispatch.
    let ed_cancel = f
        .call(
            &f.publisher,
            "newsletter_schedule",
            json!({
                "topic": "news",
                "subject": "Draft to cancel",
                "body": "Body",
                "scheduled_at": DUE,
                "max_recipients": 10
            }),
        )
        .await
        .unwrap();
    with_test_policy(f.policy_full(None), async {
        f.call(
            &f.owner,
            "newsletter_authorize",
            json!({"id": ed_cancel["id"], "approve": true}),
        )
        .await
        .unwrap();
        let cancelled = f
            .call(
                &f.publisher,
                "newsletter_cancel",
                json!({"id": ed_cancel["id"], "reason": "postponed"}),
            )
            .await
            .unwrap();
        assert_eq!(cancelled["status"], "cancelled");
        assert_eq!(cancelled["cancelled"], 3);

        let mock = MockResend::new();
        BroadcastWorker::new(db.clone(), mock.clone())
            .with_clock(at(DUE))
            .tick()
            .await
            .unwrap();
        assert!(mock.sent_messages().is_empty());
    })
    .await;

    // 3. Concurrent workers + unconfigured Resend fail-closed + Resend webhook status/open/click updates + bounce exclusion.
    let ed_live = f
        .call(
            &f.publisher,
            "newsletter_schedule",
            json!({
                "topic": "news",
                "subject": "Live edition",
                "body": "Hi {{first_name}}.",
                "scheduled_at": DUE,
                "max_recipients": 10
            }),
        )
        .await
        .unwrap();
    let eid_live: Uuid = ed_live["id"].as_str().unwrap().parse().unwrap();

    with_test_policy(f.policy_full(None), async {
        f.call(
            &f.owner,
            "newsletter_authorize",
            json!({"id": eid_live, "approve": true}),
        )
        .await
        .unwrap();

        // Fail closed when resend::configured() == false.
        let unconfigured = MockResend::new();
        unconfigured.set_configured(false);
        BroadcastWorker::new(db.clone(), unconfigured.clone())
            .with_clock(at(DUE))
            .tick()
            .await
            .unwrap();
        assert!(unconfigured.sent_messages().is_empty());

        // Fail closed when COMET_RESEND_FROM or COMET_PUBLIC_URL is missing.
        let missing_from = BroadcastPolicy::parse(
            Some("enabled"),
            Some(&f.workspace_id.to_string()),
            Some("enabled"),
            None,
            None,
            Some(PUBLIC_URL),
        );
        with_test_policy(missing_from, async {
            let m = MockResend::new();
            BroadcastWorker::new(db.clone(), m.clone())
                .with_clock(at(DUE))
                .tick()
                .await
                .unwrap();
            assert!(m.sent_messages().is_empty());
        })
        .await;

        let missing_public_url = BroadcastPolicy::parse(
            Some("enabled"),
            Some(&f.workspace_id.to_string()),
            Some("enabled"),
            None,
            Some(FROM_ADDR),
            None,
        );
        with_test_policy(missing_public_url, async {
            let m = MockResend::new();
            BroadcastWorker::new(db.clone(), m.clone())
                .with_clock(at(DUE))
                .tick()
                .await
                .unwrap();
            assert!(m.sent_messages().is_empty());
        })
        .await;

        // Fail closed when COMET_RESEND_DELIVERY is turned OFF after authorization.
        let delivery_off = BroadcastPolicy::parse(
            None,
            Some(&f.workspace_id.to_string()),
            Some("enabled"),
            None,
            Some(FROM_ADDR),
            Some(PUBLIC_URL),
        );
        with_test_policy(delivery_off, async {
            let m = MockResend::new();
            BroadcastWorker::new(db.clone(), m.clone())
                .with_clock(at(DUE))
                .tick()
                .await
                .unwrap();
            assert!(m.sent_messages().is_empty());
        })
        .await;

        // Run 3 concurrent workers on eid_live: each of the 3 recipients sent EXACTLY ONCE.
        let shared_mock = MockResend::new();
        let m1 = shared_mock.clone();
        let m2 = shared_mock.clone();
        let m3 = shared_mock.clone();
        let db1 = db.clone();
        let db2 = db.clone();
        let db3 = db.clone();
        let pol = f.policy_full(None);
        let (r1, r2, r3) = tokio::join!(
            tokio::spawn(with_test_policy(pol.clone(), async move {
                BroadcastWorker::new(db1, m1)
                    .with_clock(at(DUE))
                    .tick()
                    .await
                    .unwrap();
            })),
            tokio::spawn(with_test_policy(pol.clone(), async move {
                BroadcastWorker::new(db2, m2)
                    .with_clock(at(DUE))
                    .tick()
                    .await
                    .unwrap();
            })),
            tokio::spawn(with_test_policy(pol, async move {
                BroadcastWorker::new(db3, m3)
                    .with_clock(at(DUE))
                    .tick()
                    .await
                    .unwrap();
            })),
        );
        r1.unwrap();
        r2.unwrap();
        r3.unwrap();

        let sent = shared_mock.sent_messages();
        assert_eq!(sent.len(), 3, "expected exactly 3 sends, got {}", sent.len());

        // Simulate Resend events agent updating status, opened_at, clicked_at via shared columns.
        sqlx::query(
            "UPDATE broadcast_deliveries SET status = 'delivered', opened_at = now(), clicked_at = now() WHERE edition_id = $1 AND recipient = 'one@example.invalid'",
        )
        .bind(eid_live)
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE broadcast_deliveries SET status = 'bounced' WHERE edition_id = $1 AND recipient = 'two@example.invalid'",
        )
        .bind(eid_live)
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE broadcast_deliveries SET status = 'unsubscribed' WHERE edition_id = $1 AND recipient = 'three@example.invalid'",
        )
        .bind(eid_live)
        .execute(&db)
        .await
        .unwrap();

        let rep = f
            .call(
                &f.publisher,
                "newsletter_report",
                json!({"id": eid_live, "limit": 2}),
            )
            .await
            .unwrap();
        assert_eq!(rep["counts"]["delivered"], 1);
        assert_eq!(rep["counts"]["bounced"], 1);
        assert_eq!(rep["counts"]["unsubscribed"], 1);
        assert_eq!(rep["counts"]["opened"], 1);
        assert_eq!(rep["counts"]["clicked"], 1);
        assert_eq!(rep["counts"]["sent"], 3);
        assert_eq!(rep["deliveries"].as_array().unwrap().len(), 2);
        let page2 = f
            .call(
                &f.publisher,
                "newsletter_report",
                json!({"id": eid_live, "after_id": rep["after_id"], "limit": 2}),
            )
            .await
            .unwrap();
        assert_eq!(page2["deliveries"].as_array().unwrap().len(), 1);

        // Workspace list report filters by status/topic.
        let list = f
            .call(
                &f.publisher,
                "newsletter_report",
                json!({"topic": "NEWS", "status": "completed"}),
            )
            .await
            .unwrap();
        assert_eq!(list["editions"].as_array().unwrap().len(), 1);
        assert_eq!(list["editions"][0]["id"], json!(eid_live));

        // A soft bounce (`status = 'bounced'` without a row in `ses_suppressions`) must NOT
        // exclude two@example.invalid from future editions.
        let next_ed = f
            .call(
                &f.publisher,
                "newsletter_schedule",
                json!({
                    "topic": "news",
                    "subject": "Followup edition",
                    "body": "Body",
                    "scheduled_at": DUE,
                    "max_recipients": 10
                }),
            )
            .await
            .unwrap();
        assert_eq!(next_ed["recipients"], 3);
        assert_eq!(next_ed["excluded_by_suppression"], 0);
        let _ = c2;
    })
    .await;
}

#[sqlx::test]
async fn broadcast_gate_revoked_before_tick_and_throttle_exhaustion_and_consent_revocation(
    db: PgPool,
) {
    let f = Fixture::new(&db).await;
    let ws = f.workspace_id.to_string();
    let (c_prospect, _) = f
        .contact("Prospect One", "p1@example.invalid", "P1Co")
        .await;
    let (c_unsub_retry, _) = f.contact("Unsub Retry", "ur@example.invalid", "URCo").await;
    let (c_exhaust, _) = f
        .contact("Exhaust Retry", "ex@example.invalid", "EXCo")
        .await;
    f.subscribe(c_prospect, "g1", true).await;
    f.subscribe(c_unsub_retry, "g2", true).await;
    f.subscribe(c_exhaust, "g3", true).await;

    // 1. Authorized while COMET_NEWSLETTER_BROADCASTS=enabled, then turned OFF before tick
    //    (even with COMET_PROSPECT_OUTREACH=enabled) -> blocked.
    let ed1 = f
        .call(
            &f.publisher,
            "newsletter_schedule",
            json!({
                "topic": "g1",
                "subject": "Gate test",
                "body": "Body",
                "scheduled_at": DUE,
                "max_recipients": 5
            }),
        )
        .await
        .unwrap();
    let eid1: Uuid = ed1["id"].as_str().unwrap().parse().unwrap();
    with_test_policy(f.policy_full(None), async {
        f.call(
            &f.owner,
            "newsletter_authorize",
            json!({"id": eid1, "approve": true}),
        )
        .await
        .unwrap();
    })
    .await;
    let revoked_policy = policy_from(&[
        ("COMET_RESEND_DELIVERY", "enabled"),
        ("COMET_NEWSLETTER_WORKSPACE", ws.as_str()),
        ("COMET_PROSPECT_OUTREACH", "enabled"),
        ("COMET_NEWSLETTER_TEST_RECIPIENT", "other@example.invalid"),
        ("COMET_RESEND_FROM", FROM_ADDR),
        ("COMET_PUBLIC_URL", PUBLIC_URL),
    ]);
    with_test_policy(revoked_policy, async {
        let mock = MockResend::new();
        BroadcastWorker::new(db.clone(), mock.clone())
            .with_clock(at(DUE))
            .tick()
            .await
            .unwrap();
        assert!(mock.sent_messages().is_empty());
        let rep = f
            .call(&f.owner, "newsletter_report", json!({"id": eid1}))
            .await
            .unwrap();
        assert_eq!(rep["edition"]["status"], "completed");
        assert_eq!(rep["counts"]["blocked"], 1);
    })
    .await;

    // 2. Throttled on attempt 1, then contact unsubscribes before attempt 2 -> skipped without retry send.
    let ed2 = f
        .call(
            &f.publisher,
            "newsletter_schedule",
            json!({
                "topic": "g2",
                "subject": "Retry consent test",
                "body": "Body",
                "scheduled_at": DUE,
                "max_recipients": 5
            }),
        )
        .await
        .unwrap();
    let eid2: Uuid = ed2["id"].as_str().unwrap().parse().unwrap();
    with_test_policy(f.policy_full(None), async {
        f.call(
            &f.owner,
            "newsletter_authorize",
            json!({"id": eid2, "approve": true}),
        )
        .await
        .unwrap();
        let mock = MockResend::new();
        mock.queue_outcome("ur@example.invalid", DispatchOutcome::Throttled);
        BroadcastWorker::new(db.clone(), mock.clone())
            .with_clock(at(DUE))
            .tick()
            .await
            .unwrap();
        assert_eq!(mock.sent_messages().len(), 1);

        // Unsubscribe before backoff expires.
        f.subscribe(c_unsub_retry, "g2", false).await;
        BroadcastWorker::new(db.clone(), mock.clone())
            .with_clock(plus(DUE, 60))
            .tick()
            .await
            .unwrap();
        assert_eq!(mock.sent_messages().len(), 1);
        let rep = f
            .call(&f.owner, "newsletter_report", json!({"id": eid2}))
            .await
            .unwrap();
        assert_eq!(rep["edition"]["status"], "completed");
        assert_eq!(rep["counts"]["skipped"], 1);
    })
    .await;

    // 3. Repeated throttling exhausts MAX_THROTTLE_ATTEMPTS and transitions to `failed`.
    let ed3 = f
        .call(
            &f.publisher,
            "newsletter_schedule",
            json!({
                "topic": "g3",
                "subject": "Throttle exhaust test",
                "body": "Body",
                "scheduled_at": DUE,
                "max_recipients": 5
            }),
        )
        .await
        .unwrap();
    let eid3: Uuid = ed3["id"].as_str().unwrap().parse().unwrap();
    with_test_policy(f.policy_full(None), async {
        f.call(
            &f.owner,
            "newsletter_authorize",
            json!({"id": eid3, "approve": true}),
        )
        .await
        .unwrap();
        let mock = MockResend::new();
        for _ in 0..MAX_THROTTLE_ATTEMPTS {
            mock.queue_outcome("ex@example.invalid", DispatchOutcome::Throttled);
        }
        let mut cursor = at(DUE);
        for _ in 0..MAX_THROTTLE_ATTEMPTS + 2 {
            BroadcastWorker::new(db.clone(), mock.clone())
                .with_clock(cursor)
                .tick()
                .await
                .unwrap();
            cursor += chrono::Duration::seconds(1000);
        }
        assert_eq!(mock.sent_messages().len(), MAX_THROTTLE_ATTEMPTS as usize);
        let rep = f
            .call(&f.owner, "newsletter_report", json!({"id": eid3}))
            .await
            .unwrap();
        assert_eq!(rep["edition"]["status"], "completed");
        assert_eq!(rep["counts"]["failed"], 1);
    })
    .await;
}

#[sqlx::test]
async fn ses_suppressions_and_unsub_resub_no_auto_resurrection(db: PgPool) {
    let f = Fixture::new(&db).await;
    let (c_sched_hb, _) = f
        .contact("Hard Bounce Pre", "hb-pre@example.invalid", "HBCo")
        .await;
    let (c_sched_cmp, _) = f
        .contact("Complaint Pre", "cmp-pre@example.invalid", "CmpCo")
        .await;
    let (c_disp_hb, _) = f
        .contact("Hard Bounce Late", "hb-late@example.invalid", "LateCo")
        .await;
    let (c_disp_cmp, _) = f
        .contact("Complaint Late", "cmp-late@example.invalid", "LateCmpCo")
        .await;
    let (c_resub_pre_auth, _) = f
        .contact("Resub PreAuth", "resub-pre@example.invalid", "ResubCo")
        .await;
    let (c_resub_post_auth, _) = f
        .contact("Resub PostAuth", "resub-post@example.invalid", "Resub2Co")
        .await;
    let (c_ok, _) = f
        .contact("Clean Sub", "clean@example.invalid", "CleanCo")
        .await;

    for cid in [
        c_sched_hb,
        c_sched_cmp,
        c_disp_hb,
        c_disp_cmp,
        c_resub_pre_auth,
        c_resub_post_auth,
        c_ok,
    ] {
        f.subscribe(cid, "updates", true).await;
    }

    // 1. Pre-existing ses_suppressions rows (hard_bounce & complaint) are excluded at schedule time.
    sqlx::query(
        "INSERT INTO ses_suppressions(workspace_id, email, reason, occurred_at) VALUES ($1, 'hb-pre@example.invalid', 'hard_bounce',now()), ($1, 'cmp-pre@example.invalid', 'complaint',now())",
    )
    .bind(f.workspace_id)
    .execute(&db)
    .await
    .unwrap();

    let ed = f
        .call(
            &f.publisher,
            "newsletter_schedule",
            json!({
                "topic": "updates",
                "subject": "Updates for {{first_name}}",
                "body": "Hi {{name}}.",
                "scheduled_at": DUE,
                "max_recipients": 10
            }),
        )
        .await
        .unwrap();
    assert_eq!(ed["recipients"], 5);
    assert_eq!(ed["excluded_by_suppression"], 2);
    let eid: Uuid = ed["id"].as_str().unwrap().parse().unwrap();

    // 2. Unsubscribe + resubscribe BEFORE authorization (leaving contacts.version unchanged and
    //    subscriptions.subscribed=true!) MUST NOT resurrect the stale scheduled edition.
    f.subscribe(c_resub_pre_auth, "updates", false).await;
    sqlx::query(
        "INSERT INTO events(workspace_id, actor_id, kind, contact_id, detail) VALUES($1, $2, 'subscription.changed', $3, $4)",
    )
    .bind(f.workspace_id)
    .bind(f.owner.id)
    .bind(c_resub_pre_auth)
    .bind(json!({"contact_id": c_resub_pre_auth, "topic": "updates", "subscribed": false}))
    .execute(&db)
    .await
    .unwrap();
    f.subscribe(c_resub_pre_auth, "updates", true).await;

    with_test_policy(f.policy_full(None), async {
        let auth = f
            .call(
                &f.owner,
                "newsletter_authorize",
                json!({"id": eid, "approve": true}),
            )
            .await
            .unwrap();
        assert_eq!(auth["queued"], 4);
        assert_eq!(auth["skipped"], 1);

        // 3. After authorization and BEFORE final dispatch:
        //    - hb-late gets a hard_bounce in ses_suppressions
        //    - cmp-late gets a complaint in ses_suppressions
        //    - resub-post unsubscribes AND resubscribes via raw subscription update (even without events!)
        sqlx::query(
            "INSERT INTO ses_suppressions(workspace_id, email, reason, occurred_at) VALUES ($1, 'hb-late@example.invalid', 'hard_bounce',now()), ($1, 'cmp-late@example.invalid', 'complaint',now())",
        )
        .bind(f.workspace_id)
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE subscriptions SET subscribed = false, updated_at = updated_at + interval '1 second' WHERE workspace_id = $1 AND contact_id = $2 AND topic = 'updates'",
        )
        .bind(f.workspace_id)
        .bind(c_resub_post_auth)
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE subscriptions SET subscribed = true, updated_at = updated_at + interval '1 second' WHERE workspace_id = $1 AND contact_id = $2 AND topic = 'updates'",
        )
        .bind(f.workspace_id)
        .bind(c_resub_post_auth)
        .execute(&db)
        .await
        .unwrap();

        let mock = MockResend::new();
        BroadcastWorker::new(db.clone(), mock.clone())
            .with_clock(at(DUE))
            .tick()
            .await
            .unwrap();

        // Only clean@example.invalid is sent!
        let sent = mock.sent_messages();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].to, "clean@example.invalid");

        let rep = f
            .call(&f.owner, "newsletter_report", json!({"id": eid}))
            .await
            .unwrap();
        assert_eq!(rep["edition"]["status"], "completed");
        assert_eq!(rep["counts"]["accepted"], 1);
        assert_eq!(rep["counts"]["skipped"], 4);

        // Verify exact skip reasons for ses_suppressions and anti-resurrection.
        let deliveries = rep["deliveries"].as_array().unwrap();
        let reason_for = |addr: &str| {
            deliveries
                .iter()
                .find(|d| d["recipient"] == addr)
                .unwrap()["reason"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        assert!(reason_for("hb-late@example.invalid").contains("hard_bounce"));
        assert!(reason_for("cmp-late@example.invalid").contains("complaint"));
        assert!(reason_for("resub-pre@example.invalid").contains("not resurrected"));
        assert!(reason_for("resub-post@example.invalid").contains("not resurrected"));

        // 4. Mark clean@example.invalid's delivery as a soft bounce (`status = 'bounced'` with NO
        //    ses_suppressions row). It must STILL be included and dispatched in a brand-new edition,
        //    along with resub-pre and resub-post, while all four ses_suppressions addresses stay excluded.
        sqlx::query(
            "UPDATE broadcast_deliveries SET status = 'bounced' WHERE edition_id = $1 AND recipient = 'clean@example.invalid'",
        )
        .bind(eid)
        .execute(&db)
        .await
        .unwrap();

        let fresh = f
            .call(
                &f.publisher,
                "newsletter_schedule",
                json!({
                    "topic": "updates",
                    "subject": "Fresh edition",
                    "body": "Hi {{first_name}}.",
                    "scheduled_at": DUE,
                    "max_recipients": 10
                }),
            )
            .await
            .unwrap();
        assert_eq!(fresh["recipients"], 3);
        assert_eq!(fresh["excluded_by_suppression"], 4);

        let fresh_id: Uuid = fresh["id"].as_str().unwrap().parse().unwrap();
        f.call(
            &f.owner,
            "newsletter_authorize",
            json!({"id": fresh_id, "approve": true}),
        )
        .await
        .unwrap();
        let mock_fresh = MockResend::new();
        BroadcastWorker::new(db.clone(), mock_fresh.clone())
            .with_clock(at(DUE))
            .tick()
            .await
            .unwrap();
        let sent_addrs: Vec<String> = mock_fresh
            .sent_messages()
            .into_iter()
            .map(|m| m.to)
            .collect();
        assert_eq!(sent_addrs.len(), 3);
        assert!(sent_addrs.contains(&"clean@example.invalid".to_owned()));
        assert!(sent_addrs.contains(&"resub-pre@example.invalid".to_owned()));
        assert!(sent_addrs.contains(&"resub-post@example.invalid".to_owned()));

        // 5. Changing a hard-bounced contact to a brand-new email address allows future opted-in sends.
        sqlx::query(
            "UPDATE contacts SET email = 'hb-pre-new@example.invalid', version = version + 1 WHERE id = $1",
        )
        .bind(c_sched_hb)
        .execute(&db)
        .await
        .unwrap();
        let after_email_change = f
            .call(
                &f.publisher,
                "newsletter_schedule",
                json!({
                    "topic": "updates",
                    "subject": "After address change",
                    "body": "Body",
                    "scheduled_at": DUE,
                    "max_recipients": 10
                }),
            )
            .await
            .unwrap();
        assert_eq!(after_email_change["recipients"], 4);
        assert_eq!(after_email_change["excluded_by_suppression"], 3);
    })
    .await;
}

#[sqlx::test]
async fn account_refusal_pauses_edition_until_owner_reauthorizes(db: PgPool) {
    let f = Fixture::new(&db).await;
    let mock = MockResend::new();
    for email in ["first@example.invalid", "second@example.invalid"] {
        let (id, _) = f.contact("Reader", email, "Example").await;
        f.subscribe(id, "weekly", true).await;
        mock.queue_outcome(email, DispatchOutcome::Paused("Sending paused".into()));
    }
    let scheduled=f.call(&f.publisher,"newsletter_schedule",json!({
        "topic":"weekly","subject":"Weekly","body":"News","scheduled_at":DUE,"max_recipients":2
    })).await.unwrap();
    let id = scheduled["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    with_test_policy(f.policy_full(None),async {
        f.call(&f.owner,"newsletter_authorize",json!({"id":id,"approve":true,"content_sha256":scheduled["content_sha256"]})).await.unwrap();
        for i in [0,120]{
            BroadcastWorker::new(db.clone(),mock.clone()).with_clock(plus(DUE,i)).tick().await.unwrap();
        }
        assert_eq!(mock.sent_messages().len(),1);
        let report=f.call(&f.publisher,"newsletter_report",json!({"id":id})).await.unwrap();
        assert_eq!(report["edition"]["status"],"pending_authorization");
        let pending:i64=sqlx::query_scalar("SELECT count(*) FROM broadcast_deliveries WHERE edition_id=$1 AND status='pending' AND lease_id IS NULL").bind(id).fetch_one(&db).await.unwrap();
        assert_eq!(pending,2);
        let resumed=f.call(&f.owner,"newsletter_authorize",json!({"id":id,"approve":true,"content_sha256":scheduled["content_sha256"]})).await.unwrap();
        assert_eq!(resumed["queued"],2);
    }).await;
}

#[sqlx::test]
async fn two_tenant_loopback_broadcast_verified_domains_isolated_keys_and_gates(db: PgPool) {
    #[derive(Clone)]
    struct RecordedEmail {
        auth_ok: bool,
        body: Value,
    }

    struct LoopbackState {
        expected_key: String,
        fail_with: Option<(StatusCode, Value)>,
        recorded: Vec<RecordedEmail>,
    }

    async fn handle_send(
        State(state): State<Arc<Mutex<LoopbackState>>>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> Response {
        let fail = {
            let mut s = state.lock().unwrap();
            let expected = format!("Bearer {}", s.expected_key);
            let auth_ok = headers.get("authorization").and_then(|v| v.to_str().ok())
                == Some(expected.as_str());
            s.recorded.push(RecordedEmail { auth_ok, body });
            s.fail_with.clone()
        };
        if let Some((status, err_body)) = fail {
            return (status, Json(err_body)).into_response();
        }
        (StatusCode::OK, Json(json!({"id": Uuid::new_v4()}))).into_response()
    }

    async fn start_mock(
        expected_key: &str,
    ) -> (
        String,
        Arc<Mutex<LoopbackState>>,
        tokio::task::JoinHandle<()>,
    ) {
        let state = Arc::new(Mutex::new(LoopbackState {
            expected_key: expected_key.to_owned(),
            fail_with: None,
            recorded: Vec::new(),
        }));
        let app = Router::new()
            .route("/emails", post(handle_send))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), state, handle)
    }

    let tenant_a = Fixture::new(&db).await;
    let tenant_b = Fixture::new(&db).await;
    let tenant_bad = Fixture::new(&db).await;
    let tenant_unknown = Fixture::new(&db).await;

    let key_a = "re_fictional_bcast_tenant_a_0001";
    let key_b = "re_fictional_bcast_tenant_b_0002";
    let (url_a, state_a, handle_a) = start_mock(key_a).await;
    let (url_b, state_b, handle_b) = start_mock(key_b).await;

    let (a_shared, _) = tenant_a
        .contact("Shared Reader", "shared@reader.example.invalid", "SharedCo")
        .await;
    let (a_alice, _) = tenant_a
        .contact("Alice Alpha", "alice@a.example.invalid", "AlphaCo")
        .await;
    tenant_a.subscribe(a_shared, "weekly", true).await;
    tenant_a.subscribe(a_alice, "weekly", true).await;

    let (b_owner, _) = tenant_b
        .contact("Beta Owner", "owner@b.example.invalid", "BetaCo")
        .await;
    let (b_shared, _) = tenant_b
        .contact("Shared Reader", "shared@reader.example.invalid", "SharedCo")
        .await;
    tenant_b.subscribe(b_owner, "weekly", true).await;
    tenant_b.subscribe(b_shared, "weekly", true).await;

    let (bad_sub, _) = tenant_bad
        .contact("Bad Reader", "bad@example.invalid", "BadCo")
        .await;
    tenant_bad.subscribe(bad_sub, "weekly", true).await;
    let (unk_sub, _) = tenant_unknown
        .contact("Unknown Reader", "unk@example.invalid", "UnkCo")
        .await;
    tenant_unknown.subscribe(unk_sub, "weekly", true).await;

    let tenants_json = json!({
        tenant_a.workspace_id.to_string(): {
            "enabled": true,
            "api_key_ref": "env:COMET_RESEND_KEY_A",
            "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_A",
            "domain": "mail.a.example.invalid",
            "require_verified_domain": true,
            "broadcasts_enabled": true
        },
        tenant_b.workspace_id.to_string(): {
            "enabled": true,
            "api_key_ref": "env:COMET_RESEND_KEY_B",
            "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_B",
            "require_verified_domain": true,
            "broadcasts_enabled": false,
            "test_recipient": "owner@b.example.invalid"
        },
        tenant_bad.workspace_id.to_string(): {
            "enabled": true,
            "api_key_ref": "env:COMET_RESEND_KEY_MISSING",
            "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_A",
            "domain": "mail.bad.example.invalid",
            "broadcasts_enabled": true
        }
    })
    .to_string();

    let runtime = crate::resend::TestResendRuntime::from_env(&[
        ("COMET_RESEND_DELIVERY", "enabled"),
        ("COMET_NEWSLETTER_BROADCASTS", "enabled"),
        ("COMET_PUBLIC_URL", PUBLIC_URL),
        ("COMET_RESEND_FROM", "login@platform.example.invalid"),
        ("COMET_RESEND_API_KEY", "re_fictional_platform_login_key"),
        ("COMET_RESEND_TENANTS", &tenants_json),
        ("COMET_RESEND_KEY_A", key_a),
        ("COMET_RESEND_KEY_B", key_b),
        (
            "COMET_RESEND_WEBHOOK_A",
            "whsec_n0wqjht9A2X0qcHoLWswdKXhydL4tAdj",
        ),
        (
            "COMET_RESEND_WEBHOOK_B",
            "whsec_PI8abpLUC3XhWow/YLkk134qQci1A59tSnwukfCzhlQ=",
        ),
    ])
    .with_endpoint(tenant_a.workspace_id, &url_a)
    .with_endpoint(tenant_b.workspace_id, &url_b);

    let ed_a = tenant_a
        .call(
            &tenant_a.publisher,
            "newsletter_schedule",
            json!({
                "topic": "weekly",
                "subject": "Alpha Dispatch for {{first_name}}",
                "body": "Hello {{name}} from Alpha.",
                "scheduled_at": DUE,
                "max_recipients": 10
            }),
        )
        .await
        .unwrap();
    let eid_a: Uuid = ed_a["id"].as_str().unwrap().parse().unwrap();
    let hash_a = ed_a["content_sha256"].as_str().unwrap().to_owned();

    let ed_b = tenant_b
        .call(
            &tenant_b.publisher,
            "newsletter_schedule",
            json!({
                "topic": "weekly",
                "subject": "Beta Dispatch for {{first_name}}",
                "body": "Hello {{name}} from Beta.",
                "scheduled_at": DUE,
                "max_recipients": 10
            }),
        )
        .await
        .unwrap();
    let eid_b: Uuid = ed_b["id"].as_str().unwrap().parse().unwrap();
    let hash_b = ed_b["content_sha256"].as_str().unwrap().to_owned();

    let ed_bad = tenant_bad
        .call(
            &tenant_bad.publisher,
            "newsletter_schedule",
            json!({
                "topic": "weekly",
                "subject": "Broken Tenant",
                "body": "Body",
                "scheduled_at": DUE,
                "max_recipients": 5
            }),
        )
        .await
        .unwrap();
    let ed_unk = tenant_unknown
        .call(
            &tenant_unknown.publisher,
            "newsletter_schedule",
            json!({
                "topic": "weekly",
                "subject": "Unknown Tenant",
                "body": "Body",
                "scheduled_at": DUE,
                "max_recipients": 5
            }),
        )
        .await
        .unwrap();

    crate::resend::with_test_runtime(runtime, async {
        // 1. Before workspace_sender_domains is verified, crm::run newsletter_authorize fails closed
        //    under real tenant RLS, and outreach::snapshot reports resend_ready=false.
        let unverified_err = crate::crm::run(
            &db,
            &tenant_a.owner,
            "newsletter_authorize",
            json!({"id": eid_a, "content_sha256": hash_a, "approve": true}),
            Some(&Uuid::new_v4().to_string()),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(unverified_err.contains("verified"), "{unverified_err}");

        {
            let mut tx = db.begin().await.unwrap();
            crate::tenant_scope::enter(&mut tx, tenant_a.workspace_id)
                .await
                .unwrap();
            let snap = outreach::snapshot(&mut tx, &tenant_a.owner).await.unwrap();
            assert_eq!(snap["resend_ready"], false);
            assert_eq!(snap["newsletter_broadcasts_enabled"], false);
            tx.rollback().await.unwrap();
        }

        // Misconfigured (missing API key env var) and unknown workspaces fail closed.
        assert!(
            crate::crm::run(
                &db,
                &tenant_bad.owner,
                "newsletter_authorize",
                json!({"id": ed_bad["id"], "content_sha256": ed_bad["content_sha256"], "approve": true}),
                Some(&Uuid::new_v4().to_string()),
            )
            .await
            .is_err()
        );
        assert!(
            crate::crm::run(
                &db,
                &tenant_unknown.owner,
                "newsletter_authorize",
                json!({"id": ed_unk["id"], "content_sha256": ed_unk["content_sha256"], "approve": true}),
                Some(&Uuid::new_v4().to_string()),
            )
            .await
            .is_err()
        );

        // 2. Mark Tenant A and Tenant B domains as verified in workspace_sender_domains.
        sqlx::query(
            "INSERT INTO workspace_sender_domains(workspace_id, domain, from_address, status, provider_domain_id, records, reserved, updated_by, verified_at, last_checked_at)
             VALUES ($1, 'mail.a.example.invalid', 'news@mail.a.example.invalid', 'verified', $2, '[]'::jsonb, true, $3, now(), now()),
                    ($4, 'mail.b.example.invalid', 'hello@mail.b.example.invalid', 'verified', $5, '[]'::jsonb, true, $6, now(), now())",
        )
        .bind(tenant_a.workspace_id)
        .bind(Uuid::new_v4().hyphenated().to_string())
        .bind(tenant_a.owner.id)
        .bind(tenant_b.workspace_id)
        .bind(Uuid::new_v4().hyphenated().to_string())
        .bind(tenant_b.owner.id)
        .execute(&db)
        .await
        .unwrap();

        {
            let mut tx = db.begin().await.unwrap();
            crate::tenant_scope::enter(&mut tx, tenant_a.workspace_id)
                .await
                .unwrap();
            let snap_a = outreach::snapshot(&mut tx, &tenant_a.owner).await.unwrap();
            assert_eq!(snap_a["resend_ready"], true);
            assert_eq!(snap_a["newsletter_broadcasts_enabled"], true);
            tx.rollback().await.unwrap();

            let mut tx = db.begin().await.unwrap();
            crate::tenant_scope::enter(&mut tx, tenant_b.workspace_id)
                .await
                .unwrap();
            let snap_b = outreach::snapshot(&mut tx, &tenant_b.owner).await.unwrap();
            assert_eq!(snap_b["resend_ready"], true);
            assert_eq!(snap_b["newsletter_broadcasts_enabled"], false);
            tx.rollback().await.unwrap();
        }

        // 3. Authorize both Tenant A (full broadcasts) and Tenant B (test-recipient only) through real crm::run.
        let auth_a = crate::crm::run(
            &db,
            &tenant_a.owner,
            "newsletter_authorize",
            json!({"id": eid_a, "content_sha256": hash_a, "approve": true}),
            Some(&Uuid::new_v4().to_string()),
        )
        .await
        .unwrap();
        assert_eq!(auth_a["newsletter_broadcasts_authorized"], true);
        assert_eq!(auth_a["allowed_by_current_policy"], 2);
        assert_eq!(auth_a["blocked_by_broadcast_gate"], 0);

        let auth_b = crate::crm::run(
            &db,
            &tenant_b.owner,
            "newsletter_authorize",
            json!({"id": eid_b, "content_sha256": hash_b, "approve": true}),
            Some(&Uuid::new_v4().to_string()),
        )
        .await
        .unwrap();
        assert_eq!(auth_b["newsletter_broadcasts_authorized"], false);
        assert_eq!(auth_b["test_recipient_only"], true);
        assert_eq!(auth_b["allowed_by_current_policy"], 1);
        assert_eq!(auth_b["blocked_by_broadcast_gate"], 1);

        // 4. Real LiveResendSender tick dispatches both tenants to their isolated loopback Resend servers.
        BroadcastWorker::new(db.clone(), LiveResendSender)
            .with_clock(at(DUE))
            .tick()
            .await
            .unwrap();

        {
            let sent_a = state_a.lock().unwrap().recorded.clone();
            assert_eq!(sent_a.len(), 2);
            assert!(sent_a.iter().all(|r| r.auth_ok));
            assert!(
                sent_a
                    .iter()
                    .all(|r| r.body["from"] == "news@mail.a.example.invalid")
            );
            assert!(sent_a.iter().all(|r| {
                r.body["tags"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t["name"] == "comet_workspace_id" && t["value"] == tenant_a.workspace_id.to_string())
            }));

            let sent_b = state_b.lock().unwrap().recorded.clone();
            assert_eq!(sent_b.len(), 1);
            assert!(sent_b[0].auth_ok);
            assert_eq!(sent_b[0].body["from"], "hello@mail.b.example.invalid");
            assert_eq!(sent_b[0].body["to"], json!(["owner@b.example.invalid"]));
            assert!(
                sent_b[0].body["tags"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t["name"] == "comet_workspace_id" && t["value"] == tenant_b.workspace_id.to_string())
            );
        }

        let rep_a = tenant_a
            .call(&tenant_a.owner, "newsletter_report", json!({"id": eid_a}))
            .await
            .unwrap();
        assert_eq!(rep_a["edition"]["status"], "completed");
        assert_eq!(rep_a["counts"]["accepted"], 2);
        assert_eq!(rep_a["runtime"]["verified_domain_required"], true);
        assert_eq!(rep_a["runtime"]["verified_domain_ready"], true);

        let rep_b = tenant_b
            .call(&tenant_b.owner, "newsletter_report", json!({"id": eid_b}))
            .await
            .unwrap();
        assert_eq!(rep_b["edition"]["status"], "completed");
        assert_eq!(rep_b["counts"]["accepted"], 1);
        assert_eq!(rep_b["counts"]["blocked"], 1);

        // 5. Suppression in Tenant A does not exclude the same email address in Tenant B.
        sqlx::query(
            "INSERT INTO ses_suppressions(workspace_id, email, reason, occurred_at) VALUES($1, 'shared@reader.example.invalid', 'hard_bounce', now())",
        )
        .bind(tenant_a.workspace_id)
        .execute(&db)
        .await
        .unwrap();

        let next_a = tenant_a
            .call(
                &tenant_a.publisher,
                "newsletter_schedule",
                json!({
                    "topic": "weekly",
                    "subject": "Alpha #2",
                    "body": "Second issue",
                    "scheduled_at": DUE,
                    "max_recipients": 10
                }),
            )
            .await
            .unwrap();
        assert_eq!(next_a["recipients"], 1);
        assert_eq!(next_a["excluded_by_suppression"], 1);

        let next_b = tenant_b
            .call(
                &tenant_b.publisher,
                "newsletter_schedule",
                json!({
                    "topic": "weekly",
                    "subject": "Beta #2",
                    "body": "Second issue",
                    "scheduled_at": DUE,
                    "max_recipients": 10
                }),
            )
            .await
            .unwrap();
        assert_eq!(next_b["recipients"], 2);
        assert_eq!(next_b["excluded_by_suppression"], 0);

        // 6. Account refusal (HTTP 403) on Tenant A pauses Tenant A without starving Tenant B in the same tick.
        let eid_a2: Uuid = next_a["id"].as_str().unwrap().parse().unwrap();
        let eid_b2: Uuid = next_b["id"].as_str().unwrap().parse().unwrap();
        crate::crm::run(
            &db,
            &tenant_a.owner,
            "newsletter_authorize",
            json!({"id": eid_a2, "content_sha256": next_a["content_sha256"], "approve": true}),
            Some(&Uuid::new_v4().to_string()),
        )
        .await
        .unwrap();
        crate::crm::run(
            &db,
            &tenant_b.owner,
            "newsletter_authorize",
            json!({"id": eid_b2, "content_sha256": next_b["content_sha256"], "approve": true}),
            Some(&Uuid::new_v4().to_string()),
        )
        .await
        .unwrap();

        state_a.lock().unwrap().fail_with = Some((
            StatusCode::FORBIDDEN,
            json!({"name": "restricted_api_key", "message": "Tenant A key revoked"}),
        ));
        let b_hits_before = state_b.lock().unwrap().recorded.len();
        BroadcastWorker::new(db.clone(), LiveResendSender)
            .with_clock(at(DUE))
            .tick()
            .await
            .unwrap();

        let rep_a2 = tenant_a
            .call(&tenant_a.owner, "newsletter_report", json!({"id": eid_a2}))
            .await
            .unwrap();
        assert_eq!(rep_a2["edition"]["status"], "pending_authorization");
        let rep_b2 = tenant_b
            .call(&tenant_b.owner, "newsletter_report", json!({"id": eid_b2}))
            .await
            .unwrap();
        assert_eq!(rep_b2["edition"]["status"], "completed");
        assert_eq!(rep_b2["counts"]["accepted"], 1);
        assert_eq!(state_b.lock().unwrap().recorded.len(), b_hits_before + 1);

        // 7. Revoking domain verification after authorization fails closed at dispatch (zero sends).
        state_a.lock().unwrap().fail_with = None;
        crate::crm::run(
            &db,
            &tenant_a.owner,
            "newsletter_authorize",
            json!({"id": eid_a2, "content_sha256": next_a["content_sha256"], "approve": true}),
            Some(&Uuid::new_v4().to_string()),
        )
        .await
        .unwrap();
        sqlx::query(
            "UPDATE workspace_sender_domains SET status = 'failed', verified_at = NULL WHERE workspace_id = $1",
        )
        .bind(tenant_a.workspace_id)
        .execute(&db)
        .await
        .unwrap();
        let a_hits_before = state_a.lock().unwrap().recorded.len();
        BroadcastWorker::new(db.clone(), LiveResendSender)
            .with_clock(at(DUE))
            .tick()
            .await
            .unwrap();
        assert_eq!(state_a.lock().unwrap().recorded.len(), a_hits_before);
    })
    .await;

    handle_a.abort();
    handle_b.abort();
}
