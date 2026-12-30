//! Unit and disposable PostgreSQL tests for contact reachability (`src/reachability.rs` and
//! `migrations/0030_reachability.sql`). All workspaces, contacts, emails, and LinkedIn profiles
//! are fictional.

use super::*;

async fn make_org(db: &PgPool, name: &str, kind: &str, owner_email: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO organizations(name, kind, owner_email, status)
         VALUES ($1, $2, $3, 'active')
         RETURNING id",
    )
    .bind(name)
    .bind(kind)
    .bind(owner_email)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn make_workspace(db: &PgPool, org_id: Option<Uuid>, name: &str) -> Uuid {
    sqlx::query_scalar("INSERT INTO workspaces(name, organization_id) VALUES ($1, $2) RETURNING id")
        .bind(name)
        .bind(org_id)
        .fetch_one(db)
        .await
        .unwrap()
}

async fn make_actor(
    db: &PgPool,
    workspace_id: Uuid,
    name: &str,
    human: bool,
    can_write: bool,
) -> Actor {
    let key_hash = Sha256::digest(Uuid::new_v4().as_bytes()).to_vec();
    sqlx::query_as(
        r#"INSERT INTO actors(
               workspace_id, name, key_hash, human, enabled,
               can_write, can_publish, send_mode, autonomy_mode
           )
           VALUES ($1, $2, $3, $4, true, $5, false, 'deny', 'review')
           RETURNING id, workspace_id, name, human, can_write, can_publish, send_mode, autonomy_mode"#,
    )
    .bind(workspace_id)
    .bind(name)
    .bind(key_hash)
    .bind(human)
    .bind(can_write)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn make_org_member(
    db: &PgPool,
    workspace_id: Uuid,
    name: &str,
    email: &str,
    role: &str,
) -> Actor {
    let actor = make_actor(db, workspace_id, name, true, true).await;
    sqlx::query(
        "INSERT INTO workspace_members(workspace_id, actor_id, email, role)
         VALUES ($1, $2, $3, $4)",
    )
    .bind(workspace_id)
    .bind(actor.id)
    .bind(email.to_ascii_lowercase())
    .bind(role)
    .execute(db)
    .await
    .unwrap();
    actor
}

async fn seed_contact(
    db: &PgPool,
    workspace_id: Uuid,
    name: &str,
    email: &str,
    suppressed: bool,
) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO contacts(workspace_id, name, email, suppressed)
         VALUES ($1, $2, $3, $4)
         RETURNING id",
    )
    .bind(workspace_id)
    .bind(name)
    .bind(email)
    .bind(suppressed)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn seed_event(
    db: &PgPool,
    workspace_id: Uuid,
    actor_id: Uuid,
    contact_id: Option<Uuid>,
    kind: &str,
    detail: Value,
) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO events(workspace_id, actor_id, kind, contact_id, detail)
         VALUES ($1, $2, $3, $4, $5)
         RETURNING id",
    )
    .bind(workspace_id)
    .bind(actor_id)
    .bind(kind)
    .bind(contact_id)
    .bind(detail)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn seed_sender(db: &PgPool, workspace_id: Uuid, channel: &str, address: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO sender_accounts(workspace_id, name, channel, address, provider, enabled)
         VALUES ($1, $2, $3, $4, 'simulation', true)
         RETURNING id",
    )
    .bind(workspace_id)
    .bind(format!("Sender {channel}"))
    .bind(channel)
    .bind(address)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn seed_approved_plan_and_pending_action(
    db: &PgPool,
    workspace_id: Uuid,
    actor_id: Uuid,
    contact_id: Uuid,
    recipient: &str,
) -> (Uuid, Uuid) {
    let audience_id: Uuid = sqlx::query_scalar(
        "INSERT INTO audiences(workspace_id, name) VALUES ($1, 'Imported') RETURNING id",
    )
    .bind(workspace_id)
    .fetch_one(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO audience_members(workspace_id, audience_id, contact_id) VALUES ($1, $2, $3)",
    )
    .bind(workspace_id)
    .bind(audience_id)
    .bind(contact_id)
    .execute(db)
    .await
    .unwrap();
    let campaign_id: Uuid = sqlx::query_scalar(
        "INSERT INTO campaigns(workspace_id, audience_id, name, status)
         VALUES ($1, $2, 'Camp', 'active')
         RETURNING id",
    )
    .bind(workspace_id)
    .bind(audience_id)
    .fetch_one(db)
    .await
    .unwrap();
    let plan_id: Uuid = sqlx::query_scalar(
        "INSERT INTO outreach_plans(
             workspace_id, campaign_id, audience_id, contact_id, actor_id, contact_version
         )
         VALUES ($1, $2, $3, $4, $5, 1)
         RETURNING id",
    )
    .bind(workspace_id)
    .bind(campaign_id)
    .bind(audience_id)
    .bind(contact_id)
    .bind(actor_id)
    .fetch_one(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO plan_versions(workspace_id, id, version, actor_id, snapshot)
         VALUES ($1, $2, 1, $3, '{}'::jsonb)",
    )
    .bind(workspace_id)
    .bind(plan_id)
    .bind(actor_id)
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO plan_decisions(workspace_id, plan_id, plan_version, actor_id, approved)
         VALUES ($1, $2, 1, $3, true)",
    )
    .bind(workspace_id)
    .bind(plan_id)
    .bind(actor_id)
    .execute(db)
    .await
    .unwrap();
    let action_id: Uuid = sqlx::query_scalar(
        "INSERT INTO actions(
             workspace_id, actor_id, contact_id, contact_version,
             recipient, subject, body, status
         )
         VALUES ($1, $2, $3, 1, $4, 'Hello', 'Body', 'pending')
         RETURNING id",
    )
    .bind(workspace_id)
    .bind(actor_id)
    .bind(contact_id)
    .bind(recipient)
    .fetch_one(db)
    .await
    .unwrap();
    (plan_id, action_id)
}

async fn run_backfill(db: &PgPool, workspace_id: Option<Uuid>) -> (i64, i64, i64, i64, i64) {
    sqlx::query_as(
        "SELECT email_unavailable_recorded, linkedin_backfilled,
                linkedin_skipped_existing, linkedin_skipped_collision,
                linkedin_skipped_invalid
         FROM comet_backfill_twenty_reachability($1)",
    )
    .bind(workspace_id)
    .fetch_one(db)
    .await
    .unwrap()
}

