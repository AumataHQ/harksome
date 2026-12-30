//! Owner console API bindings over real workspace state.
//! All routes require an enabled human owner token (enforced by main::auth and re-checked here).
//! No SQL migrations, no mock data, no live external sends.
use super::*;
use anyhow::{bail, ensure};
use axum::extract::Path;
use chrono::{DateTime, Utc};
use sqlx::{AssertSqlSafe, PgConnection, Row};

pub(super) fn routes() -> Router<PgPool> {
    Router::new()
        .route("/api/console/state", get(state))
        .route("/api/console/contact/{id}", get(contact_get))
        .route("/api/console/revision", post(revision))
        .route("/api/console/edition-decide", post(edition_decide))
}

async fn state(State(db): State<PgPool>, Extension(a): Extension<Actor>) -> Response {
    reply(
        async {
            let mut data = snapshot(&db, &a).await?;
            let tenant = tenants::context(&db, &a).await?;
            if !tenant.is_null() {
                data["tenant"] = tenant;
            }
            Ok(data)
        }
        .await,
    )
}

async fn contact_get(
    State(db): State<PgPool>,
    Extension(a): Extension<Actor>,
    Path(contact_id): Path<Uuid>,
) -> Response {
    reply(contact_detail(&db, &a, contact_id).await)
}

async fn revision(
    State(db): State<PgPool>,
    Extension(a): Extension<Actor>,
    h: HeaderMap,
    Json(v): Json<Value>,
) -> Response {
    let key = h.get("Idempotency-Key").and_then(|s| s.to_str().ok());
    reply(run_revision(&db, &a, v, key).await)
}

async fn edition_decide(
    State(db): State<PgPool>,
    Extension(a): Extension<Actor>,
    h: HeaderMap,
    Json(v): Json<Value>,
) -> Response {
    let key = h.get("Idempotency-Key").and_then(|s| s.to_str().ok());
    reply(run_edition_decide(&db, &a, v, key).await)
}

fn string<'a>(input: &'a Value, key: &str, max: usize) -> Result<&'a str> {
    let s = input[key]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Missing string: {key}"))?
        .trim();
    ensure!(
        !s.is_empty() && s.len() <= max && !s.contains('\0'),
        "Invalid {key} (1–{max} bytes)"
    );
    Ok(s)
}

fn id(input: &Value, key: &str) -> Result<Uuid> {
    Ok(string(input, key, 36)?.parse()?)
}

fn flag(input: &Value, key: &str) -> Result<bool> {
    input[key]
        .as_bool()
        .ok_or_else(|| anyhow::anyhow!("{key} must be a boolean"))
}

fn version(input: &Value) -> Result<i64> {
    input["version"]
        .as_i64()
        .filter(|n| *n > 0)
        .ok_or_else(|| anyhow::anyhow!("A current version is required"))
}

/// Same owner-hold predicate as campaigns::owner_hold so console and MCP always agree.
fn owner_hold(table: &str) -> String {
    format!(
        "(x.status='paused' AND EXISTS(SELECT 1 FROM {table} h JOIN actors o ON o.id=h.actor_id AND o.human WHERE h.workspace_id=x.workspace_id AND h.id=x.id \
 AND coalesce(h.snapshot->>'requested_status','paused')='paused' \
 AND h.version>(SELECT coalesce(max(n.version),0) FROM {table} n WHERE n.workspace_id=x.workspace_id AND n.id=x.id AND n.snapshot->>'status'<>'paused')))"
    )
}

/// Presentation-only label for legacy delivery system actors in console reads.
pub(crate) fn actor_label(alias: &str) -> String {
    format!(
        "CASE WHEN EXISTS(SELECT 1 FROM system_actors sa WHERE sa.workspace_id={alias}.workspace_id AND sa.actor_id={alias}.id) \
 AND ({alias}.name='Comet delivery' OR {alias}.name ~ '^Comet delivery [0-9a-fA-F]{{8}}-[0-9a-fA-F]{{4}}-[0-9a-fA-F]{{4}}-[0-9a-fA-F]{{4}}-[0-9a-fA-F]{{12}}$') \
 THEN 'Harksome delivery' || substr({alias}.name, 15) ELSE {alias}.name END"
    )
}

async fn insert_event(
    t: &mut PgConnection,
    a: &Actor,
    kind: &str,
    contact_id: Option<Uuid>,
    detail: Value,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO events(workspace_id,actor_id,kind,contact_id,detail) VALUES($1,$2,$3,$4,$5)",
    )
    .bind(a.workspace_id)
    .bind(a.id)
    .bind(kind)
    .bind(contact_id)
    .bind(detail)
    .execute(t)
    .await?;
    Ok(())
}

