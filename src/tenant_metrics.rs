//! Multi-tenant workspace summaries, unified inbox, usage metering, and non-PII platform metrics.

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const MAX_RAW_EMAIL_BYTES: usize = 1_024;
const MAX_EMAIL_BYTES: usize = 320;
const MAX_NAME_CHARS: usize = 256;
const MAX_LABEL_CHARS: usize = 64;
const MAX_TITLE_CHARS: usize = 200;
const MAX_BRAND_BYTES: usize = 65_536;
const MAX_DETAIL_BYTES: i32 = 65_536;
const MAX_WORKSPACES: i64 = 1_000;
const MAX_INBOX_ITEMS: i64 = 100;
const MAX_PLATFORM_ORGS: i64 = 1_000;

#[derive(sqlx::FromRow)]
struct WorkspaceRow {
    id: Uuid,
    name: String,
    organization_id: Option<Uuid>,
    organization: String,
    kind: String,
    role: String,
    contacts: i64,
    campaigns: i64,
    pending: i64,
    replies: i64,
    brand_json: String,
}

#[derive(sqlx::FromRow)]
struct InboxRow {
    workspace_id: Uuid,
    workspace: String,
    kind: String,
    title: String,
    at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct UsageRow {
    workspaces: i64,
    seats: i64,
    contacts: i64,
    emails: i64,
    api_calls: i64,
}

#[derive(sqlx::FromRow)]
struct PlatformOrgRow {
    name: String,
    kind: String,
    plan: String,
    status: String,
    workspaces: i64,
    seats: i64,
    contacts: i64,
}

fn normalize_email(raw: &str) -> Option<String> {
    if raw.len() > MAX_RAW_EMAIL_BYTES {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_EMAIL_BYTES
        || trimmed.chars().any(char::is_control)
    {
        return None;
    }
    Some(trimmed.to_lowercase())
}

fn bound_text(raw: &str, max_chars: usize, fallback: &str) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut pending_space = false;
    for ch in raw.chars() {
        if ch.is_control() {
            if !out.is_empty() && !out.ends_with(' ') {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            if count + 1 >= max_chars {
                break;
            }
            out.push(' ');
            count += 1;
            pending_space = false;
        }
        if count >= max_chars {
            break;
        }
        out.push(ch);
        count += 1;
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        fallback.to_owned()
    } else if trimmed.len() == out.len() {
        out
    } else {
        trimmed.to_owned()
    }
}

fn sanitize_title(raw: &str, max_chars: usize, fallback: &str) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut need_space = false;
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !out.is_empty() {
                need_space = true;
            }
            continue;
        }
        if need_space {
            if count + 1 >= max_chars {
                break;
            }
            out.push(' ');
            count += 1;
            need_space = false;
        }
        if count >= max_chars {
            break;
        }
        out.push(ch);
        count += 1;
    }
    if out.is_empty() {
        fallback.to_owned()
    } else {
        out
    }
}

fn parse_brand(raw: &str) -> Value {
    if raw.len() > MAX_BRAND_BYTES {
        return json!({});
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(map)) => Value::Object(map),
        _ => json!({}),
    }
}

