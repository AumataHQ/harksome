//! Sends the due touches of approved plans, with no agent or model connected.
//!
//! Any number of workers can run. A claim is committed before the provider is called, so a crash leaves a row that says
//! a message may have gone out. Nothing sends that touch again until the provider has said it never received it.
use super::*;
#[path = "provider.rs"]
mod provider;
#[path = "unipile_dispatch.rs"]
mod unipile_dispatch;
#[cfg(test)]
use provider::Simulation;
use provider::{Answer, DispatchMode, Lookup, Message, Provider};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::watch, time::Instant};
use unipile_dispatch::ProductionProvider;

const POLL: Duration = Duration::from_secs(10);
const AFTER_ERROR: Duration = Duration::from_secs(30);
/// Grace window before the first poll completes so startup does not flap.
const STARTUP_GRACE: Duration = Duration::from_secs(30);
/// Maximum time without progress inside an active turn (exceeds send_timeout + lookup).
const PROGRESS_STALE: Duration = Duration::from_secs(60);
/// Maximum time between completed polls while idle (covers POLL, AFTER_ERROR and a send timeout).
const IDLE_STALE: Duration = Duration::from_secs(90);
/// Consecutive failed or panicked turns before the worker is reported unhealthy.
const UNHEALTHY_FAILURES: u32 = 3;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerHealthSnapshot {
    pub healthy: bool,
    pub status: &'static str,
    pub running: bool,
    pub successful_polls: u64,
    pub consecutive_failures: u32,
    pub last_poll_at: Option<DateTime<Utc>>,
}

struct HealthState {
    started_at: Instant,
    running: bool,
    stopped: bool,
    in_progress_beat: Option<Instant>,
    last_ok_instant: Option<Instant>,
    last_poll_at: Option<DateTime<Utc>>,
    successful_polls: u64,
    consecutive_failures: u32,
}

/// Process-local delivery worker health tracked from observed poll outcomes and turn progress.
#[derive(Clone)]
pub struct WorkerHealth {
    inner: Arc<Mutex<HealthState>>,
}

impl Default for WorkerHealth {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkerHealth {
    pub fn new() -> Self {
        Self::new_at(Instant::now())
    }

    fn new_at(now: Instant) -> Self {
        Self {
            inner: Arc::new(Mutex::new(HealthState {
                started_at: now,
                running: false,
                stopped: false,
                in_progress_beat: None,
                last_ok_instant: None,
                last_poll_at: None,
                successful_polls: 0,
                consecutive_failures: 0,
            })),
        }
    }

    fn enter(&self) -> RunGuard {
        self.enter_at(Instant::now())
    }

    fn enter_at(&self, now: Instant) -> RunGuard {
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        s.started_at = now;
        s.running = true;
        s.stopped = false;
        RunGuard {
            health: self.clone(),
        }
    }

    fn begin_turn_at(&self, now: Instant) {
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        s.in_progress_beat = Some(now);
    }

    fn beat_at(&self, now: Instant) {
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if s.in_progress_beat.is_some() {
            s.in_progress_beat = Some(now);
        }
    }

    fn record_ok_at(&self, now: Instant, wall: DateTime<Utc>) {
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        s.in_progress_beat = None;
        s.last_ok_instant = Some(now);
        s.last_poll_at = Some(wall);
        s.successful_polls = s.successful_polls.saturating_add(1);
        s.consecutive_failures = 0;
    }

    fn record_failure(&self) {
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        s.in_progress_beat = None;
        s.consecutive_failures = s.consecutive_failures.saturating_add(1);
    }

    pub fn snapshot(&self) -> WorkerHealthSnapshot {
        self.snapshot_at(Instant::now())
    }

    fn snapshot_at(&self, now: Instant) -> WorkerHealthSnapshot {
        let s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let since_start = now.saturating_duration_since(s.started_at);
        let (healthy, status) = if s.stopped || (!s.running && since_start >= STARTUP_GRACE) {
            (false, "stopped")
        } else if s.consecutive_failures >= UNHEALTHY_FAILURES {
            (false, "degraded")
        } else if let Some(progress) = s.in_progress_beat {
            if now.saturating_duration_since(progress) > PROGRESS_STALE {
                (false, "stale")
            } else if s.successful_polls > 0 {
                (true, "ok")
            } else {
                (true, "starting")
            }
        } else if let Some(last_ok) = s.last_ok_instant {
            if now.saturating_duration_since(last_ok) > IDLE_STALE {
                (false, "stale")
            } else {
                (true, "ok")
            }
        } else if s.consecutive_failures > 0 && since_start >= STARTUP_GRACE {
            (false, "degraded")
        } else if since_start >= STARTUP_GRACE {
            (false, "stale")
        } else {
            (true, "starting")
        };
        WorkerHealthSnapshot {
            healthy,
            status,
            running: s.running,
            successful_polls: s.successful_polls,
            consecutive_failures: s.consecutive_failures,
            last_poll_at: s.last_poll_at,
        }
    }
}

struct RunGuard {
    health: WorkerHealth,
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        let mut s = self.health.inner.lock().unwrap_or_else(|e| e.into_inner());
        s.running = false;
        s.stopped = true;
        s.in_progress_beat = None;
    }
}
/// A claim older than this is not sent. Another worker may be about to take it over.
const FRESH: Duration = Duration::from_secs(10);
const LOOKUP: Duration = Duration::from_secs(10);
/// Longer than FRESH plus the send timeout, so a lease cannot end while its owner is still sending.
const LEASE: i64 = 60;
/// Attempts the worker makes by itself.
const ATTEMPTS: i32 = 3;
/// Unanswered questions about one message before a person has to decide.
const CHECKS: i32 = 6;
/// How long to keep asking about a message the provider accepted.
const TRACK_HOURS: i64 = 72;

