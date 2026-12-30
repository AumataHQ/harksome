//! Disposable PostgreSQL tests for explicit owner-granted MCP mandates (`src/mandates.rs`).
//! All organizations, workspaces, tokens, actors, and email addresses are fictional.

use super::*;
use axum::{http::StatusCode, middleware};
use chrono::Duration;
use sha2::{Digest, Sha256};

#[derive(sqlx::FromRow)]
struct AuditRow {
    action: String,
    outcome: String,
    grantor_id: Option<Uuid>,
    agent_id: Uuid,
    operation: String,
    reason: Option<String>,
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

fn authed_router(db: PgPool) -> Router {
    routes()
        .route_layer(middleware::from_fn_with_state(
            (db.clone(), None::<crate::login::Login>),
            crate::auth,
        ))
        .with_state(db)
}

fn token_hash(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

fn future_rfc3339(hours: i64) -> String {
    (Utc::now() + Duration::hours(hours)).to_rfc3339()
}

async fn make_org(
    db: &PgPool,
    name: &str,
    kind: &str,
    plan: &str,
    status: &str,
    owner_email: Option<&str>,
) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO organizations(name, kind, plan, status, owner_email) \
         VALUES ($1, $2, $3, $4, $5) RETURNING id",
    )
    .bind(name)
    .bind(kind)
    .bind(plan)
    .bind(status)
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

async fn make_member_with_token(
    db: &PgPool,
    workspace_id: Uuid,
    name: &str,
    email: &str,
    role: &str,
    enabled: bool,
) -> (crate::Actor, String) {
    let token = format!("cmt_test_human_{}", Uuid::new_v4().simple());
    let actor: crate::Actor = sqlx::query_as(
        r#"INSERT INTO actors(
               workspace_id, name, key_hash, human, enabled,
               can_write, can_publish, send_mode, autonomy_mode
           )
           VALUES ($1, $2, $3, true, $4, true, false, 'deny', 'review')
           RETURNING id, workspace_id, name, human, can_write,
                     can_publish, send_mode, autonomy_mode"#,
    )
    .bind(workspace_id)
    .bind(name)
    .bind(token_hash(&token))
    .bind(enabled)
    .fetch_one(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO workspace_members(workspace_id, actor_id, email, role) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(workspace_id)
    .bind(actor.id)
    .bind(email.to_lowercase())
    .bind(role)
    .execute(db)
    .await
    .unwrap();
    (actor, token)
}

async fn make_agent_with_token(
    db: &PgPool,
    workspace_id: Uuid,
    name: &str,
    enabled: bool,
) -> (crate::Actor, String) {
    let token = format!("cmt_test_agent_{}", Uuid::new_v4().simple());
    let actor: crate::Actor = sqlx::query_as(
        r#"INSERT INTO actors(
               workspace_id, name, key_hash, human, enabled,
               can_write, can_publish, send_mode, autonomy_mode
           )
           VALUES ($1, $2, $3, false, $4, true, false, 'deny', 'review')
           RETURNING id, workspace_id, name, human, can_write,
                     can_publish, send_mode, autonomy_mode"#,
    )
    .bind(workspace_id)
    .bind(name)
    .bind(token_hash(&token))
    .bind(enabled)
    .fetch_one(db)
    .await
    .unwrap();
    (actor, token)
}

async fn post_mandates(
    client: &reqwest::Client,
    base: &str,
    token: Option<&str>,
    workspace_header: Option<Uuid>,
    body: Value,
) -> (StatusCode, Option<Value>) {
    let mut req = client.post(format!("{base}/api/mandates")).json(&body);
    if let Some(t) = token {
        req = req.header("Authorization", format!("Bearer {t}"));
    }
    if let Some(ws) = workspace_header {
        req = req.header("X-Comet-Workspace", ws.to_string());
    }
    let resp = req.send().await.unwrap();
    let status = resp.status();
    let text = resp.text().await.unwrap();
    let parsed = if text.is_empty() {
        None
    } else {
        serde_json::from_str::<Value>(&text).ok()
    };
    (status, parsed)
}

