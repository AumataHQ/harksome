//! Authenticated in-app helpdesk for signed-in human workspace members.
//!
//! Active and expired organizations may submit support or pricing-interest requests.
//! Agents are denied. Records are scoped to the current workspace and actor.
//! Replies are stored in-app only; this module never sends mail or other outbound messages.

use anyhow::{Result, anyhow, ensure};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Extension, State},
    response::Response,
    routing::get,
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const MAX_REQUEST_BODY_BYTES: usize = 8_192;
const MAX_MESSAGE_BYTES: usize = 4_000;
const MAX_LIST_ITEMS: i64 = 50;
const MAX_REQUESTS_PER_HOUR: i64 = 8;
const MAX_REQUESTS_PER_DAY: i64 = 20;
const ALLOWED_TOPICS: &[&str] = &["starter", "agency", "support", "privacy"];
const ALLOWED_POST_KEYS: &[&str] = &["topic", "message", "request_id"];

/// Helpdesk routes mounted under `main::auth` (`GET`/`POST /api/helpdesk`).
pub fn routes() -> Router<PgPool> {
    Router::new()
        .route("/api/helpdesk", get(list_handler).post(create_handler))
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BODY_BYTES))
}

async fn list_handler(
    State(db): State<PgPool>,
    Extension(actor): Extension<crate::Actor>,
) -> Response {
    crate::reply(list_own(&db, &actor).await)
}

async fn create_handler(
    State(db): State<PgPool>,
    Extension(actor): Extension<crate::Actor>,
    Json(input): Json<Value>,
) -> Response {
    crate::reply(create_request(&db, &actor, &input).await)
}

#[derive(sqlx::FromRow)]
struct HelpdeskRow {
    id: Uuid,
    topic: String,
    status: String,
    message: String,
    created_at: DateTime<Utc>,
    reply: Option<String>,
}

async fn require_human_member(db: &PgPool, actor: &crate::Actor) -> Result<()> {
    ensure!(actor.human, "Human authority required");
    let live: bool = sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT 1 FROM actors a
             WHERE a.id = $1
               AND a.workspace_id = $2
               AND a.human
               AND a.enabled
               AND NOT EXISTS (SELECT 1 FROM system_actors s WHERE s.actor_id = a.id)
         )",
    )
    .bind(actor.id)
    .bind(actor.workspace_id)
    .fetch_one(db)
    .await?;
    ensure!(live, "Human authority required");

    let organization_id: Option<Uuid> =
        sqlx::query_scalar("SELECT organization_id FROM workspaces WHERE id = $1")
            .bind(actor.workspace_id)
            .fetch_optional(db)
            .await?
            .flatten();
    if organization_id.is_some() {
        // Same membership join as tenant sign-in, without requiring an active subscription.
        let member: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                 SELECT 1
                 FROM workspace_members m
                 JOIN actors a ON a.id = m.actor_id
                 JOIN workspaces w ON w.id = m.workspace_id
                 JOIN organizations o ON o.id = w.organization_id
                 WHERE a.enabled AND a.human AND a.id = $1 AND m.workspace_id = $2
             )",
        )
        .bind(actor.id)
        .bind(actor.workspace_id)
        .fetch_one(db)
        .await?;
        ensure!(member, "Workspace membership required");
    }
    Ok(())
}

fn check_allowed_keys(input: &Value) -> Result<()> {
    let object = input
        .as_object()
        .ok_or_else(|| anyhow!("JSON object required"))?;
    for key in object.keys() {
        ensure!(
            ALLOWED_POST_KEYS.contains(&key.as_str()),
            "Unexpected field"
        );
    }
    Ok(())
}

fn parse_topic(input: &Value) -> Result<&str> {
    let topic = input["topic"]
        .as_str()
        .ok_or_else(|| anyhow!("Missing topic"))?
        .trim();
    ensure!(ALLOWED_TOPICS.contains(&topic), "Invalid topic");
    Ok(topic)
}

