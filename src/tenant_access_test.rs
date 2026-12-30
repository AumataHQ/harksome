//! Unit and disposable PostgreSQL tests for workspace member access, branding, quotas,
//! session revocation, auditing, and scoped MCP agent creation (`src/tenant_access.rs`).
//! All emails, names, and organizations are fictional.

use super::*;

struct TenantFixture {
    org_id: Uuid,
    workspace_id: Uuid,
    owner: Actor,
    owner_email: String,
}

async fn insert_human_member(
    db: &PgPool,
    workspace_id: Uuid,
    name: &str,
    email: &str,
    role: &str,
    enabled: bool,
) -> Actor {
    let actor: Actor = sqlx::query_as(
        r#"INSERT INTO actors(
               workspace_id,
               name,
               key_hash,
               human,
               enabled,
               can_write,
               can_publish,
               send_mode,
               autonomy_mode
           )
           VALUES($1, $2, $3, true, $4, $5, false, 'deny', 'review')
           RETURNING *"#,
    )
    .bind(workspace_id)
    .bind(name)
    .bind(random_unreadable_key_hash())
    .bind(enabled)
    .bind(role != "viewer")
    .fetch_one(db)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO workspace_members(workspace_id, actor_id, email, role) \
         VALUES($1, $2, $3, $4)",
    )
    .bind(workspace_id)
    .bind(actor.id)
    .bind(email)
    .bind(role)
    .execute(db)
    .await
    .unwrap();

    actor
}

async fn insert_agent(db: &PgPool, workspace_id: Uuid, name: &str) -> Actor {
    sqlx::query_as(
        r#"INSERT INTO actors(
               workspace_id,
               name,
               key_hash,
               human,
               enabled,
               can_write,
               can_publish,
               send_mode,
               autonomy_mode
           )
           VALUES($1, $2, $3, false, true, false, false, 'deny', 'review')
           RETURNING *"#,
    )
    .bind(workspace_id)
    .bind(name)
    .bind(random_unreadable_key_hash())
    .fetch_one(db)
    .await
    .unwrap()
}

async fn fetch_actor(db: &PgPool, actor_id: Uuid) -> Actor {
    sqlx::query_as("SELECT * FROM actors WHERE id = $1")
        .bind(actor_id)
        .fetch_one(db)
        .await
        .unwrap()
}

async fn setup_fixture(
    db: &PgPool,
    kind: &str,
    plan: &str,
    owner_email: Option<&str>,
) -> TenantFixture {
    let org_id: Uuid = sqlx::query_scalar(
        "INSERT INTO organizations(name, kind, owner_email, plan) \
         VALUES($1, $2, $3, $4) RETURNING id",
    )
    .bind("Fictional Org")
    .bind(kind)
    .bind(owner_email)
    .bind(plan)
    .fetch_one(db)
    .await
    .unwrap();

    let workspace_id: Uuid = sqlx::query_scalar(
        "INSERT INTO workspaces(name, organization_id) VALUES($1, $2) RETURNING id",
    )
    .bind("Fictional Primary Workspace")
    .bind(org_id)
    .fetch_one(db)
    .await
    .unwrap();

    let email = owner_email.unwrap_or("owner@example.invalid").to_owned();
    let owner =
        insert_human_member(db, workspace_id, "Workspace Owner", &email, "owner", true).await;

    TenantFixture {
        org_id,
        workspace_id,
        owner,
        owner_email: email,
    }
}

async fn audit_rows(
    db: &PgPool,
    org_id: Uuid,
    workspace_id: Uuid,
    action: &str,
) -> Vec<(Uuid, Value)> {
    sqlx::query_as(
        r#"SELECT actor_id, detail
           FROM tenant_audit
           WHERE organization_id = $1
             AND workspace_id = $2
             AND action = $3"#,
    )
    .bind(org_id)
    .bind(workspace_id)
    .bind(action)
    .fetch_all(db)
    .await
    .unwrap()
}

fn bounded_seat_plan() -> (&'static str, i64) {
    for plan in ["trial", "starter", "agency"] {
        let (_, seats, _) = crate::tenants::limits_for(plan);
        if (2..=500).contains(&seats) {
            return (plan, seats);
        }
    }
    let (_, seats, _) = crate::tenants::limits_for("starter");
    ("starter", seats)
}

