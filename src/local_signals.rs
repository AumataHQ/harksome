//! Local-only contact intelligence storage, explainable prospect scoring, signal reads,
//! LinkedIn activity merging, and minimized AI evidence projection.
//!
//! Safety boundaries:
//! - Every function accepting `t: &mut PgConnection` assumes the caller has already entered
//!   PostgreSQL tenant RLS scope (`crate::tenant_scope::enter`) and, for writes, acquired the
//!   workspace commit fence (`crm::fence`). All queries still include explicit `workspace_id`
//!   predicates as defense in depth.
//! - Enrichment saves preserve existing non-empty profile fields, merge historical activities,
//!   deduplicate signals, and distinguish initial baseline observations from subsequent changes.
//! - Suppressed contacts and active merged duplicate aliases (`contact_aliases`) are excluded
//!   from prospect ranking, signal feeds/lists, and AI evidence contexts.
//! - AI contexts never query or expose `contacts.email` or `contacts.notes`, and strictly bound
//!   returned string lengths and item counts.

use anyhow::{Result, anyhow, bail, ensure};
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use std::collections::{HashMap, HashSet};
use url::Url;
use uuid::Uuid;

use crate::Actor;

const DEFAULT_LIMIT: usize = 25;
const MAX_LIMIT: usize = 100;
const MAX_PROFILE_SHORT_CHARS: usize = 300;
const MAX_PROFILE_ABOUT_CHARS: usize = 2_000;
const MAX_URL_CHARS: usize = 500;
const MAX_SKILL_CHARS: usize = 120;
const MAX_SKILLS: usize = 50;
const MAX_EXPERIENCE: usize = 30;
const MAX_EDUCATION: usize = 20;
const MAX_ACTIVITIES_PER_KIND: usize = 100;
const MAX_ACTIVITY_TEXT_CHARS: usize = 1_000;
const MAX_ACTIVITY_DATE_CHARS: usize = 40;
const MAX_SIGNAL_KIND_CHARS: usize = 64;
const MAX_SIGNAL_SUMMARY_CHARS: usize = 500;
const MAX_SIGNALS_PER_SAVE: usize = 50;
const MAX_DEDUP_SIGNAL_SCAN: i64 = 500;
const MAX_CONTACT_SIGNALS: i64 = 100;
const MAX_CONTACT_JOBS: i64 = 25;
const MAX_PROSPECT_CANDIDATES: i64 = 500;
const MAX_SIGNALS_PER_CANDIDATE: i64 = 50;