/// Every rule that decides whether a touch may go out now. $1 is the time. The worker uses it to find work and again, under
/// the workspace lock, right before it claims a touch or repeats an attempt.
///
/// Window eligibility & grace period:
/// - A sending instant is only viable if both it and `instant + 30 seconds` fall inside the same open sending window on an
///   allowed local weekday (so a message due at 16:59:45 in a 09:00-17:00 window is deferred to the next viable opening, and
///   a window <= 30s wide has no viable opening and is immediately `missed`).
/// - `o.ready` is the first viable instant from `greatest(due_at, spacing, retry_at)` onward.
/// - The 4-hour late allowance runs from `o.ready`. If the window closes before those 4 hours elapse (e.g. pacing or
///   downtime across a Friday close), the unused grace time carries over once to `o2.ready` (the next viable opening after
///   close), capped at `o2`'s own viable close so short windows cannot build an indefinite multi-day backlog.
///
/// Subscription opt-out rationale:
/// - Non-newsletter outreach does not require prior topic opt-in, so having no row in `subscriptions` is normal and must NOT
///   be conflated with an unsubscribe.
/// - Any current row in `subscriptions` with `subscribed = false` that represents an explicit revocation (not a legacy
///   implicit email-change reset whose latest `subscription.changed` event for that topic is still `subscribed = true`)
///   blocks every claim and retry, even if it predates the plan, a newer plan version, or an address change. `OVER` also
///   checks post-version `subscription.changed` opt-out events so re-subscribing later cannot auto-resurrect an
///   already-approved plan version.
const GATE: &str = r#"SELECT t.workspace_id,p.id AS plan_id,p.status AS plan_status,c.status AS campaign_status,t.id AS touch_id,t.due_at,t.sender_id,s.provider AS sender_provider,
 m.id AS action_id,h.reason AS held,coalesce(h.last_checked_at,t.due_at) AS selection_time,
 EXISTS(SELECT 1 FROM plan_touches e LEFT JOIN actions x ON x.workspace_id=e.workspace_id AND x.touch_id=e.id
  LEFT JOIN delivery_jobs q ON q.workspace_id=x.workspace_id AND q.action_id=x.id
  WHERE e.workspace_id=t.workspace_id AND e.plan_id=t.plan_id AND e.due_at<t.due_at
  AND (x.id IS NULL OR (x.status IN ('dispatching','unknown','failed') AND q.resolved_at IS NULL))) AS blocked,
 CASE WHEN p.status IN ('stopped','completed','cancelled') THEN 'plan '||p.status
  WHEN c.status IN ('completed','cancelled') THEN 'campaign '||c.status
  WHEN o.ready IS NULL OR $1>w.deadline OR (w.hard_end IS NOT NULL AND $1>=w.hard_end) THEN 'missed'
  WHEN p.status<>'active' THEN 'plan '||p.status
  WHEN c.status<>'active' THEN 'campaign '||c.status
  WHEN p.approval<>'approved' THEN 'approval '||p.approval
  WHEN EXISTS(SELECT 1 FROM subscriptions s WHERE s.workspace_id=t.workspace_id AND s.contact_id=t.contact_id AND NOT s.subscribed
   AND coalesce((SELECT x.detail->'subscribed'='false' FROM events x WHERE x.workspace_id=s.workspace_id
    AND x.contact_id=s.contact_id AND x.kind='subscription.changed' AND x.detail->>'topic'=s.topic
    ORDER BY x.id DESC LIMIT 1),true)) THEN 'opted out'
  WHEN comet_missing_email(r.recipient) THEN 'email unavailable'
  WHEN r.recipient IS DISTINCT FROM coalesce(m.recipient,t.recipient) THEN 'recipient changed'
  WHEN NOT s.enabled THEN 'sender disabled'
  WHEN s.provider<>'simulation' THEN 'live delivery disabled'
  WHEN u.attempts>=s.daily_limit THEN 'daily limit' END AS hold,
 $1<o.ready OR $1+interval '30 seconds'>=coalesce(p.stop_at,'infinity') OR coalesce(u.latest>$1-interval '1 minute',false)
  -- Leave 30 seconds to finish before the window closes or an excluded weekday starts.
  OR NOT (extract(isodow FROM n.l0)::smallint=ANY(p.weekdays)
   AND ((p.window_start IS NULL AND extract(isodow FROM n.l1)::smallint=ANY(p.weekdays))
    OR (p.window_start IS NOT NULL AND n.l0::time>=p.window_start AND n.l0::time<p.window_end
     AND n.l1::date=n.l0::date AND n.l1::time>=p.window_start AND n.l1::time<p.window_end))) AS wait
 FROM plan_touches t JOIN plan_details p ON p.workspace_id=t.workspace_id AND p.id=t.plan_id
 JOIN campaigns c ON c.workspace_id=p.workspace_id AND c.id=p.campaign_id
 JOIN sender_accounts s ON s.workspace_id=t.workspace_id AND s.id=t.sender_id
 LEFT JOIN actions m ON m.workspace_id=t.workspace_id AND m.touch_id=t.id
 LEFT JOIN delivery_jobs j ON j.workspace_id=m.workspace_id AND j.action_id=m.id
 LEFT JOIN touch_holds h ON h.workspace_id=t.workspace_id AND h.touch_id=t.id
 CROSS JOIN LATERAL (SELECT $1 AT TIME ZONE p.time_zone AS l0,($1+interval '30 seconds') AT TIME ZONE p.time_zone AS l1) n
 CROSS JOIN LATERAL (SELECT CASE WHEN t.channel='email' THEN (SELECT email FROM contacts x WHERE x.workspace_id=t.workspace_id AND x.id=t.contact_id)
  ELSE (SELECT address FROM contact_addresses x WHERE x.workspace_id=t.workspace_id AND x.contact_id=t.contact_id AND x.channel=t.channel) END AS recipient) r
 LEFT JOIN LATERAL (SELECT q.last_attempt_at+greatest(t.due_at-e.due_at-interval '1 hour',(t.due_at-e.due_at)/2) AS at FROM plan_touches e JOIN actions x ON x.workspace_id=e.workspace_id AND x.touch_id=e.id
  JOIN delivery_jobs q ON q.workspace_id=x.workspace_id AND q.action_id=x.id
  WHERE e.workspace_id=t.workspace_id AND e.plan_id=t.plan_id AND e.due_at<t.due_at ORDER BY e.due_at DESC,q.last_attempt_at DESC LIMIT 1) f ON true
 CROSS JOIN LATERAL (SELECT greatest(t.due_at,f.at,j.retry_at) AS at) b
 CROSS JOIN LATERAL (SELECT min(x.at) AS ready FROM (
   SELECT b.at AS at UNION ALL
   SELECT ((b.at AT TIME ZONE p.time_zone)::date+d+coalesce(p.window_start,'00:00'::time)) AT TIME ZONE p.time_zone FROM generate_series(-1,14) d
  ) x CROSS JOIN LATERAL (SELECT x.at AT TIME ZONE p.time_zone AS l0,(x.at+interval '30 seconds') AT TIME ZONE p.time_zone AS l1) l
  WHERE x.at>=b.at AND extract(isodow FROM l.l0)::smallint=ANY(p.weekdays)
   AND ((p.window_start IS NULL AND extract(isodow FROM l.l1)::smallint=ANY(p.weekdays))
    OR (p.window_start IS NOT NULL AND l.l0::time>=p.window_start AND l.l0::time<p.window_end
     AND l.l1::date=l.l0::date AND l.l1::time>=p.window_start AND l.l1::time<p.window_end))) o
 CROSS JOIN LATERAL (SELECT CASE
   WHEN o.ready IS NULL THEN NULL
   WHEN p.window_start IS NOT NULL THEN ((o.ready AT TIME ZONE p.time_zone)::date+p.window_end) AT TIME ZONE p.time_zone
   ELSE (SELECT min(((o.ready AT TIME ZONE p.time_zone)::date+d)::timestamp AT TIME ZONE p.time_zone)
    FROM generate_series(1,7) d
    WHERE extract(isodow FROM ((o.ready AT TIME ZONE p.time_zone)::date+d))::smallint<>ALL(p.weekdays))
  END AS closes_at) c1
 CROSS JOIN LATERAL (SELECT CASE
   WHEN o.ready IS NULL OR c1.closes_at IS NULL OR c1.closes_at-interval '30 seconds'>=o.ready+interval '4 hours' THEN NULL
   ELSE (SELECT min(x.at) FROM (
     SELECT c1.closes_at AS at UNION ALL
     SELECT ((c1.closes_at AT TIME ZONE p.time_zone)::date+d+coalesce(p.window_start,'00:00'::time)) AT TIME ZONE p.time_zone FROM generate_series(-1,14) d
    ) x CROSS JOIN LATERAL (SELECT x.at AT TIME ZONE p.time_zone AS l0,(x.at+interval '30 seconds') AT TIME ZONE p.time_zone AS l1) l
    WHERE x.at>=c1.closes_at AND extract(isodow FROM l.l0)::smallint=ANY(p.weekdays)
     AND ((p.window_start IS NULL AND extract(isodow FROM l.l1)::smallint=ANY(p.weekdays))
      OR (p.window_start IS NOT NULL AND l.l0::time>=p.window_start AND l.l0::time<p.window_end
       AND l.l1::date=l.l0::date AND l.l1::time>=p.window_start AND l.l1::time<p.window_end)))
  END AS ready) o2
 CROSS JOIN LATERAL (SELECT
  CASE WHEN o.ready IS NULL THEN NULL
   WHEN o2.ready IS NOT NULL THEN o2.ready+(interval '4 hours'-greatest(c1.closes_at-interval '30 seconds'-o.ready,interval '0'))
   WHEN c1.closes_at IS NOT NULL AND c1.closes_at-interval '30 seconds'<o.ready+interval '4 hours' THEN c1.closes_at-interval '30 seconds'
   ELSE o.ready+interval '4 hours' END AS deadline,
  CASE WHEN o2.ready IS NULL THEN NULL
   WHEN p.window_start IS NOT NULL THEN (((o2.ready AT TIME ZONE p.time_zone)::date+p.window_end) AT TIME ZONE p.time_zone)-interval '30 seconds'
   ELSE (SELECT min(((o2.ready AT TIME ZONE p.time_zone)::date+d)::timestamp AT TIME ZONE p.time_zone)-interval '30 seconds'
    FROM generate_series(1,7) d
    WHERE extract(isodow FROM ((o2.ready AT TIME ZONE p.time_zone)::date+d))::smallint<>ALL(p.weekdays))
  END AS hard_end) w
 CROSS JOIN LATERAL (SELECT coalesce(sum(q.attempts),0) AS attempts,max(q.last_attempt_at) AS latest FROM actions x
  JOIN delivery_jobs q ON q.workspace_id=x.workspace_id AND q.action_id=x.id
  WHERE x.workspace_id=t.workspace_id AND x.sender_id=t.sender_id AND q.last_attempt_at>$1-interval '1 day') u"#;

