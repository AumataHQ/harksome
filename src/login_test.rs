use super::*;
impl Login {
    pub(crate) fn for_testing(workspace: Uuid, actor: Uuid, email: &str, origin: &str) -> Self {
        Self {
            workspace,
            actor,
            email: email.into(),
            origin: origin.into(),
            mail: resend::ResendConfig::loopback_for_testing(
                "http://127.0.0.1:12345",
                "re_test_key",
                "mail@example.invalid",
            )
            .unwrap(),
            pending: Arc::new(Semaphore::new(1)),
        }
    }
    pub(crate) async fn session_cookie_for_testing(
        &self,
        db: &PgPool,
        w: Uuid,
        actor: Uuid,
        email: Option<&str>,
    ) -> String {
        let value = secret();
        sqlx::query("INSERT INTO owner_sign_ins(link_hash,workspace_id,actor_id,binding,actor_key_hash,redeemed_at,session_hash,member_email)
 SELECT $1,$2,$3,$4,key_hash,now(),$5,$6 FROM actors WHERE workspace_id=$2 AND id=$3")
 .bind(hash(&secret())).bind(w).bind(actor).bind(self.binding()).bind(hash(&value)).bind(email).execute(db).await.unwrap();
        format!("{COOKIE}={value}")
    }
}

async fn serve(app: Router) -> String {
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = socket.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    format!("http://{addr}")
}

async fn fixture(db: &PgPool, endpoint: &str) -> Login {
    let workspace =
        sqlx::query_scalar("INSERT INTO workspaces(name) VALUES('Fiction') RETURNING id")
            .fetch_one(db)
            .await
            .unwrap();
    let actor=sqlx::query_scalar("INSERT INTO actors(workspace_id,name,key_hash,human) VALUES($1,'Owner',$2,true) RETURNING id")
        .bind(workspace).bind(hash("fictional-owner")).fetch_one(db).await.unwrap();
    Login {
        workspace,
        actor,
        email: "owner@example.invalid".into(),
        origin: "https://comet.example.invalid".into(),
        mail: resend::ResendConfig::loopback_for_testing(
            endpoint,
            "re_test_key",
            "mail@example.invalid",
        )
        .unwrap(),
        pending: Arc::new(Semaphore::new(1)),
    }
}

#[sqlx::test]
async fn owner_mail_to_session_to_logout(db: PgPool) {
    let (tx, mut mail) = tokio::sync::mpsc::channel(2);
    let endpoint = serve(Router::new().route(
        "/emails",
        post(move |Json(body): Json<Value>| async move {
            tx.send(body).await.unwrap();
            Json(json!({"id":Uuid::new_v4()}))
        }),
    ))
    .await;
    let login = fixture(&db, &endpoint).await;
    let private = Router::new()
        .route("/api/test", get(|| async {}).post(|| async {}))
        .route("/mcp", post(|| async {}))
        .route_layer(middleware::from_fn_with_state(
            (db.clone(), Some(login.clone())),
            auth,
        ));
    let base = serve(private.merge(routes(db.clone(), Some(login.clone())))).await;
    let client = reqwest::Client::new();
    let post = |path: &str| {
        client
            .post(format!("{base}/auth/{path}"))
            .header("Origin", &login.origin)
    };
    let request = |email: &str| post("request").json(&json!({"email":email})).send();
    assert_eq!(
        request("owner+extra@example.invalid")
            .await
            .unwrap()
            .status(),
        202
    );
    let idle = login.pending.acquire().await.unwrap();
    drop(idle);
    assert!(mail.try_recv().is_err());
    assert_eq!(
        request(" OWNER@EXAMPLE.INVALID ").await.unwrap().status(),
        202
    );
    let body = tokio::time::timeout(Duration::from_secs(5), mail.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(body["from"], json!("Harksome <mail@example.invalid>"));
    assert_eq!(body["to"], json!([login.email]));
    assert_eq!(body["subject"], json!("Sign in to Harksome"));
    assert!(body.get("headers").is_none());
    let link = body["text"]
        .as_str()
        .unwrap()
        .split_whitespace()
        .find(|s| s.starts_with("https://"))
        .unwrap();
    let html = body["html"].as_str().unwrap();
    assert!(html.contains(link));
    assert!(html.contains("Sign in to Harksome"));
    assert!(html.contains("Open Harksome"));
    assert!(html.contains("https://comet.example.invalid/brand/apple-touch-icon.png"));
    assert!(!html.contains("Sign in to Comet"));
    assert!(!body["text"].as_str().unwrap().contains("Comet workspace"));
    let code = link
        .strip_prefix("https://comet.example.invalid/#login=")
        .unwrap();
    let payload = json!({"code":code});
    assert_eq!(
        post("redeem")
            .header("Origin", "https://other.invalid")
            .json(&payload)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    let redeem = || post("redeem").json(&payload).send();
    let (x, y) = tokio::join!(redeem(), redeem());
    let mut responses = [x.unwrap(), y.unwrap()];
    responses.sort_by_key(|r| r.status());
    assert_eq!(responses[0].status(), 204);
    assert_eq!(responses[1].status(), 401);
    let cookie = responses[0].headers()["set-cookie"].to_str().unwrap();
    for attr in [
        "__Host-comet_session=",
        "HttpOnly",
        "Secure",
        "SameSite=Lax",
        "Path=/",
        "Max-Age=43200",
    ] {
        assert!(cookie.contains(attr));
    }
    let pair = cookie.split(';').next().unwrap();
    let get = || {
        client
            .get(format!("{base}/api/test"))
            .header("Cookie", pair)
    };
    let api = || get().header("X-Comet-Console", "1");
    assert_eq!(get().send().await.unwrap().status(), 401);
    assert_eq!(api().send().await.unwrap().status(), 200);
    assert_eq!(api().bearer_auth("bad").send().await.unwrap().status(), 401);
    for (path, origin, status) in [
        ("/mcp", &*login.origin, 401),
        ("/api/test", "https://other.invalid", 401),
        ("/api/test", &*login.origin, 200),
    ] {
        assert_eq!(
            client
                .post(format!("{base}{path}"))
                .header("X-Comet-Console", "1")
                .header("Cookie", pair)
                .header("Origin", origin)
                .send()
                .await
                .unwrap()
                .status(),
            status
        );
    }
    let logout = post("logout").header("Cookie", pair).send().await.unwrap();
    assert_eq!(logout.status(), 204);
    assert!(
        logout.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .contains("Max-Age=0")
    );
    assert_eq!(api().send().await.unwrap().status(), 401);
    assert_eq!(redeem().await.unwrap().status(), 401);
    assert_eq!(
        get()
            .bearer_auth("fictional-owner")
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
}

#[sqlx::test]
async fn rate_limit_expiry_binding_and_revocation(db: PgPool) {
    let login = fixture(&db, "http://127.0.0.1:1").await;
    let (x, y) = tokio::join!(login.issue(&db), login.issue(&db));
    let codes: Vec<_> = [x.unwrap(), y.unwrap()].into_iter().flatten().collect();
    assert_eq!(codes.len(), 1);
    let code = &codes[0];
    let changed = Login {
        email: "other@example.invalid".into(),
        ..login.clone()
    };
    assert!(changed.consume(&db, code).await.unwrap().is_none());
    sqlx::query("UPDATE owner_sign_ins SET created_at=now()-interval '16 minutes'")
        .execute(&db)
        .await
        .unwrap();
    assert!(login.consume(&db, code).await.unwrap().is_none());
    for _ in 0..5 {
        sqlx::query("UPDATE owner_sign_ins SET created_at=created_at-interval '61 seconds'")
            .execute(&db)
            .await
            .unwrap();
        assert!(login.issue(&db).await.unwrap().is_some());
    }
    sqlx::query("UPDATE owner_sign_ins SET created_at=created_at-interval '61 seconds'")
        .execute(&db)
        .await
        .unwrap();
    assert!(login.issue(&db).await.unwrap().is_none());
    sqlx::query("DELETE FROM owner_sign_ins")
        .execute(&db)
        .await
        .unwrap();
    let code = login.issue(&db).await.unwrap().unwrap();
    let session = login.consume(&db, &code).await.unwrap().unwrap();
    let mut h = HeaderMap::new();
    h.insert(
        header::COOKIE,
        format!("{COOKIE}={session}").parse().unwrap(),
    );
    assert!(login.session(&db, &h).await.unwrap().is_some());
    assert!(changed.session(&db, &h).await.unwrap().is_none());
    for stmt in [
        "UPDATE actors SET human=false",
        "UPDATE actors SET human=true,enabled=false",
        "UPDATE actors SET enabled=true,key_hash='changed'",
    ] {
        sqlx::query(stmt).execute(&db).await.unwrap();
        assert!(login.session(&db, &h).await.unwrap().is_none());
    }
    sqlx::query("UPDATE actors SET key_hash=$1")
        .bind(hash("fictional-owner"))
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("UPDATE owner_sign_ins SET redeemed_at=now()-interval '13 hours'")
        .execute(&db)
        .await
        .unwrap();
    assert!(login.session(&db, &h).await.unwrap().is_none());
}

#[test]
fn requires_explicit_valid_mail_and_owner_settings() {
    let settings = |key: &str| match key {
        "COMET_LOGIN_ACTOR" | "COMET_LOGIN_WORKSPACE" => Some(Uuid::new_v4().to_string()),
        "COMET_LOGIN_EMAIL" => Some("Owner@example.invalid".to_owned()),
        _ => None,
    };
    let mail = || {
        resend::ResendConfig::loopback_for_testing(
            "http://127.0.0.1:1",
            "re_test_key",
            "mail@example.invalid",
        )
    };
    let domain = Some("comet.example.invalid");
    assert!(Login::configured(None, settings, mail()).is_err());
    assert!(Login::configured(domain, settings, Err("disabled".into())).is_err());
    for omitted in [
        "COMET_LOGIN_ACTOR",
        "COMET_LOGIN_WORKSPACE",
        "COMET_LOGIN_EMAIL",
    ] {
        let result = Login::configured(domain, |k| settings(k).filter(|_| k != omitted), mail());
        assert_eq!(result.err(), Some(omitted));
    }
    assert_eq!(
        Login::configured(domain, settings, mail()).unwrap().email,
        "owner@example.invalid"
    );
}

#[sqlx::test]
async fn browser_enrollment(db: PgPool) {
    if env::var("COMET_BROWSER_TEST").as_deref() != Ok("1") {
        return;
    }
    assert!(signup_enabled());
    let (tx, mut mail) = tokio::sync::mpsc::channel(2);
    let endpoint = serve(Router::new().route(
        "/emails",
        post(move |Json(body): Json<Value>| async move {
            tx.send(body).await.unwrap();
            Json(json!({"id":Uuid::new_v4()}))
        }),
    ))
    .await;
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", socket.local_addr().unwrap());
    let mut login = fixture(&db, &endpoint).await;
    login.origin = origin.clone();
    let private = console::routes()
        .merge(crate::mandates::routes())
        .route("/api/tenants", post(tenants::handler))
        .layer(Extension(crm::WorkerHealth::new()))
        .route_layer(middleware::from_fn_with_state(
            (db.clone(), Some(login.clone())),
            auth,
        ))
        .with_state(db.clone());
    let app = Router::new()
        .merge(private)
        .merge(crate::oauth::browser_fixture(db.clone(), login.clone(), &origin).await)
        .merge(routes(db.clone(), Some(login)))
        .merge(crate::brand::routes())
        .route(
            "/",
            get(|| async { Html(include_str!("../web/index.html")) }),
        )
        .route(
            "/app.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    concat!(
                        include_str!("../web/tenants.js"),
                        "\n;\n",
                        include_str!("../web/mandates.js"),
                        "\n;\n",
                        include_str!("../web/app.js")
                    ),
                )
            }),
        )
        .route(
            "/app.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css")],
                    concat!(
                        include_str!("../web/app.css"),
                        "\n",
                        include_str!("../web/tenants.css"),
                        "\n",
                        include_str!("../web/mandates.css")
                    ),
                )
            }),
        )
        .layer(middleware::from_fn(headers));
    tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    let mut child = tokio::process::Command::new("node")
        .arg("tests/oversight_e2e.mjs")
        .arg(&origin)
        .stdin(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let body = tokio::time::timeout(Duration::from_secs(20), mail.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(body["from"], json!("Harksome <mail@example.invalid>"));
    assert_eq!(body["subject"], json!("Sign in to Harksome"));
    assert!(
        body["html"]
            .as_str()
            .unwrap()
            .contains("Sign in to Harksome")
    );
    let link = body["text"]
        .as_str()
        .unwrap()
        .split_whitespace()
        .find(|s| s.starts_with("http://"))
        .unwrap();
    assert!(link.starts_with(&format!("{origin}/#login=")));
    use tokio::io::AsyncWriteExt;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(link.as_bytes())
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(50), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

#[sqlx::test]
async fn tenant_mailbox_membership_session_isolation(db: PgPool) {
    let l = fixture(&db, "http://127.0.0.1:1").await;
    l.bootstrap(&db).await.unwrap();
    l.bootstrap(&db).await.unwrap();
    assert!(
        l.enrollment(&db, "unknown@example.invalid", None)
            .await
            .unwrap()
            .is_none()
    );
    let code = l
        .enrollment(&db, "new@example.invalid", Some(("New Company", "direct")))
        .await
        .unwrap()
        .unwrap();
    let count =
        || sqlx::query_scalar::<_, i64>("SELECT count(*) FROM organizations").fetch_one(&db);
    assert_eq!(count().await.unwrap(), 1);
    assert!(
        l.enrollment(&db, "new@example.invalid", Some(("Duplicate", "agency")))
            .await
            .unwrap()
            .is_none()
    );
    let (a, b) = tokio::join!(l.redeem_member(&db, &code), l.redeem_member(&db, &code));
    let sessions: Vec<_> = [a.unwrap(), b.unwrap()].into_iter().flatten().collect();
    assert_eq!(sessions.len(), 1);
    assert_eq!(count().await.unwrap(), 2);
    let mut h = HeaderMap::new();
    h.insert(
        header::COOKIE,
        format!("{COOKIE}={}", sessions[0]).parse().unwrap(),
    );
    let current = l.session(&db, &h).await.unwrap().unwrap();
    assert_ne!(current.workspace_id, l.workspace);
    h.insert(
        "x-comet-workspace",
        l.workspace.to_string().parse().unwrap(),
    );
    assert!(tenants::select(&db, current.clone(), &h).await.is_err());
    sqlx::query("UPDATE actors SET enabled=false WHERE id=$1")
        .bind(current.id)
        .execute(&db)
        .await
        .unwrap();
    assert!(l.session(&db, &h).await.unwrap().is_none());
}