const CTX_TOP_PROSPECTS: usize = 10;
const CTX_RECENT_HIGHLIGHTS: i64 = 15;
const CTX_CONTACT_SIGNALS: usize = 15;
const CTX_KEYWORDS: usize = 50;
const CTX_KEYWORD_CHARS: usize = 80;
const CTX_NAME_CHARS: usize = 160;
const CTX_SHORT_CHARS: usize = 160;
const CTX_ABOUT_CHARS: usize = 500;
const CTX_SIGNAL_SUMMARY_CHARS: usize = 240;
const CTX_URL_CHARS: usize = 200;
const CTX_SKILLS: usize = 15;
const CTX_EXPERIENCE: usize = 6;
const CTX_EDUCATION: usize = 4;
const CTX_ACTIVITIES_PER_KIND: usize = 5;
const CTX_ACTIVITY_TEXT_CHARS: usize = 240;
const CTX_WHY_ITEMS: usize = 4;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Profile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    headline: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    company: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    location: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    about: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    website: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    industry: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    headcount: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    skills: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    experience: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    education: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    posts: Vec<ActivityItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    comments: Vec<ActivityItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    reactions: Vec<ActivityItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ActivityItem {
    text: String,
    url: String,
    date: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SignalInput {
    kind: String,
    summary: String,
    url: String,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
struct SignalRow {
    id: i64,
    contact_id: Uuid,
    kind: String,
    summary: String,
    created_at: DateTime<Utc>,
    baseline: bool,
    url: String,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
struct JobRow {
    id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    contact_id: Option<Uuid>,
    action: String,
    status: String,
    answer: String,
    reason: String,
    objective: String,
    created_at: DateTime<Utc>,
    remaining: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_at: Option<DateTime<Utc>>,
}

#[derive(sqlx::FromRow)]
struct ContactMeta {
    name: String,
    company: String,
    suppressed: bool,
    merged: bool,
}

#[derive(sqlx::FromRow)]
struct StoredProfile {
    profile: Value,
    updated_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct ExistingSignalKey {
    kind: String,
    summary: String,
    url: String,
}

#[derive(sqlx::FromRow)]
struct ProspectCandidate {
    id: Uuid,
    name: String,
    company: String,
    profile: Option<Value>,
    profile_updated_at: Option<DateTime<Utc>>,
    last_signal_at: Option<DateTime<Utc>>,
}

#[derive(sqlx::FromRow)]
struct HighlightRow {
    contact_id: Uuid,
    name: String,
    company: String,
    kind: String,
    summary: String,
    url: String,
    baseline: bool,
    created_at: DateTime<Utc>,
}

struct RankedProspect {
    contact_id: Uuid,
    name: String,
    company: String,
    role: Option<String>,
    score: u32,
    why: Vec<String>,
    last_activity_at: Option<DateTime<Utc>>,
}

struct ScoreInput<'a> {
    profile: &'a Profile,
    profile_updated_at: Option<DateTime<Utc>>,
    signals: &'a [SignalRow],
    contact_company: &'a str,
    keywords: &'a [String],
    now: DateTime<Utc>,
}

enum SignalAfter {
    Id(i64),
    Since(DateTime<Utc>),
}

/// Serve read-only local intelligence commands inside an active tenant-scoped transaction.
pub(crate) async fn read(
    t: &mut PgConnection,
    a: &Actor,
    name: &str,
    v: &Value,
    owner: bool,
) -> Result<Value> {
    ensure!(v.is_object(), "Arguments must be an object");
    let w = a.workspace_id;
    match name {
        "intelligence_get" => read_intelligence_get(t, w, v, a.id, owner).await,
        "prospect_list" => read_prospect_list(t, w, v).await,
        "signal_feed" | "signal_list" => read_signals(t, w, v).await,
        "linkedin_activity" => read_linkedin_activity(t, w, v).await,
        "fit_get" => {
            let keywords = load_keywords(t, w).await?;
            Ok(json!({
                "keywords": keywords,
                "can_manage": owner && a.human,
            }))
        }
        _ => bail!("Unsupported read"),
    }
}

/// Persist a normalized enrichment response (`{profile, signals}`) for one contact.
///
/// Preserves existing non-empty profile fields, merges historical LinkedIn activities,
/// deduplicates signals, and distinguishes initial baseline observations from later changes.
pub(crate) async fn save(t: &mut PgConnection, w: Uuid, c: Uuid, data: &Value) -> Result<()> {
    ensure!(data.is_object(), "Enrichment payload must be a JSON object");

    let incoming_profile = match data.get("profile") {
        None | Some(Value::Null) => Profile::default(),
        Some(val) if val.is_object() => Profile::from_value(val),
        Some(_) => bail!("profile must be a JSON object"),
    };
    let incoming_signals = parse_signal_inputs(data.get("signals"))?;

    sqlx::query("SELECT 1 FROM contacts WHERE workspace_id = $1 AND id = $2")
        .bind(w)
        .bind(c)
        .fetch_one(&mut *t)
        .await?;

    let existing_profile_row: Option<Value> = sqlx::query_scalar(
        "SELECT profile FROM local_profiles WHERE workspace_id = $1 AND contact_id = $2",
    )
    .bind(w)
    .bind(c)
    .fetch_optional(&mut *t)
    .await?;

    let existing_signals: Vec<ExistingSignalKey> = sqlx::query_as(
        "SELECT kind, summary, coalesce(url, '') AS url
         FROM local_signals
         WHERE workspace_id = $1 AND contact_id = $2
         ORDER BY id DESC
         LIMIT $3",
    )
    .bind(w)
    .bind(c)
    .bind(MAX_DEDUP_SIGNAL_SCAN)
    .fetch_all(&mut *t)
    .await?;

    let existing_profile = existing_profile_row
        .as_ref()
        .map(Profile::from_value)
        .unwrap_or_default();
    let has_prior_state = !existing_profile.is_empty() || !existing_signals.is_empty();
    let is_baseline = !has_prior_state;

    let merged_profile = merge_profiles(&existing_profile, &incoming_profile);
    if !merged_profile.is_empty() || existing_profile_row.is_some() {
        let profile_json = serde_json::to_value(&merged_profile)?;
        sqlx::query(
            "INSERT INTO local_profiles(workspace_id, contact_id, profile, updated_at)
             VALUES ($1, $2, $3, now())
             ON CONFLICT (workspace_id, contact_id)
             DO UPDATE SET profile = EXCLUDED.profile, updated_at = now()",
        )
        .bind(w)
        .bind(c)
        .bind(profile_json)
        .execute(&mut *t)
        .await?;
    }

    let mut candidates = incoming_signals;
    if !is_baseline {
        let profile_changes =
            detect_profile_changes(&existing_profile, &incoming_profile, &candidates);
        candidates.extend(profile_changes);
    }

    let to_insert = dedup_signals(&existing_signals, candidates);
    for sig in to_insert {
        sqlx::query(
            "INSERT INTO local_signals(workspace_id, contact_id, kind, summary, url, baseline)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(w)
        .bind(c)
        .bind(&sig.kind)
        .bind(&sig.summary)
        .bind(&sig.url)
        .bind(is_baseline)
        .execute(&mut *t)
        .await?;
    }

    Ok(())
}

/// Build minimized, strictly bounded AI evidence for one contact or for the workspace.
///
/// Never queries or emits `contacts.email` or `contacts.notes`, and excludes suppressed
/// contacts and active merged duplicate aliases.
pub(crate) async fn context(t: &mut PgConnection, w: Uuid, c: Option<Uuid>) -> Result<Value> {
    let keywords = load_keywords(&mut *t, w).await?;
    let now = Utc::now();

    if let Some(contact_id) = c {
        let meta = load_contact_meta(&mut *t, w, contact_id).await?;
        ensure!(!meta.suppressed, "Contact is suppressed");
        ensure!(!meta.merged, "Contact is merged");

        let stored = load_stored_profile(&mut *t, w, contact_id).await?;
        let profile = stored
            .as_ref()
            .map(|p| Profile::from_value(&p.profile))
            .unwrap_or_default();
        let profile_updated_at = stored.map(|p| p.updated_at);
        let signals = load_contact_signals(t, w, contact_id, MAX_CONTACT_SIGNALS).await?;
        let (score, why) = score_contact(&ScoreInput {
            profile: &profile,
            profile_updated_at,
            signals: &signals,
            contact_company: &meta.company,
            keywords: &keywords,
            now,
        });
        return Ok(build_contact_context(
            contact_id,
            &meta.name,
            &meta.company,
            &profile,
            &signals,
            &keywords,
            score,
            &why,
        ));
    }

    let top = ranked_prospects(&mut *t, w, &keywords, CTX_TOP_PROSPECTS, now).await?;
    let highlights: Vec<HighlightRow> = sqlx::query_as(
        "SELECT s.contact_id,
                c.name,
                c.company,
                s.kind,
                s.summary,
                coalesce(s.url, '') AS url,
                s.baseline,
                s.created_at
         FROM local_signals s
         JOIN contacts c
           ON c.workspace_id = s.workspace_id
          AND c.id = s.contact_id
         WHERE s.workspace_id = $1
           AND NOT c.suppressed
           AND NOT EXISTS (
               SELECT 1
               FROM contact_aliases ca
               WHERE ca.workspace_id = c.workspace_id
                 AND ca.duplicate_contact_id = c.id
                 AND ca.reverted_at IS NULL
           )
         ORDER BY s.baseline ASC, s.created_at DESC, s.id DESC
         LIMIT $2",
    )
    .bind(w)
    .bind(CTX_RECENT_HIGHLIGHTS)
    .fetch_all(t)
    .await?;

    Ok(build_workspace_context(&keywords, &top, &highlights))
}

async fn read_intelligence_get(
    t: &mut PgConnection,
    w: Uuid,
    v: &Value,
    actor: Uuid,
    owner: bool,
) -> Result<Value> {
    let contact_id = parse_uuid(v, "contact_id")?;
    let meta = load_contact_meta(&mut *t, w, contact_id).await?;
    let stored = load_stored_profile(&mut *t, w, contact_id).await?;
    let profile = stored
        .as_ref()
        .map(|p| Profile::from_value(&p.profile))
        .unwrap_or_default();
    let profile_updated_at = stored.map(|p| p.updated_at);
    let signals = load_contact_signals(&mut *t, w, contact_id, MAX_CONTACT_SIGNALS).await?;
    let jobs: Vec<JobRow> = sqlx::query_as(
        "SELECT id,
                contact_id,
                action,
                status,
                coalesce(answer, '') AS answer,
                coalesce(reason, '') AS reason,
                coalesce(objective, '') AS objective,
                created_at,
                coalesce(remaining, 0) AS remaining,
                next_at
         FROM local_jobs
         WHERE workspace_id = $1 AND contact_id = $2 AND action IN ('watch','enrich','research')
           AND ($4 OR actor_id=$5)
         ORDER BY (status IN ('queued','running') OR remaining>0) DESC,created_at DESC,id DESC
         LIMIT $3",
    )
    .bind(w)
    .bind(contact_id)
    .bind(MAX_CONTACT_JOBS)
    .bind(owner)
    .bind(actor)
    .fetch_all(&mut *t)
    .await?;

    let watching: bool = sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT 1
             FROM local_jobs
             WHERE workspace_id = $1
               AND contact_id = $2
               AND action = 'watch'
               AND (
                   status IN ('queued', 'running')
                   OR (status = 'done' AND (coalesce(remaining, 0) > 0 OR next_at IS NOT NULL))
               )
         )",
    )
    .bind(w)
    .bind(contact_id)
    .fetch_one(&mut *t)
    .await?;

    let (score, why) = if meta.suppressed {
        (
            None,
            vec!["Excluded from scoring: contact is suppressed".to_owned()],
        )
    } else if meta.merged {
        (
            None,
            vec!["Excluded from scoring: contact is merged".to_owned()],
        )
    } else {
        let keywords = load_keywords(t, w).await?;
        score_contact(&ScoreInput {
            profile: &profile,
            profile_updated_at,
            signals: &signals,
            contact_company: &meta.company,
            keywords: &keywords,
            now: Utc::now(),
        })
    };

    Ok(json!({
        "profile": profile,
        "signals": signals,
        "jobs": jobs,
        "score": score,
        "why": why,
        "watching": watching,
    }))
}

async fn read_prospect_list(t: &mut PgConnection, w: Uuid, v: &Value) -> Result<Value> {
    let limit = parse_limit(v, DEFAULT_LIMIT, MAX_LIMIT)?;
    let keywords = load_keywords(&mut *t, w).await?;
    let ranked = ranked_prospects(t, w, &keywords, limit, Utc::now()).await?;
    let items: Vec<Value> = ranked
        .into_iter()
        .map(|p| {
            json!({
                "contact_id": p.contact_id,
                "name": p.name,
                "score": p.score,
                "why": p.why,
            })
        })
        .collect();
    Ok(json!({ "items": items }))
}

async fn read_signals(t: &mut PgConnection, w: Uuid, v: &Value) -> Result<Value> {
    let limit = parse_limit(v, DEFAULT_LIMIT, MAX_LIMIT)? as i64;
    let contact_id = parse_optional_uuid(v, "contact_id")?;
    let after = parse_after(v)?;

    let items: Vec<SignalRow> = match after {
        None => {
            sqlx::query_as(
                "SELECT s.id,
                        s.contact_id,
                        s.kind,
                        s.summary,
                        s.created_at,
                        s.baseline,
                        coalesce(s.url, '') AS url
                 FROM local_signals s
                 JOIN contacts c
                   ON c.workspace_id = s.workspace_id
                  AND c.id = s.contact_id
                 WHERE s.workspace_id = $1
                   AND NOT c.suppressed
                   AND NOT EXISTS (
                       SELECT 1
                       FROM contact_aliases ca
                       WHERE ca.workspace_id = c.workspace_id
                         AND ca.duplicate_contact_id = c.id
                         AND ca.reverted_at IS NULL
                   )
                   AND ($2::uuid IS NULL OR s.contact_id = $2)
                 ORDER BY s.created_at DESC, s.id DESC
                 LIMIT $3",
            )
            .bind(w)
            .bind(contact_id)
            .bind(limit)
            .fetch_all(t)
            .await?
        }
        Some(SignalAfter::Id(after_id)) => {
            sqlx::query_as(
                "SELECT s.id,
                        s.contact_id,
                        s.kind,
                        s.summary,
                        s.created_at,
                        s.baseline,
                        coalesce(s.url, '') AS url
                 FROM local_signals s
                 JOIN contacts c
                   ON c.workspace_id = s.workspace_id
                  AND c.id = s.contact_id
                 WHERE s.workspace_id = $1
                   AND NOT c.suppressed
                   AND NOT EXISTS (
                       SELECT 1
                       FROM contact_aliases ca
                       WHERE ca.workspace_id = c.workspace_id
                         AND ca.duplicate_contact_id = c.id
                         AND ca.reverted_at IS NULL
                   )
                   AND ($2::uuid IS NULL OR s.contact_id = $2)
                   AND s.id > $3
                 ORDER BY s.id ASC
                 LIMIT $4",
            )
            .bind(w)
            .bind(contact_id)
            .bind(after_id)
            .bind(limit)
            .fetch_all(t)
            .await?
        }
        Some(SignalAfter::Since(after_ts)) => {
            sqlx::query_as(
                "SELECT s.id,
                        s.contact_id,
                        s.kind,
                        s.summary,
                        s.created_at,
                        s.baseline,
                        coalesce(s.url, '') AS url
                 FROM local_signals s
                 JOIN contacts c
                   ON c.workspace_id = s.workspace_id
                  AND c.id = s.contact_id
                 WHERE s.workspace_id = $1
                   AND NOT c.suppressed
                   AND NOT EXISTS (
                       SELECT 1
                       FROM contact_aliases ca
                       WHERE ca.workspace_id = c.workspace_id
                         AND ca.duplicate_contact_id = c.id
                         AND ca.reverted_at IS NULL
                   )
                   AND ($2::uuid IS NULL OR s.contact_id = $2)
                   AND s.created_at > $3
                 ORDER BY s.created_at DESC, s.id DESC
                 LIMIT $4",
            )
            .bind(w)
            .bind(contact_id)
            .bind(after_ts)
            .bind(limit)
            .fetch_all(t)
            .await?
        }
    };

    Ok(json!({ "items": items }))
}

async fn read_linkedin_activity(t: &mut PgConnection, w: Uuid, v: &Value) -> Result<Value> {
    let contact_id = parse_uuid(v, "contact_id")?;
    let kind = v
        .get("kind")
        .and_then(Value::as_str)
        .map(str::trim)
        .ok_or_else(|| anyhow!("Missing string: kind"))?;
    ensure!(
        matches!(kind, "posts" | "comments" | "reactions"),
        "kind must be one of posts, comments, or reactions"
    );
    let limit = parse_limit(v, DEFAULT_LIMIT, MAX_LIMIT)?;

    sqlx::query("SELECT 1 FROM contacts WHERE workspace_id = $1 AND id = $2")
        .bind(w)
        .bind(contact_id)
        .fetch_one(&mut *t)
        .await?;

    let stored = load_stored_profile(t, w, contact_id).await?;
    let profile = stored
        .as_ref()
        .map(|p| Profile::from_value(&p.profile))
        .unwrap_or_default();
    let list = match kind {
        "posts" => &profile.posts,
        "comments" => &profile.comments,
        "reactions" => &profile.reactions,
        _ => unreachable!(),
    };
    let items: Vec<&ActivityItem> = list.iter().take(limit).collect();
    Ok(json!({ "items": items }))
}

async fn load_keywords(t: &mut PgConnection, w: Uuid) -> Result<Vec<String>> {
    let keywords: Option<Vec<String>> = sqlx::query_scalar(
        "SELECT coalesce(keywords, ARRAY[]::text[])
         FROM local_controls
         WHERE workspace_id = $1",
    )
    .bind(w)
    .fetch_optional(t)
    .await?;
    Ok(keywords.unwrap_or_default())
}

async fn load_contact_meta(t: &mut PgConnection, w: Uuid, c: Uuid) -> Result<ContactMeta> {
    let meta = sqlx::query_as(
        "SELECT c.name,
                c.company,
                c.suppressed,
                EXISTS(
                    SELECT 1
                    FROM contact_aliases ca
                    WHERE ca.workspace_id = c.workspace_id
                      AND ca.duplicate_contact_id = c.id
                      AND ca.reverted_at IS NULL
                ) AS merged
         FROM contacts c
         WHERE c.workspace_id = $1 AND c.id = $2",
    )
    .bind(w)
    .bind(c)
    .fetch_one(t)
    .await?;
    Ok(meta)
}

async fn load_stored_profile(
    t: &mut PgConnection,
    w: Uuid,
    c: Uuid,
) -> Result<Option<StoredProfile>> {
    let row = sqlx::query_as(
        "SELECT profile, updated_at
         FROM local_profiles
         WHERE workspace_id = $1 AND contact_id = $2",
    )
    .bind(w)
    .bind(c)
    .fetch_optional(t)
    .await?;
    Ok(row)
}

async fn load_contact_signals(
    t: &mut PgConnection,
    w: Uuid,
    c: Uuid,
    limit: i64,
) -> Result<Vec<SignalRow>> {
    let rows = sqlx::query_as(
        "SELECT id,
                contact_id,
                kind,
                summary,
                created_at,
                baseline,
                coalesce(url, '') AS url
         FROM local_signals
         WHERE workspace_id = $1 AND contact_id = $2
         ORDER BY created_at DESC, id DESC
         LIMIT $3",
    )
    .bind(w)
    .bind(c)
    .bind(limit)
    .fetch_all(t)
    .await?;
    Ok(rows)
}

async fn ranked_prospects(
    t: &mut PgConnection,
    w: Uuid,
    keywords: &[String],
    limit: usize,
    now: DateTime<Utc>,
) -> Result<Vec<RankedProspect>> {
    let candidates: Vec<ProspectCandidate> = sqlx::query_as(
        "SELECT c.id,
                c.name,
                c.company,
                p.profile,
                p.updated_at AS profile_updated_at,
                s.last_signal_at
         FROM contacts c
         LEFT JOIN local_profiles p
           ON p.workspace_id = c.workspace_id
          AND p.contact_id = c.id
         LEFT JOIN LATERAL (
             SELECT max(ls.created_at) AS last_signal_at
             FROM local_signals ls
             WHERE ls.workspace_id = c.workspace_id
               AND ls.contact_id = c.id
         ) s ON true
         WHERE c.workspace_id = $1
           AND NOT c.suppressed
           AND NOT EXISTS (
               SELECT 1
               FROM contact_aliases ca
               WHERE ca.workspace_id = c.workspace_id
                 AND ca.duplicate_contact_id = c.id
                 AND ca.reverted_at IS NULL
           )
           AND (p.contact_id IS NOT NULL OR s.last_signal_at IS NOT NULL)
         ORDER BY greatest(p.updated_at, s.last_signal_at) DESC NULLS LAST, c.id ASC
         LIMIT $2",
    )
    .bind(w)
    .bind(MAX_PROSPECT_CANDIDATES)
    .fetch_all(&mut *t)
    .await?;

    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    let ids: Vec<Uuid> = candidates.iter().map(|c| c.id).collect();
    let signal_rows: Vec<SignalRow> = sqlx::query_as(
        "SELECT id,
                contact_id,
                kind,
                summary,
                created_at,
                baseline,
                coalesce(url, '') AS url
         FROM (
             SELECT id,
                    contact_id,
                    kind,
                    summary,
                    created_at,
                    baseline,
                    url,
                    row_number() OVER (
                        PARTITION BY contact_id
                        ORDER BY created_at DESC, id DESC
                    ) AS rn
             FROM local_signals
             WHERE workspace_id = $1 AND contact_id = ANY($2)
         ) ranked
         WHERE rn <= $3
         ORDER BY contact_id, created_at DESC, id DESC",
    )
    .bind(w)
    .bind(&ids)
    .bind(MAX_SIGNALS_PER_CANDIDATE)
    .fetch_all(t)
    .await?;

    let mut signals_by_contact: HashMap<Uuid, Vec<SignalRow>> = HashMap::new();
    for row in signal_rows {
        signals_by_contact
            .entry(row.contact_id)
            .or_default()
            .push(row);
    }

    let mut ranked = Vec::with_capacity(candidates.len());
    for cand in candidates {
        let profile = cand
            .profile
            .as_ref()
            .map(Profile::from_value)
            .unwrap_or_default();
        let signals = signals_by_contact.remove(&cand.id).unwrap_or_default();
        let (Some(score), why) = score_contact(&ScoreInput {
            profile: &profile,
            profile_updated_at: cand.profile_updated_at,
            signals: &signals,
            contact_company: &cand.company,
            keywords,
            now,
        }) else {
            continue;
        };
        let company = profile
            .company
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or(cand.company);
        let role = profile.role.or(profile.headline);
        let last_activity_at = [cand.profile_updated_at, cand.last_signal_at]
            .into_iter()
            .flatten()
            .max();
        ranked.push(RankedProspect {
            contact_id: cand.id,
            name: cand.name,
            company,
            role,
            score,
            why,
            last_activity_at,
        });
    }

    ranked.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| b.last_activity_at.cmp(&a.last_activity_at))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.contact_id.cmp(&b.contact_id))
    });
    ranked.truncate(limit);
    Ok(ranked)
}

