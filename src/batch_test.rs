//! Unit and disposable PostgreSQL integration tests for `src/batch.rs`.
//! All organizations, workspaces, actors, contacts, companies, and addresses are fictional.

use super::*;
use sha2::{Digest, Sha256};

async fn make_org(db: &PgPool, name: &str, plan: &str, active: bool) -> Uuid {
    let status = if active { "active" } else { "trialing" };
    sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO organizations(name, kind, owner_email, plan, status, trial_ends_at)
         VALUES(
             $1,
             'direct',
             'owner@example.invalid',
             $2,
             $3,
             CASE WHEN $4 THEN NULL ELSE now() - interval '1 hour' END
         )
         RETURNING id",
    )
    .bind(name)
    .bind(plan)
    .bind(status)
    .bind(active)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn make_workspace(db: &PgPool, org_id: Option<Uuid>, name: &str) -> Uuid {
    sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO workspaces(name, organization_id) VALUES($1, $2) RETURNING id",
    )
    .bind(name)
    .bind(org_id)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn make_human(
    db: &PgPool,
    workspace_id: Uuid,
    name: &str,
    email: &str,
    role: &str,
    can_write: bool,
) -> crate::Actor {
    let key_hash = Sha256::digest(Uuid::new_v4().as_bytes()).to_vec();
    let actor: crate::Actor = sqlx::query_as(
        "INSERT INTO actors(workspace_id, name, key_hash, human, enabled, can_write, can_publish, send_mode, autonomy_mode)
         VALUES($1, $2, $3, true, true, $4, true, 'deny', 'review')
         RETURNING id, workspace_id, name, human, can_write, can_publish, send_mode, autonomy_mode",
    )
    .bind(workspace_id)
    .bind(name)
    .bind(key_hash)
    .bind(can_write)
    .fetch_one(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO workspace_members(workspace_id, actor_id, email, role) VALUES($1, $2, $3, $4)",
    )
    .bind(workspace_id)
    .bind(actor.id)
    .bind(email.to_lowercase())
    .bind(role)
    .execute(db)
    .await
    .unwrap();
    actor
}

