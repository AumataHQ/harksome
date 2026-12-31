//! Background worker for self-hosted local AI and enrichment jobs.
//!
//! Runs at most one ready job or recurring series per tick with per-workspace fair ordering.
//! Unscoped discovery reads only routing identifiers; all job details and mutations execute inside
//! `tenant_scope::enter` and `crm::fence`. No database transaction or connection is held across
//! external provider HTTP requests, and uncertain outcomes are never retried automatically.

use crate::{bring_keys, crm, local_ai, local_signals, tenant_scope};
use anyhow::{Result, ensure};
use chrono::{DateTime, Datelike, Duration as ChronoDuration, Utc};
use serde_json::Value;
use sqlx::{Connection, PgConnection, PgPool};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Maximum age of a claimed job before starting the external HTTP request.
const CLAIM_FRESH: Duration = Duration::from_secs(10);
/// Maximum duration of a single external provider HTTP request.
const INVOKE_TIMEOUT: Duration = Duration::from_secs(60);
/// Seconds a job may remain `running` before being reaped as hung.
/// Strictly larger than `CLAIM_FRESH + INVOKE_TIMEOUT` so active requests are not reaped.
const HUNG_AFTER_SECS: f64 = 180.0;
/// Maximum number of workspaces scanned per maintenance pass or fair-queue batch.
const BATCH_LIMIT: i64 = 32;

const REASON_UNSUPPORTED_ACTION: &str = "Unsupported action.";
const REASON_INVALID_SCHEDULE: &str = "Invalid schedule configuration.";
const REASON_CONTACT_REQUIRED: &str = "Contact is required for this action.";
const REASON_CONTACT_UNAVAILABLE: &str = "Contact changed or unavailable.";
const REASON_NOT_AUTHORIZED: &str = "Authority or configuration unavailable.";
const REASON_AUTHORITY_CHANGED: &str = "Authority or configuration changed before completion.";
const REASON_MONTHLY_LIMIT: &str = "Monthly request limit reached.";
const REASON_STALE_CLAIM: &str = "Job claim expired before provider request; not retried.";
const REASON_TIMEOUT: &str = "Provider request timed out; not retried.";
const REASON_CONNECT: &str = "Provider connection failed; not retried.";
const REASON_CREDENTIALS: &str = "Provider rejected credentials.";
const REASON_RATE_LIMIT: &str = "Provider rate limit reached; not retried.";
const REASON_REJECTED: &str = "Provider rejected the request.";
const REASON_UPSTREAM_SERVER: &str = "Provider returned a server error; not retried.";
const REASON_UNCONFIGURED: &str = "Provider is not configured.";
const REASON_PROVIDER_FAILED: &str = "Provider request failed; not retried.";
const REASON_INVALID_RESPONSE: &str = "Provider returned an invalid response.";
const REASON_SAVE_FAILED: &str = "Enrichment data could not be saved.";
const REASON_HUNG: &str = "Job hung before provider outcome was recorded; not retried.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActionKind {
    Ai { requires_contact: bool },
    Enrich { watch: bool },
}

impl ActionKind {
    fn parse(action: &str) -> Option<Self> {
        match action {
            "analyze" | "draft" => Some(Self::Ai {
                requires_contact: true,
            }),
            "strategy" | "campaign" | "newsletter" => Some(Self::Ai {
                requires_contact: false,
            }),
            "enrich" | "research" => Some(Self::Enrich { watch: false }),
            "watch" => Some(Self::Enrich { watch: true }),
            _ => None,
        }
    }

    const fn is_ai(self) -> bool {
        matches!(self, Self::Ai { .. })
    }

    const fn requires_contact(self) -> bool {
        match self {
            Self::Ai { requires_contact } => requires_contact,
            Self::Enrich { .. } => true,
        }
    }

    const fn allows_repeat_days(self, repeat_days: i32) -> bool {
        match self {
            Self::Ai { .. } => matches!(repeat_days, 1 | 7),
            Self::Enrich { watch: true } => repeat_days == 7,
            Self::Enrich { watch: false } => false,
        }
    }

    const fn valid_schedule(self, remaining: i32, repeat_days: i32) -> bool {
        if remaining < 0 || repeat_days < 0 {
            return false;
        }
        if remaining == 0 && repeat_days == 0 {
            return true;
        }
        self.allows_repeat_days(repeat_days)
    }
}