/// Explainable 0..=100 score built from recency (0..=35), evidence (0..=35), and fit keywords (0..=30).
fn score_contact(input: &ScoreInput<'_>) -> (Option<u32>, Vec<String>) {
    if input.profile.is_empty() && input.signals.is_empty() {
        return (None, Vec::new());
    }

    let latest_change = input
        .signals
        .iter()
        .filter(|s| !s.baseline)
        .map(|s| s.created_at)
        .max();
    let latest_any = input
        .signals
        .iter()
        .map(|s| s.created_at)
        .chain(input.profile_updated_at)
        .max();

    let (recency_pts, recency_why) = if let Some(ts) = latest_change {
        let age_days = (input.now - ts).num_days().max(0);
        if age_days <= 7 {
            (35_u32, "Recent change signal within 7 days".to_owned())
        } else if age_days <= 30 {
            (25, "Change signal within 30 days".to_owned())
        } else if age_days <= 90 {
            (15, "Change signal within 90 days".to_owned())
        } else {
            (5, "Older change signal (>90 days)".to_owned())
        }
    } else if let Some(ts) = latest_any {
        let age_days = (input.now - ts).num_days().max(0);
        if age_days <= 7 {
            (
                18,
                "Baseline intelligence refreshed within 7 days".to_owned(),
            )
        } else if age_days <= 30 {
            (
                12,
                "Baseline intelligence refreshed within 30 days".to_owned(),
            )
        } else if age_days <= 90 {
            (
                6,
                "Baseline intelligence refreshed within 90 days".to_owned(),
            )
        } else {
            (2, "Stale baseline intelligence (>90 days)".to_owned())
        }
    } else {
        (0, String::new())
    };

    let mut profile_pts: u32 = 0;
    let mut profile_parts: Vec<&'static str> = Vec::new();
    if input.profile.role.is_some() || input.profile.headline.is_some() {
        profile_pts += 4;
        profile_parts.push("role");
    }
    if input.profile.company.is_some()
        || input.profile.industry.is_some()
        || input.profile.headcount.is_some()
    {
        profile_pts += 3;
        profile_parts.push("company");
    }
    if input.profile.about.is_some()
        || input.profile.location.is_some()
        || input.profile.website.is_some()
    {
        profile_pts += 2;
        profile_parts.push("background");
    }
    if !input.profile.skills.is_empty()
        || !input.profile.experience.is_empty()
        || !input.profile.education.is_empty()
    {
        profile_pts += 3;
        profile_parts.push("history");
    }
    if !input.profile.posts.is_empty()
        || !input.profile.comments.is_empty()
        || !input.profile.reactions.is_empty()
    {
        profile_pts += 3;
        profile_parts.push("activity");
    }

    let change_count = input.signals.iter().filter(|s| !s.baseline).count() as u32;
    let baseline_count = input.signals.iter().filter(|s| s.baseline).count() as u32;
    let distinct_kinds: HashSet<&str> = input.signals.iter().map(|s| s.kind.as_str()).collect();
    let change_pts = change_count.saturating_mul(6).min(15);
    let baseline_pts = baseline_count.saturating_mul(2).min(6);
    let diversity_pts = if distinct_kinds.len() >= 2 { 3 } else { 0 };
    let signal_pts = (change_pts + baseline_pts + diversity_pts).min(20);
    let evidence_pts = (profile_pts + signal_pts).min(35);

    let haystack = build_fit_haystack(input.contact_company, input.profile, input.signals);
    let matched_keywords = match_fit_keywords(&haystack, input.keywords);
    let fit_pts = (matched_keywords.len() as u32).saturating_mul(10).min(30);

    let total = (recency_pts + evidence_pts + fit_pts).min(100);
    let mut why = Vec::new();
    if !recency_why.is_empty() {
        why.push(recency_why);
    }
    if change_count > 0 {
        let noun = if change_count == 1 {
            "signal"
        } else {
            "signals"
        };
        if distinct_kinds.len() >= 2 {
            why.push(format!(
                "{change_count} change {noun} across {} categories",
                distinct_kinds.len()
            ));
        } else {
            why.push(format!("{change_count} change {noun}"));
        }
    } else if baseline_count > 0 {
        let noun = if baseline_count == 1 {
            "observation"
        } else {
            "observations"
        };
        why.push(format!("{baseline_count} baseline {noun}"));
    }
    if !profile_parts.is_empty() {
        why.push(format!("Profile evidence: {}", profile_parts.join(", ")));
    }
    if !matched_keywords.is_empty() {
        let shown: Vec<&str> = matched_keywords
            .iter()
            .take(5)
            .map(String::as_str)
            .collect();
        let extra = matched_keywords.len().saturating_sub(shown.len());
        if extra > 0 {
            why.push(format!(
                "Matches fit keywords: {} (+{extra} more)",
                shown.join(", ")
            ));
        } else {
            why.push(format!("Matches fit keywords: {}", shown.join(", ")));
        }
    }

    (Some(total), why)
}