/// Plans that are over.
/// - Replies, meetings, and bounces count what happened after the approved content was saved (`created_at > v.created_at`).
///   When a bounce references an action (`m.id IS NOT NULL`), an earlier-revision bounce on this plan or a delayed bounce
///   from another plan is ignored only when the contact's current recipient for that channel actually changed (`m.recipient`
///   differs from current address); bounces on the current revision, bounces against an unchanged address, or events without
///   a matching action row still stop the plan even after owner Skip.
/// - Opt-outs check BOTH current subscription revocations (`subscriptions.subscribed = false`, regardless of when recorded
///   relative to plan creation or version edits, while treating missing rows as normal non-newsletter outreach) AND
///   post-version `subscription.changed` opt-out events (preventing re-subscription from auto-resurrecting an approved plan).
/// - Within the same revision, a bounce (accepted by the provider then refused) stops any plan whose `stop_on` includes
///   `bounce`, even after an owner skips (`not_delivered`) the failed delivery.
const OVER: &str = r#"SELECT p.workspace_id,p.id,e.outcome FROM outreach_plans p
 JOIN plan_versions v ON v.workspace_id=p.workspace_id AND v.id=p.id AND v.version=p.content_version
 JOIN contacts c ON c.workspace_id=p.workspace_id AND c.id=p.contact_id
 CROSS JOIN LATERAL (SELECT CASE
  WHEN EXISTS(SELECT 1 FROM plan_touches t WHERE t.workspace_id=p.workspace_id AND t.plan_id=p.id)
   AND NOT EXISTS(SELECT 1 FROM plan_touches t LEFT JOIN actions m ON m.workspace_id=t.workspace_id AND m.touch_id=t.id
    LEFT JOIN delivery_jobs j ON j.workspace_id=m.workspace_id AND j.action_id=m.id
    WHERE t.workspace_id=p.workspace_id AND t.plan_id=p.id AND NOT coalesce(m.status IN ('simulated','delivered')
     OR (m.status IN ('simulated_accepted','accepted') AND j.check_at IS NULL)
     OR (m.status='failed' AND j.resolved_at IS NOT NULL AND NOT ('bounce'=ANY(p.stop_on)
      AND (m.plan_version>=p.content_version
       OR m.recipient IS NOT DISTINCT FROM CASE WHEN m.channel='email' THEN c.email
        ELSE (SELECT ca.address FROM contact_addresses ca WHERE ca.workspace_id=p.workspace_id AND ca.contact_id=p.contact_id AND ca.channel=m.channel) END)
      AND EXISTS(
       SELECT 1 FROM events f WHERE f.workspace_id=p.workspace_id AND f.contact_id=p.contact_id AND f.kind='delivery.failed'
        AND f.detail->>'id'=m.id::text AND f.created_at>v.created_at
        AND (f.detail->'bounced'='true' OR EXISTS(SELECT 1 FROM events a WHERE a.workspace_id=f.workspace_id
         AND a.contact_id=f.contact_id AND a.kind='delivery.accepted' AND a.detail->>'id'=f.detail->>'id' AND a.id<f.id))))),false)) THEN 'completed'
  WHEN NOT EXISTS(SELECT 1 FROM plan_decisions d WHERE d.workspace_id=p.workspace_id AND d.plan_id=p.id AND d.approved AND d.plan_version>=p.content_version) THEN NULL
  WHEN c.suppressed THEN 'suppressed'
  WHEN EXISTS(SELECT 1 FROM events x WHERE x.workspace_id=p.workspace_id AND x.contact_id=p.contact_id AND x.kind='message.inbound' AND x.created_at>v.created_at) THEN 'reply'
  WHEN EXISTS(SELECT 1 FROM subscriptions s WHERE s.workspace_id=p.workspace_id AND s.contact_id=p.contact_id AND NOT s.subscribed
   AND coalesce((SELECT x.detail->'subscribed'='false' FROM events x WHERE x.workspace_id=s.workspace_id
    AND x.contact_id=s.contact_id AND x.kind='subscription.changed' AND x.detail->>'topic'=s.topic
    ORDER BY x.id DESC LIMIT 1),true))
   OR EXISTS(SELECT 1 FROM events x WHERE x.workspace_id=p.workspace_id AND x.contact_id=p.contact_id AND x.kind='subscription.changed'
    AND x.detail->'subscribed'='false' AND x.created_at>v.created_at) THEN 'opt_out'
  WHEN 'bounce'=ANY(p.stop_on) AND EXISTS(SELECT 1 FROM events f
   LEFT JOIN actions m ON m.workspace_id=f.workspace_id AND m.contact_id=f.contact_id AND m.id::text=f.detail->>'id'
   WHERE f.workspace_id=p.workspace_id AND f.contact_id=p.contact_id
    AND f.kind='delivery.failed' AND f.created_at>v.created_at
    AND (m.id IS NULL OR (m.plan_id=p.id AND m.plan_version>=p.content_version)
     OR m.recipient IS NOT DISTINCT FROM CASE WHEN m.channel='email' THEN c.email
      ELSE (SELECT ca.address FROM contact_addresses ca WHERE ca.workspace_id=p.workspace_id AND ca.contact_id=p.contact_id AND ca.channel=m.channel) END)
    AND (f.detail->'bounced'='true' OR EXISTS(SELECT 1 FROM events a WHERE a.workspace_id=f.workspace_id
     AND a.contact_id=f.contact_id AND a.kind='delivery.accepted' AND a.detail->>'id'=f.detail->>'id' AND a.id<f.id))) THEN 'bounce'
  WHEN 'meeting'=ANY(p.stop_on) AND EXISTS(SELECT 1 FROM record_contacts l JOIN records r ON r.workspace_id=l.workspace_id AND r.id=l.record_id
   WHERE l.workspace_id=p.workspace_id AND l.contact_id=p.contact_id AND r.kind='meeting' AND r.created_at>v.created_at) THEN 'meeting'
  WHEN $1>=p.stop_at THEN 'stop_at' END AS outcome) e
 WHERE p.status IN ('active','paused') AND e.outcome IS NOT NULL"#;