#[test]
fn unit_validators_reject_invalid_fields_and_impersonation_keys() {
    assert_eq!(sanitize_audit_operation("op\0\n\t_clean"), "op_clean");
    let long = "é".repeat(100);
    let bounded = sanitize_audit_operation(&long);
    assert!(bounded.len() <= MAX_OPERATION_BYTES);
    assert!(bounded.is_char_boundary(bounded.len()));

    let valid = Uuid::new_v4();
    assert_eq!(
        parse_uuid_field(&json!({"agent_id": valid.to_string()}), "agent_id").unwrap(),
        valid
    );
    assert!(parse_uuid_field(&json!({}), "agent_id").is_err());
    assert!(parse_uuid_field(&json!({"agent_id": "bad"}), "agent_id").is_err());
    assert!(parse_uuid_field(&json!({"agent_id": Uuid::nil().to_string()}), "agent_id").is_err());

    assert!(parse_expires_at(&json!({"expires_at": "2031-03-04T15:00:00Z"})).is_ok());
    assert!(parse_expires_at(&json!({"expires_at": "2031-03-04 15:00:00"})).is_err());
    assert!(parse_expires_at(&json!({"expires_at": ""})).is_err());

    for bad_key in [
        "workspace_id",
        "organization_id",
        "grantor_id",
        "granted_by",
        "actor_id",
        "impersonate",
    ] {
        let mut obj = serde_json::Map::new();
        obj.insert("action".into(), json!("list"));
        obj.insert(bad_key.into(), json!(Uuid::new_v4()));
        assert!(check_allowed_keys(&Value::Object(obj), ALLOWED_REQUEST_KEYS).is_err());
    }

    assert!(!parity_operations().contains(&"platform"));
    assert!(!parity_operations().contains(&"tenant_platform"));
    assert!(!parity_operations().contains(&"tenant_transfer"));
}