#[test]
fn missing_email_matches_exact_placeholder_domain_and_preserves_other_invalid_domains() {
    for placeholder in [
        "",
        "   ",
        "\t\n",
        "twenty-1@no-email.invalid",
        "TWENTY-1@NO-EMAIL.INVALID",
        "  twenty.person+1@No-Email.Invalid.  ",
        "@no-email.invalid",
    ] {
        assert!(
            missing_email(placeholder),
            "expected missing_email=true for {placeholder:?}"
        );
    }

    for non_placeholder in [
        "alice@example.invalid",
        "bob@a.invalid",
        "alice@sub.no-email.invalid",
        "alice@not-no-email.invalid",
        "no-email.invalid@acme.example",
        "alice@acme.example",
        "a@b@no-email.invalid",
        "no-email.invalid",
        "alice@no-email.invalid..",
        "alice@no-email.invalid.com",
    ] {
        assert!(
            !missing_email(non_placeholder),
            "expected missing_email=false for {non_placeholder:?}"
        );
    }
}

#[test]
fn canonicalize_linkedin_url_validates_and_normalizes_strictly() {
    assert_eq!(
        canonicalize_linkedin_url("https://www.linkedin.com/in/Fictional-Alex/").as_deref(),
        Some("https://www.linkedin.com/in/fictional-alex/")
    );
    assert_eq!(
        canonicalize_linkedin_url("https://linkedin.com/in/Fictional.Alex_1").as_deref(),
        Some("https://www.linkedin.com/in/fictional.alex_1/")
    );
    assert_eq!(
        canonicalize_linkedin_url("  www.linkedin.com/in/fictional-alex  ").as_deref(),
        Some("https://www.linkedin.com/in/fictional-alex/")
    );
    assert_eq!(
        canonicalize_linkedin_url("linkedin.com/in/fictional-alex/").as_deref(),
        Some("https://www.linkedin.com/in/fictional-alex/")
    );
    assert_eq!(
        canonicalize_linkedin_url("HTTPS://WWW.LINKEDIN.COM/in/Fictional-Alex").as_deref(),
        Some("https://www.linkedin.com/in/fictional-alex/")
    );
    assert_eq!(
        canonicalize_linkedin_url("https://www.linkedin.com/in/ACoAAAFictional01/").as_deref(),
        Some("https://www.linkedin.com/in/ACoAAAFictional01/")
    );

    for bad in [
        "",
        "   ",
        "fictional-alex",
        "none",
        "N/A",
        "http://www.linkedin.com/in/fictional-alex",
        "https://www.linkedin.com/in/fictional-alex?trk=public_profile",
        "https://www.linkedin.com/in/fictional-alex#top",
        "https://www.linkedin.com/company/fictional-corp",
        "https://www.linkedin.com/in/me/",
        "https://www.linkedin.com/in/ME",
        "https://www.linkedin.com/in/fictional-alex/details",
        "https://www.linkedin.com/in/fictional-alex//",
        "https://www.linkedin.com/IN/fictional-alex",
        "https://evil.example/in/fictional-alex",
        "https://user:pass@www.linkedin.com/in/fictional-alex",
        "https://www.linkedin.com:443/in/fictional-alex",
        "https://www.linkedin.com/in/../admin",
        "https://www.linkedin.com/in/.hidden",
        "https://www.linkedin.com/in/trailing.",
    ] {
        assert!(
            canonicalize_linkedin_url(bad).is_none(),
            "unexpectedly accepted LinkedIn URL: {bad:?}"
        );
    }

    assert_eq!(
        linkedin_slug_key("https://www.linkedin.com/in/Fictional-Alex/").as_deref(),
        Some("fictional-alex")
    );
    assert_eq!(
        linkedin_slug_key("http://linkedin.com/in/Fictional-Alex?trk=1").as_deref(),
        Some("fictional-alex")
    );
    assert_eq!(
        linkedin_slug_key("fictional-alex").as_deref(),
        Some("fictional-alex")
    );
    assert_eq!(
        linkedin_slug_key("urn:li:fsd_profile:ACoAAAFictional01").as_deref(),
        Some("acoaaafictional01")
    );
}

#[test]
fn twenty_event_detection_requires_proven_profile() {
    assert!(is_twenty_created_detail(&json!({
        "source": "twenty",
        "profile": {"id": "p-1"}
    })));
    assert!(is_twenty_created_detail(&json!({
        "provider": "Twenty CRM",
        "profile": {}
    })));
    assert!(is_twenty_created_detail(&json!({
        "profile": {
            "linkedinLinkPrimaryLinkUrl": "https://www.linkedin.com/in/fictional-alex/"
        }
    })));
    assert!(is_twenty_created_detail(&json!({
        "twenty_id": "tw_123",
        "profile": {}
    })));
    assert_eq!(
        extract_twenty_linkedin_url(&json!({
            "source": "twenty",
            "profile": {"linkedinLinkPrimaryLinkUrl": "https://linkedin.com/in/Fictional-Alex"}
        }))
        .as_deref(),
        Some("https://www.linkedin.com/in/fictional-alex/")
    );

    for non_twenty in [
        json!({"name": "Alice", "version": 1, "suppressed": true}),
        json!({"source": "twenty"}),
        json!({"source": "twenty", "profile": "not-an-object"}),
        json!({"source": "hubspot", "profile": {"linkedinLinkPrimaryLinkUrl": "https://www.linkedin.com/in/fictional-alex/"}}),
        json!({"source": "twentyone", "profile": {"id": "1"}}),
        json!({"profile": {"unrelated": true}}),
    ] {
        assert!(
            !is_twenty_created_detail(&non_twenty),
            "unexpectedly accepted non-Twenty detail: {non_twenty}"
        );
    }
}

#[test]
fn tools_schemas_are_strict_and_well_formed() {
    let list = tools();
    let names: Vec<&str> = list.iter().map(|t| t.name.as_ref()).collect();
    assert_eq!(names, TOOLS);

    for tool in &list {
        let schema = &tool.input_schema;
        assert_eq!(schema.get("type"), Some(&json!("object")), "{}", tool.name);
        assert_eq!(
            schema.get("additionalProperties"),
            Some(&json!(false)),
            "{}",
            tool.name
        );
        let props = schema
            .get("properties")
            .and_then(Value::as_object)
            .expect("properties object");
        assert!(
            !props.contains_key("workspace_id"),
            "workspace_id is injected by router, not tool schema"
        );
        let required = schema
            .get("required")
            .and_then(Value::as_array)
            .expect("required array");
        for req in required {
            let key = req.as_str().expect("required key string");
            assert!(
                props.contains_key(key),
                "required key {key} missing from {} properties",
                tool.name
            );
        }
    }
}