#[derive(sqlx::FromRow)]
struct Gate {
    plan_status: String,
    campaign_status: String,
    due_at: DateTime<Utc>,
    sender_provider: String,
    action_id: Option<Uuid>,
    held: Option<String>,
    blocked: bool,
    hold: Option<String>,
    wait: bool,
}
async fn gate(
    t: &mut PgConnection,
    now: DateTime<Utc>,
    w: Uuid,
    touch: Uuid,
) -> Result<Option<Gate>> {
    Ok(sqlx::query_as(AssertSqlSafe(format!(
        "{GATE} WHERE t.workspace_id=$2 AND t.id=$3"
    )))
    .bind(now)
    .bind(w)
    .bind(touch)
    .fetch_optional(t)
    .await?)
}

/// The author of the worker's events. It is disabled, and its key is a hash of nothing anyone holds.
async fn system(t: &mut PgConnection, w: Uuid) -> Result<Actor> {
    let find = "SELECT a.id,a.workspace_id,a.name,a.human,a.can_write,a.can_publish,a.send_mode FROM system_actors s JOIN actors a ON a.workspace_id=s.workspace_id AND a.id=s.actor_id WHERE s.workspace_id=$1";
    if let Some(found) = sqlx::query_as(find).bind(w).fetch_optional(&mut *t).await? {
        return Ok(found);
    }
    let unused = [*Uuid::new_v4().as_bytes(), *Uuid::new_v4().as_bytes()].concat();
    sqlx::query(r#"WITH made AS (INSERT INTO actors(workspace_id,name,key_hash,enabled)
 SELECT $1,'Harksome delivery'||CASE WHEN EXISTS(SELECT 1 FROM actors WHERE workspace_id=$1 AND name='Harksome delivery') THEN ' '||gen_random_uuid() ELSE '' END,$2,false RETURNING id)
 INSERT INTO system_actors(workspace_id,actor_id) SELECT $1,id FROM made"#)
        .bind(w).bind(unused).execute(&mut *t).await?;
    Ok(sqlx::query_as(find).bind(w).fetch_one(t).await?)
}

/// Stop or complete the plan if it is over.
async fn settle(t: &mut PgConnection, now: DateTime<Utc>, w: Uuid, plan: Uuid) -> Result<()> {
    let over: Option<(Uuid, Uuid, String)> = sqlx::query_as(AssertSqlSafe(format!(
        "{OVER} AND p.workspace_id=$2 AND p.id=$3"
    )))
    .bind(now)
    .bind(w)
    .bind(plan)
    .fetch_optional(&mut *t)
    .await?;
    if let Some((_, _, outcome)) = over {
        let worker = system(t, w).await?;
        campaigns::finish(t, &worker, plan, &outcome).await?;
    }
    Ok(())
}

/// The right to make one attempt.
struct Claim {
    workspace: Uuid,
    action: Uuid,
    lease: Uuid,
    message: Message,
    since: Instant,
}
#[derive(sqlx::FromRow)]
struct Job {
    status: String,
    provider: String,
    contact_id: Uuid,
    plan_id: Uuid,
    touch_id: Uuid,
    sender_id: Uuid,
    channel: String,
    recipient: String,
    subject: String,
    body: String,
    attempts: i32,
    checks: i32,
    resend: bool,
    last_attempt_at: DateTime<Utc>,
    retry_at: Option<DateTime<Utc>>,
}
#[derive(Clone, Copy, PartialEq)]
enum Asked {
    Send,
    Lookup,
}

struct Worker<P> {
    db: PgPool,
    provider: P,
    /// Tests set the time. Otherwise the database clock decides, so hosts with different clocks agree.
    now: Option<DateTime<Utc>>,
    send_timeout: Duration,
    health: WorkerHealth,
}

/// Run until told to stop. Work already handed to the provider is finished first.
pub async fn work(db: PgPool, mut stop: watch::Receiver<bool>, health: WorkerHealth) {
    let _running = health.enter();
    let worker = Arc::new(Worker {
        provider: ProductionProvider::from_env(db.clone()),
        db,
        now: None,
        send_timeout: Duration::from_secs(20),
        health: health.clone(),
    });
    while !*stop.borrow() {
        health.begin_turn_at(Instant::now());
        let (turn, flag) = (worker.clone(), stop.clone());
        // A panic ends the turn, not the worker.
        let ok = matches!(
            tokio::spawn(async move { turn.tick(&flag).await }).await,
            Ok(Ok(()))
        );
        if ok {
            health.record_ok_at(Instant::now(), Utc::now());
        } else {
            health.record_failure();
            eprintln!("delivery worker turn failed (details withheld)");
        }
        let _ = tokio::time::timeout(if ok { POLL } else { AFTER_ERROR }, stop.changed()).await;
    }
}

impl<P: Provider> Worker<P> {
    #[allow(dead_code)] // Injectable seam for explicit local loopback integration and tests.
    pub(super) fn new(db: PgPool, provider: P) -> Self {
        Self {
            db,
            provider,
            health: WorkerHealth::new(),
            now: None,
            send_timeout: Duration::from_secs(20),
        }
    }
    #[allow(dead_code)]
    pub(super) fn with_clock(mut self, now: DateTime<Utc>) -> Self {
        self.now = Some(now);
        self
    }
    #[allow(dead_code)]
    pub(super) fn with_send_timeout(mut self, timeout: Duration) -> Self {
        self.send_timeout = timeout;
        self
    }
    async fn gate(
        &self,
        t: &mut PgConnection,
        now: DateTime<Utc>,
        w: Uuid,
        touch: Uuid,
    ) -> Result<Option<Gate>> {
        let Some(mut g) = gate(t, now, w, touch).await? else {
            return Ok(None);
        };
        match self.provider.dispatch_mode() {
            DispatchMode::SimulationOnly => {}
            DispatchMode::UnipileLoopbackOnly => {
                g.hold = unipile_dispatch::evaluate_loopback_hold(t, now, w, touch, g.hold).await?;
            }
            DispatchMode::SimulationAndAuthorizedLive => {
                if g.sender_provider == "unipile"
                    && g.hold.as_deref() == Some("live delivery disabled")
                {
                    g.hold = self
                        .provider
                        .evaluate_live_hold(t, now, w, touch, g.hold)
                        .await?;
                }
            }
        }
        // Only reserve delegated capacity once the sender, time and other checks pass.
        if g.hold.is_none() && !g.wait && !g.blocked && g.due_at <= now {
            g.hold = campaigns::grants::hold(t, w, touch).await?;
        }
        Ok(Some(g))
    }
    async fn clock(&self, t: &mut PgConnection) -> Result<DateTime<Utc>> {
        Ok(match self.now {
            Some(now) => now,
            None => {
                sqlx::query_scalar("SELECT clock_timestamp()")
                    .fetch_one(t)
                    .await?
            }
        })
    }
    /// The same fence every command takes, so nothing about the plan, contact, sender or approval can change before commit.
    async fn begin(
        &self,
        w: Uuid,
    ) -> Result<(
        sqlx::Transaction<'static, sqlx::Postgres>,
        DateTime<Utc>,
        Instant,
    )> {
        let mut tx = self.db.begin().await?;
        fence(&mut tx, w).await?;
        let since = Instant::now();
        let now = self.clock(&mut tx).await?;
        Ok((tx, now, since))
    }