fn build_fit_haystack(contact_company: &str, profile: &Profile, signals: &[SignalRow]) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if !contact_company.trim().is_empty() {
        parts.push(contact_company);
    }
    for opt in [
        &profile.headline,
        &profile.role,
        &profile.company,
        &profile.location,
        &profile.about,
        &profile.industry,
        &profile.headcount,
    ] {
        if let Some(s) = opt.as_deref() {
            parts.push(s);
        }
    }
    for s in profile
        .skills
        .iter()
        .chain(profile.experience.iter())
        .chain(profile.education.iter())
    {
        parts.push(s);
    }
    for item in profile
        .posts
        .iter()
        .chain(profile.comments.iter())
        .chain(profile.reactions.iter())
    {
        if !item.text.is_empty() {
            parts.push(&item.text);
        }
    }
    for sig in signals {
        parts.push(&sig.kind);
        parts.push(&sig.summary);
    }
    collapse_lower(&parts.join(" "))
}

fn match_fit_keywords(haystack: &str, keywords: &[String]) -> Vec<String> {
    if haystack.is_empty() || keywords.is_empty() {
        return Vec::new();
    }
    let mut seen = HashSet::new();
    let mut matched = Vec::new();
    for raw in keywords {
        let trimmed = raw.trim();
        let needle = collapse_lower(trimmed);
        if needle.is_empty() || !seen.insert(needle.clone()) {
            continue;
        }
        if contains_keyword(haystack, &needle) {
            matched.push(truncate_chars(trimmed, CTX_KEYWORD_CHARS));
        }
    }
    matched
}

fn contains_keyword(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    let first_alnum = needle.chars().next().is_some_and(char::is_alphanumeric);
    let last_alnum = needle
        .chars()
        .next_back()
        .is_some_and(char::is_alphanumeric);
    let mut offset = 0;
    while let Some(pos) = haystack[offset..].find(needle) {
        let start = offset + pos;
        let end = start + needle.len();
        let left_ok = !first_alnum
            || haystack[..start]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_alphanumeric());
        let right_ok = !last_alnum
            || haystack[end..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_alphanumeric());
        if left_ok && right_ok {
            return true;
        }
        let Some(ch) = haystack[start..].chars().next() else {
            break;
        };
        offset = start + ch.len_utf8();
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn build_contact_context(
    contact_id: Uuid,
    name: &str,
    company: &str,
    profile: &Profile,
    signals: &[SignalRow],
    keywords: &[String],
    score: Option<u32>,
    why: &[String],
) -> Value {
    let mut ordered_signals: Vec<&SignalRow> = signals.iter().collect();
    ordered_signals.sort_by(|a, b| {
        a.baseline
            .cmp(&b.baseline)
            .then_with(|| b.created_at.cmp(&a.created_at))
            .then_with(|| b.id.cmp(&a.id))
    });
    let compact_signals: Vec<Value> = ordered_signals
        .into_iter()
        .take(CTX_CONTACT_SIGNALS)
        .map(|s| {
            json!({
                "kind": truncate_chars(&s.kind, MAX_SIGNAL_KIND_CHARS),
                "summary": truncate_chars(&s.summary, CTX_SIGNAL_SUMMARY_CHARS),
                "url": truncate_chars(&s.url, CTX_URL_CHARS),
                "baseline": s.baseline,
                "created_at": s.created_at,
            })
        })
        .collect();

    let compact_keywords = compact_keyword_list(keywords);
    let compact_why: Vec<String> = why
        .iter()
        .take(CTX_WHY_ITEMS)
        .map(|s| truncate_chars(s, CTX_SHORT_CHARS))
        .collect();

    json!({
        "scope": "contact",
        "contact": {
            "id": contact_id,
            "name": clean_text(name, CTX_NAME_CHARS).unwrap_or_default(),
            "company": clean_text(company, CTX_SHORT_CHARS).unwrap_or_default(),
        },
        "fit_keywords": compact_keywords,
        "score": score,
        "why": compact_why,
        "profile": profile.minimized(),
        "signals": compact_signals,
    })
}

fn build_workspace_context(
    keywords: &[String],
    top: &[RankedProspect],
    highlights: &[HighlightRow],
) -> Value {
    let top_prospects: Vec<Value> = top
        .iter()
        .take(CTX_TOP_PROSPECTS)
        .map(|p| {
            let mut item = json!({
                "contact_id": p.contact_id,
                "name": clean_text(&p.name, CTX_NAME_CHARS).unwrap_or_default(),
                "company": clean_text(&p.company, CTX_SHORT_CHARS).unwrap_or_default(),
                "score": p.score,
                "why": p
                    .why
                    .iter()
                    .take(CTX_WHY_ITEMS)
                    .map(|s| truncate_chars(s, CTX_SHORT_CHARS))
                    .collect::<Vec<_>>(),
            });
            if let Some(role) = p
                .role
                .as_deref()
                .and_then(|r| clean_text(r, CTX_SHORT_CHARS))
            {
                item["role"] = json!(role);
            }
            item
        })
        .collect();

    let recent_highlights: Vec<Value> = highlights
        .iter()
        .take(CTX_RECENT_HIGHLIGHTS as usize)
        .map(|h| {
            json!({
                "contact_id": h.contact_id,
                "name": clean_text(&h.name, CTX_NAME_CHARS).unwrap_or_default(),
                "company": clean_text(&h.company, CTX_SHORT_CHARS).unwrap_or_default(),
                "kind": truncate_chars(&h.kind, MAX_SIGNAL_KIND_CHARS),
                "summary": truncate_chars(&h.summary, CTX_SIGNAL_SUMMARY_CHARS),
                "url": truncate_chars(&h.url, CTX_URL_CHARS),
                "baseline": h.baseline,
                "created_at": h.created_at,
            })
        })
        .collect();

    json!({
        "scope": "workspace",
        "fit": {
            "keywords": compact_keyword_list(keywords),
        },
        "top_prospects": top_prospects,
        "recent_highlights": recent_highlights,
    })
}

fn compact_keyword_list(keywords: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in keywords {
        if out.len() >= CTX_KEYWORDS {
            break;
        }
        let Some(cleaned) = clean_text(raw, CTX_KEYWORD_CHARS) else {
            continue;
        };
        let key = cleaned.to_lowercase();
        if seen.insert(key) {
            out.push(cleaned);
        }
    }
    out
}

impl Profile {
    fn from_value(value: &Value) -> Self {
        let Some(obj) = value.as_object() else {
            return Self::default();
        };
        Self {
            headline: opt_clean_field(obj, "headline", MAX_PROFILE_SHORT_CHARS),
            role: opt_clean_field(obj, "role", MAX_PROFILE_SHORT_CHARS),
            company: opt_clean_field(obj, "company", MAX_PROFILE_SHORT_CHARS),
            location: opt_clean_field(obj, "location", MAX_PROFILE_SHORT_CHARS),
            about: opt_clean_field(obj, "about", MAX_PROFILE_ABOUT_CHARS),
            website: opt_website_field(obj, "website", MAX_URL_CHARS),
            industry: opt_clean_field(obj, "industry", MAX_PROFILE_SHORT_CHARS),
            headcount: opt_clean_field(obj, "headcount", MAX_PROFILE_SHORT_CHARS),
            skills: parse_string_list(obj.get("skills"), MAX_SKILLS, MAX_SKILL_CHARS),
            experience: parse_string_list(
                obj.get("experience"),
                MAX_EXPERIENCE,
                MAX_PROFILE_SHORT_CHARS,
            ),
            education: parse_string_list(
                obj.get("education"),
                MAX_EDUCATION,
                MAX_PROFILE_SHORT_CHARS,
            ),
            posts: parse_activity_list(obj.get("posts")),
            comments: parse_activity_list(obj.get("comments")),
            reactions: parse_activity_list(obj.get("reactions")),
        }
    }

    fn is_empty(&self) -> bool {
        self.headline.is_none()
            && self.role.is_none()
            && self.company.is_none()
            && self.location.is_none()
            && self.about.is_none()
            && self.website.is_none()
            && self.industry.is_none()
            && self.headcount.is_none()
            && self.skills.is_empty()
            && self.experience.is_empty()
            && self.education.is_empty()
            && self.posts.is_empty()
            && self.comments.is_empty()
            && self.reactions.is_empty()
    }

    fn minimized(&self) -> Self {
        Self {
            headline: self
                .headline
                .as_deref()
                .map(|s| truncate_chars(s, CTX_SHORT_CHARS)),
            role: self
                .role
                .as_deref()
                .map(|s| truncate_chars(s, CTX_SHORT_CHARS)),
            company: self
                .company
                .as_deref()
                .map(|s| truncate_chars(s, CTX_SHORT_CHARS)),
            location: self
                .location
                .as_deref()
                .map(|s| truncate_chars(s, CTX_SHORT_CHARS)),
            about: self
                .about
                .as_deref()
                .map(|s| truncate_chars(s, CTX_ABOUT_CHARS)),
            website: self
                .website
                .as_deref()
                .map(|s| truncate_chars(s, CTX_URL_CHARS)),
            industry: self
                .industry
                .as_deref()
                .map(|s| truncate_chars(s, CTX_SHORT_CHARS)),
            headcount: self
                .headcount
                .as_deref()
                .map(|s| truncate_chars(s, CTX_SHORT_CHARS)),
            skills: self
                .skills
                .iter()
                .take(CTX_SKILLS)
                .map(|s| truncate_chars(s, CTX_KEYWORD_CHARS))
                .collect(),
            experience: self
                .experience
                .iter()
                .take(CTX_EXPERIENCE)
                .map(|s| truncate_chars(s, CTX_SHORT_CHARS))
                .collect(),
            education: self
                .education
                .iter()
                .take(CTX_EDUCATION)
                .map(|s| truncate_chars(s, CTX_SHORT_CHARS))
                .collect(),
            posts: minimize_activities(&self.posts),
            comments: minimize_activities(&self.comments),
            reactions: minimize_activities(&self.reactions),
        }
    }
}

fn minimize_activities(items: &[ActivityItem]) -> Vec<ActivityItem> {
    items
        .iter()
        .take(CTX_ACTIVITIES_PER_KIND)
        .map(|item| ActivityItem {
            text: truncate_chars(&item.text, CTX_ACTIVITY_TEXT_CHARS),
            url: truncate_chars(&item.url, CTX_URL_CHARS),
            date: truncate_chars(&item.date, MAX_ACTIVITY_DATE_CHARS),
        })
        .collect()
}

fn merge_opt(existing: Option<&str>, incoming: Option<&str>) -> Option<String> {
    incoming.or(existing).map(str::to_owned)
}

fn merge_string_list(existing: &[String], incoming: &[String], max: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in existing.iter().chain(incoming.iter()) {
        if out.len() >= max {
            break;
        }
        let key = norm_text(item);
        if !key.is_empty() && seen.insert(key) {
            out.push(item.clone());
        }
    }
    out
}

fn merge_profiles(existing: &Profile, incoming: &Profile) -> Profile {
    Profile {
        headline: merge_opt(existing.headline.as_deref(), incoming.headline.as_deref()),
        role: merge_opt(existing.role.as_deref(), incoming.role.as_deref()),
        company: merge_opt(existing.company.as_deref(), incoming.company.as_deref()),
        location: merge_opt(existing.location.as_deref(), incoming.location.as_deref()),
        about: merge_opt(existing.about.as_deref(), incoming.about.as_deref()),
        website: merge_opt(existing.website.as_deref(), incoming.website.as_deref()),
        industry: merge_opt(existing.industry.as_deref(), incoming.industry.as_deref()),
        headcount: merge_opt(existing.headcount.as_deref(), incoming.headcount.as_deref()),
        skills: merge_string_list(&existing.skills, &incoming.skills, MAX_SKILLS),
        experience: merge_string_list(&existing.experience, &incoming.experience, MAX_EXPERIENCE),
        education: merge_string_list(&existing.education, &incoming.education, MAX_EDUCATION),
        posts: merge_activities(&existing.posts, &incoming.posts),
        comments: merge_activities(&existing.comments, &incoming.comments),
        reactions: merge_activities(&existing.reactions, &incoming.reactions),
    }
}

fn activities_match(a: &ActivityItem, b: &ActivityItem) -> bool {
    if !a.url.is_empty() && !b.url.is_empty() {
        return norm_url(&a.url) == norm_url(&b.url);
    }
    let ta = norm_text(&a.text);
    let tb = norm_text(&b.text);
    if !ta.is_empty() && ta == tb {
        return a.date.is_empty() || b.date.is_empty() || norm_text(&a.date) == norm_text(&b.date);
    }
    false
}

fn merge_activity_entry(target: &mut ActivityItem, incoming: &ActivityItem) {
    if target.text.is_empty()
        || (!incoming.text.is_empty() && incoming.text.len() > target.text.len())
    {
        target.text.clone_from(&incoming.text);
    }
    if target.url.is_empty() && !incoming.url.is_empty() {
        target.url.clone_from(&incoming.url);
    }
    if target.date.is_empty()
        || (!incoming.date.is_empty() && incoming.date.len() > target.date.len())
    {
        target.date.clone_from(&incoming.date);
    }
}

fn merge_activities(existing: &[ActivityItem], incoming: &[ActivityItem]) -> Vec<ActivityItem> {
    struct Entry {
        item: ActivityItem,
        is_new: bool,
        order: usize,
    }

    let mut merged: Vec<Entry> = Vec::with_capacity(existing.len() + incoming.len());
    let mut seq = 0usize;

    for (items, is_new) in [(existing, false), (incoming, true)] {
        for item in items {
            if item.text.is_empty() && item.url.is_empty() {
                continue;
            }
            if let Some(found) = merged.iter_mut().find(|e| activities_match(&e.item, item)) {
                merge_activity_entry(&mut found.item, item);
            } else {
                merged.push(Entry {
                    item: item.clone(),
                    is_new,
                    order: seq,
                });
                seq += 1;
            }
        }
    }

    merged.sort_by(|a, b| {
        let ta = parse_activity_timestamp(&a.item.date);
        let tb = parse_activity_timestamp(&b.item.date);
        tb.cmp(&ta)
            .then_with(|| b.item.date.cmp(&a.item.date))
            .then_with(|| b.is_new.cmp(&a.is_new))
            .then_with(|| a.order.cmp(&b.order))
    });

    merged
        .into_iter()
        .take(MAX_ACTIVITIES_PER_KIND)
        .map(|e| e.item)
        .collect()
}

fn changed_field<'a>(
    old: &'a Option<String>,
    new: &'a Option<String>,
) -> Option<(&'a str, &'a str)> {
    let old = old.as_deref()?;
    let new = new.as_deref()?;
    if norm_text(old) == norm_text(new) {
        return None;
    }
    Some((old, new))
}

