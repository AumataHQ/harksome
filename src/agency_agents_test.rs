//! Disposable PostgreSQL tests for cross-workspace agency agent links (`src/agency_agents.rs`).
//! All organizations, workspaces, agents, and email addresses are fictional.

use super::*;
use sha2::{Digest, Sha256};

async fn make_org(db: &PgPool, name: &str, kind: &str, owner_email: Option<&str>) -> Uuid {
    sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO organizations(name, kind, owner_email) VALUES ($1, $2, $3) RETURNING id",
    )
    .bind(name)
    .bind(kind)
    .bind(owner_email)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn make_workspace(db: &PgPool, org_id: Option<Uuid>, name: &str) -> Uuid {
    sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO workspaces(name, organization_id) VALUES ($1, $2) RETURNING id",
    )
    .bind(name)
    .bind(org_id)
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
) -> crate::Actor {
    let key_hash = Sha256::digest(Uuid::new_v4().as_bytes()).to_vec();
    let actor: crate::Actor = sqlx::query_as(
        r#"INSERT INTO actors(
               workspace_id, name, key_hash, human, enabled,
               can_write, can_publish, send_mode, autonomy_mode
           )
           VALUES ($1, $2, $3, true, $4, true, false, 'deny', 'review')
           RETURNING id, workspace_id, name, human, can_write, can_publish, send_mode, autonomy_mode"#,
    )
    .bind(workspace_id)
    .bind(name)
    .bind(key_hash)
    .bind(enabled)
    .fetch_one(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO workspace_members(workspace_id, actor_id, email, role) VALUES ($1, $2, $3, $4)",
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

#[allow(clippy::too_many_arguments)]
async fn make_agent(
    db: &PgPool,
    workspace_id: Uuid,
    name: &str,
    enabled: bool,
    can_write: bool,
    can_publish: bool,
    send_mode: &str,
    autonomy_mode: &str,
) -> crate::Actor {
    let key_hash = Sha256::digest(Uuid::new_v4().as_bytes()).to_vec();
    sqlx::query_as(
        r#"INSERT INTO actors(
               workspace_id, name, key_hash, human, enabled,
               can_write, can_publish, send_mode, autonomy_mode
           )
           VALUES ($1, $2, $3, false, $4, $5, $6, $7, $8)
           RETURNING id, workspace_id, name, human, can_write, can_publish, send_mode, autonomy_mode"#,
    )
    .bind(workspace_id)
    .bind(name)
    .bind(key_hash)
    .bind(enabled)
    .bind(can_write)
    .bind(can_publish)
    .bind(send_mode)
    .bind(autonomy_mode)
    .fetch_one(db)
    .await
    .unwrap()
}

#[test]
fn linked_target_name_is_clearly_marked_and_handles_unicode_and_suffix() {
    assert_eq!(
        format_linked_target_name("Codex", "Agency HQ", None),
        "Codex (linked from Agency HQ)"
    );
    assert_eq!(
        format_linked_target_name("Codex", "Agency HQ", Some("deadbeef")),
        "Codex (linked from Agency HQ) [deadbeef]"
    );
    assert_eq!(
        format_linked_target_name("Codex", "   ", None),
        "Codex (linked)"
    );
    let long_ws = "é".repeat(120);
    let marked = format_linked_target_name("Codex", &long_ws, None);
    assert!(marked.contains("(linked from "));
    assert_eq!(marked.chars().count(), "Codex (linked from )".len() + 80);
}

#[test]
fn nonusable_key_hash_is_random_and_cannot_match_sha256_bearer_digests() {
    let a = nonusable_key_hash();
    let b = nonusable_key_hash();
    assert_ne!(a, b);
    assert_eq!(a.len(), 40);
    assert_ne!(a.len(), Sha256::digest(b"any-bearer-token").len());
}

#[test]
fn parse_uuid_rejects_missing_malformed_and_nil_values() {
    let valid = Uuid::new_v4();
    assert_eq!(
        parse_uuid(&json!({"id": valid.to_string()}), "id").unwrap(),
        valid
    );
    assert!(parse_uuid(&json!({}), "id").is_err());
    assert!(parse_uuid(&json!({"id": "not-a-uuid"}), "id").is_err());
    assert!(parse_uuid(&json!({"id": Uuid::nil().to_string()}), "id").is_err());
}

