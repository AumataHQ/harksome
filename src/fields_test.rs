//! Unit and disposable PostgreSQL tests for custom field definitions, typed values,
//! queries, archival, context projection, authorization, idempotency, and RLS (`src/fields.rs`).
//! All names, organizations, and email addresses are fictional.

use super::*;

fn key_hash() -> Vec<u8> {
    Sha256::digest(Uuid::new_v4().as_bytes()).to_vec()
}

fn req() -> String {
    format!("req-{}", Uuid::new_v4().simple())
}

async fn make_workspace(db: &PgPool, org_id: Option<Uuid>, name: &str) -> Uuid {
    sqlx::query_scalar("INSERT INTO workspaces(name, organization_id) VALUES ($1, $2) RETURNING id")
        .bind(name)
        .bind(org_id)
        .fetch_one(db)
        .await
        .unwrap()
}

async fn make_org(db: &PgPool, name: &str, owner_email: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO organizations(name, kind, owner_email, plan, status, trial_ends_at) \
         VALUES ($1, 'direct', $2, 'trial', 'trialing', now() + interval '7 days') \
         RETURNING id",
    )
    .bind(name)
    .bind(owner_email)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn make_actor(
    db: &PgPool,
    workspace_id: Uuid,
    name: &str,
    human: bool,
    enabled: bool,
    can_write: bool,
) -> Actor {
    sqlx::query_as(
        r#"INSERT INTO actors(
               workspace_id, name, key_hash, human, enabled,
               can_write, can_publish, send_mode, autonomy_mode
           )
           VALUES ($1, $2, $3, $4, $5, $6, false, 'deny', 'review')
           RETURNING id, workspace_id, name, human, can_write, can_publish, send_mode, autonomy_mode"#,
    )
    .bind(workspace_id)
    .bind(name)
    .bind(key_hash())
    .bind(human)
    .bind(enabled)
    .bind(can_write)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn make_member(
    db: &PgPool,
    workspace_id: Uuid,
    name: &str,
    email: &str,
    role: &str,
    enabled: bool,
) -> Actor {
    let actor = make_actor(db, workspace_id, name, true, enabled, role != "viewer").await;
    sqlx::query(
        "INSERT INTO workspace_members(workspace_id, actor_id, email, role) \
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

async fn make_contact(db: &PgPool, workspace_id: Uuid, name: &str, email: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO contacts(workspace_id, name, email) VALUES ($1, $2, $3) RETURNING id",
    )
    .bind(workspace_id)
    .bind(name)
    .bind(email)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn make_record(db: &PgPool, workspace_id: Uuid, kind: &str, title: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO records(workspace_id, kind, title) VALUES ($1, $2, $3) RETURNING id",
    )
    .bind(workspace_id)
    .bind(kind)
    .bind(title)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn scoped_context(db: &PgPool, workspace_id: Uuid, object_id: Uuid) -> Value {
    let mut tx = db.begin().await.unwrap();
    crate::tenant_scope::enter(&mut tx, workspace_id)
        .await
        .unwrap();
    let out = context(&mut tx, workspace_id, object_id).await.unwrap();
    tx.rollback().await.unwrap();
    out
}

fn assert_pg_denied(err: sqlx::Error, needle: &str) {
    let db_err = err
        .as_database_error()
        .expect("expected PostgreSQL database error");
    assert_eq!(
        db_err.code().as_deref(),
        Some("42501"),
        "unexpected SQLSTATE: {db_err}"
    );
    assert!(
        db_err.message().contains(needle),
        "expected '{needle}' in error message: {db_err}"
    );
}

#[test]
fn tools_schemas_are_strict_and_omit_workspace_id() {
    let list = tools();
    let names: BTreeSet<&str> = list.iter().map(|t| t.name.as_ref()).collect();
    let expected: BTreeSet<&str> = [
        "field_list",
        "field_get",
        "field_define",
        "field_update",
        "field_archive",
        "field_value_set",
        "field_value_clear",
        "field_values_get",
        "field_query",
    ]
    .into_iter()
    .collect();
    assert_eq!(names.len(), list.len());
    assert_eq!(names, expected);

    let mutating: BTreeSet<&str> = [
        "field_define",
        "field_update",
        "field_archive",
        "field_value_set",
        "field_value_clear",
    ]
    .into_iter()
    .collect();

    for tool in &list {
        let schema = tool.input_schema.as_ref();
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
            "{} must not declare workspace_id",
            tool.name
        );
        let required: BTreeSet<&str> = schema
            .get("required")
            .and_then(Value::as_array)
            .expect("required array")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        if mutating.contains(tool.name.as_ref()) {
            assert!(
                required.contains("request_id"),
                "{} must require request_id",
                tool.name
            );
        }
    }

    let query_tool = list.iter().find(|t| t.name == "field_query").unwrap();
    let filter_schema = &query_tool.input_schema["properties"]["filters"]["items"];
    assert_eq!(filter_schema["type"], json!("object"));
    assert_eq!(filter_schema["additionalProperties"], json!(false));
}

#[sqlx::test]
async fn definition_permissions_and_default_owner_rights(db: PgPool) {
    let ws = make_workspace(&db, None, "Standalone Workspace").await;
    // Human owner with default can_write=false still holds default owner rights in standalone workspaces.
    let owner = make_actor(&db, ws, "Owner", true, true, false).await;
    let writer_agent = make_actor(&db, ws, "Writer Agent", false, true, true).await;
    let reader_agent = make_actor(&db, ws, "Reader Agent", false, true, false).await;
    let disabled_agent = make_actor(&db, ws, "Disabled Agent", false, false, true).await;
    let contact = make_contact(&db, ws, "Ada Test", "ada@example.invalid").await;

    // Agent with can_write=true cannot define fields.
    let err = run(
        &db,
        &writer_agent,
        "field_define",
        json!({
            "request_id": req(),
            "object_type": "contact",
            "key": "tier",
            "label": "Tier",
            "field_type": "text"
        }),
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("Human authority required"),
        "{err}"
    );

    // Human owner defines the field.
    let def = run(
        &db,
        &owner,
        "field_define",
        json!({
            "request_id": req(),
            "object_type": "contact",
            "key": "tier",
            "label": "Tier",
            "field_type": "text"
        }),
    )
    .await
    .unwrap();
    assert_eq!(def["key"], "tier");
    assert_eq!(def["version"], 1);
    assert!(def.get("workspace_id").is_none());

    // Agent with can_write=true cannot update or archive the definition.
    for (tool, body) in [
        (
            "field_update",
            json!({"request_id": req(), "id": def["id"], "version": 1, "label": "Hacked"}),
        ),
        (
            "field_archive",
            json!({"request_id": req(), "id": def["id"], "version": 1}),
        ),
    ] {
        let err = run(&db, &writer_agent, tool, body).await.unwrap_err();
        assert!(
            err.to_string().contains("Human authority required"),
            "{err}"
        );
    }

    // Read-only agent cannot set or clear values, but can read definitions and values.
    let err = run(
        &db,
        &reader_agent,
        "field_value_set",
        json!({
            "request_id": req(),
            "object_type": "contact",
            "object_id": contact,
            "key": "tier",
            "value": "pro"
        }),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("Write access denied"), "{err}");

    let err = run(
        &db,
        &reader_agent,
        "field_value_clear",
        json!({
            "request_id": req(),
            "object_type": "contact",
            "object_id": contact,
            "key": "tier"
        }),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("Write access denied"), "{err}");

    let listed = run(&db, &reader_agent, "field_list", json!({}))
        .await
        .unwrap();
    assert_eq!(listed["fields"].as_array().unwrap().len(), 1);

    // Owner (even with can_write=false default) can set values, and writer_agent can update/clear.
    let set_by_owner = run(
        &db,
        &owner,
        "field_value_set",
        json!({
            "request_id": req(),
            "object_type": "contact",
            "object_id": contact,
            "key": "tier",
            "value": "starter"
        }),
    )
    .await
    .unwrap();
    assert_eq!(set_by_owner["value"], "starter");

    let set_by_agent = run(
        &db,
        &writer_agent,
        "field_value_set",
        json!({
            "request_id": req(),
            "object_type": "contact",
            "object_id": contact,
            "key": "tier",
            "value": "enterprise"
        }),
    )
    .await
    .unwrap();
    assert_eq!(set_by_agent["value"], "enterprise");

    let cleared = run(
        &db,
        &writer_agent,
        "field_value_clear",
        json!({
            "request_id": req(),
            "object_type": "contact",
            "object_id": contact,
            "key": "tier"
        }),
    )
    .await
    .unwrap();
    assert_eq!(cleared["cleared"], true);

    // Disabled actor is denied reads and writes.
    assert!(
        run(&db, &disabled_agent, "field_list", json!({}))
            .await
            .is_err()
    );
    assert!(
        run(
            &db,
            &disabled_agent,
            "field_value_set",
            json!({
                "request_id": req(),
                "object_type": "contact",
                "object_id": contact,
                "key": "tier",
                "value": "blocked"
            })
        )
        .await
        .is_err()
    );

    // Forged actor authority flag is rejected.
    let mut forged_human = writer_agent.clone();
    forged_human.human = true;
    let err = run(
        &db,
        &forged_human,
        "field_define",
        json!({
            "request_id": req(),
            "object_type": "contact",
            "key": "forged",
            "label": "Forged",
            "field_type": "text"
        }),
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("Actor authority mismatch"),
        "{err}"
    );
}

#[sqlx::test]
async fn org_tenant_roles_and_inactive_subscription_checks(db: PgPool) {
    let org = make_org(&db, "Fictional Corp", "owner@fictional.invalid").await;
    let ws = make_workspace(&db, Some(org), "Primary").await;
    let owner = make_member(&db, ws, "Owner", "owner@fictional.invalid", "owner", true).await;
    let admin = make_member(&db, ws, "Admin", "admin@fictional.invalid", "admin", true).await;
    let operator = make_member(
        &db,
        ws,
        "Operator",
        "operator@fictional.invalid",
        "operator",
        true,
    )
    .await;
    let approver = make_member(
        &db,
        ws,
        "Approver",
        "approver@fictional.invalid",
        "approver",
        true,
    )
    .await;
    let viewer = make_member(
        &db,
        ws,
        "Viewer",
        "viewer@fictional.invalid",
        "viewer",
        true,
    )
    .await;
    let agent = make_actor(&db, ws, "Bot", false, true, true).await;
    let contact = make_contact(&db, ws, "Sam Sample", "sam@fictional.invalid").await;

    // Owner and admin can define fields; operator, approver, viewer, and agent cannot.
    let def1 = run(
        &db,
        &owner,
        "field_define",
        json!({
            "request_id": req(),
            "object_type": "contact",
            "key": "segment",
            "label": "Segment",
            "field_type": "text"
        }),
    )
    .await
    .unwrap();
    assert_eq!(def1["key"], "segment");

    let def2 = run(
        &db,
        &admin,
        "field_define",
        json!({
            "request_id": req(),
            "object_type": "contact",
            "key": "region",
            "label": "Region",
            "field_type": "text"
        }),
    )
    .await
    .unwrap();
    assert_eq!(def2["key"], "region");

    for denied in [&operator, &approver, &viewer, &agent] {
        assert!(
            run(
                &db,
                denied,
                "field_define",
                json!({
                    "request_id": req(),
                    "object_type": "contact",
                    "key": "unauthorized",
                    "label": "Unauthorized",
                    "field_type": "text"
                })
            )
            .await
            .is_err(),
            "actor {} should not define fields",
            denied.name
        );
    }

    // Operator and write-enabled agent can set values; approver and viewer cannot.
    run(
        &db,
        &operator,
        "field_value_set",
        json!({
            "request_id": req(),
            "object_type": "contact",
            "object_id": contact,
            "key": "segment",
            "value": "midmarket"
        }),
    )
    .await
    .unwrap();

    run(
        &db,
        &agent,
        "field_value_set",
        json!({
            "request_id": req(),
            "object_type": "contact",
            "object_id": contact,
            "key": "region",
            "value": "emea"
        }),
    )
    .await
    .unwrap();

    for denied in [&approver, &viewer] {
        assert!(
            run(
                &db,
                denied,
                "field_value_set",
                json!({
                    "request_id": req(),
                    "object_type": "contact",
                    "object_id": contact,
                    "key": "segment",
                    "value": "blocked"
                })
            )
            .await
            .is_err(),
            "role {} should not write field values",
            denied.name
        );
    }

    // Viewer can still read values.
    let vals = run(
        &db,
        &viewer,
        "field_values_get",
        json!({"object_type": "contact", "object_id": contact}),
    )
    .await
    .unwrap();
    assert_eq!(vals["fields"]["segment"], "midmarket");

    // Expire trial: all writes fail, reads continue working.
    sqlx::query("UPDATE organizations SET trial_ends_at = now() - interval '1 hour' WHERE id = $1")
        .bind(org)
        .execute(&db)
        .await
        .unwrap();

    for (actor, tool, body) in [
        (
            &owner,
            "field_define",
            json!({
                "request_id": req(),
                "object_type": "contact",
                "key": "after_expiry",
                "label": "After Expiry",
                "field_type": "text"
            }),
        ),
        (
            &owner,
            "field_archive",
            json!({"request_id": req(), "id": def1["id"], "version": 1}),
        ),
        (
            &operator,
            "field_value_set",
            json!({
                "request_id": req(),
                "object_type": "contact",
                "object_id": contact,
                "key": "segment",
                "value": "expired"
            }),
        ),
        (
            &agent,
            "field_value_clear",
            json!({
                "request_id": req(),
                "object_type": "contact",
                "object_id": contact,
                "key": "region"
            }),
        ),
    ] {
        let err = run(&db, actor, tool, body).await.unwrap_err();
        assert!(
            err.to_string().contains("Subscription inactive"),
            "expected inactive error, got: {err}"
        );
    }

    let still_readable = run(
        &db,
        &agent,
        "field_values_get",
        json!({"object_type": "contact", "object_id": contact}),
    )
    .await
    .unwrap();
    assert_eq!(still_readable["fields"]["region"], "emea");
}

#[sqlx::test]
async fn all_typed_values_validation_normalization_and_record_kinds(db: PgPool) {
    let ws = make_workspace(&db, None, "Validation Workspace").await;
    let owner = make_actor(&db, ws, "Owner", true, true, true).await;
    let agent = make_actor(&db, ws, "Agent", false, true, true).await;
    let contact = make_contact(&db, ws, "Jordan Vale", "jordan@example.invalid").await;
    let deal = make_record(&db, ws, "deal", "Enterprise Renewal").await;
    let company = make_record(&db, ws, "company", "Northline Labs").await;

    // Unknown argument rejected at runtime.
    let err = run(&db, &owner, "field_list", json!({"unexpected": true}))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Unknown argument"), "{err}");

    // record_kind on contact definition is rejected.
    assert!(
        run(
            &db,
            &owner,
            "field_define",
            json!({
                "request_id": req(),
                "object_type": "contact",
                "record_kind": "deal",
                "key": "bad_scope",
                "label": "Bad Scope",
                "field_type": "text"
            })
        )
        .await
        .is_err()
    );

    // Invalid key formats rejected.
    for bad_key in ["Upper", "1lead", "has-dash", "has space", ""] {
        assert!(
            run(
                &db,
                &owner,
                "field_define",
                json!({
                    "request_id": req(),
                    "object_type": "contact",
                    "key": bad_key,
                    "label": "Bad",
                    "field_type": "text"
                })
            )
            .await
            .is_err(),
            "key {bad_key:?} should fail"
        );
    }

    // options rejected on non-select, required on select/multi_select.
    assert!(
        run(
            &db,
            &owner,
            "field_define",
            json!({
                "request_id": req(),
                "object_type": "contact",
                "key": "bad_opts",
                "label": "Bad Opts",
                "field_type": "text",
                "options": ["a"]
            })
        )
        .await
        .is_err()
    );
    assert!(
        run(
            &db,
            &owner,
            "field_define",
            json!({
                "request_id": req(),
                "object_type": "contact",
                "key": "missing_opts",
                "label": "Missing Opts",
                "field_type": "select"
            })
        )
        .await
        .is_err()
    );

    // Define all 9 types on contacts.
    let contact_defs = [
        json!({"object_type": "contact", "key": "bio", "label": "Bio", "field_type": "text"}),
        json!({"object_type": "contact", "key": "score", "label": "Score", "field_type": "number"}),
        json!({"object_type": "contact", "key": "vip", "label": "VIP", "field_type": "boolean"}),
        json!({"object_type": "contact", "key": "renewal_date", "label": "Renewal Date", "field_type": "date"}),
        json!({"object_type": "contact", "key": "last_demo_at", "label": "Last Demo", "field_type": "datetime"}),
        json!({"object_type": "contact", "key": "tier", "label": "Tier", "field_type": "select", "options": ["free", "pro", "enterprise"], "required": true}),
        json!({"object_type": "contact", "key": "tags", "label": "Tags", "field_type": "multi_select", "options": ["champion", "security", "exec"]}),
        json!({"object_type": "contact", "key": "website", "label": "Website", "field_type": "url"}),
        json!({"object_type": "contact", "key": "alt_email", "label": "Alt Email", "field_type": "email"}),
    ];
    let mut tier_def = Value::Null;
    for mut def in contact_defs {
        def["request_id"] = json!(req());
        let created = run(&db, &owner, "field_define", def).await.unwrap();
        if created["key"] == "tier" {
            tier_def = created;
        }
    }

    // Valid values + normalization.
    let valid_sets = [
        (
            "bio",
            json!("  Technical buyer  "),
            json!("Technical buyer"),
        ),
        ("score", json!(92.5), json!(92.5)),
        ("vip", json!(true), json!(true)),
        ("renewal_date", json!("2027-03-15"), json!("2027-03-15")),
        (
            "last_demo_at",
            json!("2027-03-15T14:30:00+02:00"),
            json!("2027-03-15T12:30:00Z"),
        ),
        ("tier", json!("enterprise"), json!("enterprise")),
        (
            "tags",
            json!(["exec", "champion"]),
            json!(["champion", "exec"]),
        ),
        (
            "website",
            json!("https://example.invalid/about"),
            json!("https://example.invalid/about"),
        ),
        (
            "alt_email",
            json!("Jordan.Alt@Example.Invalid"),
            json!("jordan.alt@example.invalid"),
        ),
    ];
    for (k, raw, expected) in valid_sets {
        let out = run(
            &db,
            &agent,
            "field_value_set",
            json!({
                "request_id": req(),
                "object_type": "contact",
                "object_id": contact,
                "key": k,
                "value": raw
            }),
        )
        .await
        .unwrap();
        assert_eq!(out["value"], expected, "key {k}");
    }

    // Invalid values rejected for every type.
    let invalid_sets = [
        ("bio", json!("")),
        ("bio", json!(123)),
        ("bio", json!("bad\0text")),
        ("score", json!("92")),
        ("score", json!(true)),
        ("vip", json!("true")),
        ("renewal_date", json!("2027-3-5")),
        ("renewal_date", json!("2027-02-30")),
        ("renewal_date", json!("2027-03-15T00:00:00Z")),
        ("last_demo_at", json!("2027-03-15")),
        ("tier", json!("platinum")),
        ("tags", json!([])),
        ("tags", json!(["exec", "exec"])),
        ("tags", json!(["unknown"])),
        ("tags", json!("exec")),
        ("website", json!("javascript:alert(1)")),
        ("website", json!("ftp://example.invalid")),
        ("website", json!("https://user:pass@example.invalid")),
        ("alt_email", json!("not-an-email")),
        ("alt_email", json!("bad email@example.invalid")),
    ];
    for (k, bad_val) in invalid_sets {
        assert!(
            run(
                &db,
                &agent,
                "field_value_set",
                json!({
                    "request_id": req(),
                    "object_type": "contact",
                    "object_id": contact,
                    "key": k,
                    "value": bad_val
                })
            )
            .await
            .is_err(),
            "key {k} value {bad_val} should fail"
        );
    }

    // Required field cannot be cleared until marked optional.
    let err = run(
        &db,
        &agent,
        "field_value_clear",
        json!({
            "request_id": req(),
            "object_type": "contact",
            "object_id": contact,
            "key": "tier"
        }),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("Required field"), "{err}");

    // Removing an in-use select option fails; removing an unused option and adding a new one succeeds.
    let err = run(
        &db,
        &owner,
        "field_update",
        json!({
            "request_id": req(),
            "id": tier_def["id"],
            "version": 1,
            "options": ["free", "pro"]
        }),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("currently in use"), "{err}");

    let updated_tier = run(
        &db,
        &owner,
        "field_update",
        json!({
            "request_id": req(),
            "id": tier_def["id"],
            "version": 1,
            "label": "Account Tier",
            "options": ["pro", "enterprise", "strategic"],
            "required": false
        }),
    )
    .await
    .unwrap();
    assert_eq!(updated_tier["version"], 2);
    assert_eq!(updated_tier["label"], "Account Tier");
    assert_eq!(updated_tier["required"], false);

    // Stale version fails.
    assert!(
        run(
            &db,
            &owner,
            "field_update",
            json!({
                "request_id": req(),
                "id": tier_def["id"],
                "version": 1,
                "label": "Stale"
            })
        )
        .await
        .is_err()
    );

    // Now that required=false, clearing tier succeeds.
    let cleared = run(
        &db,
        &agent,
        "field_value_clear",
        json!({
            "request_id": req(),
            "object_type": "contact",
            "object_id": contact,
            "key": "tier"
        }),
    )
    .await
    .unwrap();
    assert_eq!(cleared["cleared"], true);

    // Record-scoped definitions: deal-only vs unscoped record field.
    run(
        &db,
        &owner,
        "field_define",
        json!({
            "request_id": req(),
            "object_type": "record",
            "record_kind": "deal",
            "key": "arr",
            "label": "ARR",
            "field_type": "number"
        }),
    )
    .await
    .unwrap();
    run(
        &db,
        &owner,
        "field_define",
        json!({
            "request_id": req(),
            "object_type": "record",
            "key": "source",
            "label": "Source",
            "field_type": "text"
        }),
    )
    .await
    .unwrap();

    // Setting deal-only field on a company record is rejected; deal succeeds.
    let err = run(
        &db,
        &agent,
        "field_value_set",
        json!({
            "request_id": req(),
            "object_type": "record",
            "object_id": company,
            "key": "arr",
            "value": 50000
        }),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("deal records"), "{err}");

    run(
        &db,
        &agent,
        "field_value_set",
        json!({
            "request_id": req(),
            "object_type": "record",
            "object_id": deal,
            "key": "arr",
            "value": 50000
        }),
    )
    .await
    .unwrap();
    run(
        &db,
        &agent,
        "field_value_set",
        json!({
            "request_id": req(),
            "object_type": "record",
            "object_id": company,
            "key": "source",
            "value": "referral"
        }),
    )
    .await
    .unwrap();

    // field_list with record_kind=deal returns both deal-scoped and unscoped record fields.
    let deal_fields = run(
        &db,
        &agent,
        "field_list",
        json!({"object_type": "record", "record_kind": "deal"}),
    )
    .await
    .unwrap();
    let keys: BTreeSet<&str> = deal_fields["fields"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["key"].as_str())
        .collect();
    assert_eq!(keys, BTreeSet::from(["arr", "source"]));
}

#[sqlx::test]
async fn archival_context_visibility_and_non_destructive_restore(db: PgPool) {
    let ws = make_workspace(&db, None, "Context Workspace").await;
    let owner = make_actor(&db, ws, "Owner", true, true, true).await;
    let agent = make_actor(&db, ws, "Agent", false, true, true).await;
    let contact = make_contact(&db, ws, "Riley Kim", "riley@example.invalid").await;
    let deal = make_record(&db, ws, "deal", "Q4 Expansion").await;

    let visible_def = run(
        &db,
        &owner,
        "field_define",
        json!({
            "request_id": req(),
            "object_type": "contact",
            "key": "plan_tier",
            "label": "Plan Tier",
            "field_type": "select",
            "options": ["starter", "growth", "enterprise"]
        }),
    )
    .await
    .unwrap();
    run(
        &db,
        &owner,
        "field_define",
        json!({
            "request_id": req(),
            "object_type": "contact",
            "key": "internal_code",
            "label": "Internal Code",
            "field_type": "text",
            "show_in_context": false
        }),
    )
    .await
    .unwrap();
    run(
        &db,
        &owner,
        "field_define",
        json!({
            "request_id": req(),
            "object_type": "record",
            "record_kind": "deal",
            "key": "arr",
            "label": "ARR",
            "field_type": "number"
        }),
    )
    .await
    .unwrap();

    run(
        &db,
        &agent,
        "field_value_set",
        json!({
            "request_id": req(),
            "object_type": "contact",
            "object_id": contact,
            "field_id": visible_def["id"],
            "value": "growth"
        }),
    )
    .await
    .unwrap();
    run(
        &db,
        &agent,
        "field_value_set",
        json!({
            "request_id": req(),
            "object_type": "contact",
            "object_id": contact,
            "key": "internal_code",
            "value": "INT-99"
        }),
    )
    .await
    .unwrap();
    run(
        &db,
        &agent,
        "field_value_set",
        json!({
            "request_id": req(),
            "object_type": "record",
            "object_id": deal,
            "key": "arr",
            "value": 120000
        }),
    )
    .await
    .unwrap();

    // context() returns active show_in_context=true fields for contact and record; {} for unknown id.
    let contact_ctx = scoped_context(&db, ws, contact).await;
    assert_eq!(contact_ctx, json!({"plan_tier": "growth"}));
    assert_eq!(scoped_context(&db, ws, deal).await, json!({"arr": 120000}));
    assert_eq!(scoped_context(&db, ws, Uuid::new_v4()).await, json!({}));

    // field_values_get includes show_in_context=false active fields.
    let all_vals = run(
        &db,
        &agent,
        "field_values_get",
        json!({"object_type": "contact", "object_id": contact}),
    )
    .await
    .unwrap();
    assert_eq!(
        all_vals["fields"],
        json!({"plan_tier": "growth", "internal_code": "INT-99"})
    );

    // Archive plan_tier.
    let archived = run(
        &db,
        &owner,
        "field_archive",
        json!({
            "request_id": req(),
            "id": visible_def["id"],
            "version": 1
        }),
    )
    .await
    .unwrap();
    assert_eq!(archived["version"], 2);
    assert!(archived["archived_at"].is_string());

    // Hidden from context(), default field_list, and default field_values_get.
    assert_eq!(scoped_context(&db, ws, contact).await, json!({}));
    let active_list = run(&db, &agent, "field_list", json!({"object_type": "contact"}))
        .await
        .unwrap();
    assert_eq!(active_list["fields"].as_array().unwrap().len(), 1);

    let with_archived_list = run(
        &db,
        &agent,
        "field_list",
        json!({"object_type": "contact", "include_archived": true}),
    )
    .await
    .unwrap();
    assert_eq!(with_archived_list["fields"].as_array().unwrap().len(), 2);

    let vals_default = run(
        &db,
        &agent,
        "field_values_get",
        json!({"object_type": "contact", "object_id": contact}),
    )
    .await
    .unwrap();
    assert_eq!(vals_default["fields"], json!({"internal_code": "INT-99"}));

    let vals_archived = run(
        &db,
        &agent,
        "field_values_get",
        json!({"object_type": "contact", "object_id": contact, "include_archived": true}),
    )
    .await
    .unwrap();
    assert_eq!(
        vals_archived["fields"],
        json!({"plan_tier": "growth", "internal_code": "INT-99"})
    );

    // Archived field rejects writes, updates, and default queries.
    assert!(
        run(
            &db,
            &agent,
            "field_value_set",
            json!({
                "request_id": req(),
                "object_type": "contact",
                "object_id": contact,
                "key": "plan_tier",
                "value": "enterprise"
            })
        )
        .await
        .is_err()
    );
    assert!(
        run(
            &db,
            &agent,
            "field_value_clear",
            json!({
                "request_id": req(),
                "object_type": "contact",
                "object_id": contact,
                "key": "plan_tier"
            })
        )
        .await
        .is_err()
    );
    assert!(
        run(
            &db,
            &owner,
            "field_update",
            json!({
                "request_id": req(),
                "id": visible_def["id"],
                "version": 2,
                "label": "Should Fail"
            })
        )
        .await
        .is_err()
    );
    assert!(
        run(
            &db,
            &agent,
            "field_query",
            json!({
                "object_type": "contact",
                "filters": [{"key": "plan_tier", "op": "eq", "value": "growth"}]
            })
        )
        .await
        .is_err()
    );
    let archived_query = run(
        &db,
        &agent,
        "field_query",
        json!({
            "object_type": "contact",
            "include_archived": true,
            "filters": [{"key": "plan_tier", "op": "eq", "value": "growth"}]
        }),
    )
    .await
    .unwrap();
    assert_eq!(archived_query["items"].as_array().unwrap().len(), 1);

    // Restore via field_archive(archived=false): preserved value immediately reappears in context().
    let restored = run(
        &db,
        &owner,
        "field_archive",
        json!({
            "request_id": req(),
            "id": visible_def["id"],
            "version": 2,
            "archived": false
        }),
    )
    .await
    .unwrap();
    assert_eq!(restored["version"], 3);
    assert!(restored["archived_at"].is_null());
    assert_eq!(
        scoped_context(&db, ws, contact).await,
        json!({"plan_tier": "growth"})
    );
}

#[sqlx::test]
async fn typed_queries_pagination_and_multi_filter_conjunction(db: PgPool) {
    let ws = make_workspace(&db, None, "Query Workspace").await;
    let owner = make_actor(&db, ws, "Owner", true, true, true).await;
    let agent = make_actor(&db, ws, "Agent", false, true, true).await;

    for mut def in [
        json!({"object_type": "contact", "key": "city", "label": "City", "field_type": "text"}),
        json!({"object_type": "contact", "key": "score", "label": "Score", "field_type": "number"}),
        json!({"object_type": "contact", "key": "active_buyer", "label": "Active Buyer", "field_type": "boolean"}),
        json!({"object_type": "contact", "key": "renewal", "label": "Renewal", "field_type": "date"}),
        json!({"object_type": "contact", "key": "seen_at", "label": "Seen At", "field_type": "datetime"}),
        json!({"object_type": "contact", "key": "tags", "label": "Tags", "field_type": "multi_select", "options": ["beta", "exec", "security"]}),
        json!({"object_type": "record", "record_kind": "deal", "key": "arr", "label": "ARR", "field_type": "number"}),
        json!({"object_type": "record", "record_kind": "company", "key": "employees", "label": "Employees", "field_type": "number"}),
    ] {
        def["request_id"] = json!(req());
        run(&db, &owner, "field_define", def).await.unwrap();
    }

    let c1 = make_contact(&db, ws, "One", "one@example.invalid").await;
    let c2 = make_contact(&db, ws, "Two", "two@example.invalid").await;
    let c3 = make_contact(&db, ws, "Three", "three@example.invalid").await;
    let d1 = make_record(&db, ws, "deal", "Deal One").await;
    let d2 = make_record(&db, ws, "deal", "Deal Two").await;
    let co1 = make_record(&db, ws, "company", "Company One").await;

    for (cid, k, v) in [
        (c1, "city", json!("San Francisco")),
        (c1, "score", json!(85)),
        (c1, "active_buyer", json!(true)),
        (c1, "renewal", json!("2027-01-10")),
        (c1, "seen_at", json!("2027-01-05T10:00:00Z")),
        (c1, "tags", json!(["exec", "security"])),
        (c2, "city", json!("San Diego")),
        (c2, "score", json!(40)),
        (c2, "active_buyer", json!(false)),
        (c2, "renewal", json!("2027-06-20")),
        (c2, "seen_at", json!("2027-06-01T10:00:00Z")),
        (c2, "tags", json!(["beta"])),
        (c3, "city", json!("Austin")),
        (c3, "score", json!(95)),
        (c3, "active_buyer", json!(true)),
    ] {
        run(
            &db,
            &agent,
            "field_value_set",
            json!({
                "request_id": req(),
                "object_type": "contact",
                "object_id": cid,
                "key": k,
                "value": v
            }),
        )
        .await
        .unwrap();
    }

    run(
        &db,
        &agent,
        "field_value_set",
        json!({
            "request_id": req(),
            "object_type": "record",
            "object_id": d1,
            "key": "arr",
            "value": 75000
        }),
    )
    .await
    .unwrap();

    // Multi-filter conjunction: city contains "san" AND score >= 50 AND active_buyer == true -> only c1.
    let res = run(
        &db,
        &agent,
        "field_query",
        json!({
            "object_type": "contact",
            "filters": [
                {"key": "city", "op": "contains", "value": "san"},
                {"key": "score", "op": "gte", "value": 50},
                {"key": "active_buyer", "op": "eq", "value": true}
            ]
        }),
    )
    .await
    .unwrap();
    let ids: Vec<String> = res["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids, vec![c1.to_string()]);
    assert_eq!(res["items"][0]["fields"]["score"], 85);

    // multi_select order-independent eq, has_any, has_all.
    let ms_eq = run(
        &db,
        &agent,
        "field_query",
        json!({
            "object_type": "contact",
            "filters": [{"key": "tags", "op": "eq", "value": ["security", "exec"]}]
        }),
    )
    .await
    .unwrap();
    assert_eq!(ms_eq["items"].as_array().unwrap().len(), 1);
    assert_eq!(ms_eq["items"][0]["id"], c1.to_string());

    let ms_any = run(
        &db,
        &agent,
        "field_query",
        json!({
            "object_type": "contact",
            "filters": [{"key": "tags", "op": "has_any", "value": ["beta", "exec"]}]
        }),
    )
    .await
    .unwrap();
    assert_eq!(ms_any["items"].as_array().unwrap().len(), 2);

    // Date range & datetime range & is_empty.
    let date_q = run(
        &db,
        &agent,
        "field_query",
        json!({
            "object_type": "contact",
            "filters": [
                {"key": "renewal", "op": "lt", "value": "2027-03-01"},
                {"key": "seen_at", "op": "gte", "value": "2027-01-01T00:00:00Z"}
            ]
        }),
    )
    .await
    .unwrap();
    assert_eq!(date_q["items"].as_array().unwrap().len(), 1);
    assert_eq!(date_q["items"][0]["id"], c1.to_string());

    let empty_tags = run(
        &db,
        &agent,
        "field_query",
        json!({
            "object_type": "contact",
            "filters": [{"key": "tags", "op": "is_empty"}]
        }),
    )
    .await
    .unwrap();
    assert_eq!(empty_tags["items"].as_array().unwrap().len(), 1);
    assert_eq!(empty_tags["items"][0]["id"], c3.to_string());

    // Deal-scoped is_empty matches d2 (deal without arr) and does NOT match co1 (company).
    let empty_arr = run(
        &db,
        &agent,
        "field_query",
        json!({
            "object_type": "record",
            "filters": [{"key": "arr", "op": "is_empty"}]
        }),
    )
    .await
    .unwrap();
    let rec_ids: Vec<String> = empty_arr["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(rec_ids, vec![d2.to_string()]);
    assert!(!rec_ids.contains(&co1.to_string()));

    // Conflicting record_kind filters rejected.
    assert!(
        run(
            &db,
            &agent,
            "field_query",
            json!({
                "object_type": "record",
                "filters": [
                    {"key": "arr", "op": "is_set"},
                    {"key": "employees", "op": "is_set"}
                ]
            })
        )
        .await
        .is_err()
    );

    // Invalid operator for type and unknown nested filter key rejected.
    assert!(
        run(
            &db,
            &agent,
            "field_query",
            json!({
                "object_type": "contact",
                "filters": [{"key": "active_buyer", "op": "gt", "value": true}]
            })
        )
        .await
        .is_err()
    );
    assert!(
        run(
            &db,
            &agent,
            "field_query",
            json!({
                "object_type": "contact",
                "filters": [{"key": "score", "op": "eq", "value": 85, "extra": 1}]
            })
        )
        .await
        .is_err()
    );

    // Pagination via after_id visits every matching contact once.
    let mut seen_contacts = Vec::new();
    let mut after: Option<Value> = None;
    loop {
        let mut args = json!({
            "object_type": "contact",
            "filters": [{"key": "score", "op": "is_set"}],
            "limit": 1
        });
        if let Some(cursor) = &after {
            args["after_id"] = cursor.clone();
        }
        let page = run(&db, &agent, "field_query", args).await.unwrap();
        let batch = page["items"].as_array().unwrap();
        if batch.is_empty() {
            break;
        }
        seen_contacts.push(batch[0]["id"].as_str().unwrap().to_owned());
        after = Some(page["after_id"].clone());
    }
    let unique: BTreeSet<String> = seen_contacts.iter().cloned().collect();
    assert_eq!(seen_contacts.len(), 3);
    assert_eq!(unique.len(), 3);

    // Pagination on field_list covers all 8 definitions once.
    let mut seen_defs = Vec::new();
    let mut after_def: Option<Value> = None;
    loop {
        let mut args = json!({"limit": 3});
        if let Some(cursor) = &after_def {
            args["after_id"] = cursor.clone();
        }
        let page = run(&db, &agent, "field_list", args).await.unwrap();
        let batch = page["fields"].as_array().unwrap();
        if batch.is_empty() {
            break;
        }
        for row in batch {
            seen_defs.push(row["id"].as_str().unwrap().to_owned());
        }
        after_def = Some(page["after_id"].clone());
    }
    assert_eq!(seen_defs.len(), 8);
    assert_eq!(seen_defs.into_iter().collect::<BTreeSet<_>>().len(), 8);
}

#[sqlx::test]
async fn idempotent_mutations_and_conflict_rejection(db: PgPool) {
    let ws = make_workspace(&db, None, "Idempotency Workspace").await;
    let owner = make_actor(&db, ws, "Owner", true, true, true).await;
    let agent_a = make_actor(&db, ws, "Agent A", false, true, true).await;
    let agent_b = make_actor(&db, ws, "Agent B", false, true, true).await;
    let contact = make_contact(&db, ws, "Case Retry", "retry@example.invalid").await;

    // Failed request does not burn the request_id.
    let define_key = req();
    assert!(
        run(
            &db,
            &owner,
            "field_define",
            json!({
                "request_id": define_key,
                "object_type": "contact",
                "key": "INVALID KEY",
                "label": "Score",
                "field_type": "number"
            })
        )
        .await
        .is_err()
    );

    // Concurrent exact retries with the same request_id return the identical created definition.
    let payload = json!({
        "request_id": define_key,
        "object_type": "contact",
        "key": "score",
        "label": "Score",
        "field_type": "number"
    });
    let (r1, r2) = tokio::join!(
        run(&db, &owner, "field_define", payload.clone()),
        run(&db, &owner, "field_define", payload.clone())
    );
    let first = r1.unwrap();
    let second = r2.unwrap();
    assert_eq!(first, second);

    // Reusing the same request_id with different arguments is rejected.
    let conflict = run(
        &db,
        &owner,
        "field_define",
        json!({
            "request_id": define_key,
            "object_type": "contact",
            "key": "other_score",
            "label": "Other",
            "field_type": "number"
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

    // Replaying value set produces no duplicate events; another actor can use the same request_id.
    let shared_key = req();
    let val_payload = json!({
        "request_id": shared_key,
        "object_type": "contact",
        "object_id": contact,
        "key": "score",
        "value": 55
    });
    let v1 = run(&db, &agent_a, "field_value_set", val_payload.clone())
        .await
        .unwrap();
    let v2 = run(&db, &agent_a, "field_value_set", val_payload)
        .await
        .unwrap();
    assert_eq!(v1, v2);

    let event_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE workspace_id = $1 AND kind = 'field.value_set'",
    )
    .bind(ws)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(event_count, 1);

    let b_out = run(
        &db,
        &agent_b,
        "field_value_set",
        json!({
            "request_id": shared_key,
            "object_type": "contact",
            "object_id": contact,
            "key": "score",
            "value": 88
        }),
    )
    .await
    .unwrap();
    assert_eq!(b_out["value"], 88);
}

#[sqlx::test]
async fn rls_and_cross_tenant_isolation(db: PgPool) {
    let ws_a = make_workspace(&db, None, "Tenant A").await;
    let ws_b = make_workspace(&db, None, "Tenant B").await;
    let owner_a = make_actor(&db, ws_a, "Owner A", true, true, true).await;
    let owner_b = make_actor(&db, ws_b, "Owner B", true, true, true).await;
    let agent_a = make_actor(&db, ws_a, "Agent A", false, true, true).await;
    let agent_b = make_actor(&db, ws_b, "Agent B", false, true, true).await;
    let contact_a = make_contact(&db, ws_a, "Alice A", "alice@a.invalid").await;
    let contact_b = make_contact(&db, ws_b, "Bob B", "bob@b.invalid").await;

    // RLS is enabled without FORCE ROW LEVEL SECURITY on both new tables.
    for table in ["custom_field_definitions", "custom_field_values"] {
        let (rls, forced): (bool, bool) = sqlx::query_as(
            "SELECT relrowsecurity, relforcerowsecurity FROM pg_class WHERE relname = $1",
        )
        .bind(table)
        .fetch_one(&db)
        .await
        .unwrap();
        assert!(rls, "{table} must enable RLS");
        assert!(!forced, "{table} must not force RLS");
    }

    // Both workspaces can define the exact same field key independently.
    let def_a = run(
        &db,
        &owner_a,
        "field_define",
        json!({
            "request_id": req(),
            "object_type": "contact",
            "key": "tier",
            "label": "Tier A",
            "field_type": "text"
        }),
    )
    .await
    .unwrap();
    let def_b = run(
        &db,
        &owner_b,
        "field_define",
        json!({
            "request_id": req(),
            "object_type": "contact",
            "key": "tier",
            "label": "Tier B",
            "field_type": "text"
        }),
    )
    .await
    .unwrap();

    run(
        &db,
        &agent_a,
        "field_value_set",
        json!({
            "request_id": req(),
            "object_type": "contact",
            "object_id": contact_a,
            "key": "tier",
            "value": "secret-a"
        }),
    )
    .await
    .unwrap();
    run(
        &db,
        &agent_b,
        "field_value_set",
        json!({
            "request_id": req(),
            "object_type": "contact",
            "object_id": contact_b,
            "key": "tier",
            "value": "secret-b"
        }),
    )
    .await
    .unwrap();

    // Direct SQL under tenant_scope hides Tenant B rows without explicit WHERE clauses.
    let mut tx = db.begin().await.unwrap();
    crate::tenant_scope::enter(&mut tx, ws_a).await.unwrap();

    let visible_defs: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM custom_field_definitions")
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    assert_eq!(
        visible_defs,
        vec![def_a["id"].as_str().unwrap().parse::<Uuid>().unwrap()]
    );

    let visible_vals: Vec<Uuid> = sqlx::query_scalar("SELECT object_id FROM custom_field_values")
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    assert_eq!(visible_vals, vec![contact_a]);

    // Cross-workspace DELETE on values affects 0 rows; DELETE on definitions is denied by grants.
    let cross_del = sqlx::query("DELETE FROM custom_field_values WHERE object_id = $1")
        .bind(contact_b)
        .execute(&mut *tx)
        .await
        .unwrap()
        .rows_affected();
    assert_eq!(cross_del, 0);

    let del_def_err = sqlx::query("DELETE FROM custom_field_definitions")
        .execute(&mut *tx)
        .await
        .unwrap_err();
    assert_pg_denied(del_def_err, "permission denied");
    tx.rollback().await.unwrap();

    // Cross-workspace INSERT into custom_field_definitions is rejected by RLS WITH CHECK.
    let mut tx = db.begin().await.unwrap();
    crate::tenant_scope::enter(&mut tx, ws_a).await.unwrap();
    let ins_err = sqlx::query(
        r#"INSERT INTO custom_field_definitions(
               workspace_id, object_type, key, label, field_type, created_by, updated_by
           )
           VALUES ($1, 'contact', 'rogue', 'Rogue', 'text', $2, $2)"#,
    )
    .bind(ws_b)
    .bind(owner_b.id)
    .execute(&mut *tx)
    .await
    .unwrap_err();
    assert_pg_denied(ins_err, "row-level security");
    tx.rollback().await.unwrap();

    // Cross-workspace INSERT into custom_field_values is rejected by RLS WITH CHECK.
    let contact_b2 = make_contact(&db, ws_b, "Bob Two", "bob2@b.invalid").await;
    let mut tx = db.begin().await.unwrap();
    crate::tenant_scope::enter(&mut tx, ws_a).await.unwrap();
    let val_ins_err = sqlx::query(
        r#"INSERT INTO custom_field_values(
               workspace_id, field_id, object_type, object_id, contact_id,
               value, text_value, updated_by
           )
           VALUES ($1, $2, 'contact', $3, $3, '"rogue"'::jsonb, 'rogue', $4)"#,
    )
    .bind(ws_b)
    .bind(def_b["id"].as_str().unwrap().parse::<Uuid>().unwrap())
    .bind(contact_b2)
    .bind(owner_b.id)
    .execute(&mut *tx)
    .await
    .unwrap_err();
    assert_pg_denied(val_ins_err, "row-level security");
    tx.rollback().await.unwrap();

    // Moving an existing definition across workspaces is rejected by RLS WITH CHECK.
    let mut tx = db.begin().await.unwrap();
    crate::tenant_scope::enter(&mut tx, ws_a).await.unwrap();
    let move_err =
        sqlx::query("UPDATE custom_field_definitions SET workspace_id = $1 WHERE id = $2")
            .bind(ws_b)
            .bind(def_a["id"].as_str().unwrap().parse::<Uuid>().unwrap())
            .execute(&mut *tx)
            .await
            .unwrap_err();
    assert_pg_denied(move_err, "row-level security");
    tx.rollback().await.unwrap();

    // Cross-workspace MCP tool calls and context() never leak or mutate Tenant A.
    assert!(
        run(&db, &agent_b, "field_get", json!({"id": def_a["id"]}))
            .await
            .is_err()
    );
    assert!(
        run(
            &db,
            &owner_b,
            "field_archive",
            json!({"request_id": req(), "id": def_a["id"], "version": 1})
        )
        .await
        .is_err()
    );
    assert!(
        run(
            &db,
            &agent_b,
            "field_value_set",
            json!({
                "request_id": req(),
                "object_type": "contact",
                "object_id": contact_a,
                "field_id": def_b["id"],
                "value": "tampered"
            })
        )
        .await
        .is_err()
    );
    assert!(
        run(
            &db,
            &agent_b,
            "field_values_get",
            json!({"object_type": "contact", "object_id": contact_a})
        )
        .await
        .is_err()
    );
    assert_eq!(scoped_context(&db, ws_b, contact_a).await, json!({}));
    assert_eq!(
        scoped_context(&db, ws_a, contact_a).await,
        json!({"tier": "secret-a"})
    );
}