fn signal_mentions(signals: &[SignalInput], kinds: &[&str], value: &str) -> bool {
    let needle = norm_text(value);
    signals.iter().any(|s| {
        kinds.contains(&s.kind.as_str())
            || (!needle.is_empty() && contains_keyword(&norm_text(&s.summary), &needle))
    })
}

fn detect_profile_changes(
    existing: &Profile,
    incoming: &Profile,
    incoming_signals: &[SignalInput],
) -> Vec<SignalInput> {
    let mut changes = Vec::new();
    let mut role_or_company_changed = false;

    if let Some((old, new)) = changed_field(&existing.role, &incoming.role) {
        role_or_company_changed = true;
        if !signal_mentions(incoming_signals, &["role_change", "job_change"], new) {
            changes.push(SignalInput {
                kind: "role_change".to_owned(),
                summary: truncate_chars(
                    &format!("Role changed from {old} to {new}"),
                    MAX_SIGNAL_SUMMARY_CHARS,
                ),
                url: String::new(),
            });
        }
    }

    if let Some((old, new)) = changed_field(&existing.company, &incoming.company) {
        role_or_company_changed = true;
        if !signal_mentions(incoming_signals, &["company_change", "job_change"], new) {
            changes.push(SignalInput {
                kind: "company_change".to_owned(),
                summary: truncate_chars(
                    &format!("Company changed from {old} to {new}"),
                    MAX_SIGNAL_SUMMARY_CHARS,
                ),
                url: String::new(),
            });
        }
    }

    if !role_or_company_changed {
        let changed = changed_field(&existing.headline, &incoming.headline).filter(|(_, new)| {
            !signal_mentions(
                incoming_signals,
                &["headline_change", "role_change", "job_change"],
                new,
            )
        });
        if let Some((old, new)) = changed {
            changes.push(SignalInput {
                kind: "headline_change".to_owned(),
                summary: truncate_chars(
                    &format!("Headline changed from {old} to {new}"),
                    MAX_SIGNAL_SUMMARY_CHARS,
                ),
                url: String::new(),
            });
        }
    }

    changes
}

fn dedup_signals(existing: &[ExistingSignalKey], candidates: Vec<SignalInput>) -> Vec<SignalInput> {
    let mut seen_summaries: HashSet<String> = HashSet::with_capacity(existing.len());
    let mut seen_kind_urls: HashSet<(String, String)> = HashSet::new();

    for row in existing {
        let summary_key = norm_text(&row.summary);
        if !summary_key.is_empty() {
            seen_summaries.insert(summary_key);
        }
        let url_key = norm_url(&row.url);
        if !url_key.is_empty() {
            seen_kind_urls.insert((norm_kind(&row.kind), url_key));
        }
    }

    let mut out = Vec::new();
    for cand in candidates {
        if out.len() >= MAX_SIGNALS_PER_SAVE {
            break;
        }
        let summary_key = norm_text(&cand.summary);
        if summary_key.is_empty() || seen_summaries.contains(&summary_key) {
            continue;
        }
        let url_key = norm_url(&cand.url);
        let kind_url = (!url_key.is_empty()).then(|| (norm_kind(&cand.kind), url_key));
        if kind_url
            .as_ref()
            .is_some_and(|key| seen_kind_urls.contains(key))
        {
            continue;
        }
        seen_summaries.insert(summary_key);
        if let Some(key) = kind_url {
            seen_kind_urls.insert(key);
        }
        out.push(cand);
    }
    out
}

fn parse_signal_inputs(raw: Option<&Value>) -> Result<Vec<SignalInput>> {
    let Some(val) = raw else {
        return Ok(Vec::new());
    };
    if val.is_null() {
        return Ok(Vec::new());
    }
    let arr = val
        .as_array()
        .ok_or_else(|| anyhow!("signals must be an array"))?;
    let mut out = Vec::with_capacity(arr.len().min(MAX_SIGNALS_PER_SAVE));
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(summary) = obj
            .get("summary")
            .and_then(Value::as_str)
            .and_then(|s| clean_text(s, MAX_SIGNAL_SUMMARY_CHARS))
        else {
            continue;
        };
        let kind = obj
            .get("kind")
            .and_then(Value::as_str)
            .map(norm_kind)
            .unwrap_or_else(|| "observation".to_owned());
        let url = obj
            .get("url")
            .and_then(Value::as_str)
            .map(|u| sanitize_url(u, MAX_URL_CHARS))
            .unwrap_or_default();
        out.push(SignalInput { kind, summary, url });
    }
    Ok(out)
}

fn parse_string_list(raw: Option<&Value>, max_items: usize, max_chars: usize) -> Vec<String> {
    let Some(arr) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in arr {
        if out.len() >= max_items {
            break;
        }
        let Some(cleaned) = item.as_str().and_then(|s| clean_text(s, max_chars)) else {
            continue;
        };
        let key = norm_text(&cleaned);
        if !key.is_empty() && seen.insert(key) {
            out.push(cleaned);
        }
    }
    out
}

fn parse_activity_list(raw: Option<&Value>) -> Vec<ActivityItem> {
    let Some(arr) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut parsed = Vec::with_capacity(arr.len().min(MAX_ACTIVITIES_PER_KIND));
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let text = obj
            .get("text")
            .and_then(Value::as_str)
            .and_then(|s| clean_text(s, MAX_ACTIVITY_TEXT_CHARS))
            .unwrap_or_default();
        let url = obj
            .get("url")
            .and_then(Value::as_str)
            .map(|u| sanitize_url(u, MAX_URL_CHARS))
            .unwrap_or_default();
        let date = obj
            .get("date")
            .and_then(Value::as_str)
            .and_then(|s| clean_text(s, MAX_ACTIVITY_DATE_CHARS))
            .unwrap_or_default();
        if text.is_empty() && url.is_empty() {
            continue;
        }
        parsed.push(ActivityItem { text, url, date });
    }
    merge_activities(&[], &parsed)
}

fn opt_clean_field(obj: &Map<String, Value>, key: &str, max_chars: usize) -> Option<String> {
    obj.get(key)
        .and_then(Value::as_str)
        .and_then(|s| clean_text(s, max_chars))
}