#[derive(sqlx::FromRow)]
struct JobRow {
    workspace_id: Uuid,
    actor_id: Uuid,
    contact_id: Option<Uuid>,
    contact_version: Option<i64>,
    action: String,
    objective: String,
    include_linkedin: bool,
    status: String,
    started_at: Option<DateTime<Utc>>,
    remaining: i32,
    repeat_days: i32,
    next_at: Option<DateTime<Utc>>,
}

struct ClaimedJob {
    workspace_id: Uuid,
    job_id: Uuid,
    kind: ActionKind,
    action: String,
    objective: String,
    context: Value,
    include_linkedin: bool,
    started_at: DateTime<Utc>,
    since: Instant,
}

enum ClaimOutcome {
    Skipped,
    Finished,
    Claimed(Box<ClaimedJob>),
}

enum SeriesOutcome {
    Skipped,
    Updated,
    Reserved(Uuid),
}

enum ContactCheck {
    Valid(Option<Value>),
    Invalid(&'static str),
}

enum InvokeOutcome {
    StaleClaim,
    TimedOut,
    Failed(&'static str),
    Succeeded(Value),
}

struct AiResult {
    answer: String,
    input_tokens: i64,
    output_tokens: i64,
}

/// Process at most one ready job or due recurring series, returning `true` when work was done.
pub(crate) async fn tick(db: &PgPool) -> Result<bool> {
    let now = db_now(db).await?;
    let mut did_work = false;

    did_work |= expire_completed(db, now).await?;
    did_work |= reap_hung(db, now).await?;

    let candidates: Vec<(Uuid, Uuid, bool)> = sqlx::query_as(
        r#"WITH ready AS (
               SELECT DISTINCT ON (workspace_id)
                   workspace_id,
                   id,
                   (status = 'done') AS is_series,
                   CASE WHEN status = 'queued' THEN created_at ELSE next_at END AS ready_at
               FROM local_jobs
               WHERE status = 'queued'
                  OR (
                      status = 'done'
                      AND remaining > 0
                      AND next_at IS NOT NULL
                      AND next_at <= $1
                  )
               ORDER BY
                   workspace_id,
                   (status = 'done') ASC,
                   CASE WHEN status = 'queued' THEN created_at ELSE next_at END ASC,
                   id ASC
           )
           SELECT r.workspace_id, r.id, r.is_series
           FROM ready r
           ORDER BY
               (
                   SELECT count(*)
                   FROM local_jobs act
                   WHERE act.workspace_id = r.workspace_id
                     AND act.status = 'running'
               ) ASC,
               (
                   SELECT max(coalesce(h.started_at, h.finished_at))
                   FROM local_jobs h
                   WHERE h.workspace_id = r.workspace_id
                     AND h.status <> 'cancelled'
                     AND (h.started_at IS NOT NULL OR h.finished_at IS NOT NULL)
               ) ASC NULLS FIRST,
               r.ready_at ASC,
               r.id ASC
           LIMIT $2"#,
    )
    .bind(now)
    .bind(BATCH_LIMIT)
    .fetch_all(db)
    .await?;

    for (workspace_id, job_id, is_series) in candidates {
        if is_series {
            match advance_series(db, workspace_id, job_id).await? {
                SeriesOutcome::Skipped => continue,
                SeriesOutcome::Updated => return Ok(true),
                SeriesOutcome::Reserved(next_job_id) => {
                    run_job(db, workspace_id, next_job_id).await?;
                    return Ok(true);
                }
            }
        } else if run_job(db, workspace_id, job_id).await? {
            return Ok(true);
        }
    }

