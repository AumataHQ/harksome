use super::*;
use crate::Actor;
use crate::crm::WorkerHealth;
use std::collections::HashSet;

async fn fetch_actor(db: &PgPool, id: Uuid) -> Actor {
    sqlx::query_as::<_, Actor>(
        "SELECT id, workspace_id, name, human, can_write, can_publish, send_mode, autonomy_mode \
         FROM actors WHERE id = $1",
    )
    .bind(id)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn enroll_owner(db: &PgPool, email: &str, name: &str, kind: &str) -> Actor {
    let mut tx = db.begin().await.unwrap();
    let (_, actor_id) = crate::tenants::provision(&mut tx, email, name, kind)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    fetch_actor(db, actor_id).await
}

async fn insert_agent(
    db: &PgPool,
    workspace_id: Uuid,
    name: &str,
    can_write: bool,
    can_publish: bool,
    send_mode: &str,
    autonomy_mode: &str,
) -> Actor {
    let hash = Sha256::digest(Uuid::new_v4().as_bytes()).to_vec();
    sqlx::query_as::<_, Actor>(
        "INSERT INTO actors(workspace_id, name, key_hash, human, enabled, can_write, can_publish, send_mode, autonomy_mode) \
         VALUES($1, $2, $3, false, true, $4, $5, $6, $7) \
         RETURNING id, workspace_id, name, human, can_write, can_publish, send_mode, autonomy_mode",
    )
    .bind(workspace_id)
    .bind(name)
    .bind(hash)
    .bind(can_write)
    .bind(can_publish)
    .bind(send_mode)
    .bind(autonomy_mode)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn run_mandated(
    db: &PgPool,
    agent: &Actor,
    owner: &Actor,
    op: &str,
    v: Value,
    worker: &WorkerHealth,
) -> Result<Value> {
    let (spec, v) = prepare_call(agent, op, v)?;
    run_authorized(db, agent, owner, spec, v, worker).await
}

#[test]
fn catalog_and_tools_are_unique_strict_and_cover_all_owner_commands() {
    let ops = operations();
    let tool_list = tools();
    assert_eq!(ops.len(), tool_list.len());

    let unique: HashSet<&str> = ops.iter().copied().collect();
    assert_eq!(unique.len(), ops.len(), "duplicate operation names");

    for (op, tool) in ops.iter().zip(tool_list.iter()) {
        assert_eq!(tool.name.as_ref(), *op);
        let schema = &tool.input_schema;
        assert_eq!(schema.get("type"), Some(&json!("object")));
        assert_eq!(schema.get("additionalProperties"), Some(&json!(false)));
        let props = schema["properties"].as_object().unwrap();
        assert!(
            !props.contains_key("workspace_id"),
            "{op} must not declare workspace_id (reserved for MCP call scoping)"
        );

        let spec = find_spec(op).unwrap();
        let required: Vec<&str> = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(
            required.contains(&"request_id"),
            spec.kind.is_mutation(),
            "{op} request_id requirement mismatch"
        );
    }

    for cmd in crate::unipile::OWNER_COMMANDS {
        let expected = format!("owner_{cmd}");
        assert!(
            unique.contains(expected.as_str()),
            "missing parity operation for OWNER_COMMAND {cmd}"
        );
    }

    for excluded in [
        "tenant_agent_create",
        "tenant_accept_transfer",
        "agent_create",
        "accept_transfer",
        "mandate_create",
        "mandate_save",
        "mandate_revoke",
    ] {
        assert!(
            !unique.contains(excluded),
            "human-only root operation {excluded} must not be exposed"
        );
    }

    for link_op in ["tenant_agent_link", "tenant_agent_unlink"] {
        let tool = tool_list.iter().find(|t| t.name == link_op).unwrap();
        assert!(
            tool.input_schema["properties"]
                .as_object()
                .unwrap()
                .contains_key("target_workspace_id")
        );
        assert!(unknown_argument(
            &json!({"request_id": "k", "agent_id": Uuid::new_v4(), "workspace_id": Uuid::new_v4()}),
            &tool.input_schema
        ));
        assert!(!unknown_argument(
            &json!({"request_id": "k", "agent_id": Uuid::new_v4(), "target_workspace_id": Uuid::new_v4()}),
            &tool.input_schema
        ));
    }

    let plan_tool = tool_list
        .iter()
        .find(|t| t.name == "owner_plan_save")
        .unwrap();
    assert!(
        !plan_tool.input_schema["properties"]
            .as_object()
            .unwrap()
            .contains_key("grant_id")
    );
    assert!(unknown_argument(
        &json!({
            "request_id": "k",
            "touches": [{
                "channel": "email",
                "sender_id": Uuid::new_v4(),
                "body": "Hi",
                "due_at": "2031-01-01T10:00:00Z",
                "recipient": "spoof@example.invalid"
            }]
        }),
        &plan_tool.input_schema
    ));

    for connect_op in [
        "owner_unipile_connect_start",
        "owner_unipile_reconnect_start",
    ] {
        let tool = tool_list.iter().find(|t| t.name == connect_op).unwrap();
        for forbidden in ["notify_url", "success_redirect_url", "failure_redirect_url"] {
            assert!(unknown_argument(
                &json!({"request_id": "k", "sender_id": Uuid::new_v4(), forbidden: "https://evil.invalid"}),
                &tool.input_schema
            ));
        }
    }
}

#[sqlx::test]
async fn run_fails_closed_without_mandate_and_rejects_spoofed_actors(db: PgPool) {
    let worker = WorkerHealth::new();
    let owner = enroll_owner(&db, "owner@example.invalid", "Agency", "agency").await;
    let other_owner = enroll_owner(&db, "other@example.invalid", "Other", "direct").await;
    let alpha = insert_agent(
        &db,
        owner.workspace_id,
        "Alpha",
        true,
        false,
        "review",
        "review",
    )
    .await;
    let beta = insert_agent(
        &db,
        owner.workspace_id,
        "Beta",
        true,
        false,
        "review",
        "review",
    )
    .await;

    // Without a mandate, crate::mandates::authorize denies access.
    assert!(
        run(&db, &alpha, "console_snapshot", json!({}), &worker)
            .await
            .is_err()
    );
    // Humans cannot invoke MCP parity directly.
    assert!(
        run(&db, &owner, "console_snapshot", json!({}), &worker)
            .await
            .is_err()
    );
    // Excluded human-only root operations fail closed and never mint credentials.
    assert!(
        run(
            &db,
            &alpha,
            "tenant_agent_create",
            json!({"request_id": "r1", "name": "Sockpuppet"}),
            &worker,
        )
        .await
        .is_err()
    );
    assert!(
        run(
            &db,
            &alpha,
            "tenant_accept_transfer",
            json!({"request_id": "r2", "id": Uuid::new_v4()}),
            &worker,
        )
        .await
        .is_err()
    );
    let actor_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM actors WHERE workspace_id = $1 AND NOT human")
            .bind(owner.workspace_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(actor_count, 2);

    // Defense-in-depth: never accept non-human, self-promoted, or cross-workspace owner actors.
    assert!(
        run_mandated(&db, &alpha, &beta, "console_snapshot", json!({}), &worker)
            .await
            .is_err()
    );
    let mut promoted = alpha.clone();
    promoted.human = true;
    assert!(
        run_mandated(
            &db,
            &alpha,
            &promoted,
            "console_snapshot",
            json!({}),
            &worker
        )
        .await
        .is_err()
    );
    let mut spoofed_beta = beta.clone();
    spoofed_beta.human = true;
    assert!(
        run_mandated(
            &db,
            &alpha,
            &spoofed_beta,
            "console_snapshot",
            json!({}),
            &worker,
        )
        .await
        .is_err()
    );
    assert!(
        run_mandated(
            &db,
            &alpha,
            &other_owner,
            "console_snapshot",
            json!({}),
            &worker,
        )
        .await
        .is_err()
    );

    // Disabled agent is refused even with a valid owner.
    sqlx::query("UPDATE actors SET enabled = false WHERE id = $1")
        .bind(alpha.id)
        .execute(&db)
        .await
        .unwrap();
    assert!(
        run_mandated(&db, &alpha, &owner, "console_snapshot", json!({}), &worker)
            .await
            .is_err()
    );
}

#[sqlx::test]
async fn tenant_ops_brand_team_sender_draft_billing_and_agency_links(db: PgPool) {
    let worker = WorkerHealth::new();
    let owner = enroll_owner(&db, "agency@example.invalid", "Acme Agency", "agency").await;
    let alpha = insert_agent(
        &db,
        owner.workspace_id,
        "Alpha",
        true,
        false,
        "review",
        "review",
    )
    .await;
    let beta = insert_agent(
        &db,
        owner.workspace_id,
        "Beta",
        true,
        false,
        "review",
        "review",
    )
    .await;

    // Context & inbox reporting
    let ctx = run_mandated(&db, &alpha, &owner, "tenant_context", json!({}), &worker)
        .await
        .unwrap();
    assert_eq!(ctx["organization"]["owner"], true);
    assert_eq!(ctx["billing"]["mode"], "unconfigured");

    let inbox = run_mandated(&db, &alpha, &owner, "tenant_inbox", json!({}), &worker)
        .await
        .unwrap();
    assert!(inbox["items"].is_array());

    // Brand mutation + request_id idempotent replay & intent mismatch
    let brand_req = json!({
        "request_id": "brand-1",
        "display_name": "Acme Brand",
        "color": "#1a2b3c"
    });
    let b1 = run_mandated(
        &db,
        &alpha,
        &owner,
        "tenant_brand",
        brand_req.clone(),
        &worker,
    )
    .await
    .unwrap();
    let b2 = run_mandated(&db, &alpha, &owner, "tenant_brand", brand_req, &worker)
        .await
        .unwrap();
    assert_eq!(b1, b2);
    assert_eq!(b1["brand"]["display_name"], "Acme Brand");
    assert!(
        run_mandated(
            &db,
            &alpha,
            &owner,
            "tenant_brand",
            json!({"request_id": "brand-1", "display_name": "Different", "color": "#1a2b3c"}),
            &worker,
        )
        .await
        .is_err()
    );

    // Team invite/revoke: rejects owner escalation, allows non-owner roles without contacting Resend
    assert!(
        run_mandated(
            &db,
            &alpha,
            &owner,
            "tenant_invite",
            json!({"request_id": "inv-owner", "email": "escalate@example.invalid", "role": "owner"}),
            &worker,
        )
        .await
        .is_err()
    );
    let invited = run_mandated(
        &db,
        &alpha,
        &owner,
        "tenant_invite",
        json!({"request_id": "inv-1", "email": "teammate@example.invalid", "role": "operator"}),
        &worker,
    )
    .await
    .unwrap();
    assert_eq!(invited["role"], "operator");
    let revoked = run_mandated(
        &db,
        &alpha,
        &owner,
        "tenant_revoke",
        json!({"request_id": "rev-1", "email": "teammate@example.invalid"}),
        &worker,
    )
    .await
    .unwrap();
    assert_eq!(revoked["enabled"], false);

    // Resend sender setup stays local draft when unconfigured (no provider calls)
    let st = run_mandated(
        &db,
        &alpha,
        &owner,
        "tenant_sender_status",
        json!({}),
        &worker,
    )
    .await
    .unwrap();
    assert_eq!(st["configured"], false);
    let draft = run_mandated(
        &db,
        &alpha,
        &owner,
        "tenant_sender_save_domain",
        json!({"request_id": "dom-1", "from_address": "news@client.example"}),
        &worker,
    )
    .await
    .unwrap();
    assert_eq!(draft["status"], "draft");
    assert_eq!(draft["domain"], "client.example");

    // Billing stays strictly test-only and fails closed when Stripe test config is unset
    assert!(
        run_mandated(
            &db,
            &alpha,
            &owner,
            "tenant_checkout",
            json!({"request_id": "bill-1", "plan": "starter"}),
            &worker,
        )
        .await
        .is_err()
    );
    assert!(
        run_mandated(
            &db,
            &alpha,
            &owner,
            "tenant_portal",
            json!({"request_id": "bill-2"}),
            &worker,
        )
        .await
        .is_err()
    );

    // Workspace creation with idempotent replay and cross-agent request_id isolation
    let ws1 = run_mandated(
        &db,
        &alpha,
        &owner,
        "tenant_create_workspace",
        json!({"request_id": "ws-create-1", "name": "Client One"}),
        &worker,
    )
    .await
    .unwrap();
    let ws1_replay = run_mandated(
        &db,
        &alpha,
        &owner,
        "tenant_create_workspace",
        json!({"request_id": "ws-create-1", "name": "Client One"}),
        &worker,
    )
    .await
    .unwrap();
    assert_eq!(ws1["id"], ws1_replay["id"]);
    assert!(
        run_mandated(
            &db,
            &alpha,
            &owner,
            "tenant_create_workspace",
            json!({"request_id": "ws-create-1", "name": "Different Client"}),
            &worker,
        )
        .await
        .is_err()
    );
    // Distinct agent reusing the same raw request_id string does not collide with alpha.
    let ws2 = run_mandated(
        &db,
        &beta,
        &owner,
        "tenant_create_workspace",
        json!({"request_id": "ws-create-1", "name": "Client Two"}),
        &worker,
    )
    .await
    .unwrap();
    assert_ne!(ws1["id"], ws2["id"]);
    let target_ws: Uuid = serde_json::from_value(ws1["id"].clone()).unwrap();

    // Agency agent links use target_workspace_id distinct from workspace_id and block self-linking
    assert!(
        run_mandated(
            &db,
            &alpha,
            &owner,
            "tenant_agent_link",
            json!({"request_id": "link-self", "agent_id": alpha.id, "target_workspace_id": target_ws}),
            &worker,
        )
        .await
        .is_err()
    );
    assert!(
        run_mandated(
            &db,
            &alpha,
            &owner,
            "tenant_agent_link",
            json!({"request_id": "link-same-ws", "agent_id": beta.id, "target_workspace_id": owner.workspace_id}),
            &worker,
        )
        .await
        .is_err()
    );
    let linked = run_mandated(
        &db,
        &alpha,
        &owner,
        "tenant_agent_link",
        json!({"request_id": "link-beta", "agent_id": beta.id, "target_workspace_id": target_ws}),
        &worker,
    )
    .await
    .unwrap();
    assert_eq!(linked["agent_id"], json!(beta.id));
    assert_eq!(linked["workspace_id"], json!(target_ws));
    let linked_replay = run_mandated(
        &db,
        &alpha,
        &owner,
        "tenant_agent_link",
        json!({"request_id": "link-beta", "agent_id": beta.id, "target_workspace_id": target_ws}),
        &worker,
    )
    .await
    .unwrap();
    assert_eq!(linked, linked_replay);

    let links = run_mandated(
        &db,
        &alpha,
        &owner,
        "tenant_agent_links",
        json!({}),
        &worker,
    )
    .await
    .unwrap();
    assert_eq!(links["items"].as_array().unwrap().len(), 1);

    let unlinked = run_mandated(
        &db,
        &alpha,
        &owner,
        "tenant_agent_unlink",
        json!({"request_id": "unlink-beta", "agent_id": beta.id, "target_workspace_id": target_ws}),
        &worker,
    )
    .await
    .unwrap();
    assert_eq!(unlinked["revoked"], true);

    // Trust changes stay with the human owner.
    let client_owner_id: Uuid = sqlx::query_scalar(
        "SELECT actor_id FROM workspace_members WHERE workspace_id = $1 AND role = 'owner'",
    )
    .bind(target_ws)
    .fetch_one(&db)
    .await
    .unwrap();
    let client_owner = fetch_actor(&db, client_owner_id).await;
    let client_agent =
        insert_agent(&db, target_ws, "ClientBot", true, false, "review", "review").await;
    run_mandated(
        &db,
        &client_agent,
        &client_owner,
        "tenant_invite",
        json!({"request_id": "c-inv", "email": "client-admin@example.invalid", "role": "admin"}),
        &worker,
    )
    .await
    .unwrap_err();
    assert!(find_spec("tenant_transfer").is_none());
    assert!(find_spec("tenant_platform").is_none());
    let transfers = run_mandated(
        &db,
        &client_agent,
        &client_owner,
        "tenant_transfers",
        json!({}),
        &worker,
    )
    .await
    .unwrap();
    assert!(transfers["items"].is_array());
}

#[sqlx::test]
async fn console_and_owner_crm_parity_with_request_id_and_unipile_reads(db: PgPool) {
    let worker = WorkerHealth::new();
    let owner = enroll_owner(&db, "ops@example.invalid", "Ops Org", "direct").await;
    let alpha = insert_agent(
        &db,
        owner.workspace_id,
        "Alpha",
        true,
        false,
        "review",
        "review",
    )
    .await;
    let beta = insert_agent(
        &db,
        owner.workspace_id,
        "Beta",
        true,
        false,
        "review",
        "review",
    )
    .await;

    let contact = crate::crm::run(
        &db,
        &alpha,
        "contact_create",
        json!({"request_id": "c1", "name": "Priya", "email": "priya@example.invalid"}),
        None,
    )
    .await
    .unwrap();
    let contact_id: Uuid = serde_json::from_value(contact["id"].clone()).unwrap();

    // Only a human may lift an explicit suppression. A mandate may correct the address.
    let suppressed = crate::crm::run(
        &db,
        &alpha,
        "contact_update",
        json!({"request_id": "c2", "id": contact_id, "version": 1, "suppressed": true}),
        None,
    )
    .await
    .unwrap();
    assert_eq!(suppressed["suppressed"], true);
    let unsuppressed = run_mandated(
        &db,
        &alpha,
        &owner,
        "owner_contact_update",
        json!({"request_id": "oc1", "id": contact_id, "version": 2, "suppressed": false}),
        &worker,
    )
    .await;
    assert!(unsuppressed.is_err());
    crate::crm::run(
        &db,
        &owner,
        "contact_update",
        json!({"id":contact_id,"version":2,"suppressed":false}),
        Some("manual-review"),
    )
    .await
    .unwrap();
    let updated_email = run_mandated(
        &db,
        &alpha,
        &owner,
        "owner_contact_update",
        json!({"request_id": "oc2", "id": contact_id, "version": 3, "email": "priya.new@example.invalid"}),
        &worker,
    )
    .await
    .unwrap();
    assert_eq!(updated_email["email"], "priya.new@example.invalid");

    // Non-email channel address, verified newsletter opt-in, simulated inbound reply, assigned goal
    let addr = run_mandated(
        &db,
        &alpha,
        &owner,
        "owner_contact_address_set",
        json!({
            "request_id": "addr-1",
            "contact_id": contact_id,
            "version": 4,
            "channel": "linkedin",
            "address": "ACoAAABBBCCC111"
        }),
        &worker,
    )
    .await
    .unwrap();
    assert_eq!(addr["channel"], "linkedin");

    let sub = run_mandated(
        &db,
        &alpha,
        &owner,
        "owner_subscription_set",
        json!({
            "request_id": "sub-1",
            "contact_id": contact_id,
            "topic": "product",
            "subscribed": true,
            "evidence": "Signup form 2026-12-29"
        }),
        &worker,
    )
    .await
    .unwrap();
    assert_eq!(sub["subscribed"], true);

    run_mandated(
        &db,
        &alpha,
        &owner,
        "owner_inbound_record",
        json!({"request_id": "inb-1", "contact_id": contact_id, "body": "Interested"}),
        &worker,
    )
    .await
    .unwrap();

    let goal = run_mandated(
        &db,
        &alpha,
        &owner,
        "owner_goal_save",
        json!({"request_id": "g-1", "actor_id": beta.id, "title": "Follow up with Priya"}),
        &worker,
    )
    .await
    .unwrap();
    assert_eq!(goal["actor_id"], json!(beta.id));

    // Sender creation (simulation ok, replay ok, live enabled refused while live outreach is off)
    let sender_req = json!({
        "request_id": "snd-1",
        "name": "Sim Email",
        "channel": "email",
        "address": "outreach@example.invalid",
        "provider": "simulation",
        "enabled": true
    });
    let s1 = run_mandated(
        &db,
        &alpha,
        &owner,
        "owner_sender_save",
        sender_req.clone(),
        &worker,
    )
    .await
    .unwrap();
    let s2 = run_mandated(
        &db,
        &alpha,
        &owner,
        "owner_sender_save",
        sender_req,
        &worker,
    )
    .await
    .unwrap();
    assert_eq!(s1["id"], s2["id"]);
    assert!(
        run_mandated(
            &db,
            &alpha,
            &owner,
            "owner_sender_save",
            json!({
                "request_id": "snd-live-blocked",
                "name": "Live Blocked",
                "channel": "email",
                "address": "live@example.invalid",
                "provider": "unipile",
                "credential_ref": "env:UNIPILE_TEST",
                "enabled": true
            }),
            &worker,
        )
        .await
        .is_err()
    );

    // Unipile read commands and console reporting
    let accounts = run_mandated(
        &db,
        &alpha,
        &owner,
        "owner_unipile_account_list",
        json!({"limit": 25}),
        &worker,
    )
    .await
    .unwrap();
    assert_eq!(accounts["external_delivery"], false);

    let deliveries = run_mandated(
        &db,
        &alpha,
        &owner,
        "owner_unipile_delivery_list",
        json!({"limit": 25}),
        &worker,
    )
    .await
    .unwrap();
    assert!(deliveries["deliveries"].is_array());

    let snap = run_mandated(&db, &alpha, &owner, "console_snapshot", json!({}), &worker)
        .await
        .unwrap();
    assert_eq!(snap["contacts"].as_array().unwrap().len(), 1);
    assert!(snap["tenant"].is_object());

    let overview = run_mandated(&db, &alpha, &owner, "console_overview", json!({}), &worker)
        .await
        .unwrap();
    assert_eq!(overview["contacts"].as_array().unwrap().len(), 1);

    let detail = run_mandated(
        &db,
        &alpha,
        &owner,
        "console_contact_detail",
        json!({"id": contact_id}),
        &worker,
    )
    .await
    .unwrap();
    assert_eq!(detail["contact"]["id"], json!(contact_id));
}

#[sqlx::test]
async fn prevents_self_approval_self_grant_and_delegation_escalation(db: PgPool) {
    let worker = WorkerHealth::new();
    let owner = enroll_owner(&db, "gov@example.invalid", "Gov Org", "direct").await;
    let alpha = insert_agent(
        &db,
        owner.workspace_id,
        "Alpha",
        true,
        true,
        "review",
        "review",
    )
    .await;
    let beta = insert_agent(
        &db,
        owner.workspace_id,
        "Beta",
        true,
        true,
        "review",
        "review",
    )
    .await;
    let gamma = insert_agent(
        &db,
        owner.workspace_id,
        "Gamma",
        false,
        false,
        "deny",
        "review",
    )
    .await;

    // Seed contact, subscription, senders, audience, and campaign
    let contact = crate::crm::run(
        &db,
        &alpha,
        "contact_create",
        json!({"request_id": "g-c1", "name": "Sam", "email": "sam@example.invalid"}),
        None,
    )
    .await
    .unwrap();
    let contact_id: Uuid = serde_json::from_value(contact["id"].clone()).unwrap();

    run_mandated(
        &db,
        &beta,
        &owner,
        "owner_contact_address_set",
        json!({
            "request_id": "g-addr",
            "contact_id": contact_id,
            "version": 1,
            "channel": "linkedin",
            "address": "ACoAAABBBCCC222"
        }),
        &worker,
    )
    .await
    .unwrap();
    run_mandated(
        &db,
        &beta,
        &owner,
        "owner_subscription_set",
        json!({
            "request_id": "g-sub",
            "contact_id": contact_id,
            "topic": "updates",
            "subscribed": true,
            "evidence": "Double opt-in"
        }),
        &worker,
    )
    .await
    .unwrap();

    let email_sender = run_mandated(
        &db,
        &beta,
        &owner,
        "owner_sender_save",
        json!({
            "request_id": "g-es",
            "name": "Email Sim",
            "channel": "email",
            "address": "sales@example.invalid",
            "provider": "simulation",
            "enabled": true
        }),
        &worker,
    )
    .await
    .unwrap();
    let email_sender_id: Uuid = serde_json::from_value(email_sender["id"].clone()).unwrap();

    let li_sender = run_mandated(
        &db,
        &beta,
        &owner,
        "owner_sender_save",
        json!({
            "request_id": "g-ls",
            "name": "LI Sim",
            "channel": "linkedin",
            "address": "https://www.linkedin.com/in/sender-test/",
            "provider": "simulation",
            "enabled": true
        }),
        &worker,
    )
    .await
    .unwrap();
    let li_sender_id: Uuid = serde_json::from_value(li_sender["id"].clone()).unwrap();

    let audience = crate::crm::run(
        &db,
        &alpha,
        "audience_save",
        json!({"request_id": "g-aud", "name": "Prospects", "contact_ids": [contact_id]}),
        None,
    )
    .await
    .unwrap();
    let audience_id: Uuid = serde_json::from_value(audience["id"].clone()).unwrap();

    let campaign = crate::crm::run(
        &db,
        &alpha,
        "campaign_save",
        json!({"request_id": "g-camp", "audience_id": audience_id, "name": "Q1", "status": "active"}),
        None,
    )
    .await
    .unwrap();
    let campaign_id: Uuid = serde_json::from_value(campaign["id"].clone()).unwrap();

    // 1. One-off message approval + revision: alpha cannot decide its own, beta can.
    let msg1 = crate::crm::run(
        &db,
        &alpha,
        "message_send",
        json!({
            "request_id": "g-m1",
            "contact_id": contact_id,
            "version": 2,
            "subject": "Hello Sam",
            "body": "Checking in."
        }),
        None,
    )
    .await
    .unwrap();
    let msg1_id: Uuid = serde_json::from_value(msg1["id"].clone()).unwrap();

    let msg2 = crate::crm::run(
        &db,
        &alpha,
        "message_send",
        json!({
            "request_id": "g-m2",
            "contact_id": contact_id,
            "version": 2,
            "subject": "Draft two",
            "body": "Needs revision."
        }),
        None,
    )
    .await
    .unwrap();
    let msg2_id: Uuid = serde_json::from_value(msg2["id"].clone()).unwrap();

    assert!(
        run_mandated(
            &db,
            &alpha,
            &owner,
            "owner_approval_decide",
            json!({"request_id": "self-app-1", "id": msg1_id, "approve": true}),
            &worker,
        )
        .await
        .is_err()
    );
    assert!(
        run_mandated(
            &db,
            &alpha,
            &owner,
            "console_revision",
            json!({"request_id": "self-rev-1", "kind": "action", "id": msg2_id, "feedback": "Tighten"}),
            &worker,
        )
        .await
        .is_err()
    );

    let approved = run_mandated(
        &db,
        &beta,
        &owner,
        "owner_approval_decide",
        json!({"request_id": "beta-app-1", "id": msg1_id, "approve": true}),
        &worker,
    )
    .await
    .unwrap();
    assert_eq!(approved["status"], "simulated");

    let revised = run_mandated(
        &db,
        &beta,
        &owner,
        "console_revision",
        json!({"request_id": "beta-rev-1", "kind": "action", "id": msg2_id, "feedback": "Tighten copy"}),
        &worker,
    )
    .await
    .unwrap();
    assert_eq!(revised["status"], "rejected");

    // 2. Simulated newsletter edition decision: alpha cannot self-approve, beta can.
    let edition = crate::crm::run(
        &db,
        &alpha,
        "newsletter_publish",
        json!({
            "request_id": "g-ed1",
            "topic": "updates",
            "subject": "Monthly update",
            "body": "News body",
            "max_recipients": 10
        }),
        None,
    )
    .await
    .unwrap();
    let edition_id: Uuid = serde_json::from_value(edition["id"].clone()).unwrap();

    assert!(
        run_mandated(
            &db,
            &alpha,
            &owner,
            "console_edition_decide",
            json!({"request_id": "self-ed", "id": edition_id, "approve": true}),
            &worker,
        )
        .await
        .is_err()
    );
    let decided_ed = run_mandated(
        &db,
        &beta,
        &owner,
        "console_edition_decide",
        json!({"request_id": "beta-ed", "id": edition_id, "approve": true}),
        &worker,
    )
    .await
    .unwrap();
    assert_eq!(decided_ed["updated"], 1);

    // 3. Outreach plan approval: alpha cannot self-approve even after owner pauses (v2), beta can.
    let plan = crate::crm::run(
        &db,
        &alpha,
        "plan_save",
        json!({
            "request_id": "g-p1",
            "campaign_id": campaign_id,
            "contact_id": contact_id,
            "contact_version": 2,
            "touches": [{
                "channel": "email",
                "sender_id": email_sender_id,
                "subject": "Intro",
                "body": "Hello Sam",
                "due_at": "2031-03-04T10:00:00Z"
            }]
        }),
        None,
    )
    .await
    .unwrap();
    let plan_id: Uuid = serde_json::from_value(plan["id"].clone()).unwrap();

    assert!(
        run_mandated(
            &db,
            &alpha,
            &owner,
            "owner_plan_decide",
            json!({"request_id": "self-plan-1", "id": plan_id, "version": 1, "approve": true}),
            &worker,
        )
        .await
        .is_err()
    );
    assert!(
        guard_distinct_plan_author(&db, &beta, owner.workspace_id, plan_id, Some(2))
            .await
            .is_err()
    );
    for content in [
        json!({"request_id":"create","campaign_id":campaign_id,"contact_id":contact_id,"touches":[]}),
        json!({"request_id":"edit","id":plan_id,"version":1,"touches":[]}),
    ] {
        assert!(prepare_call(&alpha, "owner_plan_save", content).is_err());
    }
    // Owner pauses plan (v2 has plan_versions.actor_id = owner), alpha still cannot approve its content.
    run_mandated(
        &db,
        &beta,
        &owner,
        "owner_plan_save",
        json!({"request_id": "beta-pause", "id": plan_id, "version": 1, "status": "paused"}),
        &worker,
    )
    .await
    .unwrap();
    assert!(
        run_mandated(
            &db,
            &alpha,
            &owner,
            "owner_plan_decide",
            json!({"request_id": "self-plan-2", "id": plan_id, "version": 2, "approve": true}),
            &worker,
        )
        .await
        .is_err()
    );
    let plan_ok = run_mandated(
        &db,
        &beta,
        &owner,
        "owner_plan_decide",
        json!({"request_id": "beta-plan-2", "id": plan_id, "version": 2, "approve": true}),
        &worker,
    )
    .await
    .unwrap();
    assert_eq!(plan_ok["approval"], "approved");

    // 4. Broadcast edition authorization: alpha cannot decide its own, beta can reject (outreach stays off).
    let broadcast = crate::crm::run(
        &db,
        &alpha,
        "newsletter_schedule",
        json!({
            "request_id": "g-bc1",
            "topic": "updates",
            "subject": "Scheduled update",
            "body": "Body {{unsubscribe_url}}",
            "scheduled_at": "2031-03-04T10:00:00Z",
            "max_recipients": 10
        }),
        None,
    )
    .await
    .unwrap();
    let broadcast_id: Uuid = serde_json::from_value(broadcast["id"].clone()).unwrap();
    let content_sha = broadcast["content_sha256"].as_str().unwrap().to_owned();

    assert!(
        run_mandated(
            &db,
            &alpha,
            &owner,
            "owner_newsletter_authorize",
            json!({"request_id": "self-bc", "id": broadcast_id, "approve": false}),
            &worker,
        )
        .await
        .is_err()
    );
    // Approving stays blocked while Resend delivery is disabled; rejecting succeeds for distinct agent.
    assert!(
        run_mandated(
            &db,
            &beta,
            &owner,
            "owner_newsletter_authorize",
            json!({"request_id": "beta-bc-yes", "id": broadcast_id, "approve": true, "content_sha256": content_sha}),
            &worker,
        )
        .await
        .is_err()
    );
    let bc_rejected = run_mandated(
        &db,
        &beta,
        &owner,
        "owner_newsletter_authorize",
        json!({"request_id": "beta-bc-no", "id": broadcast_id, "approve": false}),
        &worker,
    )
    .await
    .unwrap();
    assert_eq!(bc_rejected["status"], "rejected");

    // 5. LinkedIn manual invitation recording: alpha cannot record its own, beta can.
    let invite = crate::crm::run(
        &db,
        &alpha,
        "linkedin_invitation_prepare",
        json!({
            "request_id": "g-li1",
            "contact_id": contact_id,
            "contact_version": 2,
            "sender_id": li_sender_id,
            "public_identifier": "sam-prospect",
            "note_draft": "Hi Sam"
        }),
        None,
    )
    .await
    .unwrap();
    let invite_id: Uuid = serde_json::from_value(invite["id"].clone()).unwrap();

    assert!(
        run_mandated(
            &db,
            &alpha,
            &owner,
            "owner_linkedin_invitation_record",
            json!({"request_id": "self-li", "id": invite_id, "version": 1, "status": "sent"}),
            &worker,
        )
        .await
        .is_err()
    );
    let recorded = run_mandated(
        &db,
        &beta,
        &owner,
        "owner_linkedin_invitation_record",
        json!({"request_id": "beta-li", "id": invite_id, "version": 1, "status": "sent"}),
        &worker,
    )
    .await
    .unwrap();
    assert_eq!(recorded["status"], "sent");

    // 6. Anti-self-grant on both create and edit; outreach stays disabled.
    let self_grant_err = run_mandated(
        &db,
        &alpha,
        &owner,
        "owner_grant_save",
        json!({
            "request_id": "self-gr-1",
            "agent_id": alpha.id,
            "campaign_id": campaign_id,
            "audience_version": 1,
            "sender_id": email_sender_id,
            "channel": "email",
            "expires_at": "2031-04-01T00:00:00Z",
            "max_new_contacts_per_day": 10,
            "max_touches": 3,
            "total_budget": 20
        }),
        &worker,
    )
    .await
    .unwrap_err();
    assert!(self_grant_err.to_string().contains("itself"));

    // Seed an existing grant row for alpha and verify alpha cannot edit its own grant.
    let grant_id: Uuid = sqlx::query_scalar(
        "INSERT INTO campaign_grants(\
             workspace_id, agent_id, granted_by, campaign_id, audience_id, audience_version,\
             sender_id, channel, expires_at, max_new_contacts_per_day, max_touches, total_budget\
         ) VALUES($1, $2, $3, $4, $5, 1, $6, 'email', now() + interval '7 days', 10, 3, 20) \
         RETURNING id",
    )
    .bind(owner.workspace_id)
    .bind(alpha.id)
    .bind(owner.id)
    .bind(campaign_id)
    .bind(audience_id)
    .bind(email_sender_id)
    .fetch_one(&db)
    .await
    .unwrap();

    let edit_self_grant_err = run_mandated(
        &db,
        &alpha,
        &owner,
        "owner_grant_save",
        json!({
            "request_id": "self-gr-edit",
            "id": grant_id,
            "version": 1,
            "total_budget": 50
        }),
        &worker,
    )
    .await
    .unwrap_err();
    assert!(
        edit_self_grant_err
            .to_string()
            .contains("own outreach grant")
    );

    let grant_list = run_mandated(
        &db,
        &beta,
        &owner,
        "owner_grant_list",
        json!({"agent_id": alpha.id}),
        &worker,
    )
    .await
    .unwrap();
    assert_eq!(grant_list["grants"].as_array().unwrap().len(), 1);

    // 7. Anti-self-permission & anti-delegation escalation.
    assert!(
        run_mandated(
            &db,
            &alpha,
            &owner,
            "owner_agent_set",
            json!({"request_id": "self-perm", "id": alpha.id, "enabled": true, "can_write": true, "send_mode": "allow"}),
            &worker,
        )
        .await
        .is_err()
    );
    assert!(
        run_mandated(
            &db,
            &alpha,
            &owner,
            "owner_delegation_set",
            json!({"request_id": "self-del-1", "admin_id": alpha.id, "agent_id": gamma.id, "active": true}),
            &worker,
        )
        .await
        .is_err()
    );
    assert!(
        run_mandated(
            &db,
            &alpha,
            &owner,
            "owner_delegation_set",
            json!({"request_id": "self-del-2", "admin_id": beta.id, "agent_id": alpha.id, "active": true}),
            &worker,
        )
        .await
        .is_err()
    );

    // Valid administration of distinct third-party agents succeeds.
    let updated_gamma = run_mandated(
        &db,
        &alpha,
        &owner,
        "owner_agent_set",
        json!({"request_id": "set-gamma", "id": gamma.id, "enabled": true, "can_write": true, "send_mode": "review"}),
        &worker,
    )
    .await
    .unwrap();
    assert_eq!(updated_gamma["can_write"], true);

    let delegated = run_mandated(
        &db,
        &alpha,
        &owner,
        "owner_delegation_set",
        json!({"request_id": "del-bg", "admin_id": beta.id, "agent_id": gamma.id, "active": true}),
        &worker,
    )
    .await
    .unwrap();
    assert_eq!(delegated["active"], true);

    // Once owner delegates beta to administer alpha, alpha cannot modify beta's permissions.
    crate::crm::run(
        &db,
        &owner,
        "delegation_set",
        json!({"admin_id": beta.id, "agent_id": alpha.id, "active": true}),
        Some("owner-del-ba"),
    )
    .await
    .unwrap();
    assert!(
        run_mandated(
            &db,
            &alpha,
            &owner,
            "owner_agent_set",
            json!({"request_id": "edit-supervisor", "id": beta.id, "enabled": false, "can_write": false, "send_mode": "deny"}),
            &worker,
        )
        .await
        .is_err()
    );
}