async fn make_agent(
    db: &PgPool,
    workspace_id: Uuid,
    name: &str,
    enabled: bool,
    can_write: bool,
) -> crate::Actor {
    let key_hash = Sha256::digest(Uuid::new_v4().as_bytes()).to_vec();
    sqlx::query_as(
        "INSERT INTO actors(workspace_id, name, key_hash, human, enabled, can_write, can_publish, send_mode, autonomy_mode)
         VALUES($1, $2, $3, false, $4, $5, false, 'review', 'review')
         RETURNING id, workspace_id, name, human, can_write, can_publish, send_mode, autonomy_mode",
    )
    .bind(workspace_id)
    .bind(name)
    .bind(key_hash)
    .bind(enabled)
    .bind(can_write)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn seed_contact(
    db: &PgPool,
    actor: &crate::Actor,
    name: &str,
    email: &str,
    company: &str,
    notes: &str,
) -> Value {
    let key = Uuid::new_v4().to_string();
    call_crm(
        db,
        actor,
        "contact_create",
        json!({"name": name, "email": email, "company": company, "notes": notes}),
        &key,
    )
    .await
    .unwrap()
}

fn uuid_of(v: &Value, key: &str) -> Uuid {
    v[key].as_str().unwrap().parse().unwrap()
}

fn assert_all_object_schemas_strict(schema: &Value, path: &str) {
    let Some(obj) = schema.as_object() else {
        return;
    };
    if obj.get("type") == Some(&json!("object")) {
        assert_eq!(
            obj.get("additionalProperties"),
            Some(&Value::Bool(false)),
            "object schema at {path} must set additionalProperties: false"
        );
    }
    if let Some(props) = obj.get("properties").and_then(Value::as_object) {
        for (k, prop) in props {
            assert_all_object_schemas_strict(prop, &format!("{path}.properties.{k}"));
        }
    }
    if let Some(items) = obj.get("items") {
        assert_all_object_schemas_strict(items, &format!("{path}.items"));
    }
}

#[test]
fn schemas_are_strict_and_reject_unknown_arguments() {
    let all = tools();
    assert_eq!(all.len(), TOOL_NAMES.len());
    for tool in &all {
        assert!(handles(tool.name.as_ref()), "handles missing {}", tool.name);
        assert_all_object_schemas_strict(
            &Value::Object((*tool.input_schema).clone()),
            tool.name.as_ref(),
        );
        assert!(unknown_argument(
            &json!({"unexpected_top_field": 1}),
            &tool.input_schema
        ));
    }
    assert!(!handles("contact_create"));
    assert!(!handles("nonexistent_tool"));

    let enrich_schema = &all
        .iter()
        .find(|t| t.name == "contact_enrich")
        .unwrap()
        .input_schema;
    assert!(unknown_argument(
        &json!({"request_id": "k", "items": [{"contact_id": Uuid::new_v4(), "suppressed": false}]}),
        enrich_schema
    ));
    assert!(unknown_argument(
        &json!({"request_id": "k", "items": [{"contact_id": Uuid::new_v4(), "observations": [{"category": "c", "text": "t", "extra": true}]}]}),
        enrich_schema
    ));
    assert!(!unknown_argument(
        &json!({"request_id": "k", "source": "agent", "items": [{"email": "a@example.invalid", "observations": [{"category": "role", "text": "CTO"}]}]}),
        enrich_schema
    ));

    let company_schema = &all
        .iter()
        .find(|t| t.name == "company_bulk_upsert")
        .unwrap()
        .input_schema;
    assert!(unknown_argument(
        &json!({"request_id": "k", "items": [{"title": "Acme", "attributes": [{"key": "a", "value": "b", "rogue": 1}]}]}),
        company_schema
    ));

    let contact_upsert_schema = &all
        .iter()
        .find(|t| t.name == "contact_bulk_upsert")
        .unwrap()
        .input_schema;
    assert!(!unknown_argument(
        &json!({
            "request_id": "k",
            "source": "twenty",
            "overwrite_fields": true,
            "allow_alias_updates": false,
            "items": [{
                "external_id": "tw-1",
                "source": "twenty",
                "name": "No Email",
                "overwrite_fields": false,
                "allow_alias_updates": true
            }]
        }),
        contact_upsert_schema
    ));
    assert!(unknown_argument(
        &json!({"request_id": "k", "items": [{"name": "Bad", "unknown_flag": true}]}),
        contact_upsert_schema
    ));
}

#[test]
fn normalization_and_duplicate_helpers_behave_deterministically() {
    assert_eq!(
        canonicalize_email_for_dup("A.Lice+work@googlemail.com"),
        Some(("alice@gmail.com".to_owned(), "gmail.com".to_owned()))
    );
    assert_eq!(
        canonicalize_email_for_dup("alice+crm@acme.invalid"),
        Some(("alice@acme.invalid".to_owned(), "acme.invalid".to_owned()))
    );
    assert!(is_placeholder_email("twenty-1@no-email.invalid"));
    assert!(is_placeholder_email("no-email+101@no-email.invalid"));
    assert!(is_placeholder_email("no-email+202@acme.invalid"));
    assert!(is_placeholder_email("missing+42@example.invalid"));
    assert!(is_placeholder_email("alice@sub.no-email.invalid"));
    assert!(!is_placeholder_email("alice+crm@acme.invalid"));
    assert_eq!(
        canonicalize_email_for_dup("twenty-1@no-email.invalid"),
        None
    );
    assert_eq!(
        canonicalize_email_for_dup("no-email+1@no-email.invalid"),
        None
    );
    assert_eq!(canonicalize_email_for_dup("no-email+2@acme.invalid"), None);

    let p1 = derive_missing_email_placeholder("Twenty", "ext-42");
    let p2 = derive_missing_email_placeholder("twenty", "ext-42");
    let p3 = derive_missing_email_placeholder("hubspot", "ext-42");
    assert_eq!(p1, p2);
    assert_ne!(p1, p3);
    assert!(crate::reachability::missing_email(&p1));
    assert!(is_placeholder_email(&p1));

    assert_eq!(
        normalize_company_name("Acme Widgets, Inc."),
        Some("acme widgets".to_owned())
    );
    assert_eq!(
        normalize_channel_address("sms", "+1 (415) 555-0199"),
        Some("14155550199".to_owned())
    );
    assert_eq!(
        normalize_channel_address("linkedin", "https://www.linkedin.com/in/Alice-Example/"),
        Some("https://www.linkedin.com/in/alice-example".to_owned())
    );
}

#[sqlx::test]
async fn authorization_gates_writes_while_allowing_reads(db: PgPool) {
    let org = make_org(&db, "Auth Org", "starter", true).await;
    let ws = make_workspace(&db, Some(org), "Auth Workspace").await;
    let owner = make_human(&db, ws, "Owner", "owner@example.invalid", "owner", true).await;
    let viewer = make_human(&db, ws, "Viewer", "viewer@example.invalid", "viewer", false).await;
    let writer = make_agent(&db, ws, "Writer", true, true).await;
    let reader = make_agent(&db, ws, "Reader", true, false).await;
    let disabled = make_agent(&db, ws, "Disabled", false, true).await;

    let c1 = seed_contact(
        &db,
        &owner,
        "Alice One",
        "alice1@example.invalid",
        "Acme",
        "",
    )
    .await;
    let c2 = seed_contact(
        &db,
        &owner,
        "Alice Two",
        "alice2@example.invalid",
        "Acme",
        "",
    )
    .await;

    // Read-only agent can execute every read tool plus merge preview.
    assert_eq!(
        run(&db, &reader, "contact_export", json!({}))
            .await
            .unwrap()["count"],
        2
    );
    assert_eq!(
        run(&db, &reader, "company_export", json!({}))
            .await
            .unwrap()["count"],
        0
    );
    assert!(
        run(&db, &reader, "contact_duplicates", json!({}))
            .await
            .is_ok()
    );
    assert!(
        run(&db, &reader, "contact_aliases", json!({}))
            .await
            .is_ok()
    );
    let prev = run(
        &db,
        &reader,
        "contact_merge",
        json!({"duplicate_id": c2["id"], "canonical_id": c1["id"], "preview": true}),
    )
    .await
    .unwrap();
    assert_eq!(prev["preview"], true);
    assert_eq!(prev["eligible"], true);

    // Read-only agent is refused on all write tools.
    for (tool, args) in [
        (
            "contact_bulk_upsert",
            json!({"request_id": "ro-1", "items": [{"name": "Bob", "email": "bob@example.invalid"}]}),
        ),
        (
            "company_bulk_upsert",
            json!({"request_id": "ro-2", "items": [{"title": "Beta Co"}]}),
        ),
        (
            "contact_enrich",
            json!({"request_id": "ro-3", "source": "agent", "items": [{"contact_id": c1["id"], "notes_append": "Note"}]}),
        ),
        (
            "contact_merge",
            json!({"request_id": "ro-4", "duplicate_id": c2["id"], "canonical_id": c1["id"]}),
        ),
        (
            "contact_merge_revert",
            json!({"request_id": "ro-5", "duplicate_id": c2["id"]}),
        ),
    ] {
        let err = run(&db, &reader, tool, args).await.unwrap_err();
        assert_eq!(err.to_string(), "Write access denied", "{tool}");
    }

    // Human viewer is refused on writes by tenants::authorize_command.
    assert!(
        run(
            &db,
            &viewer,
            "contact_bulk_upsert",
            json!({"request_id": "v-1", "items": [{"name": "V", "email": "v@example.invalid"}]}),
        )
        .await
        .is_err()
    );

    // Disabled agent is refused on both reads and writes.
    assert!(
        run(&db, &disabled, "contact_export", json!({}))
            .await
            .is_err()
    );
    assert!(
        run(
            &db,
            &disabled,
            "contact_bulk_upsert",
            json!({"request_id": "d-1", "items": [{"name": "D", "email": "d@example.invalid"}]}),
        )
        .await
        .is_err()
    );

    // Inactive organization subscription refuses writes while reads stay available.
    sqlx::query("UPDATE organizations SET status = 'past_due' WHERE id = $1")
        .bind(org)
        .execute(&db)
        .await
        .unwrap();
    let inactive_err = run(
        &db,
        &writer,
        "contact_bulk_upsert",
        json!({"request_id": "inact-1", "items": [{"name": "No", "email": "no@example.invalid"}]}),
    )
    .await
    .unwrap_err();
    assert!(
        inactive_err.to_string().contains("Subscription inactive"),
        "{inactive_err}"
    );
    assert_eq!(
        run(&db, &writer, "contact_export", json!({}))
            .await
            .unwrap()["count"],
        2
    );
}

#[sqlx::test]
async fn contact_bulk_upsert_retry_cap_suppression_and_email_safety(db: PgPool) {
    let org = make_org(&db, "Cap Org", "trial", true).await;
    let ws = make_workspace(&db, Some(org), "Import WS").await;
    let owner = make_human(&db, ws, "Owner", "owner@example.invalid", "owner", true).await;
    let agent = make_agent(&db, ws, "Importer", true, true).await;

    // Basic batch: create two, reject one malformed row without aborting siblings.
    let batch1 = json!({
        "request_id": "imp-1",
        "items": [
            {"external_id": "ext-1", "name": "Alice One", "email": "ALICE@example.invalid", "company": "Acme"},
            {"external_id": "ext-bad", "name": "Bad Row", "email": "not-an-email"},
            {"external_id": "ext-2", "name": "Suppressed One", "email": "blocked@example.invalid", "suppressed": true}
        ]
    });
    let r1 = run(&db, &agent, "contact_bulk_upsert", batch1.clone())
        .await
        .unwrap();
    assert_eq!(r1["summary"]["created"], 2);
    assert_eq!(r1["summary"]["failed"], 1);
    assert_eq!(r1["results"][0]["status"], "created");
    assert_eq!(
        r1["results"][0]["contact"]["email"],
        "alice@example.invalid"
    );
    assert_eq!(r1["results"][1]["ok"], false);
    assert_eq!(r1["results"][2]["contact"]["suppressed"], true);

    let alice_id = uuid_of(&r1["results"][0], "id");
    let blocked_id = uuid_of(&r1["results"][2], "id");

    // Exact retry with same request_id replays succeeded rows cleanly with zero version bumps.
    let r1_retry = run(&db, &agent, "contact_bulk_upsert", batch1)
        .await
        .unwrap();
    assert_eq!(r1_retry["summary"]["replayed"], 2);
    assert_eq!(r1_retry["summary"]["failed"], 1);
    assert_eq!(r1_retry["results"][0]["replayed"], true);
    assert_eq!(r1_retry["results"][0]["version"], 1);
    assert_eq!(r1_retry["results"][2]["replayed"], true);

    // Reusing the same request_id with altered payload fails intent check.
    let tampered = json!({
        "request_id": "imp-1",
        "items": [
            {"external_id": "ext-1", "name": "Alice Changed", "email": "ALICE@example.invalid", "company": "Acme"}
        ]
    });
    let r_tampered = run(&db, &agent, "contact_bulk_upsert", tampered)
        .await
        .unwrap();
    assert_eq!(r_tampered["results"][0]["ok"], false);
    assert!(
        r_tampered["results"][0]["error"]
            .as_str()
            .unwrap()
            .contains("different intent")
    );

    // Unchanged upsert does NOT bump contact version.
    let unchanged = run(
        &db,
        &agent,
        "contact_bulk_upsert",
        json!({
            "request_id": "imp-unchanged",
            "items": [{"name": "Alice One", "email": "alice@example.invalid", "company": "Acme"}]
        }),
    )
    .await
    .unwrap();
    assert_eq!(unchanged["summary"]["unchanged"], 1);
    assert_eq!(unchanged["results"][0]["version"], 1);

    // Never clear suppression and never overwrite existing/verified email (for BOTH agent and owner).
    for actor in [&agent, &owner] {
        let guard_res = run(
            &db,
            actor,
            "contact_bulk_upsert",
            json!({
                "request_id": format!("guard-{}", actor.id),
                "items": [
                    {"id": blocked_id, "suppressed": false},
                    {"id": alice_id, "email": "hijack@example.invalid", "company": "Other"}
                ]
            }),
        )
        .await
        .unwrap();
        assert_eq!(guard_res["summary"]["failed"], 2);
        assert!(
            guard_res["results"][0]["error"]
                .as_str()
                .unwrap()
                .contains("suppression")
        );
        assert!(
            guard_res["results"][1]["error"]
                .as_str()
                .unwrap()
                .contains("email")
        );
    }

    // Updating a suppressed contact without passing suppressed keeps suppressed = true.
    let keep_sup = run(
        &db,
        &agent,
        "contact_bulk_upsert",
        json!({
            "request_id": "imp-keep-sup",
            "items": [{"email": "blocked@example.invalid", "company": "Updated Co"}]
        }),
    )
    .await
    .unwrap();
    assert_eq!(keep_sup["results"][0]["status"], "updated");
    assert_eq!(keep_sup["results"][0]["contact"]["suppressed"], true);
    assert_eq!(keep_sup["results"][0]["contact"]["company"], "Updated Co");

    // Organization contact cap (trial limit = 1000): seed 997 filler contacts (total = 999),
    // then import 3 -> 1 succeeds, 2 hit cap; upgrade plan and retry SAME request_id -> row 0
    // replays and rows 1..2 succeed.
    sqlx::query(
        "INSERT INTO contacts(workspace_id, name, email)
         SELECT $1, 'Seed ' || n, 'seed-' || n || '@example.invalid'
         FROM generate_series(1, 997) AS n",
    )
    .bind(ws)
    .execute(&db)
    .await
    .unwrap();

    let cap_batch = json!({
        "request_id": "imp-cap",
        "items": [
            {"name": "Cap One", "email": "cap1@example.invalid"},
            {"name": "Cap Two", "email": "cap2@example.invalid"},
            {"name": "Cap Three", "email": "cap3@example.invalid"}
        ]
    });
    let cap1 = run(&db, &agent, "contact_bulk_upsert", cap_batch.clone())
        .await
        .unwrap();
    assert_eq!(cap1["summary"]["created"], 1);
    assert_eq!(cap1["summary"]["failed"], 2);
    assert_eq!(cap1["results"][0]["ok"], true);
    assert!(
        cap1["results"][1]["error"]
            .as_str()
            .unwrap()
            .contains("limit reached")
    );

    sqlx::query("UPDATE organizations SET plan = 'starter' WHERE id = $1")
        .bind(org)
        .execute(&db)
        .await
        .unwrap();

    let cap2 = run(&db, &agent, "contact_bulk_upsert", cap_batch)
        .await
        .unwrap();
    assert_eq!(cap2["summary"]["created"], 3);
    assert_eq!(cap2["summary"]["replayed"], 1);
    assert_eq!(cap2["summary"]["failed"], 0);
    assert_eq!(cap2["results"][0]["replayed"], true);
    assert_eq!(cap2["results"][1]["replayed"], false);
    assert_eq!(cap2["results"][2]["replayed"], false);
}

#[sqlx::test]
async fn company_bulk_upsert_and_paged_exports_cover_every_row(db: PgPool) {
    let ws = make_workspace(&db, None, "Export WS").await;
    let agent = make_agent(&db, ws, "SyncBot", true, true).await;

    let mut contact_ids = Vec::new();
    for i in 0..5 {
        let c = seed_contact(
            &db,
            &agent,
            &format!("Person {i}"),
            &format!("person{i}@acme.invalid"),
            "Acme",
            "",
        )
        .await;
        contact_ids.push(uuid_of(&c, "id"));
    }

    let c_batch = json!({
        "request_id": "co-1",
        "items": [
            {
                "external_id": "co-a",
                "title": "Acme Corp",
                "stage": "Prospect",
                "domain": "ACME.INVALID",
                "industry": "Software",
                "attributes": [{"key": "tier", "value": "enterprise"}],
                "contact_ids": [contact_ids[0]]
            },
            {
                "external_id": "co-b",
                "title": "Beta Labs",
                "stage": "Customer",
                "domain": "beta.invalid",
                "contact_ids": [contact_ids[1]]
            },
            {
                "external_id": "co-c",
                "title": "Gamma Works",
                "stage": "Prospect",
                "domain": "gamma.invalid"
            }
        ]
    });
    let res1 = run(&db, &agent, "company_bulk_upsert", c_batch.clone())
        .await
        .unwrap();
    assert_eq!(res1["summary"]["created"], 3);
    let acme_id = uuid_of(&res1["results"][0], "id");

    // Exact retry replays without bumping versions.
    let res1_retry = run(&db, &agent, "company_bulk_upsert", c_batch)
        .await
        .unwrap();
    assert_eq!(res1_retry["summary"]["replayed"], 3);
    assert_eq!(res1_retry["results"][0]["version"], 1);

    // Match by domain merges properties & unions contact_ids without wiping prior fields.
    let res2 = run(
        &db,
        &agent,
        "company_bulk_upsert",
        json!({
            "request_id": "co-2",
            "items": [{
                "domain": "acme.invalid",
                "location": "Remote",
                "contact_ids": [contact_ids[2]]
            }]
        }),
    )
    .await
    .unwrap();
    assert_eq!(res2["results"][0]["status"], "updated");
    assert_eq!(uuid_of(&res2["results"][0], "id"), acme_id);
    assert_eq!(
        res2["results"][0]["company"]["properties"]["tier"],
        "enterprise"
    );
    assert_eq!(
        res2["results"][0]["company"]["properties"]["location"],
        "Remote"
    );
    assert_eq!(
        res2["results"][0]["company"]["contact_ids"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // Unchanged company upsert skips version bump.
    let res3 = run(
        &db,
        &agent,
        "company_bulk_upsert",
        json!({
            "request_id": "co-3",
            "items": [{"id": acme_id, "domain": "acme.invalid", "location": "Remote"}]
        }),
    )
    .await
    .unwrap();
    assert_eq!(res3["summary"]["unchanged"], 1);
    assert_eq!(res3["results"][0]["version"], 2);

    // Paged contact_export (limit = 2) visits every contact exactly once.
    let mut seen_contacts = BTreeSet::new();
    let mut cursor: Option<Value> = None;
    loop {
        let mut req = json!({"limit": 2, "include_details": true});
        if let Some(c) = cursor.take() {
            req["after_id"] = c;
        }
        let page = run(&db, &agent, "contact_export", req).await.unwrap();
        for row in page["contacts"].as_array().unwrap() {
            assert!(seen_contacts.insert(uuid_of(row, "id")));
        }
        if page["has_more"] == json!(true) {
            cursor = Some(page["after_id"].clone());
        } else {
            assert!(page["after_id"].is_null());
            break;
        }
    }
    assert_eq!(seen_contacts.len(), 5);

    // Paged company_export (limit = 2) visits every company exactly once.
    let mut seen_companies = BTreeSet::new();
    let mut c_cursor: Option<Value> = None;
    loop {
        let mut req = json!({"limit": 2});
        if let Some(c) = c_cursor.take() {
            req["after_id"] = c;
        }
        let page = run(&db, &agent, "company_export", req).await.unwrap();
        for row in page["companies"].as_array().unwrap() {
            assert!(seen_companies.insert(uuid_of(row, "id")));
        }
        if page["has_more"] == json!(true) {
            c_cursor = Some(page["after_id"].clone());
        } else {
            assert!(page["after_id"].is_null());
            break;
        }
    }
    assert_eq!(seen_companies.len(), 3);

    // Stage filter works on company_export.
    let filtered = run(&db, &agent, "company_export", json!({"stage": "Customer"}))
        .await
        .unwrap();
    assert_eq!(filtered["count"], 1);
    assert_eq!(filtered["companies"][0]["title"], "Beta Labs");
}

#[sqlx::test]
async fn contact_enrich_is_agent_supplied_retry_safe_and_preserves_invariants(db: PgPool) {
    let ws = make_workspace(&db, None, "Enrich WS").await;
    let owner = make_human(&db, ws, "Owner", "owner@example.invalid", "owner", true).await;
    let agent = make_agent(&db, ws, "Enricher", true, true).await;

    let alice = seed_contact(
        &db,
        &owner,
        "Alice",
        "alice@acme.invalid",
        "",
        "Initial note",
    )
    .await;
    let alice_id = uuid_of(&alice, "id");
    let bob = seed_contact(&db, &owner, "Bob", "bob@acme.invalid", "Existing Co", "").await;
    let bob_id = uuid_of(&bob, "id");

    // Suppress Bob to verify enrichment never clears suppression.
    call_crm(
        &db,
        &agent,
        "contact_update",
        json!({"id": bob_id, "version": 1, "suppressed": true}),
        "sup-bob",
    )
    .await
    .unwrap();

    // Create a company record linked to Bob so linking Alice preserves Bob too.
    let co = call_crm(
        &db,
        &agent,
        "record_save",
        json!({"kind": "company", "title": "Acme Corp", "contact_ids": [bob_id]}),
        "co-acme",
    )
    .await
    .unwrap();
    let co_id = uuid_of(&co, "id");

    let enrich_req = json!({
        "request_id": "enr-1",
        "source": "agent research: company site",
        "items": [
            {
                "contact_id": alice_id,
                "company": "Acme Corp",
                "notes_append": "VP Engineering",
                "company_record_id": co_id,
                "observations": [
                    {"category": "role", "text": "Leads platform engineering"}
                ]
            },
            {
                "contact_id": bob_id,
                "company": "Should Not Overwrite",
                "observations": [
                    {"category": "signal", "text": "Spoke at RustConf", "source": "conference schedule"}
                ]
            },
            {
                "contact_id": alice_id,
                "email": "spoof@other.invalid",
                "company": "Bad"
            }
        ]
    });
    let out1 = run(&db, &agent, "contact_enrich", enrich_req.clone())
        .await
        .unwrap();
    assert_eq!(out1["summary"]["enriched"], 2);
    assert_eq!(out1["summary"]["failed"], 1);
    assert_eq!(
        out1["results"][0]["applied_fields"],
        json!(["company", "notes"])
    );
    assert_eq!(out1["results"][0]["memories_added"], 1);
    assert_eq!(out1["results"][0]["company_linked"], true);
    assert_eq!(out1["results"][0]["contact"]["company"], "Acme Corp");
    assert_eq!(out1["results"][1]["skipped_fields"], json!(["company"]));
    assert_eq!(out1["results"][1]["contact"]["company"], "Existing Co");
    assert_eq!(out1["results"][1]["contact"]["suppressed"], true);
    assert!(
        out1["results"][2]["error"]
            .as_str()
            .unwrap()
            .contains("email")
    );

    // Company record still contains both Bob and Alice.
    let co_after = run(&db, &agent, "company_export", json!({})).await.unwrap();
    assert_eq!(
        co_after["companies"][0]["contact_ids"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let mem_count_before: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE workspace_id = $1 AND kind = 'memory.added'",
    )
    .bind(ws)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(mem_count_before, 2);

    // Exact retry replays cleanly with ZERO duplicate memory.added events.
    let out_retry = run(&db, &agent, "contact_enrich", enrich_req)
        .await
        .unwrap();
    assert_eq!(out_retry["summary"]["replayed"], 2);
    assert_eq!(out_retry["results"][0]["replayed"], true);
    let mem_count_after: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE workspace_id = $1 AND kind = 'memory.added'",
    )
    .bind(ws)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(mem_count_after, 2);

    // Missing source fails cleanly per-row.
    let no_src = run(
        &db,
        &agent,
        "contact_enrich",
        json!({"request_id": "enr-nosrc", "items": [{"contact_id": alice_id, "notes_append": "X"}]}),
    )
    .await
    .unwrap();
    assert_eq!(no_src["summary"]["failed"], 1);
    assert!(
        no_src["results"][0]["error"]
            .as_str()
            .unwrap()
            .contains("source")
    );
}

#[sqlx::test]
async fn contact_duplicates_detects_signals_and_excludes_active_aliases(db: PgPool) {
    let ws = make_workspace(&db, None, "Dup WS").await;
    let owner = make_human(&db, ws, "Owner", "owner@example.invalid", "owner", true).await;
    let agent = make_agent(&db, ws, "Finder", true, true).await;

    // 1) High: canonical Gmail email.
    let g1 = seed_contact(&db, &owner, "Jane One", "jane.doe@gmail.com", "", "").await;
    let g2 = seed_contact(
        &db,
        &owner,
        "Jane Alias",
        "janedoe+crm@googlemail.com",
        "",
        "",
    )
    .await;

    // 2) High: shared SMS address via contact_addresses.
    let s1 = seed_contact(&db, &owner, "Sam Alpha", "sam1@alpha.invalid", "", "").await;
    let s2 = seed_contact(&db, &owner, "Sam Beta", "sam2@beta.invalid", "", "").await;
    call_crm(
        &db,
        &owner,
        "contact_address_set",
        json!({"contact_id": s1["id"], "version": 1, "channel": "sms", "address": "+1 415-555-0100"}),
        "addr-1",
    )
    .await
    .unwrap();
    call_crm(
        &db,
        &owner,
        "contact_address_set",
        json!({"contact_id": s2["id"], "version": 1, "channel": "sms", "address": "14155550100"}),
        "addr-2",
    )
    .await
    .unwrap();

    // 3) Medium: normalized name + non-free domain / company.
    let _m1 = seed_contact(
        &db,
        &owner,
        "Chris Park",
        "cpark@orbit.invalid",
        "Orbit Inc.",
        "",
    )
    .await;
    let _m2 = seed_contact(
        &db,
        &owner,
        "Chris  Park",
        "chris.park@orbit.invalid",
        "Orbit",
        "",
    )
    .await;

    // 4) Low: exact two-word name only (free email domains, no company).
    let _l1 = seed_contact(&db, &owner, "Pat Quinn", "pat1@gmail.com", "", "").await;
    let _l2 = seed_contact(&db, &owner, "Pat Quinn", "pat2@yahoo.com", "", "").await;

    let high = run(
        &db,
        &agent,
        "contact_duplicates",
        json!({"min_confidence": "high"}),
    )
    .await
    .unwrap();
    assert_eq!(high["count"], 2);

    let med = run(
        &db,
        &agent,
        "contact_duplicates",
        json!({"min_confidence": "medium"}),
    )
    .await
    .unwrap();
    assert_eq!(med["count"], 3);

    let low = run(
        &db,
        &agent,
        "contact_duplicates",
        json!({"min_confidence": "low"}),
    )
    .await
    .unwrap();
    assert_eq!(low["count"], 4);

    // Pagination with limit = 2 covers all 4 pairs once.
    let p1 = run(
        &db,
        &agent,
        "contact_duplicates",
        json!({"min_confidence": "low", "limit": 2}),
    )
    .await
    .unwrap();
    assert_eq!(p1["count"], 2);
    assert_eq!(p1["has_more"], true);
    let p2 = run(
        &db,
        &agent,
        "contact_duplicates",
        json!({"min_confidence": "low", "limit": 2, "after": p1["after"]}),
    )
    .await
    .unwrap();
    assert_eq!(p2["count"], 2);
    assert_eq!(p2["has_more"], false);

    // Merging g2 -> g1 removes the pair from duplicate detection.
    run(
        &db,
        &agent,
        "contact_merge",
        json!({"request_id": "m-g", "duplicate_id": g2["id"], "canonical_id": g1["id"]}),
    )
    .await
    .unwrap();
    let high_after = run(
        &db,
        &agent,
        "contact_duplicates",
        json!({"min_confidence": "high"}),
    )
    .await
    .unwrap();
    assert_eq!(high_after["count"], 1);
}

#[sqlx::test]
async fn contact_merge_preview_blockers_execution_canonical_api_and_revert(db: PgPool) {
    let ws = make_workspace(&db, None, "Merge WS").await;
    let owner = make_human(&db, ws, "Owner", "owner@example.invalid", "owner", true).await;
    let agent = make_agent(&db, ws, "Merger", true, true).await;

    let canon = seed_contact(
        &db,
        &owner,
        "Maya Lin",
        "maya@acme.invalid",
        "",
        "Primary note",
    )
    .await;
    let dup = seed_contact(
        &db,
        &owner,
        "Maya L.",
        "maya.alt@acme.invalid",
        "Acme Corp",
        "Duplicate note",
    )
    .await;
    let canon_id = uuid_of(&canon, "id");
    let dup_id = uuid_of(&dup, "id");

    // Attach preserved history to dup: memory event, company record, subscription, channel address.
    call_crm(
        &db,
        &agent,
        "memory_add",
        json!({"contact_id": dup_id, "category": "note", "text": "Met at demo", "source": "agent"}),
        "dup-mem",
    )
    .await
    .unwrap();
    let deal = call_crm(
        &db,
        &agent,
        "record_save",
        json!({"kind": "company", "title": "Acme Corp", "contact_ids": [dup_id]}),
        "dup-co",
    )
    .await
    .unwrap();
    let deal_id = uuid_of(&deal, "id");
    call_crm(
        &db,
        &owner,
        "subscription_set",
        json!({"contact_id": dup_id, "topic": "product", "subscribed": true, "evidence": "Form"}),
        "dup-sub",
    )
    .await
    .unwrap();
    call_crm(
        &db,
        &owner,
        "contact_address_set",
        json!({"contact_id": dup_id, "version": 1, "channel": "sms", "address": "+14155550199"}),
        "dup-addr",
    )
    .await
    .unwrap();

    // Add active blockers on dup: active outreach plan, pending action, unfinished wakeup,
    // queued broadcast delivery, and prepared LinkedIn invitation.
    let sender = call_crm(
        &db,
        &owner,
        "sender_save",
        json!({"name": "Desk", "channel": "email", "address": "desk@example.invalid"}),
        "mk-sender",
    )
    .await
    .unwrap();
    let aud = call_crm(
        &db,
        &agent,
        "audience_save",
        json!({"name": "Aud", "contact_ids": [dup_id]}),
        "mk-aud",
    )
    .await
    .unwrap();
    let camp = call_crm(
        &db,
        &agent,
        "campaign_save",
        json!({"name": "Camp", "audience_id": aud["id"]}),
        "mk-camp",
    )
    .await
    .unwrap();
    let plan = call_crm(
        &db,
        &agent,
        "plan_save",
        json!({
            "campaign_id": camp["id"],
            "contact_id": dup_id,
            "contact_version": 2,
            "touches": [{"channel": "email", "sender_id": sender["id"], "subject": "Hi", "body": "Body", "due_at": "2031-04-01T10:00:00Z"}]
        }),
        "mk-plan",
    )
    .await
    .unwrap();
    let msg = call_crm(
        &db,
        &agent,
        "message_send",
        json!({"contact_id": dup_id, "version": 2, "subject": "Pending", "body": "Check"}),
        "mk-msg",
    )
    .await
    .unwrap();
    let wake = call_crm(
        &db,
        &agent,
        "wake_schedule",
        json!({"contact_id": dup_id, "due_at": "2031-04-02T10:00:00Z", "reason": "Follow up"}),
        "mk-wake",
    )
    .await
    .unwrap();
    let li_sender = call_crm(
        &db,
        &owner,
        "sender_save",
        json!({"name": "LI", "channel": "linkedin", "address": "https://www.linkedin.com/in/owner/"}),
        "mk-li-sender",
    )
    .await
    .unwrap();
    let inv_id: Uuid = sqlx::query_scalar(
        "INSERT INTO linkedin_invitations(workspace_id, contact_id, contact_version, sender_id, canonical_member_id, linkedin_url, status, prepared_by_actor_id)
         VALUES($1, $2, 2, $3, 'ACoAAABBBCCC', 'https://www.linkedin.com/in/maya-dup/', 'prepared', $4)
         RETURNING id",
    )
    .bind(ws)
    .bind(dup_id)
    .bind(uuid_of(&li_sender, "id"))
    .bind(agent.id)
    .fetch_one(&db)
    .await
    .unwrap();
    let ed_id: Uuid = sqlx::query_scalar(
        "INSERT INTO broadcast_editions(workspace_id, actor_id, topic, subject, body_text, scheduled_at, max_recipients, recipient_count, content_sha256, status)
         VALUES($1, $2, 'product', 'Release', 'Body', now() + interval '1 day', 1, 1, repeat('a', 64), 'pending_authorization')
         RETURNING id",
    )
    .bind(ws)
    .bind(agent.id)
    .fetch_one(&db)
    .await
    .unwrap();
    let bcast_id: Uuid = sqlx::query_scalar(
        "INSERT INTO broadcast_deliveries(workspace_id, contact_id, edition_id, contact_version, subscription_updated_at, recipient, topic, status)
         VALUES($1, $2, $3, 2, now(), 'maya.alt@acme.invalid', 'product', 'pending')
         RETURNING id",
    )
    .bind(ws)
    .bind(dup_id)
    .bind(ed_id)
    .fetch_one(&db)
    .await
    .unwrap();
    let grant_id: Uuid = sqlx::query_scalar(
        "INSERT INTO campaign_grants(workspace_id, agent_id, granted_by, campaign_id, audience_id, audience_version, sender_id, channel, expires_at, max_touches, total_budget)
         VALUES($1, $2, $3, $4, $5, 1, $6, 'email', now() + interval '7 days', 3, 10)
         RETURNING id",
    )
    .bind(ws)
    .bind(agent.id)
    .bind(owner.id)
    .bind(uuid_of(&camp, "id"))
    .bind(uuid_of(&aud, "id"))
    .bind(uuid_of(&sender, "id"))
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO campaign_grant_recipients(workspace_id, grant_id, grant_version, contact_id, contact_version, recipient)
         VALUES($1, $2, 1, $3, 2, 'maya.alt@acme.invalid')",
    )
    .bind(ws)
    .bind(grant_id)
    .bind(dup_id)
    .execute(&db)
    .await
    .unwrap();

    // Preview detects all blockers and writes ZERO rows.
    let counts_before: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM contact_aliases),
                (SELECT count(*) FROM events),
                (SELECT count(*) FROM commands)",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    let prev_blocked = run(
        &db,
        &agent,
        "contact_merge",
        json!({"duplicate_id": dup_id, "canonical_id": canon_id, "preview": true, "merge_fields": true}),
    )
    .await
    .unwrap();
    let counts_after: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM contact_aliases),
                (SELECT count(*) FROM events),
                (SELECT count(*) FROM commands)",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(counts_before, counts_after);
    assert_eq!(prev_blocked["eligible"], false);
    let codes: BTreeSet<&str> = prev_blocked["blockers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["code"].as_str().unwrap())
        .collect();
    assert!(codes.contains("active_outreach_plans"), "{codes:?}");
    assert!(codes.contains("active_actions"), "{codes:?}");
    assert!(codes.contains("active_wakeups"), "{codes:?}");
    assert!(codes.contains("active_linkedin_invitations"), "{codes:?}");
    assert!(codes.contains("active_broadcast_deliveries"), "{codes:?}");
    assert!(codes.contains("active_campaign_grants"), "{codes:?}");

    // Execute refuses while blockers exist.
    assert!(
        run(
            &db,
            &agent,
            "contact_merge",
            json!({"request_id": "blocked-try", "duplicate_id": dup_id, "canonical_id": canon_id}),
        )
        .await
        .is_err()
    );

    // Clear operational blockers (cancel plan, reject pending message, complete wakeup, cancel invitation).
    call_crm(
        &db,
        &agent,
        "plan_save",
        json!({"id": plan["id"], "version": plan["version"], "status": "cancelled"}),
        "cancel-plan",
    )
    .await
    .unwrap();
    call_crm(
        &db,
        &owner,
        "approval_decide",
        json!({"id": msg["id"], "approve": false}),
        "reject-msg",
    )
    .await
    .unwrap();
    sqlx::query("UPDATE wakeups SET completed_at = now() WHERE id = $1")
        .bind(uuid_of(&wake, "id"))
        .execute(&db)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE linkedin_invitations SET status = 'cancelled', decided_at = now() WHERE id = $1",
    )
    .bind(inv_id)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query("UPDATE broadcast_deliveries SET status = 'cancelled' WHERE id = $1")
        .bind(bcast_id)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("UPDATE campaign_grants SET revoked_at = now(), revoked_by = $2 WHERE id = $1")
        .bind(grant_id)
        .bind(owner.id)
        .execute(&db)
        .await
        .unwrap();

    // Preview is now eligible.
    let prev_ok = run(
        &db,
        &agent,
        "contact_merge",
        json!({"duplicate_id": dup_id, "canonical_id": canon_id, "preview": true, "merge_fields": true}),
    )
    .await
    .unwrap();
    assert_eq!(prev_ok["eligible"], true);
    assert_eq!(prev_ok["planned_changes"]["update_canonical_fields"], true);
    assert_eq!(prev_ok["planned_changes"]["destructive_deletes"], 0);
    assert_eq!(prev_ok["preserved_references"]["records"], 1);
    assert_eq!(prev_ok["preserved_references"]["subscriptions"], 1);
    assert_eq!(prev_ok["preserved_references"]["addresses"], 1);
    assert_eq!(
        prev_ok["preserved_references"]["outreach_plans_terminal"],
        1
    );

    // Execute merge with merge_fields = true.
    let merged = run(
        &db,
        &agent,
        "contact_merge",
        json!({
            "request_id": "merge-1",
            "duplicate_id": dup_id,
            "canonical_id": canon_id,
            "duplicate_version": 2,
            "canonical_version": 1,
            "merge_fields": true,
            "reason": "Confirmed same person"
        }),
    )
    .await
    .unwrap();
    assert_eq!(merged["merged"], true);
    assert_eq!(merged["duplicate_suppressed"], true);
    assert_eq!(merged["merge_fields_applied"], true);
    let alias_id = uuid_of(&merged, "alias_id");

    // Exact retry returns identical result.
    let merged_retry = run(
        &db,
        &agent,
        "contact_merge",
        json!({
            "request_id": "merge-1",
            "duplicate_id": dup_id,
            "canonical_id": canon_id,
            "duplicate_version": 2,
            "canonical_version": 1,
            "merge_fields": true,
            "reason": "Confirmed same person"
        }),
    )
    .await
    .unwrap();
    assert_eq!(merged, merged_retry);

    // Duplicate row still exists in contacts (suppressed), and DELETE on contact_aliases is forbidden.
    let (dup_exists, dup_sup): (bool, bool) =
        sqlx::query_as("SELECT true, suppressed FROM contacts WHERE id = $1")
            .bind(dup_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(dup_exists && dup_sup);
    assert!(
        sqlx::query("DELETE FROM contact_aliases WHERE id = $1")
            .bind(alias_id)
            .execute(&db)
            .await
            .is_err()
    );

    // Canonical aliases Rust API resolves cleanly.
    let mut tx = db.begin().await.unwrap();
    crate::tenant_scope::enter(&mut tx, ws).await.unwrap();
    assert_eq!(
        resolve_canonical_contact(&mut tx, ws, dup_id)
            .await
            .unwrap(),
        canon_id
    );
    assert_eq!(
        resolve_canonical_contact_by_email(&mut tx, ws, "maya.alt@acme.invalid")
            .await
            .unwrap(),
        Some((canon_id, Some(dup_id)))
    );
    let cmap = canonical_contact_map(&mut tx, ws, &[dup_id, canon_id])
        .await
        .unwrap();
    assert_eq!(cmap[&dup_id], canon_id);
    assert_eq!(cmap[&canon_id], canon_id);
    let id_set = contact_alias_ids(&mut tx, ws, dup_id).await.unwrap();
    assert_eq!(id_set, vec![canon_id, dup_id]);
    let summary = contact_alias_summary(&mut tx, ws, dup_id).await.unwrap();
    assert_eq!(summary["is_alias"], true);
    assert_eq!(uuid_of(&summary, "canonical_contact_id"), canon_id);
    tx.rollback().await.unwrap();

    // MCP contact_aliases, contact_export, company_export, contact_bulk_upsert, and contact_enrich map canonical.
    let alias_info = run(
        &db,
        &agent,
        "contact_aliases",
        json!({"email": "maya.alt@acme.invalid"}),
    )
    .await
    .unwrap();
    assert_eq!(uuid_of(&alias_info, "canonical_contact_id"), canon_id);
    assert_eq!(alias_info["is_alias"], true);
    assert_eq!(
        alias_info["combined_references"]["record_ids"],
        json!([deal_id])
    );

    let exp = run(
        &db,
        &agent,
        "contact_export",
        json!({"query": "maya.alt@acme.invalid"}),
    )
    .await
    .unwrap();
    assert_eq!(exp["count"], 1);
    assert_eq!(uuid_of(&exp["contacts"][0], "id"), canon_id);
    assert_eq!(exp["contacts"][0]["record_ids"], json!([deal_id]));

    let co_exp = run(&db, &agent, "company_export", json!({})).await.unwrap();
    assert_eq!(co_exp["companies"][0]["contact_ids"], json!([canon_id]));

    let aliased_upsert = run(
        &db,
        &agent,
        "contact_bulk_upsert",
        json!({"request_id": "up-alias", "items": [{"email": "maya.alt@acme.invalid", "company": "Acme Global"}]}),
    )
    .await
    .unwrap();
    assert_eq!(uuid_of(&aliased_upsert["results"][0], "id"), canon_id);
    assert_eq!(
        uuid_of(&aliased_upsert["results"][0], "aliased_from"),
        dup_id
    );
    assert_eq!(
        aliased_upsert["results"][0]["contact"]["email"],
        "maya@acme.invalid"
    );

    // Agent revert unaliases cleanly while NEVER clearing duplicate suppression.
    let rev_agent = run(
        &db,
        &agent,
        "contact_merge_revert",
        json!({"request_id": "rev-1", "alias_id": alias_id, "reason": "Undo check"}),
    )
    .await
    .unwrap();
    assert_eq!(rev_agent["reverted"], true);
    assert_eq!(rev_agent["duplicate_suppressed"], true);
    assert_eq!(rev_agent["suppression_restored"], false);
    assert_eq!(rev_agent["unsuppress_requires_human"], true);

    // Owner unsuppresses dup, re-merges with merge_fields=true, and owner reverts -> restores suppression & canonical fields!
    let dup_ver_after = rev_agent["duplicate_version"].as_i64().unwrap();
    call_crm(
        &db,
        &owner,
        "contact_update",
        json!({"id": dup_id, "version": dup_ver_after, "suppressed": false}),
        "owner-unsup",
    )
    .await
    .unwrap();
    let canon_now: ContactRow = sqlx::query_as(
        "SELECT id, name, email, company, notes, version, suppressed, updated_at FROM contacts WHERE id = $1",
    )
    .bind(canon_id)
    .fetch_one(&db)
    .await
    .unwrap();
    call_crm(
        &db,
        &owner,
        "contact_update",
        json!({"id": canon_id, "version": canon_now.version, "company": "", "notes": "Clean base"}),
        "reset-canon",
    )
    .await
    .unwrap();

    let m2 = run(
        &db,
        &owner,
        "contact_merge",
        json!({"request_id": "merge-2", "duplicate_id": dup_id, "canonical_id": canon_id, "merge_fields": true}),
    )
    .await
    .unwrap();
    let rev_owner = run(
        &db,
        &owner,
        "contact_merge_revert",
        json!({"request_id": "rev-2", "alias_id": m2["alias_id"]}),
    )
    .await
    .unwrap();
    assert_eq!(rev_owner["reverted"], true);
    assert_eq!(rev_owner["duplicate_suppressed"], false);
    assert_eq!(rev_owner["suppression_restored"], true);
    assert_eq!(rev_owner["canonical_fields_restored"], true);

    let canon_restored: (String, String) =
        sqlx::query_as("SELECT company, notes FROM contacts WHERE id = $1")
            .bind(canon_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(canon_restored, ("".to_owned(), "Clean base".to_owned()));

    // Refuses merging a suppressed contact into an unsuppressed canonical contact.
    call_crm(
        &db,
        &agent,
        "contact_update",
        json!({"id": dup_id, "version": rev_owner["duplicate_version"], "suppressed": true}),
        "re-sup",
    )
    .await
    .unwrap();
    let sup_prev = run(
        &db,
        &agent,
        "contact_merge",
        json!({"duplicate_id": dup_id, "canonical_id": canon_id, "preview": true}),
    )
    .await
    .unwrap();
    assert_eq!(sup_prev["eligible"], false);
    assert_eq!(
        sup_prev["blockers"][0]["code"],
        "duplicate_suppressed_canonical_active"
    );
}

#[sqlx::test]
async fn rls_isolates_batch_tools_and_contact_aliases_across_workspaces(db: PgPool) {
    let ws_a = make_workspace(&db, None, "Tenant A").await;
    let ws_b = make_workspace(&db, None, "Tenant B").await;
    let agent_a = make_agent(&db, ws_a, "Agent A", true, true).await;
    let agent_b = make_agent(&db, ws_b, "Agent B", true, true).await;

    let a1 = seed_contact(&db, &agent_a, "Alice A", "alice@a.invalid", "Co A", "").await;
    let a2 = seed_contact(&db, &agent_a, "Alice A2", "alice+2@a.invalid", "Co A", "").await;
    let b1 = seed_contact(&db, &agent_b, "Bob B", "bob@b.invalid", "Co B", "").await;
    let b2 = seed_contact(&db, &agent_b, "Bob B2", "bob+2@b.invalid", "Co B", "").await;

    run(
        &db,
        &agent_a,
        "company_bulk_upsert",
        json!({"request_id": "ca", "items": [{"title": "Company A", "domain": "a.invalid"}]}),
    )
    .await
    .unwrap();
    run(
        &db,
        &agent_b,
        "company_bulk_upsert",
        json!({"request_id": "cb", "items": [{"title": "Company B", "domain": "b.invalid"}]}),
    )
    .await
    .unwrap();

    run(
        &db,
        &agent_a,
        "contact_merge",
        json!({"request_id": "ma", "duplicate_id": a2["id"], "canonical_id": a1["id"]}),
    )
    .await
    .unwrap();
    run(
        &db,
        &agent_b,
        "contact_merge",
        json!({"request_id": "mb", "duplicate_id": b2["id"], "canonical_id": b1["id"]}),
    )
    .await
    .unwrap();

    // Exports, aliases, and cross-workspace merge/enrich are strictly isolated.
    let exp_a = run(
        &db,
        &agent_a,
        "contact_export",
        json!({"include_aliases": true}),
    )
    .await
    .unwrap();
    assert_eq!(exp_a["count"], 2);
    let co_a = run(&db, &agent_a, "company_export", json!({}))
        .await
        .unwrap();
    assert_eq!(co_a["count"], 1);
    assert_eq!(co_a["companies"][0]["title"], "Company A");

    let aliases_a = run(&db, &agent_a, "contact_aliases", json!({}))
        .await
        .unwrap();
    assert_eq!(aliases_a["count"], 1);
    assert_eq!(aliases_a["aliases"][0]["canonical_contact_id"], a1["id"]);

    assert!(
        run(
            &db,
            &agent_a,
            "contact_merge",
            json!({"duplicate_id": b1["id"], "canonical_id": a1["id"], "preview": true}),
        )
        .await
        .is_err()
    );

    // Direct tenant-scoped SQL enforces RLS and denies DELETE on contact_aliases.
    let mut tx = db.begin().await.unwrap();
    crate::tenant_scope::enter(&mut tx, ws_a).await.unwrap();
    let visible: Vec<Uuid> = sqlx::query_scalar("SELECT canonical_contact_id FROM contact_aliases")
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    assert_eq!(visible, vec![uuid_of(&a1, "id")]);

    let del_err = sqlx::query("DELETE FROM contact_aliases")
        .execute(&mut *tx)
        .await
        .unwrap_err();
    assert_eq!(
        del_err.as_database_error().unwrap().code().as_deref(),
        Some("42501")
    );
    tx.rollback().await.unwrap();
}

#[sqlx::test]
async fn contact_bulk_upsert_atomic_suppressed_create_and_stale_version_recovery(db: PgPool) {
    let ws = make_workspace(&db, None, "Atomic Suppress WS").await;
    let owner = make_human(&db, ws, "Owner", "owner@example.invalid", "owner", true).await;
    let agent = make_agent(&db, ws, "Importer", true, true).await;

    // Suppressed create commits suppressed=true atomically at version=1 in a single transaction.
    let res = run(
        &db,
        &agent,
        "contact_bulk_upsert",
        json!({
            "request_id": "atomic-sup-1",
            "items": [{
                "name": "Suppressed Atomic",
                "email": "atomic@example.invalid",
                "suppressed": true
            }]
        }),
    )
    .await
    .unwrap();
    assert_eq!(res["summary"]["created"], 1);
    assert_eq!(res["results"][0]["status"], "created");
    assert_eq!(res["results"][0]["version"], 1);
    assert_eq!(res["results"][0]["contact"]["suppressed"], true);
    let atomic_id = uuid_of(&res["results"][0], "id");

    let event_kinds: Vec<String> = sqlx::query_scalar(
        "SELECT kind FROM events WHERE workspace_id = $1 AND contact_id = $2 ORDER BY id ASC",
    )
    .bind(ws)
    .bind(atomic_id)
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(event_kinds, vec!["contact.created".to_owned()]);

    // Simulate a legacy crash where `contact_create` committed active (suppressed=false, v1)
    // before the receipt was stored, AND another write updated the contact to v2 before retry.
    let legacy_req = "legacy-crash-1";
    let legacy_create_key = batch_key("c", "contact_bulk_upsert", legacy_req, 0, "create");
    let created_active = call_crm(
        &db,
        &agent,
        "contact_create",
        json!({"name": "Crash Person", "email": "crash@example.invalid", "company": "Acme"}),
        &legacy_create_key,
    )
    .await
    .unwrap();
    let crash_id = uuid_of(&created_active, "id");
    assert_eq!(created_active["suppressed"], false);
    assert_eq!(created_active["version"], 1);

    // Concurrent edit bumps version from 1 -> 2 while still active.
    call_crm(
        &db,
        &owner,
        "contact_update",
        json!({"id": crash_id, "version": 1, "notes": "Concurrent edit before retry"}),
        "concurrent-edit-1",
    )
    .await
    .unwrap();

    // Retrying the original batch with suppressed=true re-reads live version 2 and suppresses it.
    let recovered = run(
        &db,
        &agent,
        "contact_bulk_upsert",
        json!({
            "request_id": legacy_req,
            "items": [{
                "name": "Crash Person",
                "email": "crash@example.invalid",
                "company": "Acme",
                "suppressed": true
            }]
        }),
    )
    .await
    .unwrap();
    assert_eq!(recovered["summary"]["created"], 1);
    assert_eq!(recovered["results"][0]["ok"], true);
    assert_eq!(recovered["results"][0]["status"], "created");
    assert_eq!(recovered["results"][0]["contact"]["suppressed"], true);
    assert_eq!(recovered["results"][0]["version"], 3);

    // Simulate a second legacy crash where the contact was ALREADY suppressed concurrently.
    let legacy_req2 = "legacy-crash-2";
    let legacy_create_key2 = batch_key("c", "contact_bulk_upsert", legacy_req2, 0, "create");
    let created_active2 = call_crm(
        &db,
        &agent,
        "contact_create",
        json!({"name": "Already Sup", "email": "alreadysup@example.invalid"}),
        &legacy_create_key2,
    )
    .await
    .unwrap();
    let crash_id2 = uuid_of(&created_active2, "id");
    call_crm(
        &db,
        &owner,
        "contact_update",
        json!({"id": crash_id2, "version": 1, "suppressed": true}),
        "concurrent-sup-2",
    )
    .await
    .unwrap();

    let recovered2 = run(
        &db,
        &agent,
        "contact_bulk_upsert",
        json!({
            "request_id": legacy_req2,
            "items": [{
                "name": "Already Sup",
                "email": "alreadysup@example.invalid",
                "suppressed": true
            }]
        }),
    )
    .await
    .unwrap();
    assert_eq!(recovered2["results"][0]["ok"], true);
    assert_eq!(recovered2["results"][0]["contact"]["suppressed"], true);
    assert_eq!(recovered2["results"][0]["version"], 2);
}

#[sqlx::test]
async fn contact_bulk_upsert_handles_missing_emails_with_stable_placeholders_and_provenance(
    db: PgPool,
) {
    let ws = make_workspace(&db, None, "Missing Email WS").await;
    let owner = make_human(&db, ws, "Owner", "owner@example.invalid", "owner", true).await;
    let agent = make_agent(&db, ws, "Importer", true, true).await;

    // Missing email rows derive deterministic placeholders from (source, external_id),
    // force suppression atomically, and save reachability state & provenance in the same tx.
    let res = run(
        &db,
        &agent,
        "contact_bulk_upsert",
        json!({
            "request_id": "missing-1",
            "source": "twenty",
            "items": [
                {"external_id": "ext-101", "name": "Twenty NoEmail"},
                {"external_id": "ext-101", "source": "hubspot", "name": "HubSpot NoEmail", "email": ""},
                {"external_id": "ext-102", "name": "Twenty Explicit Sup", "suppressed": true},
                {"name": "Direct Placeholder", "email": "manual-1@no-email.invalid"},
                {"name": "No Identifier"}
            ]
        }),
    )
    .await
    .unwrap();
    assert_eq!(res["summary"]["created"], 4);
    assert_eq!(res["summary"]["failed"], 1);
    assert!(
        res["results"][4]["error"]
            .as_str()
            .unwrap()
            .contains("Provide email, id, or external_id")
    );

    let tw_id = uuid_of(&res["results"][0], "id");
    let hs_id = uuid_of(&res["results"][1], "id");
    let tw_sup_id = uuid_of(&res["results"][2], "id");
    let direct_id = uuid_of(&res["results"][3], "id");

    let tw_email = res["results"][0]["contact"]["email"].as_str().unwrap();
    let hs_email = res["results"][1]["contact"]["email"].as_str().unwrap();
    assert_ne!(tw_email, hs_email);
    assert!(crate::reachability::missing_email(tw_email));
    assert!(crate::reachability::missing_email(hs_email));
    assert_eq!(res["results"][0]["contact"]["suppressed"], true);
    assert_eq!(res["results"][0]["version"], 1);
    assert_eq!(res["results"][1]["contact"]["suppressed"], true);
    assert_eq!(res["results"][1]["version"], 1);
    assert_eq!(res["results"][3]["contact"]["suppressed"], true);
    assert_eq!(res["results"][3]["version"], 1);

    // Check saved contact_reachability_state rows and provenance.
    let (tw_unavail, tw_src, tw_profile, tw_placeholder): (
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
    .bind(tw_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(tw_unavail);
    assert_eq!(tw_src.as_deref(), Some("twenty_import"));
    assert_eq!(tw_profile.as_deref(), Some("ext-101"));
    assert_eq!(tw_placeholder.as_deref(), Some(tw_email));

    let (hs_unavail, hs_src, hs_profile): (bool, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT email_unavailable, email_unavailable_source, source_profile_id
         FROM contact_reachability_state
         WHERE workspace_id = $1 AND contact_id = $2",
    )
    .bind(ws)
    .bind(hs_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(hs_unavail);
    assert_eq!(hs_src.as_deref(), Some("placeholder_domain"));
    assert_eq!(hs_profile.as_deref(), Some("hubspot:ext-101"));

    // Explicitly suppressed Twenty row stays `placeholder_domain` so it is not treated as missing-only.
    let tw_sup_src: Option<String> = sqlx::query_scalar(
        "SELECT email_unavailable_source
         FROM contact_reachability_state
         WHERE workspace_id = $1 AND contact_id = $2",
    )
    .bind(ws)
    .bind(tw_sup_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(tw_sup_src.as_deref(), Some("placeholder_domain"));

    // Direct caller-supplied placeholder also saved reachability state.
    let direct_unavail: bool = sqlx::query_scalar(
        "SELECT email_unavailable
         FROM contact_reachability_state
         WHERE workspace_id = $1 AND contact_id = $2",
    )
    .bind(ws)
    .bind(direct_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(direct_unavail);

    // Re-importing the same (source, external_id) updates the existing row instead of duplicating.
    let reimport = run(
        &db,
        &agent,
        "contact_bulk_upsert",
        json!({
            "request_id": "missing-2",
            "source": "twenty",
            "items": [
                {"external_id": "ext-101", "name": "Twenty NoEmail", "company": "Acme"}
            ]
        }),
    )
    .await
    .unwrap();
    assert_eq!(reimport["summary"]["updated"], 1);
    assert_eq!(uuid_of(&reimport["results"][0], "id"), tw_id);
    assert_eq!(reimport["results"][0]["contact"]["company"], "Acme");
    assert_eq!(reimport["results"][0]["contact"]["suppressed"], true);

    // If owner replaces the placeholder with a real email, re-importing the same (source, external_id)
    // still resolves via `placeholder_email` history without creating a duplicate or wiping the email.
    let replaced = crate::reachability::run(
        &db,
        &owner,
        "reachability_replace_email",
        json!({
            "request_id": "rep-tw-1",
            "contact_id": tw_id,
            "version": 2,
            "email": "real.twenty@acme.invalid",
            "reason": "Verified email found"
        }),
    )
    .await
    .unwrap();
    assert_eq!(replaced["email"], "real.twenty@acme.invalid");

    let after_replace = run(
        &db,
        &agent,
        "contact_bulk_upsert",
        json!({
            "request_id": "missing-3",
            "source": "twenty",
            "items": [
                {"external_id": "ext-101", "name": "Twenty NoEmail", "notes": "Synced note"}
            ]
        }),
    )
    .await
    .unwrap();
    assert_eq!(after_replace["summary"]["updated"], 1);
    assert_eq!(uuid_of(&after_replace["results"][0], "id"), tw_id);
    assert_eq!(
        after_replace["results"][0]["contact"]["email"],
        "real.twenty@acme.invalid"
    );
    assert_eq!(
        after_replace["results"][0]["contact"]["notes"],
        "Synced note"
    );

    // Direct contact_create refuses explicit suppressed=false for @no-email.invalid.
    assert!(
        call_crm(
            &db,
            &agent,
            "contact_create",
            json!({"name": "Bad Active", "email": "bad@no-email.invalid", "suppressed": false}),
            "bad-no-email-active",
        )
        .await
        .is_err()
    );
}

#[sqlx::test]
async fn contact_bulk_upsert_preserves_existing_data_and_protects_merged_aliases(db: PgPool) {
    let ws = make_workspace(&db, None, "Upsert Safety WS").await;
    let owner = make_human(&db, ws, "Owner", "owner@example.invalid", "owner", true).await;
    let agent = make_agent(&db, ws, "Importer", true, true).await;

    let existing = seed_contact(
        &db,
        &owner,
        "Alice Original",
        "alice@acme.invalid",
        "Acme Corp",
        "Important existing note",
    )
    .await;
    let existing_id = uuid_of(&existing, "id");
    let empty_fields = seed_contact(&db, &owner, "Bob Empty", "bob@acme.invalid", "", "").await;
    let empty_id = uuid_of(&empty_fields, "id");

    // 1) Blank company/notes are ignored; non-empty fields are NOT overwritten without overwrite_fields=true;
    //    empty fields ARE filled.
    let res1 = run(
        &db,
        &agent,
        "contact_bulk_upsert",
        json!({
            "request_id": "safe-1",
            "items": [
                {"email": "alice@acme.invalid", "company": "", "notes": "   "},
                {"email": "bob@acme.invalid", "company": "Filled Co", "notes": "Initial note"}
            ]
        }),
    )
    .await
    .unwrap();
    assert_eq!(res1["results"][0]["status"], "unchanged");
    assert_eq!(res1["results"][0]["version"], 1);
    assert_eq!(res1["results"][0]["contact"]["company"], "Acme Corp");
    assert_eq!(
        res1["results"][0]["contact"]["notes"],
        "Important existing note"
    );
    assert_eq!(res1["results"][1]["status"], "updated");
    assert_eq!(uuid_of(&res1["results"][1], "id"), empty_id);
    assert_eq!(res1["results"][1]["contact"]["company"], "Filled Co");
    assert_eq!(res1["results"][1]["contact"]["notes"], "Initial note");

    // 2) New non-blank values do NOT overwrite stored values unless overwrite_fields=true.
    let res2 = run(
        &db,
        &agent,
        "contact_bulk_upsert",
        json!({
            "request_id": "safe-2",
            "items": [{
                "email": "alice@acme.invalid",
                "name": "Alice Renamed",
                "company": "Other Co",
                "notes": "Replacement note"
            }]
        }),
    )
    .await
    .unwrap();
    assert_eq!(res2["results"][0]["status"], "unchanged");
    assert_eq!(res2["results"][0]["version"], 1);
    assert_eq!(
        res2["results"][0]["skipped_fields"],
        json!(["name", "company", "notes"])
    );
    assert_eq!(res2["results"][0]["contact"]["name"], "Alice Original");
    assert_eq!(res2["results"][0]["contact"]["company"], "Acme Corp");
    assert_eq!(
        res2["results"][0]["contact"]["notes"],
        "Important existing note"
    );

    // 3) Explicit overwrite_fields=true updates non-blank fields while still ignoring blanks.
    let res3 = run(
        &db,
        &agent,
        "contact_bulk_upsert",
        json!({
            "request_id": "safe-3",
            "overwrite_fields": true,
            "items": [{
                "email": "alice@acme.invalid",
                "company": "Acme Global",
                "notes": ""
            }]
        }),
    )
    .await
    .unwrap();
    assert_eq!(res3["results"][0]["status"], "updated");
    assert_eq!(res3["results"][0]["contact"]["company"], "Acme Global");
    assert_eq!(
        res3["results"][0]["contact"]["notes"],
        "Important existing note"
    );

    // 4) Re-importing a merged duplicate alias leaves canonical contact untouched by default
    //    (including refusing to suppress canonical), unless allow_alias_updates=true is passed.
    let dup = seed_contact(
        &db,
        &owner,
        "Alice Old",
        "alice.old@acme.invalid",
        "Old Co",
        "Old note",
    )
    .await;
    let dup_id = uuid_of(&dup, "id");
    run(
        &db,
        &agent,
        "contact_merge",
        json!({
            "request_id": "merge-alias-guard",
            "duplicate_id": dup_id,
            "canonical_id": existing_id
        }),
    )
    .await
    .unwrap();

    let alias_blocked = run(
        &db,
        &agent,
        "contact_bulk_upsert",
        json!({
            "request_id": "alias-reimport-1",
            "overwrite_fields": true,
            "items": [{
                "email": "alice.old@acme.invalid",
                "name": "Stale Duplicate Name",
                "company": "Stale Co",
                "notes": "Stale note",
                "suppressed": true
            }]
        }),
    )
    .await
    .unwrap();
    assert_eq!(alias_blocked["results"][0]["status"], "unchanged");
    assert_eq!(alias_blocked["results"][0]["alias_conflict"], true);
    assert_eq!(uuid_of(&alias_blocked["results"][0], "id"), existing_id);
    assert_eq!(
        uuid_of(&alias_blocked["results"][0], "aliased_from"),
        dup_id
    );
    assert_eq!(alias_blocked["results"][0]["contact"]["suppressed"], false);
    assert_eq!(
        alias_blocked["results"][0]["contact"]["company"],
        "Acme Global"
    );
    assert_eq!(alias_blocked["results"][0]["version"], 2);

    // Explicit allow_alias_updates=true allows updating the canonical contact.
    let alias_allowed = run(
        &db,
        &agent,
        "contact_bulk_upsert",
        json!({
            "request_id": "alias-reimport-2",
            "overwrite_fields": true,
            "allow_alias_updates": true,
            "items": [{
                "email": "alice.old@acme.invalid",
                "company": "Explicit Override Co"
            }]
        }),
    )
    .await
    .unwrap();
    assert_eq!(alias_allowed["results"][0]["status"], "updated");
    assert_eq!(uuid_of(&alias_allowed["results"][0], "id"), existing_id);
    assert_eq!(
        alias_allowed["results"][0]["contact"]["company"],
        "Explicit Override Co"
    );
}

#[sqlx::test]
async fn company_bulk_upsert_does_not_combine_companies_with_different_domains(db: PgPool) {
    let ws = make_workspace(&db, None, "Company Domain WS").await;
    let agent = make_agent(&db, ws, "SyncBot", true, true).await;

    let c1 = seed_contact(&db, &agent, "One", "one@apex.co", "Apex", "").await;
    let c2 = seed_contact(&db, &agent, "Two", "two@apex.io", "Apex", "").await;
    let c1_id = uuid_of(&c1, "id");
    let c2_id = uuid_of(&c2, "id");

    // Seed "Apex" with domain apex.co.
    let first = run(
        &db,
        &agent,
        "company_bulk_upsert",
        json!({
            "request_id": "co-dom-1",
            "items": [{
                "title": "Apex",
                "domain": "apex.co",
                "industry": "Hardware", "website":"https://apex.co","size":"100","location":"Boston",
                "stage":"Qualified","notes":"Verified","attributes":[{"key":"tier","value":"A"}],
                "contact_ids": [c1_id]
            }]
        }),
    )
    .await
    .unwrap();
    let apex_co_id = uuid_of(&first["results"][0], "id");

    let blank = run(
        &db,
        &agent,
        "company_bulk_upsert",
        json!({"request_id":"blank-row","items":[{
      "domain":"apex.co","industry":"","website":" ","size":"","location":"","stage":"","notes":" ",
      "attributes":[{"key":"tier","value":""}]}]}),
    )
    .await
    .unwrap();
    assert_eq!(blank["results"][0]["status"], "unchanged", "{blank}");
    // Upsert a DIFFERENT company also named "Apex" with domain apex.io:
    // must create a separate company instead of combining or overwriting apex.co.
    let second = run(
        &db,
        &agent,
        "company_bulk_upsert",
        json!({
            "request_id": "co-dom-2",
            "items": [{
                "title": "Apex",
                "domain": "apex.io",
                "industry": "Software",
                "contact_ids": [c2_id]
            }]
        }),
    )
    .await
    .unwrap();
    assert_eq!(second["results"][0]["status"], "created");
    let apex_io_id = uuid_of(&second["results"][0], "id");
    assert_ne!(apex_co_id, apex_io_id);

    // Verify apex.co kept its original domain, industry, and contact_ids intact.
    let exported = run(&db, &agent, "company_export", json!({})).await.unwrap();
    assert_eq!(exported["count"], 2);
    let co_row = exported["companies"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| uuid_of(r, "id") == apex_co_id)
        .unwrap();
    assert_eq!(co_row["properties"]["domain"], "apex.co");
    assert_eq!(co_row["properties"]["industry"], "Hardware");
    assert_eq!(co_row["contact_ids"], json!([c1_id]));

    // update_only with a non-matching domain does NOT fall back to title and mutate existing companies.
    let upd_only = run(
        &db,
        &agent,
        "company_bulk_upsert",
        json!({
            "request_id": "co-dom-3",
            "mode": "update_only",
            "items": [{"title": "Apex", "domain": "apex.net", "industry": "Other"}]
        }),
    )
    .await
    .unwrap();
    assert_eq!(upd_only["summary"]["failed"], 1);
    assert!(
        upd_only["results"][0]["error"]
            .as_str()
            .unwrap()
            .contains("Company not found")
    );

    // A uniquely titled company with NO domain yet CAN still receive its domain on upsert.
    let solo = call_crm(
        &db,
        &agent,
        "record_save",
        json!({"kind": "company", "title": "Solo Works"}),
        "co-solo",
    )
    .await
    .unwrap();
    let solo_id = uuid_of(&solo, "id");
    let enriched_solo = run(
        &db,
        &agent,
        "company_bulk_upsert",
        json!({
            "request_id": "co-dom-4",
            "items": [{"title": "Solo Works", "domain": "solo.invalid"}]
        }),
    )
    .await
    .unwrap();
    assert_eq!(enriched_solo["results"][0]["status"], "updated");
    assert_eq!(uuid_of(&enriched_solo["results"][0], "id"), solo_id);
    assert_eq!(
        enriched_solo["results"][0]["company"]["properties"]["domain"],
        "solo.invalid"
    );

    // When both a domain-bearing and domainless company share the same title, refuse ambiguous title fallback.
    call_crm(
        &db,
        &agent,
        "record_save",
        json!({"kind": "company", "title": "Apex"}),
        "co-apex-domainless",
    )
    .await
    .unwrap();
    let ambig = run(
        &db,
        &agent,
        "company_bulk_upsert",
        json!({
            "request_id": "co-dom-5",
            "items": [{"title": "Apex", "domain": "apex.ai"}]
        }),
    )
    .await
    .unwrap();
    assert_eq!(ambig["summary"]["failed"], 1);
    assert!(
        ambig["results"][0]["error"]
            .as_str()
            .unwrap()
            .contains("Ambiguous company match for title")
    );
}

#[sqlx::test]
async fn contact_duplicates_excludes_placeholders_and_email_unavailable_from_email_signals(
    db: PgPool,
) {
    let ws = make_workspace(&db, None, "Placeholder Dup WS").await;
    let owner = make_human(&db, ws, "Owner", "owner@example.invalid", "owner", true).await;
    let agent = make_agent(&db, ws, "Finder", true, true).await;

    // 1) Plus-tagged @no-email.invalid placeholders with the same name must NOT match as high or medium.
    let p1 = seed_contact(
        &db,
        &owner,
        "Alex Rivera",
        "no-email+101@no-email.invalid",
        "Alpha Co",
        "",
    )
    .await;
    let p2 = seed_contact(
        &db,
        &owner,
        "Alex Rivera",
        "no-email+202@no-email.invalid",
        "Beta Co",
        "",
    )
    .await;

    // 2) Missing-email bulk-imported contacts with the same name must NOT match on @no-email.invalid domain.
    run(
        &db,
        &agent,
        "contact_bulk_upsert",
        json!({
            "request_id": "dup-ph-1",
            "source": "twenty",
            "items": [
                {"external_id": "tw-1", "name": "Jordan Lee", "company": "North"},
                {"external_id": "tw-2", "name": "Jordan Lee", "company": "South"}
            ]
        }),
    )
    .await
    .unwrap();

    // 3) Plus-tagged placeholder local part on a custom domain must NOT match as high.
    seed_contact(
        &db,
        &owner,
        "Taylor One",
        "no-email+1@custom.invalid",
        "",
        "",
    )
    .await;
    seed_contact(
        &db,
        &owner,
        "Taylor Two",
        "no-email+2@custom.invalid",
        "",
        "",
    )
    .await;

    // 4) Contact flagged email_unavailable=true in contact_reachability_state is also excluded from email signals.
    let u1 = seed_contact(&db, &owner, "Casey Morgan", "cm1@delta.invalid", "", "").await;
    let _u2 = seed_contact(&db, &owner, "Casey Morgan", "cm2@delta.invalid", "", "").await;
    sqlx::query(
        "INSERT INTO contact_reachability_state(workspace_id, contact_id, email_unavailable, email_unavailable_source)
         VALUES($1, $2, true, 'owner_marked')",
    )
    .bind(ws)
    .bind(uuid_of(&u1, "id"))
    .execute(&db)
    .await
    .unwrap();

    let high = run(
        &db,
        &agent,
        "contact_duplicates",
        json!({"min_confidence": "high", "include_suppressed": true}),
    )
    .await
    .unwrap();
    assert_eq!(high["count"], 0, "unexpected high duplicates: {high}");

    let med = run(
        &db,
        &agent,
        "contact_duplicates",
        json!({"min_confidence": "medium", "include_suppressed": true}),
    )
    .await
    .unwrap();
    assert_eq!(med["count"], 0, "unexpected medium duplicates: {med}");

    // Low confidence only matches on exact_name (never email/domain).
    let low = run(
        &db,
        &agent,
        "contact_duplicates",
        json!({"min_confidence": "low", "include_suppressed": true}),
    )
    .await
    .unwrap();
    assert_eq!(low["count"], 3);
    for pair in low["duplicates"].as_array().unwrap() {
        assert_eq!(pair["confidence"], "low");
        assert_eq!(pair["reasons"], json!(["exact_name"]));
    }

    // Real non-email signals (shared channel address) still detect true duplicates among placeholders.
    call_crm(
        &db,
        &owner,
        "contact_address_set",
        json!({"contact_id": p1["id"], "version": 1, "channel": "sms", "address": "+14155550123"}),
        "ph-sms-1",
    )
    .await
    .unwrap();
    call_crm(
        &db,
        &owner,
        "contact_address_set",
        json!({"contact_id": p2["id"], "version": 1, "channel": "sms", "address": "14155550123"}),
        "ph-sms-2",
    )
    .await
    .unwrap();

    let high_after_sms = run(
        &db,
        &agent,
        "contact_duplicates",
        json!({"min_confidence": "high", "include_suppressed": true}),
    )
    .await
    .unwrap();
    assert_eq!(high_after_sms["count"], 1);
    assert_eq!(
        high_after_sms["duplicates"][0]["reasons"],
        json!(["shared_channel_address"])
    );
}

#[sqlx::test]
async fn contact_merge_blocks_unmirrored_topic_opt_outs_and_revert_preserves_later_manual_suppression(
    db: PgPool,
) {
    let ws = make_workspace(&db, None, "OptOut & Revert WS").await;
    let owner = make_human(&db, ws, "Owner", "owner@example.invalid", "owner", true).await;
    let agent = make_agent(&db, ws, "Merger", true, true).await;

    // Part A: Duplicate with a topic opt-out (`subscribed=false`) blocks merge until mirrored.
    let canon = seed_contact(&db, &owner, "Dana One", "dana@acme.invalid", "", "").await;
    let dup = seed_contact(&db, &owner, "Dana Two", "dana.alt@acme.invalid", "", "").await;
    let canon_id = uuid_of(&canon, "id");
    let dup_id = uuid_of(&dup, "id");

    call_crm(
        &db,
        &owner,
        "subscription_set",
        json!({"contact_id": canon_id, "topic": "product", "subscribed": true, "evidence": "Form"}),
        "sub-canon-in",
    )
    .await
    .unwrap();
    call_crm(
        &db,
        &agent,
        "subscription_set",
        json!({"contact_id": dup_id, "topic": "product", "subscribed": false, "evidence": "Opt-out link"}),
        "sub-dup-out",
    )
    .await
    .unwrap();

    let blocked_prev = run(
        &db,
        &agent,
        "contact_merge",
        json!({"duplicate_id": dup_id, "canonical_id": canon_id, "preview": true}),
    )
    .await
    .unwrap();
    assert_eq!(blocked_prev["eligible"], false);
    assert_eq!(
        blocked_prev["blockers"][0]["code"],
        "duplicate_has_topic_opt_out"
    );
    assert_eq!(blocked_prev["blockers"][0]["topics"], json!(["product"]));
    assert!(
        run(
            &db,
            &agent,
            "contact_merge",
            json!({"request_id": "merge-optout-fail", "duplicate_id": dup_id, "canonical_id": canon_id}),
        )
        .await
        .is_err()
    );

    // Mirroring the topic opt-out onto canonical clears the blocker and allows merge.
    call_crm(
        &db,
        &agent,
        "subscription_set",
        json!({"contact_id": canon_id, "topic": "product", "subscribed": false, "evidence": "Mirrored from duplicate"}),
        "sub-canon-out",
    )
    .await
    .unwrap();

    let ok_merge = run(
        &db,
        &agent,
        "contact_merge",
        json!({"request_id": "merge-optout-ok", "duplicate_id": dup_id, "canonical_id": canon_id}),
    )
    .await
    .unwrap();
    assert_eq!(ok_merge["merged"], true);

    // Part B: Revert must NOT undo a later manual suppression (or change after merge).
    let canon2 = seed_contact(&db, &owner, "Eli One", "eli@acme.invalid", "", "").await;
    let dup2 = seed_contact(&db, &owner, "Eli Two", "eli.alt@acme.invalid", "", "").await;
    let canon2_id = uuid_of(&canon2, "id");
    let dup2_id = uuid_of(&dup2, "id");

    let m2 = run(
        &db,
        &owner,
        "contact_merge",
        json!({"request_id": "merge-eli", "duplicate_id": dup2_id, "canonical_id": canon2_id}),
    )
    .await
    .unwrap();
    assert_eq!(m2["duplicate_version"], 2);
    assert_eq!(m2["duplicate_was_suppressed"], false);

    // Later manual suppression / edit bumps duplicate version from 2 -> 3.
    call_crm(
        &db,
        &owner,
        "contact_update",
        json!({"id": dup2_id, "version": 2, "suppressed": true, "notes": "Manual DNC request"}),
        "manual-sup-eli",
    )
    .await
    .unwrap();

    // Human revert unaliases dup2 but MUST keep dup2 suppressed because version changed since merge.
    let rev2 = run(
        &db,
        &owner,
        "contact_merge_revert",
        json!({"request_id": "revert-eli", "alias_id": m2["alias_id"], "reason": "Wrong match"}),
    )
    .await
    .unwrap();
    assert_eq!(rev2["reverted"], true);
    assert_eq!(rev2["duplicate_suppressed"], true);
    assert_eq!(rev2["suppression_restored"], false);
    assert_eq!(rev2["duplicate_changed_since_merge"], true);

    let still_suppressed: bool =
        sqlx::query_scalar("SELECT suppressed FROM contacts WHERE id = $1")
            .bind(dup2_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(still_suppressed);

    // Legacy alias row without `duplicate_after_version` in `canonical_before` also fails closed.
    let canon3 = seed_contact(&db, &owner, "Fay One", "fay@acme.invalid", "", "").await;
    let dup3 = seed_contact(&db, &owner, "Fay Two", "fay.alt@acme.invalid", "", "").await;
    let canon3_id = uuid_of(&canon3, "id");
    let dup3_id = uuid_of(&dup3, "id");
    sqlx::query("UPDATE contacts SET suppressed = true, version = version + 1 WHERE id = $1")
        .bind(dup3_id)
        .execute(&db)
        .await
        .unwrap();
    let legacy_alias_id: Uuid = sqlx::query_scalar(
        "INSERT INTO contact_aliases(workspace_id, duplicate_contact_id, canonical_contact_id, duplicate_email, duplicate_was_suppressed, merge_fields, canonical_before, reason, merged_by)
         VALUES($1, $2, $3, 'fay.alt@acme.invalid', false, false, '{}'::jsonb, 'Legacy merge', $4)
         RETURNING id",
    )
    .bind(ws)
    .bind(dup3_id)
    .bind(canon3_id)
    .bind(owner.id)
    .fetch_one(&db)
    .await
    .unwrap();

    let rev3 = run(
        &db,
        &owner,
        "contact_merge_revert",
        json!({"request_id": "revert-fay", "alias_id": legacy_alias_id}),
    )
    .await
    .unwrap();
    assert_eq!(rev3["reverted"], true);
    assert_eq!(rev3["duplicate_suppressed"], true);
    assert_eq!(rev3["suppression_restored"], false);
    assert_eq!(rev3["duplicate_changed_since_merge"], true);
}