    Ok(did_work)
}

async fn db_now(db: &PgPool) -> Result<DateTime<Utc>> {
    Ok(sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(db)
        .await?)
}

async fn tx_now(t: &mut PgConnection) -> Result<DateTime<Utc>> {
    Ok(sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(t)
        .await?)
}

fn utc_month_start(now: DateTime<Utc>) -> DateTime<Utc> {
    now.date_naive()
        .with_day(1)
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map_or(now, |dt| dt.and_utc())
}

fn next_schedule_at(
    kind: ActionKind,
    remaining: i32,
    repeat_days: i32,
    finished_at: DateTime<Utc>,
) -> (i32, Option<DateTime<Utc>>) {
    if remaining > 0 && kind.allows_repeat_days(repeat_days) {
        (
            remaining,
            Some(finished_at + ChronoDuration::days(i64::from(repeat_days))),
        )
    } else {
        (0, None)
    }
}

fn parse_token_count(value: &Value, key: &str) -> i64 {
    value
        .get(key)
        .and_then(Value::as_i64)
        .filter(|&n| n >= 0)
        .unwrap_or(0)
}

fn parse_ai_result(value: &Value) -> Option<AiResult> {
    let raw = value.get("answer")?.as_str()?;
    let cleaned = raw.replace('\0', "");
    let answer = cleaned.trim().to_owned();
    if answer.is_empty() {
        return None;
    }
    Some(AiResult {
        answer,
        input_tokens: parse_token_count(value, "input_tokens"),
        output_tokens: parse_token_count(value, "output_tokens"),
    })
}

fn valid_enrichment_payload(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    let has_known = obj.contains_key("profile") || obj.contains_key("signals");
    let profile_ok = obj
        .get("profile")
        .is_none_or(|v| v.is_object() || v.is_null());
    let signals_ok = obj
        .get("signals")
        .is_none_or(|v| v.is_array() || v.is_null());
    has_known && profile_ok && signals_ok
}

fn classify_invoke_error(err: &anyhow::Error) -> &'static str {
    if let Some(req) = err.downcast_ref::<reqwest::Error>() {
        if req.is_timeout() {
            return REASON_TIMEOUT;
        }
        if req.is_connect() {
            return REASON_CONNECT;
        }
        if let Some(status) = req.status() {
            return match status.as_u16() {
                401 | 403 => REASON_CREDENTIALS,
                429 => REASON_RATE_LIMIT,
                400..=499 => REASON_REJECTED,
                500..=599 => REASON_UPSTREAM_SERVER,
                _ => REASON_PROVIDER_FAILED,
            };
        }
        return REASON_PROVIDER_FAILED;
    }

    // Only inspect coarse phrases to pick a static reason; never persist raw provider text.
    let lower = err.to_string().to_ascii_lowercase();
    if lower.contains("timed out") || lower.contains("timeout") {
        REASON_TIMEOUT
    } else if lower.contains("not configured") || lower.contains("unconfigured") {
        REASON_UNCONFIGURED
    } else if lower.contains("rate limit") || lower.contains("too many requests") {
        REASON_RATE_LIMIT
    } else if lower.contains("unauthorized") || lower.contains("forbidden") {
        REASON_CREDENTIALS
    } else {
        REASON_PROVIDER_FAILED
    }
}

async fn expire_completed(db: &PgPool, now: DateTime<Utc>) -> Result<bool> {
    let workspaces: Vec<Uuid> = sqlx::query_scalar(
        r#"SELECT DISTINCT workspace_id
           FROM local_jobs
           WHERE status IN ('done', 'failed', 'cancelled')
             AND coalesce(finished_at, created_at) <= $1 - interval '30 days'
             AND (
                 (remaining = 0 AND next_at IS NULL AND coalesce(objective, '') <> '')
                 OR coalesce(answer, '') <> ''
             )
           ORDER BY workspace_id
           LIMIT $2"#,
    )
    .bind(now)
    .bind(BATCH_LIMIT)
    .fetch_all(db)
    .await?;

    let mut expired = false;
    for w in workspaces {
        let mut tx = db.begin().await?;
        tenant_scope::enter(&mut tx, w).await?;
        crm::fence(&mut tx, w).await?;
        let tx_time = tx_now(&mut tx).await?;
        let updated = sqlx::query(
            r#"UPDATE local_jobs
               SET objective = CASE WHEN remaining = 0 AND next_at IS NULL THEN '' ELSE objective END,
                   answer = ''
               WHERE workspace_id = $1
                 AND status IN ('done', 'failed', 'cancelled')
                 AND coalesce(finished_at, created_at) <= $2 - interval '30 days'
                 AND (
                     (remaining = 0 AND next_at IS NULL AND coalesce(objective, '') <> '')
                     OR coalesce(answer, '') <> ''
                 )"#,
        )
        .bind(w)
        .bind(tx_time)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        expired |= updated > 0;
    }
    Ok(expired)
}