#[sqlx::test]
async fn sql_helpers_match_rust_helpers_exactly(db: PgPool) {
    let emails = [
        "",
        "   ",
        "twenty-1@no-email.invalid",
        "TWENTY-1@NO-EMAIL.INVALID.",
        "@no-email.invalid",
        "alice@example.invalid",
        "alice@sub.no-email.invalid",
        "no-email.invalid@acme.example",
        "a@b@no-email.invalid",
        "alice@acme.example",
    ];
    for e in emails {
        let sql_res: bool = sqlx::query_scalar("SELECT comet_missing_email($1)")
            .bind(e)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(sql_res, missing_email(e), "email parity mismatch for {e:?}");
    }

    let linkedin_urls = [
        "https://www.linkedin.com/in/Fictional-Alex/",
        "https://linkedin.com/in/Fictional.Alex_1",
        "www.linkedin.com/in/fictional-alex",
        "linkedin.com/in/fictional-alex/",
        "https://www.linkedin.com/in/ACoAAAFictional01/",
        "http://www.linkedin.com/in/fictional-alex",
        "https://www.linkedin.com/in/fictional-alex?trk=1",
        "https://www.linkedin.com/company/fictional",
        "https://www.linkedin.com/in/me/",
        "https://www.linkedin.com:443/in/fictional-alex",
        "https://www.linkedin.com/IN/fictional-alex",
        "fictional-alex",
        "",
    ];
    for u in linkedin_urls {
        let sql_res: Option<String> = sqlx::query_scalar("SELECT comet_canonical_linkedin_url($1)")
            .bind(u)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(
            sql_res,
            canonicalize_linkedin_url(u),
            "LinkedIn parity mismatch for {u:?}"
        );
    }

    let details = [
        json!({"source": "twenty", "profile": {"id": "p1"}}),
        json!({"source": "twenty_crm", "profile": {}}),
        json!({"source": "twentycrm2", "profile": {}}),
        json!({"source": "hubspot", "profile": {"linkedinLinkPrimaryLinkUrl": "https://www.linkedin.com/in/a/"}}),
        json!({"profile": {"linkedinLinkPrimaryLinkUrl": "https://www.linkedin.com/in/a/"}}),
        json!({"name": "Alice", "version": 1, "suppressed": true}),
    ];
    for d in details {
        let sql_res: bool = sqlx::query_scalar("SELECT comet_is_twenty_created_event($1)")
            .bind(&d)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(
            sql_res,
            is_twenty_created_detail(&d),
            "Twenty detail parity mismatch for {d}"
        );
    }
}

#[sqlx::test]
async fn migration_backfill_records_email_unavailable_without_unsuppressing_and_is_idempotent(
    db: PgPool,
) {
    let ws = make_workspace(&db, None, "Twenty WS").await;
    let owner = make_actor(&db, ws, "Owner", true, true).await;

    // C1: Proven Twenty contact with @no-email.invalid, suppressed=true, valid LinkedIn URL,
    // plus an approved plan and pending action to prove versioning/invalidation on backfill.
    let c1 = seed_contact(&db, ws, "Alex NoEmail", "twenty-101@no-email.invalid", true).await;
    seed_event(
        &db,
        ws,
        owner.id,
        Some(c1),
        "contact.created",
        json!({
            "source": "twenty",
            "profile": {
                "id": "tw-p-101",
                "emailsPrimaryEmail": "",
                "linkedinLinkPrimaryLinkUrl": "https://linkedin.com/in/Fictional-Alex"
            }
        }),
    )
    .await;
    let (plan_id, action_id) =
        seed_approved_plan_and_pending_action(&db, ws, owner.id, c1, "twenty-101@no-email.invalid")
            .await;

    // C2: Unproven @no-email.invalid contact (manual contact.created without Twenty profile).
    let c2 = seed_contact(
        &db,
        ws,
        "Manual Placeholder",
        "manual@no-email.invalid",
        true,
    )
    .await;
    seed_event(
        &db,
        ws,
        owner.id,
        Some(c2),
        "contact.created",
        json!({"name": "Manual Placeholder", "version": 1, "suppressed": true}),
    )
    .await;

    // C3: Normal non-placeholder @example.invalid test contact.
    let c3 = seed_contact(&db, ws, "Sim Test", "sim@example.invalid", false).await;
    seed_event(
        &db,
        ws,
        owner.id,
        Some(c3),
        "contact.created",
        json!({"source": "twenty", "profile": {"id": "tw-p-103", "emailsPrimaryEmail": "sim@example.invalid"}}),
    )
    .await;

    // C4: Proven Twenty contact WITH a real email and valid LinkedIn URL.
    let c4 = seed_contact(&db, ws, "Real Email", "real@example.invalid", false).await;
    seed_event(
        &db,
        ws,
        owner.id,
        Some(c4),
        "contact.created",
        json!({
            "source": "twenty_import",
            "profile": {
                "id": "tw-p-104",
                "emailsPrimaryEmail": "real@example.invalid",
                "linkedinLinkPrimaryLinkUrl": "www.linkedin.com/in/Fictional-Real/"
            }
        }),
    )
    .await;

    // First backfill pass.
    let first = run_backfill(&db, Some(ws)).await;
    assert_eq!(first, (1, 2, 0, 0, 0));

    // C1 MUST stay suppressed (never auto-unsuppressed!), get email_unavailable=true,
    // canonical LinkedIn address, bumped version, cancelled pending action, invalidated plan.
    let (c1_suppressed, c1_version): (bool, i64) =
        sqlx::query_as("SELECT suppressed, version FROM contacts WHERE id = $1")
            .bind(c1)
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(c1_suppressed, "migration must never auto-unsuppress");
    assert_eq!(c1_version, 2);

    let (c1_unavail, c1_source, c1_profile, c1_placeholder): (
        bool,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT email_unavailable, email_unavailable_source, source_profile_id, placeholder_email
         FROM contact_reachability_state
         WHERE workspace_id = $1 AND contact_id = $2",
    )
    .bind(ws)
    .bind(c1)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(c1_unavail);
    assert_eq!(c1_source.as_deref(), Some("twenty_import"));
    assert_eq!(c1_profile.as_deref(), Some("tw-p-101"));
    assert_eq!(
        c1_placeholder.as_deref(),
        Some("twenty-101@no-email.invalid")
    );

    let c1_li: String = sqlx::query_scalar(
        "SELECT address FROM contact_addresses WHERE workspace_id = $1 AND contact_id = $2 AND channel = 'linkedin'",
    )
    .bind(ws)
    .bind(c1)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(c1_li, "https://www.linkedin.com/in/fictional-alex/");

    let action_status: String = sqlx::query_scalar("SELECT status FROM actions WHERE id = $1")
        .bind(action_id)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(action_status, "cancelled");

    let plan_invalidated: Option<String> = sqlx::query_scalar(
        "SELECT invalidated_reason FROM plan_decisions WHERE workspace_id = $1 AND plan_id = $2",
    )
    .bind(ws)
    .bind(plan_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(plan_invalidated.as_deref(), Some("contact changed"));

    // C2 has no Twenty profile -> not written to side table, still suppressed, version 1.
    let c2_side: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM contact_reachability_state WHERE contact_id = $1)",
    )
    .bind(c2)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(!c2_side);

    // C3 untouched.
    let c3_side: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM contact_reachability_state WHERE contact_id = $1)",
    )
    .bind(c3)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(!c3_side);

    // C4 has email_unavailable=false and backfilled canonical LinkedIn address.
    let (c4_unavail, c4_li_addr): (bool, Option<String>) = sqlx::query_as(
        "SELECT email_unavailable, linkedin_backfilled_address
         FROM contact_reachability_state
         WHERE contact_id = $1",
    )
    .bind(c4)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(!c4_unavail);
    assert_eq!(
        c4_li_addr.as_deref(),
        Some("https://www.linkedin.com/in/fictional-real/")
    );

    // Second pass is strictly idempotent: zero new records, zero version bumps, zero new events.
    let events_before: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE workspace_id = $1")
            .bind(ws)
            .fetch_one(&db)
            .await
            .unwrap();
    let second = run_backfill(&db, Some(ws)).await;
    assert_eq!(second, (0, 0, 2, 0, 0));
    let events_after: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE workspace_id = $1")
            .bind(ws)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(events_before, events_after);
    let c1_ver_after: i64 = sqlx::query_scalar("SELECT version FROM contacts WHERE id = $1")
        .bind(c1)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(c1_ver_after, 2);
}

