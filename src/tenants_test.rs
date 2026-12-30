use super::*;

async fn actor(db: &PgPool, id: Uuid) -> Actor {
    sqlx::query_as("SELECT id,workspace_id,name,human,can_write,can_publish,send_mode,autonomy_mode FROM actors WHERE id=$1").bind(id).fetch_one(db).await.unwrap()
}
async fn enroll(db: &PgPool, email: &str, kind: &str) -> Actor {
    let mut tx = db.begin().await.unwrap();
    let (_, id) = provision(&mut tx, email, "Sample", kind).await.unwrap();
    tx.commit().await.unwrap();
    actor(db, id).await
}
fn pick(w: Uuid) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert("x-comet-workspace", w.to_string().parse().unwrap());
    h
}

#[sqlx::test]
async fn provisioning_is_retry_safe_scoped_and_limited(db: PgPool) {
    let (a, b) = tokio::join!(
        enroll(&db, "one@example.invalid", "agency"),
        enroll(&db, "one@example.invalid", "agency")
    );
    assert_eq!(a.id, b.id);
    let other = enroll(&db, "else@example.invalid", "direct").await;
    let m = membership(&db, &a).await.unwrap().unwrap();
    let payload = json!({"name":"New client","request_id":Uuid::new_v4()});
    let (r1, r2) = tokio::join!(create(&db, &a, &m, &payload), create(&db, &a, &m, &payload));
    let first = r1.unwrap();
    assert_eq!(first, r2.unwrap());
    let child = select(
        &db,
        a.clone(),
        &pick(serde_json::from_value(first["id"].clone()).unwrap()),
    )
    .await
    .unwrap();
    assert_ne!(child.id, a.id);
    assert!(
        select(&db, other.clone(), &pick(child.workspace_id))
            .await
            .is_err()
    );
    assert!(
        create(
            &db,
            &other,
            &membership(&db, &other).await.unwrap().unwrap(),
            &payload
        )
        .await
        .is_err()
    );
    assert_eq!(
        tenant_metrics::workspaces(&db, &m.email)
            .await
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let req = json!({"name":"Third","request_id":Uuid::new_v4()});
    create(&db, &a, &m, &req).await.unwrap();
    assert!(
        create(
            &db,
            &a,
            &m,
            &json!({"name":"Fourth","request_id":Uuid::new_v4()})
        )
        .await
        .is_err()
    );
    let ctx = context(&db, &child).await.unwrap();
    assert_eq!(ctx["organization"]["owner"], true);
    assert_eq!(ctx["usage"]["workspaces"], 3);
    assert_eq!(ctx["platform_admin"], false);
    assert_eq!(ctx["billing"]["mode"], "unconfigured");
    let health = crm::WorkerHealth::new();
    assert!(
        manage(&db, &a, "platform", &json!({}), &health)
            .await
            .is_err()
    );
    let contact = json!({"name":"Fiction","email":"fiction@example.invalid"});
    crm::run(&db, &child, "contact_create", contact.clone(), Some("one"))
        .await
        .unwrap();
    assert_eq!(
        console::snapshot(&db, &a).await.unwrap()["contacts"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        console::snapshot(&db, &child).await.unwrap()["contacts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let bot = manage(
        &db,
        &child,
        "agent_create",
        &json!({"name":"Helper"}),
        &health,
    )
    .await
    .unwrap();
    let mut perm = json!({"id":bot["id"],"enabled":true,"can_write":true,"can_publish":false,"send_mode":"review","autonomy_mode":"review"});
    crm::run(&db, &child, "agent_set", perm.clone(), Some("enable"))
        .await
        .unwrap();
    sqlx::query("UPDATE organizations SET trial_ends_at=now()-interval '1 hour' WHERE id=$1")
        .bind(m.org)
        .execute(&db)
        .await
        .unwrap();
    assert!(
        crm::run(
            &db,
            &child,
            "contact_create",
            json!({"name":"Test","email":"different@example.invalid"}),
            Some("two")
        )
        .await
        .is_err()
    );
    assert_eq!(context(&db, &child).await.unwrap()["active"], false);
    for op in ["campaign_save", "plan_save"] {
        for status in ["paused", "cancelled"] {
            let mut v = json!({"id":Uuid::new_v4(),"version":1,"status":status});
            assert!(authorize_command(&db, &child, op, &v).await.is_ok());
            v["name"] = json!("edit");
            assert!(authorize_command(&db, &child, op, &v).await.is_err());
        }
    }
    perm["enabled"] = json!(false);
    perm["can_publish"] = json!(true);
    assert!(
        crm::run(&db, &child, "agent_set", perm.clone(), Some("escalate"))
            .await
            .is_err()
    );
    perm["can_publish"] = json!(false);
    crm::run(&db, &child, "agent_set", perm, Some("disable"))
        .await
        .unwrap();
    assert!(authorize(&db, &other, "contact_create").await.is_ok());
    for (w, live) in [(child.workspace_id, false), (other.workspace_id, true)] {
        assert_eq!(
            sqlx::query_scalar::<_, bool>("SELECT comet_subscription_active($1)")
                .bind(w)
                .fetch_one(&db)
                .await
                .unwrap(),
            live
        );
    }
    assert!(
        authorize_command(&db, &child, "contact_update", &json!({"suppressed":true}))
            .await
            .is_ok()
    );
    assert!(
        authorize_command(
            &db,
            &child,
            "contact_update",
            &json!({"suppressed":true,"name":"changed"})
        )
        .await
        .is_err()
    );
}
#[sqlx::test]
async fn members_do_not_inherit_owner_rights(db: PgPool) {
    let owner = enroll(&db, "one@example.invalid", "agency").await;
    let worker = crm::WorkerHealth::new();
    for role in ["viewer", "operator", "approver", "admin"] {
        let email = format!("{role}@example.invalid");
        let input = json!({"role":role,"email":email});
        manage(&db, &owner, "invite", &input, &worker)
            .await
            .unwrap();
        let invited = enroll(&db, &email, "direct").await;
        assert_eq!(invited.workspace_id, owner.workspace_id);
        if role == "operator" {
            for (op, v) in [
                ("contact_update", json!({"suppressed":false})),
                ("campaign_save", json!({"status":"active"})),
                ("plan_save", json!({"id":"x","status":"draft"})),
            ] {
                assert!(authorize_command(&db, &invited, op, &v).await.is_err());
            }
        }
        assert_eq!(
            authorize(&db, &invited, "agent_set").await.is_ok(),
            role == "admin"
        );
        assert_eq!(
            authorize(&db, &invited, "contact_create").await.is_ok(),
            matches!(role, "admin" | "operator")
        );
        assert_eq!(
            authorize(&db, &invited, "plan_decide").await.is_ok(),
            matches!(role, "admin" | "approver")
        );
        for action in [
            "platform",
            "checkout",
            "portal",
            "create_workspace",
            "transfer",
        ] {
            assert!(
                manage(&db, &invited, action, &input, &worker)
                    .await
                    .is_err()
            );
        }
        let state = context(&db, &invited).await.unwrap();
        assert_eq!(state["organization"]["owner"], false);
        if role != "admin" {
            assert_eq!(state["members"], json!([]));
        }
        manage(&db, &owner, "revoke", &input, &worker)
            .await
            .unwrap();
        assert!(membership(&db, &invited).await.unwrap().is_none());
        assert!(authorize(&db, &invited, "contact_create").await.is_err());
    }
}