async fn reap_hung(db: &PgPool, now: DateTime<Utc>) -> Result<bool> {
    let workspaces: Vec<Uuid> = sqlx::query_scalar(
        r#"SELECT DISTINCT workspace_id
           FROM local_jobs
           WHERE status = 'running'
             AND coalesce(started_at, created_at) <= $1 - make_interval(secs => $2)
           ORDER BY workspace_id
           LIMIT $3"#,
    )
    .bind(now)
    .bind(HUNG_AFTER_SECS)
    .bind(BATCH_LIMIT)
    .fetch_all(db)
    .await?;

    let mut reaped = false;
    for w in workspaces {
        let mut tx = db.begin().await?;
        tenant_scope::enter(&mut tx, w).await?;
        crm::fence(&mut tx, w).await?;
        let tx_time = tx_now(&mut tx).await?;
        let updated = sqlx::query(
            r#"UPDATE local_jobs
               SET status = 'failed',
                   answer = '',
                   reason = $3,
                   finished_at = $2,
                   remaining = 0,
                   next_at = NULL
               WHERE workspace_id = $1
                 AND status = 'running'
                 AND coalesce(started_at, created_at) <= $2 - make_interval(secs => $4)"#,
        )
        .bind(w)
        .bind(tx_time)
        .bind(REASON_HUNG)
        .bind(HUNG_AFTER_SECS)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        reaped |= updated > 0;
    }
    Ok(reaped)
}

async fn fetch_job_for_update(
    t: &mut PgConnection,
    w: Uuid,
    job_id: Uuid,
) -> Result<Option<JobRow>> {
    let row: Option<JobRow> = sqlx::query_as(
        r#"SELECT workspace_id,
                  actor_id,
                  contact_id,
                  contact_version,
                  action,
                  coalesce(objective, '') AS objective,
                  include_linkedin,
                  status,
                  started_at,
                  remaining,
                  repeat_days,
                  next_at
           FROM local_jobs
           WHERE workspace_id = $1 AND id = $2
           FOR UPDATE"#,
    )
    .bind(w)
    .bind(job_id)
    .fetch_optional(t)
    .await?;
    if let Some(job) = &row {
        ensure!(job.workspace_id == w, "Workspace scope mismatch");
    }
    Ok(row)
}

async fn clear_series(t: &mut PgConnection, w: Uuid, job_id: Uuid) -> Result<()> {
    sqlx::query(
        r#"UPDATE local_jobs
           SET remaining = 0,
               next_at = NULL
           WHERE workspace_id = $1 AND id = $2"#,
    )
    .bind(w)
    .bind(job_id)
    .execute(t)
    .await?;
    Ok(())
}

async fn fail_queued(
    t: &mut PgConnection,
    w: Uuid,
    job_id: Uuid,
    now: DateTime<Utc>,
    reason: &str,
) -> Result<()> {
    sqlx::query(
        r#"UPDATE local_jobs
           SET status = 'failed',
               answer = '',
               reason = $3,
               finished_at = $4,
               remaining = 0,
               next_at = NULL
           WHERE workspace_id = $1 AND id = $2 AND status = 'queued'"#,
    )
    .bind(w)
    .bind(job_id)
    .bind(reason)
    .bind(now)
    .execute(t)
    .await?;
    Ok(())
}

async fn fail_running(
    t: &mut PgConnection,
    w: Uuid,
    job_id: Uuid,
    now: DateTime<Utc>,
    reason: &str,
) -> Result<()> {
    sqlx::query(
        r#"UPDATE local_jobs
           SET status = 'failed',
               answer = '',
               reason = $3,
               finished_at = $4,
               remaining = 0,
               next_at = NULL
           WHERE workspace_id = $1 AND id = $2 AND status = 'running'"#,
    )
    .bind(w)
    .bind(job_id)
    .bind(reason)
    .bind(now)
    .execute(t)
    .await?;
    Ok(())
}

async fn within_monthly_limit(t: &mut PgConnection, w: Uuid, now: DateTime<Utc>) -> Result<bool> {
    let limit: i64 = sqlx::query_scalar(
        "SELECT coalesce((SELECT monthly_limit::bigint FROM local_controls WHERE workspace_id = $1), 0::bigint)",
    )
    .bind(w)
    .fetch_one(&mut *t)
    .await?;
    let limit = limit.min(local_ai::ceiling(t, w).await?);
    if limit <= 0 {
        return Ok(false);
    }
    let month_start = utc_month_start(now);
    let used_or_running: i64 = sqlx::query_scalar(
        r#"SELECT count(*)
           FROM local_jobs
           WHERE workspace_id = $1
             AND (
                 status = 'running'
                 OR (started_at IS NOT NULL AND started_at >= $2)
             )"#,
    )
    .bind(w)
    .bind(month_start)
    .fetch_one(&mut *t)
    .await?;
    Ok(used_or_running < limit)
}