#[sqlx::test]
async fn owner_grant_list_authorize_revoke_regrant_and_audit_lifecycle(db: PgPool) {
    let ops = parity_operations();
    assert!(
        !ops.is_empty(),
        "crate::parity::operations() must provide at least one operation"
    );
    let op1 = ops[0];
    let op2 = ops.get(1).copied();

    let org = make_org(
        &db,
        "Fictional Co",
        "direct",
        "starter",
        "active",
        Some("owner@fictional.invalid"),
    )
    .await;
    let ws = make_workspace(&db, Some(org), "Main Workspace").await;
    let (owner, owner_token) = make_member_with_token(
        &db,
        ws,
        "Owner One",
        "owner@fictional.invalid",
        "owner",
        true,
    )
    .await;
    let (agent, agent_token) = make_agent_with_token(&db, ws, "Codex", true).await;

    let base = serve(authed_router(db.clone())).await;
    let client = reqwest::Client::new();

    // Initially empty owner list and agent list.
    let (status, body) = post_mandates(
        &client,
        &base,
        Some(&owner_token),
        None,
        json!({"action": "list"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let list_body = body.unwrap();
    assert_eq!(list_body["workspace_id"], json!(ws));
    assert_eq!(list_body["organization_id"], json!(org));
    assert_eq!(list_body["organization_active"], json!(true));
    assert_eq!(list_body["items"], json!([]));
    assert_eq!(list_body["agents"].as_array().unwrap().len(), 1);
    assert_eq!(list_body["agents"][0]["id"], json!(agent.id));
    assert_eq!(list_body["agents"][0]["linked"], json!(false));
    assert!(
        list_body["available_operations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == op1)
    );

    let agent_before = list_for(&db, &agent).await.unwrap();
    assert_eq!(agent_before["operations"], json!([]));
    assert_eq!(agent_before["items"], json!([]));

    // Ungranted operation is denied and audited.
    assert!(authorize(&db, &agent, op1).await.is_err());

    // Grant op1 (and op2 when available).
    let grant_ops: Vec<&str> = match op2 {
        Some(second) => vec![op1, second, op1],
        None => vec![op1],
    };
    let expires = future_rfc3339(24);
    let (status, body) = post_mandates(
        &client,
        &base,
        Some(&owner_token),
        None,
        json!({
            "action": "grant",
            "agent_id": agent.id,
            "operations": grant_ops,
            "expires_at": expires,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let granted = body.unwrap();
    assert_eq!(granted["agent_id"], json!(agent.id));
    assert_eq!(granted["granted_by"], json!(owner.id));
    let expected_count = if op2.is_some() { 2 } else { 1 };
    assert_eq!(granted["items"].as_array().unwrap().len(), expected_count);

    // Owner list shows active mandate(s) with full structure.
    let (status, body) = post_mandates(
        &client,
        &base,
        Some(&owner_token),
        None,
        json!({"action": "list", "agent_id": agent.id}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let listed = body.unwrap();
    let items = listed["items"].as_array().unwrap();
    assert_eq!(items.len(), expected_count);
    assert!(items.iter().all(|i| {
        i["active"] == json!(true)
            && i["status"] == json!("active")
            && i["granted_by"] == json!(owner.id)
            && i["granted_by_email"] == json!("owner@fictional.invalid")
            && i["agent_id"] == json!(agent.id)
    }));

    // Agent list_for returns exact granted operations without owner email or secrets.
    let agent_list = list_for(&db, &agent).await.unwrap();
    let listed_ops = agent_list["operations"].as_array().unwrap();
    assert_eq!(listed_ops.len(), expected_count);
    assert!(listed_ops.iter().any(|v| v == op1));
    assert!(
        agent_list["items"][0].get("granted_by_email").is_none(),
        "list_for must not expose owner email"
    );

    // authorize returns original human grantor freshly loaded from DB.
    let grantor = authorize(&db, &agent, op1).await.unwrap();
    assert_eq!(grantor.id, owner.id);
    assert_eq!(grantor.workspace_id, ws);
    assert!(grantor.human);

    // Unknown or non-exact operation names fail closed.
    assert!(
        authorize(&db, &agent, "__nonexistent_mandate_op__")
            .await
            .is_err()
    );
    assert!(authorize(&db, &agent, &format!(" {op1} ")).await.is_err());
    assert!(authorize(&db, &agent, "platform").await.is_err());

    // Partial revoke of op1 keeps op2 active when two ops exist.
    let (status, body) = post_mandates(
        &client,
        &base,
        Some(&owner_token),
        None,
        json!({
            "action": "revoke",
            "agent_id": agent.id,
            "operations": [op1],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let rev = body.unwrap();
    assert_eq!(rev["revoked"], json!(1));
    assert_eq!(rev["operations"], json!([op1]));

    assert!(authorize(&db, &agent, op1).await.is_err());
    if let Some(second) = op2 {
        let g2 = authorize(&db, &agent, second).await.unwrap();
        assert_eq!(g2.id, owner.id);
        assert_eq!(
            list_for(&db, &agent).await.unwrap()["operations"],
            json!([second])
        );

        // Revoke without operations revokes remaining mandates for this agent.
        let (status, body) = post_mandates(
            &client,
            &base,
            Some(&owner_token),
            None,
            json!({"action": "revoke", "agent_id": agent.id}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.unwrap()["revoked"], json!(1));
        assert!(authorize(&db, &agent, second).await.is_err());
    }

    // Re-granting op1 creates a new active mandate and authorizes cleanly again.
    let (status, _) = post_mandates(
        &client,
        &base,
        Some(&owner_token),
        None,
        json!({
            "action": "grant",
            "agent_id": agent.id,
            "operations": [op1],
            "expires_at": future_rfc3339(48),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // Re-granting while active supersedes the active row cleanly.
    let (status, body) = post_mandates(
        &client,
        &base,
        Some(&owner_token),
        None,
        json!({
            "action": "grant",
            "agent_id": agent.id,
            "operations": [op1],
            "expires_at": future_rfc3339(72),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.unwrap()["superseded"], json!(1));
    assert_eq!(authorize(&db, &agent, op1).await.unwrap().id, owner.id);

    // Verify per-request audit trail contains grantor and agent and zero secrets.
    let audit_rows: Vec<AuditRow> = sqlx::query_as(
        "SELECT action, outcome, grantor_id, agent_id, operation, reason \
         FROM agent_mandate_audit WHERE workspace_id = $1 ORDER BY id",
    )
    .bind(ws)
    .fetch_all(&db)
    .await
    .unwrap();
    assert!(audit_rows.iter().any(|row| {
        row.action == "authorize"
            && row.outcome == "allowed"
            && row.grantor_id == Some(owner.id)
            && row.agent_id == agent.id
            && row.operation == op1
            && row.reason.is_none()
    }));
    assert!(audit_rows.iter().any(|row| {
        row.action == "authorize"
            && row.outcome == "denied"
            && row.grantor_id == Some(owner.id)
            && row.agent_id == agent.id
            && row.operation == op1
            && row.reason.as_deref() == Some("revoked")
    }));
    assert!(audit_rows.iter().any(|row| {
        row.action == "authorize"
            && row.outcome == "denied"
            && row.agent_id == agent.id
            && row.reason.as_deref() == Some("invalid_operation")
    }));

    let tenant_audit_dump: String = sqlx::query_scalar(
        "SELECT coalesce(string_agg(detail::text, ' '), '') \
         FROM tenant_audit WHERE workspace_id = $1",
    )
    .bind(ws)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(!tenant_audit_dump.contains(&owner_token));
    assert!(!tenant_audit_dump.contains(&agent_token));
    assert!(tenant_audit_dump.contains(&owner.id.to_string()));
    assert!(tenant_audit_dump.contains(&agent.id.to_string()));

    // Audit table is append-only (UPDATE and DELETE refused by trigger).
    assert!(
        sqlx::query("DELETE FROM agent_mandate_audit WHERE workspace_id = $1")
            .bind(ws)
            .execute(&db)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("UPDATE agent_mandate_audit SET outcome = 'allowed' WHERE workspace_id = $1")
            .bind(ws)
            .execute(&db)
            .await
            .is_err()
    );
}

#[sqlx::test]
async fn enforces_owner_only_blocks_agents_roles_and_platform_impersonation(db: PgPool) {
    let op1 = parity_operations()[0];

    let internal_org = make_org(
        &db,
        "Internal Platform",
        "agency",
        "internal",
        "active",
        Some("platform@internal.invalid"),
    )
    .await;
    let internal_ws = make_workspace(&db, Some(internal_org), "Platform HQ").await;
    let (_platform_owner, platform_token) = make_member_with_token(
        &db,
        internal_ws,
        "Platform Owner",
        "platform@internal.invalid",
        "owner",
        true,
    )
    .await;

    let tenant_org = make_org(
        &db,
        "Client Org",
        "direct",
        "starter",
        "active",
        Some("owner@client.invalid"),
    )
    .await;
    let tenant_ws = make_workspace(&db, Some(tenant_org), "Client Workspace").await;
    let (owner, owner_token) = make_member_with_token(
        &db,
        tenant_ws,
        "Client Owner",
        "owner@client.invalid",
        "owner",
        true,
    )
    .await;
    let (_secondary_owner, secondary_owner_token) = make_member_with_token(
        &db,
        tenant_ws,
        "Workspace Only Owner",
        "not-org-owner@client.invalid",
        "owner",
        true,
    )
    .await;
    let (_admin, admin_token) = make_member_with_token(
        &db,
        tenant_ws,
        "Admin",
        "admin@client.invalid",
        "admin",
        true,
    )
    .await;
    let (_operator, operator_token) = make_member_with_token(
        &db,
        tenant_ws,
        "Operator",
        "op@client.invalid",
        "operator",
        true,
    )
    .await;
    let (_approver, approver_token) = make_member_with_token(
        &db,
        tenant_ws,
        "Approver",
        "approver@client.invalid",
        "approver",
        true,
    )
    .await;
    let (_viewer, viewer_token) = make_member_with_token(
        &db,
        tenant_ws,
        "Viewer",
        "viewer@client.invalid",
        "viewer",
        true,
    )
    .await;
    let (agent, agent_token) = make_agent_with_token(&db, tenant_ws, "Client Bot", true).await;

    // Standalone workspace without an organization.
    let standalone_ws = make_workspace(&db, None, "Standalone").await;
    let (_standalone_owner, standalone_token) = make_member_with_token(
        &db,
        standalone_ws,
        "Standalone Owner",
        "solo@standalone.invalid",
        "owner",
        true,
    )
    .await;
    let (standalone_agent, _) = make_agent_with_token(&db, standalone_ws, "Solo Bot", true).await;

    // System actor and unbacked human actor (no workspace_members row) in tenant_ws.
    let (sys_actor, _) = make_agent_with_token(&db, tenant_ws, "Worker", false).await;
    sqlx::query("INSERT INTO system_actors(workspace_id, actor_id) VALUES ($1, $2)")
        .bind(tenant_ws)
        .bind(sys_actor.id)
        .execute(&db)
        .await
        .unwrap();

    let unbacked_token = format!("cmt_test_unbacked_{}", Uuid::new_v4().simple());
    sqlx::query(
        r#"INSERT INTO actors(
               workspace_id, name, key_hash, human, enabled,
               can_write, can_publish, send_mode, autonomy_mode
           )
           VALUES ($1, 'Unbacked Human', $2, true, true, true, false, 'deny', 'review')"#,
    )
    .bind(tenant_ws)
    .bind(token_hash(&unbacked_token))
    .execute(&db)
    .await
    .unwrap();

    let base = serve(authed_router(db.clone())).await;
    let client = reqwest::Client::new();

    // Unauthenticated rejected (401); agent rejected on /api/mandates by main::auth (403).
    let (status, _) = post_mandates(&client, &base, None, None, json!({"action": "list"})).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _) = post_mandates(
        &client,
        &base,
        Some(&agent_token),
        None,
        json!({
            "action": "grant",
            "agent_id": agent.id,
            "operations": [op1],
            "expires_at": future_rfc3339(12),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Direct router test bypassing main::auth still refuses non-human Extension<Actor>.
    let direct_base = serve(
        routes()
            .layer(Extension(agent.clone()))
            .with_state(db.clone()),
    )
    .await;
    let (status, _) = post_mandates(
        &client,
        &direct_base,
        None,
        None,
        json!({
            "action": "grant",
            "agent_id": agent.id,
            "operations": [op1],
            "expires_at": future_rfc3339(12),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Non-owner roles, unbacked human, and non-current-org-owner cannot list, grant, or revoke.
    for tok in [
        &secondary_owner_token,
        &admin_token,
        &operator_token,
        &approver_token,
        &viewer_token,
        &unbacked_token,
    ] {
        for payload in [
            json!({"action": "list"}),
            json!({
                "action": "grant",
                "agent_id": agent.id,
                "operations": [op1],
                "expires_at": future_rfc3339(12),
            }),
            json!({"action": "revoke", "agent_id": agent.id, "operations": [op1]}),
        ] {
            let (status, _) = post_mandates(&client, &base, Some(tok), None, payload).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }
    }

    // Standalone workspace without an organization fails closed.
    let (status, _) = post_mandates(
        &client,
        &base,
        Some(&standalone_token),
        None,
        json!({
            "action": "grant",
            "agent_id": standalone_agent.id,
            "operations": [op1],
            "expires_at": future_rfc3339(12),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Platform admin cannot impersonate or access another org's workspace or agent.
    let (status, _) = post_mandates(
        &client,
        &base,
        Some(&platform_token),
        Some(tenant_ws),
        json!({"action": "list"}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = post_mandates(
        &client,
        &base,
        Some(&platform_token),
        None,
        json!({
            "action": "grant",
            "agent_id": agent.id,
            "operations": [op1],
            "expires_at": future_rfc3339(12),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Impersonation keys, human targets, system targets, past expiry, unknown/platform ops fail.
    for bad_payload in [
        json!({"action": "list", "workspace_id": tenant_ws}),
        json!({
            "action": "grant",
            "agent_id": owner.id,
            "operations": [op1],
            "expires_at": future_rfc3339(12),
        }),
        json!({
            "action": "grant",
            "agent_id": sys_actor.id,
            "operations": [op1],
            "expires_at": future_rfc3339(12),
        }),
        json!({
            "action": "grant",
            "agent_id": agent.id,
            "operations": [op1],
            "expires_at": future_rfc3339(-1),
        }),
        json!({
            "action": "grant",
            "agent_id": agent.id,
            "operations": ["platform"],
            "expires_at": future_rfc3339(12),
        }),
        json!({
            "action": "grant",
            "agent_id": agent.id,
            "operations": [],
            "expires_at": future_rfc3339(12),
        }),
        json!({
            "action": "revoke",
            "agent_id": agent.id,
            "operations": [],
        }),
        json!({
            "action": "grant",
            "agent_id": agent.id,
            "operations": ["__unknown_op__"],
            "expires_at": future_rfc3339(12),
        }),
    ] {
        let (status, _) =
            post_mandates(&client, &base, Some(&owner_token), None, bad_payload).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    // Human cannot call authorize or list_for.
    assert!(authorize(&db, &owner, op1).await.is_err());
    assert!(list_for(&db, &owner).await.is_err());
}

#[sqlx::test]
async fn linked_agency_agent_in_selected_workspace_supported_and_revocation_enforced(db: PgPool) {
    let op1 = parity_operations()[0];

    let org = make_org(
        &db,
        "Northstar Agency",
        "agency",
        "agency",
        "active",
        Some("owner@agency.invalid"),
    )
    .await;
    let hq = make_workspace(&db, Some(org), "Agency HQ").await;
    let alpha = make_workspace(&db, Some(org), "Client Alpha").await;

    let (owner_hq, owner_hq_token) = make_member_with_token(
        &db,
        hq,
        "Agency Owner",
        "owner@agency.invalid",
        "owner",
        true,
    )
    .await;
    let (owner_alpha, _) = make_member_with_token(
        &db,
        alpha,
        "Agency Owner",
        "owner@agency.invalid",
        "owner",
        true,
    )
    .await;
    let (codex_hq, _) = make_agent_with_token(&db, hq, "Codex", true).await;

    // Link Codex from HQ into Client Alpha.
    let linked = crate::agency_agents::manage(
        &db,
        &owner_hq,
        "agent_link",
        &json!({"agent_id": codex_hq.id, "workspace_id": alpha}),
    )
    .await
    .unwrap();
    let target_alpha_id: Uuid = linked["target_id"].as_str().unwrap().parse().unwrap();

    let base = serve(authed_router(db.clone())).await;
    let client = reqwest::Client::new();

    // Passing HQ source agent_id while Client Alpha is selected fails (wrong workspace).
    let (status, _) = post_mandates(
        &client,
        &base,
        Some(&owner_hq_token),
        Some(alpha),
        json!({
            "action": "grant",
            "agent_id": codex_hq.id,
            "operations": [op1],
            "expires_at": future_rfc3339(24),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Granting to the linked target agent within Client Alpha succeeds.
    let (status, body) = post_mandates(
        &client,
        &base,
        Some(&owner_hq_token),
        Some(alpha),
        json!({
            "action": "grant",
            "agent_id": target_alpha_id,
            "operations": [op1],
            "expires_at": future_rfc3339(24),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let grant_body = body.unwrap();
    assert_eq!(grant_body["workspace_id"], json!(alpha));
    assert_eq!(grant_body["agent_id"], json!(target_alpha_id));
    assert_eq!(grant_body["agent_linked"], json!(true));
    assert_eq!(grant_body["granted_by"], json!(owner_alpha.id));

    // Owner list in Client Alpha marks the linked target actor clearly.
    let (status, body) = post_mandates(
        &client,
        &base,
        Some(&owner_hq_token),
        Some(alpha),
        json!({"action": "list"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let listed = body.unwrap();
    assert_eq!(listed["agents"][0]["id"], json!(target_alpha_id));
    assert_eq!(listed["agents"][0]["linked"], json!(true));
    assert_eq!(listed["agents"][0]["link_active"], json!(true));
    assert_eq!(listed["items"][0]["agent_linked"], json!(true));
    assert_eq!(listed["items"][0]["active"], json!(true));

    // Resolved linked actor authorizes cleanly in Client Alpha; HQ agent does not inherit it.
    let resolved_alpha = crate::agency_agents::resolve(&db, &codex_hq, alpha)
        .await
        .unwrap();
    assert_eq!(resolved_alpha.id, target_alpha_id);
    assert_eq!(
        list_for(&db, &resolved_alpha).await.unwrap()["operations"],
        json!([op1])
    );
    let grantor = authorize(&db, &resolved_alpha, op1).await.unwrap();
    assert_eq!(grantor.id, owner_alpha.id);
    assert_eq!(grantor.workspace_id, alpha);
    assert!(authorize(&db, &codex_hq, op1).await.is_err());

    // Disabling source agent in HQ immediately blocks authorization on the linked target.
    sqlx::query("UPDATE actors SET enabled = false WHERE workspace_id = $1 AND id = $2")
        .bind(hq)
        .bind(codex_hq.id)
        .execute(&db)
        .await
        .unwrap();
    assert!(authorize(&db, &resolved_alpha, op1).await.is_err());
    assert!(list_for(&db, &resolved_alpha).await.is_err());

    // Re-enable source agent, then unlink: even manual SQL re-enable of target fails closed.
    sqlx::query("UPDATE actors SET enabled = true WHERE workspace_id = $1 AND id = $2")
        .bind(hq)
        .bind(codex_hq.id)
        .execute(&db)
        .await
        .unwrap();
    assert!(authorize(&db, &resolved_alpha, op1).await.is_ok());

    crate::agency_agents::manage(
        &db,
        &owner_hq,
        "agent_unlink",
        &json!({"agent_id": codex_hq.id, "workspace_id": alpha}),
    )
    .await
    .unwrap();
    sqlx::query("UPDATE actors SET enabled = true WHERE workspace_id = $1 AND id = $2")
        .bind(alpha)
        .bind(target_alpha_id)
        .execute(&db)
        .await
        .unwrap();
    assert!(authorize(&db, &resolved_alpha, op1).await.is_err());
    assert!(list_for(&db, &resolved_alpha).await.is_err());

    // New grants to the revoked linked target actor are also rejected.
    let (status, _) = post_mandates(
        &client,
        &base,
        Some(&owner_hq_token),
        Some(alpha),
        json!({
            "action": "grant",
            "agent_id": target_alpha_id,
            "operations": [op1],
            "expires_at": future_rfc3339(24),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[sqlx::test]
async fn authorize_rechecks_expiry_org_activity_grantor_role_and_tenant_changes(db: PgPool) {
    let op1 = parity_operations()[0];

    let org = make_org(
        &db,
        "Trial Org",
        "direct",
        "trial",
        "trialing",
        Some("owner@trial.invalid"),
    )
    .await;
    let other_org = make_org(
        &db,
        "Other Org",
        "direct",
        "starter",
        "active",
        Some("owner@trial.invalid"),
    )
    .await;
    let ws = make_workspace(&db, Some(org), "Trial Workspace").await;
    let (owner, owner_token) =
        make_member_with_token(&db, ws, "Trial Owner", "owner@trial.invalid", "owner", true).await;
    let (agent, _) = make_agent_with_token(&db, ws, "Trial Bot", true).await;

    let base = serve(authed_router(db.clone())).await;
    let client = reqwest::Client::new();

    // Grant active mandate.
    let (status, body) = post_mandates(
        &client,
        &base,
        Some(&owner_token),
        None,
        json!({
            "action": "grant",
            "agent_id": agent.id,
            "operations": [op1],
            "expires_at": future_rfc3339(24),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let mandate_id: Uuid = body.unwrap()["items"][0]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(authorize(&db, &agent, op1).await.unwrap().id, owner.id);

    // 1. Mandate expiry fails closed.
    sqlx::query("UPDATE agent_mandates SET expires_at = now() - interval '1 minute' WHERE id = $1")
        .bind(mandate_id)
        .execute(&db)
        .await
        .unwrap();
    assert!(authorize(&db, &agent, op1).await.is_err());
    assert_eq!(
        list_for(&db, &agent).await.unwrap()["operations"],
        json!([])
    );
    let (status, body) = post_mandates(
        &client,
        &base,
        Some(&owner_token),
        None,
        json!({"action": "list"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.unwrap()["items"][0]["status"], json!("expired"));

    // Issue fresh active mandate.
    let (status, _) = post_mandates(
        &client,
        &base,
        Some(&owner_token),
        None,
        json!({
            "action": "grant",
            "agent_id": agent.id,
            "operations": [op1],
            "expires_at": future_rfc3339(24),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(authorize(&db, &agent, op1).await.is_ok());

    // 2. Expired trial blocks grant & authorize, clears list_for, keeps owner list/revoke.
    sqlx::query("UPDATE organizations SET trial_ends_at = now() - interval '1 hour' WHERE id = $1")
        .bind(org)
        .execute(&db)
        .await
        .unwrap();
    assert!(authorize(&db, &agent, op1).await.is_err());
    assert_eq!(
        list_for(&db, &agent).await.unwrap()["operations"],
        json!([])
    );
    let (status, _) = post_mandates(
        &client,
        &base,
        Some(&owner_token),
        None,
        json!({
            "action": "grant",
            "agent_id": agent.id,
            "operations": [op1],
            "expires_at": future_rfc3339(48),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, body) = post_mandates(
        &client,
        &base,
        Some(&owner_token),
        None,
        json!({"action": "list"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let inactive_list = body.unwrap();
    assert_eq!(inactive_list["organization_active"], json!(false));
    assert_eq!(inactive_list["items"][0]["status"], json!("inactive_org"));

    // Owner can still revoke existing mandates while subscription is inactive.
    let (status, body) = post_mandates(
        &client,
        &base,
        Some(&owner_token),
        None,
        json!({"action": "revoke", "agent_id": agent.id, "operations": [op1]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.unwrap()["revoked"], json!(1));

    // Reactivate org subscription and issue a fresh active mandate for remaining re-checks.
    sqlx::query("UPDATE organizations SET status = 'active' WHERE id = $1")
        .bind(org)
        .execute(&db)
        .await
        .unwrap();
    let (status, _) = post_mandates(
        &client,
        &base,
        Some(&owner_token),
        None,
        json!({
            "action": "grant",
            "agent_id": agent.id,
            "operations": [op1],
            "expires_at": future_rfc3339(24),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(authorize(&db, &agent, op1).await.is_ok());

    // 3. Grantor demoted from owner -> admin fails closed.
    sqlx::query(
        "UPDATE workspace_members SET role = 'admin' WHERE workspace_id = $1 AND actor_id = $2",
    )
    .bind(ws)
    .bind(owner.id)
    .execute(&db)
    .await
    .unwrap();
    assert!(authorize(&db, &agent, op1).await.is_err());
    assert_eq!(
        list_for(&db, &agent).await.unwrap()["operations"],
        json!([])
    );
    sqlx::query(
        "UPDATE workspace_members SET role = 'owner' WHERE workspace_id = $1 AND actor_id = $2",
    )
    .bind(ws)
    .bind(owner.id)
    .execute(&db)
    .await
    .unwrap();
    assert!(authorize(&db, &agent, op1).await.is_ok());

    // 4. Org owner_email changed fails closed.
    sqlx::query("UPDATE organizations SET owner_email = 'new-owner@trial.invalid' WHERE id = $1")
        .bind(org)
        .execute(&db)
        .await
        .unwrap();
    assert!(authorize(&db, &agent, op1).await.is_err());
    sqlx::query("UPDATE organizations SET owner_email = 'owner@trial.invalid' WHERE id = $1")
        .bind(org)
        .execute(&db)
        .await
        .unwrap();
    assert!(authorize(&db, &agent, op1).await.is_ok());

    // 5. Disabling original grantor fails closed.
    sqlx::query("UPDATE actors SET enabled = false WHERE workspace_id = $1 AND id = $2")
        .bind(ws)
        .bind(owner.id)
        .execute(&db)
        .await
        .unwrap();
    assert!(authorize(&db, &agent, op1).await.is_err());
    sqlx::query("UPDATE actors SET enabled = true WHERE workspace_id = $1 AND id = $2")
        .bind(ws)
        .bind(owner.id)
        .execute(&db)
        .await
        .unwrap();
    assert!(authorize(&db, &agent, op1).await.is_ok());

    // 6. Disabling agent fails closed.
    sqlx::query("UPDATE actors SET enabled = false WHERE workspace_id = $1 AND id = $2")
        .bind(ws)
        .bind(agent.id)
        .execute(&db)
        .await
        .unwrap();
    assert!(authorize(&db, &agent, op1).await.is_err());
    assert!(list_for(&db, &agent).await.is_err());
    sqlx::query("UPDATE actors SET enabled = true WHERE workspace_id = $1 AND id = $2")
        .bind(ws)
        .bind(agent.id)
        .execute(&db)
        .await
        .unwrap();
    assert!(authorize(&db, &agent, op1).await.is_ok());

    // 7. Workspace transferred to a different organization invalidates prior org mandates.
    sqlx::query("UPDATE workspaces SET organization_id = $1 WHERE id = $2")
        .bind(other_org)
        .bind(ws)
        .execute(&db)
        .await
        .unwrap();
    assert!(authorize(&db, &agent, op1).await.is_err());
    assert_eq!(
        list_for(&db, &agent).await.unwrap()["operations"],
        json!([])
    );
}

#[sqlx::test]
async fn tenant_rls_role_cannot_read_or_modify_mandates_or_audit(db: PgPool) {
    let org = make_org(
        &db,
        "RLS Org",
        "direct",
        "starter",
        "active",
        Some("owner@rls.invalid"),
    )
    .await;
    let ws = make_workspace(&db, Some(org), "RLS Workspace").await;

    let forced: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_class WHERE relforcerowsecurity")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(forced, 0);

    for sql in [
        "SELECT count(*) FROM agent_mandates",
        "SELECT count(*) FROM agent_mandate_audit",
        "DELETE FROM agent_mandates",
        "DELETE FROM agent_mandate_audit",
    ] {
        let mut tx = db.begin().await.unwrap();
        crate::tenant_scope::enter(&mut tx, ws).await.unwrap();
        let err = sqlx::query(sql).execute(&mut *tx).await.unwrap_err();
        let db_err = err.as_database_error().expect("expected postgres error");
        assert_eq!(db_err.code().as_deref(), Some("42501"));
        tx.rollback().await.unwrap();
    }
}