#[test]
fn validates_names_hex_colors_roles_and_emails() {
    assert_eq!(
        validate_name("name", "  Acme Studio  ").unwrap(),
        "Acme Studio"
    );
    assert_eq!(validate_name("name", "Café & Co.").unwrap(), "Café & Co.");
    assert_eq!(
        validate_name("name", &"a".repeat(MAX_NAME_BYTES))
            .unwrap()
            .len(),
        MAX_NAME_BYTES
    );
    for bad in [
        "",
        "   ",
        "bad\nname",
        "bad\rname",
        "bad\tname",
        "bad\0name",
        "trailing\n",
        &"x".repeat(MAX_NAME_BYTES + 1),
    ] {
        assert!(
            validate_name("name", bad).is_err(),
            "expected err for {bad:?}"
        );
    }

    assert_eq!(validate_hex_color("#1a2b3c").unwrap(), "#1a2b3c");
    assert_eq!(validate_hex_color("#0F4C81").unwrap(), "#0f4c81");
    assert_eq!(validate_hex_color("#000000").unwrap(), "#000000");
    assert_eq!(validate_hex_color("#FFFFFF").unwrap(), "#ffffff");
    for bad in [
        "",
        "#fff",
        "1a2b3c",
        "#12345",
        "#1234567",
        "#12345678",
        "#gggggg",
        "red",
        "rgb(1,2,3)",
        "#1a2b3c;color:red",
        " #1a2b3c ",
    ] {
        assert!(validate_hex_color(bad).is_err(), "expected err for {bad:?}");
    }

    for role in ["admin", "operator", "approver", "viewer"] {
        assert_eq!(validate_invite_role(&json!({"role": role})).unwrap(), role);
    }
    for bad in ["owner", "ADMIN", "member", "", "viewer "] {
        assert!(
            validate_invite_role(&json!({"role": bad})).is_err(),
            "expected err for role {bad:?}"
        );
    }
    assert!(validate_invite_role(&json!({})).is_err());

    assert_eq!(
        validate_email(&json!({"email": "Alice.Smith+ops@Example.INVALID"})).unwrap(),
        "alice.smith+ops@example.invalid"
    );
    for bad in [
        "",
        " alice@example.invalid ",
        "Alice <alice@example.invalid>",
        "alice@example.invalid\n",
        "alice@127.0.0.1",
        "not-an-email",
    ] {
        assert!(
            validate_email(&json!({"email": bad})).is_err(),
            "expected err for email {bad:?}"
        );
    }

    let h1 = random_unreadable_key_hash();
    let h2 = random_unreadable_key_hash();
    assert_eq!(h1.len(), 32);
    assert_eq!(h2.len(), 32);
    assert_ne!(h1, h2);

    let t1 = generate_agent_token();
    let t2 = generate_agent_token();
    assert!(t1.starts_with("cmt_"));
    assert_eq!(t1.len(), 68);
    assert!(t1[4..].bytes().all(|b| b.is_ascii_hexdigit()));
    assert_ne!(t1, t2);
}