async fn verify_contact(
    t: &mut PgConnection,
    w: Uuid,
    kind: ActionKind,
    contact_id: Option<Uuid>,
    contact_version: Option<i64>,
    include_linkedin: bool,
) -> Result<ContactCheck> {
    let Some(cid) = contact_id else {
        return if kind.requires_contact() {
            Ok(ContactCheck::Invalid(REASON_CONTACT_REQUIRED))
        } else {
            Ok(ContactCheck::Valid(None))
        };
    };
    let fetch_linkedin = !kind.is_ai() && include_linkedin;
    let Some((version, data)) = local_ai::contact_data(t, w, cid, fetch_linkedin).await? else {
        return Ok(ContactCheck::Invalid(REASON_CONTACT_UNAVAILABLE));
    };
    if contact_version != Some(version) {
        return Ok(ContactCheck::Invalid(REASON_CONTACT_UNAVAILABLE));
    }
    Ok(ContactCheck::Valid(Some(data)))
}

async fn advance_series(db: &PgPool, w: Uuid, job_id: Uuid) -> Result<SeriesOutcome> {
    let mut tx = db.begin().await?;
    tenant_scope::enter(&mut tx, w).await?;
    crm::fence(&mut tx, w).await?;
    let now = tx_now(&mut tx).await?;

    let Some(row) = fetch_job_for_update(&mut tx, w, job_id).await? else {
        tx.commit().await?;
        return Ok(SeriesOutcome::Skipped);
    };
    let is_due =
        row.status == "done" && row.remaining > 0 && row.next_at.is_some_and(|at| at <= now);
    if !is_due {
        tx.commit().await?;
        return Ok(SeriesOutcome::Skipped);
    }

    let Some(kind) = ActionKind::parse(&row.action) else {
        clear_series(&mut tx, w, job_id).await?;
        tx.commit().await?;
        return Ok(SeriesOutcome::Updated);
    };
    if !kind.allows_repeat_days(row.repeat_days) {
        clear_series(&mut tx, w, job_id).await?;
        tx.commit().await?;
        return Ok(SeriesOutcome::Updated);
    }
    if !local_ai::allowed(&mut tx, w, row.actor_id, kind.is_ai(), true).await? {
        clear_series(&mut tx, w, job_id).await?;
        tx.commit().await?;
        return Ok(SeriesOutcome::Updated);
    }
    let contact_check = verify_contact(
        &mut tx,
        w,
        kind,
        row.contact_id,
        row.contact_version,
        row.include_linkedin,
    )
    .await?;
    if matches!(contact_check, ContactCheck::Invalid(_)) {
        clear_series(&mut tx, w, job_id).await?;
        tx.commit().await?;
        return Ok(SeriesOutcome::Updated);
    }

    let slots = local_ai::remaining(&mut tx, w).await?;
    if slots <= 0 {
        let postponed_at = now + ChronoDuration::days(1);
        sqlx::query(
            r#"UPDATE local_jobs
               SET next_at = $3
               WHERE workspace_id = $1 AND id = $2"#,
        )
        .bind(w)
        .bind(job_id)
        .bind(postponed_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Ok(SeriesOutcome::Updated);
    }

    let next_id = Uuid::new_v4();
    let next_remaining = row.remaining - 1;
    sqlx::query(
        r#"INSERT INTO local_jobs (
               id,
               workspace_id,
               actor_id,
               contact_id,
               contact_version,
               action,
               objective,
               include_linkedin,
               status,
               answer,
               reason,
               created_at,
               started_at,
               finished_at,
               remaining,
               repeat_days,
               next_at,
               input_tokens,
               output_tokens
           )
           VALUES (
               $1, $2, $3, $4, $5, $6, $7, $8, 'queued', '', '', $9, NULL, NULL, $10, $11, NULL, 0, 0
           )"#,
    )
    .bind(next_id)
    .bind(w)
    .bind(row.actor_id)
    .bind(row.contact_id)
    .bind(row.contact_version)
    .bind(&row.action)
    .bind(&row.objective)
    .bind(row.include_linkedin)
    .bind(now)
    .bind(next_remaining)
    .bind(row.repeat_days)
    .execute(&mut *tx)
    .await?;

    clear_series(&mut tx, w, job_id).await?;
    tx.commit().await?;
    Ok(SeriesOutcome::Reserved(next_id))
}