/// Return enabled human member workspaces scoped to `email` with summary counters and brand JSON.
pub(crate) async fn workspaces(db: &PgPool, email: &str) -> Result<Value> {
    let Some(email) = normalize_email(email) else {
        return Ok(Value::Array(Vec::new()));
    };

    let rows = sqlx::query_as::<_, WorkspaceRow>(
        r#"WITH member_ws AS (
               SELECT
                   id,
                   name,
                   organization_id,
                   organization,
                   kind,
                   role,
                   brand_json
               FROM (
                   SELECT DISTINCT ON (w.id)
                       w.id,
                       left(coalesce(w.name, ''), 256) AS name,
                       w.organization_id,
                       left(coalesce(o.name, ''), 256) AS organization,
                       left(coalesce(o.kind, 'direct'), 64) AS kind,
                       left(coalesce(m.role, 'viewer'), 64) AS role,
                       (CASE
                           WHEN w.brand IS NULL THEN '{}'::jsonb
                           WHEN pg_column_size(w.brand) > $3 THEN '{}'::jsonb
                           WHEN jsonb_typeof(w.brand) <> 'object' THEN '{}'::jsonb
                           WHEN octet_length(w.brand::text) > $3 THEN '{}'::jsonb
                           ELSE w.brand
                       END)::text AS brand_json
                   FROM workspace_members m
                   JOIN actors a
                     ON a.workspace_id = m.workspace_id
                    AND a.id = m.actor_id
                   JOIN workspaces w
                     ON w.id = m.workspace_id
                   LEFT JOIN organizations o
                     ON o.id = w.organization_id
                   WHERE lower(m.email) = $1
                     AND a.enabled
                     AND a.human
                     AND NOT EXISTS (
                         SELECT 1
                         FROM system_actors sa
                         WHERE sa.workspace_id = a.workspace_id
                           AND sa.actor_id = a.id
                     )
                   ORDER BY
                       w.id,
                       CASE lower(coalesce(m.role, ''))
                           WHEN 'owner' THEN 0
                           WHEN 'admin' THEN 1
                           WHEN 'approver' THEN 2
                           WHEN 'operator' THEN 3
                           ELSE 4
                       END,
                       m.created_at ASC NULLS LAST,
                       m.actor_id ASC
               ) deduped
               ORDER BY lower(name) ASC, id ASC
               LIMIT $2
           ),
           contact_counts AS (
               SELECT workspace_id, count(*)::bigint AS cnt
               FROM contacts
               WHERE workspace_id IN (SELECT id FROM member_ws)
               GROUP BY workspace_id
           ),
           campaign_counts AS (
               SELECT workspace_id, count(*)::bigint AS cnt
               FROM campaigns
               WHERE workspace_id IN (SELECT id FROM member_ws)
               GROUP BY workspace_id
           ),
           pending_one_off AS (
               SELECT workspace_id, count(*)::bigint AS cnt
               FROM actions
               WHERE workspace_id IN (SELECT id FROM member_ws)
                 AND status = 'pending'
                 AND edition_id IS NULL
                 AND touch_id IS NULL
               GROUP BY workspace_id
           ),
           pending_editions AS (
               SELECT e.workspace_id, count(*)::bigint AS cnt
               FROM editions e
               WHERE e.workspace_id IN (SELECT id FROM member_ws)
                 AND EXISTS (
                     SELECT 1
                     FROM actions m
                     WHERE m.workspace_id = e.workspace_id
                       AND m.edition_id = e.id
                       AND m.status = 'pending'
                 )
               GROUP BY e.workspace_id
           ),
           pending_broadcasts AS (
               SELECT workspace_id, count(*)::bigint AS cnt
               FROM broadcast_editions
               WHERE workspace_id IN (SELECT id FROM member_ws)
                 AND status = 'pending_authorization'
               GROUP BY workspace_id
           ),
           pending_plans AS (
               SELECT p.workspace_id, count(*)::bigint AS cnt
               FROM plan_details p
               JOIN campaigns c
                 ON c.workspace_id = p.workspace_id
                AND c.id = p.campaign_id
               WHERE p.workspace_id IN (SELECT id FROM member_ws)
                 AND p.status IN ('active', 'paused')
                 AND c.status NOT IN ('completed', 'cancelled')
                 AND p.approval = 'pending'
               GROUP BY p.workspace_id
           ),
           pending_invitations AS (
               SELECT workspace_id, count(*)::bigint AS cnt
               FROM linkedin_invitations
               WHERE workspace_id IN (SELECT id FROM member_ws)
                 AND status = 'prepared'
               GROUP BY workspace_id
           ),
           reply_counts AS (
               SELECT workspace_id, count(*)::bigint AS cnt
               FROM events
               WHERE workspace_id IN (SELECT id FROM member_ws)
                 AND kind = 'message.inbound'
               GROUP BY workspace_id
           )
           SELECT
               mw.id,
               mw.name,
               mw.organization_id,
               mw.organization,
               mw.kind,
               mw.role,
               coalesce(ct.cnt, 0)::bigint AS contacts,
               coalesce(cp.cnt, 0)::bigint AS campaigns,
               (
                   coalesce(po.cnt, 0)
                   + coalesce(pe.cnt, 0)
                   + coalesce(pb.cnt, 0)
                   + coalesce(pp.cnt, 0)
                   + coalesce(pi.cnt, 0)
               )::bigint AS pending,
               coalesce(rp.cnt, 0)::bigint AS replies,
               mw.brand_json
           FROM member_ws mw
           LEFT JOIN contact_counts ct ON ct.workspace_id = mw.id
           LEFT JOIN campaign_counts cp ON cp.workspace_id = mw.id
           LEFT JOIN pending_one_off po ON po.workspace_id = mw.id
           LEFT JOIN pending_editions pe ON pe.workspace_id = mw.id
           LEFT JOIN pending_broadcasts pb ON pb.workspace_id = mw.id
           LEFT JOIN pending_plans pp ON pp.workspace_id = mw.id
           LEFT JOIN pending_invitations pi ON pi.workspace_id = mw.id
           LEFT JOIN reply_counts rp ON rp.workspace_id = mw.id
           ORDER BY lower(mw.name) ASC, mw.id ASC"#,
    )
    .bind(email)
    .bind(MAX_WORKSPACES)
    .bind(MAX_BRAND_BYTES as i32)
    .fetch_all(db)
    .await?;

    let items = rows
        .into_iter()
        .map(|row| {
            json!({
                "id": row.id,
                "name": bound_text(&row.name, MAX_NAME_CHARS, ""),
                "organization_id": row.organization_id,
                "organization": bound_text(&row.organization, MAX_NAME_CHARS, ""),
                "kind": bound_text(&row.kind, MAX_LABEL_CHARS, "direct"),
                "role": bound_text(&row.role, MAX_LABEL_CHARS, "viewer"),
                "contacts": row.contacts,
                "campaigns": row.campaigns,
                "pending": row.pending,
                "replies": row.replies,
                "brand": parse_brand(&row.brand_json),
            })
        })
        .collect();

    Ok(Value::Array(items))
}