#[sqlx::test]
async fn linkedin_backfill_protects_existing_addresses_rejects_collisions_and_invalid_urls(
    db: PgPool,
) {
    let ws1 = make_workspace(&db, None, "WS1").await;
    let ws2 = make_workspace(&db, None, "WS2").await;
    let o1 = make_actor(&db, ws1, "Owner1", true, true).await;
    let o2 = make_actor(&db, ws2, "Owner2", true, true).await;

    // 1. Existing LinkedIn address must never be overwritten.
    let c_existing = seed_contact(&db, ws1, "Existing", "ex@example.invalid", false).await;
    sqlx::query(
        "INSERT INTO contact_addresses(workspace_id, contact_id, channel, address)
         VALUES ($1, $2, 'linkedin', 'https://www.linkedin.com/in/owner-chosen/')",
    )
    .bind(ws1)
    .bind(c_existing)
    .execute(&db)
    .await
    .unwrap();
    seed_event(
        &db,
        ws1,
        o1.id,
        Some(c_existing),
        "contact.created",
        json!({
            "source": "twenty",
            "profile": {"linkedinLinkPrimaryLinkUrl": "https://www.linkedin.com/in/different-url/"}
        }),
    )
    .await;

    // 2. Two contacts in same workspace claiming the same LinkedIn slug -> both skipped!
    let c_dup1 = seed_contact(&db, ws1, "Dup1", "dup1@example.invalid", false).await;
    let c_dup2 = seed_contact(&db, ws1, "Dup2", "dup2@example.invalid", false).await;
    seed_event(
        &db,
        ws1,
        o1.id,
        Some(c_dup1),
        "contact.created",
        json!({
            "source": "twenty",
            "profile": {"linkedinLinkPrimaryLinkUrl": "https://linkedin.com/in/Shared-Person"}
        }),
    )
    .await;
    seed_event(
        &db,
        ws1,
        o1.id,
        Some(c_dup2),
        "contact.created",
        json!({
            "source": "twenty",
            "profile": {"linkedinLinkPrimaryLinkUrl": "https://www.linkedin.com/in/shared-person/"}
        }),
    )
    .await;

    // 3. Candidate colliding with another contact's existing bare slug -> skipped!
    let c_holder = seed_contact(&db, ws1, "Holder", "holder@example.invalid", false).await;
    sqlx::query(
        "INSERT INTO contact_addresses(workspace_id, contact_id, channel, address)
         VALUES ($1, $2, 'linkedin', 'fictional-taken')",
    )
    .bind(ws1)
    .bind(c_holder)
    .execute(&db)
    .await
    .unwrap();
    let c_hit = seed_contact(&db, ws1, "Hit", "hit@example.invalid", false).await;
    seed_event(
        &db,
        ws1,
        o1.id,
        Some(c_hit),
        "contact.created",
        json!({
            "source": "twenty",
            "profile": {"linkedinLinkPrimaryLinkUrl": "https://www.linkedin.com/in/Fictional-Taken/"}
        }),
    )
    .await;

    // 4. Single contact with two conflicting Twenty LinkedIn URLs -> skipped!
    let c_multi = seed_contact(&db, ws1, "Multi", "multi@example.invalid", false).await;
    seed_event(
        &db,
        ws1,
        o1.id,
        Some(c_multi),
        "contact.created",
        json!({
            "source": "twenty",
            "profile": {"linkedinLinkPrimaryLinkUrl": "https://www.linkedin.com/in/slug-one/"}
        }),
    )
    .await;
    seed_event(
        &db,
        ws1,
        o1.id,
        Some(c_multi),
        "contact.created",
        json!({
            "source": "twenty",
            "profile": {"linkedinLinkPrimaryLinkUrl": "https://www.linkedin.com/in/slug-two/"}
        }),
    )
    .await;

    // 5. Invalid URLs (company page, http, query) -> skipped!
    let c_bad = seed_contact(&db, ws1, "Bad", "bad@example.invalid", false).await;
    seed_event(
        &db,
        ws1,
        o1.id,
        Some(c_bad),
        "contact.created",
        json!({
            "source": "twenty",
            "profile": {"linkedinLinkPrimaryLinkUrl": "https://www.linkedin.com/company/fictional"}
        }),
    )
    .await;

    // 6. Workspace 2 contact using 'fictional-taken' does NOT collide with WS1!
    let c_ws2 = seed_contact(&db, ws2, "WS2 Person", "ws2@example.invalid", false).await;
    seed_event(
        &db,
        ws2,
        o2.id,
        Some(c_ws2),
        "contact.created",
        json!({
            "source": "twenty",
            "profile": {"linkedinLinkPrimaryLinkUrl": "https://www.linkedin.com/in/Fictional-Taken"}
        }),
    )
    .await;

    let ws1_res = run_backfill(&db, Some(ws1)).await;
    assert_eq!(ws1_res, (0, 0, 1, 4, 1));

    let existing_addr: String = sqlx::query_scalar(
        "SELECT address FROM contact_addresses WHERE contact_id = $1 AND channel = 'linkedin'",
    )
    .bind(c_existing)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(existing_addr, "https://www.linkedin.com/in/owner-chosen/");
    let existing_ver: i64 = sqlx::query_scalar("SELECT version FROM contacts WHERE id = $1")
        .bind(c_existing)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(existing_ver, 1);

    for skipped in [c_dup1, c_dup2, c_hit, c_multi, c_bad] {
        let has_li: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM contact_addresses WHERE contact_id = $1 AND channel = 'linkedin')",
        )
        .bind(skipped)
        .fetch_one(&db)
        .await
        .unwrap();
        assert!(!has_li, "contact {skipped} must not be backfilled");
    }

    let ws2_res = run_backfill(&db, Some(ws2)).await;
    assert_eq!(ws2_res, (0, 1, 0, 0, 0));
    let ws2_addr: String = sqlx::query_scalar(
        "SELECT address FROM contact_addresses WHERE contact_id = $1 AND channel = 'linkedin'",
    )
    .bind(c_ws2)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(ws2_addr, "https://www.linkedin.com/in/fictional-taken/");
}

