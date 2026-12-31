use anyhow::Result;
use axum::{
    Json, Router,
    extract::{Extension, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, postgres::PgPoolOptions};
use std::{env, time::Duration};
use tokio::signal::unix::{SignalKind, signal};
use uuid::Uuid;
mod account_callbacks;
mod agency_agents;
mod batch;
mod billing;
mod brand;
mod bring_keys;
mod console;
mod conversations;
mod crm;
mod demo;
mod fields;
mod helpdesk;
mod inbound;
mod insights;
mod live;
mod local_ai;
mod local_signals;
mod local_worker;
mod login;
mod mandates;
mod mcp;
mod oauth;
mod parity;
mod reachability;
mod resend;
mod sender_setup;
mod site;
mod subscriptions;
mod tenant_access;
mod tenant_metrics;
mod tenant_scope;
mod tenants;
mod transfers;
mod unipile;
#[derive(Clone, sqlx::FromRow)]
struct Actor {
    id: Uuid,
    workspace_id: Uuid,
    name: String,
    human: bool,
    can_write: bool,
    can_publish: bool,
    send_mode: String,
    #[sqlx(default)]
    autonomy_mode: String,
}

impl Actor {
    fn autonomy_mode(&self) -> &str {
        match self.autonomy_mode.as_str() {
            "review" | "campaign" | "autonomous" => &self.autonomy_mode,
            _ if self.send_mode == "allow" => "campaign",
            _ => "review",
        }
    }
}

/// Tolerate ledger entries from a newer release, so this version can be redeployed as a rollback.
/// A changed checksum on a migration this binary knows still stops startup.
fn migrator() -> sqlx::migrate::Migrator {
    let mut migrator = sqlx::migrate!();
    migrator.set_ignore_missing(true);
    migrator
}

#[tokio::main]
async fn main() -> Result<()> {
    let db = PgPoolOptions::new()
        .max_connections(12)
        .connect(&env::var("DATABASE_URL")?)
        .await?;
    migrator().run(&db).await?;
    let mut args = env::args().skip(1);
    match args.next().as_deref() {
        Some("init") => {
            return demo::init(&db, &args.next().unwrap_or("Demo workspace".into())).await;
        }
        Some("agent") => {
            return demo::agent(
                &db,
                args.next()
                    .ok_or_else(|| anyhow::anyhow!("workspace UUID required"))?
                    .parse()?,
                &args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("agent name required"))?,
            )
            .await;
        }
        Some("serve") | None => {}
        _ => anyhow::bail!("use init [workspace name], agent WORKSPACE_UUID NAME or serve"),
    }
    // Only a Railway service with its own public domain leaves loopback.
    let domain = env::var("RAILWAY_PUBLIC_DOMAIN").ok();
    let address = if let Some(host) = domain.as_deref() {
        anyhow::ensure!(
            !host.is_empty()
                && host
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-')),
            "Expected a bare Railway hostname"
        );
        std::net::SocketAddr::from(([0, 0, 0, 0], env::var("PORT")?.parse()?))
    } else {
        std::net::SocketAddr::from((
            [127, 0, 0, 1],
            env::var("COMET_PORT")
                .unwrap_or_else(|_| "4317".into())
                .parse()?,
        ))
    };
    let worker_db = db.clone();
    let inbound_config = inbound::InboundConfig::from_env()?;
    let inbound_enabled = inbound_config.is_active();
    inbound::set_ingestion_active(inbound_enabled);
    let worker_health = crm::WorkerHealth::new();
    let health_worker = worker_health.clone();
    let account_callbacks_config = account_callbacks::AccountCallbacksConfig::from_env()?;
    let account_status_enabled = account_callbacks_config.account_status.is_active();
    let hosted_auth_enabled = account_callbacks_config.hosted_auth.is_active();
    let login = login::Login::from_env(domain.as_deref());
    if let Some(l) = &login {
        l.bootstrap(&db).await?;
    }
    let console_for = |host: Option<&str>, login: Option<login::Login>| {
        let private = Router::new()
            .route("/api/tenants", post(tenants::handler))
            .layer(Extension(worker_health.clone()))
            .route("/api/overview", get(overview))
            .route("/api/command", post(command))
            .merge(console::routes())
            .merge(mandates::routes())
            .merge(helpdesk::routes())
            .route_service(
                "/mcp",
                mcp::service(db.clone(), host, worker_health.clone()),
            )
            .route_layer(middleware::from_fn_with_state(
                (db.clone(), login.clone()),
                auth,
            ))
            .with_state(db.clone());
        Router::new()
            .merge(private)
            .merge(oauth::routes(db.clone(), host, login.clone()))
            .merge(login::routes(db.clone(), login))
            .layer(Extension(site::Issuer(host.map(str::to_owned))))
    };
    let hosted = domain.as_deref().is_some_and(site::production);
    let console = if hosted {
        let legacy = console_for(
            Some(site::LEGACY),
            login::Login::from_env(Some(site::LEGACY)),
        );
        let app = console_for(Some(site::APP), login::Login::from_env(Some(site::APP)));
        site::by_host(legacy, app)
    } else {
        console_for(domain.as_deref(), login)
    };
    let app = Router::new()
        .merge(console)
        .merge(billing::routes(db.clone()))
        .merge(site::pages())
        .merge(crm::connections::router(db.clone()))
        .merge(crm::resend_events::router(db.clone()))
        .merge(inbound::router(db.clone(), inbound_config))
        .merge(inbound::linkedin_router(db.clone())?)
        .merge(account_callbacks::router(
            db.clone(),
            account_callbacks_config,
        ))
        .merge(brand::routes())
        .route(
            "/",
            get(|| async { Html(include_str!("../web/index.html")) }),
        )
        .route(
            "/app.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    concat!(
                        include_str!("../web/tenants.js"),
                        "\n;\n",
                        include_str!("../web/mandates.js"),
                        "\n;\n",
                        include_str!("../web/app.js"),
                        "\n;\n",
                        include_str!("../web/intelligence.js")
                    ),
                )
            }),
        )
        .route(
            "/app.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    concat!(
                        include_str!("../web/app.css"),
                        "\n",
                        include_str!("../web/tenants.css"),
                        "\n",
                        include_str!("../web/mandates.css"),
                        "\n",
                        include_str!("../web/intelligence.css")
                    ),
                )
            }),
        )
        .route(
            "/health",
            get(move || {
                let db = db.clone();
                let worker = health_worker.clone();
                async move { health_response(&db, &worker).await }
            }),
        );
    let app = site::public_front(app, hosted).layer(middleware::from_fn(headers));
    let listener = tokio::net::TcpListener::bind(address).await?;
    eprintln!(
        "Harksome listening on http://{} ({})",
        listener.local_addr()?,
        if live::enabled() || crm::outreach::newsletters_ready() {
            "restricted delivery"
        } else {
            "simulation only"
        }
    );
    if account_status_enabled {
        eprintln!(
            "Unipile account status callbacks enabled at {}",
            account_callbacks::ACCOUNT_STATUS_PATH
        );
    }
    if hosted_auth_enabled {
        eprintln!(
            "Unipile hosted auth callbacks enabled at {}",
            account_callbacks::HOSTED_AUTH_PATH
        );
    }
    if inbound_enabled {
        eprintln!("Unipile webhook ingress enabled at /webhooks/unipile");
    }
    let (stop, stopping) = tokio::sync::watch::channel(false);
    let jobs_db = worker_db.clone();
    let mut jobs_stop = stopping.clone();
    let mut jobs = tokio::spawn(async move {
        while !*jobs_stop.borrow() {
            let busy = local_worker::tick(&jobs_db).await.unwrap_or_else(|_| {
                eprintln!("Intelligence work deferred");
                false
            });
            tokio::select! {
                _=jobs_stop.changed()=>break,
                _=tokio::time::sleep(Duration::from_millis(if busy {250} else {5000}))=>{}
            }
        }
    });
    let mut newsletter = tokio::spawn(crm::outreach::worker(worker_db.clone(), stopping.clone()));
    let mut worker = tokio::spawn(crm::work(worker_db, stopping, worker_health));
    let mut terminate = signal(SignalKind::terminate())?;
    let served = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
            let _ = stop.send(true);
        })
        .await;
    // A message already handed to the provider gets time to finish. If that fails, the next worker asks about it.
    if tokio::time::timeout(Duration::from_secs(25), &mut worker)
        .await
        .is_err()
    {
        worker.abort();
    }
    if tokio::time::timeout(Duration::from_secs(25), &mut newsletter)
        .await
        .is_err()
    {
        newsletter.abort();
    }
    if tokio::time::timeout(Duration::from_secs(15), &mut jobs)
        .await
        .is_err()
    {
        jobs.abort();
    }
    Ok(served?)
}
async fn headers(req: Request, next: Next) -> Response {
    let path = req.uri().path();
    let cacheable_brand = path == "/favicon.ico" || path.starts_with("/brand/");
    let mut response = next.run(req).await;
    let h = response.headers_mut();
    h.entry("x-robots-tag")
        .or_insert_with(|| "noindex, nofollow".parse().unwrap());
    h.insert(
        header::STRICT_TRANSPORT_SECURITY,
        "max-age=31536000".parse().unwrap(),
    );
    if !cacheable_brand || !h.contains_key(header::CACHE_CONTROL) {
        h.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    }
    h.entry(header::REFERRER_POLICY)
        .or_insert_with(|| "no-referrer".parse().unwrap());
    h.insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
    if !h.contains_key(header::CONTENT_SECURITY_POLICY) {
        h.insert(header::CONTENT_SECURITY_POLICY,"default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; font-src 'self' data:; img-src 'self' data:; manifest-src 'self'; frame-ancestors 'none'; object-src 'none'; base-uri 'none'; form-action 'none'".parse().unwrap());
    }
    response
}
fn unauthorized(req: &Request) -> Response {
    if req.uri().path() == "/mcp" {
        return oauth::unauthorized_challenge(
            req.extensions()
                .get::<site::Issuer>()
                .and_then(|i| i.0.as_deref()),
            req.headers().contains_key(header::AUTHORIZATION),
        );
    }
    StatusCode::UNAUTHORIZED.into_response()
}

