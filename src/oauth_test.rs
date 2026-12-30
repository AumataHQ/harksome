use super::*;
use crate::login::Login;
use axum::http::header;
use reqwest::redirect::Policy;

const TEST_DOMAIN: &str = "comet.example.invalid";
const TEST_ORIGIN: &str = "https://comet.example.invalid";
const TEST_RESOURCE: &str = "https://comet.example.invalid/mcp";
const CLAUDE_CALLBACK: &str = "https://claude.ai/api/mcp/auth_callback";

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

fn no_redirect_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .unwrap()
}

fn sha256_bytes(raw: &str) -> Vec<u8> {
    Sha256::digest(raw.as_bytes()).to_vec()
}

fn pkce_pair() -> (String, String) {
    let verifier = format!("v_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let challenge = s256_challenge(&verifier);
    (verifier, challenge)
}

fn extract_csrf_token(html: &str) -> String {
    let marker = r#"name="csrf_token" value=""#;
    let start = html
        .find(marker)
        .expect("consent form must contain csrf_token input")
        + marker.len();
    let rest = &html[start..];
    let end = rest.find('"').expect("unterminated csrf_token value");
    rest[..end].to_owned()
}

fn query_param(location: &str, key: &str) -> Option<String> {
    let parsed = Url::parse(location).ok()?;
    parsed
        .query_pairs()
        .find_map(|(k, v)| (k == key).then(|| v.into_owned()))
}

struct WorkspaceFixture {
    workspace_id: Uuid,
    owner_id: Uuid,
    write_agent_id: Uuid,
    readonly_agent_id: Uuid,
    disabled_agent_id: Uuid,
    system_agent_id: Uuid,
    login: Login,
    owner_cookie: String,
}

async fn setup_workspace(db: &PgPool) -> WorkspaceFixture {
    let workspace_id: Uuid =
        sqlx::query_scalar("INSERT INTO workspaces(name) VALUES('Acme Sales') RETURNING id")
            .fetch_one(db)
            .await
            .unwrap();
    let owner_id: Uuid = sqlx::query_scalar(
        "INSERT INTO actors(workspace_id, name, key_hash, human, enabled, can_write, can_publish) \
         VALUES($1, 'Owner Alice', $2, true, true, true, true) RETURNING id",
    )
    .bind(workspace_id)
    .bind(sha256_bytes("owner-key-alice"))
    .fetch_one(db)
    .await
    .unwrap();
    let write_agent_id: Uuid = sqlx::query_scalar(
        "INSERT INTO actors(workspace_id, name, key_hash, human, enabled, can_write, can_publish, send_mode, autonomy_mode) \
         VALUES($1, 'Sales Copilot', $2, false, true, true, false, 'deny', 'review') RETURNING id",
    )
    .bind(workspace_id)
    .bind(sha256_bytes("agent-key-write"))
    .fetch_one(db)
    .await
    .unwrap();
    let readonly_agent_id: Uuid = sqlx::query_scalar(
        "INSERT INTO actors(workspace_id, name, key_hash, human, enabled, can_write, can_publish, send_mode, autonomy_mode) \
         VALUES($1, 'Read Analyst', $2, false, true, false, false, 'deny', 'review') RETURNING id",
    )
    .bind(workspace_id)
    .bind(sha256_bytes("agent-key-ro"))
    .fetch_one(db)
    .await
    .unwrap();
    let disabled_agent_id: Uuid = sqlx::query_scalar(
        "INSERT INTO actors(workspace_id, name, key_hash, human, enabled, can_write, can_publish, send_mode, autonomy_mode) \
         VALUES($1, 'Paused Bot', $2, false, false, true, false, 'deny', 'review') RETURNING id",
    )
    .bind(workspace_id)
    .bind(sha256_bytes("agent-key-disabled"))
    .fetch_one(db)
    .await
    .unwrap();
    let system_agent_id: Uuid = sqlx::query_scalar(
        "INSERT INTO actors(workspace_id, name, key_hash, human, enabled, can_write, can_publish, send_mode, autonomy_mode) \
         VALUES($1, 'Delivery Worker', $2, false, true, true, false, 'deny', 'review') RETURNING id",
    )
    .bind(workspace_id)
    .bind(sha256_bytes("agent-key-system"))
    .fetch_one(db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO system_actors(workspace_id, actor_id) VALUES($1, $2)")
        .bind(workspace_id)
        .bind(system_agent_id)
        .execute(db)
        .await
        .unwrap();

    let login = Login::for_testing(workspace_id, owner_id, "owner@example.invalid", TEST_ORIGIN);
    let owner_cookie = login
        .session_cookie_for_testing(db, workspace_id, owner_id, None)
        .await;

    WorkspaceFixture {
        workspace_id,
        owner_id,
        write_agent_id,
        readonly_agent_id,
        disabled_agent_id,
        system_agent_id,
        login,
        owner_cookie,
    }
}

#[allow(clippy::too_many_arguments)]
async fn complete_code_flow(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    client_id: &str,
    redirect_uri: &str,
    requested_scope: &str,
    consent_scope: &str,
    actor_id: Uuid,
) -> (Value, String) {
    let (verifier, challenge) = pkce_pair();
    let state_val = format!("st_{}", Uuid::new_v4().simple());
    let auth_url = Url::parse_with_params(
        &format!("{base}/oauth/authorize"),
        &[
            ("response_type", "code"),
            ("client_id", client_id),
            ("redirect_uri", redirect_uri),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("scope", requested_scope),
            ("resource", TEST_RESOURCE),
            ("state", &state_val),
        ],
    )
    .unwrap();

    let get_resp = client
        .get(auth_url)
        .header("Cookie", cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(get_resp.status(), 200);
    let html = get_resp.text().await.unwrap();
    let csrf = extract_csrf_token(&html);

    let post_resp = client
        .post(format!("{base}/oauth/authorize"))
        .header("Origin", TEST_ORIGIN)
        .header("Sec-Fetch-Site", "same-origin")
        .header("Cookie", cookie)
        .form(&[
            ("csrf_token", csrf.as_str()),
            ("decision", "approve"),
            ("actor_id", &actor_id.to_string()),
            ("scope", consent_scope),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(post_resp.status(), 303);
    assert_eq!(post_resp.headers()["referrer-policy"], "same-origin");
    let location = post_resp.headers()["location"].to_str().unwrap().to_owned();
    assert_eq!(
        query_param(&location, "state").as_deref(),
        Some(state_val.as_str())
    );
    let code = query_param(&location, "code").expect("redirect must carry code");

    let token_resp = client
        .post(format!("{base}/oauth/token"))
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("client_id", client_id),
            ("redirect_uri", redirect_uri),
            ("code_verifier", verifier.as_str()),
            ("resource", TEST_RESOURCE),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(token_resp.status(), 200);
    assert_eq!(
        token_resp.headers()["cache-control"].to_str().unwrap(),
        "no-store"
    );
    let payload: Value = token_resp.json().await.unwrap();
    (payload, code)
}

#[test]
fn discovery_challenge_and_redirect_uri_validation() {
    assert_eq!(
        resource_metadata_url(Some("Comet.Example.Invalid")).as_deref(),
        Some("https://comet.example.invalid/.well-known/oauth-protected-resource/mcp")
    );
    for bad in [
        None,
        Some(""),
        Some("https://a.example"),
        Some("a.example/x"),
        Some("a.example:443"),
        Some("-bad.example"),
    ] {
        assert!(resource_metadata_url(bad).is_none());
        assert!(www_authenticate(bad, None, None).is_none());
    }

    let hdr = www_authenticate(Some(TEST_DOMAIN), None, None).unwrap();
    assert_eq!(
        hdr.to_str().unwrap(),
        r#"Bearer resource_metadata="https://comet.example.invalid/.well-known/oauth-protected-resource/mcp""#
    );
    let err_hdr = www_authenticate(
        Some(TEST_DOMAIN),
        Some("insufficient_scope"),
        Some("mcp:write"),
    )
    .unwrap();
    assert_eq!(
        err_hdr.to_str().unwrap(),
        r#"Bearer resource_metadata="https://comet.example.invalid/.well-known/oauth-protected-resource/mcp", error="insufficient_scope", scope="mcp:write""#
    );
    assert!(www_authenticate(Some(TEST_DOMAIN), Some("bad\"\r\nX: 1"), None).is_none());
    assert!(www_authenticate(Some(TEST_DOMAIN), None, Some("admin")).is_none());

    let unauth = unauthorized_challenge(Some(TEST_DOMAIN), true);
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
    assert!(
        unauth.headers()[header::WWW_AUTHENTICATE]
            .to_str()
            .unwrap()
            .contains(r#"error="invalid_token""#)
    );
    let bare = unauthorized_challenge(None, false);
    assert_eq!(bare.status(), StatusCode::UNAUTHORIZED);
    assert!(!bare.headers().contains_key(header::WWW_AUTHENTICATE));

    let insuf = insufficient_scope_challenge(Some(TEST_DOMAIN), SCOPE_WRITE);
    assert_eq!(insuf.status(), StatusCode::FORBIDDEN);
    assert!(
        insuf.headers()[header::WWW_AUTHENTICATE]
            .to_str()
            .unwrap()
            .contains(r#"error="insufficient_scope""#)
    );

    // Valid redirect URIs (loopback HTTP and public HTTPS).
    for ok in [
        "http://127.0.0.1:54321/callback",
        "http://localhost:6274/oauth/callback",
        "http://[::1]:54321/callback",
        "http://localhost:8080",
        CLAUDE_CALLBACK,
        "https://chatgpt.com/connector_platform_oauth_redirect",
    ] {
        assert!(validate_redirect_uri(ok, TEST_DOMAIN, None).is_ok(), "{ok}");
    }

    // Host allowlist restricts non-loopback HTTPS while preserving loopback HTTP.
    let allow = vec!["claude.ai".to_owned()];
    assert!(validate_redirect_uri(CLAUDE_CALLBACK, TEST_DOMAIN, Some(&allow)).is_ok());
    assert!(validate_redirect_uri("http://127.0.0.1:9999/cb", TEST_DOMAIN, Some(&allow)).is_ok());
    assert!(validate_redirect_uri("https://other.example/cb", TEST_DOMAIN, Some(&allow)).is_err());

    // Rejected dangerous / non-canonical redirect URIs.
    for bad in [
        "http://evil.example/cb",
        "javascript:alert(1)",
        "data:text/html,hi",
        "https://127.0.0.1/cb",
        "https://169.254.169.254/latest",
        "https://comet.example.invalid/callback",
        "https://localhost/cb",
        "https://service.local/cb",
        "https://app.internal/cb",
        "https://user:pass@claude.ai/cb",
        "https://claude.ai/cb#frag",
        "https://claude.ai/cb?x=1",
        "https://claude.ai/../evil",
        "http://127.0.0.1:0/cb",
        "https://claude.ai:443/api/mcp/auth_callback",
    ] {
        assert!(
            validate_redirect_uri(bad, TEST_DOMAIN, None).is_err(),
            "{bad}"
        );
    }

    // RFC 8252 §7.3 loopback HTTP port matching vs exact HTTPS matching.
    for (registered, requested) in [
        (
            "http://127.0.0.1:43123/callback",
            "http://127.0.0.1:59102/callback",
        ),
        (
            "http://localhost:43123/callback",
            "http://localhost:59102/callback",
        ),
        (
            "http://localhost/callback",
            "http://localhost:59102/callback",
        ),
        (
            "http://localhost:43123/callback",
            "http://localhost/callback",
        ),
        ("http://[::1]:43123/callback", "http://[::1]:59102/callback"),
        ("http://127.0.0.1:43123", "http://127.0.0.1:59102"),
        (CLAUDE_CALLBACK, CLAUDE_CALLBACK),
    ] {
        assert!(
            redirect_uri_matches(registered, requested),
            "{registered} should match {requested}"
        );
    }
    for (registered, requested) in [
        (
            "http://localhost:43123/callback",
            "http://127.0.0.1:43123/callback",
        ),
        (
            "http://127.0.0.1:43123/callback",
            "http://127.0.0.1:59102/other",
        ),
        (
            "http://127.0.0.1:43123/callback",
            "http://127.0.0.1:59102/callback/",
        ),
        (
            "http://127.0.0.1:43123/callback",
            "http://127.0.0.1:0/callback",
        ),
        (
            "http://127.0.0.1:43123/callback",
            "http://127.0.0.1:59102/callback?x=1",
        ),
        (
            "http://127.0.0.1:43123/callback",
            "http://127.0.0.1:59102/a/../callback",
        ),
        (
            CLAUDE_CALLBACK,
            "https://claude.ai:8443/api/mcp/auth_callback",
        ),
        (
            "http://127.0.0.1:43123/callback",
            "https://127.0.0.1:43123/callback",
        ),
    ] {
        assert!(
            !redirect_uri_matches(registered, requested),
            "{registered} must not match {requested}"
        );
    }
}

#[sqlx::test]
async fn discovery_endpoints_and_disabled_without_domain(db: PgPool) {
    let client = no_redirect_client();

    let disabled_base = serve(routes(db.clone(), None, None)).await;
    assert_eq!(
        client
            .get(format!(
                "{disabled_base}/.well-known/oauth-protected-resource/mcp"
            ))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );

    let base = serve(routes(db, Some(TEST_DOMAIN), None)).await;
    for path in [
        "/.well-known/oauth-protected-resource",
        "/.well-known/oauth-protected-resource/mcp",
    ] {
        let resp = client.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers()["access-control-allow-origin"], "*");
        assert!(
            !resp
                .headers()
                .contains_key("access-control-allow-credentials")
        );
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["resource"], TEST_RESOURCE);
        assert_eq!(body["authorization_servers"], json!([TEST_ORIGIN]));
        assert_eq!(body["scopes_supported"], json!(["mcp:read", "mcp:write"]));
        assert_eq!(body["bearer_methods_supported"], json!(["header"]));
        assert_eq!(body["resource_name"], "Harksome MCP");
    }

    let as_resp = client
        .get(format!("{base}/.well-known/oauth-authorization-server"))
        .send()
        .await
        .unwrap();
    assert_eq!(as_resp.status(), 200);
    let meta: Value = as_resp.json().await.unwrap();
    assert_eq!(meta["issuer"], TEST_ORIGIN);
    assert_eq!(
        meta["authorization_endpoint"],
        format!("{TEST_ORIGIN}/oauth/authorize")
    );
    assert_eq!(meta["token_endpoint"], format!("{TEST_ORIGIN}/oauth/token"));
    assert_eq!(
        meta["revocation_endpoint"],
        format!("{TEST_ORIGIN}/oauth/revoke")
    );
    assert_eq!(
        meta["registration_endpoint"],
        format!("{TEST_ORIGIN}/oauth/register")
    );
    assert_eq!(meta["code_challenge_methods_supported"], json!(["S256"]));
    assert_eq!(
        meta["token_endpoint_auth_methods_supported"],
        json!(["none"])
    );
    assert_eq!(meta["client_id_metadata_document_supported"], false);
}

#[sqlx::test]
async fn dcr_validation_and_static_public_clients(db: PgPool) {
    let client = no_redirect_client();
    let base = serve(routes_with_allowed_hosts(
        db.clone(),
        Some(TEST_DOMAIN),
        None,
        Some(vec!["claude.ai".to_owned()]),
    ))
    .await;

    // Seeded static public clients for Claude and Codex exist in DB.
    let seeded: Vec<String> = sqlx::query_scalar(
        "SELECT client_id FROM oauth_clients WHERE registration_kind = 'static' ORDER BY client_id",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(seeded, vec!["claude".to_owned(), "codex".to_owned()]);

    // Codex CLI style loopback DCR succeeds (unknown RFC 7591 metadata ignored, no external fetches).
    let reg = client
        .post(format!("{base}/oauth/register"))
        .json(&json!({
            "client_name": "Codex CLI",
            "redirect_uris": ["http://127.0.0.1:43123/callback"],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
            "client_uri": "https://127.0.0.1:1/never-fetched",
            "software_id": "codex-cli"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(reg.status(), 201);
    let body: Value = reg.json().await.unwrap();
    assert!(body["client_id"].as_str().unwrap().starts_with("cmt_cl_"));
    assert_eq!(body["token_endpoint_auth_method"], "none");
    assert_eq!(
        body["grant_types"],
        json!(["authorization_code", "refresh_token"])
    );

    // Reject disallowed HTTPS host, non-loopback HTTP, confidential auth method, implicit grant, unknown scope.
    for (payload, expected_err) in [
        (
            json!({"redirect_uris": ["https://evil.example/cb"]}),
            "invalid_redirect_uri",
        ),
        (
            json!({"redirect_uris": ["http://evil.example/cb"]}),
            "invalid_redirect_uri",
        ),
        (
            json!({"redirect_uris": ["http://127.0.0.1:8000/cb"], "token_endpoint_auth_method": "client_secret_basic"}),
            "invalid_client_metadata",
        ),
        (
            json!({"redirect_uris": ["http://127.0.0.1:8000/cb"], "grant_types": ["implicit"]}),
            "invalid_client_metadata",
        ),
        (
            json!({"redirect_uris": ["http://127.0.0.1:8000/cb"], "response_types": ["token"]}),
            "invalid_client_metadata",
        ),
        (
            json!({"redirect_uris": ["http://127.0.0.1:8000/cb"], "scope": "mcp:read admin"}),
            "invalid_client_metadata",
        ),
    ] {
        let resp = client
            .post(format!("{base}/oauth/register"))
            .json(&payload)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
        let err: Value = resp.json().await.unwrap();
        assert_eq!(err["error"], expected_err);
    }
}

#[sqlx::test]
async fn full_pkce_flow_static_and_dcr_with_audience_and_hashed_storage(db: PgPool) {
    let fx = setup_workspace(&db).await;

    // Also add an unrelated workspace with an agent to confirm strict workspace isolation.
    let other_ws: Uuid =
        sqlx::query_scalar("INSERT INTO workspaces(name) VALUES('Other Co') RETURNING id")
            .fetch_one(&db)
            .await
            .unwrap();
    let other_agent: Uuid = sqlx::query_scalar(
        "INSERT INTO actors(workspace_id, name, key_hash, human, enabled, can_write) \
         VALUES($1, 'Foreign Agent', $2, false, true, true) RETURNING id",
    )
    .bind(other_ws)
    .bind(sha256_bytes("foreign-agent"))
    .fetch_one(&db)
    .await
    .unwrap();

    let base = serve(routes(
        db.clone(),
        Some(TEST_DOMAIN),
        Some(fx.login.clone()),
    ))
    .await;
    let client = no_redirect_client();

    // Unauthenticated GET /oauth/authorize prompts for sign-in and never renders consent form.
    let (_, challenge) = pkce_pair();
    let unauth = client
        .get(
            Url::parse_with_params(
                &format!("{base}/oauth/authorize"),
                &[
                    ("response_type", "code"),
                    ("client_id", "claude"),
                    ("redirect_uri", CLAUDE_CALLBACK),
                    ("code_challenge", &challenge),
                    ("code_challenge_method", "S256"),
                    ("scope", "mcp:read mcp:write"),
                    ("resource", TEST_RESOURCE),
                ],
            )
            .unwrap(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), 200);
    assert!(!unauth.headers().contains_key("access-control-allow-origin"));
    assert_eq!(unauth.headers()["referrer-policy"], "same-origin");
    assert!(
        unauth.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("form-action 'none'")
    );
    let unauth_html = unauth.text().await.unwrap();
    assert!(unauth_html.contains("Sign in to Harksome"));
    assert!(unauth_html.contains("/brand/lockup.svg"));
    assert!(unauth_html.contains("/brand/public-sans.woff2"));
    assert!(!unauth_html.contains("Comet"));
    assert!(!unauth_html.contains("#09664f"));
    assert!(!unauth_html.contains("csrf_token"));

    // Authenticated GET /oauth/authorize renders consent form with only eligible workspace agents.
    let consent_resp = client
        .get(
            Url::parse_with_params(
                &format!("{base}/oauth/authorize"),
                &[
                    ("response_type", "code"),
                    ("client_id", "claude"),
                    ("redirect_uri", CLAUDE_CALLBACK),
                    ("code_challenge", &challenge),
                    ("code_challenge_method", "S256"),
                    ("scope", "mcp:read mcp:write"),
                    ("resource", TEST_RESOURCE),
                ],
            )
            .unwrap(),
        )
        .header("Cookie", &fx.owner_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(consent_resp.status(), 200);
    assert!(
        !consent_resp
            .headers()
            .contains_key("access-control-allow-origin")
    );
    assert_eq!(consent_resp.headers()["x-frame-options"], "DENY");
    assert_eq!(consent_resp.headers()["referrer-policy"], "same-origin");
    assert!(
        consent_resp.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("form-action 'self' https://claude.ai")
    );
    let consent_html = consent_resp.text().await.unwrap();
    assert!(consent_html.contains("/brand/lockup.svg"));
    assert!(consent_html.contains("/brand/public-sans.woff2"));
    assert!(consent_html.contains("#B63310"));
    assert!(!consent_html.contains("Comet"));
    assert!(!consent_html.contains("#09664f"));
    assert!(consent_html.contains("Sales Copilot"));
    assert!(consent_html.contains("Read Analyst"));
    assert!(!consent_html.contains("Paused Bot"));
    assert!(!consent_html.contains("Delivery Worker"));
    assert!(!consent_html.contains("Foreign Agent"));
    assert!(!consent_html.contains(&fx.owner_id.to_string()));
    assert!(!consent_html.contains(&other_agent.to_string()));

    // Complete full flow for static Claude client.
    let (tokens, code) = complete_code_flow(
        &client,
        &base,
        &fx.owner_cookie,
        "claude",
        CLAUDE_CALLBACK,
        "mcp:read mcp:write",
        "mcp:read mcp:write",
        fx.write_agent_id,
    )
    .await;
    let access_token = tokens["access_token"].as_str().unwrap();
    let refresh_token = tokens["refresh_token"].as_str().unwrap();
    assert!(access_token.starts_with(ACCESS_TOKEN_PREFIX));
    assert!(refresh_token.starts_with(REFRESH_TOKEN_PREFIX));
    assert_eq!(tokens["token_type"], "Bearer");
    assert_eq!(tokens["expires_in"], ACCESS_TOKEN_TTL_SECS);
    assert_eq!(tokens["scope"], "mcp:read mcp:write");

    // Raw secrets are never stored in Postgres; only 32-byte hashes are stored.
    let stored_access: i64 =
        sqlx::query_scalar("SELECT count(*) FROM oauth_access_tokens WHERE token_hash = $1")
            .bind(hash_token(access_token))
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(stored_access, 1);
    let raw_leaked: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE detail::text LIKE '%' || $1 || '%' OR detail::text LIKE '%' || $2 || '%'",
    )
    .bind(access_token)
    .bind(refresh_token)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(raw_leaked, 0);

    // Resolve verifies actor identity, exact permissions (no increase), audience, and token type separation.
    let (actor, read_only) = resolve(&db, access_token).await.unwrap().unwrap();
    assert_eq!(actor.id, fx.write_agent_id);
    assert_eq!(actor.workspace_id, fx.workspace_id);
    assert!(!actor.human);
    assert!(actor.can_write);
    assert!(!actor.can_publish);
    assert_eq!(actor.send_mode, "deny");
    assert!(!read_only);

    assert!(
        resolve_for_domain(&db, access_token, Some(TEST_DOMAIN))
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        resolve_for_domain(&db, access_token, Some("other.example.invalid"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        resolve_for_domain(&db, access_token, None)
            .await
            .unwrap()
            .is_none()
    );
    assert!(resolve(&db, refresh_token).await.unwrap().is_none());
    assert!(resolve(&db, &code).await.unwrap().is_none());
    assert!(
        resolve(&db, "cmt_0123456789abcdef")
            .await
            .unwrap()
            .is_none()
    );

    // Complete full flow for dynamically registered Codex loopback client (authorization_code only).
    let dcr_cb = "http://127.0.0.1:41928/callback";
    let reg: Value = client
        .post(format!("{base}/oauth/register"))
        .json(&json!({
            "client_name": "Codex Local",
            "redirect_uris": [dcr_cb],
            "grant_types": ["authorization_code"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let dcr_id = reg["client_id"].as_str().unwrap();
    let (dcr_tokens, _) = complete_code_flow(
        &client,
        &base,
        &fx.owner_cookie,
        dcr_id,
        dcr_cb,
        "mcp:read",
        "mcp:read",
        fx.write_agent_id,
    )
    .await;
    assert!(dcr_tokens.get("refresh_token").is_none());
    let (ro_actor, is_ro) = resolve(&db, dcr_tokens["access_token"].as_str().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(is_ro);
    assert!(!ro_actor.can_write);
}

#[sqlx::test]
async fn scope_narrowing_no_permission_increase_and_live_actor_changes(db: PgPool) {
    let fx = setup_workspace(&db).await;
    let base = serve(routes(
        db.clone(),
        Some(TEST_DOMAIN),
        Some(fx.login.clone()),
    ))
    .await;
    let client = no_redirect_client();

    // 1. Write-capable agent narrowed to mcp:read on consent screen -> read_only=true and clamped Actor.
    let (narrowed, _) = complete_code_flow(
        &client,
        &base,
        &fx.owner_cookie,
        "claude",
        CLAUDE_CALLBACK,
        "mcp:read mcp:write",
        "mcp:read",
        fx.write_agent_id,
    )
    .await;
    assert_eq!(narrowed["scope"], "mcp:read");
    let (clamped, ro) = resolve(&db, narrowed["access_token"].as_str().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(ro);
    assert!(!clamped.can_write);
    assert!(!clamped.can_publish);
    assert_eq!(clamped.send_mode, "deny");

    // 2. Mandate-only agent (no base write/publish/send permission) retains consented mcp:write
    //    so active owner mandates remain reachable while base Actor flags stay un-elevated.
    let (mandate_only, _) = complete_code_flow(
        &client,
        &base,
        &fx.owner_cookie,
        "claude",
        CLAUDE_CALLBACK,
        "mcp:read mcp:write",
        "mcp:read mcp:write",
        fx.readonly_agent_id,
    )
    .await;
    assert_eq!(mandate_only["scope"], "mcp:read mcp:write");
    let mandate_tok = mandate_only["access_token"].as_str().unwrap();
    let mandate_rt = mandate_only["refresh_token"].as_str().unwrap();
    let (mandate_actor, mandate_ro) = resolve(&db, mandate_tok).await.unwrap().unwrap();
    assert!(!mandate_ro);
    assert!(!mandate_actor.can_write);
    assert!(!mandate_actor.can_publish);
    assert_eq!(mandate_actor.send_mode, "deny");

    // Refreshing a mandate-only agent's write-scoped grant keeps mcp:write without elevating base flags.
    let refreshed_mandate_resp = client
        .post(format!("{base}/oauth/token"))
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", mandate_rt),
            ("client_id", "claude"),
            ("resource", TEST_RESOURCE),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(refreshed_mandate_resp.status(), 200);
    let refreshed_mandate: Value = refreshed_mandate_resp.json().await.unwrap();
    assert_eq!(refreshed_mandate["scope"], "mcp:read mcp:write");
    let (refreshed_actor, refreshed_ro) =
        resolve(&db, refreshed_mandate["access_token"].as_str().unwrap())
            .await
            .unwrap()
            .unwrap();
    assert!(!refreshed_ro);
    assert!(!refreshed_actor.can_write);
    assert!(!refreshed_actor.can_publish);
    assert_eq!(refreshed_actor.send_mode, "deny");

    // A token consented read-only remains read-only even if the agent later gains can_write=true.
    let (ro_consented, _) = complete_code_flow(
        &client,
        &base,
        &fx.owner_cookie,
        "claude",
        CLAUDE_CALLBACK,
        "mcp:read mcp:write",
        "mcp:read",
        fx.readonly_agent_id,
    )
    .await;
    assert_eq!(ro_consented["scope"], "mcp:read");
    let ro_tok = ro_consented["access_token"].as_str().unwrap();
    sqlx::query("UPDATE actors SET can_write = true WHERE id = $1")
        .bind(fx.readonly_agent_id)
        .execute(&db)
        .await
        .unwrap();
    let (still_clamped, ro_after) = resolve(&db, ro_tok).await.unwrap().unwrap();
    assert!(ro_after);
    assert!(!still_clamped.can_write);

    // 3. Write-scoped token reflects live permission reductions, disablement, and key rotation.
    let (write_toks, _) = complete_code_flow(
        &client,
        &base,
        &fx.owner_cookie,
        "claude",
        CLAUDE_CALLBACK,
        "mcp:read mcp:write",
        "mcp:read mcp:write",
        fx.write_agent_id,
    )
    .await;
    let write_at = write_toks["access_token"].as_str().unwrap();
    let write_rt = write_toks["refresh_token"].as_str().unwrap();

    sqlx::query("UPDATE actors SET can_write = false WHERE id = $1")
        .bind(fx.write_agent_id)
        .execute(&db)
        .await
        .unwrap();
    let (demoted, now_ro) = resolve(&db, write_at).await.unwrap().unwrap();
    assert!(!demoted.can_write);
    assert!(!now_ro);

    // Disabling the agent immediately revokes access and blocks refresh.
    sqlx::query("UPDATE actors SET enabled = false WHERE id = $1")
        .bind(fx.write_agent_id)
        .execute(&db)
        .await
        .unwrap();
    assert!(resolve(&db, write_at).await.unwrap().is_none());
    let refresh_disabled = client
        .post(format!("{base}/oauth/token"))
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", write_rt),
            ("client_id", "claude"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(refresh_disabled.status(), 400);

    // Re-enabling with a rotated key_hash still rejects old grants.
    sqlx::query("UPDATE actors SET enabled = true, key_hash = $2 WHERE id = $1")
        .bind(fx.write_agent_id)
        .bind(sha256_bytes("rotated-agent-key"))
        .execute(&db)
        .await
        .unwrap();
    assert!(resolve(&db, write_at).await.unwrap().is_none());
}

#[sqlx::test]
async fn csrf_redirect_pkce_replay_role_and_workspace_isolation(db: PgPool) {
    let fx = setup_workspace(&db).await;
    let base = serve(routes(
        db.clone(),
        Some(TEST_DOMAIN),
        Some(fx.login.clone()),
    ))
    .await;
    let client = no_redirect_client();
    let (verifier, challenge) = pkce_pair();

    // Unknown client_id, URL client_id, and mismatched redirect_uri return 400 directly (NO redirect).
    for (cid, redir) in [
        ("unknown-client", CLAUDE_CALLBACK),
        ("https://attacker.example/client.json", CLAUDE_CALLBACK),
        ("claude", "https://claude.ai/api/mcp/auth_callback/extra"),
        ("claude", "https://evil.example/cb"),
    ] {
        let resp = client
            .get(
                Url::parse_with_params(
                    &format!("{base}/oauth/authorize"),
                    &[
                        ("response_type", "code"),
                        ("client_id", cid),
                        ("redirect_uri", redir),
                        ("code_challenge", &challenge),
                        ("code_challenge_method", "S256"),
                    ],
                )
                .unwrap(),
            )
            .header("Cookie", &fx.owner_cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
        assert!(!resp.headers().contains_key("location"));
    }

    // Valid client+redirect with plain PKCE, wrong resource, or unknown scope redirects structured OAuth error.
    for (method, resource, scope, expected_err) in [
        ("plain", TEST_RESOURCE, "mcp:read", "invalid_request"),
        (
            "S256",
            "https://other.example.invalid/mcp",
            "mcp:read",
            "invalid_target",
        ),
        ("S256", TEST_RESOURCE, "mcp:admin", "invalid_scope"),
    ] {
        let resp = client
            .get(
                Url::parse_with_params(
                    &format!("{base}/oauth/authorize"),
                    &[
                        ("response_type", "code"),
                        ("client_id", "claude"),
                        ("redirect_uri", CLAUDE_CALLBACK),
                        ("code_challenge", &challenge),
                        ("code_challenge_method", method),
                        ("resource", resource),
                        ("scope", scope),
                        ("state", "s1"),
                    ],
                )
                .unwrap(),
            )
            .header("Cookie", &fx.owner_cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 302);
        let loc = resp.headers()["location"].to_str().unwrap();
        assert_eq!(query_param(loc, "error").as_deref(), Some(expected_err));
        assert_eq!(query_param(loc, "state").as_deref(), Some("s1"));
    }

    // Helper to obtain a fresh CSRF token.
    let fresh_csrf = || async {
        let resp = client
            .get(
                Url::parse_with_params(
                    &format!("{base}/oauth/authorize"),
                    &[
                        ("response_type", "code"),
                        ("client_id", "claude"),
                        ("redirect_uri", CLAUDE_CALLBACK),
                        ("code_challenge", &challenge),
                        ("code_challenge_method", "S256"),
                        ("scope", "mcp:read mcp:write"),
                        ("resource", TEST_RESOURCE),
                        ("state", "csrf-st"),
                    ],
                )
                .unwrap(),
            )
            .header("Cookie", &fx.owner_cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        extract_csrf_token(&resp.text().await.unwrap())
    };

    // Wrong Origin, missing Origin, cross-site Sec-Fetch-Site, and wrong session cookie are rejected.
    let csrf = fresh_csrf().await;
    for (origin, fetch_site, cookie, expected_status) in [
        (
            Some("https://evil.invalid"),
            Some("same-origin"),
            Some(fx.owner_cookie.as_str()),
            403,
        ),
        (
            None,
            Some("same-origin"),
            Some(fx.owner_cookie.as_str()),
            403,
        ),
        (
            Some(TEST_ORIGIN),
            Some("cross-site"),
            Some(fx.owner_cookie.as_str()),
            403,
        ),
        (Some(TEST_ORIGIN), Some("same-origin"), None, 401),
    ] {
        let mut req = client.post(format!("{base}/oauth/authorize"));
        if let Some(o) = origin {
            req = req.header("Origin", o);
        }
        if let Some(fs) = fetch_site {
            req = req.header("Sec-Fetch-Site", fs);
        }
        if let Some(c) = cookie {
            req = req.header("Cookie", c);
        }
        let resp = req
            .form(&[
                ("csrf_token", csrf.as_str()),
                ("decision", "approve"),
                ("actor_id", &fx.write_agent_id.to_string()),
                ("scope", "mcp:read"),
            ])
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), expected_status);
    }

    // Session-swap CSRF: a different valid session cookie cannot redeem another session's CSRF token.
    let second_cookie = fx
        .login
        .session_cookie_for_testing(&db, fx.workspace_id, fx.owner_id, None)
        .await;
    let swap_resp = client
        .post(format!("{base}/oauth/authorize"))
        .header("Origin", TEST_ORIGIN)
        .header("Sec-Fetch-Site", "same-origin")
        .header("Cookie", &second_cookie)
        .form(&[
            ("csrf_token", csrf.as_str()),
            ("decision", "approve"),
            ("actor_id", &fx.write_agent_id.to_string()),
            ("scope", "mcp:read"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(swap_resp.status(), 403);

    // Concurrent replay of the same valid CSRF token succeeds at most once.
    let submit = || {
        client
            .post(format!("{base}/oauth/authorize"))
            .header("Origin", TEST_ORIGIN)
            .header("Sec-Fetch-Site", "same-origin")
            .header("Cookie", &fx.owner_cookie)
            .form(&[
                ("csrf_token", csrf.as_str()),
                ("decision", "approve"),
                ("actor_id", &fx.write_agent_id.to_string()),
                ("scope", "mcp:read"),
            ])
            .send()
    };
    let (r1, r2) = tokio::join!(submit(), submit());
    let mut statuses = [r1.unwrap().status().as_u16(), r2.unwrap().status().as_u16()];
    statuses.sort();
    assert_eq!(statuses, [303, 403]);

    // Deny decision redirects access_denied and spends the CSRF token.
    let deny_csrf = fresh_csrf().await;
    let deny_resp = client
        .post(format!("{base}/oauth/authorize"))
        .header("Origin", TEST_ORIGIN)
        .header("Sec-Fetch-Site", "same-origin")
        .header("Cookie", &fx.owner_cookie)
        .form(&[("csrf_token", deny_csrf.as_str()), ("decision", "deny")])
        .send()
        .await
        .unwrap();
    assert_eq!(deny_resp.status(), 303);
    let deny_loc = deny_resp.headers()["location"].to_str().unwrap();
    assert_eq!(
        query_param(deny_loc, "error").as_deref(),
        Some("access_denied")
    );
    assert_eq!(query_param(deny_loc, "state").as_deref(), Some("csrf-st"));

    // Owner cannot authorize human, disabled, system, or foreign-workspace actors.
    let foreign_ws: Uuid =
        sqlx::query_scalar("INSERT INTO workspaces(name) VALUES('Foreign') RETURNING id")
            .fetch_one(&db)
            .await
            .unwrap();
    let foreign_actor: Uuid = sqlx::query_scalar(
        "INSERT INTO actors(workspace_id, name, key_hash, human, enabled, can_write) \
         VALUES($1, 'Foreign Bot', $2, false, true, true) RETURNING id",
    )
    .bind(foreign_ws)
    .bind(sha256_bytes("foreign-bot-2"))
    .fetch_one(&db)
    .await
    .unwrap();
    for forbidden_target in [
        fx.owner_id,
        fx.disabled_agent_id,
        fx.system_agent_id,
        foreign_actor,
    ] {
        let target_csrf = fresh_csrf().await;
        let resp = client
            .post(format!("{base}/oauth/authorize"))
            .header("Origin", TEST_ORIGIN)
            .header("Sec-Fetch-Site", "same-origin")
            .header("Cookie", &fx.owner_cookie)
            .form(&[
                ("csrf_token", target_csrf.as_str()),
                ("decision", "approve"),
                ("actor_id", &forbidden_target.to_string()),
                ("scope", "mcp:read"),
            ])
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);
    }

    // Organization non-admin roles (viewer/operator/approver) are blocked from consenting.
    let org_id: Uuid = sqlx::query_scalar(
        "INSERT INTO organizations(name, kind, owner_email, plan, status, trial_ends_at) \
         VALUES('Org Co', 'direct', 'owner@example.invalid', 'starter', 'active', NULL) RETURNING id",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query("UPDATE workspaces SET organization_id = $1 WHERE id = $2")
        .bind(org_id)
        .bind(fx.workspace_id)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO workspace_members(workspace_id, actor_id, email, role) VALUES($1, $2, 'owner@example.invalid', 'owner')",
    )
    .bind(fx.workspace_id)
    .bind(fx.owner_id)
    .execute(&db)
    .await
    .unwrap();
    let viewer_id: Uuid = sqlx::query_scalar(
        "INSERT INTO actors(workspace_id, name, key_hash, human, enabled) \
         VALUES($1, 'Viewer Bob', $2, true, true) RETURNING id",
    )
    .bind(fx.workspace_id)
    .bind(sha256_bytes("viewer-bob"))
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO workspace_members(workspace_id, actor_id, email, role) VALUES($1, $2, 'viewer@example.invalid', 'viewer')",
    )
    .bind(fx.workspace_id)
    .bind(viewer_id)
    .execute(&db)
    .await
    .unwrap();
    let viewer_cookie = fx
        .login
        .session_cookie_for_testing(
            &db,
            fx.workspace_id,
            viewer_id,
            Some("viewer@example.invalid"),
        )
        .await;
    let viewer_resp = client
        .get(
            Url::parse_with_params(
                &format!("{base}/oauth/authorize"),
                &[
                    ("response_type", "code"),
                    ("client_id", "claude"),
                    ("redirect_uri", CLAUDE_CALLBACK),
                    ("code_challenge", &challenge),
                    ("code_challenge_method", "S256"),
                ],
            )
            .unwrap(),
        )
        .header("Cookie", &viewer_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(viewer_resp.status(), 403);

    // Wrong PKCE verifier fails exchange and burns the authorization code.
    let bad_pkce_csrf = fresh_csrf().await;
    let approve = client
        .post(format!("{base}/oauth/authorize"))
        .header("Origin", TEST_ORIGIN)
        .header("Sec-Fetch-Site", "same-origin")
        .header("Cookie", &fx.owner_cookie)
        .form(&[
            ("csrf_token", bad_pkce_csrf.as_str()),
            ("decision", "approve"),
            ("actor_id", &fx.write_agent_id.to_string()),
            ("scope", "mcp:read"),
        ])
        .send()
        .await
        .unwrap();
    let burned_code = query_param(approve.headers()["location"].to_str().unwrap(), "code").unwrap();
    let wrong_verifier = format!(
        "wrong_{}{}",
        Uuid::new_v4().simple(),
        Uuid::new_v4().simple()
    );
    let bad_exchange = client
        .post(format!("{base}/oauth/token"))
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", burned_code.as_str()),
            ("client_id", "claude"),
            ("redirect_uri", CLAUDE_CALLBACK),
            ("code_verifier", wrong_verifier.as_str()),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(bad_exchange.status(), 400);
    // Subsequent attempt even with the right verifier fails because the code was burned.
    let retry_burned = client
        .post(format!("{base}/oauth/token"))
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", burned_code.as_str()),
            ("client_id", "claude"),
            ("redirect_uri", CLAUDE_CALLBACK),
            ("code_verifier", verifier.as_str()),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(retry_burned.status(), 400);

    // Replaying an already-exchanged authorization code revokes the issued grant family.
    let (good_tokens, used_code) = complete_code_flow(
        &client,
        &base,
        &fx.owner_cookie,
        "claude",
        CLAUDE_CALLBACK,
        "mcp:read",
        "mcp:read",
        fx.write_agent_id,
    )
    .await;
    let issued_at = good_tokens["access_token"].as_str().unwrap();
    assert!(resolve(&db, issued_at).await.unwrap().is_some());
    let replay = client
        .post(format!("{base}/oauth/token"))
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", used_code.as_str()),
            ("client_id", "claude"),
            ("redirect_uri", CLAUDE_CALLBACK),
            ("code_verifier", verifier.as_str()),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(replay.status(), 400);
    assert!(resolve(&db, issued_at).await.unwrap().is_none());

    // Expired access tokens no longer resolve.
    let (exp_tokens, _) = complete_code_flow(
        &client,
        &base,
        &fx.owner_cookie,
        "claude",
        CLAUDE_CALLBACK,
        "mcp:read",
        "mcp:read",
        fx.write_agent_id,
    )
    .await;
    let exp_at = exp_tokens["access_token"].as_str().unwrap();
    sqlx::query(
        "UPDATE oauth_access_tokens \
         SET created_at = now() - interval '2 hours', expires_at = now() - interval '1 hour' \
         WHERE token_hash = $1",
    )
    .bind(hash_token(exp_at))
    .execute(&db)
    .await
    .unwrap();
    assert!(resolve(&db, exp_at).await.unwrap().is_none());
}

#[sqlx::test]
async fn refresh_rotation_reuse_detection_and_revocation_routes(db: PgPool) {
    let fx = setup_workspace(&db).await;
    let base = serve(routes(
        db.clone(),
        Some(TEST_DOMAIN),
        Some(fx.login.clone()),
    ))
    .await;
    let client = no_redirect_client();

    // 1. Refresh rotation, scope downscoping, scope widening refusal, and reuse revocation.
    let (initial, _) = complete_code_flow(
        &client,
        &base,
        &fx.owner_cookie,
        "claude",
        CLAUDE_CALLBACK,
        "mcp:read mcp:write",
        "mcp:read mcp:write",
        fx.write_agent_id,
    )
    .await;
    let rt1 = initial["refresh_token"].as_str().unwrap().to_owned();

    // Wrong resource on refresh is rejected with invalid_target.
    let bad_aud = client
        .post(format!("{base}/oauth/token"))
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", rt1.as_str()),
            ("client_id", "claude"),
            ("resource", "https://other.example.invalid/mcp"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(bad_aud.status(), 400);
    assert_eq!(
        bad_aud.json::<Value>().await.unwrap()["error"],
        "invalid_target"
    );

    // Rotate rt1 -> rt2 while narrowing scope to mcp:read.
    let rot_resp = client
        .post(format!("{base}/oauth/token"))
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", rt1.as_str()),
            ("client_id", "claude"),
            ("scope", "mcp:read"),
            ("resource", TEST_RESOURCE),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(rot_resp.status(), 200);
    let rot_body: Value = rot_resp.json().await.unwrap();
    assert_eq!(rot_body["scope"], "mcp:read");
    let at2 = rot_body["access_token"].as_str().unwrap().to_owned();
    let rt2 = rot_body["refresh_token"].as_str().unwrap().to_owned();
    assert_ne!(rt1, rt2);
    let (_, is_ro) = resolve(&db, &at2).await.unwrap().unwrap();
    assert!(is_ro);

    // Replaying already-rotated rt1 revokes the whole grant family (at2 and rt2 both die).
    let reuse = client
        .post(format!("{base}/oauth/token"))
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", rt1.as_str()),
            ("client_id", "claude"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(reuse.status(), 400);
    assert_eq!(
        reuse.json::<Value>().await.unwrap()["error"],
        "invalid_grant"
    );
    assert!(resolve(&db, &at2).await.unwrap().is_none());
    let rt2_dead = client
        .post(format!("{base}/oauth/token"))
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", rt2.as_str()),
            ("client_id", "claude"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(rt2_dead.status(), 400);

    // Widening scope on a read-only grant is refused with invalid_scope.
    let (ro_grant, _) = complete_code_flow(
        &client,
        &base,
        &fx.owner_cookie,
        "claude",
        CLAUDE_CALLBACK,
        "mcp:read",
        "mcp:read",
        fx.write_agent_id,
    )
    .await;
    let widen = client
        .post(format!("{base}/oauth/token"))
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", ro_grant["refresh_token"].as_str().unwrap()),
            ("client_id", "claude"),
            ("scope", "mcp:read mcp:write"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(widen.status(), 400);
    assert_eq!(
        widen.json::<Value>().await.unwrap()["error"],
        "invalid_scope"
    );

    // 2. RFC 7009 POST /oauth/revoke: client isolation, access revocation, refresh family revocation.
    let (rev_set, _) = complete_code_flow(
        &client,
        &base,
        &fx.owner_cookie,
        "claude",
        CLAUDE_CALLBACK,
        "mcp:read mcp:write",
        "mcp:read mcp:write",
        fx.write_agent_id,
    )
    .await;
    let rev_at = rev_set["access_token"].as_str().unwrap();
    let rev_rt = rev_set["refresh_token"].as_str().unwrap();

    // Foreign client_id gets 200 without revoking Claude's token.
    let foreign_rev = client
        .post(format!("{base}/oauth/revoke"))
        .form(&[("token", rev_at), ("client_id", "codex")])
        .send()
        .await
        .unwrap();
    assert_eq!(foreign_rev.status(), 200);
    assert!(resolve(&db, rev_at).await.unwrap().is_some());

    // Revoking refresh token kills both access token and refresh token.
    let revoke_rt = client
        .post(format!("{base}/oauth/revoke"))
        .form(&[
            ("token", rev_rt),
            ("token_type_hint", "refresh_token"),
            ("client_id", "claude"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(revoke_rt.status(), 200);
    assert!(resolve(&db, rev_at).await.unwrap().is_none());

    // Unknown token still returns 200 OK (no token oracle).
    assert_eq!(
        client
            .post(format!("{base}/oauth/revoke"))
            .form(&[(
                "token",
                "cmt_oa_0000000000000000000000000000000000000000000000000000000000000000"
            )])
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    // 3. Same-origin owner console GET /oauth/grants + POST /oauth/grants/revoke.
    let (owner_set, _) = complete_code_flow(
        &client,
        &base,
        &fx.owner_cookie,
        "claude",
        CLAUDE_CALLBACK,
        "mcp:read mcp:write",
        "mcp:read mcp:write",
        fx.write_agent_id,
    )
    .await;
    let owner_at = owner_set["access_token"].as_str().unwrap();

    // Reject missing console header or cross-origin POST.
    assert_eq!(
        client
            .get(format!("{base}/oauth/grants"))
            .header("Cookie", &fx.owner_cookie)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    let listed: Value = client
        .get(format!("{base}/oauth/grants"))
        .header("X-Comet-Console", "1")
        .header("Cookie", &fx.owner_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let active_grant_id = listed["grants"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["revoked_at"].is_null())
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();

    assert_eq!(
        client
            .post(format!("{base}/oauth/grants/revoke"))
            .header("X-Comet-Console", "1")
            .header("Origin", "https://evil.invalid")
            .header("Cookie", &fx.owner_cookie)
            .json(&json!({"grant_id": active_grant_id}))
            .send()
            .await
            .unwrap()
            .status(),
        403
    );

    let revoked: Value = client
        .post(format!("{base}/oauth/grants/revoke"))
        .header("X-Comet-Console", "1")
        .header("Origin", TEST_ORIGIN)
        .header("Sec-Fetch-Site", "same-origin")
        .header("Cookie", &fx.owner_cookie)
        .json(&json!({"grant_id": active_grant_id}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(revoked["revoked_grants"], 1);
    assert!(resolve(&db, owner_at).await.unwrap().is_none());
}

#[sqlx::test]
async fn loopback_http_ignores_port_but_binds_exact_uri_to_code(db: PgPool) {
    let fx = setup_workspace(&db).await;
    let base = serve(routes(
        db.clone(),
        Some(TEST_DOMAIN),
        Some(fx.login.clone()),
    ))
    .await;
    let client = no_redirect_client();

    let registered_localhost = "http://localhost:43123/callback";
    let registered_ipv4 = "http://127.0.0.1:43123/callback";
    let reg: Value = client
        .post(format!("{base}/oauth/register"))
        .json(&json!({
            "client_name": "Claude Code",
            "redirect_uris": [registered_localhost, registered_ipv4],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let client_id = reg["client_id"].as_str().unwrap();

    // Reconnecting on a different ephemeral localhost port succeeds through consent and redirect.
    let new_localhost_cb = "http://localhost:59124/callback";
    let (verifier, challenge) = pkce_pair();
    let get_resp = client
        .get(
            Url::parse_with_params(
                &format!("{base}/oauth/authorize"),
                &[
                    ("response_type", "code"),
                    ("client_id", client_id),
                    ("redirect_uri", new_localhost_cb),
                    ("code_challenge", &challenge),
                    ("code_challenge_method", "S256"),
                    ("scope", "mcp:read"),
                    ("resource", TEST_RESOURCE),
                    ("state", "reconn-1"),
                ],
            )
            .unwrap(),
        )
        .header("Cookie", &fx.owner_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(get_resp.status(), 200);
    assert!(
        get_resp.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("form-action 'self' http://localhost:59124")
    );
    let csrf = extract_csrf_token(&get_resp.text().await.unwrap());

    let post_resp = client
        .post(format!("{base}/oauth/authorize"))
        .header("Origin", TEST_ORIGIN)
        .header("Sec-Fetch-Site", "same-origin")
        .header("Cookie", &fx.owner_cookie)
        .form(&[
            ("csrf_token", csrf.as_str()),
            ("decision", "approve"),
            ("actor_id", &fx.write_agent_id.to_string()),
            ("scope", "mcp:read"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(post_resp.status(), 303);
    let loc = post_resp.headers()["location"].to_str().unwrap();
    assert!(loc.starts_with(&format!("{new_localhost_cb}?")));
    let code = query_param(loc, "code").unwrap();

    // Exchanging with the originally registered port (instead of the exact requested port) fails.
    let mismatch_exchange = client
        .post(format!("{base}/oauth/token"))
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("client_id", client_id),
            ("redirect_uri", registered_localhost),
            ("code_verifier", verifier.as_str()),
            ("resource", TEST_RESOURCE),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(mismatch_exchange.status(), 400);
    assert_eq!(
        mismatch_exchange.json::<Value>().await.unwrap()["error"],
        "invalid_grant"
    );

    // Full flow on a different 127.0.0.1 port succeeds when the exact requested URI is presented.
    let new_ipv4_cb = "http://127.0.0.1:59999/callback";
    let (tokens, _) = complete_code_flow(
        &client,
        &base,
        &fx.owner_cookie,
        client_id,
        new_ipv4_cb,
        "mcp:read mcp:write",
        "mcp:read mcp:write",
        fx.write_agent_id,
    )
    .await;
    assert!(
        resolve(&db, tokens["access_token"].as_str().unwrap())
            .await
            .unwrap()
            .is_some()
    );

    // Wrong host, wrong path, and HTTPS port changes remain rejected with 400 (no redirect).
    for (cid, bad_redir) in [
        (client_id, "http://[::1]:59999/callback"),
        (client_id, "http://localhost:59999/other"),
        (client_id, "http://127.0.0.1:0/callback"),
        ("claude", "https://claude.ai:8443/api/mcp/auth_callback"),
    ] {
        let resp = client
            .get(
                Url::parse_with_params(
                    &format!("{base}/oauth/authorize"),
                    &[
                        ("response_type", "code"),
                        ("client_id", cid),
                        ("redirect_uri", bad_redir),
                        ("code_challenge", &challenge),
                        ("code_challenge_method", "S256"),
                    ],
                )
                .unwrap(),
            )
            .header("Cookie", &fx.owner_cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "{cid} / {bad_redir}");
        assert!(!resp.headers().contains_key("location"));
    }
}

#[sqlx::test]
async fn agency_owner_workspace_picker_and_post_reverification(db: PgPool) {
    let org_id: Uuid = sqlx::query_scalar(
        "INSERT INTO organizations(name, kind, owner_email, plan, status, trial_ends_at) \
         VALUES('Agency Co', 'agency', 'alice@agency.invalid', 'agency', 'active', NULL) RETURNING id",
    )
    .fetch_one(&db)
    .await
    .unwrap();

    let home_ws: Uuid = sqlx::query_scalar(
        "INSERT INTO workspaces(name, organization_id) VALUES('Agency Home', $1) RETURNING id",
    )
    .bind(org_id)
    .fetch_one(&db)
    .await
    .unwrap();
    let client_ws: Uuid = sqlx::query_scalar(
        "INSERT INTO workspaces(name, organization_id) VALUES('Client Alpha', $1) RETURNING id",
    )
    .bind(org_id)
    .fetch_one(&db)
    .await
    .unwrap();
    let viewer_ws: Uuid = sqlx::query_scalar(
        "INSERT INTO workspaces(name, organization_id) VALUES('Viewer Only WS', $1) RETURNING id",
    )
    .bind(org_id)
    .fetch_one(&db)
    .await
    .unwrap();
    let foreign_ws: Uuid =
        sqlx::query_scalar("INSERT INTO workspaces(name) VALUES('Foreign Tenant') RETURNING id")
            .fetch_one(&db)
            .await
            .unwrap();

    let home_owner: Uuid = sqlx::query_scalar(
        "INSERT INTO actors(workspace_id, name, key_hash, human, enabled, can_write, can_publish) \
         VALUES($1, 'Alice Home', $2, true, true, true, true) RETURNING id",
    )
    .bind(home_ws)
    .bind(sha256_bytes("agency-alice-home"))
    .fetch_one(&db)
    .await
    .unwrap();
    let client_owner: Uuid = sqlx::query_scalar(
        "INSERT INTO actors(workspace_id, name, key_hash, human, enabled, can_write, can_publish) \
         VALUES($1, 'Alice Client', $2, true, true, true, true) RETURNING id",
    )
    .bind(client_ws)
    .bind(sha256_bytes("agency-alice-client"))
    .fetch_one(&db)
    .await
    .unwrap();
    let viewer_actor: Uuid = sqlx::query_scalar(
        "INSERT INTO actors(workspace_id, name, key_hash, human, enabled) \
         VALUES($1, 'Alice Viewer', $2, true, true) RETURNING id",
    )
    .bind(viewer_ws)
    .bind(sha256_bytes("agency-alice-viewer"))
    .fetch_one(&db)
    .await
    .unwrap();

    for (ws, actor, role) in [
        (home_ws, home_owner, "owner"),
        (client_ws, client_owner, "owner"),
        (viewer_ws, viewer_actor, "viewer"),
    ] {
        sqlx::query(
            "INSERT INTO workspace_members(workspace_id, actor_id, email, role) \
             VALUES($1, $2, 'alice@agency.invalid', $3)",
        )
        .bind(ws)
        .bind(actor)
        .bind(role)
        .execute(&db)
        .await
        .unwrap();
    }

    let home_agent: Uuid = sqlx::query_scalar(
        "INSERT INTO actors(workspace_id, name, key_hash, human, enabled, can_write) \
         VALUES($1, 'Home Bot', $2, false, true, true) RETURNING id",
    )
    .bind(home_ws)
    .bind(sha256_bytes("agency-home-bot"))
    .fetch_one(&db)
    .await
    .unwrap();
    let client_agent: Uuid = sqlx::query_scalar(
        "INSERT INTO actors(workspace_id, name, key_hash, human, enabled, can_write) \
         VALUES($1, 'Client Bot', $2, false, true, true) RETURNING id",
    )
    .bind(client_ws)
    .bind(sha256_bytes("agency-client-bot"))
    .fetch_one(&db)
    .await
    .unwrap();
    let linked_target: Uuid = sqlx::query_scalar(
        "INSERT INTO actors(workspace_id, name, key_hash, human, enabled, can_write) \
         VALUES($1, 'Linked Target Bot', $2, false, true, false) RETURNING id",
    )
    .bind(client_ws)
    .bind(sha256_bytes("agency-linked-target"))
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO agency_agent_links(organization_id, source_workspace_id, source_actor_id, target_workspace_id, target_actor_id, owner_email) \
         VALUES($1, $2, $3, $4, $5, 'alice@agency.invalid')",
    )
    .bind(org_id)
    .bind(home_ws)
    .bind(home_agent)
    .bind(client_ws)
    .bind(linked_target)
    .execute(&db)
    .await
    .unwrap();

    let login = Login::for_testing(home_ws, home_owner, "alice@agency.invalid", TEST_ORIGIN);
    let cookie = login
        .session_cookie_for_testing(&db, home_ws, home_owner, Some("alice@agency.invalid"))
        .await;
    let base = serve(routes(db.clone(), Some(TEST_DOMAIN), Some(login))).await;
    let client = no_redirect_client();
    let (verifier, challenge) = pkce_pair();

    // Default GET shows home workspace and lists only owner/admin workspaces in picker.
    let home_get = client
        .get(
            Url::parse_with_params(
                &format!("{base}/oauth/authorize"),
                &[
                    ("response_type", "code"),
                    ("client_id", "claude"),
                    ("redirect_uri", CLAUDE_CALLBACK),
                    ("code_challenge", &challenge),
                    ("code_challenge_method", "S256"),
                    ("scope", "mcp:read mcp:write"),
                    ("resource", TEST_RESOURCE),
                ],
            )
            .unwrap(),
        )
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(home_get.status(), 200);
    let home_html = home_get.text().await.unwrap();
    let home_csrf = extract_csrf_token(&home_html);
    assert!(home_html.contains("Agency Home"));
    assert!(home_html.contains("Client Alpha"));
    assert!(home_html.contains("Home Bot"));
    assert!(!home_html.contains("Client Bot"));
    assert!(!home_html.contains("Viewer Only WS"));
    assert!(!home_html.contains("Foreign Tenant"));

    // Selecting an unauthorized workspace or malformed workspace_id is rejected.
    for (ws_param, expected) in [
        (viewer_ws.to_string(), 403),
        (foreign_ws.to_string(), 403),
        ("not-a-uuid".to_owned(), 400),
    ] {
        let resp = client
            .get(
                Url::parse_with_params(
                    &format!("{base}/oauth/authorize"),
                    &[
                        ("response_type", "code"),
                        ("client_id", "claude"),
                        ("redirect_uri", CLAUDE_CALLBACK),
                        ("code_challenge", &challenge),
                        ("code_challenge_method", "S256"),
                        ("workspace_id", ws_param.as_str()),
                    ],
                )
                .unwrap(),
            )
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), expected, "{ws_param}");
    }

    // Tampering with workspace_id on POST against a home-bound CSRF token is rejected.
    let client_ws_str = client_ws.to_string();
    let client_agent_str = client_agent.to_string();
    let tamper_resp = client
        .post(format!("{base}/oauth/authorize"))
        .header("Origin", TEST_ORIGIN)
        .header("Sec-Fetch-Site", "same-origin")
        .header("Cookie", &cookie)
        .form(&[
            ("csrf_token", home_csrf.as_str()),
            ("workspace_id", client_ws_str.as_str()),
            ("decision", "approve"),
            ("actor_id", client_agent_str.as_str()),
            ("scope", "mcp:read"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(tamper_resp.status(), 403);

    // Selecting Client Alpha binds the consent row to (client_ws, client_owner) and excludes linked agents.
    let client_get = client
        .get(
            Url::parse_with_params(
                &format!("{base}/oauth/authorize"),
                &[
                    ("response_type", "code"),
                    ("client_id", "claude"),
                    ("redirect_uri", CLAUDE_CALLBACK),
                    ("code_challenge", &challenge),
                    ("code_challenge_method", "S256"),
                    ("scope", "mcp:read mcp:write"),
                    ("resource", TEST_RESOURCE),
                    ("state", "ws-client"),
                    ("workspace_id", client_ws_str.as_str()),
                ],
            )
            .unwrap(),
        )
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(client_get.status(), 200);
    let client_html = client_get.text().await.unwrap();
    let client_csrf = extract_csrf_token(&client_html);
    assert!(client_html.contains("Client Bot"));
    assert!(!client_html.contains("Home Bot"));
    assert!(!client_html.contains("Linked Target Bot"));

    let bound_owner: (Uuid, Uuid) = sqlx::query_as(
        "SELECT owner_workspace_id, owner_actor_id FROM oauth_consent_requests WHERE csrf_hash = $1",
    )
    .bind(hash_token(&client_csrf))
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(bound_owner, (client_ws, client_owner));

    let client_post = client
        .post(format!("{base}/oauth/authorize"))
        .header("Origin", TEST_ORIGIN)
        .header("Sec-Fetch-Site", "same-origin")
        .header("Cookie", &cookie)
        .form(&[
            ("csrf_token", client_csrf.as_str()),
            ("workspace_id", client_ws_str.as_str()),
            ("decision", "approve"),
            ("actor_id", client_agent_str.as_str()),
            ("scope", "mcp:read mcp:write"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(client_post.status(), 303);
    let code = query_param(client_post.headers()["location"].to_str().unwrap(), "code").unwrap();

    let token_resp = client
        .post(format!("{base}/oauth/token"))
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("client_id", "claude"),
            ("redirect_uri", CLAUDE_CALLBACK),
            ("code_verifier", verifier.as_str()),
            ("resource", TEST_RESOURCE),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(token_resp.status(), 200);
    let tokens: Value = token_resp.json().await.unwrap();
    let access_token = tokens["access_token"].as_str().unwrap();

    // Token resolves directly to the client workspace's agent and appears in client workspace grant listing.
    let (resolved_actor, read_only) = resolve(&db, access_token).await.unwrap().unwrap();
    assert_eq!(resolved_actor.workspace_id, client_ws);
    assert_eq!(resolved_actor.id, client_agent);
    assert!(!read_only);

    let home_grants: Value = client
        .get(format!("{base}/oauth/grants"))
        .header("X-Comet-Console", "1")
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(home_grants["grants"].as_array().unwrap().is_empty());

    let client_grants: Value = client
        .get(format!("{base}/oauth/grants"))
        .header("X-Comet-Console", "1")
        .header("X-Comet-Workspace", client_ws_str.as_str())
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let grant_id = client_grants["grants"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(client_grants["grants"][0]["actor_id"], json!(client_agent));

    let revoke_resp: Value = client
        .post(format!("{base}/oauth/grants/revoke"))
        .header("X-Comet-Console", "1")
        .header("X-Comet-Workspace", client_ws_str.as_str())
        .header("Origin", TEST_ORIGIN)
        .header("Sec-Fetch-Site", "same-origin")
        .header("Cookie", &cookie)
        .json(&json!({"grant_id": grant_id}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(revoke_resp["revoked_grants"], 1);
    assert!(resolve(&db, access_token).await.unwrap().is_none());

    // Role demotion between GET and POST blocks consent completion on POST recheck.
    let pre_demote_get = client
        .get(
            Url::parse_with_params(
                &format!("{base}/oauth/authorize"),
                &[
                    ("response_type", "code"),
                    ("client_id", "claude"),
                    ("redirect_uri", CLAUDE_CALLBACK),
                    ("code_challenge", &challenge),
                    ("code_challenge_method", "S256"),
                    ("workspace_id", client_ws_str.as_str()),
                ],
            )
            .unwrap(),
        )
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(pre_demote_get.status(), 200);
    let pre_demote_csrf = extract_csrf_token(&pre_demote_get.text().await.unwrap());

    sqlx::query(
        "UPDATE workspace_members SET role = 'viewer' WHERE workspace_id = $1 AND actor_id = $2",
    )
    .bind(client_ws)
    .bind(client_owner)
    .execute(&db)
    .await
    .unwrap();

    let post_demote = client
        .post(format!("{base}/oauth/authorize"))
        .header("Origin", TEST_ORIGIN)
        .header("Sec-Fetch-Site", "same-origin")
        .header("Cookie", &cookie)
        .form(&[
            ("csrf_token", pre_demote_csrf.as_str()),
            ("workspace_id", client_ws_str.as_str()),
            ("decision", "approve"),
            ("actor_id", client_agent_str.as_str()),
            ("scope", "mcp:read"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(post_demote.status(), 403);
}

#[sqlx::test]
async fn failed_audit_writes_abort_without_false_success(db: PgPool) {
    let fx = setup_workspace(&db).await;
    let base = serve(routes(
        db.clone(),
        Some(TEST_DOMAIN),
        Some(fx.login.clone()),
    ))
    .await;
    let client = no_redirect_client();

    // Prepare two active grants before injecting audit failures.
    let (grant_one, _) = complete_code_flow(
        &client,
        &base,
        &fx.owner_cookie,
        "claude",
        CLAUDE_CALLBACK,
        "mcp:read mcp:write",
        "mcp:read mcp:write",
        fx.write_agent_id,
    )
    .await;
    let at1 = grant_one["access_token"].as_str().unwrap().to_owned();
    let rt1 = grant_one["refresh_token"].as_str().unwrap().to_owned();

    let (grant_two, _) = complete_code_flow(
        &client,
        &base,
        &fx.owner_cookie,
        "claude",
        CLAUDE_CALLBACK,
        "mcp:read",
        "mcp:read",
        fx.write_agent_id,
    )
    .await;
    let at2 = grant_two["access_token"].as_str().unwrap().to_owned();

    let listed: Value = client
        .get(format!("{base}/oauth/grants"))
        .header("X-Comet-Console", "1")
        .header("Cookie", &fx.owner_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let grant_two_id = listed["grants"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["scope"] == "mcp:read")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Also prepare a fresh unexchanged authorization code.
    let (verifier, challenge) = pkce_pair();
    let get_resp = client
        .get(
            Url::parse_with_params(
                &format!("{base}/oauth/authorize"),
                &[
                    ("response_type", "code"),
                    ("client_id", "claude"),
                    ("redirect_uri", CLAUDE_CALLBACK),
                    ("code_challenge", &challenge),
                    ("code_challenge_method", "S256"),
                    ("scope", "mcp:read"),
                    ("resource", TEST_RESOURCE),
                ],
            )
            .unwrap(),
        )
        .header("Cookie", &fx.owner_cookie)
        .send()
        .await
        .unwrap();
    let csrf = extract_csrf_token(&get_resp.text().await.unwrap());
    let post_resp = client
        .post(format!("{base}/oauth/authorize"))
        .header("Origin", TEST_ORIGIN)
        .header("Sec-Fetch-Site", "same-origin")
        .header("Cookie", &fx.owner_cookie)
        .form(&[
            ("csrf_token", csrf.as_str()),
            ("decision", "approve"),
            ("actor_id", &fx.write_agent_id.to_string()),
            ("scope", "mcp:read"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(post_resp.status(), 303);
    let pending_code =
        query_param(post_resp.headers()["location"].to_str().unwrap(), "code").unwrap();

    // Simulate a failing audit insert on events inside this isolated test database.
    sqlx::query(
        r#"CREATE FUNCTION fail_oauth_audit() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN
               IF NEW.kind IN ('oauth.granted', 'oauth.revoked') THEN
                   RAISE EXCEPTION 'simulated audit write failure';
               END IF;
               RETURN NEW;
           END;
           $$"#,
    )
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER trg_fail_oauth_audit \
         BEFORE INSERT ON events FOR EACH ROW EXECUTE FUNCTION fail_oauth_audit()",
    )
    .execute(&db)
    .await
    .unwrap();

    let grants_before: i64 = sqlx::query_scalar("SELECT count(*) FROM oauth_grants")
        .fetch_one(&db)
        .await
        .unwrap();

    // 1. Authorization code exchange returns 503 instead of 200 with unsaved tokens.
    let exchange_fail = client
        .post(format!("{base}/oauth/token"))
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", pending_code.as_str()),
            ("client_id", "claude"),
            ("redirect_uri", CLAUDE_CALLBACK),
            ("code_verifier", verifier.as_str()),
            ("resource", TEST_RESOURCE),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(exchange_fail.status(), 503);
    assert_eq!(
        exchange_fail.json::<Value>().await.unwrap()["error"],
        "server_error"
    );
    let grants_after: i64 = sqlx::query_scalar("SELECT count(*) FROM oauth_grants")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(grants_after, grants_before);

    // 2. Access-token revocation returns 503 instead of false 200.
    let revoke_at_fail = client
        .post(format!("{base}/oauth/revoke"))
        .form(&[("token", at1.as_str()), ("client_id", "claude")])
        .send()
        .await
        .unwrap();
    assert_eq!(revoke_at_fail.status(), 503);
    assert!(resolve(&db, &at1).await.unwrap().is_some());

    // 3. Refresh-token family revocation returns 503 instead of false 200.
    let revoke_rt_fail = client
        .post(format!("{base}/oauth/revoke"))
        .form(&[("token", rt1.as_str()), ("client_id", "claude")])
        .send()
        .await
        .unwrap();
    assert_eq!(revoke_rt_fail.status(), 503);
    assert!(resolve(&db, &at1).await.unwrap().is_some());

    // 4. Console owner grant revocation returns 503 instead of false 200.
    let owner_revoke_fail = client
        .post(format!("{base}/oauth/grants/revoke"))
        .header("X-Comet-Console", "1")
        .header("Origin", TEST_ORIGIN)
        .header("Sec-Fetch-Site", "same-origin")
        .header("Cookie", &fx.owner_cookie)
        .json(&json!({"grant_id": grant_two_id}))
        .send()
        .await
        .unwrap();
    assert_eq!(owner_revoke_fail.status(), 503);
    assert!(resolve(&db, &at2).await.unwrap().is_some());

    // Once audit writes recover, revocation succeeds and commits cleanly.
    sqlx::query("DROP TRIGGER trg_fail_oauth_audit ON events")
        .execute(&db)
        .await
        .unwrap();
    let owner_revoke_ok: Value = client
        .post(format!("{base}/oauth/grants/revoke"))
        .header("X-Comet-Console", "1")
        .header("Origin", TEST_ORIGIN)
        .header("Sec-Fetch-Site", "same-origin")
        .header("Cookie", &fx.owner_cookie)
        .json(&json!({"grant_id": grant_two_id}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(owner_revoke_ok["revoked_grants"], 1);
    assert!(resolve(&db, &at2).await.unwrap().is_none());
}

#[tokio::test]
async fn oauth_html_surfaces_use_harksome_branding_and_preserve_security_headers() {
    let sign_in = render_sign_in_required("Claude", "/oauth/authorize?client_id=claude");
    assert_eq!(sign_in.status(), StatusCode::OK);
    assert_eq!(sign_in.headers()["x-frame-options"], "DENY");
    assert_eq!(sign_in.headers()["cache-control"], "no-store");
    assert_eq!(sign_in.headers()["referrer-policy"], "same-origin");
    let sign_in_csp = sign_in.headers()["content-security-policy"]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(sign_in_csp.contains("default-src 'none'"));
    assert!(sign_in_csp.contains("img-src 'self'"));
    assert!(sign_in_csp.contains("font-src 'self'"));
    assert!(sign_in_csp.contains("frame-ancestors 'none'"));
    assert!(sign_in_csp.contains("form-action 'none'"));
    assert!(!sign_in_csp.contains("script-src"));
    let sign_in_html = String::from_utf8(
        axum::body::to_bytes(sign_in.into_body(), 65_536)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    for needle in [
        "Sign in to Harksome",
        "Open Harksome sign-in",
        "/brand/lockup.svg",
        "/brand/favicon.svg",
        "/favicon.ico",
        "/brand/apple-touch-icon.png",
        "/brand/public-sans.woff2",
        "/brand/public-sans-italic.woff2",
        "#FF542B",
        "#171719",
        "#FFF2DF",
        "#B63310",
    ] {
        assert!(sign_in_html.contains(needle), "missing {needle}");
    }
    assert!(!sign_in_html.contains("Comet"));
    assert!(!sign_in_html.contains("#09664f"));

    let client_row = ClientRow {
        client_id: "claude".into(),
        client_name: "Claude".into(),
        registration_kind: "static".into(),
        redirect_uris: vec![CLAUDE_CALLBACK.into()],
        grant_types: vec!["authorization_code".into()],
        scope: "mcp:read mcp:write".into(),
    };
    let redirect = RedirectInfo {
        raw: CLAUDE_CALLBACK.into(),
        parsed: Url::parse(CLAUDE_CALLBACK).unwrap(),
        csp_origin: "https://claude.ai".into(),
    };
    let ws = AuthorizableWorkspace {
        workspace_id: Uuid::new_v4(),
        workspace_name: "Northline".into(),
        owner_actor_id: Uuid::new_v4(),
        owner_name: "Avery Reed".into(),
    };
    let empty_consent = render_consent_page(
        &client_row,
        &redirect,
        "https://harksome.example.invalid/mcp",
        "challenge123",
        Some("st1"),
        std::slice::from_ref(&ws),
        &ws,
        ScopeSet {
            read: true,
            write: true,
        },
        &[],
        "csrf_tok_1",
    );
    let consent_csp = empty_consent.headers()["content-security-policy"]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(consent_csp.contains("form-action 'self' https://claude.ai"));
    assert!(consent_csp.contains("img-src 'self'"));
    assert!(consent_csp.contains("font-src 'self'"));
    let empty_html = String::from_utf8(
        axum::body::to_bytes(empty_consent.into_body(), 65_536)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(empty_html.contains("Create or enable an agent in Harksome first."));
    assert!(empty_html.contains("/brand/lockup.svg"));
    assert_eq!(extract_csrf_token(&empty_html), "csrf_tok_1");
    assert!(!empty_html.contains("Comet"));
    assert!(!empty_html.contains("#09664f"));

    let err_resp = html_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "Owner sign-in is not configured for OAuth authorization on this Harksome instance.",
    );
    assert_eq!(err_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let err_html = String::from_utf8(
        axum::body::to_bytes(err_resp.into_body(), 65_536)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(err_html.contains("Authorization error · Harksome"));
    assert!(err_html.contains("/brand/lockup.svg"));
    assert!(!err_html.contains("Comet"));
}