/// Point-in-time bounded snapshot of all workspace data needed by the six-screen owner console.
pub(super) async fn snapshot(db: &PgPool, a: &Actor) -> Result<Value> {
    ensure!(a.human, "Human access required");
    let w = a.workspace_id;
    let mut tx = db.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    let t = &mut *tx;
    tenant_scope::enter(t, w).await?;

    let workspace: String = sqlx::query_scalar("SELECT name FROM workspaces WHERE id=$1")
        .bind(w)
        .fetch_one(&mut *t)
        .await?;

    let live_senders = unipile::import::live_senders(t, w).await?;
    let campaign_deliveries: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM actions WHERE workspace_id=$1 AND touch_id IS NOT NULL",
    )
    .bind(w)
    .fetch_one(&mut *t)
    .await?;

    let ingested_replies: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM events WHERE workspace_id=$1 AND kind='message.inbound' AND coalesce(detail->>'source','') NOT IN ('','owner simulation'))",
    )
    .bind(w)
    .fetch_one(&mut *t)
    .await?;

    let contacts: Value = sqlx::query_scalar(
        r#"SELECT coalesce(jsonb_agg(x),'[]') FROM (
            SELECT (to_jsonb(c)-'workspace_id') || jsonb_build_object(
                'topics', ARRAY(
                    SELECT s.topic FROM subscriptions s
                    WHERE s.workspace_id=c.workspace_id AND s.contact_id=c.id AND s.subscribed
                    ORDER BY s.topic
                ),
                'subscriptions', coalesce((
                    SELECT jsonb_agg(jsonb_build_object(
                        'topic', s.topic, 'subscribed', s.subscribed,
                        'evidence', s.evidence, 'updated_at', s.updated_at
                    ) ORDER BY s.topic)
                    FROM subscriptions s
                    WHERE s.workspace_id=c.workspace_id AND s.contact_id=c.id
                ), '[]'),
                'addresses', coalesce((
                    SELECT jsonb_object_agg(ca.channel, ca.address)
                    FROM contact_addresses ca
                    WHERE ca.workspace_id=c.workspace_id AND ca.contact_id=c.id
                ), '{}')
            ) AS x
            FROM (
                SELECT * FROM contacts WHERE workspace_id=$1 ORDER BY updated_at DESC, id LIMIT 500
            ) c
        ) rows"#,
    )
    .bind(w)
    .fetch_one(&mut *t)
    .await?;

    let records: Value = sqlx::query_scalar(
        r#"SELECT coalesce(jsonb_agg((to_jsonb(r)-'workspace_id') || jsonb_build_object(
            'parent_title', pr.title,
            'parent_kind', pr.kind
        )),'[]') FROM (
            SELECT * FROM record_details WHERE workspace_id=$1 ORDER BY updated_at DESC, id LIMIT 200
        ) r
        LEFT JOIN records pr ON pr.workspace_id=r.workspace_id AND pr.id=r.parent_id"#,
    )
    .bind(w)
    .fetch_one(&mut *t)
    .await?;

    let a_label = actor_label("a");
    let act_label = actor_label("act");
    let da_label = actor_label("da");
    let ea_label = actor_label("ea");

    let goals: Value = sqlx::query_scalar(AssertSqlSafe(format!(
        r#"SELECT coalesce(jsonb_agg(x),'[]') FROM (
            SELECT g.id, g.actor_id, g.title, g.notes, g.status, g.version, g.updated_at, {a_label} AS agent
            FROM goals g JOIN actors a ON a.id=g.actor_id
            WHERE g.workspace_id=$1
            ORDER BY g.updated_at DESC, g.id DESC LIMIT 100
        ) x"#
    )))
    .bind(w)
    .fetch_one(&mut *t)
    .await?;

    let agents: Value = sqlx::query_scalar(
        r#"SELECT coalesce(jsonb_agg(x),'[]') FROM (
            SELECT a.id, a.name, a.enabled, a.can_write, a.can_publish, a.send_mode, a.autonomy_mode,
                (SELECT max(e.created_at) FROM events e WHERE e.workspace_id=a.workspace_id AND e.actor_id=a.id) AS last_active_at,
                (SELECT count(*) FROM wakeups q WHERE q.workspace_id=a.workspace_id AND q.actor_id=a.id AND q.completed_at IS NULL) AS pending_wakeups,
                (SELECT count(*) FROM wakeups q WHERE q.workspace_id=a.workspace_id AND q.actor_id=a.id AND q.completed_at IS NULL AND q.due_at<=now()) AS due_wakeups,
                ARRAY(SELECT d.admin_id FROM agent_delegations d WHERE d.workspace_id=a.workspace_id AND d.agent_id=a.id ORDER BY d.admin_id) AS administered_by,
                ARRAY(SELECT d.agent_id FROM agent_delegations d WHERE d.workspace_id=a.workspace_id AND d.admin_id=a.id ORDER BY d.agent_id) AS administers,
                'external'::text AS availability
            FROM actors a
            WHERE a.workspace_id=$1 AND NOT a.human
              AND a.id NOT IN (SELECT actor_id FROM system_actors)
            ORDER BY a.name, a.id
        ) x"#,
    )
    .bind(w)
    .fetch_one(&mut *t)
    .await?;

    #[derive(sqlx::FromRow)]
    struct ConsoleSenderRow {
        id: Uuid,
        name: String,
        channel: String,
        address: String,
        provider: String,
        credential_ref: Option<String>,
        enabled: bool,
        daily_limit: i32,
        version: i64,
        updated_at: DateTime<Utc>,
        availability: String,
        account_id: Option<Uuid>,
        provider_account_id: Option<String>,
        provider_type: Option<String>,
        account_status: Option<String>,
        provider_status: Option<String>,
        capabilities: Option<Value>,
        last_error_code: Option<String>,
        last_error_detail: Option<String>,
        connected_at: Option<DateTime<Utc>>,
        reconnected_at: Option<DateTime<Utc>>,
        last_synced_at: Option<DateTime<Utc>>,
        disconnected_at: Option<DateTime<Utc>>,
        open_connect_sessions: i64,
    }

    let sender_rows = sqlx::query_as::<_, ConsoleSenderRow>(
        r#"SELECT s.id, s.name, s.channel, s.address, s.provider, s.credential_ref, s.enabled, s.daily_limit, s.version, s.updated_at,
                CASE WHEN NOT s.enabled THEN 'disabled' WHEN s.provider='simulation' THEN 'simulation_only' ELSE 'live' END AS availability,
                u.id AS account_id, u.provider_account_id, u.provider_type, u.status AS account_status,
                u.provider_status, u.capabilities, u.last_error_code, u.last_error_detail,
                u.connected_at, u.reconnected_at, u.last_synced_at, u.disconnected_at,
                (SELECT count(*) FROM unipile_connect_sessions cs
                 WHERE cs.workspace_id=s.workspace_id AND cs.sender_id=s.id
                   AND cs.completed_at IS NULL AND cs.cancelled_at IS NULL AND cs.expires_at>now()) AS open_connect_sessions
           FROM sender_accounts s
           LEFT JOIN LATERAL (
               SELECT id, provider_account_id, provider_type, status, provider_status,
                      capabilities, last_error_code, last_error_detail,
                      connected_at, reconnected_at, last_synced_at, disconnected_at
               FROM unipile_accounts ua
               WHERE ua.workspace_id=s.workspace_id AND ua.sender_id=s.id
               ORDER BY (ua.disconnected_at IS NULL) DESC, ua.updated_at DESC
               LIMIT 1
           ) u ON true
           WHERE s.workspace_id=$1
           ORDER BY s.channel, s.name, s.id"#,
    )
    .bind(w)
    .fetch_all(&mut *t)
    .await?;

    let allowlist = unipile::WorkspaceCredentialAllowlist::from_env().ok();
    let senders = Value::Array(
        sender_rows
            .into_iter()
            .map(|r| {
                let snap =
                    r.account_status
                        .as_ref()
                        .map(|status| unipile::AccountBindingSnapshot {
                            status: status.clone(),
                            provider_type: r
                                .provider_type
                                .clone()
                                .unwrap_or_else(|| "unknown".into()),
                            capabilities: r.capabilities.clone().unwrap_or_else(|| json!({})),
                            disconnected_at: r.disconnected_at,
                        });
                let readiness = unipile::compute_sender_readiness_for_sender(
                    w,
                    r.id,
                    &r.channel,
                    &r.provider,
                    &r.address,
                    r.enabled,
                    unipile::evaluate_credential_status(
                        w,
                        r.credential_ref.as_deref(),
                        allowlist.as_ref(),
                    ),
                    snap.as_ref(),
                );
                let unipile_account = r.account_id.map(|id| {
                    json!({
                        "id": id,
                        "provider_account_id": r.provider_account_id,
                        "provider_type": r.provider_type,
                        "status": r.account_status,
                        "provider_status": r.provider_status,
                        "capabilities": r.capabilities,
                        "last_error_code": r.last_error_code,
                        "last_error_detail": r.last_error_detail,
                        "connected_at": r.connected_at,
                        "reconnected_at": r.reconnected_at,
                        "last_synced_at": r.last_synced_at,
                        "disconnected_at": r.disconnected_at,
                    })
                });
                json!({
                    "id": r.id,
                    "name": r.name,
                    "channel": r.channel,
                    "address": r.address,
                    "provider": r.provider,
                    "credential_ref": r.credential_ref,
                    "enabled": r.enabled,
                    "daily_limit": r.daily_limit,
                    "version": r.version,
                    "updated_at": r.updated_at,
                    "availability": r.availability,
                    "readiness": readiness,
                    "unipile_account": unipile_account,
                    "open_connect_sessions": r.open_connect_sessions,
                })
            })
            .collect(),
    );

    let audiences: Value = sqlx::query_scalar(
        r#"SELECT coalesce(jsonb_agg(x),'[]') FROM (
            SELECT (to_jsonb(u)-'workspace_id') || jsonb_build_object(
                'contact_ids', ARRAY(
                    SELECT m.contact_id FROM audience_members m
                    WHERE m.workspace_id=u.workspace_id AND m.audience_id=u.id AND m.active
                    ORDER BY m.contact_id
                )
            ) AS x
            FROM (
                SELECT * FROM audiences WHERE workspace_id=$1 ORDER BY updated_at DESC, id LIMIT 200
            ) u
        ) rows"#,
    )
    .bind(w)
    .fetch_one(&mut *t)
    .await?;

    let campaigns: Value = sqlx::query_scalar(AssertSqlSafe(format!(
        r#"SELECT coalesce(jsonb_agg(row),'[]') FROM (
            SELECT (to_jsonb(x)-'workspace_id') || jsonb_build_object('owner_hold', {}) AS row
            FROM (
                SELECT * FROM campaigns WHERE workspace_id=$1 ORDER BY updated_at DESC, id LIMIT 200
            ) x
        ) rows"#,
        owner_hold("campaign_versions")
    )))
    .bind(w)
    .fetch_one(&mut *t)
    .await?;

    let plans: Value = sqlx::query_scalar(AssertSqlSafe(format!(
        r#"SELECT coalesce(jsonb_agg(row),'[]') FROM (
            SELECT (to_jsonb(x)-'workspace_id'-'window_start'-'window_end') || jsonb_build_object(
                'agent', {act_label},
                'contact', jsonb_build_object(
                    'id', c.id, 'name', c.name, 'email', c.email, 'company', c.company,
                    'notes', c.notes, 'version', c.version, 'suppressed', c.suppressed
                ),
                'audience_member_active', am.active,
                'audience_name', au.name,
                'campaign_name', cm.name,
                'campaign_status', cm.status,
                'campaign_brief', cm.brief,
                'window_start', to_char(x.window_start, 'HH24:MI'),
                'window_end', to_char(x.window_end, 'HH24:MI'),
                'owner_hold', {},
                'touches', coalesce((
                    SELECT jsonb_agg(jsonb_build_object(
                        'id', pt.id, 'channel', pt.channel, 'sender_id', pt.sender_id,
                        'recipient', pt.recipient, 'subject', pt.subject, 'body', pt.body,
                        'due_at', pt.due_at, 'delivery_id', m.id, 'delivery_status', m.status,
                        'delivery_reason', j.reason, 'delivery_attempts', j.attempts,
                        'delivery_checking', coalesce(j.check_at IS NOT NULL, false),
                        'delivery_resolved_at', j.resolved_at,
                        'hold', h.reason
                    ) ORDER BY pt.due_at, pt.id)
                    FROM plan_touches pt
                    LEFT JOIN touch_holds h ON h.workspace_id=pt.workspace_id AND h.touch_id=pt.id
                    LEFT JOIN actions m ON m.workspace_id=pt.workspace_id AND m.touch_id=pt.id
                    LEFT JOIN delivery_jobs j ON j.workspace_id=m.workspace_id AND j.action_id=m.id
                    WHERE pt.workspace_id=x.workspace_id AND pt.plan_id=x.id
                ), '[]'),
                'latest_decision', (
                    SELECT jsonb_build_object(
                        'id', d.id, 'plan_version', d.plan_version, 'approved', d.approved,
                        'created_at', d.created_at, 'invalidated_at', d.invalidated_at,
                        'invalidated_reason', d.invalidated_reason, 'actor', {da_label}
                    )
                    FROM plan_decisions d JOIN actors da ON da.id=d.actor_id
                    WHERE d.workspace_id=x.workspace_id AND d.plan_id=x.id
                    ORDER BY d.id DESC LIMIT 1
                ),
                'revision_feedback', (
                    SELECT jsonb_build_object(
                        'feedback', ev.detail->>'feedback',
                        'version', ev.detail->'version',
                        'created_at', ev.created_at,
                        'actor', {ea_label}
                    )
                    FROM events ev JOIN actors ea ON ea.id=ev.actor_id
                    WHERE ev.workspace_id=x.workspace_id AND ev.kind='plan.revision_requested'
                      AND ev.detail->>'id'=x.id::text
                    ORDER BY ev.id DESC LIMIT 1
                )
            ) AS row
            FROM (
                SELECT * FROM plan_details WHERE workspace_id=$1
                ORDER BY (approval IN ('pending','invalidated')) DESC, updated_at DESC, id
                LIMIT 300
            ) x
            JOIN actors act ON act.id=x.actor_id
            JOIN contacts c ON c.workspace_id=x.workspace_id AND c.id=x.contact_id
            JOIN audience_members am ON am.workspace_id=x.workspace_id AND am.audience_id=x.audience_id AND am.contact_id=x.contact_id
            JOIN audiences au ON au.workspace_id=x.workspace_id AND au.id=x.audience_id
            JOIN campaigns cm ON cm.workspace_id=x.workspace_id AND cm.id=x.campaign_id
        ) rows"#,
        owner_hold("plan_versions")
    )))
    .bind(w)
    .fetch_one(&mut *t)
    .await?;

    let editions: Value = sqlx::query_scalar(AssertSqlSafe(format!(
        r#"SELECT coalesce(jsonb_agg(row),'[]') FROM (
            SELECT jsonb_build_object(
                'id', e.id, 'actor_id', e.actor_id, 'agent', {act_label},
                'topic', e.topic, 'subject', e.subject, 'body', e.body, 'created_at', e.created_at,
                'counts', jsonb_build_object(
                    'total', (SELECT count(*) FROM actions m WHERE m.workspace_id=e.workspace_id AND m.edition_id=e.id),
                    'pending', (SELECT count(*) FROM actions m WHERE m.workspace_id=e.workspace_id AND m.edition_id=e.id AND m.status='pending'),
                    'simulated', (SELECT count(*) FROM actions m WHERE m.workspace_id=e.workspace_id AND m.edition_id=e.id AND m.status='simulated'),
                    'rejected', (SELECT count(*) FROM actions m WHERE m.workspace_id=e.workspace_id AND m.edition_id=e.id AND m.status='rejected'),
                    'cancelled', (SELECT count(*) FROM actions m WHERE m.workspace_id=e.workspace_id AND m.edition_id=e.id AND m.status='cancelled')
                ),
                'recipients', coalesce((
                    SELECT jsonb_agg(jsonb_build_object(
                        'action_id', m.id, 'contact_id', m.contact_id, 'contact_name', rc.name,
                        'recipient', m.recipient, 'status', m.status, 'contact_version', m.contact_version,
                        'created_at', m.created_at, 'decided_at', m.decided_at
                    ) ORDER BY m.contact_id)
                    FROM actions m
                    JOIN contacts rc ON rc.workspace_id=m.workspace_id AND rc.id=m.contact_id
                    WHERE m.workspace_id=e.workspace_id AND m.edition_id=e.id
                ), '[]'),
                'revision_feedback', (
                    SELECT jsonb_build_object(
                        'feedback', ev.detail->>'feedback',
                        'created_at', ev.created_at,
                        'actor', {ea_label}
                    )
                    FROM events ev JOIN actors ea ON ea.id=ev.actor_id
                    WHERE ev.workspace_id=e.workspace_id AND ev.kind='newsletter.revision_requested'
                      AND ev.detail->>'edition_id'=e.id::text
                    ORDER BY ev.id DESC LIMIT 1
                )
            ) AS row
            FROM (
                SELECT * FROM editions WHERE workspace_id=$1 ORDER BY created_at DESC, id LIMIT 100
            ) e
            JOIN actors act ON act.id=e.actor_id
        ) rows"#
    )))
    .bind(w)
    .fetch_one(&mut *t)
    .await?;

    let actions: Value = sqlx::query_scalar(AssertSqlSafe(format!(
        r#"SELECT coalesce(jsonb_agg(row),'[]') FROM (
            SELECT jsonb_build_object(
                'id', m.id, 'actor_id', m.actor_id, 'agent', {act_label},
                'contact_id', m.contact_id, 'contact_version', m.contact_version,
                'contact', jsonb_build_object(
                    'id', c.id, 'name', c.name, 'email', c.email, 'company', c.company,
                    'notes', c.notes, 'version', c.version, 'suppressed', c.suppressed
                ),
                'recipient', m.recipient, 'subject', m.subject, 'body', m.body,
                'status', m.status, 'channel', m.channel, 'sender_id', m.sender_id,
                'edition_id', m.edition_id,
                'topic', (SELECT e.topic FROM editions e WHERE e.workspace_id=m.workspace_id AND e.id=m.edition_id),
                'plan_id', m.plan_id, 'plan_version', m.plan_version, 'touch_id', m.touch_id,
                'source', CASE WHEN m.touch_id IS NOT NULL THEN 'campaign' WHEN m.edition_id IS NOT NULL THEN 'edition' ELSE 'one_off' END,
                'created_at', m.created_at, 'decided_at', m.decided_at,
                'delivery_reason', j.reason, 'delivery_attempts', j.attempts,
                'delivery_checking', coalesce(j.check_at IS NOT NULL, false),
                'delivery_resolved_at', j.resolved_at,
                'revision_feedback', (
                    SELECT jsonb_build_object(
                        'feedback', ev.detail->>'feedback',
                        'created_at', ev.created_at,
                        'actor', {ea_label}
                    )
                    FROM events ev JOIN actors ea ON ea.id=ev.actor_id
                    WHERE ev.workspace_id=m.workspace_id AND ev.kind='message.revision_requested'
                      AND ev.detail->>'id'=m.id::text
                    ORDER BY ev.id DESC LIMIT 1
                )
            ) AS row
            FROM (
                SELECT * FROM actions WHERE workspace_id=$1
                ORDER BY (status='pending') DESC, created_at DESC, id
                LIMIT 300
            ) m
            JOIN actors act ON act.id=m.actor_id
            JOIN contacts c ON c.workspace_id=m.workspace_id AND c.id=m.contact_id
            LEFT JOIN delivery_jobs j ON j.workspace_id=m.workspace_id AND j.action_id=m.id
        ) rows"#
    )))
    .bind(w)
    .fetch_one(&mut *t)
    .await?;

    let events: Value = sqlx::query_scalar(AssertSqlSafe(format!(
        r#"SELECT coalesce(jsonb_agg(x),'[]') FROM (
            SELECT e.id, e.kind, e.contact_id, e.created_at, e.detail,
                {act_label} AS actor, e.actor_id, act.human AS actor_human
            FROM events e JOIN actors act ON act.id=e.actor_id
            WHERE e.workspace_id=$1
            ORDER BY e.id DESC LIMIT 300
        ) x"#
    )))
    .bind(w)
    .fetch_one(&mut *t)
    .await?;

    // Latest inbound reply and latest sourced memory per contact so Inbox always has the customer's words.
    let prompts: Value = sqlx::query_scalar(
        r#"WITH replies AS (
            SELECT DISTINCT ON (contact_id) contact_id,
                jsonb_build_object('id', id, 'body', detail->'body', 'source', detail->'source', 'created_at', created_at) AS latest_reply
            FROM events
            WHERE workspace_id=$1 AND kind='message.inbound' AND contact_id IS NOT NULL
            ORDER BY contact_id, id DESC
        ), memories AS (
            SELECT DISTINCT ON (contact_id) contact_id,
                jsonb_build_object('id', id, 'text', detail->'text', 'source', detail->'source', 'category', detail->'category', 'created_at', created_at) AS latest_memory
            FROM events
            WHERE workspace_id=$1 AND kind='memory.added' AND contact_id IS NOT NULL
            ORDER BY contact_id, id DESC
        )
        SELECT coalesce(jsonb_agg(jsonb_build_object(
            'contact_id', coalesce(r.contact_id, m.contact_id),
            'latest_reply', r.latest_reply,
            'latest_memory', m.latest_memory
        )), '[]')
        FROM replies r FULL OUTER JOIN memories m ON m.contact_id=r.contact_id"#,
    )
    .bind(w)
    .fetch_one(&mut *t)
    .await?;

    let wakeups: Value = sqlx::query_scalar(AssertSqlSafe(format!(
        r#"SELECT coalesce(jsonb_agg(x),'[]') FROM (
            SELECT q.id, q.actor_id, {act_label} AS agent, q.contact_id, q.reason, q.due_at, q.lease_until
            FROM wakeups q JOIN actors act ON act.id=q.actor_id
            WHERE q.workspace_id=$1 AND q.completed_at IS NULL
            ORDER BY q.due_at ASC, q.id LIMIT 100
        ) x"#
    )))
    .bind(w)
    .fetch_one(&mut *t)
    .await?;

    let outreach = crm::outreach::snapshot(t, a).await?;
    let delivery_issues = crm::delivery_issues(&mut *t, w, None, None, 100).await?;

    tx.commit().await?;

    let reply_ingestion = if inbound::ingestion_mode() != "not_connected" {
        inbound::ingestion_mode()
    } else if ingested_replies {
        "connected"
    } else {
        "not_connected"
    };

    Ok(json!({
        "workspace_id": w,
        "workspace": workspace,
        "actor_id": a.id,
        "actor": a.name,
        "outreach":outreach,
        "simulation": {
            "unipile_v2": crate::live::v2(),
            "mode": if crate::live::workspace_allowed(w) || crm::outreach::resend_ready(w) { "restricted" } else { "simulation" },
            "external_delivery": live_senders > 0 || crm::outreach::resend_ready(w),
            "live_senders": live_senders,
            "reply_ingestion": reply_ingestion,
            "worker_dispatch": if campaign_deliveries > 0 { "active" } else { "ready" }
        },
        "contacts": contacts,
        "records": records,
        "goals": goals,
        "agents": agents,
        "senders": senders,
        "audiences": audiences,
        "campaigns": campaigns,
        "plans": plans,
        "editions": editions,
        "actions": actions,
        "events": events,
        "prompts": prompts,
        "wakeups": wakeups,
        "delivery_issues": delivery_issues
    }))
}

