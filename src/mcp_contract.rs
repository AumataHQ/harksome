use super::*;

async fn workspace(db: &PgPool, email: &str) -> Actor {
    let mut tx = db.begin().await.unwrap();
    let (w, id) = tenants::provision(&mut tx, email, "Example", "agency")
        .await
        .unwrap();
    tx.commit().await.unwrap();
    sqlx::query_as("SELECT id,workspace_id,name,human,can_write,can_publish,send_mode,autonomy_mode FROM actors WHERE id=$1 AND workspace_id=$2").bind(id).bind(w).fetch_one(db).await.unwrap()
}

struct Client {
    url: String,
    token: String,
}
impl Client {
    async fn call(&self, name: &str, args: Value, ok: bool) -> Value {
        let response=reqwest::Client::new().post(&self.url).bearer_auth(&self.token)
    .header("Accept","application/json, text/event-stream")
    .header("MCP-Protocol-Version","2025-11-25")
    .json(&json!({"id":1,"jsonrpc":"2.0","method":"tools/call","params":{"name":name,"arguments":args}}))
    .send().await.unwrap().error_for_status().unwrap().json::<Value>().await.unwrap();
        let result = &response["result"];
        assert!(result.is_object(), "{name}: {response}");
        assert_eq!(result["isError"] != true, ok, "{name}: {result}");
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
    }
}