fn opt_website_field(obj: &Map<String, Value>, key: &str, max_chars: usize) -> Option<String> {
    let raw = obj.get(key).and_then(Value::as_str)?.trim();
    if raw.is_empty() || raw.chars().count() > max_chars || raw.chars().any(char::is_control) {
        return None;
    }
    if raw.contains("://") {
        let safe = sanitize_url(raw, max_chars);
        return (!safe.is_empty()).then_some(safe);
    }
    if raw.contains(':') || raw.chars().any(char::is_whitespace) || !raw.contains('.') {
        return None;
    }
    Some(raw.to_owned())
}

fn parse_uuid(v: &Value, key: &str) -> Result<Uuid> {
    let raw = v
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Missing UUID: {key}"))?
        .trim();
    ensure!(raw.len() <= 36 && !raw.contains('\0'), "Invalid {key}");
    raw.parse().map_err(|_| anyhow!("Invalid UUID: {key}"))
}

fn parse_optional_uuid(v: &Value, key: &str) -> Result<Option<Uuid>> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(_) => Ok(Some(parse_uuid(v, key)?)),
    }
}

fn parse_limit(v: &Value, default: usize, max: usize) -> Result<usize> {
    match v.get("limit") {
        None | Some(Value::Null) => Ok(default),
        Some(raw) => {
            let n = raw
                .as_i64()
                .ok_or_else(|| anyhow!("limit must be an integer"))?;
            Ok(n.clamp(1, max as i64) as usize)
        }
    }
}

fn parse_after(v: &Value) -> Result<Option<SignalAfter>> {
    match v.get("after") {
        None | Some(Value::Null) => Ok(None),
        Some(raw) => {
            if let Some(id) = raw.as_i64() {
                ensure!(id >= 0, "after must be a non-negative integer");
                return Ok(Some(SignalAfter::Id(id)));
            }
            if let Some(s) = raw.as_str() {
                let trimmed = s.trim();
                ensure!(
                    !trimmed.is_empty() && trimmed.len() <= 64,
                    "Invalid after timestamp"
                );
                let dt = DateTime::parse_from_rfc3339(trimmed).map_err(|_| {
                    anyhow!("after must be a non-negative integer or RFC 3339 timestamp")
                })?;
                return Ok(Some(SignalAfter::Since(dt.with_timezone(&Utc))));
            }
            bail!("after must be a non-negative integer or RFC 3339 timestamp");
        }
    }
}

fn clean_text(raw: &str, max_chars: usize) -> Option<String> {
    let mut out = String::with_capacity(raw.len().min(max_chars));
    let mut prev_space = true;
    let mut chars = 0usize;
    for ch in raw.chars() {
        if ch == '\0' {
            continue;
        }
        if ch.is_whitespace() || ch.is_control() {
            if !prev_space && chars < max_chars {
                out.push(' ');
                chars += 1;
                prev_space = true;
            }
            continue;
        }
        if chars >= max_chars {
            break;
        }
        out.push(ch);
        chars += 1;
        prev_space = false;
    }
    let trimmed = out.trim_end();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => s[..idx].trim_end().to_owned(),
        None => s.to_owned(),
    }
}