/// On-demand owner lookup for a single contact outside the bounded 500-contact directory page.
pub(super) async fn contact_detail(db: &PgPool, a: &Actor, contact_id: Uuid) -> Result<Value> {
    ensure!(a.human, "Human access required");
    let w = a.workspace_id;
    let mut tx = db.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    let t = &mut *tx;
    tenant_scope::enter(t, w).await?;

    let contact: Value = sqlx::query_scalar(
        r#"SELECT (to_jsonb(c)-'workspace_id') || jsonb_build_object(
            'topics', ARRAY(
                SELECT s.topic FROM subscriptions s
                WHERE s.workspace_id=c.workspace_id AND s.contact_id=c.id AND s.subscribed
                ORDER BY s.topic
            ),
            'subscriptions', coalesce((
                SELECT jsonb_agg(jsonb_build_object(
                    'topic', s.topic, 'subscribed', s.subscribed,
                    'evidence', s.evidence, 'updated_at', s.updated_at
                ) ORDER BY s.topic)
                FROM subscriptions s
                WHERE s.workspace_id=c.workspace_id AND s.contact_id=c.id
            ), '[]'),
            'addresses', coalesce((
                SELECT jsonb_object_agg(ca.channel, ca.address)
                FROM contact_addresses ca
                WHERE ca.workspace_id=c.workspace_id AND ca.contact_id=c.id
            ), '{}')
        )
        FROM contacts c
        WHERE c.workspace_id=$1 AND c.id=$2"#,
    )
    .bind(w)
    .bind(contact_id)
    .fetch_one(&mut *t)
    .await?;

    let records: Value = sqlx::query_scalar(
        r#"SELECT coalesce(jsonb_agg((to_jsonb(r)-'workspace_id') || jsonb_build_object(
            'parent_title', pr.title,
            'parent_kind', pr.kind
        )), '[]') FROM (
            SELECT d.* FROM record_contacts link
            JOIN record_details d ON d.workspace_id=link.workspace_id AND d.id=link.record_id
            WHERE link.workspace_id=$1 AND link.contact_id=$2
            ORDER BY d.updated_at DESC, d.id LIMIT 50
        ) r
        LEFT JOIN records pr ON pr.workspace_id=r.workspace_id AND pr.id=r.parent_id"#,
    )
    .bind(w)
    .bind(contact_id)
    .fetch_one(&mut *t)
    .await?;

    let act_label = actor_label("act");
    let events: Value = sqlx::query_scalar(AssertSqlSafe(format!(
        r#"SELECT coalesce(jsonb_agg(x), '[]') FROM (
            SELECT e.id, e.kind, e.contact_id, e.created_at, e.detail,
                {act_label} AS actor, e.actor_id, act.human AS actor_human
            FROM events e JOIN actors act ON act.id=e.actor_id
            WHERE e.workspace_id=$1 AND e.contact_id=$2
            ORDER BY e.id DESC LIMIT 50
        ) x"#
    )))
    .bind(w)
    .bind(contact_id)
    .fetch_one(&mut *t)
    .await?;

    let prompt: Value = sqlx::query_scalar(
        r#"SELECT jsonb_build_object(
            'contact_id', $2::uuid,
            'latest_reply', (
                SELECT jsonb_build_object('id', id, 'body', detail->'body', 'source', detail->'source', 'created_at', created_at)
                FROM events
                WHERE workspace_id=$1 AND contact_id=$2 AND kind='message.inbound'
                ORDER BY id DESC LIMIT 1
            ),
            'latest_memory', (
                SELECT jsonb_build_object('id', id, 'text', detail->'text', 'source', detail->'source', 'category', detail->'category', 'created_at', created_at)
                FROM events
                WHERE workspace_id=$1 AND contact_id=$2 AND kind='memory.added'
                ORDER BY id DESC LIMIT 1
            )
        )"#,
    )
    .bind(w)
    .bind(contact_id)
    .fetch_one(&mut *t)
    .await?;

    tx.commit().await?;

    Ok(json!({
        "contact": contact,
        "records": records,
        "events": events,
        "prompt": prompt
    }))
}