async fn auth(
    State((db, login)): State<(PgPool, Option<login::Login>)>,
    mut req: Request,
    next: Next,
) -> Response {
    // An explicit bearer credential always wins, even if invalid. Browser
    // credentials are never considered for external agent connections.
    let actor = if let Some(header) = req.headers().get(header::AUTHORIZATION) {
        let Some(key) = header.to_str().ok().and_then(|s| s.strip_prefix("Bearer ")) else {
            return unauthorized(&req);
        };
        let direct=sqlx::query_as::<_,Actor>("SELECT id,workspace_id,name,human,can_write,can_publish,send_mode,autonomy_mode FROM actors WHERE key_hash=$1 AND enabled")
            .bind(Sha256::digest(key.as_bytes()).to_vec()).fetch_optional(&db).await;
        if req.uri().path() == "/mcp" && matches!(direct, Ok(None)) {
            let authorized = match req
                .extensions()
                .get::<site::Issuer>()
                .and_then(|i| i.0.as_deref())
            {
                Some(domain) => oauth::resolve_for_domain(&db, key, Some(domain)).await,
                None => oauth::resolve(&db, key).await,
            };
            match authorized {
                Ok(Some((actor, read_only))) if !actor.human => {
                    req.extensions_mut().insert(mcp::OAuthScope { read_only });
                    Ok(Some(actor))
                }
                Ok(_) => return unauthorized(&req),
                Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        } else {
            direct
        }
    } else if let Some(login) = login.filter(|_| req.uri().path().starts_with("/api/")) {
        if !login.console_request(req.headers(), req.method()) {
            return unauthorized(&req);
        }
        login.session(&db, req.headers()).await
    } else {
        return unauthorized(&req);
    };
    match actor {
        Ok(Some(a)) => {
            if a.human == (req.uri().path() == "/mcp") {
                return StatusCode::FORBIDDEN.into_response();
            }
            let a = if a.human {
                match tenants::select(&db, a, req.headers()).await {
                    Ok(actor) => actor,
                    Err(_) => return StatusCode::FORBIDDEN.into_response(),
                }
            } else {
                a
            };
            if a.human && tenant_metrics::meter(&db, a.workspace_id).await.is_err() {
                eprintln!("Usage metering unavailable");
            }
            req.extensions_mut().insert(a);
            req.headers_mut().remove(header::AUTHORIZATION);
            req.headers_mut().remove(header::COOKIE);
            next.run(req).await
        }
        Ok(None) => unauthorized(&req),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}
#[derive(Deserialize)]
struct Command {
    name: String,
    arguments: Value,
}
async fn command(
    State(db): State<PgPool>,
    Extension(a): Extension<Actor>,
    h: HeaderMap,
    Json(c): Json<Command>,
) -> Response {
    let key = h.get("Idempotency-Key").and_then(|v| v.to_str().ok());
    reply(crm::run(&db, &a, &c.name, c.arguments, key).await)
}
async fn overview(State(db): State<PgPool>, Extension(a): Extension<Actor>) -> Response {
    reply(crm::overview(&db, &a).await)
}
async fn health_response(db: &PgPool, worker: &crm::WorkerHealth) -> Response {
    let database_ready = sqlx::query("SELECT 1").execute(db).await.is_ok();
    let w = worker.snapshot();
    let code = if database_ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let status = if !database_ready {
        "unavailable"
    } else if w.healthy {
        "ok"
    } else {
        "degraded"
    };
    (
        code,
        Json(json!({
            "status": status,
            "database_ready": database_ready,
            "simulation_only": !(live::enabled() || crm::outreach::newsletters_ready()),
            "external_delivery": live::enabled() || crm::outreach::newsletters_ready(),
            "prospect_outreach": live::prospects_enabled(),
            "autonomous_outreach": live::autonomy_enabled(),
            "newsletters": crm::outreach::newsletters_ready(),
            "unipile_v2": live::v2(),
            "worker_healthy": w.healthy,
            "worker": {
                "status": w.status,
                "running": w.running,
                "successful_polls": w.successful_polls,
                "consecutive_failures": w.consecutive_failures,
                "last_poll_at": w.last_poll_at,
            }
        })),
    )
        .into_response()
}
fn reply(r: Result<Value>) -> Response {
    match r {
        Ok(v) => Json(v).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":public_error(&e)})),
        )
            .into_response(),
    }
}
fn public_error(e: &anyhow::Error) -> String {
    if let Some(sql) = e.downcast_ref::<sqlx::Error>() {
        return match sql {
            sqlx::Error::RowNotFound => "Record unavailable or version changed. Refresh and retry.",
            sqlx::Error::Database(err) if err.is_unique_violation() => {
                "A matching record already exists."
            }
            _ => {
                eprintln!("database request failed (details withheld)");
                "Database operation failed."
            }
        }
        .into();
    }
    e.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use sqlx::migrate::MigrateError;

    async fn json_body(response: Response) -> (StatusCode, Value) {
        let status = response.status();
        let raw = to_bytes(response.into_body(), 16384).await.unwrap();
        (status, serde_json::from_slice(&raw).unwrap())
    }

    #[sqlx::test]
    async fn starts_on_a_newer_schema_but_refuses_a_changed_migration(db: PgPool) {
        sqlx::query("INSERT INTO _sqlx_migrations(version,description,success,checksum,execution_time) VALUES(9999,'from a newer release',true,'\\x00',0)")
            .execute(&db).await.unwrap();
        migrator().run(&db).await.unwrap();
        sqlx::query("UPDATE _sqlx_migrations SET checksum='\\x00' WHERE version=1")
            .execute(&db)
            .await
            .unwrap();
        let refused = migrator().run(&db).await.unwrap_err();
        assert!(
            matches!(refused, MigrateError::VersionMismatch(1)),
            "{refused}"
        );
    }

    #[sqlx::test]
    async fn health_endpoint_reports_db_readiness_simulation_and_worker_state(db: PgPool) {
        let (stop, flag) = tokio::sync::watch::channel(false);
        let worker_health = crm::WorkerHealth::new();
        let handle = tokio::spawn(crm::work(db.clone(), flag, worker_health.clone()));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while worker_health.snapshot().successful_polls == 0
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let (status, body) = json_body(health_response(&db, &worker_health).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], "ok");
        assert_eq!(body["database_ready"], true);
        assert_eq!(body["simulation_only"], true);
        assert_eq!(body["external_delivery"], false);
        assert_eq!(body["worker_healthy"], true);
        assert_eq!(body["worker"]["status"], "ok");
        assert_eq!(body["worker"]["running"], true);
        assert!(body["worker"]["successful_polls"].as_u64().unwrap() >= 1);
        assert_eq!(body["worker"]["consecutive_failures"], 0);
        assert!(body["worker"]["last_poll_at"].is_string());

        // Stopping the worker is reported without breaking DB readiness HTTP 200.
        stop.send(true).unwrap();
        handle.await.unwrap();
        let (status, body) = json_body(health_response(&db, &worker_health).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], "degraded");
        assert_eq!(body["database_ready"], true);
        assert_eq!(body["simulation_only"], true);
        assert_eq!(body["worker_healthy"], false);
        assert_eq!(body["worker"]["status"], "stopped");
        assert_eq!(body["worker"]["running"], false);

        // Database outage still returns 503 with database_ready=false.
        let down = PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(100))
            .connect_lazy("postgresql://comet:comet@127.0.0.1:1/unavailable")
            .unwrap();
        let (status, body) = json_body(health_response(&down, &worker_health).await).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["status"], "unavailable");
        assert_eq!(body["database_ready"], false);
        assert_eq!(body["simulation_only"], true);
    }
}