/// Return up to 100 latest pending approvals and inbound replies across authorized workspaces.
pub(crate) async fn inbox(db: &PgPool, email: &str) -> Result<Value> {
    inbox_for(db, email, None).await
}
pub(crate) async fn inbox_for(db: &PgPool, email: &str, workspace: Option<Uuid>) -> Result<Value> {
    let Some(email) = normalize_email(email) else {
        return Ok(json!({ "items": [] }));
    };

    let rows = sqlx::query_as::<_, InboxRow>(
        r#"WITH authorized_workspaces AS (
               SELECT id, name
               FROM (
                   SELECT DISTINCT ON (w.id)
                       w.id,
                       left(coalesce(w.name, ''), 256) AS name
                   FROM workspace_members m
                   JOIN actors a
                     ON a.workspace_id = m.workspace_id
                    AND a.id = m.actor_id
                   JOIN workspaces w
                     ON w.id = m.workspace_id
                   WHERE lower(m.email) = $1 AND ($5::uuid IS NULL OR w.id=$5)
                     AND a.enabled
                     AND a.human
                     AND NOT EXISTS (
                         SELECT 1
                         FROM system_actors sa
                         WHERE sa.workspace_id = a.workspace_id
                           AND sa.actor_id = a.id
                     )
                   ORDER BY w.id
               ) deduped
               ORDER BY id ASC
               LIMIT $2
           ),
           pending_one_off AS (
               SELECT
                   aw.id AS workspace_id,
                   aw.name AS workspace,
                   'message'::text AS kind,
                   coalesce(
                       nullif(btrim(left(m.subject, 240)), ''),
                       nullif(btrim(left(m.recipient, 240)), ''),
                       'Pending message'
                   ) AS title,
                   m.created_at AS at
               FROM actions m
               JOIN authorized_workspaces aw ON aw.id = m.workspace_id
               WHERE m.status = 'pending'
                 AND m.edition_id IS NULL
                 AND m.touch_id IS NULL
               ORDER BY m.created_at DESC, m.id DESC
               LIMIT $3
           ),
           pending_editions AS (
               SELECT
                   aw.id AS workspace_id,
                   aw.name AS workspace,
                   'newsletter'::text AS kind,
                   coalesce(
                       nullif(btrim(left(e.subject, 240)), ''),
                       nullif(btrim(left(e.topic, 240)), ''),
                       'Newsletter'
                   ) AS title,
                   e.created_at AS at
               FROM editions e
               JOIN authorized_workspaces aw ON aw.id = e.workspace_id
               WHERE EXISTS (
                   SELECT 1
                   FROM actions m
                   WHERE m.workspace_id = e.workspace_id
                     AND m.edition_id = e.id
                     AND m.status = 'pending'
               )
               ORDER BY e.created_at DESC, e.id DESC
               LIMIT $3
           ),
           pending_broadcasts AS (
               SELECT
                   aw.id AS workspace_id,
                   aw.name AS workspace,
                   'newsletter'::text AS kind,
                   coalesce(
                       nullif(btrim(left(be.subject, 240)), ''),
                       nullif(btrim(left(be.topic, 240)), ''),
                       'Newsletter'
                   ) AS title,
                   be.updated_at AS at
               FROM broadcast_editions be
               JOIN authorized_workspaces aw ON aw.id = be.workspace_id
               WHERE be.status = 'pending_authorization'
               ORDER BY be.updated_at DESC, be.id DESC
               LIMIT $3
           ),
           pending_plans AS (
               SELECT
                   aw.id AS workspace_id,
                   aw.name AS workspace,
                   'campaign'::text AS kind,
                   CASE
                       WHEN btrim(left(coalesce(c.name, ''), 120)) <> ''
                        AND btrim(left(coalesce(ct.name, ''), 120)) <> ''
                           THEN btrim(left(c.name, 120)) || ' · ' || btrim(left(ct.name, 120))
                       WHEN btrim(left(coalesce(c.name, ''), 240)) <> ''
                           THEN btrim(left(c.name, 240))
                       WHEN btrim(left(coalesce(ct.name, ''), 240)) <> ''
                           THEN btrim(left(ct.name, 240))
                       ELSE 'Campaign plan'
                   END AS title,
                   p.updated_at AS at
               FROM plan_details p
               JOIN authorized_workspaces aw ON aw.id = p.workspace_id
               JOIN campaigns c
                 ON c.workspace_id = p.workspace_id
                AND c.id = p.campaign_id
               JOIN contacts ct
                 ON ct.workspace_id = p.workspace_id
                AND ct.id = p.contact_id
               WHERE p.status IN ('active', 'paused')
                 AND c.status NOT IN ('completed', 'cancelled')
                 AND p.approval = 'pending'
               ORDER BY p.updated_at DESC, p.id DESC
               LIMIT $3
           ),
           pending_invitations AS (
               SELECT
                   aw.id AS workspace_id,
                   aw.name AS workspace,
                   'invitation'::text AS kind,
                   coalesce(
                       nullif(btrim(left(ct.name, 240)), ''),
                       'LinkedIn invitation'
                   ) AS title,
                   li.updated_at AS at
               FROM linkedin_invitations li
               JOIN authorized_workspaces aw ON aw.id = li.workspace_id
               JOIN contacts ct
                 ON ct.workspace_id = li.workspace_id
                AND ct.id = li.contact_id
               WHERE li.status = 'prepared'
               ORDER BY li.updated_at DESC, li.id DESC
               LIMIT $3
           ),
           recent_replies AS (
               SELECT
                   aw.id AS workspace_id,
                   aw.name AS workspace,
                   'reply'::text AS kind,
                   CASE
                       WHEN pg_column_size(e.detail) > $4
                           THEN coalesce(nullif(btrim(left(ct.name, 240)), ''), 'Reply')
                       WHEN jsonb_typeof(e.detail) = 'object'
                        AND jsonb_typeof(e.detail->'subject') = 'string'
                        AND btrim(left(e.detail->>'subject', 240)) <> ''
                           THEN btrim(left(e.detail->>'subject', 240))
                       WHEN jsonb_typeof(e.detail) = 'object'
                        AND jsonb_typeof(e.detail->'body') = 'string'
                        AND btrim(left(e.detail->>'body', 240)) <> ''
                           THEN btrim(left(e.detail->>'body', 240))
                       ELSE coalesce(nullif(btrim(left(ct.name, 240)), ''), 'Reply')
                   END AS title,
                   e.created_at AS at
               FROM events e
               JOIN authorized_workspaces aw ON aw.id = e.workspace_id
               LEFT JOIN contacts ct
                 ON ct.workspace_id = e.workspace_id
                AND ct.id = e.contact_id
               WHERE e.kind = 'message.inbound'
               ORDER BY e.created_at DESC, e.id DESC
               LIMIT $3
           ),
           unified AS (
               SELECT workspace_id, workspace, kind, title, at FROM pending_one_off
               UNION ALL
               SELECT workspace_id, workspace, kind, title, at FROM pending_editions
               UNION ALL
               SELECT workspace_id, workspace, kind, title, at FROM pending_broadcasts
               UNION ALL
               SELECT workspace_id, workspace, kind, title, at FROM pending_plans
               UNION ALL
               SELECT workspace_id, workspace, kind, title, at FROM pending_invitations
               UNION ALL
               SELECT workspace_id, workspace, kind, title, at FROM recent_replies
           )
           SELECT workspace_id, workspace, kind, title, at
           FROM unified
           ORDER BY at DESC, workspace_id ASC, kind ASC, title ASC
           LIMIT $3"#,
    )
    .bind(email)
    .bind(MAX_WORKSPACES)
    .bind(MAX_INBOX_ITEMS)
    .bind(MAX_DETAIL_BYTES)
    .bind(workspace)
    .fetch_all(db)
    .await?;

    let items: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            let fallback = match row.kind.as_str() {
                "reply" => "Reply",
                "campaign" => "Campaign plan",
                "newsletter" => "Newsletter",
                "invitation" => "LinkedIn invitation",
                _ => "Pending approval",
            };
            json!({
                "workspace_id": row.workspace_id,
                "workspace": bound_text(&row.workspace, MAX_NAME_CHARS, ""),
                "kind": row.kind,
                "title": sanitize_title(&row.title, MAX_TITLE_CHARS, fallback),
                "at": row.at,
            })
        })
        .collect();

    Ok(json!({ "items": items }))
}