#[sqlx::test]
async fn agency_client_isolation_and_revocation_over_streamable_http(db: PgPool) {
    let owner = workspace(&db, "first@example.invalid").await;
    let other = workspace(&db, "other@example.invalid").await;
    let worker = crm::WorkerHealth::new();
    let client = tenants::manage(
        &db,
        &owner,
        "create_workspace",
        &json!({"name":"North","request_id":Uuid::new_v4()}),
        &worker,
    )
    .await
    .unwrap();
    let bot = tenants::manage(
        &db,
        &owner,
        "agent_create",
        &json!({"name":"Operator"}),
        &worker,
    )
    .await
    .unwrap();
    let app = Router::new()
        .merge(mandates::routes())
        .route_service("/mcp", service(db.clone(), None, worker.clone()))
        .route_layer(middleware::from_fn_with_state((db.clone(), None), auth))
        .with_state(db.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http = Client {
        url: format!("http://{}/mcp", listener.local_addr().unwrap()),
        token: bot["token"].as_str().unwrap().to_owned(),
    };
    let server = tokio::spawn(async { axum::serve(listener, app).await.unwrap() });
    let owner_token = Uuid::new_v4().to_string();
    sqlx::query("UPDATE actors SET key_hash=$1 WHERE id=$2")
        .bind(Sha256::digest(owner_token.as_bytes()).to_vec())
        .bind(owner.id)
        .execute(&db)
        .await
        .unwrap();
    let manage = |body: Value| {
        reqwest::Client::new()
            .post(http.url.replace("/mcp", "/api/mandates"))
            .bearer_auth(&owner_token)
            .json(&body)
            .send()
    };
    let expires = chrono::Utc::now() + chrono::Duration::hours(1);
    http.call("tenant_context", json!({}), false).await;
    manage(json!({"action":"replace","agent_id":bot["id"],"operations":["tenant_context","tenant_inbox"],"expires_at":expires})).await.unwrap().error_for_status().unwrap();
    let info = http.call("tenant_context", json!({}), true).await;
    assert_eq!(info["workspaces"].as_array().unwrap().len(), 1);
    assert_eq!(info["workspaces"][0]["id"], json!(owner.workspace_id));
    http.call("tenant_inbox", json!({}), true).await;
    manage(json!({"action":"replace","agent_id":bot["id"],"operations":["tenant_context"],"expires_at":expires})).await.unwrap().error_for_status().unwrap();
    http.call("tenant_inbox", json!({}), false).await;
    http.call("tenant_context", json!({}), true).await;
    manage(json!({"action":"revoke","agent_id":bot["id"]}))
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    http.call("tenant_context", json!({}), false).await;
    let target = json!({"workspace_id":client["id"]});
    let grant = json!({"workspace_id":client["id"],"agent_id":bot["id"]});
    http.call("contact_search", target.clone(), false).await;
    http.call(
        "contact_search",
        json!({"workspace_id":other.workspace_id}),
        false,
    )
    .await;
    assert_eq!(
        http.call("workspace_list", json!({}), true).await["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    tenants::manage(&db, &owner, "agent_link", &grant, &worker)
        .await
        .unwrap();
    assert_eq!(
        http.call("workspace_list", json!({}), true).await["items"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let caps = http.call("capabilities", target.clone(), true).await;
    assert_eq!(caps["workspace_id"], client["id"]);
    assert_eq!(caps["can_write"], false);
    for tool in [
        "contact_search",
        "field_list",
        "conversation_list",
        "contact_export",
        "company_export",
        "reachability_report",
        "event_subscription_list",
        "report_funnel",
        "contact_filter",
        "record_filter",
        "report_campaigns",
        "report_delivery",
        "report_replies",
        "report_pipeline",
    ] {
        http.call(tool, target.clone(), true).await;
    }
    http.call(
        "report_query",
        json!({"workspace_id":client["id"],"question":"How many contacts do we have?"}),
        true,
    )
    .await;
    http.call("contact_create",json!({"workspace_id":client["id"],"request_id":"create1","name":"Example","email":"x@example.invalid"}),false).await;
    assert_eq!(
        http.call("identity", json!({}), true).await["workspace_id"],
        json!(owner.workspace_id)
    );
    tenants::manage(&db, &owner, "agent_unlink", &grant, &worker)
        .await
        .unwrap();
    http.call("contact_search", target, false).await;
    server.abort();
}

#[test]
fn catalog_is_unique_and_scoped() {
    let mut names = std::collections::HashSet::new();
    for t in TOOLS.iter() {
        assert!(names.insert(t.name.as_ref()), "Duplicate {}", t.name);
        assert!(t.name.len() <= 64);
        if t.name != "workspace_list" {
            assert_eq!(
                t.input_schema["properties"]["workspace_id"]["format"], "uuid",
                "{}",
                t.name
            );
        }
        assert_eq!(t.input_schema["additionalProperties"], false, "{}", t.name);
        assert!(t.annotations.as_ref().unwrap().read_only_hint.is_some());
    }
    for op in parity::operations() {
        assert!(names.contains(op), "Missing tool {op}");
    }
    assert!(!names.contains("mandate_grant"));
}

// Run explicitly on a disposable local PostgreSQL database before releasing
// reporting or event migrations. No provider connections and no client data.
#[sqlx::test]
#[ignore = "production-volume fixture"]
async fn representative_workspace(db: PgPool) {
    let owner = workspace(&db, "scale@example.invalid").await;
    let w = owner.workspace_id;
    let token = Uuid::new_v4().to_string();
    let agent:Actor=sqlx::query_as("INSERT INTO actors(workspace_id,name,key_hash,human) VALUES($1,'Reader',$2,false) RETURNING id,workspace_id,name,human,can_write,can_publish,send_mode,autonomy_mode")
 .bind(w).bind(Sha256::digest(token.as_bytes()).to_vec()).fetch_one(&db).await.unwrap();
    sqlx::query("INSERT INTO contacts(workspace_id,id,name,email,suppressed) SELECT $1,md5(i::text)::uuid,'Person '||i,i||CASE WHEN i<=8519 THEN '@no-email.invalid' ELSE '@example.invalid' END,i<=8519 FROM generate_series(1,19029) i").bind(w).execute(&db).await.unwrap();
    sqlx::query("INSERT INTO records(workspace_id,id,title,kind) SELECT $1,md5('record'||i)::uuid,'Organization '||i,CASE WHEN i>12005 THEN 'deal' ELSE 'company' END FROM generate_series(1,13205) i").bind(w).execute(&db).await.unwrap();
    sqlx::query("INSERT INTO record_contacts SELECT $1,md5('record'||(1+i%13205))::uuid,md5(i::text)::uuid FROM generate_series(1,19029) i").bind(w).execute(&db).await.unwrap();
    sqlx::query("INSERT INTO events(workspace_id,actor_id,contact_id,kind,detail)
 SELECT $1,$2,md5((1+(i-1)%19029)::text)::uuid,
 CASE WHEN i<=19029 THEN 'contact.created' ELSE 'memory.added' END,
 jsonb_build_object('source','Twenty CRM','record_id',md5('record'||(1+i%13205))::uuid,
 'profile',jsonb_build_object('id',i::text,'linkedinLinkPrimaryLinkUrl',CASE WHEN i<=12744 THEN 'https://www.linkedin.com/in/fiction-'||i END),'text',repeat('History ',30))
 FROM generate_series(1,157869) i").bind(w).bind(owner.id).execute(&db).await.unwrap();
    sqlx::raw_sql("ANALYZE contacts; ANALYZE records; ANALYZE events; ANALYZE record_contacts")
        .execute(&db)
        .await
        .unwrap();
    let start = std::time::Instant::now();
    let counts:(i64,i64)=sqlx::query_as("SELECT email_unavailable_recorded,linkedin_backfilled FROM comet_backfill_twenty_reachability($1)").bind(w).fetch_one(&db).await.unwrap();
    assert_eq!(counts, (8519, 12744));
    println!("migration {:?}", start.elapsed());
    sqlx::raw_sql("ANALYZE contact_addresses; ANALYZE contact_reachability_state; ANALYZE events")
        .execute(&db)
        .await
        .unwrap();
    let mut errors = Vec::new();
    for name in [
        "contact_filter",
        "record_filter",
        "report_funnel",
        "report_pipeline",
        "report_delivery",
        "report_replies",
        "report_campaigns",
        "report_query",
        "report_query_deals",
        "contact_activity",
        "record_activity",
        "reachability_report",
        "conversation_list",
    ] {
        if std::env::var("COMET_SCALE_TOOL").is_ok_and(|tool| tool != name) {
            continue;
        }
        let start = std::time::Instant::now();
        let result = tokio::time::timeout(std::time::Duration::from_secs(15), async {
            match name {
                "conversation_list" => {
                    conversations::run(&db, &agent, name, json!({"limit":10})).await
                }
                "reachability_report" => {
                    reachability::run(&db, &agent, name, json!({"limit":10})).await
                }
                "report_query_deals" => insights::run(&db,&agent,"report_query",json!({"dataset":"deals","group_by":["stage"],"measures":[{"op":"count","alias":"total"}]})).await,
                "contact_activity" | "record_activity" => insights::run(&db,&agent,if name=="contact_activity" {"contact_filter"} else {"record_filter"},json!({"activity_window":{"last_days":14}})).await,
                "report_query" => {
                    insights::run(
                        &db,
                        &agent,
                        name,
                        json!({"question":"How many contacts do we have?"}),
                    )
                    .await
                }
                _ => insights::run(&db, &agent, name, json!({})).await,
            }
        })
        .await;
        println!("{name} {:?}", start.elapsed());
        match result {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => errors.push(format!("{name} {e}")),
            Err(_) => errors.push(format!("{name} timeout")),
        }
    }
    assert!(errors.is_empty(), "{errors:?}");
}