fn collapse_lower(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = true;
    for ch in raw.chars().flat_map(char::to_lowercase) {
        if ch.is_whitespace() || ch.is_control() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim_end().to_owned()
}

fn norm_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = true;
    for ch in raw.chars().flat_map(char::to_lowercase) {
        if ch.is_alphanumeric() {
            out.push(ch);
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    out.trim_end().to_owned()
}

fn norm_kind(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_sep = true;
    for ch in raw.trim().chars().flat_map(char::to_lowercase) {
        if out.len() >= MAX_SIGNAL_KIND_CHARS {
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '.' {
            out.push(ch);
            prev_sep = false;
        } else if matches!(ch, '_' | '-' | ' ' | '/') && !prev_sep {
            out.push('_');
            prev_sep = true;
        }
    }
    let trimmed = out.trim_end_matches('_');
    if trimmed.is_empty() {
        "observation".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn sanitize_url(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > max_chars
        || trimmed.chars().any(char::is_control)
    {
        return String::new();
    }
    let Ok(parsed) = Url::parse(trimmed) else {
        return String::new();
    };
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return String::new();
    }
    let s = parsed.as_str();
    if s.chars().count() > max_chars {
        String::new()
    } else {
        s.to_owned()
    }
}

fn norm_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(mut parsed) = Url::parse(trimmed) {
        parsed.set_fragment(None);
        let kept: Vec<(String, String)> = parsed
            .query_pairs()
            .filter(|(k, _)| !k.to_ascii_lowercase().starts_with("utm_"))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        if kept.is_empty() {
            parsed.set_query(None);
        } else {
            let mut pairs = parsed.query_pairs_mut();
            pairs.clear();
            for (k, v) in kept {
                pairs.append_pair(&k, &v);
            }
        }
        return parsed.as_str().trim_end_matches('/').to_owned();
    }
    trimmed.trim_end_matches('/').to_ascii_lowercase()
}

fn parse_activity_timestamp(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.timestamp());
    }
    if let Ok(d) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        return d.and_hms_opt(0, 0, 0).map(|dt| dt.and_utc().timestamp());
    }
    if trimmed.len() == 7 {
        let full = format!("{trimmed}-01");
        if let Ok(d) = NaiveDate::parse_from_str(&full, "%Y-%m-%d") {
            return d.and_hms_opt(0, 0, 0).map(|dt| dt.and_utc().timestamp());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use sha2::{Digest, Sha256};
    use sqlx::PgPool;

    fn sample_signal(
        id: i64,
        contact_id: Uuid,
        kind: &str,
        summary: &str,
        baseline: bool,
        created_at: DateTime<Utc>,
    ) -> SignalRow {
        SignalRow {
            id,
            contact_id,
            kind: kind.to_owned(),
            summary: summary.to_owned(),
            created_at,
            baseline,
            url: String::new(),
        }
    }

    #[test]
    fn profile_merge_preserves_existing_fields_and_strips_unsafe_or_private_keys() {
        let first = Profile::from_value(&json!({
            "headline": "VP Engineering at Northwind Labs",
            "role": "VP Engineering",
            "company": "Northwind Labs",
            "website": "https://northwind.invalid",
            "skills": ["Rust", "PostgreSQL"],
            "email": "private@northwind.invalid",
            "notes": "Private internal memo",
            "posts": [
                {
                    "text": "Shipping reliable systems",
                    "url": "https://social.invalid/posts/100",
                    "date": "2026-03-01"
                }
            ]
        }));
        let serialized = serde_json::to_value(&first).unwrap();
        assert!(serialized.get("email").is_none());
        assert!(serialized.get("notes").is_none());

        let second = Profile::from_value(&json!({
            "headline": "",
            "role": null,
            "location": "Toronto",
            "website": "javascript:alert(1)",
            "skills": ["rust", "Distributed Systems"],
            "posts": [
                {
                    "text": "Shipping reliable systems with strict tests",
                    "url": "https://SOCIAL.INVALID/posts/100/?utm_source=feed#top",
                    "date": "2026-03-01"
                },
                {
                    "text": "Hiring platform engineers",
                    "url": "https://social.invalid/posts/200",
                    "date": "2026-04-12"
                }
            ]
        }));

        let merged = merge_profiles(&first, &second);
        assert_eq!(
            merged.headline.as_deref(),
            Some("VP Engineering at Northwind Labs")
        );
        assert_eq!(merged.role.as_deref(), Some("VP Engineering"));
        assert_eq!(merged.company.as_deref(), Some("Northwind Labs"));
        assert_eq!(merged.location.as_deref(), Some("Toronto"));
        assert_eq!(
            merged.website.as_deref(),
            Some("https://northwind.invalid/")
        );
        assert_eq!(
            merged.skills,
            vec!["Rust", "PostgreSQL", "Distributed Systems"]
        );
        assert_eq!(merged.posts.len(), 2);
        assert_eq!(merged.posts[0].text, "Hiring platform engineers");
        assert_eq!(
            merged.posts[1].text,
            "Shipping reliable systems with strict tests"
        );
    }

    #[test]
    fn activity_merge_keeps_distinct_urls_with_same_text_and_merges_past_items() {
        let existing = vec![
            ActivityItem {
                text: "Congratulations!".to_owned(),
                url: "https://social.invalid/comments/1".to_owned(),
                date: "2026-02-01".to_owned(),
            },
            ActivityItem {
                text: "Older insight from last quarter".to_owned(),
                url: "https://social.invalid/comments/0".to_owned(),
                date: "2026-01-15".to_owned(),
            },
        ];
        let incoming = vec![ActivityItem {
            text: "Congratulations!".to_owned(),
            url: "https://social.invalid/comments/2".to_owned(),
            date: "2026-02-01".to_owned(),
        }];

        let merged = merge_activities(&existing, &incoming);
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[2].text, "Older insight from last quarter");
    }

    #[test]
    fn signal_dedup_and_profile_change_detection() {
        let existing = vec![ExistingSignalKey {
            kind: "funding".to_owned(),
            summary: "Northwind Labs raised Series A!".to_owned(),
            url: "https://news.invalid/series-a/".to_owned(),
        }];
        let candidates = vec![
            SignalInput {
                kind: "funding".to_owned(),
                summary: "northwind labs  raised series a".to_owned(),
                url: String::new(),
            },
            SignalInput {
                kind: "funding".to_owned(),
                summary: "Northwind announces Series A round".to_owned(),
                url: "https://NEWS.INVALID/series-a?utm_campaign=launch".to_owned(),
            },
            SignalInput {
                kind: "hiring".to_owned(),
                summary: "Hiring Rust backend engineers".to_owned(),
                url: "https://NEWS.INVALID/series-a".to_owned(),
            },
            SignalInput {
                kind: "hiring".to_owned(),
                summary: "Hiring Rust backend engineers.".to_owned(),
                url: String::new(),
            },
        ];
        let unique = dedup_signals(&existing, candidates);
        assert_eq!(unique.len(), 1);
        assert_eq!(unique[0].kind, "hiring");

        let old_profile = Profile::from_value(&json!({
            "role": "Director of Engineering",
            "company": "Northwind Labs",
            "headline": "Director of Engineering at Northwind Labs"
        }));
        let new_profile = Profile::from_value(&json!({
            "role": "CTO",
            "company": "Solstice Systems",
            "headline": "CTO at Solstice Systems"
        }));
        let changes = detect_profile_changes(&old_profile, &new_profile, &[]);
        let kinds: Vec<&str> = changes.iter().map(|c| c.kind.as_str()).collect();
        assert_eq!(kinds, vec!["role_change", "company_change"]);

        // Incoming explicit change signal prevents redundant synthetic change signal.
        let explicit = vec![SignalInput {
            kind: "job_change".to_owned(),
            summary: "Joined Solstice Systems as CTO".to_owned(),
            url: String::new(),
        }];
        assert!(detect_profile_changes(&old_profile, &new_profile, &explicit).is_empty());
    }

    #[test]
    fn explainable_scoring_rewards_recency_evidence_and_word_boundary_fit() {
        let now = Utc::now();
        let contact_id = Uuid::new_v4();
        let empty = Profile::default();
        let (none_score, none_why) = score_contact(&ScoreInput {
            profile: &empty,
            profile_updated_at: None,
            signals: &[],
            contact_company: "Northwind",
            keywords: &["rust".to_owned()],
            now,
        });
        assert!(none_score.is_none());
        assert!(none_why.is_empty());

        let strong_profile = Profile::from_value(&json!({
            "headline": "CTO building applied AI devtools",
            "role": "CTO",
            "company": "Northwind Labs",
            "industry": "Developer Tools",
            "about": "Building Rust infrastructure for self-hosted teams.",
            "skills": ["Rust", "PostgreSQL"],
            "posts": [
                {
                    "text": "Why we chose Rust",
                    "url": "https://social.invalid/p/1",
                    "date": "2026-04-10"
                }
            ]
        }));
        let recent_signals = vec![
            sample_signal(
                2,
                contact_id,
                "funding",
                "Northwind Labs raised Series A for developer tools",
                false,
                now - Duration::days(2),
            ),
            sample_signal(
                1,
                contact_id,
                "hiring",
                "Hiring Rust engineers",
                false,
                now - Duration::days(4),
            ),
        ];
        let keywords = vec![
            "rust".to_owned(),
            "ai".to_owned(),
            "devtools".to_owned(),
            "c++".to_owned(),
        ];
        let (strong_score, strong_why) = score_contact(&ScoreInput {
            profile: &strong_profile,
            profile_updated_at: Some(now - Duration::days(1)),
            signals: &recent_signals,
            contact_company: "Northwind Labs",
            keywords: &keywords,
            now,
        });
        let strong_score = strong_score.unwrap();
        assert!((90..=100).contains(&strong_score));
        assert!(strong_why.iter().any(|w| w.contains("within 7 days")));
        assert!(
            strong_why
                .iter()
                .any(|w| w.contains("Matches fit keywords"))
        );

        // Verify word-boundary matching: "ai" must not match "email", "rust" must not match "trusted".
        let false_positive_profile = Profile::from_value(&json!({
            "headline": "Trusted email operations lead",
            "company": "Detail Retail Co"
        }));
        let stale_signals = vec![sample_signal(
            3,
            contact_id,
            "observation",
            "Maintains trusted email newsletter",
            true,
            now - Duration::days(120),
        )];
        let (weak_score, weak_why) = score_contact(&ScoreInput {
            profile: &false_positive_profile,
            profile_updated_at: Some(now - Duration::days(120)),
            signals: &stale_signals,
            contact_company: "Detail Retail Co",
            keywords: &["ai".to_owned(), "rust".to_owned()],
            now,
        });
        let weak_score = weak_score.unwrap();
        assert!(weak_score < strong_score);
        assert!(!weak_why.iter().any(|w| w.contains("Matches fit keywords")));
    }

    #[test]
    fn ai_context_is_minimized_bounded_and_omits_private_fields() {
        let now = Utc::now();
        let contact_id = Uuid::new_v4();
        let long_text = "x".repeat(2_000);
        let profile = Profile::from_value(&json!({
            "headline": long_text,
            "about": "y".repeat(3_000),
            "skills": (0..30).map(|i| format!("Skill {i}")).collect::<Vec<_>>(),
            "posts": (0..12).map(|i| json!({
                "text": format!("Post {i} {}", "z".repeat(400)),
                "url": format!("https://social.invalid/p/{i}"),
                "date": format!("2026-04-{:02}", i + 1)
            })).collect::<Vec<_>>(),
        }));
        let signals: Vec<SignalRow> = (0..25)
            .map(|i| {
                sample_signal(
                    i + 1,
                    contact_id,
                    "news",
                    &format!("Signal {i} {}", "m".repeat(400)),
                    i < 20,
                    now - Duration::days(25 - i),
                )
            })
            .collect();
        let ctx = build_contact_context(
            contact_id,
            "Avery Example",
            "Northwind Labs",
            &profile,
            &signals,
            &["rust".to_owned()],
            Some(75),
            &["Recent change signal within 7 days".to_owned()],
        );
        assert_eq!(ctx["scope"], "contact");
        assert!(ctx["contact"].get("email").is_none());
        assert!(ctx["contact"].get("notes").is_none());
        assert!(ctx["profile"]["headline"].as_str().unwrap().len() <= CTX_SHORT_CHARS);
        assert!(ctx["profile"]["about"].as_str().unwrap().len() <= CTX_ABOUT_CHARS);
        assert_eq!(
            ctx["profile"]["skills"].as_array().unwrap().len(),
            CTX_SKILLS
        );
        assert_eq!(
            ctx["profile"]["posts"].as_array().unwrap().len(),
            CTX_ACTIVITIES_PER_KIND
        );
        let ctx_signals = ctx["signals"].as_array().unwrap();
        assert_eq!(ctx_signals.len(), CTX_CONTACT_SIGNALS);
        // Non-baseline change signals are surfaced first.
        assert_eq!(ctx_signals[0]["baseline"], false);
        assert!(ctx_signals[0]["summary"].as_str().unwrap().len() <= CTX_SIGNAL_SUMMARY_CHARS);
    }

    #[test]
    fn argument_parsing_validates_limits_and_after_cursors() {
        assert_eq!(parse_limit(&json!({}), 25, 100).unwrap(), 25);
        assert_eq!(parse_limit(&json!({"limit": 0}), 25, 100).unwrap(), 1);
        assert_eq!(parse_limit(&json!({"limit": 999}), 25, 100).unwrap(), 100);
        assert!(parse_limit(&json!({"limit": "ten"}), 25, 100).is_err());

        assert!(parse_after(&json!({})).unwrap().is_none());
        assert!(matches!(
            parse_after(&json!({"after": 0})).unwrap(),
            Some(SignalAfter::Id(0))
        ));
        assert!(matches!(
            parse_after(&json!({"after": "2026-04-10T12:00:00Z"})).unwrap(),
            Some(SignalAfter::Since(_))
        ));
        assert!(parse_after(&json!({"after": -1})).is_err());
        assert!(parse_after(&json!({"after": "not-a-timestamp"})).is_err());
        assert!(parse_after(&json!({"after": true})).is_err());
    }

    async fn seed_workspace(db: &PgPool, name: &str) -> (Uuid, Actor, Actor) {
        let ws: Uuid = sqlx::query_scalar("INSERT INTO workspaces(name) VALUES ($1) RETURNING id")
            .bind(name)
            .fetch_one(db)
            .await
            .unwrap();
        let owner_hash = Sha256::digest(format!("owner-{ws}").as_bytes()).to_vec();
        let agent_hash = Sha256::digest(format!("agent-{ws}").as_bytes()).to_vec();
        let owner: Actor = sqlx::query_as(
            "INSERT INTO actors(
                 workspace_id, name, key_hash, human, enabled,
                 can_write, can_publish, send_mode, autonomy_mode
             )
             VALUES ($1, 'Fictional Owner', $2, true, true, true, true, 'deny', 'review')
             RETURNING id, workspace_id, name, human, can_write,
                       can_publish, send_mode, autonomy_mode",
        )
        .bind(ws)
        .bind(owner_hash)
        .fetch_one(db)
        .await
        .unwrap();
        let agent: Actor = sqlx::query_as(
            "INSERT INTO actors(
                 workspace_id, name, key_hash, human, enabled,
                 can_write, can_publish, send_mode, autonomy_mode
             )
             VALUES ($1, 'Fictional Agent', $2, false, true, true, false, 'review', 'review')
             RETURNING id, workspace_id, name, human, can_write,
                       can_publish, send_mode, autonomy_mode",
        )
        .bind(ws)
        .bind(agent_hash)
        .fetch_one(db)
        .await
        .unwrap();
        (ws, owner, agent)
    }

    async fn seed_contact(
        db: &PgPool,
        ws: Uuid,
        name: &str,
        email: &str,
        company: &str,
        notes: &str,
        suppressed: bool,
    ) -> Uuid {
        sqlx::query_scalar(
            "INSERT INTO contacts(workspace_id, name, email, company, notes, suppressed)
             VALUES ($1, $2, $3, $4, $5, $6)
             RETURNING id",
        )
        .bind(ws)
        .bind(name)
        .bind(email)
        .bind(company)
        .bind(notes)
        .bind(suppressed)
        .fetch_one(db)
        .await
        .unwrap()
    }

    #[sqlx::test]
    async fn save_read_and_context_enforce_dedup_baseline_filtering_and_privacy(db: PgPool) {
        let (ws_a, owner_a, agent_a) = seed_workspace(&db, "Signal Workspace A").await;
        let (ws_b, _owner_b, _agent_b) = seed_workspace(&db, "Signal Workspace B").await;

        let active = seed_contact(
            &db,
            ws_a,
            "Avery Example",
            "avery.secret@example.invalid",
            "Northwind Labs",
            "PRIVATE_NOTE_DO_NOT_LEAK_1",
            false,
        )
        .await;
        let suppressed = seed_contact(
            &db,
            ws_a,
            "Blair Suppressed",
            "blair.suppressed@example.invalid",
            "Northwind Labs",
            "PRIVATE_NOTE_DO_NOT_LEAK_2",
            true,
        )
        .await;
        let merged_dup = seed_contact(
            &db,
            ws_a,
            "Avery Duplicate",
            "avery.dup@example.invalid",
            "Northwind Labs",
            "PRIVATE_NOTE_DO_NOT_LEAK_3",
            false,
        )
        .await;
        let unenriched = seed_contact(
            &db,
            ws_a,
            "Dana Unenriched",
            "dana.empty@example.invalid",
            "Northwind Labs",
            "PRIVATE_NOTE_EMPTY",
            false,
        )
        .await;
        let other_ws_contact = seed_contact(
            &db,
            ws_b,
            "Casey Tenant B",
            "casey.b@example.invalid",
            "Solstice Systems",
            "TENANT_B_SECRET",
            false,
        )
        .await;

        sqlx::query(
            "INSERT INTO contact_aliases(
                 workspace_id, duplicate_contact_id, canonical_contact_id,
                 duplicate_email, duplicate_was_suppressed, merged_by
             )
             VALUES ($1, $2, $3, 'avery.dup@example.invalid', false, $4)",
        )
        .bind(ws_a)
        .bind(merged_dup)
        .bind(active)
        .bind(owner_a.id)
        .execute(&db)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO local_controls(
                 workspace_id, ai_enabled, enrichment_enabled,
                 ai_agents, enrichment_agents, monthly_limit, keywords
             )
             VALUES ($1, false, false, false, false, 0, $2)",
        )
        .bind(ws_a)
        .bind(vec!["rust".to_owned(), "devtools".to_owned()])
        .execute(&db)
        .await
        .unwrap();

        let watch_job_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO local_jobs(
                 id, workspace_id, actor_id, contact_id, contact_version,
                 action, objective, include_linkedin, status, answer, reason,
                 created_at, started_at, finished_at, remaining, repeat_days,
                 next_at, input_tokens, output_tokens
             )
             VALUES (
                 $1, $2, $3, $4, 1,
                 'watch', '', false, 'done', 'watched', '',
                 now() - interval '1 hour', now() - interval '59 minutes', now() - interval '58 minutes',
                 2, 7, now() + interval '7 days', 100, 40
             )",
        )
        .bind(watch_job_id)
        .bind(ws_a)
        .bind(owner_a.id)
        .bind(active)
        .execute(&db)
        .await
        .unwrap();

        // Seed Workspace B intelligence to prove tenant RLS isolation.
        let mut tx_b = db.begin().await.unwrap();
        crate::tenant_scope::enter(&mut tx_b, ws_b).await.unwrap();
        save(
            &mut tx_b,
            ws_b,
            other_ws_contact,
            &json!({
                "profile": { "headline": "Tenant B Leader", "role": "CTO" },
                "signals": [
                    { "kind": "funding", "summary": "Tenant B raised funding", "url": "" }
                ]
            }),
        )
        .await
        .unwrap();
        tx_b.commit().await.unwrap();

        // Run first (baseline) and second (change + merge + dedup) saves in Workspace A.
        let mut tx = db.begin().await.unwrap();
        crate::tenant_scope::enter(&mut tx, ws_a).await.unwrap();

        save(
            &mut tx,
            ws_a,
            active,
            &json!({
                "profile": {
                    "headline": "Engineering Director at Northwind Labs",
                    "role": "Engineering Director",
                    "company": "Northwind Labs",
                    "skills": ["Rust", "SQL"],
                    "posts": [
                        {
                            "text": "Launching our Rust devtools CLI",
                            "url": "https://social.invalid/p/1",
                            "date": "2026-03-01"
                        }
                    ]
                },
                "signals": [
                    {
                        "kind": "news",
                        "summary": "Northwind Labs opened a Toronto office",
                        "url": "https://news.invalid/toronto"
                    }
                ]
            }),
        )
        .await
        .unwrap();

        save(
            &mut tx,
            ws_a,
            active,
            &json!({
                "profile": {
                    "role": "VP Engineering",
                    "posts": [
                        {
                            "text": "Hiring Rust systems engineers",
                            "url": "https://social.invalid/p/2",
                            "date": "2026-04-15"
                        }
                    ]
                },
                "signals": [
                    {
                        "kind": "news",
                        "summary": "Northwind Labs opened a Toronto office",
                        "url": "https://news.invalid/toronto/"
                    },
                    {
                        "kind": "hiring",
                        "summary": "Northwind Labs is hiring Rust devtools engineers",
                        "url": "https://jobs.invalid/rust"
                    }
                ]
            }),
        )
        .await
        .unwrap();

        // Save data for suppressed and merged contacts to prove reads filter them out.
        for hidden in [suppressed, merged_dup] {
            save(
                &mut tx,
                ws_a,
                hidden,
                &json!({
                    "profile": { "headline": "Hidden Rust Lead" },
                    "signals": [
                        { "kind": "funding", "summary": "Hidden signal", "url": "" }
                    ]
                }),
            )
            .await
            .unwrap();
        }

        // 1. intelligence_get checks merged profile, baseline vs change, dedup, jobs, watching, score.
        let intel = read(
            &mut tx,
            &owner_a,
            "intelligence_get",
            &json!({ "contact_id": active }),
            true,
        )
        .await
        .unwrap();
        assert_eq!(
            intel["profile"]["headline"],
            "Engineering Director at Northwind Labs"
        );
        assert_eq!(intel["profile"]["role"], "VP Engineering");
        assert_eq!(intel["profile"]["company"], "Northwind Labs");
        assert_eq!(intel["watching"], true);
        assert!(intel["score"].as_u64().unwrap() > 50);
        assert!(!intel["why"].as_array().unwrap().is_empty());
        assert_eq!(intel["jobs"].as_array().unwrap().len(), 1);
        assert_eq!(intel["jobs"][0]["id"], watch_job_id.to_string());
        assert_eq!(intel["jobs"][0]["remaining"], 2);
        assert!(intel["jobs"][0]["next_at"].is_string());

        let sigs = intel["signals"].as_array().unwrap();
        assert_eq!(sigs.len(), 3);
        let baseline_count = sigs.iter().filter(|s| s["baseline"] == true).count();
        let change_count = sigs.iter().filter(|s| s["baseline"] == false).count();
        assert_eq!(baseline_count, 1);
        assert_eq!(change_count, 2);

        // Suppressed and merged contacts get null score in intelligence_get.
        let suppressed_intel = read(
            &mut tx,
            &owner_a,
            "intelligence_get",
            &json!({ "contact_id": suppressed }),
            true,
        )
        .await
        .unwrap();
        assert!(suppressed_intel["score"].is_null());

        // A contact with no provider data reads as empty and unscored.
        let unenriched_intel = read(
            &mut tx,
            &owner_a,
            "intelligence_get",
            &json!({ "contact_id": unenriched }),
            true,
        )
        .await
        .unwrap();
        assert_eq!(unenriched_intel["profile"], json!({}));
        assert!(unenriched_intel["score"].is_null());
        assert_eq!(unenriched_intel["watching"], false);

        // 2. prospect_list excludes suppressed, merged, unenriched, and other-tenant contacts.
        let prospects = read(&mut tx, &owner_a, "prospect_list", &json!({}), true)
            .await
            .unwrap();
        let prospect_items = prospects["items"].as_array().unwrap();
        assert_eq!(prospect_items.len(), 1);
        assert_eq!(prospect_items[0]["contact_id"], active.to_string());

        // 3. signal_feed and signal_list exclude suppressed, merged, and support after cursor.
        let feed = read(&mut tx, &owner_a, "signal_feed", &json!({}), true)
            .await
            .unwrap();
        let feed_items = feed["items"].as_array().unwrap();
        assert_eq!(feed_items.len(), 3);
        assert!(
            feed_items
                .iter()
                .all(|s| s["contact_id"] == active.to_string())
        );

        let first_page = read(
            &mut tx,
            &owner_a,
            "signal_list",
            &json!({ "after": 0, "limit": 2 }),
            true,
        )
        .await
        .unwrap();
        let first_items = first_page["items"].as_array().unwrap();
        assert_eq!(first_items.len(), 2);
        let cursor_id = first_items[1]["id"].as_i64().unwrap();
        let next_page = read(
            &mut tx,
            &owner_a,
            "signal_list",
            &json!({ "after": cursor_id, "limit": 10 }),
            true,
        )
        .await
        .unwrap();
        assert_eq!(next_page["items"].as_array().unwrap().len(), 1);

        // 4. linkedin_activity returns merged past posts newest first and rejects invalid kinds.
        let posts = read(
            &mut tx,
            &owner_a,
            "linkedin_activity",
            &json!({ "contact_id": active, "kind": "posts", "limit": 10 }),
            true,
        )
        .await
        .unwrap();
        let post_items = posts["items"].as_array().unwrap();
        assert_eq!(post_items.len(), 2);
        assert_eq!(post_items[0]["text"], "Hiring Rust systems engineers");
        assert_eq!(post_items[1]["text"], "Launching our Rust devtools CLI");
        assert!(
            read(
                &mut tx,
                &owner_a,
                "linkedin_activity",
                &json!({ "contact_id": active, "kind": "likes" }),
                true,
            )
            .await
            .is_err()
        );

        // 5. fit_get respects owner vs non-owner and agent authority.
        let fit_owner = read(&mut tx, &owner_a, "fit_get", &json!({}), true)
            .await
            .unwrap();
        assert_eq!(fit_owner["can_manage"], true);
        assert_eq!(fit_owner["keywords"], json!(["rust", "devtools"]));
        let fit_member = read(&mut tx, &owner_a, "fit_get", &json!({}), false)
            .await
            .unwrap();
        assert_eq!(fit_member["can_manage"], false);
        let fit_agent = read(&mut tx, &agent_a, "fit_get", &json!({}), true)
            .await
            .unwrap();
        assert_eq!(fit_agent["can_manage"], false);

        // 6. AI context never leaks emails/private notes and filters suppressed/merged contacts.
        let person_ctx = context(&mut tx, ws_a, Some(active)).await.unwrap();
        let person_str = serde_json::to_string(&person_ctx).unwrap();
        assert!(!person_str.contains("avery.secret@example.invalid"));
        assert!(!person_str.contains("PRIVATE_NOTE_DO_NOT_LEAK"));
        assert!(!person_str.contains("TENANT_B_SECRET"));
        assert!(context(&mut tx, ws_a, Some(suppressed)).await.is_err());
        assert!(context(&mut tx, ws_a, Some(merged_dup)).await.is_err());

        let ws_ctx = context(&mut tx, ws_a, None).await.unwrap();
        let ws_str = serde_json::to_string(&ws_ctx).unwrap();
        assert!(!ws_str.contains("avery.secret@example.invalid"));
        assert!(!ws_str.contains("PRIVATE_NOTE_DO_NOT_LEAK"));
        assert!(!ws_str.contains("Hidden signal"));
        assert!(!ws_str.contains("Tenant B"));
        assert_eq!(ws_ctx["top_prospects"].as_array().unwrap().len(), 1);
        assert_eq!(ws_ctx["recent_highlights"].as_array().unwrap().len(), 3);
        assert_eq!(ws_ctx["fit"]["keywords"], json!(["rust", "devtools"]));

        tx.commit().await.unwrap();
    }
}