    async fn tick(&self, stop: &watch::Receiver<bool>) -> Result<()> {
        // One indexed query while there is nothing to deliver.
        let now = self.clock(&mut *self.db.acquire().await?).await?;
        let any: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM delivery_jobs WHERE check_at<=$1) OR EXISTS(SELECT 1 FROM outreach_plans WHERE status IN ('active','paused'))")
            .bind(now).fetch_one(&self.db).await?;
        if !any {
            return Ok(());
        }
        let mut failed = false;
        let mut keep = |r: Result<()>| failed |= r.is_err();
        let due: Vec<(Uuid, Uuid)> = sqlx::query_as("SELECT workspace_id,action_id FROM delivery_jobs WHERE check_at<=$1 ORDER BY check_at LIMIT 50")
            .bind(now).fetch_all(&self.db).await?;
        for (w, action) in due {
            if *stop.borrow() {
                return Ok(());
            }
            self.health.beat_at(Instant::now());
            keep(self.check(w, action).await);
        }
        let over: Vec<(Uuid, Uuid, String)> =
            sqlx::query_as(AssertSqlSafe(format!("{OVER} LIMIT 100")))
                .bind(now)
                .fetch_all(&self.db)
                .await?;
        for (w, plan, _) in over {
            if *stop.borrow() {
                return Ok(());
            }
            self.health.beat_at(Instant::now());
            keep(self.close(w, plan).await);
        }
        let ready: Vec<(Uuid, Uuid, Uuid, Uuid, bool)> = match self.provider.dispatch_mode() {
            DispatchMode::UnipileLoopbackOnly => {
                sqlx::query_as(AssertSqlSafe(format!(
                    r#"SELECT g.workspace_id,g.plan_id,g.touch_id,g.sender_id,
 (g.wait OR (g.hold IS NOT NULL AND NOT (s.provider='unipile' AND g.hold IN ('approval invalidated','sender disabled'))))
 FROM ({GATE}) g JOIN sender_accounts s ON s.workspace_id=g.workspace_id AND s.id=g.sender_id
 WHERE comet_subscription_active(g.workspace_id) AND g.plan_status='active' AND g.campaign_status='active' AND g.due_at<=$1 AND g.action_id IS NULL AND NOT g.blocked
 AND (g.hold IS DISTINCT FROM g.held OR (g.hold IS NULL AND NOT g.wait)
  OR (s.provider='unipile' AND g.hold IN ('approval invalidated','sender disabled')))
 ORDER BY g.wait,g.selection_time,g.due_at,g.touch_id LIMIT 100"#
                )))
                .bind(now)
                .fetch_all(&self.db)
                .await?
            }
            DispatchMode::SimulationAndAuthorizedLive if self.provider.live_enabled() => {
                sqlx::query_as(AssertSqlSafe(format!(
                    r#"SELECT g.workspace_id,g.plan_id,g.touch_id,g.sender_id,
 (g.wait OR (g.hold IS NOT NULL AND NOT (s.provider='unipile' AND s.enabled AND g.hold='live delivery disabled')))
 FROM ({GATE}) g JOIN sender_accounts s ON s.workspace_id=g.workspace_id AND s.id=g.sender_id
 WHERE comet_subscription_active(g.workspace_id) AND g.plan_status='active' AND g.campaign_status='active' AND g.due_at<=$1 AND g.action_id IS NULL AND NOT g.blocked
 AND NOT (g.wait AND s.provider='unipile' AND s.enabled AND g.hold IS NOT DISTINCT FROM 'live delivery disabled')
 AND (g.hold IS DISTINCT FROM g.held OR (g.hold IS NULL AND NOT g.wait)
  OR (s.provider='unipile' AND s.enabled AND g.hold='live delivery disabled'))
 ORDER BY g.wait,g.selection_time,g.due_at,g.touch_id LIMIT 100"#
                )))
                .bind(now)
                .fetch_all(&self.db)
                .await?
            }
            DispatchMode::SimulationOnly | DispatchMode::SimulationAndAuthorizedLive => {
                sqlx::query_as(AssertSqlSafe(format!(
                    r#"SELECT workspace_id,plan_id,touch_id,sender_id,hold IS NOT NULL OR wait FROM ({GATE}) g
 WHERE comet_subscription_active(g.workspace_id) AND plan_status='active' AND campaign_status='active' AND due_at<=$1 AND action_id IS NULL AND NOT blocked
 AND (hold IS DISTINCT FROM held OR (hold IS NULL AND NOT wait)) ORDER BY wait,selection_time,due_at,touch_id LIMIT 100"#
                )))
                .bind(now)
                .fetch_all(&self.db)
                .await?
            }
        };
        let mut busy = HashSet::new();
        for (w, plan, touch, sender, note) in ready {
            if *stop.borrow() {
                break;
            }
            self.health.beat_at(Instant::now());
            // Senders are paced, so a second message would only be refused.
            if note || !busy.contains(&(w, sender)) {
                match self.deliver(w, plan, touch).await {
                    Ok(true) => {
                        busy.insert((w, sender));
                    }
                    Ok(false) => {}
                    Err(_) => failed = true,
                }
            }
        }
        ensure!(!failed, "Some deliveries could not be processed");
        Ok(())
    }

    async fn close(&self, w: Uuid, plan: Uuid) -> Result<()> {
        let (mut tx, now, _) = self.begin(w).await?;
        settle(&mut tx, now, w, plan).await?;
        Ok(tx.commit().await?)
    }

    async fn deliver(&self, w: Uuid, plan: Uuid, touch: Uuid) -> Result<bool> {
        if let Some(claim) = self.claim(w, plan, touch).await? {
            self.attempt(claim).await?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Check everything again, then record that this touch is being sent. The caller may only send after this commits.
    async fn claim(&self, w: Uuid, plan: Uuid, touch: Uuid) -> Result<Option<Claim>> {
        let (mut tx, now, since) = self.begin(w).await?;
        if !sqlx::query_scalar::<_, bool>("SELECT comet_subscription_active($1)")
            .bind(w)
            .fetch_one(&mut *tx)
            .await?
        {
            return Ok(None);
        }
        settle(&mut tx, now, w, plan).await?;
        let Some(g) = self.gate(&mut tx, now, w, touch).await? else {
            return Ok(None);
        };
        if g.action_id.is_some() || g.blocked || g.due_at > now {
            tx.commit().await?;
            return Ok(None);
        }
        if g.hold.is_some() || g.wait {
            // Someone paused or ended it on purpose, which is not a delivery problem.
            let live = g.plan_status == "active" && g.campaign_status == "active";
            if live && g.hold != g.held {
                self.hold(&mut tx, now, w, touch, g.hold.as_deref()).await?;
            } else if live && g.held.is_some() {
                // Move a still-held touch behind unchecked, already-due work without
                // resetting its hold age or emitting duplicate timeline entries.
                sqlx::query("UPDATE touch_holds SET last_checked_at=$3 WHERE workspace_id=$1 AND touch_id=$2")
                    .bind(w).bind(touch).bind(now).execute(&mut *tx).await?;
            }
            tx.commit().await?;
            return Ok(None);
        }
        let job_provider = match self.provider.dispatch_mode() {
            DispatchMode::SimulationAndAuthorizedLive if g.sender_provider == "unipile" => {
                "unipile"
            }
            _ => "simulation",
        };
        let lease = Uuid::new_v4();
        let action: Uuid = sqlx::query_scalar(r#"INSERT INTO actions(workspace_id,actor_id,contact_id,contact_version,recipient,subject,body,status,channel,sender_id,plan_id,plan_version,touch_id,created_at)
 SELECT p.workspace_id,p.actor_id,p.contact_id,p.contact_version,t.recipient,t.subject,t.body,'dispatching',t.channel,t.sender_id,p.id,p.version,t.id,$3
 FROM plan_touches t JOIN outreach_plans p ON p.workspace_id=t.workspace_id AND p.id=t.plan_id WHERE t.workspace_id=$1 AND t.id=$2 RETURNING id"#)
            .bind(w).bind(touch).bind(now).fetch_one(&mut *tx).await?;
        sqlx::query("INSERT INTO delivery_jobs(workspace_id,action_id,provider,last_attempt_at,lease_id,check_at) VALUES($1,$2,$3,$4,$5,$4+make_interval(secs=>$6))")
            .bind(w).bind(action).bind(job_provider).bind(now).bind(lease).bind(LEASE as f64).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM touch_holds WHERE workspace_id=$1 AND touch_id=$2")
            .bind(w)
            .bind(touch)
            .execute(&mut *tx)
            .await?;
        let job = job(&mut tx, w, action, lease).await?;
        tx.commit().await?;
        Ok(job.map(|j| j.claim(w, action, lease, since)))
    }

    /// Say why a due touch is not going out. Ordinary waiting is not recorded.
    async fn hold(
        &self,
        t: &mut PgConnection,
        now: DateTime<Utc>,
        w: Uuid,
        touch: Uuid,
        reason: Option<&str>,
    ) -> Result<()> {
        let Some(reason) = reason else {
            sqlx::query("DELETE FROM touch_holds WHERE workspace_id=$1 AND touch_id=$2")
                .bind(w)
                .bind(touch)
                .execute(t)
                .await?;
            return Ok(());
        };
        let (contact, detail): (Uuid, Value) = sqlx::query_as(r#"WITH held AS (INSERT INTO touch_holds(workspace_id,touch_id,reason,since,last_checked_at) VALUES($1,$2,$3,$4,$4)
 ON CONFLICT(workspace_id,touch_id) DO UPDATE SET reason=excluded.reason,since=excluded.since,last_checked_at=excluded.last_checked_at)
 SELECT contact_id,jsonb_build_object('touch_id',id,'plan_id',plan_id,'reason',$3) FROM plan_touches WHERE workspace_id=$1 AND id=$2"#)
            .bind(w).bind(touch).bind(reason).bind(now).fetch_one(&mut *t).await?;
        let worker = system(t, w).await?;
        event(t, &worker, "delivery.held", Some(contact), detail).await
    }

    /// Call the provider once per claim, then record what it said.
    async fn attempt(&self, claim: Claim) -> Result<()> {
        if claim.since.elapsed() > FRESH {
            // The lease runs out and the provider is asked first.
            return Ok(());
        }
        // An owner may have revoked a grant after claim. Revalidate under the
        // workspace fence, then release it before making any provider call.
        let (mut tx, _, _) = self.begin(claim.workspace).await?;
        let hold = campaigns::grants::hold(&mut tx, claim.workspace, claim.message.key).await?;
        tx.commit().await?;
        if let Some(reason) = hold {
            self.record(
                claim.workspace,
                claim.action,
                claim.lease,
                Asked::Send,
                Answer::Refused(reason),
            )
            .await?;
            return Ok(());
        }
        if claim.since.elapsed() > FRESH {
            return Ok(());
        }
        let answer = tokio::time::timeout(self.send_timeout, self.provider.send(&claim.message))
            .await
            .unwrap_or(Answer::Unknown);
        self.record(
            claim.workspace,
            claim.action,
            claim.lease,
            Asked::Send,
            answer,
        )
        .await?;
        Ok(())
    }

    /// Take over a message whose lease or waiting time ended, and ask the provider about it.
    async fn check(&self, w: Uuid, action: Uuid) -> Result<()> {
        if let Some(lease) = self.take(w, action).await? {
            let (key, sender_id): (Uuid, Uuid) = sqlx::query_as(
                "SELECT touch_id,sender_id FROM actions WHERE workspace_id=$1 AND id=$2",
            )
            .bind(w)
            .bind(action)
            .fetch_one(&self.db)
            .await?;
            let lookup = Lookup {
                workspace_id: w,
                action_id: action,
                key,
                sender_id,
            };
            let answer = tokio::time::timeout(LOOKUP, self.provider.lookup_in(&lookup))
                .await
                .unwrap_or(Answer::Unknown);
            if let Some(again) = self.record(w, action, lease, Asked::Lookup, answer).await? {
                self.attempt(again).await?;
            }
        }
        Ok(())
    }
    async fn take(&self, w: Uuid, action: Uuid) -> Result<Option<Uuid>> {
        let now = self.clock(&mut *self.db.acquire().await?).await?;
        Ok(sqlx::query_scalar("UPDATE delivery_jobs SET lease_id=gen_random_uuid(),check_at=$3+make_interval(secs=>$4) WHERE workspace_id=$1 AND action_id=$2 AND check_at<=$3 RETURNING lease_id")
            .bind(w).bind(action).bind(now).bind(LEASE as f64).fetch_optional(&self.db).await?)
    }

    /// Store an answer, unless another worker or a person has taken the message over since.
    /// Returns a claim when the provider never received the message and it may still go out.
    async fn record(
        &self,
        w: Uuid,
        action: Uuid,
        lease: Uuid,
        asked: Asked,
        answer: Answer,
    ) -> Result<Option<Claim>> {
        let (mut tx, now, since) = self.begin(w).await?;
        let Some(j) = job(&mut tx, w, action, lease).await? else {
            return Ok(None);
        };
        let later = |seconds: i64| Some(now + chrono::Duration::seconds(seconds));
        // The owner asked for another attempt and it has not been made yet.
        let retrying = j.retry_at.is_some() && j.resend;
        let mut n = Next {
            status: &j.status,
            reason: None,
            check_at: None,
            checks: 0,
            resend: j.resend,
            resolved: false,
        };
        let accepted_status = if j.provider == "simulation" {
            "simulated_accepted"
        } else {
            "accepted"
        };
        let delivered_status = if j.provider == "simulation" {
            "simulated"
        } else {
            "delivered"
        };
        let was_accepted = matches!(j.status.as_str(), "simulated_accepted" | "accepted");
        let mut again = false;
        match answer {
            Answer::Delivered => n.status = delivered_status,
            Answer::Accepted if j.status == accepted_status => {
                n.track(&j, now);
            }
            Answer::Accepted => {
                n.status = accepted_status;
                n.check_at = later(30);
            }
            Answer::NotReceived | Answer::Refused(_)
                if asked == Asked::Lookup
                    && j.status == "dispatching"
                    && j.resend
                    && (retrying || answer == Answer::NotReceived) =>
            {
                settle(&mut tx, now, w, j.plan_id).await?;
                let g = self.gate(&mut tx, now, w, j.touch_id).await?;
                let hold = g.as_ref().map_or(Some("missed"), |g| g.hold.as_deref());
                let over = hold.is_some_and(|h| {
                    ["stopped", "completed", "cancelled"]
                        .iter()
                        .any(|s| h.ends_with(s))
                });
                if over || hold == Some("missed") {
                    n.fail(format!("never sent: {}", hold.unwrap_or_default()));
                    // Ending the outreach was somebody's decision, so nobody needs to act on this.
                    n.resolved = over;
                } else if !sqlx::query_scalar::<_, bool>("SELECT comet_subscription_active($1)")
                    .bind(w)
                    .fetch_one(&mut *tx)
                    .await?
                {
                    n.reason = Some("not sent yet: subscription inactive".into());
                    n.check_at = later(60);
                } else if !retrying && j.attempts >= ATTEMPTS {
                    n.fail(format!("never received after {} attempts", j.attempts));
                } else if hold.is_some() || g.as_ref().is_some_and(|g| g.wait) {
                    n.reason = Some(format!("not sent yet: {}", hold.unwrap_or("waiting")));
                    n.check_at = later(60);
                } else {
                    // One attempt per owner decision.
                    n.resend = !retrying;
                    n.check_at = later(LEASE);
                    again = true;
                }
            }
            Answer::Refused(why) => n.fail(why),
            Answer::NotReceived if asked == Asked::Lookup && !was_accepted => {
                n.fail("the provider never received it".into());
            }
            // Includes an answer that contradicts an earlier one.
            Answer::NotReceived | Answer::Unknown => match j.status.as_str() {
                "simulated_accepted" | "accepted" => n.track(&j, now),
                "unknown" => n.reason = Some("the provider cannot say whether it went out".into()),
                _ => {
                    n.checks = j.checks + i32::from(asked == Asked::Lookup);
                    n.reason = Some("no answer from the provider".into());
                    if n.checks >= CHECKS {
                        n.status = "unknown";
                        n.reason = Some("the provider cannot say whether it went out".into());
                        n.resend = false;
                    } else {
                        n.check_at = later(15 << n.checks);
                    }
                }
            },
        }
        let changed = n.status != j.status;
        // A provider acceptance followed by a refusal is a bounce (distinct from immediate refusal at send time).
        let bounced = was_accepted && n.status == "failed";
        let lease = Uuid::new_v4();
        sqlx::query("UPDATE delivery_jobs SET lease_id=$3,check_at=$4,checks=$5,resend=$6,reason=$7,resolved_at=CASE WHEN $8 THEN $9 END,attempts=attempts+$10::int,last_attempt_at=CASE WHEN $10 THEN $9 ELSE last_attempt_at END WHERE workspace_id=$1 AND action_id=$2")
            .bind(w).bind(action).bind(lease).bind(n.check_at).bind(n.checks).bind(n.resend).bind(&n.reason).bind(n.resolved).bind(now).bind(again)
            .execute(&mut *tx).await?;
        if changed {
            let worker = system(&mut tx, w).await?;
            set_status(
                &mut tx,
                &worker,
                &j,
                action,
                now,
                n.status,
                n.reason.as_deref(),
                bounced,
            )
            .await?;
            if bounced {
                settle(&mut tx, now, w, j.plan_id).await?;
            }
        }
        tx.commit().await?;
        Ok(again.then(|| j.claim(w, action, lease, since)))
    }
}

struct Next<'a> {
    status: &'a str,
    reason: Option<String>,
    check_at: Option<DateTime<Utc>>,
    checks: i32,
    resend: bool,
    resolved: bool,
}
impl Next<'_> {
    fn fail(&mut self, why: String) {
        self.status = "failed";
        self.reason = Some(why);
        self.resend = false;
    }
    /// Accepted but not confirmed. Ask less and less often, then stop asking.
    fn track(&mut self, j: &Job, now: DateTime<Utc>) {
        self.checks = j.checks + 1;
        if now - j.last_attempt_at < chrono::Duration::hours(TRACK_HOURS) {
            let wait = (30_i64 << self.checks.min(10)).min(6 * 3600);
            self.check_at = Some(now + chrono::Duration::seconds(wait));
        } else {
            self.reason = Some("accepted, never confirmed".into());
        }
    }
}
impl Job {
    fn claim(self, workspace: Uuid, action: Uuid, lease: Uuid, since: Instant) -> Claim {
        Claim {
            workspace,
            action,
            lease,
            since,
            message: Message {
                workspace_id: workspace,
                action_id: action,
                key: self.touch_id,
                sender_id: self.sender_id,
                channel: self.channel,
                recipient: self.recipient,
                subject: self.subject,
                body: self.body,
            },
        }
    }
}
const JOB: &str = "SELECT m.status,j.provider,m.contact_id,m.plan_id,m.touch_id,m.sender_id,m.channel,m.recipient,m.subject,m.body,j.attempts,j.checks,j.resend,j.last_attempt_at,j.retry_at \
 FROM delivery_jobs j JOIN actions m ON m.workspace_id=j.workspace_id AND m.id=j.action_id WHERE j.workspace_id=$1 AND j.action_id=$2";