#[sqlx::test]
async fn role_hierarchy_self_protection_and_unauthorized_callers(db: PgPool) {
    let f = setup_fixture(&db, "agency", "internal", Some("owner@example.invalid")).await;

    // Owner cannot assign owner role or edit/revoke self (including mixed case).
    assert!(
        manage(
            &db,
            &f.owner,
            "invite",
            &json!({"email": "new@example.invalid", "role": "owner"})
        )
        .await
        .is_err()
    );
    assert!(
        manage(
            &db,
            &f.owner,
            "invite",
            &json!({"email": "OWNER@EXAMPLE.INVALID", "role": "admin"})
        )
        .await
        .is_err()
    );
    assert!(
        manage(&db, &f.owner, "revoke", &json!({"email": f.owner_email}))
            .await
            .is_err()
    );

    // Owner invites admin1, admin2, operator, approver, and viewer.
    let admin1_res = manage(
        &db,
        &f.owner,
        "invite",
        &json!({"email": "Admin1@Example.INVALID", "role": "admin"}),
    )
    .await
    .unwrap();
    assert_eq!(admin1_res["email"], "admin1@example.invalid");
    assert_eq!(admin1_res["role"], "admin");
    assert_eq!(admin1_res["enabled"], true);
    assert_eq!(admin1_res["reinvited"], false);
    assert!(admin1_res.get("token").is_none());

    let admin2_res = manage(
        &db,
        &f.owner,
        "invite",
        &json!({"email": "admin2@example.invalid", "role": "admin"}),
    )
    .await
    .unwrap();
    let op_res = manage(
        &db,
        &f.owner,
        "invite",
        &json!({"email": "op@example.invalid", "role": "operator"}),
    )
    .await
    .unwrap();
    let approver_res = manage(
        &db,
        &f.owner,
        "invite",
        &json!({"email": "approver@example.invalid", "role": "approver"}),
    )
    .await
    .unwrap();
    let viewer_res = manage(
        &db,
        &f.owner,
        "invite",
        &json!({"email": "viewer@example.invalid", "role": "viewer"}),
    )
    .await
    .unwrap();

    let admin1_id: Uuid = admin1_res["actor_id"].as_str().unwrap().parse().unwrap();
    let admin2_id: Uuid = admin2_res["actor_id"].as_str().unwrap().parse().unwrap();
    let op_id: Uuid = op_res["actor_id"].as_str().unwrap().parse().unwrap();
    let approver_id: Uuid = approver_res["actor_id"].as_str().unwrap().parse().unwrap();
    let viewer_id: Uuid = viewer_res["actor_id"].as_str().unwrap().parse().unwrap();

    let admin1 = fetch_actor(&db, admin1_id).await;
    let op = fetch_actor(&db, op_id).await;
    let approver = fetch_actor(&db, approver_id).await;
    let viewer = fetch_actor(&db, viewer_id).await;

    assert!(admin1.human && admin1.can_write && !admin1.can_publish && admin1.send_mode == "deny");
    assert!(op.human && op.can_write && !op.can_publish && op.send_mode == "deny");
    assert!(viewer.human && !viewer.can_write && !viewer.can_publish && viewer.send_mode == "deny");

    // Admin cannot promote to admin, invite admin, edit/revoke another admin or owner, or self.
    for (action, payload) in [
        (
            "invite",
            json!({"email": "newadmin@example.invalid", "role": "admin"}),
        ),
        (
            "invite",
            json!({"email": "op@example.invalid", "role": "admin"}),
        ),
        (
            "invite",
            json!({"email": "admin2@example.invalid", "role": "viewer"}),
        ),
        (
            "invite",
            json!({"email": "owner@example.invalid", "role": "viewer"}),
        ),
        (
            "invite",
            json!({"email": "admin1@example.invalid", "role": "viewer"}),
        ),
        ("revoke", json!({"email": "admin2@example.invalid"})),
        ("revoke", json!({"email": "owner@example.invalid"})),
        ("revoke", json!({"email": "admin1@example.invalid"})),
    ] {
        assert!(
            manage(&db, &admin1, action, &payload).await.is_err(),
            "admin should not be allowed to run {action} with {payload}"
        );
    }

    // Even if admin2 is disabled, admin1 still cannot manage or re-enable admin2.
    manage(
        &db,
        &f.owner,
        "revoke",
        &json!({"email": "admin2@example.invalid"}),
    )
    .await
    .unwrap();
    assert!(
        manage(
            &db,
            &admin1,
            "invite",
            &json!({"email": "admin2@example.invalid", "role": "viewer"})
        )
        .await
        .is_err()
    );
    assert!(
        manage(
            &db,
            &admin1,
            "revoke",
            &json!({"email": "admin2@example.invalid"})
        )
        .await
        .is_err()
    );

    // Owner CAN re-enable or demote admin2.
    let demoted = manage(
        &db,
        &f.owner,
        "invite",
        &json!({"email": "admin2@example.invalid", "role": "operator"}),
    )
    .await
    .unwrap();
    assert_eq!(demoted["actor_id"], admin2_id.to_string());
    assert_eq!(demoted["role"], "operator");
    assert_eq!(demoted["reinvited"], true);

    // Admin CAN invite/edit/revoke non-admin roles.
    let invited_by_admin = manage(
        &db,
        &admin1,
        "invite",
        &json!({"email": "helper@example.invalid", "role": "operator"}),
    )
    .await
    .unwrap();
    assert_eq!(invited_by_admin["role"], "operator");
    let promoted_to_approver = manage(
        &db,
        &admin1,
        "invite",
        &json!({"email": "helper@example.invalid", "role": "approver"}),
    )
    .await
    .unwrap();
    assert_eq!(promoted_to_approver["role"], "approver");
    assert_eq!(promoted_to_approver["reinvited"], false);
    manage(
        &db,
        &admin1,
        "revoke",
        &json!({"email": "helper@example.invalid"}),
    )
    .await
    .unwrap();

    // Non-admin roles, agents (even spoofed human=true), and non-members are denied everywhere.
    let bot = insert_agent(&db, f.workspace_id, "Regular Bot").await;
    let mut spoofed_bot = bot.clone();
    spoofed_bot.human = true;
    let unlinked_human: Actor = sqlx::query_as(
        r#"INSERT INTO actors(
               workspace_id, name, key_hash, human, enabled, can_write, send_mode, autonomy_mode
           )
           VALUES($1, 'Legacy Unlinked', $2, true, true, true, 'deny', 'review')
           RETURNING *"#,
    )
    .bind(f.workspace_id)
    .bind(random_unreadable_key_hash())
    .fetch_one(&db)
    .await
    .unwrap();

    for caller in [&op, &approver, &viewer, &bot, &spoofed_bot, &unlinked_human] {
        for (action, payload) in [
            (
                "invite",
                json!({"email": "denied@example.invalid", "role": "viewer"}),
            ),
            ("revoke", json!({"email": "viewer@example.invalid"})),
            ("brand", json!({"display_name": "Nope", "color": "#112233"})),
            ("agent_create", json!({"name": "Denied Bot"})),
        ] {
            assert!(
                manage(&db, caller, action, &payload).await.is_err(),
                "unauthorized actor {} should fail {action}",
                caller.name
            );
        }
    }

    // Unknown actions and non-object inputs fail closed.
    assert!(manage(&db, &f.owner, "unknown", &json!({})).await.is_err());
    assert!(
        manage(&db, &f.owner, "invite", &json!(["bad"]))
            .await
            .is_err()
    );

    let invite_audits = audit_rows(&db, f.org_id, f.workspace_id, "invite").await;
    assert_eq!(invite_audits.len(), 8);
    let revoke_audits = audit_rows(&db, f.org_id, f.workspace_id, "revoke").await;
    assert_eq!(revoke_audits.len(), 2);
}