#[sqlx::test]
async fn link_list_resolve_unlink_relink_and_audit_lifecycle(db: PgPool) {
    let org = make_org(
        &db,
        "Northstar Agency",
        "agency",
        Some("owner@agency.invalid"),
    )
    .await;
    let hq = make_workspace(&db, Some(org), "Agency HQ").await;
    let alpha = make_workspace(&db, Some(org), "Client Alpha").await;
    let beta = make_workspace(&db, Some(org), "Client Beta").await;

    let owner_hq = make_member(&db, hq, "Owner", "owner@agency.invalid", "owner", true).await;
    let _owner_alpha =
        make_member(&db, alpha, "Owner", "owner@agency.invalid", "owner", true).await;
    let _owner_beta = make_member(&db, beta, "Owner", "owner@agency.invalid", "owner", true).await;

    // Source agent has broad permissions in HQ; linked target actors must still start locked down.
    let codex = make_agent(&db, hq, "Codex", true, true, true, "allow", "autonomous").await;

    // Before linking: own workspace resolves/lists, unlinked workspaces are rejected.
    let before = list(&db, &codex).await.unwrap();
    assert_eq!(
        before,
        json!({"items": [{"id": hq, "name": "Agency HQ", "actor_id": codex.id}]})
    );
    let own_resolved = resolve(&db, &codex, hq).await.unwrap();
    assert_eq!(own_resolved.id, codex.id);
    assert_eq!(own_resolved.workspace_id, hq);
    assert!(resolve(&db, &codex, alpha).await.is_err());
    assert_eq!(
        manage(&db, &owner_hq, "agent_links", &json!({}))
            .await
            .unwrap(),
        json!({"items": []})
    );

    // Unknown actions and non-object inputs fail closed.
    assert!(
        manage(&db, &owner_hq, "unknown_action", &json!({}))
            .await
            .is_err()
    );
    assert!(
        manage(&db, &owner_hq, "agent_link", &json!("bad"))
            .await
            .is_err()
    );

    // Link Codex -> Client Alpha.
    let linked = manage(
        &db,
        &owner_hq,
        "agent_link",
        &json!({"agent_id": codex.id, "workspace_id": alpha}),
    )
    .await
    .unwrap();
    let target_alpha_id: Uuid = linked["target_id"].as_str().unwrap().parse().unwrap();
    assert_ne!(target_alpha_id, codex.id);
    assert_eq!(linked["agent_id"], json!(codex.id));
    assert_eq!(linked["workspace_id"], json!(alpha));
    assert_eq!(linked["name"], json!("Codex"));
    assert_eq!(linked["workspace"], json!("Client Alpha"));
    assert_eq!(linked["enabled"], json!(true));
    assert_eq!(linked["can_write"], json!(false));
    assert_eq!(linked["can_publish"], json!(false));
    assert_eq!(linked["send_mode"], json!("deny"));
    assert!(linked["target_name"].as_str().unwrap().contains("linked"));

    // Inspect target actor directly in PostgreSQL: read-only, disabled-send, nonusable key.
    let (t_name, t_key_hash, t_human, t_enabled, t_write, t_publish, t_send, t_autonomy): (
        String,
        Vec<u8>,
        bool,
        bool,
        bool,
        bool,
        String,
        String,
    ) = sqlx::query_as(
        "SELECT name, key_hash, human, enabled, can_write, can_publish, send_mode, autonomy_mode \
         FROM actors WHERE workspace_id = $1 AND id = $2",
    )
    .bind(alpha)
    .bind(target_alpha_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(t_name.contains("Codex") && t_name.contains("linked"));
    assert_eq!(t_key_hash.len(), 40);
    assert!(!t_human);
    assert!(t_enabled);
    assert!(!t_write);
    assert!(!t_publish);
    assert_eq!(t_send, "deny");
    assert_eq!(t_autonomy, "review");

    // Duplicate active link to the same workspace is rejected without creating an extra actor.
    let count_before: i64 =
        sqlx::query_scalar("SELECT count(*) FROM actors WHERE workspace_id = $1")
            .bind(alpha)
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(
        manage(
            &db,
            &owner_hq,
            "agent_link",
            &json!({"agent_id": codex.id, "workspace_id": alpha}),
        )
        .await
        .is_err()
    );
    let count_after: i64 =
        sqlx::query_scalar("SELECT count(*) FROM actors WHERE workspace_id = $1")
            .bind(alpha)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(count_before, count_after);

    // Link Codex -> Client Beta as well.
    let linked_beta = manage(
        &db,
        &owner_hq,
        "agent_link",
        &json!({"agent_id": codex.id, "workspace_id": beta}),
    )
    .await
    .unwrap();
    let target_beta_id: Uuid = linked_beta["target_id"].as_str().unwrap().parse().unwrap();

    // agent_links returns exact shape for both active links.
    let links_out = manage(&db, &owner_hq, "agent_links", &json!({}))
        .await
        .unwrap();
    assert_eq!(
        links_out,
        json!({
            "items": [
                {
                    "agent_id": codex.id,
                    "workspace_id": alpha,
                    "target_id": target_alpha_id,
                    "name": "Codex",
                    "workspace": "Client Alpha",
                },
                {
                    "agent_id": codex.id,
                    "workspace_id": beta,
                    "target_id": target_beta_id,
                    "name": "Codex",
                    "workspace": "Client Beta",
                }
            ]
        })
    );

    // list and resolve reflect both linked workspaces without expanding target scopes.
    let listed = list(&db, &codex).await.unwrap();
    assert_eq!(
        listed,
        json!({
            "items": [
                {"id": hq, "name": "Agency HQ", "actor_id": codex.id},
                {"id": alpha, "name": "Client Alpha", "actor_id": target_alpha_id},
                {"id": beta, "name": "Client Beta", "actor_id": target_beta_id},
            ]
        })
    );
    let resolved_alpha = resolve(&db, &codex, alpha).await.unwrap();
    assert_eq!(resolved_alpha.id, target_alpha_id);
    assert_eq!(resolved_alpha.workspace_id, alpha);
    assert!(!resolved_alpha.human);
    assert!(!resolved_alpha.can_write);
    assert!(!resolved_alpha.can_publish);
    assert_eq!(resolved_alpha.send_mode, "deny");

    // Seed a pending action on target_alpha_id to confirm unlink cancels pending work too.
    let contact_id: Uuid = sqlx::query_scalar(
        "INSERT INTO contacts(workspace_id, name, email) VALUES ($1, 'Pat Lee', 'pat@alpha.invalid') RETURNING id",
    )
    .bind(alpha)
    .fetch_one(&db)
    .await
    .unwrap();
    let pending_action_id: Uuid = sqlx::query_scalar(
        "INSERT INTO actions(workspace_id, actor_id, contact_id, contact_version, recipient, subject, body, status) \
         VALUES ($1, $2, $3, 1, 'pat@alpha.invalid', 'Hello', 'Body', 'pending') RETURNING id",
    )
    .bind(alpha)
    .bind(target_alpha_id)
    .bind(contact_id)
    .fetch_one(&db)
    .await
    .unwrap();

    // Unlink Codex -> Client Alpha.
    let unlinked = manage(
        &db,
        &owner_hq,
        "agent_unlink",
        &json!({"agent_id": codex.id, "workspace_id": alpha}),
    )
    .await
    .unwrap();
    assert_eq!(
        unlinked,
        json!({
            "agent_id": codex.id,
            "workspace_id": alpha,
            "target_id": target_alpha_id,
            "revoked": true,
        })
    );

    // Target actor is immediately disabled, pending action cancelled, and grant removed.
    let target_enabled: bool =
        sqlx::query_scalar("SELECT enabled FROM actors WHERE workspace_id = $1 AND id = $2")
            .bind(alpha)
            .bind(target_alpha_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(!target_enabled);
    let action_status: String =
        sqlx::query_scalar("SELECT status FROM actions WHERE workspace_id = $1 AND id = $2")
            .bind(alpha)
            .bind(pending_action_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(action_status, "cancelled");
    assert!(resolve(&db, &codex, alpha).await.is_err());
    assert_eq!(
        list(&db, &codex).await.unwrap(),
        json!({
            "items": [
                {"id": hq, "name": "Agency HQ", "actor_id": codex.id},
                {"id": beta, "name": "Client Beta", "actor_id": target_beta_id},
            ]
        })
    );

    // Even if someone manually re-enables the revoked target actor in SQL, resolve still rejects it.
    sqlx::query("UPDATE actors SET enabled = true WHERE workspace_id = $1 AND id = $2")
        .bind(alpha)
        .bind(target_alpha_id)
        .execute(&db)
        .await
        .unwrap();
    assert!(resolve(&db, &codex, alpha).await.is_err());
    assert!(resolve(&db, &resolved_alpha, alpha).await.is_err());

    // Unlinking an already-revoked link fails cleanly.
    assert!(
        manage(
            &db,
            &owner_hq,
            "agent_unlink",
            &json!({"agent_id": codex.id, "workspace_id": alpha}),
        )
        .await
        .is_err()
    );

    // Re-linking issues a NEW distinct bot actor without hitting UNIQUE(workspace_id, name).
    let relinked = manage(
        &db,
        &owner_hq,
        "agent_link",
        &json!({"agent_id": codex.id, "workspace_id": alpha}),
    )
    .await
    .unwrap();
    let target_alpha_v2: Uuid = relinked["target_id"].as_str().unwrap().parse().unwrap();
    assert_ne!(target_alpha_v2, target_alpha_id);
    assert!(relinked["target_name"].as_str().unwrap().contains("linked"));
    assert_eq!(
        resolve(&db, &codex, alpha).await.unwrap().id,
        target_alpha_v2
    );

    // Verify tenant_audit captured every link and unlink mutation.
    let audit_rows: Vec<(Uuid, Uuid, Uuid, String, Value)> = sqlx::query_as(
        "SELECT organization_id, workspace_id, actor_id, action, detail \
         FROM tenant_audit WHERE organization_id = $1",
    )
    .bind(org)
    .fetch_all(&db)
    .await
    .unwrap();
    let link_audits = audit_rows
        .iter()
        .filter(|(o, w, act, kind, _)| {
            *o == org && *w == hq && *act == owner_hq.id && kind == "agent_link"
        })
        .count();
    let unlink_audits = audit_rows
        .iter()
        .filter(|(o, w, act, kind, detail)| {
            *o == org
                && *w == hq
                && *act == owner_hq.id
                && kind == "agent_unlink"
                && detail["target_id"] == json!(target_alpha_id)
        })
        .count();
    assert_eq!(link_audits, 3);
    assert_eq!(unlink_audits, 1);
}

#[sqlx::test]
async fn enforces_owner_only_same_org_and_both_workspace_access_controls(db: PgPool) {
    let org1 = make_org(&db, "Agency One", "agency", Some("owner@one.invalid")).await;
    let org2 = make_org(&db, "Agency Two", "agency", Some("owner@one.invalid")).await;

    let w1 = make_workspace(&db, Some(org1), "HQ").await;
    let w2 = make_workspace(&db, Some(org1), "Managed").await;
    let w3 = make_workspace(&db, Some(org1), "AdminOnlyTarget").await;
    let w4 = make_workspace(&db, Some(org1), "DisabledOwnerTarget").await;
    let w_other_org = make_workspace(&db, Some(org2), "OtherOrg").await;

    let owner_w1 = make_member(&db, w1, "Owner", "owner@one.invalid", "owner", true).await;
    let owner_w2 = make_member(&db, w2, "Owner", "owner@one.invalid", "owner", true).await;
    let _admin_w3 = make_member(&db, w3, "Owner", "owner@one.invalid", "admin", true).await;
    let _disabled_w4 = make_member(&db, w4, "Owner", "owner@one.invalid", "owner", false).await;
    let _owner_other_org = make_member(
        &db,
        w_other_org,
        "Owner",
        "owner@one.invalid",
        "owner",
        true,
    )
    .await;

    let w1_only_owner =
        make_member(&db, w1, "SecondOwner", "second@one.invalid", "owner", true).await;
    let admin_w1 = make_member(&db, w1, "Admin", "admin@one.invalid", "admin", true).await;
    let operator_w1 = make_member(&db, w1, "Operator", "op@one.invalid", "operator", true).await;
    let approver_w1 = make_member(
        &db,
        w1,
        "Approver",
        "approver@one.invalid",
        "approver",
        true,
    )
    .await;
    let viewer_w1 = make_member(&db, w1, "Viewer", "viewer@one.invalid", "viewer", true).await;

    // Human actor without workspace_members row.
    let unbacked_human: crate::Actor = sqlx::query_as(
        "INSERT INTO actors(workspace_id, name, key_hash, human, enabled, can_write, send_mode) \
         VALUES ($1, 'GhostHuman', $2, true, true, true, 'deny') \
         RETURNING id, workspace_id, name, human, can_write, can_publish, send_mode, autonomy_mode",
    )
    .bind(w1)
    .bind(Sha256::digest(b"ghost-human").to_vec())
    .fetch_one(&db)
    .await
    .unwrap();

    let agent_w1 = make_agent(&db, w1, "Bot1", true, false, false, "deny", "review").await;
    let agent_w2 = make_agent(&db, w2, "Bot2", true, false, false, "deny", "review").await;

    // Non-human and non-owner roles cannot call manage.
    for caller in [
        &agent_w1,
        &admin_w1,
        &operator_w1,
        &approver_w1,
        &viewer_w1,
        &unbacked_human,
    ] {
        assert!(
            manage(&db, caller, "agent_links", &json!({}))
                .await
                .is_err()
        );
        assert!(
            manage(
                &db,
                caller,
                "agent_link",
                &json!({"agent_id": agent_w1.id, "workspace_id": w2}),
            )
            .await
            .is_err()
        );
    }

    // Cannot self-link, cross-org link, link where target role != owner, or where target owner is disabled.
    for bad_target in [w1, w3, w4, w_other_org] {
        assert!(
            manage(
                &db,
                &owner_w1,
                "agent_link",
                &json!({"agent_id": agent_w1.id, "workspace_id": bad_target}),
            )
            .await
            .is_err()
        );
    }

    // Cannot link an agent from another workspace (agent_w2 is not in owner_w1.workspace_id).
    assert!(
        manage(
            &db,
            &owner_w1,
            "agent_link",
            &json!({"agent_id": agent_w2.id, "workspace_id": w2}),
        )
        .await
        .is_err()
    );

    // Valid link by owner with enabled owner membership in both w1 and w2 succeeds.
    manage(
        &db,
        &owner_w1,
        "agent_link",
        &json!({"agent_id": agent_w1.id, "workspace_id": w2}),
    )
    .await
    .unwrap();

    // An owner of only w1 (not w2) cannot see or unlink the link into w2.
    assert_eq!(
        manage(&db, &w1_only_owner, "agent_links", &json!({}))
            .await
            .unwrap(),
        json!({"items": []})
    );
    assert!(
        manage(
            &db,
            &w1_only_owner,
            "agent_unlink",
            &json!({"agent_id": agent_w1.id, "workspace_id": w2}),
        )
        .await
        .is_err()
    );

    // Owner of both w1 and w2 can also unlink from the target workspace context (owner_w2).
    manage(
        &db,
        &owner_w2,
        "agent_unlink",
        &json!({"agent_id": agent_w1.id, "workspace_id": w2}),
    )
    .await
    .unwrap();
    assert!(resolve(&db, &agent_w1, w2).await.is_err());

    // Disabled caller actor in source workspace cannot manage links.
    sqlx::query("UPDATE actors SET enabled = false WHERE id = $1")
        .bind(owner_w1.id)
        .execute(&db)
        .await
        .unwrap();
    assert!(
        manage(&db, &owner_w1, "agent_links", &json!({}))
            .await
            .is_err()
    );
    assert!(
        manage(
            &db,
            &owner_w1,
            "agent_link",
            &json!({"agent_id": agent_w1.id, "workspace_id": w2}),
        )
        .await
        .is_err()
    );
}

#[sqlx::test]
async fn rejects_invalid_source_actors_and_prevents_chaining(db: PgPool) {
    let org = make_org(&db, "Chain Test Org", "agency", Some("owner@chain.invalid")).await;
    let w1 = make_workspace(&db, Some(org), "W1").await;
    let w2 = make_workspace(&db, Some(org), "W2").await;
    let w3 = make_workspace(&db, Some(org), "W3").await;

    let owner_w1 = make_member(&db, w1, "Owner", "owner@chain.invalid", "owner", true).await;
    let owner_w2 = make_member(&db, w2, "Owner", "owner@chain.invalid", "owner", true).await;
    let _owner_w3 = make_member(&db, w3, "Owner", "owner@chain.invalid", "owner", true).await;

    let disabled_bot = make_agent(
        &db,
        w1,
        "DisabledBot",
        false,
        false,
        false,
        "deny",
        "review",
    )
    .await;
    let system_bot = make_agent(&db, w1, "SysBot", true, false, false, "deny", "review").await;
    sqlx::query("INSERT INTO system_actors(workspace_id, actor_id) VALUES ($1, $2)")
        .bind(w1)
        .bind(system_bot.id)
        .execute(&db)
        .await
        .unwrap();

    // Human, disabled, and system actors are rejected as link sources.
    for invalid_source in [owner_w1.id, disabled_bot.id, system_bot.id] {
        assert!(
            manage(
                &db,
                &owner_w1,
                "agent_link",
                &json!({"agent_id": invalid_source, "workspace_id": w2}),
            )
            .await
            .is_err()
        );
    }

    // Create valid link A (W1) -> B (W2).
    let bot_a = make_agent(&db, w1, "BotA", true, false, false, "deny", "review").await;
    let linked = manage(
        &db,
        &owner_w1,
        "agent_link",
        &json!({"agent_id": bot_a.id, "workspace_id": w2}),
    )
    .await
    .unwrap();
    let bot_b_id: Uuid = linked["target_id"].as_str().unwrap().parse().unwrap();

    // Target actor B cannot be chained to W3.
    assert!(
        manage(
            &db,
            &owner_w2,
            "agent_link",
            &json!({"agent_id": bot_b_id, "workspace_id": w3}),
        )
        .await
        .is_err()
    );

    // Even after unlinking A -> B and manually re-enabling B, B still cannot be used as a source.
    manage(
        &db,
        &owner_w1,
        "agent_unlink",
        &json!({"agent_id": bot_a.id, "workspace_id": w2}),
    )
    .await
    .unwrap();
    sqlx::query("UPDATE actors SET enabled = true WHERE workspace_id = $1 AND id = $2")
        .bind(w2)
        .bind(bot_b_id)
        .execute(&db)
        .await
        .unwrap();
    assert!(
        manage(
            &db,
            &owner_w2,
            "agent_link",
            &json!({"agent_id": bot_b_id, "workspace_id": w3}),
        )
        .await
        .is_err()
    );
}

#[sqlx::test]
async fn resolve_and_list_dynamically_recheck_actors_org_and_owner_membership(db: PgPool) {
    let org1 = make_org(&db, "Org One", "agency", Some("owner@recheck.invalid")).await;
    let org2 = make_org(&db, "Org Two", "direct", Some("client@recheck.invalid")).await;
    let w1 = make_workspace(&db, Some(org1), "Agency").await;
    let w2 = make_workspace(&db, Some(org1), "Client").await;

    let owner_w1 = make_member(&db, w1, "Owner", "owner@recheck.invalid", "owner", true).await;
    let owner_w2 = make_member(&db, w2, "Owner", "owner@recheck.invalid", "owner", true).await;
    let agent = make_agent(&db, w1, "Scout", true, true, false, "review", "review").await;

    let linked = manage(
        &db,
        &owner_w1,
        "agent_link",
        &json!({"agent_id": agent.id, "workspace_id": w2}),
    )
    .await
    .unwrap();
    let target_id: Uuid = linked["target_id"].as_str().unwrap().parse().unwrap();

    // Baseline succeeds.
    assert_eq!(resolve(&db, &agent, w2).await.unwrap().id, target_id);
    assert_eq!(
        list(&db, &agent).await.unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // Human actors cannot call list or resolve.
    assert!(list(&db, &owner_w1).await.is_err());
    assert!(resolve(&db, &owner_w1, w1).await.is_err());

    // 1. Disabling target actor immediately blocks resolve and hides workspace from list.
    sqlx::query("UPDATE actors SET enabled = false WHERE id = $1")
        .bind(target_id)
        .execute(&db)
        .await
        .unwrap();
    assert!(resolve(&db, &agent, w2).await.is_err());
    assert_eq!(
        list(&db, &agent).await.unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    sqlx::query("UPDATE actors SET enabled = true WHERE id = $1")
        .bind(target_id)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(resolve(&db, &agent, w2).await.unwrap().id, target_id);

    // 2. Disabling source actor blocks resolve for both own and linked workspaces, and blocks list.
    sqlx::query("UPDATE actors SET enabled = false WHERE id = $1")
        .bind(agent.id)
        .execute(&db)
        .await
        .unwrap();
    assert!(resolve(&db, &agent, w1).await.is_err());
    assert!(resolve(&db, &agent, w2).await.is_err());
    assert!(list(&db, &agent).await.is_err());
    sqlx::query("UPDATE actors SET enabled = true WHERE id = $1")
        .bind(agent.id)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(resolve(&db, &agent, w2).await.unwrap().id, target_id);

    // 3. Turning target actor into a human actor blocks resolve and hides it from list.
    sqlx::query("UPDATE actors SET human = true WHERE id = $1")
        .bind(target_id)
        .execute(&db)
        .await
        .unwrap();
    assert!(resolve(&db, &agent, w2).await.is_err());
    assert_eq!(
        list(&db, &agent).await.unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    sqlx::query("UPDATE actors SET human = false WHERE id = $1")
        .bind(target_id)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(resolve(&db, &agent, w2).await.unwrap().id, target_id);

    // 4. Marking target actor as a system actor blocks resolve and hides it from list.
    sqlx::query("INSERT INTO system_actors(workspace_id, actor_id) VALUES ($1, $2)")
        .bind(w2)
        .bind(target_id)
        .execute(&db)
        .await
        .unwrap();
    assert!(resolve(&db, &agent, w2).await.is_err());
    assert_eq!(
        list(&db, &agent).await.unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    sqlx::query("DELETE FROM system_actors WHERE workspace_id = $1 AND actor_id = $2")
        .bind(w2)
        .bind(target_id)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(resolve(&db, &agent, w2).await.unwrap().id, target_id);

    // 4b. Marking source actor as a system actor blocks resolve (own & linked) and list.
    sqlx::query("INSERT INTO system_actors(workspace_id, actor_id) VALUES ($1, $2)")
        .bind(w1)
        .bind(agent.id)
        .execute(&db)
        .await
        .unwrap();
    assert!(resolve(&db, &agent, w1).await.is_err());
    assert!(resolve(&db, &agent, w2).await.is_err());
    assert!(list(&db, &agent).await.is_err());
    sqlx::query("DELETE FROM system_actors WHERE workspace_id = $1 AND actor_id = $2")
        .bind(w1)
        .bind(agent.id)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(resolve(&db, &agent, w2).await.unwrap().id, target_id);

    // 5. Disabling owner membership in target workspace blocks linked resolve and hides from list.
    sqlx::query("UPDATE actors SET enabled = false WHERE id = $1")
        .bind(owner_w2.id)
        .execute(&db)
        .await
        .unwrap();
    assert!(resolve(&db, &agent, w2).await.is_err());
    assert_eq!(
        list(&db, &agent).await.unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    sqlx::query("UPDATE actors SET enabled = true WHERE id = $1")
        .bind(owner_w2.id)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(resolve(&db, &agent, w2).await.unwrap().id, target_id);

    // 6. Disabling owner membership in source workspace blocks linked resolve and hides from list,
    //    while own workspace remains directly accessible to the agent.
    sqlx::query("UPDATE actors SET enabled = false WHERE id = $1")
        .bind(owner_w1.id)
        .execute(&db)
        .await
        .unwrap();
    assert!(resolve(&db, &agent, w2).await.is_err());
    assert_eq!(resolve(&db, &agent, w1).await.unwrap().id, agent.id);
    assert_eq!(
        list(&db, &agent).await.unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    sqlx::query("UPDATE actors SET enabled = true WHERE id = $1")
        .bind(owner_w1.id)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(resolve(&db, &agent, w2).await.unwrap().id, target_id);

    // 7. Demoting owner role in target workspace blocks linked resolve and hides from list.
    sqlx::query("UPDATE workspace_members SET role = 'admin' WHERE actor_id = $1")
        .bind(owner_w2.id)
        .execute(&db)
        .await
        .unwrap();
    assert!(resolve(&db, &agent, w2).await.is_err());
    assert_eq!(
        list(&db, &agent).await.unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    sqlx::query("UPDATE workspace_members SET role = 'owner' WHERE actor_id = $1")
        .bind(owner_w2.id)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(resolve(&db, &agent, w2).await.unwrap().id, target_id);

    // 8. Moving target workspace to another organization blocks linked resolve and hides from list.
    sqlx::query("UPDATE workspaces SET organization_id = $1 WHERE id = $2")
        .bind(org2)
        .bind(w2)
        .execute(&db)
        .await
        .unwrap();
    assert!(resolve(&db, &agent, w2).await.is_err());
    assert_eq!(
        list(&db, &agent).await.unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}