type OwnerWriteState = (
    sqlx::Transaction<'static, sqlx::Postgres>,
    Actor,
    String,
    Vec<u8>,
    Option<Value>,
);

async fn begin_owner_write(
    db: &PgPool,
    actor: &Actor,
    op: &str,
    v: &Value,
    header: Option<&str>,
) -> Result<OwnerWriteState> {
    ensure!(actor.human, "Human authority required");
    ensure!(v.is_object(), "Arguments must be an object");
    let key = header.unwrap_or("").trim().to_owned();
    ensure!(
        !key.is_empty() && key.len() <= 128,
        "Idempotency key required"
    );
    tenants::authorize_command(db, actor, op.trim_start_matches("console."), v).await?;
    let mut tx = db.begin().await?;
    let w = actor.workspace_id;
    tenant_scope::enter(&mut tx, w).await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::uuid::text, 17))")
        .bind(w)
        .execute(&mut *tx)
        .await?;
    let a = sqlx::query_as::<_, Actor>(
        "SELECT id,workspace_id,name,human,can_write,can_publish,send_mode,autonomy_mode FROM actors WHERE id=$1 AND workspace_id=$2 AND enabled AND human",
    )
    .bind(actor.id)
    .bind(w)
    .fetch_one(&mut *tx)
    .await?;
    let hash = Sha256::digest(serde_json::to_vec(&(op, v))?).to_vec();
    if let Some(prev) = sqlx::query(
        "SELECT request_hash, result FROM commands WHERE workspace_id=$1 AND actor_id=$2 AND request_key=$3",
    )
    .bind(w)
    .bind(a.id)
    .bind(&key)
    .fetch_optional(&mut *tx)
    .await?
    {
        ensure!(
            prev.get::<Vec<u8>, _>(0) == hash,
            "Idempotency key belongs to a different intent"
        );
        let prior: Value = prev.get(1);
        return Ok((tx, a, key, hash, Some(prior)));
    }
    Ok((tx, a, key, hash, None))
}