#[sqlx::test]
async fn revoke_disables_actor_rotates_key_clears_sessions_and_reinvite_keeps_old_sessions_dead(
    db: PgPool,
) {
    let f = setup_fixture(&db, "direct", "internal", Some("owner@example.invalid")).await;
    let invited = manage(
        &db,
        &f.owner,
        "invite",
        &json!({"email": "alice@example.invalid", "role": "operator"}),
    )
    .await
    .unwrap();
    let alice_id: Uuid = invited["actor_id"].as_str().unwrap().parse().unwrap();

    let (orig_enabled, orig_key_hash): (bool, Vec<u8>) =
        sqlx::query_as("SELECT enabled, key_hash FROM actors WHERE id = $1")
            .bind(alice_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(orig_enabled);
    assert_eq!(orig_key_hash.len(), 32);

    // Seed both an active browser session and an unredeemed magic link for Alice.
    let active_link = Sha256::digest(b"active-link").to_vec();
    let active_session = Sha256::digest(b"active-session").to_vec();
    let pending_link = Sha256::digest(b"pending-link").to_vec();
    let binding = Sha256::digest(b"https://comet.example.invalid\nalice@example.invalid").to_vec();

    sqlx::query(
        r#"INSERT INTO owner_sign_ins(
               link_hash, workspace_id, actor_id, binding, actor_key_hash, redeemed_at, session_hash
           )
           VALUES($1, $2, $3, $4, $5, now(), $6)"#,
    )
    .bind(&active_link)
    .bind(f.workspace_id)
    .bind(alice_id)
    .bind(&binding)
    .bind(&orig_key_hash)
    .bind(&active_session)
    .execute(&db)
    .await
    .unwrap();

    sqlx::query(
        r#"INSERT INTO owner_sign_ins(
               link_hash, workspace_id, actor_id, binding, actor_key_hash
           )
           VALUES($1, $2, $3, $4, $5)"#,
    )
    .bind(&pending_link)
    .bind(f.workspace_id)
    .bind(alice_id)
    .bind(&binding)
    .bind(&orig_key_hash)
    .execute(&db)
    .await
    .unwrap();

    // Revoke Alice immediately.
    let revoked = manage(
        &db,
        &f.owner,
        "revoke",
        &json!({"email": "ALICE@EXAMPLE.INVALID"}),
    )
    .await
    .unwrap();
    assert_eq!(revoked["actor_id"], alice_id.to_string());
    assert_eq!(revoked["enabled"], false);
    assert_eq!(revoked["revoked_sessions"], 2);

    let (enabled_after, key_after_revoke): (bool, Vec<u8>) =
        sqlx::query_as("SELECT enabled, key_hash FROM actors WHERE id = $1")
            .bind(alice_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(!enabled_after);
    assert_ne!(key_after_revoke, orig_key_hash);

    // Every owner_sign_ins row must have session_hash cleared and redeemed_at set.
    let live_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM owner_sign_ins \
         WHERE actor_id = $1 AND (session_hash IS NOT NULL OR redeemed_at IS NULL)",
    )
    .bind(alice_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(live_rows, 0);

    // Reinvite Alice as viewer: re-enables same actor_id, rotates key again, drops can_write.
    let reinvited = manage(
        &db,
        &f.owner,
        "invite",
        &json!({"email": "alice@example.invalid", "role": "viewer"}),
    )
    .await
    .unwrap();
    assert_eq!(reinvited["actor_id"], alice_id.to_string());
    assert_eq!(reinvited["role"], "viewer");
    assert_eq!(reinvited["enabled"], true);
    assert_eq!(reinvited["reinvited"], true);

    let (enabled_re, can_write_re, key_after_reinvite): (bool, bool, Vec<u8>) =
        sqlx::query_as("SELECT enabled, can_write, key_hash FROM actors WHERE id = $1")
            .bind(alice_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(enabled_re);
    assert!(!can_write_re);
    assert_ne!(key_after_reinvite, orig_key_hash);
    assert_ne!(key_after_reinvite, key_after_revoke);

    // Even if disabled externally via SQL while holding a session, reinvite kills old sessions.
    let stale_session = Sha256::digest(b"stale-session-after-sql-disable").to_vec();
    sqlx::query(
        r#"INSERT INTO owner_sign_ins(
               link_hash, workspace_id, actor_id, binding, actor_key_hash, redeemed_at, session_hash
           )
           VALUES($1, $2, $3, $4, $5, now(), $6)"#,
    )
    .bind(Sha256::digest(b"stale-link").to_vec())
    .bind(f.workspace_id)
    .bind(alice_id)
    .bind(&binding)
    .bind(&key_after_reinvite)
    .bind(&stale_session)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query("UPDATE actors SET enabled = false WHERE id = $1")
        .bind(alice_id)
        .execute(&db)
        .await
        .unwrap();

    manage(
        &db,
        &f.owner,
        "invite",
        &json!({"email": "alice@example.invalid", "role": "operator"}),
    )
    .await
    .unwrap();

    let remaining_stale: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM owner_sign_ins WHERE actor_id = $1 AND session_hash IS NOT NULL",
    )
    .bind(alice_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(remaining_stale, 0);
}