async fn run_job(db: &PgPool, w: Uuid, job_id: Uuid) -> Result<bool> {
    match claim_job(db, w, job_id).await? {
        ClaimOutcome::Skipped => Ok(false),
        ClaimOutcome::Finished => Ok(true),
        ClaimOutcome::Claimed(claim) => {
            let outcome = execute_claim(&claim).await;
            settle_job(db, &claim, outcome).await?;
            Ok(true)
        }
    }
}

async fn claim_job(db: &PgPool, w: Uuid, job_id: Uuid) -> Result<ClaimOutcome> {
    let mut tx = db.begin().await?;
    tenant_scope::enter(&mut tx, w).await?;
    crm::fence(&mut tx, w).await?;
    let now = tx_now(&mut tx).await?;

    let Some(row) = fetch_job_for_update(&mut tx, w, job_id).await? else {
        tx.commit().await?;
        return Ok(ClaimOutcome::Skipped);
    };
    if row.status != "queued" {
        tx.commit().await?;
        return Ok(ClaimOutcome::Skipped);
    }

    let Some(kind) = ActionKind::parse(&row.action) else {
        fail_queued(&mut tx, w, job_id, now, REASON_UNSUPPORTED_ACTION).await?;
        tx.commit().await?;
        return Ok(ClaimOutcome::Finished);
    };
    if !kind.valid_schedule(row.remaining, row.repeat_days) {
        fail_queued(&mut tx, w, job_id, now, REASON_INVALID_SCHEDULE).await?;
        tx.commit().await?;
        return Ok(ClaimOutcome::Finished);
    }

    let recurring = row.remaining > 0 || row.repeat_days > 0;
    if !local_ai::allowed(&mut tx, w, row.actor_id, kind.is_ai(), recurring).await? {
        fail_queued(&mut tx, w, job_id, now, REASON_NOT_AUTHORIZED).await?;
        tx.commit().await?;
        return Ok(ClaimOutcome::Finished);
    }
    if !within_monthly_limit(&mut tx, w, now).await? {
        fail_queued(&mut tx, w, job_id, now, REASON_MONTHLY_LIMIT).await?;
        tx.commit().await?;
        return Ok(ClaimOutcome::Finished);
    }

    let contact_value = match verify_contact(
        &mut tx,
        w,
        kind,
        row.contact_id,
        row.contact_version,
        row.include_linkedin,
    )
    .await?
    {
        ContactCheck::Valid(data) => data,
        ContactCheck::Invalid(reason) => {
            fail_queued(&mut tx, w, job_id, now, reason).await?;
            tx.commit().await?;
            return Ok(ClaimOutcome::Finished);
        }
    };

    let context = if kind.is_ai() {
        local_signals::context(&mut tx, w, row.contact_id).await?
    } else {
        let Some(minimal_contact) = contact_value else {
            fail_queued(&mut tx, w, job_id, now, REASON_CONTACT_REQUIRED).await?;
            tx.commit().await?;
            return Ok(ClaimOutcome::Finished);
        };
        minimal_contact
    };

    let updated = sqlx::query(
        r#"UPDATE local_jobs
           SET status = 'running',
               started_at = $3,
               finished_at = NULL,
               next_at = NULL,
               reason = ''
           WHERE workspace_id = $1 AND id = $2 AND status = 'queued'"#,
    )
    .bind(w)
    .bind(job_id)
    .bind(now)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if updated != 1 {
        tx.commit().await?;
        return Ok(ClaimOutcome::Skipped);
    }

    let since = Instant::now();
    tx.commit().await?;

    Ok(ClaimOutcome::Claimed(Box::new(ClaimedJob {
        workspace_id: w,
        job_id,
        kind,
        action: row.action,
        objective: row.objective,
        context,
        include_linkedin: !kind.is_ai() && row.include_linkedin,
        started_at: now,
        since,
    })))
}

async fn execute_claim(claim: &ClaimedJob) -> InvokeOutcome {
    if claim.since.elapsed() > CLAIM_FRESH {
        return InvokeOutcome::StaleClaim;
    }
    match tokio::time::timeout(
        INVOKE_TIMEOUT,
        bring_keys::invoke(
            &claim.action,
            &claim.objective,
            &claim.context,
            claim.include_linkedin,
        ),
    )
    .await
    {
        Err(_) => InvokeOutcome::TimedOut,
        Ok(Err(err)) => InvokeOutcome::Failed(classify_invoke_error(&err)),
        Ok(Ok(value)) => InvokeOutcome::Succeeded(value),
    }
}