#[sqlx::test]
async fn report_and_owner_release_hold_protect_all_opt_outs_and_latest_changes(db: PgPool) {
    let ws = make_workspace(&db, None, "OptOut Guard WS").await;
    let owner = make_actor(&db, ws, "Owner", true, true).await;
    let agent = make_actor(&db, ws, "Agent", false, true).await;
    let sender = seed_sender(&db, ws, "email", "desk@example.invalid").await;

    let seed_twenty = |idx: i32, profile: Value| {
        let db = db.clone();
        let owner_id = owner.id;
        async move {
            let email = format!("twenty-{idx}@no-email.invalid");
            let cid = seed_contact(&db, ws, &format!("Person {idx}"), &email, true).await;
            seed_event(
                &db,
                ws,
                owner_id,
                Some(cid),
                "contact.created",
                json!({"source": "twenty", "profile": profile}),
            )
            .await;
            cid
        }
    };

    // 1. Clean missing-only hold candidate.
    let c_clean = seed_twenty(1, json!({"id": "tw-1"})).await;

    // 2. Active opt_out dispatch_guard.
    let c_guard = seed_twenty(2, json!({"id": "tw-2"})).await;
    let inbound_id: Uuid = sqlx::query_scalar(
        "INSERT INTO inbound_events(
             dedup_key, provider_account_id, channel, event_kind, workspace_id,
             sender_id, contact_id, occurred_at, opt_out, opt_out_reason,
             association_status, raw_payload
         )
         VALUES ('k-optout-2', 'acc-1', 'email', 'opt_out', $1, $2, $3, now(), true, 'keyword:stop', 'matched', '{}'::jsonb)
         RETURNING id",
    )
    .bind(ws)
    .bind(sender)
    .bind(c_guard)
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO dispatch_guards(
             workspace_id, contact_id, channel, reason, contact_version,
             inbound_event_id, occurred_at, active
         )
         VALUES ($1, $2, 'all', 'opt_out', 1, $3, now(), true)",
    )
    .bind(ws)
    .bind(c_guard)
    .bind(inbound_id)
    .execute(&db)
    .await
    .unwrap();

    // 3. Explicit subscription opt-out.
    let c_sub = seed_twenty(3, json!({"id": "tw-3"})).await;
    sqlx::query(
        "INSERT INTO subscriptions(workspace_id, contact_id, topic, subscribed, evidence)
         VALUES ($1, $2, 'news', false, 'Recipient unsubscribed')",
    )
    .bind(ws)
    .bind(c_sub)
    .execute(&db)
    .await
    .unwrap();

    // 4. ses_suppressions row.
    let c_ses = seed_twenty(4, json!({"id": "tw-4"})).await;
    sqlx::query(
        "INSERT INTO ses_suppressions(workspace_id, email, reason, contact_id, occurred_at)
         VALUES ($1, 'twenty-4@no-email.invalid', 'complaint', $2, now())",
    )
    .bind(ws)
    .bind(c_ses)
    .execute(&db)
    .await
    .unwrap();

    // 5. contact.opted_out event.
    let c_ev_opt = seed_twenty(5, json!({"id": "tw-5"})).await;
    seed_event(
        &db,
        ws,
        owner.id,
        Some(c_ev_opt),
        "contact.opted_out",
        json!({}),
    )
    .await;

    // 6. message.inbound with opt_out=true.
    let c_inb_opt = seed_twenty(6, json!({"id": "tw-6"})).await;
    seed_event(
        &db,
        ws,
        owner.id,
        Some(c_inb_opt),
        "message.inbound",
        json!({"opt_out": true, "body": "STOP"}),
    )
    .await;

    // 7. Post-import contact.updated with suppressed=true (preserve latest changes!).
    let c_upd = seed_twenty(7, json!({"id": "tw-7"})).await;
    seed_event(
        &db,
        ws,
        owner.id,
        Some(c_upd),
        "contact.updated",
        json!({"name": "Person 7", "version": 2, "suppressed": true}),
    )
    .await;

    // 8. broadcast_deliveries unsubscribed.
    let c_bcast = seed_twenty(8, json!({"id": "tw-8"})).await;
    let ed_id: Uuid = sqlx::query_scalar(
        "INSERT INTO broadcast_editions(
             workspace_id, actor_id, topic, subject, body_text, scheduled_at,
             max_recipients, recipient_count, content_sha256, status
         )
         VALUES ($1, $2, 'news', 'Hi', 'Body', now(), 10, 1, $3, 'pending_authorization')
         RETURNING id",
    )
    .bind(ws)
    .bind(owner.id)
    .bind("a".repeat(64))
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO broadcast_deliveries(
             workspace_id, contact_id, edition_id, contact_version,
             subscription_updated_at, recipient, topic, status
         )
         VALUES ($1, $2, $3, 1, now(), 'twenty-8@no-email.invalid', 'news', 'unsubscribed')",
    )
    .bind(ws)
    .bind(c_bcast)
    .bind(ed_id)
    .execute(&db)
    .await
    .unwrap();

    // 9. Twenty contact created with suppressed=false (later suppressed -> never missing-only!).
    let c_created_unsupp =
        seed_contact(&db, ws, "Created Unsupp", "twenty-9@no-email.invalid", true).await;
    seed_event(
        &db,
        ws,
        owner.id,
        Some(c_created_unsupp),
        "contact.created",
        json!({"source": "twenty", "suppressed": false, "profile": {"id": "tw-9"}}),
    )
    .await;

    // 10. Twenty profile itself marked optOut=true.
    let c_prof_opt = seed_twenty(10, json!({"id": "tw-10", "optOut": true})).await;

    // 11. Unproven manual placeholder without Twenty profile.
    let c_unproven = seed_contact(&db, ws, "Unproven", "manual-11@no-email.invalid", true).await;

    run_backfill(&db, Some(ws)).await;

    // Agents CAN read reachability_report.
    let rep = run(&db, &agent, "reachability_report", json!({}))
        .await
        .unwrap();
    assert_eq!(rep["summary"]["total_missing_email"], 11);
    assert_eq!(rep["summary"]["missing_only_hold_candidates"], 1);
    assert_eq!(rep["summary"]["protected_opt_out_or_suppressed"], 9);
    assert_eq!(rep["summary"]["placeholder_unproven"], 1);

    // Agents are ALWAYS refused on owner-only mutations.
    let agent_err = run(
        &db,
        &agent,
        "reachability_release_hold",
        json!({
            "request_id": "agent-try-1",
            "contact_id": c_clean,
            "version": 1,
            "confirm": true,
            "reason": "agent attempt"
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(agent_err.to_string(), "Human authority required");

    // Owner cannot release without confirm=true.
    let no_confirm = run(
        &db,
        &owner,
        "reachability_release_hold",
        json!({
            "request_id": "owner-noconf",
            "contact_id": c_clean,
            "version": 1,
            "confirm": false,
            "reason": "not confirmed"
        }),
    )
    .await
    .unwrap_err();
    assert!(
        no_confirm.to_string().contains("confirm=true"),
        "{no_confirm}"
    );

    // Owner is REFUSED on every protected / unproven contact (#2..#11).
    for (idx, blocked_id) in [
        c_guard,
        c_sub,
        c_ses,
        c_ev_opt,
        c_inb_opt,
        c_upd,
        c_bcast,
        c_created_unsupp,
        c_prof_opt,
        c_unproven,
    ]
    .into_iter()
    .enumerate()
    {
        let err = run(
            &db,
            &owner,
            "reachability_release_hold",
            json!({
                "request_id": format!("blocked-try-{idx}"),
                "contact_id": blocked_id,
                "version": 1,
                "confirm": true,
                "reason": "attempt on blocked"
            }),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("Cannot release suppression hold"),
            "case {idx} unexpected err: {err}"
        );
        let still_suppressed: bool =
            sqlx::query_scalar("SELECT suppressed FROM contacts WHERE id = $1")
                .bind(blocked_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert!(still_suppressed, "case {idx} must remain suppressed");
    }

    // Owner confirms and safely releases clean candidate #1.
    let released = run(
        &db,
        &owner,
        "reachability_release_hold",
        json!({
            "request_id": "release-clean-1",
            "contact_id": c_clean,
            "version": 1,
            "confirm": true,
            "reason": "Verified missing-email-only Twenty import"
        }),
    )
    .await
    .unwrap();
    assert_eq!(released["suppressed"], false);
    assert_eq!(released["email_unavailable"], true);
    assert_eq!(released["email_delivery_blocked"], true);
    assert_eq!(released["version"], 2);
    assert_eq!(released["email"], "twenty-1@no-email.invalid");

    // Exact idempotency replay returns cached result.
    let replay = run(
        &db,
        &owner,
        "reachability_release_hold",
        json!({
            "request_id": "release-clean-1",
            "contact_id": c_clean,
            "version": 1,
            "confirm": true,
            "reason": "Verified missing-email-only Twenty import"
        }),
    )
    .await
    .unwrap();
    assert_eq!(replay, released);

    // Reusing request_id for a different intent fails closed.
    let conflict = run(
        &db,
        &owner,
        "reachability_release_hold",
        json!({
            "request_id": "release-clean-1",
            "contact_id": c_clean,
            "version": 1,
            "confirm": true,
            "reason": "different reason"
        }),
    )
    .await
    .unwrap_err();
    assert!(
        conflict
            .to_string()
            .contains("Idempotency key belongs to a different intent"),
        "{conflict}"
    );

    // If re-suppressed later, hold_already_released_previously prevents re-releasing.
    sqlx::query("UPDATE contacts SET suppressed = true, version = version + 1 WHERE id = $1")
        .bind(c_clean)
        .execute(&db)
        .await
        .unwrap();
    let second_release = run(
        &db,
        &owner,
        "reachability_release_hold",
        json!({
            "request_id": "release-clean-2",
            "contact_id": c_clean,
            "version": 3,
            "confirm": true,
            "reason": "try again"
        }),
    )
    .await
    .unwrap_err();
    assert!(
        second_release
            .to_string()
            .contains("hold_already_released_previously"),
        "{second_release}"
    );
}

#[sqlx::test]
async fn owner_replace_placeholder_email_preserves_suppression_by_default_and_handles_opt_outs(
    db: PgPool,
) {
    let ws = make_workspace(&db, None, "Replace Email WS").await;
    let owner = make_actor(&db, ws, "Owner", true, true).await;

    // C1: Proven Twenty missing-email suppressed contact with an active subscription + explicit opt-out.
    let c1 = seed_contact(
        &db,
        ws,
        "Pat Placeholder",
        "twenty-201@no-email.invalid",
        true,
    )
    .await;
    seed_event(
        &db,
        ws,
        owner.id,
        Some(c1),
        "contact.created",
        json!({"source": "twenty", "profile": {"id": "tw-201"}}),
    )
    .await;
    sqlx::query(
        "INSERT INTO subscriptions(workspace_id, contact_id, topic, subscribed, evidence)
         VALUES ($1, $2, 'product', true, 'old opt-in'),
                ($1, $2, 'promo', false, 'explicit opt-out')",
    )
    .bind(ws)
    .bind(c1)
    .execute(&db)
    .await
    .unwrap();

    // C2: Clean proven Twenty missing-email contact (no opt-out) for combined replace + release.
    let c2 = seed_contact(&db, ws, "Sam Clean", "twenty-202@no-email.invalid", true).await;
    seed_event(
        &db,
        ws,
        owner.id,
        Some(c2),
        "contact.created",
        json!({"source": "twenty", "profile": {"id": "tw-202"}}),
    )
    .await;

    // C3: Clean proven Twenty contact whose target replacement email is already in ses_suppressions.
    let c3 = seed_contact(&db, ws, "Kim Bounced", "twenty-203@no-email.invalid", true).await;
    seed_event(
        &db,
        ws,
        owner.id,
        Some(c3),
        "contact.created",
        json!({"source": "twenty", "profile": {"id": "tw-203"}}),
    )
    .await;
    sqlx::query(
        "INSERT INTO ses_suppressions(workspace_id, email, reason, occurred_at)
         VALUES ($1, 'bounced@example.invalid', 'hard_bounce', now())",
    )
    .bind(ws)
    .execute(&db)
    .await
    .unwrap();

    run_backfill(&db, Some(ws)).await;

    // Cannot replace with another @no-email.invalid placeholder.
    let bad_placeholder = run(
        &db,
        &owner,
        "reachability_replace_email",
        json!({
            "request_id": "rep-bad-1",
            "contact_id": c1,
            "version": 1,
            "email": "other@no-email.invalid",
            "reason": "still placeholder"
        }),
    )
    .await
    .unwrap_err();
    assert!(bad_placeholder.to_string().contains("no-email.invalid"));

    // C1 has an explicit subscription opt-out -> release_missing_only_hold=true MUST fail closed.
    let optout_refused = run(
        &db,
        &owner,
        "reachability_replace_email",
        json!({
            "request_id": "rep-c1-release-fail",
            "contact_id": c1,
            "version": 1,
            "email": "pat@example.invalid",
            "reason": "verified email",
            "release_missing_only_hold": true,
            "confirm": true
        }),
    )
    .await
    .unwrap_err();
    assert!(
        optout_refused
            .to_string()
            .contains("subscription_opted_out"),
        "{optout_refused}"
    );

    // Default release_missing_only_hold=false replaces email while PRESERVING suppressed=true
    // and preserving the explicit opt-out subscription row (while removing active opt-in).
    let c1_replaced = run(
        &db,
        &owner,
        "reachability_replace_email",
        json!({
            "request_id": "rep-c1-safe",
            "contact_id": c1,
            "version": 1,
            "email": "Pat@Example.Invalid",
            "reason": "Owner verified real address"
        }),
    )
    .await
    .unwrap();
    assert_eq!(c1_replaced["email"], "pat@example.invalid");
    assert_eq!(c1_replaced["suppressed"], true);
    assert_eq!(c1_replaced["email_unavailable"], false);
    assert_eq!(c1_replaced["hold_released"], false);
    assert_eq!(c1_replaced["version"], 2);

    let subs: Vec<(String, bool)> = sqlx::query_as(
        "SELECT topic, subscribed FROM subscriptions WHERE workspace_id = $1 AND contact_id = $2 ORDER BY topic",
    )
    .bind(ws)
    .bind(c1)
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(subs, vec![("promo".to_owned(), false)]);

    // Cannot use reachability_replace_email once email is no longer a placeholder.
    let non_placeholder_err = run(
        &db,
        &owner,
        "reachability_replace_email",
        json!({
            "request_id": "rep-c1-again",
            "contact_id": c1,
            "version": 2,
            "email": "pat2@example.invalid",
            "reason": "second change"
        }),
    )
    .await
    .unwrap_err();
    assert!(
        non_placeholder_err
            .to_string()
            .contains("does not have a missing-email placeholder")
    );

    // C3 target email is in ses_suppressions -> combined release MUST fail closed.
    let ses_refused = run(
        &db,
        &owner,
        "reachability_replace_email",
        json!({
            "request_id": "rep-c3-ses-fail",
            "contact_id": c3,
            "version": 1,
            "email": "bounced@example.invalid",
            "reason": "attempt release on ses-suppressed email",
            "release_missing_only_hold": true,
            "confirm": true
        }),
    )
    .await
    .unwrap_err();
    assert!(ses_refused.to_string().contains("ses_suppressions"));

    // C2 clean contact: combined replace + confirmed missing-only hold release succeeds atomically.
    let c2_replaced = run(
        &db,
        &owner,
        "reachability_replace_email",
        json!({
            "request_id": "rep-c2-release",
            "contact_id": c2,
            "version": 1,
            "email": "sam@example.invalid",
            "reason": "Verified email and confirmed missing-only hold",
            "release_missing_only_hold": true,
            "confirm": true
        }),
    )
    .await
    .unwrap();
    assert_eq!(c2_replaced["email"], "sam@example.invalid");
    assert_eq!(c2_replaced["suppressed"], false);
    assert_eq!(c2_replaced["email_unavailable"], false);
    assert_eq!(c2_replaced["hold_released"], true);
    assert_eq!(c2_replaced["version"], 2);
}

#[sqlx::test]
async fn owner_backfill_linkedin_tool_rls_isolation_and_org_rbac(db: PgPool) {
    let org = make_org(&db, "Acme Org", "direct", "owner@example.invalid").await;
    let ws_a = make_workspace(&db, Some(org), "WS A").await;
    let ws_b = make_workspace(&db, Some(org), "WS B").await;
    let owner_a = make_org_member(&db, ws_a, "Owner A", "owner@example.invalid", "owner").await;
    let operator_a =
        make_org_member(&db, ws_a, "Operator A", "op@example.invalid", "operator").await;
    let owner_b = make_org_member(&db, ws_b, "Owner B", "owner@example.invalid", "owner").await;

    let c_a = seed_contact(&db, ws_a, "Jordan A", "twenty-301@no-email.invalid", true).await;
    seed_event(
        &db,
        ws_a,
        owner_a.id,
        Some(c_a),
        "contact.created",
        json!({
            "source": "twenty",
            "profile": {
                "id": "tw-301",
                "linkedinLinkPrimaryLinkUrl": "https://www.linkedin.com/in/Fictional-Jordan"
            }
        }),
    )
    .await;

    let c_b = seed_contact(&db, ws_b, "Taylor B", "twenty-302@no-email.invalid", true).await;
    seed_event(
        &db,
        ws_b,
        owner_b.id,
        Some(c_b),
        "contact.created",
        json!({
            "source": "twenty",
            "profile": {"id": "tw-302"}
        }),
    )
    .await;

    // Operator is refused on owner-only remediation in org-backed workspace.
    let op_err = run(
        &db,
        &operator_a,
        "reachability_backfill_linkedin",
        json!({
            "request_id": "op-li-1",
            "contact_id": c_a,
            "version": 1
        }),
    )
    .await
    .unwrap_err();
    assert!(
        op_err.to_string().contains("different workspace role"),
        "{op_err}"
    );

    // Unknown argument is rejected at runtime.
    let extra_err = run(
        &db,
        &owner_a,
        "reachability_report",
        json!({"unexpected": true}),
    )
    .await
    .unwrap_err();
    assert_eq!(extra_err.to_string(), "Unknown argument");

    // Owner A backfills LinkedIn cleanly via MCP tool.
    let bf = run(
        &db,
        &owner_a,
        "reachability_backfill_linkedin",
        json!({
            "request_id": "owner-li-1",
            "contact_id": c_a,
            "version": 1,
            "reason": "Backfill verified Twenty LinkedIn URL"
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        bf["address"],
        "https://www.linkedin.com/in/fictional-jordan/"
    );
    assert_eq!(bf["version"], 2);

    // Second attempt refuses to overwrite existing LinkedIn address.
    let overwrite_err = run(
        &db,
        &owner_a,
        "reachability_backfill_linkedin",
        json!({
            "request_id": "owner-li-2",
            "contact_id": c_a,
            "version": 2
        }),
    )
    .await
    .unwrap_err();
    assert!(
        overwrite_err
            .to_string()
            .contains("existing addresses are never overwritten"),
        "{overwrite_err}"
    );

    // Cross-workspace isolation: Owner A cannot report or mutate Workspace B's contact.
    let report_a = run(&db, &owner_a, "reachability_report", json!({}))
        .await
        .unwrap();
    assert_eq!(report_a["contacts"].as_array().unwrap().len(), 1);
    assert_eq!(report_a["contacts"][0]["contact_id"], json!(c_a));

    assert!(
        run(
            &db,
            &owner_a,
            "reachability_report",
            json!({"contact_id": c_b})
        )
        .await
        .is_err()
    );
    assert!(
        run(
            &db,
            &owner_a,
            "reachability_release_hold",
            json!({
                "request_id": "cross-ws-1",
                "contact_id": c_b,
                "version": 1,
                "confirm": true,
                "reason": "cross-tenant attempt"
            })
        )
        .await
        .is_err()
    );

    // Verify PostgreSQL RLS and minimal privileges on contact_reachability_state and migration fn.
    let mut tx = db.begin().await.unwrap();
    crate::tenant_scope::enter(&mut tx, ws_a).await.unwrap();
    let visible: Vec<Uuid> =
        sqlx::query_scalar("SELECT contact_id FROM contact_reachability_state")
            .fetch_all(&mut *tx)
            .await
            .unwrap();
    assert_eq!(visible, vec![c_a]);

    let del_err = sqlx::query("DELETE FROM contact_reachability_state")
        .execute(&mut *tx)
        .await
        .unwrap_err();
    assert_eq!(
        del_err
            .as_database_error()
            .and_then(|e| e.code())
            .as_deref(),
        Some("42501")
    );
    tx.rollback().await.unwrap();

    let mut tx = db.begin().await.unwrap();
    crate::tenant_scope::enter(&mut tx, ws_a).await.unwrap();
    let fn_err = sqlx::query("SELECT * FROM comet_backfill_twenty_reachability(NULL)")
        .execute(&mut *tx)
        .await
        .unwrap_err();
    assert_eq!(
        fn_err.as_database_error().and_then(|e| e.code()).as_deref(),
        Some("42501")
    );
    tx.rollback().await.unwrap();
}

#[sqlx::test]
async fn twenty_missing_email_does_not_override_a_person_or_company_block(db: PgPool) {
    let ws = make_workspace(&db, None, "Client").await;
    let owner = make_actor(&db, ws, "Owner", true, true).await;
    for (n, profile) in [
        json!({"suppressed":true}),
        json!({"outreachStatus":"SUPPRESSED"}),
        json!({"suppressionReason":"Do not contact"}),
        json!({}),
    ]
    .into_iter()
    .enumerate()
    {
        let cid = seed_contact(&db, ws, "Example", &format!("{n}@no-email.invalid"), true).await;
        seed_event(
            &db,
            ws,
            owner.id,
            Some(cid),
            "contact.created",
            json!({"source":"Twenty CRM","suppressed":true,"profile":profile}),
        )
        .await;
        if n == 3 {
            let company:Uuid=sqlx::query_scalar("INSERT INTO records(workspace_id,kind,title,properties) VALUES($1,'company','Fiction',$2) RETURNING id")
 .bind(ws).bind(json!({"twenty":{"suppressed":true}})).fetch_one(&db).await.unwrap();
            sqlx::query("INSERT INTO record_contacts VALUES($1,$2,$3)")
                .bind(ws)
                .bind(company)
                .bind(cid)
                .execute(&db)
                .await
                .unwrap();
        }
    }
    run_backfill(&db, Some(ws)).await;
    let report = run(&db, &owner, "reachability_report", json!({}))
        .await
        .unwrap();
    assert_eq!(report["summary"]["protected_opt_out_or_suppressed"], 4);
    assert_eq!(report["summary"]["missing_only_hold_candidates"], 0);
}

#[sqlx::test]
async fn active_merge_holds_both_contacts_and_a_bounce_blocks_replacement(db: PgPool) {
    let ws = make_workspace(&db, None, "Aliases").await;
    let owner = make_actor(&db, ws, "Owner", true, true).await;
    let a = seed_contact(&db, ws, "A", "a@no-email.invalid", true).await;
    let b = seed_contact(&db, ws, "B", "b@no-email.invalid", true).await;
    let c = seed_contact(&db, ws, "C", "c@no-email.invalid", false).await;
    for cid in [a, b, c] {
        seed_event(
            &db,
            ws,
            owner.id,
            Some(cid),
            "contact.created",
            json!({"source":"Twenty CRM","profile":{"id":cid}}),
        )
        .await;
    }
    run_backfill(&db, Some(ws)).await;
    sqlx::query("INSERT INTO contact_aliases(workspace_id,duplicate_contact_id,canonical_contact_id,duplicate_email,duplicate_was_suppressed,merged_by) VALUES($1,$2,$3,'a@no-email.invalid',true,$4)").bind(ws).bind(a).bind(b).bind(owner.id).execute(&db).await.unwrap();
    for cid in [a, b] {
        let err=run(&db,&owner,"reachability_release_hold",json!({"request_id":cid.to_string(),"contact_id":cid,"version":1,"confirm":true,"reason":"merge check"})).await.unwrap_err();
        assert!(err.to_string().contains("Cannot release"), "{err}");
    }
    sqlx::query("INSERT INTO ses_suppressions(workspace_id,email,reason,occurred_at) VALUES($1,'bounce@example.invalid','hard_bounce',now())").bind(ws).execute(&db).await.unwrap();
    let err=run(&db,&owner,"reachability_replace_email",json!({"request_id":"bounce","contact_id":c,"version":1,"email":"bounce@example.invalid","reason":"test"})).await.unwrap_err();
    assert!(err.to_string().contains("ses_suppressions"), "{err}");
}