async fn finish_owner_write(
    mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
    a: &Actor,
    key: String,
    hash: Vec<u8>,
    out: Value,
) -> Result<Value> {
    sqlx::query(
        "INSERT INTO commands(workspace_id,actor_id,request_key,request_hash,result) VALUES($1,$2,$3,$4,$5)",
    )
    .bind(a.workspace_id)
    .bind(a.id)
    .bind(key)
    .bind(hash)
    .bind(&out)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(out)
}

/// Request changes on a pending one-off action, newsletter edition, or outreach plan.
/// Closes/rejects the current version and records an immutable feedback event visible to MCP clients.
pub(super) async fn run_revision(
    db: &PgPool,
    actor: &Actor,
    v: Value,
    header: Option<&str>,
) -> Result<Value> {
    let (mut tx, a, key, hash, replay) =
        begin_owner_write(db, actor, "console.revision", &v, header).await?;
    if let Some(prior) = replay {
        return Ok(prior);
    }
    let w = a.workspace_id;
    let kind = string(&v, "kind", 20)?;
    let target = id(&v, "id")?;
    let feedback = string(&v, "feedback", 2000)?;
    let t = &mut *tx;

    let out = match kind {
        "action" => {
            let row = sqlx::query(
                r#"UPDATE actions SET status='rejected', decided_at=now()
                   WHERE workspace_id=$1 AND id=$2 AND status='pending' AND touch_id IS NULL
                   RETURNING contact_id, actor_id, subject"#,
            )
            .bind(w)
            .bind(target)
            .fetch_one(&mut *t)
            .await?;
            let contact_id: Uuid = row.get(0);
            let agent_id: Uuid = row.get(1);
            let subject: String = row.get(2);
            insert_event(
                t,
                &a,
                "message.revision_requested",
                Some(contact_id),
                json!({
                    "id": target,
                    "status": "rejected",
                    "subject": subject,
                    "feedback": feedback,
                    "agent_id": agent_id
                }),
            )
            .await?;
            json!({
                "kind": "action",
                "id": target,
                "contact_id": contact_id,
                "status": "rejected",
                "feedback": feedback
            })
        }
        "edition" => {
            let ed = sqlx::query(
                "SELECT actor_id, topic, subject FROM editions WHERE workspace_id=$1 AND id=$2",
            )
            .bind(w)
            .bind(target)
            .fetch_one(&mut *t)
            .await?;
            let agent_id: Uuid = ed.get(0);
            let topic: String = ed.get(1);
            let subject: String = ed.get(2);
            let rejected = sqlx::query(
                "UPDATE actions SET status='rejected', decided_at=now() WHERE workspace_id=$1 AND edition_id=$2 AND status='pending'",
            )
            .bind(w)
            .bind(target)
            .execute(&mut *t)
            .await?
            .rows_affected();
            ensure!(
                rejected > 0,
                "No pending recipients remain for this edition."
            );
            insert_event(
                t,
                &a,
                "newsletter.revision_requested",
                None,
                json!({
                    "edition_id": target,
                    "topic": topic,
                    "subject": subject,
                    "feedback": feedback,
                    "rejected": rejected,
                    "agent_id": agent_id
                }),
            )
            .await?;
            json!({
                "kind": "edition",
                "id": target,
                "topic": topic,
                "rejected": rejected,
                "feedback": feedback
            })
        }
        "plan" => {
            let seen = version(&v)?;
            let row = sqlx::query(
                r#"SELECT p.approval, p.contact_id, p.campaign_id
                   FROM plan_details p
                   JOIN campaigns c ON c.workspace_id=p.workspace_id AND c.id=p.campaign_id
                   WHERE p.workspace_id=$1 AND p.id=$2 AND p.version=$3
                     AND p.status IN ('active','paused')
                     AND c.status NOT IN ('completed','cancelled')"#,
            )
            .bind(w)
            .bind(target)
            .bind(seen)
            .fetch_one(&mut *t)
            .await?;
            let approval: String = row.get(0);
            let contact_id: Uuid = row.get(1);
            let campaign_id: Uuid = row.get(2);
            ensure!(
                approval != "rejected",
                "This plan version is already rejected"
            );
            sqlx::query(
                "INSERT INTO plan_decisions(workspace_id,plan_id,plan_version,actor_id,approved) VALUES($1,$2,$3,$4,false)",
            )
            .bind(w)
            .bind(target)
            .bind(seen)
            .bind(a.id)
            .execute(&mut *t)
            .await?;
            insert_event(
                t,
                &a,
                "plan.revision_requested",
                Some(contact_id),
                json!({
                    "id": target,
                    "campaign_id": campaign_id,
                    "version": seen,
                    "feedback": feedback
                }),
            )
            .await?;
            json!({
                "kind": "plan",
                "id": target,
                "campaign_id": campaign_id,
                "version": seen,
                "approval": "rejected",
                "feedback": feedback
            })
        }
        _ => bail!("Unknown revision target kind"),
    };

    finish_owner_write(tx, &a, key, hash, out).await
}