/// Return current organization consumption: workspaces, enabled seats, contacts, actual monthly
/// email deliveries, and monthly metered API calls.
pub(crate) async fn usage(db: &PgPool, org: Uuid) -> Result<Value> {
    let row = sqlx::query_as::<_, UsageRow>(
        r#"WITH bounds AS (
               SELECT
                   date_trunc('month', now() AT TIME ZONE 'UTC')::date AS month_start_day,
                   (date_trunc('month', now() AT TIME ZONE 'UTC') + interval '1 month')::date
                       AS next_month_day,
                   (date_trunc('month', now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC')
                       AS month_start_at,
                   ((date_trunc('month', now() AT TIME ZONE 'UTC') + interval '1 month')
                       AT TIME ZONE 'UTC') AS next_month_at
           ),
           org_workspaces AS (
               SELECT id
               FROM workspaces
               WHERE organization_id = $1
           )
           SELECT
               (SELECT count(*) FROM org_workspaces)::bigint AS workspaces,
               (SELECT count(DISTINCT lower(m.email))
                FROM workspace_members m
                JOIN actors a
                  ON a.workspace_id = m.workspace_id
                 AND a.id = m.actor_id
                WHERE m.workspace_id IN (SELECT id FROM org_workspaces)
                  AND a.enabled
                  AND a.human
                  AND NOT EXISTS (
                      SELECT 1
                      FROM system_actors sa
                      WHERE sa.workspace_id = a.workspace_id
                        AND sa.actor_id = a.id
                  ))::bigint AS seats,
               (SELECT count(*)
                FROM contacts c
                WHERE c.workspace_id IN (SELECT id FROM org_workspaces))::bigint AS contacts,
               (
                   (SELECT count(*)
                    FROM broadcast_deliveries bd
                    CROSS JOIN bounds b
                    WHERE bd.workspace_id IN (SELECT id FROM org_workspaces)
                      AND bd.status IN (
                          'accepted', 'delivered', 'bounced', 'complained', 'unsubscribed'
                      )
                      AND coalesce(bd.sent_at, bd.created_at) >= b.month_start_at
                      AND coalesce(bd.sent_at, bd.created_at) < b.next_month_at)
                   +
                   (SELECT count(*)
                    FROM actions m
                    CROSS JOIN bounds b
                    WHERE m.workspace_id IN (SELECT id FROM org_workspaces)
                      AND m.channel = 'email'
                      AND m.status IN ('accepted', 'delivered')
                      AND coalesce(m.decided_at, m.created_at) >= b.month_start_at
                      AND coalesce(m.decided_at, m.created_at) < b.next_month_at)
                   +
                   (SELECT count(*)
                    FROM unipile_deliveries ud
                    CROSS JOIN bounds b
                    WHERE ud.workspace_id IN (SELECT id FROM org_workspaces)
                      AND ud.channel = 'email'
                      AND ud.status = 'sent'
                      AND ud.action_id IS NULL
                      AND ud.created_at >= b.month_start_at
                      AND ud.created_at < b.next_month_at)
               )::bigint AS emails,
               (SELECT GREATEST(
                    0::numeric,
                    LEAST(COALESCE(SUM(u.api_calls), 0::numeric), 9223372036854775807::numeric)
                )::bigint
                FROM workspace_api_usage u
                CROSS JOIN bounds b
                WHERE u.workspace_id IN (SELECT id FROM org_workspaces)
                  AND u.day >= b.month_start_day
                  AND u.day < b.next_month_day) AS api_calls"#,
    )
    .bind(org)
    .fetch_one(db)
    .await?;

    Ok(json!({
        "workspaces": row.workspaces,
        "seats": row.seats,
        "contacts": row.contacts,
        "emails": row.emails,
        "api_calls": row.api_calls,
    }))
}

/// Atomically increment the daily API call counter for `workspace`.
pub(crate) async fn meter(db: &PgPool, workspace: Uuid) -> Result<()> {
    sqlx::query(
        r#"INSERT INTO workspace_api_usage (workspace_id, day, api_calls, updated_at)
           SELECT w.id, (now() AT TIME ZONE 'UTC')::date, 1, now()
           FROM workspaces w
           WHERE w.id = $1
           ON CONFLICT (workspace_id, day) DO UPDATE
           SET api_calls = CASE
                   WHEN workspace_api_usage.api_calls < 9223372036854775807
                   THEN workspace_api_usage.api_calls + 1
                   ELSE workspace_api_usage.api_calls
               END,
               updated_at = now()"#,
    )
    .bind(workspace)
    .execute(db)
    .await?;
    Ok(())
}

/// Return non-PII organization counts across the platform.
pub(crate) async fn platform(db: &PgPool) -> Result<Value> {
    let rows = sqlx::query_as::<_, PlatformOrgRow>(
        r#"WITH orgs AS (
               SELECT
                   o.id,
                   left(coalesce(o.name, ''), 256) AS name,
                   left(coalesce(o.kind, 'direct'), 64) AS kind,
                   left(coalesce(o.plan, 'trial'), 64) AS plan,
                   left(coalesce(o.status, 'trialing'), 64) AS status,
                   o.created_at
               FROM organizations o
               ORDER BY o.created_at ASC NULLS LAST, lower(coalesce(o.name, '')) ASC, o.id ASC
               LIMIT $1
           ),
           ws_counts AS (
               SELECT w.organization_id, count(*)::bigint AS cnt
               FROM workspaces w
               WHERE w.organization_id IN (SELECT id FROM orgs)
               GROUP BY w.organization_id
           ),
           seat_counts AS (
               SELECT w.organization_id, count(DISTINCT lower(m.email))::bigint AS cnt
               FROM workspace_members m
               JOIN workspaces w ON w.id = m.workspace_id
               JOIN actors a
                 ON a.workspace_id = m.workspace_id
                AND a.id = m.actor_id
               WHERE w.organization_id IN (SELECT id FROM orgs)
                 AND a.enabled
                 AND a.human
                 AND NOT EXISTS (
                     SELECT 1
                     FROM system_actors sa
                     WHERE sa.workspace_id = a.workspace_id
                       AND sa.actor_id = a.id
                 )
               GROUP BY w.organization_id
           ),
           contact_counts AS (
               SELECT w.organization_id, count(*)::bigint AS cnt
               FROM contacts c
               JOIN workspaces w ON w.id = c.workspace_id
               WHERE w.organization_id IN (SELECT id FROM orgs)
               GROUP BY w.organization_id
           )
           SELECT
               o.name,
               o.kind,
               o.plan,
               o.status,
               coalesce(ws.cnt, 0)::bigint AS workspaces,
               coalesce(s.cnt, 0)::bigint AS seats,
               coalesce(ct.cnt, 0)::bigint AS contacts
           FROM orgs o
           LEFT JOIN ws_counts ws ON ws.organization_id = o.id
           LEFT JOIN seat_counts s ON s.organization_id = o.id
           LEFT JOIN contact_counts ct ON ct.organization_id = o.id
           ORDER BY o.created_at ASC NULLS LAST, lower(o.name) ASC, o.id ASC"#,
    )
    .bind(MAX_PLATFORM_ORGS)
    .fetch_all(db)
    .await?;

    let organizations: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            json!({
                "name": bound_text(&row.name, MAX_NAME_CHARS, ""),
                "kind": bound_text(&row.kind, MAX_LABEL_CHARS, "direct"),
                "plan": bound_text(&row.plan, MAX_LABEL_CHARS, "trial"),
                "status": bound_text(&row.status, MAX_LABEL_CHARS, "trialing"),
                "workspaces": row.workspaces,
                "seats": row.seats,
                "contacts": row.contacts,
            })
        })
        .collect();

    Ok(json!({ "organizations": organizations }))
}

#[cfg(test)]
#[path = "tenant_metrics_test.rs"]
mod tests;