/// The message, if this lease still holds it.
async fn job(t: &mut PgConnection, w: Uuid, action: Uuid, lease: Uuid) -> Result<Option<Job>> {
    Ok(sqlx::query_as(AssertSqlSafe(format!(
        "{JOB} AND j.lease_id=$3 FOR UPDATE OF j"
    )))
    .bind(w)
    .bind(action)
    .bind(lease)
    .fetch_optional(t)
    .await?)
}
#[allow(clippy::too_many_arguments)]
async fn set_status(
    t: &mut PgConnection,
    a: &Actor,
    j: &Job,
    action: Uuid,
    now: DateTime<Utc>,
    status: &str,
    reason: Option<&str>,
    bounced: bool,
) -> Result<()> {
    sqlx::query("UPDATE actions SET status=$3,decided_at=$4 WHERE workspace_id=$1 AND id=$2")
        .bind(a.workspace_id)
        .bind(action)
        .bind(status)
        .bind(now)
        .execute(&mut *t)
        .await?;
    let kind = match status {
        "simulated_accepted" | "accepted" => "delivery.accepted",
        "simulated" | "delivered" => "delivery.confirmed",
        "failed" => "delivery.failed",
        "unknown" => "delivery.unknown",
        _ => "delivery.retry",
    };
    let mut detail = json!({"id":action,"plan_id":j.plan_id,"touch_id":j.touch_id,"status":status,"reason":reason});
    if bounced {
        detail["bounced"] = json!(true);
    }
    event(t, a, kind, Some(j.contact_id), detail).await
}