/// Approve or decline all pending recipients of a newsletter edition using the same safety guards
/// as crm::approval_decide.
pub(super) async fn run_edition_decide(
    db: &PgPool,
    actor: &Actor,
    v: Value,
    header: Option<&str>,
) -> Result<Value> {
    let (mut tx, a, key, hash, replay) =
        begin_owner_write(db, actor, "console.edition_decide", &v, header).await?;
    if let Some(prior) = replay {
        return Ok(prior);
    }
    let w = a.workspace_id;
    let edition_id = id(&v, "id")?;
    let approve = flag(&v, "approve")?;
    let t = &mut *tx;

    // Ensure the edition belongs to this workspace.
    sqlx::query("SELECT 1 FROM editions WHERE workspace_id=$1 AND id=$2")
        .bind(w)
        .bind(edition_id)
        .fetch_one(&mut *t)
        .await?;

    let total_pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM actions WHERE workspace_id=$1 AND edition_id=$2 AND status='pending'",
    )
    .bind(w)
    .bind(edition_id)
    .fetch_one(&mut *t)
    .await?;
    ensure!(
        total_pending > 0,
        "No pending recipients remain for this edition."
    );

    let rows = if approve {
        sqlx::query(
            r#"UPDATE actions m SET status='simulated', decided_at=now()
               FROM contacts c, actors act
               WHERE m.workspace_id=$1 AND m.edition_id=$2 AND m.status='pending'
                 AND c.id=m.contact_id AND c.workspace_id=$1
                 AND act.id=m.actor_id AND act.workspace_id=$1
                 AND act.enabled AND act.send_mode='review' AND act.can_publish
                 AND EXISTS (
                     SELECT 1 FROM subscriptions s JOIN editions e
                       ON s.workspace_id=e.workspace_id AND e.topic=s.topic
                     WHERE s.workspace_id=m.workspace_id AND s.contact_id=c.id
                       AND s.subscribed AND e.id=m.edition_id
                 )
                 AND NOT c.suppressed AND c.version=m.contact_version
                 AND c.email=m.recipient AND m.created_at>now()-interval '24 hours'
               RETURNING m.id, m.contact_id, m.subject, m.status"#,
        )
        .bind(w)
        .bind(edition_id)
        .fetch_all(&mut *t)
        .await?
    } else {
        sqlx::query(
            r#"UPDATE actions SET status='rejected', decided_at=now()
               WHERE workspace_id=$1 AND edition_id=$2 AND status='pending'
               RETURNING id, contact_id, subject, status"#,
        )
        .bind(w)
        .bind(edition_id)
        .fetch_all(&mut *t)
        .await?
    };

    ensure!(
        !rows.is_empty(),
        "No pending recipients are eligible for approval. Check subscriptions, contact changes, expiry and agent permissions."
    );

    let event_kind = if approve {
        "message.approved"
    } else {
        "message.rejected"
    };
    for row in &rows {
        let action_id: Uuid = row.get(0);
        let contact_id: Uuid = row.get(1);
        let subject: String = row.get(2);
        let status: String = row.get(3);
        insert_event(
            t,
            &a,
            event_kind,
            Some(contact_id),
            json!({"id": action_id, "status": status, "subject": subject}),
        )
        .await?;
    }

    let updated = rows.len() as i64;
    let out = json!({
        "id": edition_id,
        "approve": approve,
        "updated": updated,
        "skipped": total_pending - updated
    });

    finish_owner_write(tx, &a, key, hash, out).await
}

#[cfg(test)]
#[path = "console_test.rs"]
mod tests;