#[sqlx::test]
async fn seat_quotas_account_for_disabled_reinvites_and_concurrent_org_serialization(db: PgPool) {
    let (plan, max_seats) = bounded_seat_plan();
    assert!(max_seats >= 2, "expected a plan with at least 2 seats");

    let f = setup_fixture(&db, "agency", plan, Some("owner@example.invalid")).await;

    // Create a second workspace in the same org with the same owner to verify org-wide
    // distinct-email seat accounting and cross-workspace concurrency serialization.
    let ws2_id: Uuid = sqlx::query_scalar(
        "INSERT INTO workspaces(name, organization_id) VALUES('Client Workspace 2', $1) \
         RETURNING id",
    )
    .bind(f.org_id)
    .fetch_one(&db)
    .await
    .unwrap();
    let owner_ws2 = insert_human_member(
        &db,
        ws2_id,
        "Workspace Owner",
        &f.owner_email,
        "owner",
        true,
    )
    .await;

    // Owner occupies 1 distinct seat across both workspaces. Fill seats up to (max_seats - 1).
    for idx in 1..(max_seats - 1) {
        let email = format!("seed-{idx}@example.invalid");
        insert_human_member(&db, f.workspace_id, &email, &email, "viewer", true).await;
    }

    // 1 seat remains: inviting Alice fills the org to max_seats.
    manage(
        &db,
        &f.owner,
        "invite",
        &json!({"email": "alice@example.invalid", "role": "operator"}),
    )
    .await
    .unwrap();

    // At capacity: inviting Bob must fail cleanly without creating a row.
    let over = manage(
        &db,
        &f.owner,
        "invite",
        &json!({"email": "bob@example.invalid", "role": "viewer"}),
    )
    .await
    .unwrap_err();
    assert!(over.to_string().to_lowercase().contains("seat"));

    // At capacity: updating Alice's role in ws1 and adding already-active Alice to ws2 succeed.
    manage(
        &db,
        &f.owner,
        "invite",
        &json!({"email": "alice@example.invalid", "role": "approver"}),
    )
    .await
    .unwrap();
    manage(
        &db,
        &owner_ws2,
        "invite",
        &json!({"email": "alice@example.invalid", "role": "viewer"}),
    )
    .await
    .unwrap();

    // Revoking Alice only in ws1 does NOT free an org seat while Alice is still active in ws2.
    manage(
        &db,
        &f.owner,
        "revoke",
        &json!({"email": "alice@example.invalid"}),
    )
    .await
    .unwrap();
    assert!(
        manage(
            &db,
            &f.owner,
            "invite",
            &json!({"email": "bob@example.invalid", "role": "viewer"})
        )
        .await
        .is_err()
    );

    // Revoking Alice in ws2 too frees her org seat; Bob can now be invited.
    manage(
        &db,
        &owner_ws2,
        "revoke",
        &json!({"email": "alice@example.invalid"}),
    )
    .await
    .unwrap();
    manage(
        &db,
        &f.owner,
        "invite",
        &json!({"email": "bob@example.invalid", "role": "operator"}),
    )
    .await
    .unwrap();

    // At capacity again: reinviting disabled Alice MUST be rejected by seat quota!
    assert!(
        manage(
            &db,
            &f.owner,
            "invite",
            &json!({"email": "alice@example.invalid", "role": "operator"})
        )
        .await
        .is_err()
    );

    // Revoke Bob -> 1 seat free -> race two concurrent invites across ws1 and ws2!
    manage(
        &db,
        &f.owner,
        "revoke",
        &json!({"email": "bob@example.invalid"}),
    )
    .await
    .unwrap();
    let input0 = json!({"email": "race1@example.invalid", "role": "viewer"});
    let input1 = json!({"email": "race2@example.invalid", "role": "viewer"});
    let (r1, r2) = tokio::join!(
        manage(&db, &f.owner, "invite", &input0),
        manage(&db, &owner_ws2, "invite", &input1),
    );
    let ok_count = usize::from(r1.is_ok()) + usize::from(r2.is_ok());
    let err_count = usize::from(r1.is_err()) + usize::from(r2.is_err());
    assert_eq!(
        ok_count, 1,
        "exactly one concurrent invite must win the last seat"
    );
    assert_eq!(
        err_count, 1,
        "the second concurrent invite must hit seat quota"
    );

    let active_seats: i64 = sqlx::query_scalar(
        r#"SELECT count(DISTINCT lower(m.email))
           FROM workspace_members m
           JOIN workspaces w ON w.id = m.workspace_id
           JOIN actors a ON a.workspace_id = m.workspace_id AND a.id = m.actor_id
           WHERE w.organization_id = $1 AND a.human AND a.enabled"#,
    )
    .bind(f.org_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(active_seats, max_seats);
}

#[sqlx::test]
async fn brand_and_agent_create_enforce_validation_scoping_and_auditing(db: PgPool) {
    let f1 = setup_fixture(&db, "direct", "internal", Some("owner1@example.invalid")).await;
    let f2 = setup_fixture(&db, "direct", "internal", Some("owner2@example.invalid")).await;

    // Seed an extra key in workspace 1 brand to verify merge preserves unrelated keys.
    sqlx::query("UPDATE workspaces SET brand = '{\"logo_key\": \"keep\"}'::jsonb WHERE id = $1")
        .bind(f1.workspace_id)
        .execute(&db)
        .await
        .unwrap();

    // Passing another workspace_id in input must be ignored; update applies only to caller's ws.
    let branded = manage(
        &db,
        &f1.owner,
        "brand",
        &json!({
            "workspace_id": f2.workspace_id,
            "display_name": "  Juniper Advisory  ",
            "color": "#0F4C81"
        }),
    )
    .await
    .unwrap();
    assert_eq!(branded["workspace_id"], f1.workspace_id.to_string());
    assert_eq!(branded["brand"]["display_name"], "Juniper Advisory");
    assert_eq!(branded["brand"]["color"], "#0f4c81");
    assert_eq!(branded["brand"]["logo_key"], "keep");

    let ws2_brand: Value = sqlx::query_scalar("SELECT brand FROM workspaces WHERE id = $1")
        .bind(f2.workspace_id)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(ws2_brand, json!({}));

    // Invalid brand inputs fail without writing audit rows.
    for bad in [
        json!({"display_name": "", "color": "#112233"}),
        json!({"display_name": "Bad\nName", "color": "#112233"}),
        json!({"display_name": "Valid", "color": "#fff"}),
        json!({"display_name": "Valid", "color": "#112233;background:red"}),
        json!({"display_name": "Valid"}),
    ] {
        assert!(manage(&db, &f1.owner, "brand", &bad).await.is_err());
    }
    let brand_audits = audit_rows(&db, f1.org_id, f1.workspace_id, "brand").await;
    assert_eq!(brand_audits.len(), 1);
    assert_eq!(brand_audits[0].0, f1.owner.id);

    // Forged actor carrying ws1 id with ws2 workspace_id must be rejected inside tx.
    let mut forged = f1.owner.clone();
    forged.workspace_id = f2.workspace_id;
    for (action, payload) in [
        (
            "invite",
            json!({"email": "x@example.invalid", "role": "viewer"}),
        ),
        ("revoke", json!({"email": "owner2@example.invalid"})),
        (
            "brand",
            json!({"display_name": "Hijack", "color": "#112233"}),
        ),
        ("agent_create", json!({"name": "Hijack Bot"})),
    ] {
        assert!(manage(&db, &forged, action, &payload).await.is_err());
    }

    // Create scoped read-only MCP agent.
    let created = manage(
        &db,
        &f1.owner,
        "agent_create",
        &json!({"name": "  Triage Bot  "}),
    )
    .await
    .unwrap();
    let agent_id: Uuid = created["id"].as_str().unwrap().parse().unwrap();
    let token = created["token"].as_str().unwrap();
    assert!(token.starts_with("cmt_"));
    assert_eq!(token.len(), 68);
    assert_eq!(created["name"], "Triage Bot");
    assert_eq!(created["can_write"], false);
    assert_eq!(created["can_publish"], false);
    assert_eq!(created["send_mode"], "deny");
    assert_eq!(created["autonomy_mode"], "review");

    let (ws, name, key_hash, human, enabled, can_write, can_publish, send_mode, autonomy_mode): (
        Uuid,
        String,
        Vec<u8>,
        bool,
        bool,
        bool,
        bool,
        String,
        String,
    ) = sqlx::query_as(
        r#"SELECT workspace_id, name, key_hash, human, enabled, can_write, can_publish,
                  send_mode, autonomy_mode
           FROM actors
           WHERE id = $1"#,
    )
    .bind(agent_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(ws, f1.workspace_id);
    assert_eq!(name, "Triage Bot");
    assert_eq!(key_hash, Sha256::digest(token.as_bytes()).to_vec());
    assert!(!human);
    assert!(enabled);
    assert!(!can_write);
    assert!(!can_publish);
    assert_eq!(send_mode, "deny");
    assert_eq!(autonomy_mode, "review");

    // Duplicate agent name in same workspace is rejected; same name in ws2 succeeds.
    assert!(
        manage(
            &db,
            &f1.owner,
            "agent_create",
            &json!({"name": "Triage Bot"})
        )
        .await
        .is_err()
    );
    manage(
        &db,
        &f2.owner,
        "agent_create",
        &json!({"name": "Triage Bot"}),
    )
    .await
    .unwrap();

    // Audit row must exist and must NEVER leak the raw bearer token.
    let agent_audits = audit_rows(&db, f1.org_id, f1.workspace_id, "agent_create").await;
    assert_eq!(agent_audits.len(), 1);
    assert_eq!(agent_audits[0].1["agent_id"], agent_id.to_string());
    assert!(!agent_audits[0].1.to_string().contains(token));

    // Existing agent named like an email does not DoS inviting that human email.
    manage(
        &db,
        &f1.owner,
        "agent_create",
        &json!({"name": "collision@example.invalid"}),
    )
    .await
    .unwrap();
    let invited = manage(
        &db,
        &f1.owner,
        "invite",
        &json!({"email": "collision@example.invalid", "role": "operator"}),
    )
    .await
    .unwrap();
    assert_eq!(invited["email"], "collision@example.invalid");

    // Cross-workspace revoke fails and leaves target workspace member enabled.
    manage(
        &db,
        &f2.owner,
        "invite",
        &json!({"email": "onlyws2@example.invalid", "role": "operator"}),
    )
    .await
    .unwrap();
    assert!(
        manage(
            &db,
            &f1.owner,
            "revoke",
            &json!({"email": "onlyws2@example.invalid"})
        )
        .await
        .is_err()
    );
}

#[sqlx::test]
async fn disabled_caller_and_unlinked_workspace_fail_closed(db: PgPool) {
    let f = setup_fixture(&db, "direct", "internal", None).await;
    let admin_res = manage(
        &db,
        &f.owner,
        "invite",
        &json!({"email": "admin@example.invalid", "role": "admin"}),
    )
    .await
    .unwrap();
    let admin_id: Uuid = admin_res["actor_id"].as_str().unwrap().parse().unwrap();
    let stale_admin = fetch_actor(&db, admin_id).await;

    // Owner revokes admin; stale in-memory Actor must fail every handler inside tx.
    manage(
        &db,
        &f.owner,
        "revoke",
        &json!({"email": "admin@example.invalid"}),
    )
    .await
    .unwrap();
    for (action, payload) in [
        (
            "invite",
            json!({"email": "late@example.invalid", "role": "viewer"}),
        ),
        ("revoke", json!({"email": "owner@example.invalid"})),
        ("brand", json!({"display_name": "Late", "color": "#112233"})),
        ("agent_create", json!({"name": "Late Bot"})),
    ] {
        assert!(manage(&db, &stale_admin, action, &payload).await.is_err());
    }

    // Even with organizations.owner_email = NULL, owner membership role is still protected.
    let admin2_res = manage(
        &db,
        &f.owner,
        "invite",
        &json!({"email": "admin2@example.invalid", "role": "admin"}),
    )
    .await
    .unwrap();
    let admin2 = fetch_actor(
        &db,
        admin2_res["actor_id"].as_str().unwrap().parse().unwrap(),
    )
    .await;
    assert!(
        manage(&db, &admin2, "revoke", &json!({"email": f.owner_email}))
            .await
            .is_err()
    );
    assert!(
        manage(
            &db,
            &admin2,
            "invite",
            &json!({"email": f.owner_email, "role": "viewer"})
        )
        .await
        .is_err()
    );

    // Workspace without an organization_id fails closed.
    let orphan_ws: Uuid =
        sqlx::query_scalar("INSERT INTO workspaces(name) VALUES('Orphan Workspace') RETURNING id")
            .fetch_one(&db)
            .await
            .unwrap();
    let orphan_owner = insert_human_member(
        &db,
        orphan_ws,
        "Orphan Owner",
        "orphan@example.invalid",
        "owner",
        true,
    )
    .await;
    assert!(
        manage(
            &db,
            &orphan_owner,
            "brand",
            &json!({"display_name": "Orphan", "color": "#112233"})
        )
        .await
        .is_err()
    );
}