/// Messages that did not go out or may not have arrived. A person or an agent has something to decide about each.
/// $1 workspace, $2 after this touch, $3 plan, $4 limit.
pub(crate) async fn issues(
    t: &mut PgConnection,
    w: Uuid,
    after: Option<Uuid>,
    plan: Option<Uuid>,
    limit: i64,
) -> Result<Vec<Value>> {
    let mut rows: Vec<Value> = sqlx::query_scalar(r#"SELECT jsonb_build_object('id',x.touch_id,'delivery_id',x.delivery_id,'plan_id',t.plan_id,'campaign_id',p.campaign_id,
 'contact_id',t.contact_id,'contact',c.name,'channel',t.channel,'recipient',t.recipient,'subject',t.subject,'due_at',t.due_at,'state',x.state,'reason',x.reason,'since',x.since,
 'attempts',x.attempts,'checking',x.checking,'later_touches',(SELECT count(*) FROM plan_touches n WHERE n.workspace_id=$1 AND n.plan_id=t.plan_id AND n.due_at>t.due_at AND NOT EXISTS(SELECT 1 FROM actions m WHERE m.workspace_id=n.workspace_id AND m.touch_id=n.id)))
 FROM (SELECT h.touch_id,NULL::uuid AS delivery_id,'not_sent' AS state,h.reason,h.since,0 AS attempts,false AS checking FROM touch_holds h
   JOIN plan_touches n ON n.workspace_id=h.workspace_id AND n.id=h.touch_id JOIN outreach_plans q ON q.workspace_id=n.workspace_id AND q.id=n.plan_id
   JOIN campaigns g ON g.workspace_id=q.workspace_id AND g.id=q.campaign_id WHERE h.workspace_id=$1 AND q.status='active' AND g.status='active'
  UNION ALL SELECT m.touch_id,m.id,m.status,j.reason,m.decided_at,j.attempts,j.check_at IS NOT NULL FROM actions m JOIN delivery_jobs j ON j.workspace_id=m.workspace_id AND j.action_id=m.id
   WHERE m.workspace_id=$1 AND m.status IN ('failed','unknown') AND j.resolved_at IS NULL) x
 JOIN plan_touches t ON t.workspace_id=$1 AND t.id=x.touch_id JOIN outreach_plans p ON p.workspace_id=$1 AND p.id=t.plan_id JOIN contacts c ON c.workspace_id=$1 AND c.id=t.contact_id
 WHERE ($2::uuid IS NULL OR x.touch_id>$2) AND ($3::uuid IS NULL OR t.plan_id=$3) ORDER BY x.touch_id LIMIT $4"#)
        .bind(w).bind(after).bind(plan).bind(limit).fetch_all(t).await?;
    for row in &mut rows {
        let (agent, owner) = match (row["state"].as_str(), row["reason"].as_str()) {
            (Some("unknown"), _) => (
                "delivery_check asks the provider again. It never sends.",
                "Say whether it arrived, or retry. A retry asks the provider first.",
            ),
            (Some("failed"), _) => (
                "None. An owner decides.",
                "Retry it, or skip it so later messages can continue.",
            ),
            (_, Some("missed")) => (
                "Save the plan with new times, then ask for approval.",
                "Approve the plan again once it has new times.",
            ),
            (_, Some("approval pending")) => {
                ("Ask an owner to decide.", "Approve or reject the plan.")
            }
            (_, Some("daily limit")) => (
                "Save the plan with later times if this can't wait.",
                "Raise the sender's daily_limit if that is intended.",
            ),
            (_, Some("standing grant requires autonomous mode")) => (
                "Ask for an approval limited to this campaign.",
                "Approve this plan or issue a campaign grant. Standing grants require Autonomous mode.",
            ),
            (_, Some("grant owner approval invalid")) => (
                "Ask an active owner for a new grant.",
                "Review the audience and limits before issuing a replacement grant.",
            ),
            (_, Some("approval rejected")) => ("Revise the plan.", "None."),
            _ => (
                "Read the contact and sender, then save the plan again for approval.",
                "Approve the plan again after it is saved.",
            ),
        };
        row["recovery"] = json!({"agent":agent,"owner":owner});
    }
    Ok(rows)
}