fn parse_message(input: &Value) -> Result<String> {
    let raw = input["message"]
        .as_str()
        .ok_or_else(|| anyhow!("Missing message"))?;
    ensure!(!raw.contains('\0'), "Invalid message");
    let message = raw.trim();
    ensure!(
        !message.is_empty()
            && message.len() <= MAX_MESSAGE_BYTES
            && !message.chars().any(char::is_control),
        "Invalid message (1–{MAX_MESSAGE_BYTES} bytes)"
    );
    Ok(message.to_owned())
}

fn parse_request_id(input: &Value) -> Result<Uuid> {
    let raw = input["request_id"]
        .as_str()
        .ok_or_else(|| anyhow!("Missing request_id"))?
        .trim();
    let id: Uuid = raw.parse().map_err(|_| anyhow!("Invalid request_id"))?;
    ensure!(!id.is_nil(), "Invalid request_id");
    Ok(id)
}

async fn create_request(db: &PgPool, actor: &crate::Actor, input: &Value) -> Result<Value> {
    require_human_member(db, actor).await?;
    check_allowed_keys(input)?;
    let topic = parse_topic(input)?;
    let message = parse_message(input)?;
    let request_id = parse_request_id(input)?;

    let mut tx = db.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text || $2::text, 37))")
        .bind(actor.workspace_id)
        .bind(actor.id)
        .execute(&mut *tx)
        .await?;

    if let Some(existing) = sqlx::query_as::<_, (Uuid, String, String, String)>(
        "SELECT id, topic, message, status
         FROM helpdesk_requests
         WHERE workspace_id = $1 AND actor_id = $2 AND request_id = $3",
    )
    .bind(actor.workspace_id)
    .bind(actor.id)
    .bind(request_id)
    .fetch_optional(&mut *tx)
    .await?
    {
        ensure!(
            existing.1 == topic && existing.2 == message,
            "Request ID already used"
        );
        tx.commit().await?;
        return Ok(json!({"id": existing.0, "status": existing.3}));
    }

    let hourly: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM helpdesk_requests
         WHERE workspace_id = $1 AND actor_id = $2 AND created_at > now() - interval '1 hour'",
    )
    .bind(actor.workspace_id)
    .bind(actor.id)
    .fetch_one(&mut *tx)
    .await?;
    ensure!(
        hourly < MAX_REQUESTS_PER_HOUR,
        "Helpdesk rate limit reached"
    );

    let daily: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM helpdesk_requests
         WHERE workspace_id = $1 AND actor_id = $2 AND created_at > now() - interval '1 day'",
    )
    .bind(actor.workspace_id)
    .bind(actor.id)
    .fetch_one(&mut *tx)
    .await?;
    ensure!(daily < MAX_REQUESTS_PER_DAY, "Helpdesk rate limit reached");

    let inserted: (Uuid, String) = sqlx::query_as(
        "INSERT INTO helpdesk_requests(workspace_id, actor_id, request_id, topic, message)
         VALUES ($1, $2, $3, $4, $5)
         RETURNING id, status",
    )
    .bind(actor.workspace_id)
    .bind(actor.id)
    .bind(request_id)
    .bind(topic)
    .bind(&message)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(json!({"id": inserted.0, "status": inserted.1}))
}