async fn settle_job(db: &PgPool, claim: &ClaimedJob, outcome: InvokeOutcome) -> Result<()> {
    let mut tx = db.begin().await?;
    tenant_scope::enter(&mut tx, claim.workspace_id).await?;
    crm::fence(&mut tx, claim.workspace_id).await?;
    let now = tx_now(&mut tx).await?;

    let Some(row) = fetch_job_for_update(&mut tx, claim.workspace_id, claim.job_id).await? else {
        tx.commit().await?;
        return Ok(());
    };
    if row.status != "running" || row.started_at != Some(claim.started_at) {
        tx.commit().await?;
        return Ok(());
    }

    let value = match outcome {
        InvokeOutcome::StaleClaim => {
            fail_running(
                &mut tx,
                claim.workspace_id,
                claim.job_id,
                now,
                REASON_STALE_CLAIM,
            )
            .await?;
            tx.commit().await?;
            return Ok(());
        }
        InvokeOutcome::TimedOut => {
            fail_running(
                &mut tx,
                claim.workspace_id,
                claim.job_id,
                now,
                REASON_TIMEOUT,
            )
            .await?;
            tx.commit().await?;
            return Ok(());
        }
        InvokeOutcome::Failed(reason) => {
            fail_running(&mut tx, claim.workspace_id, claim.job_id, now, reason).await?;
            tx.commit().await?;
            return Ok(());
        }
        InvokeOutcome::Succeeded(value) => value,
    };

    let recurring = row.remaining > 0 || row.repeat_days > 0;
    let allowed = local_ai::allowed(
        &mut tx,
        claim.workspace_id,
        row.actor_id,
        claim.kind.is_ai(),
        recurring,
    )
    .await?;
    if !allowed {
        fail_running(
            &mut tx,
            claim.workspace_id,
            claim.job_id,
            now,
            REASON_AUTHORITY_CHANGED,
        )
        .await?;
        tx.commit().await?;
        return Ok(());
    }

    let contact_check = verify_contact(
        &mut tx,
        claim.workspace_id,
        claim.kind,
        row.contact_id,
        row.contact_version,
        row.include_linkedin,
    )
    .await?;
    if let ContactCheck::Invalid(reason) = contact_check {
        fail_running(&mut tx, claim.workspace_id, claim.job_id, now, reason).await?;
        tx.commit().await?;
        return Ok(());
    }

    let (answer, input_tokens, output_tokens) = if claim.kind.is_ai() {
        let Some(parsed) = parse_ai_result(&value) else {
            fail_running(
                &mut tx,
                claim.workspace_id,
                claim.job_id,
                now,
                REASON_INVALID_RESPONSE,
            )
            .await?;
            tx.commit().await?;
            return Ok(());
        };
        (parsed.answer, parsed.input_tokens, parsed.output_tokens)
    } else {
        let Some(contact_id) = row.contact_id else {
            fail_running(
                &mut tx,
                claim.workspace_id,
                claim.job_id,
                now,
                REASON_CONTACT_REQUIRED,
            )
            .await?;
            tx.commit().await?;
            return Ok(());
        };
        if !valid_enrichment_payload(&value) {
            fail_running(
                &mut tx,
                claim.workspace_id,
                claim.job_id,
                now,
                REASON_INVALID_RESPONSE,
            )
            .await?;
            tx.commit().await?;
            return Ok(());
        }
        let mut sp = Connection::begin(&mut *tx).await?;
        match local_signals::save(&mut sp, claim.workspace_id, contact_id, &value).await {
            Ok(()) => sp.commit().await?,
            Err(_) => {
                sp.rollback().await?;
                fail_running(
                    &mut tx,
                    claim.workspace_id,
                    claim.job_id,
                    now,
                    REASON_SAVE_FAILED,
                )
                .await?;
                tx.commit().await?;
                return Ok(());
            }
        }
        (
            String::new(),
            parse_token_count(&value, "input_tokens"),
            parse_token_count(&value, "output_tokens"),
        )
    };

    let (next_remaining, next_at) =
        next_schedule_at(claim.kind, row.remaining, row.repeat_days, now);
    sqlx::query(
        r#"UPDATE local_jobs
           SET status = 'done',
               answer = $3,
               reason = '',
               finished_at = $4,
               remaining = $5,
               next_at = $6,
               input_tokens = $7,
               output_tokens = $8
           WHERE workspace_id = $1 AND id = $2 AND status = 'running'"#,
    )
    .bind(claim.workspace_id)
    .bind(claim.job_id)
    .bind(&answer)
    .bind(now)
    .bind(next_remaining)
    .bind(next_at)
    .bind(input_tokens)
    .bind(output_tokens)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;
    use chrono::TimeZone;
    use serde_json::json;

    #[test]
    fn action_classification_and_schedule_rules() {
        let analyze = ActionKind::parse("analyze").unwrap();
        assert!(analyze.is_ai());
        assert!(analyze.requires_contact());
        assert!(analyze.valid_schedule(0, 0));
        assert!(analyze.valid_schedule(2, 1));
        assert!(analyze.valid_schedule(0, 7));
        assert!(!analyze.valid_schedule(1, 0));
        assert!(!analyze.valid_schedule(1, 3));

        let strategy = ActionKind::parse("strategy").unwrap();
        assert!(strategy.is_ai());
        assert!(!strategy.requires_contact());
        assert!(strategy.valid_schedule(3, 7));

        let enrich = ActionKind::parse("enrich").unwrap();
        assert!(!enrich.is_ai());
        assert!(enrich.requires_contact());
        assert!(enrich.valid_schedule(0, 0));
        assert!(!enrich.valid_schedule(1, 7));

        let watch = ActionKind::parse("watch").unwrap();
        assert!(!watch.is_ai());
        assert!(watch.requires_contact());
        assert!(watch.valid_schedule(0, 0));
        assert!(watch.valid_schedule(2, 7));
        assert!(watch.valid_schedule(0, 7));
        assert!(!watch.valid_schedule(2, 1));

        assert!(ActionKind::parse("unknown").is_none());
    }

    #[test]
    fn parses_ai_and_enrichment_payloads_strictly() {
        let ai = parse_ai_result(&json!({
            "answer": "  Draft summary\nSecond line\0  ",
            "input_tokens": 120,
            "output_tokens": 45
        }))
        .unwrap();
        assert_eq!(ai.answer, "Draft summary\nSecond line");
        assert_eq!(ai.input_tokens, 120);
        assert_eq!(ai.output_tokens, 45);

        assert!(parse_ai_result(&json!({"answer": "   "})).is_none());
        assert!(parse_ai_result(&json!({"output": "missing answer"})).is_none());

        assert!(valid_enrichment_payload(&json!({
            "profile": {"headline": "VP Engineering"},
            "signals": [{"kind": "funding", "summary": "Series A"}]
        })));
        assert!(valid_enrichment_payload(&json!({"signals": []})));
        assert!(!valid_enrichment_payload(&json!({})));
        assert!(!valid_enrichment_payload(&json!({
            "profile": "invalid",
            "signals": []
        })));
    }

    #[test]
    fn error_classification_withholds_raw_text() {
        let secret = "sk-fictional-secret-token-value";
        let err = anyhow!("upstream failed with key {secret} on https://example.invalid");
        let reason = classify_invoke_error(&err);
        assert_eq!(reason, REASON_PROVIDER_FAILED);
        assert!(!reason.contains(secret));
        assert!(!reason.contains("example.invalid"));

        let timeout_err = anyhow!("request timed out calling https://example.invalid?k={secret}");
        assert_eq!(classify_invoke_error(&timeout_err), REASON_TIMEOUT);
    }

    #[test]
    fn utc_month_start_and_next_schedule_calculations() {
        let now = Utc.with_ymd_and_hms(2026, 7, 19, 14, 30, 0).unwrap();
        assert_eq!(
            utc_month_start(now),
            Utc.with_ymd_and_hms(2026, 7, 1, 0, 0, 0).unwrap()
        );

        let watch = ActionKind::parse("watch").unwrap();
        let (rem, next) = next_schedule_at(watch, 2, 7, now);
        assert_eq!(rem, 2);
        assert_eq!(next, Some(now + ChronoDuration::days(7)));

        let (rem_done, next_done) = next_schedule_at(watch, 0, 7, now);
        assert_eq!(rem_done, 0);
        assert_eq!(next_done, None);
    }
}