/// When an owner retries near the close of a sending window or weekday boundary, move retry_at
/// to the next opening with time to finish so the retry is not falsely marked missed four hours later.
async fn retry_window(
    t: &mut PgConnection,
    w: Uuid,
    plan: Uuid,
    now: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>> {
    Ok(sqlx::query_scalar(r#"SELECT CASE WHEN next_open($3+interval '30 seconds',time_zone,window_start,window_end,weekdays) IS DISTINCT FROM $3+interval '30 seconds'
 THEN next_open($3+interval '30 seconds',time_zone,window_start,window_end,weekdays) ELSE $3 END
 FROM outreach_plans WHERE workspace_id=$1 AND id=$2"#)
        .bind(w)
        .bind(plan)
        .bind(now)
        .fetch_one(t)
        .await?)
}

/// delivery_check only asks a question. delivery_resolve is an owner's decision about a message that failed or is unknown.
pub(super) async fn write(t: &mut PgConnection, a: &Actor, name: &str, v: &Value) -> Result<Value> {
    let w = a.workspace_id;
    let action = id(v, "id")?;
    let j: Job = sqlx::query_as(AssertSqlSafe(format!("{JOB} FOR UPDATE OF j")))
        .bind(w)
        .bind(action)
        .fetch_one(&mut *t)
        .await?;
    let now: DateTime<Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&mut *t)
        .await?;
    if name == "delivery_check" {
        // A message being sent keeps its lease. Shortening it could let two workers act on it.
        ensure!(
            matches!(
                j.status.as_str(),
                "unknown" | "simulated_accepted" | "accepted"
            ),
            "Only an unknown or accepted delivery can be checked. This one is {}.",
            j.status
        );
        sqlx::query("UPDATE delivery_jobs SET check_at=$3,lease_id=NULL WHERE workspace_id=$1 AND action_id=$2")
            .bind(w).bind(action).bind(now).execute(&mut *t).await?;
        let out = json!({"id":action,"status":j.status,"checking":true});
        event(
            t,
            a,
            "delivery.check_requested",
            Some(j.contact_id),
            json!({"id":action,"plan_id":j.plan_id,"touch_id":j.touch_id}),
        )
        .await?;
        return Ok(out);
    }
    let outcome = string(v, "outcome", 20)?;
    let open: bool = sqlx::query_scalar(
        "SELECT resolved_at IS NULL FROM delivery_jobs WHERE workspace_id=$1 AND action_id=$2",
    )
    .bind(w)
    .bind(action)
    .fetch_one(&mut *t)
    .await?;
    ensure!(
        open && matches!(j.status.as_str(), "unknown" | "failed"),
        "Only a failed or unknown delivery needs a decision. This one is {}.",
        if open {
            j.status.as_str()
        } else {
            "already decided"
        }
    );
    let status = match outcome {
        "delivered" => {
            ensure!(
                j.status == "unknown",
                "Only an unknown delivery can be marked delivered. Retry or skip a failed one."
            );
            if j.provider == "simulation" {
                "simulated"
            } else {
                "delivered"
            }
        }
        "not_delivered" => "failed",
        "retry" => "dispatching",
        _ => bail!("outcome must be retry, delivered or not_delivered"),
    };
    let retry = outcome == "retry";
    let retry_at = if retry {
        retry_window(t, w, j.plan_id, now).await?
    } else {
        None
    };
    sqlx::query("UPDATE delivery_jobs SET lease_id=NULL,checks=0,resend=$3,check_at=CASE WHEN $3 THEN $4 END,retry_at=CASE WHEN $3 THEN $6 ELSE retry_at END,resolved_at=CASE WHEN NOT $3 THEN $4 END,reason=$5 WHERE workspace_id=$1 AND action_id=$2")
        .bind(w).bind(action).bind(retry).bind(now).bind(format!("owner: {}", outcome.replace('_', " "))).bind(retry_at).execute(&mut *t).await?;
    if retry {
        settle(t, now, w, j.plan_id).await?;
        let hold = match gate(t, now, w, j.touch_id).await? {
            Some(g)
                if g.sender_provider == "unipile"
                    && g.hold.as_deref() == Some("live delivery disabled") =>
            {
                unipile_dispatch::evaluate_live_hold_runtime(t, now, w, j.touch_id, g.hold).await?
            }
            Some(g) => g.hold,
            None => None,
        };
        ensure!(
            hold.is_none(),
            "This message cannot be sent again: {}",
            hold.unwrap_or_default()
        );
    }
    set_status(
        t,
        a,
        &j,
        action,
        now,
        status,
        Some(&format!("owner: {}", outcome.replace('_', " "))),
        false,
    )
    .await?;
    Ok(json!({"id":action,"status":status,"outcome":outcome}))
}

#[cfg(test)]
#[path = "delivery_test.rs"]
mod tests;