async fn list_own(db: &PgPool, actor: &crate::Actor) -> Result<Value> {
    require_human_member(db, actor).await?;
    let rows = sqlx::query_as::<_, HelpdeskRow>(
        "SELECT id, topic, status, message, created_at, reply
         FROM helpdesk_requests
         WHERE workspace_id = $1 AND actor_id = $2
         ORDER BY created_at DESC, id DESC
         LIMIT $3",
    )
    .bind(actor.workspace_id)
    .bind(actor.id)
    .bind(MAX_LIST_ITEMS)
    .fetch_all(db)
    .await?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            json!({
                "id": row.id,
                "topic": row.topic,
                "status": row.status,
                "message": row.message,
                "created_at": row.created_at,
                "reply": row.reply,
            })
        })
        .collect();
    Ok(json!({ "items": items }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn token_hash(token: &str) -> Vec<u8> {
        Sha256::digest(token.as_bytes()).to_vec()
    }

    async fn make_org(db: &PgPool, name: &str, status: &str) -> Uuid {
        sqlx::query_scalar(
            "INSERT INTO organizations(name, kind, plan, status, owner_email, trial_ends_at)
             VALUES ($1, 'direct', 'trial', $2, $3, now() - interval '1 day')
             RETURNING id",
        )
        .bind(name)
        .bind(status)
        .bind(format!("{name}@example.invalid"))
        .fetch_one(db)
        .await
        .unwrap()
    }

    async fn make_workspace(db: &PgPool, org_id: Uuid, name: &str) -> Uuid {
        sqlx::query_scalar(
            "INSERT INTO workspaces(name, organization_id) VALUES ($1, $2) RETURNING id",
        )
        .bind(name)
        .bind(org_id)
        .fetch_one(db)
        .await
        .unwrap()
    }

    async fn make_human(
        db: &PgPool,
        workspace_id: Uuid,
        name: &str,
        email: &str,
        role: &str,
    ) -> crate::Actor {
        let token = format!("hs_helpdesk_human_{}", Uuid::new_v4().simple());
        let actor: crate::Actor = sqlx::query_as(
            "INSERT INTO actors(
                 workspace_id, name, key_hash, human, enabled,
                 can_write, can_publish, send_mode, autonomy_mode
             )
             VALUES ($1, $2, $3, true, true, true, false, 'deny', 'review')
             RETURNING id, workspace_id, name, human, can_write,
                       can_publish, send_mode, autonomy_mode",
        )
        .bind(workspace_id)
        .bind(name)
        .bind(token_hash(&token))
        .fetch_one(db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO workspace_members(workspace_id, actor_id, email, role)
             VALUES ($1, $2, $3, $4)",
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

    async fn make_agent(db: &PgPool, workspace_id: Uuid, name: &str) -> crate::Actor {
        let token = format!("hs_helpdesk_agent_{}", Uuid::new_v4().simple());
        sqlx::query_as(
            "INSERT INTO actors(
                 workspace_id, name, key_hash, human, enabled,
                 can_write, can_publish, send_mode, autonomy_mode
             )
             VALUES ($1, $2, $3, false, true, true, false, 'deny', 'review')
             RETURNING id, workspace_id, name, human, can_write,
                       can_publish, send_mode, autonomy_mode",
        )
        .bind(workspace_id)
        .bind(name)
        .bind(token_hash(&token))
        .fetch_one(db)
        .await
        .unwrap()
    }

    fn payload(topic: &str, message: &str, request_id: Uuid) -> Value {
        json!({
            "topic": topic,
            "message": message,
            "request_id": request_id,
        })
    }

    #[sqlx::test]
    async fn expired_human_can_create_and_list_own_requests(db: PgPool) {
        let org = make_org(&db, "expired-helpdesk", "trialing").await;
        let workspace = make_workspace(&db, org, "Expired workspace").await;
        let human = make_human(
            &db,
            workspace,
            "Fictional Owner",
            "owner.helpdesk@example.invalid",
            "owner",
        )
        .await;
        let request_id = Uuid::new_v4();
        let created = create_request(
            &db,
            &human,
            &payload(
                "support",
                "Need help with a fictional workspace.",
                request_id,
            ),
        )
        .await
        .unwrap();
        assert_eq!(created["status"], "open");
        let listed = list_own(&db, &human).await.unwrap();
        assert_eq!(listed["items"].as_array().unwrap().len(), 1);
        assert_eq!(listed["items"][0]["id"], created["id"]);
        assert_eq!(listed["items"][0]["topic"], "support");
        assert_eq!(listed["items"][0]["reply"], Value::Null);
    }

    #[sqlx::test]
    async fn requester_records_are_isolated_by_workspace_and_actor(db: PgPool) {
        let org_a = make_org(&db, "helpdesk-a", "active").await;
        let org_b = make_org(&db, "helpdesk-b", "active").await;
        let ws_a = make_workspace(&db, org_a, "Workspace A").await;
        let ws_b = make_workspace(&db, org_b, "Workspace B").await;
        let alice = make_human(
            &db,
            ws_a,
            "Alice Example",
            "alice.helpdesk@example.invalid",
            "owner",
        )
        .await;
        let alex = make_human(
            &db,
            ws_a,
            "Alex Example",
            "alex.helpdesk@example.invalid",
            "operator",
        )
        .await;
        let blair = make_human(
            &db,
            ws_b,
            "Blair Example",
            "blair.helpdesk@example.invalid",
            "owner",
        )
        .await;

        create_request(
            &db,
            &alice,
            &payload("starter", "Alice wants Starter pricing.", Uuid::new_v4()),
        )
        .await
        .unwrap();
        create_request(
            &db,
            &alex,
            &payload("privacy", "Alex asks a privacy question.", Uuid::new_v4()),
        )
        .await
        .unwrap();
        create_request(
            &db,
            &blair,
            &payload("agency", "Blair wants Agency pricing.", Uuid::new_v4()),
        )
        .await
        .unwrap();

        let alice_items = list_own(&db, &alice).await.unwrap();
        let alex_items = list_own(&db, &alex).await.unwrap();
        let blair_items = list_own(&db, &blair).await.unwrap();
        assert_eq!(alice_items["items"].as_array().unwrap().len(), 1);
        assert_eq!(
            alice_items["items"][0]["message"],
            "Alice wants Starter pricing."
        );
        assert_eq!(alex_items["items"].as_array().unwrap().len(), 1);
        assert_eq!(alex_items["items"][0]["topic"], "privacy");
        assert_eq!(blair_items["items"].as_array().unwrap().len(), 1);
        assert_eq!(blair_items["items"][0]["topic"], "agency");
    }

    #[sqlx::test]
    async fn duplicate_request_id_is_idempotent_and_rejects_changed_intent(db: PgPool) {
        let org = make_org(&db, "helpdesk-dup", "trialing").await;
        sqlx::query(
            "UPDATE organizations SET trial_ends_at = now() + interval '7 days' WHERE id = $1",
        )
        .bind(org)
        .execute(&db)
        .await
        .unwrap();
        let workspace = make_workspace(&db, org, "Dup workspace").await;
        let human = make_human(
            &db,
            workspace,
            "Dana Example",
            "dana.helpdesk@example.invalid",
            "admin",
        )
        .await;
        let request_id = Uuid::new_v4();
        let first = create_request(
            &db,
            &human,
            &payload("agency", "Please share Agency details.", request_id),
        )
        .await
        .unwrap();
        let replay = create_request(
            &db,
            &human,
            &payload("agency", "Please share Agency details.", request_id),
        )
        .await
        .unwrap();
        assert_eq!(first, replay);
        let conflict = create_request(
            &db,
            &human,
            &payload("starter", "Please share Agency details.", request_id),
        )
        .await
        .unwrap_err();
        assert!(conflict.to_string().contains("Request ID already used"));
        let listed = list_own(&db, &human).await.unwrap();
        assert_eq!(listed["items"].as_array().unwrap().len(), 1);
    }

    #[sqlx::test]
    async fn validation_rejects_bad_topic_empty_and_oversized_messages(db: PgPool) {
        let org = make_org(&db, "helpdesk-validate", "active").await;
        let workspace = make_workspace(&db, org, "Validate workspace").await;
        let human = make_human(
            &db,
            workspace,
            "Val Example",
            "val.helpdesk@example.invalid",
            "viewer",
        )
        .await;
        let request_id = Uuid::new_v4();
        assert!(
            create_request(&db, &human, &payload("billing", "Hello", request_id))
                .await
                .is_err()
        );
        assert!(
            create_request(&db, &human, &payload("support", "   ", request_id))
                .await
                .is_err()
        );
        let oversized = "x".repeat(MAX_MESSAGE_BYTES + 1);
        assert!(
            create_request(&db, &human, &payload("support", &oversized, request_id))
                .await
                .is_err()
        );
        assert!(
            create_request(
                &db,
                &human,
                &json!({"topic":"support","message":"Hello","request_id":"not-a-uuid"}),
            )
            .await
            .is_err()
        );
        assert!(
            create_request(
                &db,
                &human,
                &json!({
                    "topic":"support",
                    "message":"Hello",
                    "request_id": request_id,
                    "email":"hidden@example.invalid"
                }),
            )
            .await
            .is_err()
        );
        let listed = list_own(&db, &human).await.unwrap();
        assert!(listed["items"].as_array().unwrap().is_empty());
    }

    #[sqlx::test]
    async fn agents_and_non_members_are_denied(db: PgPool) {
        let org = make_org(&db, "helpdesk-deny", "active").await;
        let workspace = make_workspace(&db, org, "Deny workspace").await;
        let human = make_human(
            &db,
            workspace,
            "Human Example",
            "human.helpdesk@example.invalid",
            "owner",
        )
        .await;
        let agent = make_agent(&db, workspace, "Agent Example").await;
        let outsider_token = format!("hs_helpdesk_outsider_{}", Uuid::new_v4().simple());
        let outsider: crate::Actor = sqlx::query_as(
            "INSERT INTO actors(
                 workspace_id, name, key_hash, human, enabled,
                 can_write, can_publish, send_mode, autonomy_mode
             )
             VALUES ($1, 'Outsider Example', $2, true, true, true, false, 'deny', 'review')
             RETURNING id, workspace_id, name, human, can_write,
                       can_publish, send_mode, autonomy_mode",
        )
        .bind(workspace)
        .bind(token_hash(&outsider_token))
        .fetch_one(&db)
        .await
        .unwrap();

        let body = payload("support", "Agent should not file this.", Uuid::new_v4());
        let agent_create = create_request(&db, &agent, &body).await.unwrap_err();
        assert!(
            agent_create
                .to_string()
                .contains("Human authority required")
        );
        let agent_list = list_own(&db, &agent).await.unwrap_err();
        assert!(agent_list.to_string().contains("Human authority required"));
        let outsider_create = create_request(&db, &outsider, &body).await.unwrap_err();
        assert!(
            outsider_create
                .to_string()
                .contains("Workspace membership required")
        );

        create_request(
            &db,
            &human,
            &payload(
                "support",
                "Human request stays visible to the human.",
                Uuid::new_v4(),
            ),
        )
        .await
        .unwrap();
        let listed = list_own(&db, &human).await.unwrap();
        assert_eq!(listed["items"].as_array().unwrap().len(), 1);
    }

    #[sqlx::test]
    async fn rate_limit_blocks_new_requests_but_allows_idempotent_replay(db: PgPool) {
        let org = make_org(&db, "helpdesk-rate", "active").await;
        let workspace = make_workspace(&db, org, "Rate workspace").await;
        let human = make_human(
            &db,
            workspace,
            "Riley Example",
            "riley.helpdesk@example.invalid",
            "owner",
        )
        .await;
        let mut first_id = None;
        let mut first_request = None;
        for i in 0..MAX_REQUESTS_PER_HOUR {
            let request_id = Uuid::new_v4();
            let created = create_request(
                &db,
                &human,
                &payload("support", &format!("Rate sample {i}."), request_id),
            )
            .await
            .unwrap();
            if i == 0 {
                first_id = Some(created["id"].clone());
                first_request = Some(request_id);
            }
        }
        let blocked = create_request(
            &db,
            &human,
            &payload("support", "One more request.", Uuid::new_v4()),
        )
        .await
        .unwrap_err();
        assert!(blocked.to_string().contains("rate limit"));
        let replay = create_request(
            &db,
            &human,
            &payload("support", "Rate sample 0.", first_request.unwrap()),
        )
        .await
        .unwrap();
        assert_eq!(replay["id"], first_id.unwrap());
    }
}
