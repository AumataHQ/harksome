//! Read-only MCP analytics, structured filtering, CRM reporting, and deterministic
//! natural-language reporting over workspace-scoped Comet CRM data (including imported
//! Twenty history details).
//!
//! Every query runs inside a `REPEATABLE READ READ ONLY` transaction under PostgreSQL
//! tenant RLS (`crate::tenant_scope::enter`) with explicit `workspace_id` filters and
//! parameterized binds. Arbitrary SQL is never constructed or executed.

use anyhow::{Result, anyhow, bail, ensure};
use chrono::{DateTime, Datelike, Duration as ChronoDuration, NaiveDate, Utc};
use rmcp::model::Tool;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgConnection, PgPool};
use std::sync::LazyLock;
use std::time::Duration;
use tokio::sync::Semaphore;
use uuid::Uuid;

const MAX_LIMIT: i64 = 100;
const DEFAULT_LIMIT: i64 = 25;
const MAX_OFFSET: i64 = 10_000;
const MAX_PREDICATE_DEPTH: usize = 4;
const MAX_PREDICATE_NODES: usize = 64;
const MAX_QUESTION_LEN: usize = 500;
const MAX_LOOKBACK_DAYS: i64 = 3650;
const MAX_CONCURRENT_INSIGHTS: usize = 4;
const INSIGHTS_QUEUE_WAIT: Duration = Duration::from_secs(15);

static INSIGHTS_SEMAPHORE: LazyLock<Semaphore> =
    LazyLock::new(|| Semaphore::new(MAX_CONCURRENT_INSIGHTS));

const UUID_REGEX: &str =
    r"^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$";
const ISO_TS_REGEX: &str = r"^[0-9]{4}-(0[1-9]|1[0-2])-(0[1-9]|[12][0-9]|3[01])[T ]([01][0-9]|2[0-3]):[0-5][0-9]:[0-5][0-9]([.][0-9]{1,9})?(Z|z|[+-]([01][0-9]|2[0-3]):?[0-5][0-9])$";

const RECORD_KINDS: [&str; 5] = ["company", "deal", "task", "ticket", "meeting"];
const CHANNELS: [&str; 4] = ["email", "linkedin", "whatsapp", "sms"];
const CAMPAIGN_STATUSES: [&str; 5] = ["draft", "active", "paused", "completed", "cancelled"];
const PLAN_STATUSES: [&str; 5] = ["active", "paused", "stopped", "completed", "cancelled"];
const PLAN_APPROVALS: [&str; 4] = ["pending", "approved", "rejected", "invalidated"];
const ACTIVITY_KINDS: [&str; 8] = [
    "any",
    "outbound",
    "reply",
    "event",
    "memory",
    "broadcast",
    "linkedin",
    "twenty",
];
const DATE_PRESETS: [&str; 11] = [
    "today",
    "yesterday",
    "last_7_days",
    "last_14_days",
    "last_30_days",
    "last_90_days",
    "this_month",
    "last_month",
    "this_quarter",
    "this_year",
    "all_time",
];
const FILTER_OPS: [&str; 16] = [
    "eq",
    "neq",
    "contains",
    "not_contains",
    "starts_with",
    "ends_with",
    "in",
    "not_in",
    "gt",
    "gte",
    "lt",
    "lte",
    "is_null",
    "not_null",
    "exists",
    "not_exists",
];
const CONTACT_FIELDS: [&str; 29] = [
    "name",
    "email",
    "company",
    "notes",
    "email_domain",
    "missing_email",
    "suppressed",
    "has_ses_suppression",
    "has_opt_out_guard",
    "has_bounce_guard",
    "has_reply_guard",
    "company_domain",
    "has_linked_company",
    "linked_record_kind",
    "linked_record_stage",
    "channel",
    "subscribed_topic",
    "unsubscribed_topic",
    "audience_id",
    "campaign_id",
    "plan_status",
    "plan_approval",
    "has_replied",
    "has_outbound",
    "has_twenty_history",
    "activity_in_window",
    "last_activity_at",
    "updated_at",
    "history_count",
];
const CONTACT_NUMERIC_EXTRA: [&str; 3] = ["outbound_count", "reply_count", "twenty_history_count"];
const RECORD_FIELDS: [&str; 19] = [
    "kind",
    "title",
    "stage",
    "notes",
    "parent_id",
    "has_parent",
    "contact_id",
    "contact_count",
    "company_domain",
    "has_company_domain",
    "amount",
    "property",
    "has_property",
    "has_suppressed_contact",
    "has_missing_email_contact",
    "has_twenty_details",
    "twenty_history_count",
    "activity_in_window",
    "updated_at",
];
const RECORD_DATE_EXTRA: [&str; 2] = ["created_at", "last_activity_at"];
const QUERY_DATASETS: [&str; 10] = [
    "contacts",
    "records",
    "deals",
    "deliveries",
    "replies",
    "campaigns",
    "plans",
    "broadcasts",
    "events",
    "funnel",
];
const QUERY_GROUP_DIMS: [&str; 19] = [
    "status",
    "stage",
    "kind",
    "channel",
    "source",
    "provider",
    "company",
    "company_domain",
    "email_domain",
    "suppressed",
    "missing_email",
    "campaign",
    "sender",
    "topic",
    "approval",
    "event_kind",
    "day",
    "week",
    "month",
];
const QUERY_MEASURE_OPS: [&str; 7] = [
    "count",
    "count_distinct",
    "sum",
    "avg",
    "min",
    "max",
    "rate",
];
const QUERY_MEASURE_FIELDS: [&str; 19] = [
    "records",
    "contacts",
    "value",
    "amount",
    "delivered",
    "failed",
    "replies",
    "opt_outs",
    "bounces",
    "opened",
    "clicked",
    "history",
    "twenty_history",
    "plans",
    "touches",
    "reply_rate",
    "delivery_rate",
    "open_rate",
    "click_rate",
];
const QUERY_FILTER_FIELDS: [&str; 18] = [
    "kind",
    "stage",
    "status",
    "channel",
    "source",
    "provider",
    "company",
    "company_domain",
    "email_domain",
    "suppressed",
    "missing_email",
    "campaign_id",
    "sender_id",
    "topic",
    "approval",
    "event_kind",
    "has_twenty_history",
    "amount",
];

// ============================================================================
// Public MCP Interface
// ============================================================================

/// Read-only MCP tools for structured filtering, CRM reporting, and deterministic
/// natural-language analytics. All schemas enforce `additionalProperties: false` at
/// every object level and inline nested properties so router validators work cleanly.
pub fn tools() -> Vec<Tool> {
    let uuid = json!({"type": "string", "format": "uuid"});
    let limit =
        json!({"type": "integer", "minimum": 1, "maximum": MAX_LIMIT, "default": DEFAULT_LIMIT});
    let offset = json!({"type": "integer", "minimum": 0, "maximum": MAX_OFFSET, "default": 0});
    let sort_dir = json!({"type": "string", "enum": ["asc", "desc"]});
    let date_range = date_range_schema();
    let activity_window = activity_window_schema(true);

    let mut contact_fields: Vec<&str> = CONTACT_FIELDS.to_vec();
    contact_fields.extend_from_slice(&CONTACT_NUMERIC_EXTRA);
    let contact_where = predicate_tree_schema(&contact_fields, false);

    let mut record_fields: Vec<&str> = RECORD_FIELDS.to_vec();
    record_fields.extend_from_slice(&RECORD_DATE_EXTRA);
    let record_where = predicate_tree_schema(&record_fields, true);

    let query_measure = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["op"],
        "properties": {
            "op": {"type": "string", "enum": QUERY_MEASURE_OPS},
            "field": {"type": "string", "enum": QUERY_MEASURE_FIELDS},
            "alias": {"type": "string", "minLength": 1, "maxLength": 48}
        }
    });
    let query_filter = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["field", "op"],
        "properties": {
            "field": {"type": "string", "enum": QUERY_FILTER_FIELDS},
            "op": {"type": "string", "enum": ["eq", "neq", "contains", "in", "gt", "gte", "lt", "lte"]},
            "value": {"type": ["string", "number", "boolean", "null"]},
            "values": {
                "type": "array",
                "maxItems": 50,
                "items": {"type": ["string", "number", "boolean"]}
            }
        }
    });

    [
        (
            "contact_filter",
            "Read-only advanced contact filter supporting compound and/or/not predicates, missing email detection, activity windows, suppression/guard states, channel reachability, linked company domains, and per-contact history counts including imported Twenty details.",
            json!({
                "where": contact_where,
                "query": {"type": "string", "maxLength": 200},
                "missing_email": {"type": "boolean"},
                "suppressed": {"type": "boolean"},
                "company_domain": {"type": "string", "maxLength": 253},
                "activity_window": activity_window,
                "include_simulated": {"type": "boolean", "default": false},
                "include_history_counts": {"type": "boolean", "default": true},
                "include_total": {"type": "boolean", "default": true},
                "sort_by": {
                    "type": "string",
                    "enum": ["updated_at", "name", "email", "company", "last_activity_at", "history_count", "id"],
                    "default": "updated_at"
                },
                "sort_dir": sort_dir,
                "offset": offset,
                "limit": limit
            }),
            Vec::<&str>::new(),
        ),
        (
            "record_filter",
            "Read-only advanced CRM record filter for companies, deals, tasks, tickets, and meetings supporting compound and/or/not predicates, JSON properties, deal values, linked company domains, linked contact suppression/missing email, activity windows, and imported Twenty history counts.",
            json!({
                "where": record_where,
                "kind": {"type": "string", "enum": RECORD_KINDS},
                "stage": {"type": "string", "maxLength": 120},
                "query": {"type": "string", "maxLength": 200},
                "company_domain": {"type": "string", "maxLength": 253},
                "parent_id": uuid,
                "contact_id": uuid,
                "activity_window": activity_window,
                "include_simulated": {"type": "boolean", "default": false},
                "include_total": {"type": "boolean", "default": true},
                "sort_by": {
                    "type": "string",
                    "enum": ["updated_at", "created_at", "title", "stage", "kind", "amount", "contact_count", "id"],
                    "default": "updated_at"
                },
                "sort_dir": sort_dir,
                "offset": offset,
                "limit": limit
            }),
            vec![],
        ),
        (
            "report_funnel",
            "Read-only conversion funnel report from contacts through reachability, audience enrollment, outreach planning, approval, delivery, reply, meeting, and deal stages, including imported Twenty history counts.",
            json!({
                "date_range": date_range,
                "campaign_id": uuid,
                "audience_id": uuid,
                "channel": {"type": "string", "enum": CHANNELS},
                "company_domain": {"type": "string", "maxLength": 253},
                "include_simulated": {"type": "boolean", "default": false},
                "include_twenty_history": {"type": "boolean", "default": true}
            }),
            vec![],
        ),
        (
            "report_delivery",
            "Read-only delivery report across outreach campaigns, one-off messages, simulated editions, real Resend newsletter broadcasts, LinkedIn invitations, active touch holds, and imported Twenty outbound history.",
            json!({
                "date_range": date_range,
                "channel": {"type": "string", "enum": CHANNELS},
                "source": {
                    "type": "string",
                    "enum": ["campaign", "edition", "one_off", "broadcast", "linkedin_invitation", "twenty"]
                },
                "provider": {"type": "string", "enum": ["simulation", "unipile", "resend", "twenty"]},
                "campaign_id": uuid,
                "sender_id": uuid,
                "group_by": {
                    "type": "string",
                    "enum": ["status", "channel", "provider", "source", "campaign", "sender", "day", "week", "month"],
                    "default": "status"
                },
                "include_simulated": {"type": "boolean", "default": false},
                "include_twenty_history": {"type": "boolean", "default": true},
                "limit": limit
            }),
            vec![],
        ),
        (
            "report_replies",
            "Read-only inbound reply, opt-out, bounce, and response-rate report across channels, sources (including imported Twenty replies without double-counting), campaigns, senders, and time buckets.",
            json!({
                "date_range": date_range,
                "channel": {"type": "string", "enum": CHANNELS},
                "source": {"type": "string", "maxLength": 80},
                "campaign_id": uuid,
                "sender_id": uuid,
                "group_by": {
                    "type": "string",
                    "enum": ["channel", "source", "campaign", "sender", "day", "week", "month"],
                    "default": "channel"
                },
                "include_opt_outs": {"type": "boolean", "default": true},
                "include_simulated": {"type": "boolean", "default": false},
                "include_twenty_history": {"type": "boolean", "default": true},
                "limit": limit
            }),
            vec![],
        ),
        (
            "report_campaigns",
            "Read-only campaign performance rollup combining audience size, plan status/approval counts, touch deliveries and holds, replies, opt-outs, bounces, linked meetings/deals, grant usage, and imported Twenty history counts.",
            json!({
                "campaign_id": uuid,
                "status": {"type": "string", "enum": CAMPAIGN_STATUSES},
                "date_range": date_range,
                "sort_by": {
                    "type": "string",
                    "enum": ["updated_at", "name", "delivered", "replies", "reply_rate", "plans", "audience_size"],
                    "default": "updated_at"
                },
                "sort_dir": sort_dir,
                "include_simulated": {"type": "boolean", "default": false},
                "include_twenty_history": {"type": "boolean", "default": true},
                "limit": limit
            }),
            vec![],
        ),
        (
            "report_pipeline",
            "Read-only pipeline and CRM record analytics with stage/company/domain/time groupings, safe deal valuation (including Twenty amountMicros), stale-record counts, linked contacts, and imported Twenty history counts.",
            json!({
                "kind": {"type": "string", "enum": RECORD_KINDS, "default": "deal"},
                "stage": {"type": "string", "maxLength": 120},
                "company_domain": {"type": "string", "maxLength": 253},
                "date_range": date_range,
                "date_field": {"type": "string", "enum": ["created_at", "updated_at"], "default": "updated_at"},
                "stale_days": {"type": "integer", "minimum": 1, "maximum": MAX_LOOKBACK_DAYS, "default": 14},
                "group_by": {
                    "type": "string",
                    "enum": ["stage", "kind", "company", "company_domain", "month", "week"],
                    "default": "stage"
                },
                "include_simulated": {"type": "boolean", "default": false},
                "include_twenty_history": {"type": "boolean", "default": true},
                "limit": limit
            }),
            vec![],
        ),
        (
            "report_query",
            "Read-only deterministic natural-language and typed structured CRM reporting. Parses common English questions into an auditable typed plan (dataset, measures, group_by, date_range, filters, sort, limit) or runs explicit typed specs. Never accepts or executes arbitrary SQL.",
            json!({
                "question": {"type": "string", "minLength": 1, "maxLength": MAX_QUESTION_LEN},
                "dataset": {"type": "string", "enum": QUERY_DATASETS},
                "measures": {"type": "array", "maxItems": 10, "items": query_measure},
                "group_by": {
                    "type": "array",
                    "maxItems": 3,
                    "items": {"type": "string", "enum": QUERY_GROUP_DIMS}
                },
                "date_range": date_range,
                "filters": {"type": "array", "maxItems": 10, "items": query_filter},
                "sort_by": {"type": "string", "minLength": 1, "maxLength": 64},
                "sort_dir": sort_dir,
                "limit": limit,
                "include_simulated": {"type": "boolean", "default": false},
                "include_twenty_history": {"type": "boolean", "default": true}
            }),
            vec![],
        ),
    ]
    .into_iter()
    .map(|(name, description, properties, required)| {
        let schema = json!({
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false
        });
        Tool::new(name, description, schema.as_object().unwrap().clone())
    })
    .collect()
}

/// Execute one read-only analytics or filtering MCP tool under workspace RLS scope.
pub async fn run(db: &PgPool, a: &crate::Actor, name: &str, v: Value) -> Result<Value> {
    ensure!(v.is_object(), "Arguments must be an object");
    let now = Utc::now();
    match name {
        "contact_filter" => {
            let input: ContactFilterInput = parse_input(v)?;
            let _permit = acquire_insights_permit().await?;
            let mut tx = open_read_tx(db, a).await?;
            let out = run_contact_filter(&mut tx, a.workspace_id, &input, now).await?;
            tx.commit().await?;
            Ok(out)
        }
        "record_filter" => {
            let input: RecordFilterInput = parse_input(v)?;
            let _permit = acquire_insights_permit().await?;
            let mut tx = open_read_tx(db, a).await?;
            let out = run_record_filter(&mut tx, a.workspace_id, &input, now).await?;
            tx.commit().await?;
            Ok(out)
        }
        "report_funnel" => {
            let input: FunnelReportInput = parse_input(v)?;
            let _permit = acquire_insights_permit().await?;
            let mut tx = open_read_tx(db, a).await?;
            let out = run_funnel_report(&mut tx, a.workspace_id, &input, now).await?;
            tx.commit().await?;
            Ok(out)
        }
        "report_delivery" => {
            let input: DeliveryReportInput = parse_input(v)?;
            let _permit = acquire_insights_permit().await?;
            let mut tx = open_read_tx(db, a).await?;
            let out = run_delivery_report(&mut tx, a.workspace_id, &input, now).await?;
            tx.commit().await?;
            Ok(out)
        }
        "report_replies" => {
            let input: ReplyReportInput = parse_input(v)?;
            let _permit = acquire_insights_permit().await?;
            let mut tx = open_read_tx(db, a).await?;
            let out = run_reply_report(&mut tx, a.workspace_id, &input, now).await?;
            tx.commit().await?;
            Ok(out)
        }
        "report_campaigns" => {
            let input: CampaignReportInput = parse_input(v)?;
            let _permit = acquire_insights_permit().await?;
            let mut tx = open_read_tx(db, a).await?;
            let out = run_campaign_report(&mut tx, a.workspace_id, &input, now).await?;
            tx.commit().await?;
            Ok(out)
        }
        "report_pipeline" => {
            let input: PipelineReportInput = parse_input(v)?;
            let _permit = acquire_insights_permit().await?;
            let mut tx = open_read_tx(db, a).await?;
            let out = run_pipeline_report(&mut tx, a.workspace_id, &input, now).await?;
            tx.commit().await?;
            Ok(out)
        }
        "report_query" => {
            let input: ReportQueryInput = parse_input(v)?;
            let plan = resolve_query_plan(&input, now)?;
            let _permit = acquire_insights_permit().await?;
            let mut tx = open_read_tx(db, a).await?;
            let out = run_query_plan(&mut tx, a.workspace_id, &plan, now).await?;
            tx.commit().await?;
            Ok(out)
        }
        _ => bail!("Unknown insights tool: {name}"),
    }
}

// ============================================================================
// Schema Builders (Inline, Strict additionalProperties: false)
// ============================================================================

fn date_range_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "from": {"type": "string", "description": "RFC 3339 timestamp or YYYY-MM-DD start date (UTC, inclusive)."},
            "to": {"type": "string", "description": "RFC 3339 timestamp or YYYY-MM-DD end date (UTC, inclusive)."},
            "last_days": {"type": "integer", "minimum": 1, "maximum": MAX_LOOKBACK_DAYS},
            "preset": {"type": "string", "enum": DATE_PRESETS}
        }
    })
}

fn activity_window_schema(include_has_activity: bool) -> Value {
    let mut props = json!({
        "from": {"type": "string", "description": "RFC 3339 timestamp or YYYY-MM-DD start date (UTC)."},
        "to": {"type": "string", "description": "RFC 3339 timestamp or YYYY-MM-DD end date (UTC)."},
        "last_days": {"type": "integer", "minimum": 1, "maximum": MAX_LOOKBACK_DAYS},
        "kinds": {
            "type": "array",
            "maxItems": 8,
            "items": {"type": "string", "enum": ACTIVITY_KINDS}
        }
    });
    if include_has_activity {
        props["has_activity"] = json!({"type": "boolean", "default": true});
    }
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": props
    })
}

fn leaf_predicate_props(
    fields: &[&str],
    allow_property_key: bool,
) -> serde_json::Map<String, Value> {
    let mut map = serde_json::Map::new();
    map.insert(
        "field".to_owned(),
        json!({"type": "string", "enum": fields}),
    );
    map.insert(
        "op".to_owned(),
        json!({"type": "string", "enum": FILTER_OPS}),
    );
    map.insert(
        "value".to_owned(),
        json!({"type": ["string", "number", "boolean", "null"]}),
    );
    map.insert(
        "values".to_owned(),
        json!({
            "type": "array",
            "maxItems": 100,
            "items": {"type": ["string", "number", "boolean"]}
        }),
    );
    map.insert("window".to_owned(), activity_window_schema(false));
    if allow_property_key {
        map.insert(
            "property_key".to_owned(),
            json!({"type": "string", "minLength": 1, "maxLength": 64}),
        );
    }
    map
}

/// Build a bounded recursive predicate schema with inline `properties` and
/// `additionalProperties: false` at every level (compatible with mcp.rs argument validation).
fn predicate_tree_schema(fields: &[&str], allow_property_key: bool) -> Value {
    let leaf_props = leaf_predicate_props(fields, allow_property_key);
    let leaf = json!({
        "type": "object",
        "additionalProperties": false,
        "properties": leaf_props
    });
    let mut not_or_leaf_props = leaf_props.clone();
    not_or_leaf_props.insert("not".to_owned(), leaf.clone());
    let not_or_leaf = json!({
        "type": "object",
        "additionalProperties": false,
        "properties": not_or_leaf_props
    });
    let mut clause_props = leaf_props.clone();
    clause_props.insert(
        "and".to_owned(),
        json!({"type": "array", "minItems": 1, "maxItems": 20, "items": not_or_leaf}),
    );
    clause_props.insert(
        "or".to_owned(),
        json!({"type": "array", "minItems": 1, "maxItems": 20, "items": not_or_leaf}),
    );
    clause_props.insert("not".to_owned(), not_or_leaf);
    let clause = json!({
        "type": "object",
        "additionalProperties": false,
        "properties": clause_props
    });
    let mut root_props = leaf_props;
    root_props.insert(
        "and".to_owned(),
        json!({"type": "array", "minItems": 1, "maxItems": 20, "items": clause}),
    );
    root_props.insert(
        "or".to_owned(),
        json!({"type": "array", "minItems": 1, "maxItems": 20, "items": clause}),
    );
    root_props.insert("not".to_owned(), clause);
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": root_props
    })
}

// ============================================================================
// Transaction, SQL Parameter Builder, and Shared Helpers
// ============================================================================

async fn acquire_insights_permit() -> Result<tokio::sync::SemaphorePermit<'static>> {
    tokio::time::timeout(INSIGHTS_QUEUE_WAIT, INSIGHTS_SEMAPHORE.acquire())
        .await
        .map_err(|_| anyhow!("Too many concurrent analytics queries; retry shortly"))?
        .map_err(|_| anyhow!("Analytics concurrency limiter closed"))
}

async fn open_read_tx(
    db: &PgPool,
    a: &crate::Actor,
) -> Result<sqlx::Transaction<'static, sqlx::Postgres>> {
    let mut tx = db.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    sqlx::raw_sql("SET LOCAL jit = off; SET LOCAL statement_timeout = '12s'")
        .execute(&mut *tx)
        .await?;
    crate::tenant_scope::enter(&mut tx, a.workspace_id).await?;
    let enabled: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM actors WHERE workspace_id = $1 AND id = $2 AND enabled)",
    )
    .bind(a.workspace_id)
    .bind(a.id)
    .fetch_one(&mut *tx)
    .await?;
    ensure!(enabled, "Enabled actor required");
    Ok(tx)
}

fn parse_input<T: for<'de> Deserialize<'de>>(v: Value) -> Result<T> {
    serde_json::from_value(v).map_err(|e| anyhow!("Invalid arguments: {e}"))
}

enum SqlBind {
    Uuid(Uuid),
    UuidList(Vec<Uuid>),
    Text(String),
    TextList(Vec<String>),
    Bool(bool),
    Int(i64),
    Float(f64),
    Timestamp(DateTime<Utc>),
}

struct SqlBuilder {
    sql: String,
    binds: Vec<SqlBind>,
}

impl SqlBuilder {
    fn new(workspace_id: Uuid) -> Self {
        Self {
            sql: String::new(),
            binds: vec![SqlBind::Uuid(workspace_id)],
        }
    }

    fn push(&mut self, fragment: &str) {
        self.sql.push_str(fragment);
    }

    fn bind(&mut self, param: SqlBind) -> String {
        self.binds.push(param);
        format!("${}", self.binds.len())
    }

    async fn fetch_one_json(self, t: &mut PgConnection) -> Result<Value> {
        let mut q = sqlx::query_scalar::<sqlx::Postgres, Value>(AssertSqlSafe(self.sql));
        for b in self.binds {
            q = match b {
                SqlBind::Uuid(v) => q.bind(v),
                SqlBind::UuidList(v) => q.bind(v),
                SqlBind::Text(v) => q.bind(v),
                SqlBind::TextList(v) => q.bind(v),
                SqlBind::Bool(v) => q.bind(v),
                SqlBind::Int(v) => q.bind(v),
                SqlBind::Float(v) => q.bind(v),
                SqlBind::Timestamp(v) => q.bind(v),
            };
        }
        Ok(q.fetch_one(t).await?)
    }
}

fn normalize_domain(raw: &str) -> Result<String> {
    let mut s = raw.trim().to_ascii_lowercase();
    ensure!(
        !s.is_empty() && s.len() <= 253 && !s.contains('\0'),
        "Invalid domain"
    );
    if let Some(rest) = s.strip_prefix("https://") {
        s = rest.to_owned();
    } else if let Some(rest) = s.strip_prefix("http://") {
        s = rest.to_owned();
    }
    if let Some((host, _)) = s.split_once('/') {
        s = host.to_owned();
    }
    if let Some((host, _)) = s.split_once('?') {
        s = host.to_owned();
    }
    if let Some((host, _)) = s.split_once(':') {
        s = host.to_owned();
    }
    if let Some(stripped) = s.strip_prefix("www.") {
        s = stripped.to_owned();
    }
    let cleaned = s.trim_end_matches('.').to_owned();
    ensure!(
        !cleaned.is_empty()
            && cleaned.contains('.')
            && cleaned
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')),
        "Invalid domain: {raw}"
    );
    Ok(cleaned)
}

fn validate_property_key(raw: &str) -> Result<Vec<String>> {
    let trimmed = raw.trim();
    ensure!(
        !trimmed.is_empty()
            && trimmed.len() <= 64
            && trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')),
        "Invalid property_key"
    );
    let parts: Vec<String> = trimmed.split('.').map(str::to_owned).collect();
    ensure!(
        !parts.is_empty() && parts.len() <= 6 && parts.iter().all(|p| !p.is_empty()),
        "Invalid property_key"
    );
    Ok(parts)
}

fn round4(val: f64) -> f64 {
    (val * 10_000.0).round() / 10_000.0
}

fn rate(num: i64, denom: i64) -> Value {
    if denom > 0 {
        json!(round4(num as f64 / denom as f64))
    } else {
        Value::Null
    }
}

fn parse_timestamp(raw: &str, end_of_day: bool) -> Result<DateTime<Utc>> {
    let trimmed = raw.trim();
    ensure!(
        !trimmed.is_empty() && trimmed.len() <= 64 && !trimmed.contains('\0'),
        "Invalid timestamp"
    );
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Ok(dt.with_timezone(&Utc));
    }
    if let Ok(date) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        let ndt = if end_of_day {
            date.and_hms_opt(23, 59, 59)
        } else {
            date.and_hms_opt(0, 0, 0)
        }
        .ok_or_else(|| anyhow!("Invalid date: {trimmed}"))?;
        return Ok(ndt.and_utc());
    }
    bail!("Invalid timestamp (expected RFC 3339 or YYYY-MM-DD): {trimmed}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum DatePreset {
    Today,
    Yesterday,
    #[serde(rename = "last_7_days", alias = "last7_days")]
    Last7Days,
    #[serde(rename = "last_14_days", alias = "last14_days")]
    Last14Days,
    #[serde(rename = "last_30_days", alias = "last30_days")]
    Last30Days,
    #[serde(rename = "last_90_days", alias = "last90_days")]
    Last90Days,
    ThisMonth,
    LastMonth,
    ThisQuarter,
    ThisYear,
    AllTime,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DateRangeInput {
    from: Option<String>,
    to: Option<String>,
    last_days: Option<i64>,
    preset: Option<DatePreset>,
}

#[derive(Debug, Clone, Default, Serialize)]
struct ResolvedDateRange {
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
}

fn resolve_date_range(
    input: Option<&DateRangeInput>,
    now: DateTime<Utc>,
) -> Result<ResolvedDateRange> {
    let Some(r) = input else {
        return Ok(ResolvedDateRange::default());
    };
    if let Some(preset) = r.preset {
        ensure!(
            r.from.is_none() && r.to.is_none() && r.last_days.is_none(),
            "Do not combine date_range.preset with from, to, or last_days"
        );
        let today = now.date_naive();
        let start_of_day = |d: NaiveDate| d.and_hms_opt(0, 0, 0).unwrap().and_utc();
        let end_of_day = |d: NaiveDate| d.and_hms_opt(23, 59, 59).unwrap().and_utc();
        return Ok(match preset {
            DatePreset::Today => ResolvedDateRange {
                from: Some(start_of_day(today)),
                to: Some(now),
            },
            DatePreset::Yesterday => {
                let y = today - ChronoDuration::seconds(86_400);
                ResolvedDateRange {
                    from: Some(start_of_day(y)),
                    to: Some(end_of_day(y)),
                }
            }
            DatePreset::Last7Days => ResolvedDateRange {
                from: Some(now - ChronoDuration::seconds(7 * 86_400)),
                to: Some(now),
            },
            DatePreset::Last14Days => ResolvedDateRange {
                from: Some(now - ChronoDuration::seconds(14 * 86_400)),
                to: Some(now),
            },
            DatePreset::Last30Days => ResolvedDateRange {
                from: Some(now - ChronoDuration::seconds(30 * 86_400)),
                to: Some(now),
            },
            DatePreset::Last90Days => ResolvedDateRange {
                from: Some(now - ChronoDuration::seconds(90 * 86_400)),
                to: Some(now),
            },
            DatePreset::ThisMonth => {
                let first = NaiveDate::from_ymd_opt(today.year(), today.month(), 1).unwrap();
                ResolvedDateRange {
                    from: Some(start_of_day(first)),
                    to: Some(now),
                }
            }
            DatePreset::LastMonth => {
                let (y, m) = if today.month() == 1 {
                    (today.year() - 1, 12)
                } else {
                    (today.year(), today.month() - 1)
                };
                let first_prev = NaiveDate::from_ymd_opt(y, m, 1).unwrap();
                let first_curr = NaiveDate::from_ymd_opt(today.year(), today.month(), 1).unwrap();
                ResolvedDateRange {
                    from: Some(start_of_day(first_prev)),
                    to: Some(start_of_day(first_curr) - ChronoDuration::seconds(1)),
                }
            }
            DatePreset::ThisQuarter => {
                let q_month = ((today.month() - 1) / 3) * 3 + 1;
                let first = NaiveDate::from_ymd_opt(today.year(), q_month, 1).unwrap();
                ResolvedDateRange {
                    from: Some(start_of_day(first)),
                    to: Some(now),
                }
            }
            DatePreset::ThisYear => {
                let first = NaiveDate::from_ymd_opt(today.year(), 1, 1).unwrap();
                ResolvedDateRange {
                    from: Some(start_of_day(first)),
                    to: Some(now),
                }
            }
            DatePreset::AllTime => ResolvedDateRange::default(),
        });
    }
    if let Some(days) = r.last_days {
        ensure!(
            r.from.is_none() && r.to.is_none(),
            "Do not combine date_range.last_days with from or to"
        );
        ensure!(
            (1..=MAX_LOOKBACK_DAYS).contains(&days),
            "last_days must be between 1 and {MAX_LOOKBACK_DAYS}"
        );
        return Ok(ResolvedDateRange {
            from: Some(now - ChronoDuration::seconds(days * 86_400)),
            to: Some(now),
        });
    }
    let from = r
        .from
        .as_deref()
        .map(|s| parse_timestamp(s, false))
        .transpose()?;
    let to =
        r.to.as_deref()
            .map(|s| parse_timestamp(s, true))
            .transpose()?;
    if let (Some(f), Some(t)) = (from, to) {
        ensure!(f <= t, "date_range.from must be <= date_range.to");
    }
    Ok(ResolvedDateRange { from, to })
}

fn push_ts_window(sql: &mut SqlBuilder, col: &str, range: &ResolvedDateRange) {
    if let Some(from) = range.from {
        let p = sql.bind(SqlBind::Timestamp(from));
        sql.push(&format!(" AND {col} >= {p}::timestamptz"));
    }
    if let Some(to) = range.to {
        let p = sql.bind(SqlBind::Timestamp(to));
        sql.push(&format!(" AND {col} <= {p}::timestamptz"));
    }
}

fn ts_window_clause(sql: &mut SqlBuilder, col: &str, range: &ResolvedDateRange) -> String {
    let mut parts = Vec::new();
    if let Some(from) = range.from {
        let p = sql.bind(SqlBind::Timestamp(from));
        parts.push(format!("{col} >= {p}::timestamptz"));
    }
    if let Some(to) = range.to {
        let p = sql.bind(SqlBind::Timestamp(to));
        parts.push(format!("{col} <= {p}::timestamptz"));
    }
    if parts.is_empty() {
        "TRUE".to_owned()
    } else {
        parts.join(" AND ")
    }
}

// ============================================================================
// Shared Domain, Missing Email, Deal Valuation, and Twenty History SQL
// ============================================================================

const MISSING_EMAIL_SQL: &str = r#"(
    btrim(c.email) = ''
    OR strpos(btrim(c.email), '@') = 0
    OR split_part(btrim(c.email), '@', 1) = ''
    OR strpos(split_part(btrim(c.email), '@', 2), '.') = 0
    OR lower(split_part(btrim(c.email), '@', 2)) IN (
        'missing.invalid', 'no-email.invalid', 'noemail.invalid',
        'missing-email.invalid', 'placeholder.invalid', 'unknown.invalid',
        'none.invalid', 'twenty.invalid', 'missing.local', 'no-email.local'
    )
    OR lower(split_part(btrim(c.email), '@', 2)) LIKE '%.missing.invalid'
    OR lower(split_part(btrim(c.email), '@', 2)) LIKE '%.no-email.invalid'
    OR lower(split_part(btrim(c.email), '@', 2)) LIKE '%.noemail.invalid'
    OR lower(split_part(btrim(c.email), '@', 2)) LIKE '%.placeholder.invalid'
    OR lower(split_part(btrim(c.email), '@', 1)) IN ('no-email', 'noemail', 'missing-email')
    OR lower(split_part(btrim(c.email), '@', 1)) LIKE 'no-email+%'
    OR lower(split_part(btrim(c.email), '@', 1)) LIKE 'noemail+%'
    OR lower(split_part(btrim(c.email), '@', 1)) LIKE 'missing+%'
    OR lower(split_part(btrim(c.email), '@', 1)) LIKE 'missing-email+%'
)"#;

fn record_domains_subquery(alias: &str) -> String {
    format!(
        r#"SELECT DISTINCT d.domain
FROM (
    SELECT rtrim(
        split_part(
            regexp_replace(
                split_part(
                    split_part(
                        regexp_replace(lower(btrim(raw.val)), '^https?://', ''),
                        '/', 1
                    ),
                    '?', 1
                ),
                '^www\.', ''
            ),
            ':', 1
        ),
        '.'
    ) AS domain
    FROM (
        SELECT val FROM (VALUES
            (CASE WHEN jsonb_typeof({alias}.properties->'domain') = 'string' THEN {alias}.properties->>'domain' END),
            (CASE WHEN jsonb_typeof({alias}.properties->'company_domain') = 'string' THEN {alias}.properties->>'company_domain' END),
            (CASE WHEN jsonb_typeof({alias}.properties->'domain_name') = 'string' THEN {alias}.properties->>'domain_name' END),
            (CASE WHEN jsonb_typeof({alias}.properties->'domainName') = 'string' THEN {alias}.properties->>'domainName' END),
            (CASE WHEN jsonb_typeof({alias}.properties->'website') = 'string' THEN {alias}.properties->>'website' END),
            (CASE WHEN jsonb_typeof({alias}.properties->'website_url') = 'string' THEN {alias}.properties->>'website_url' END),
            (CASE WHEN jsonb_typeof({alias}.properties->'url') = 'string' THEN {alias}.properties->>'url' END),
            ({alias}.properties->'domainName'->>'primaryLinkUrl'),
            ({alias}.properties->'domainName'->>'primaryLinkLabel'),
            ({alias}.properties->'domain_name'->>'primaryLinkUrl'),
            ({alias}.properties->'domain_name'->>'primary_link_url'),
            ({alias}.properties->'domain_name'->>'primary_link_label'),
            (CASE WHEN jsonb_typeof({alias}.properties->'twenty'->'domain') = 'string' THEN {alias}.properties->'twenty'->>'domain' END),
            (CASE WHEN jsonb_typeof({alias}.properties->'twenty'->'domainName') = 'string' THEN {alias}.properties->'twenty'->>'domainName' END),
            ({alias}.properties->'twenty'->'domainName'->>'primaryLinkUrl'),
            ({alias}.properties->'twenty'->'domainName'->>'primaryLinkLabel')
        ) AS v(val)
        UNION ALL
        SELECT elem
        FROM jsonb_array_elements_text(
            CASE WHEN jsonb_typeof({alias}.properties->'domains') = 'array'
                THEN {alias}.properties->'domains'
                ELSE '[]'::jsonb
            END
        ) AS elem
        UNION ALL
        SELECT elem->>'url'
        FROM jsonb_array_elements(
            CASE WHEN jsonb_typeof({alias}.properties->'domainName'->'secondaryLinks') = 'array'
                THEN {alias}.properties->'domainName'->'secondaryLinks'
                ELSE '[]'::jsonb
            END
        ) AS elem
    ) raw
    WHERE raw.val IS NOT NULL AND btrim(raw.val) <> ''
) d
WHERE d.domain <> '' AND strpos(d.domain, '.') > 0"#
    )
}

fn deal_amount_sql(alias: &str) -> String {
    format!(
        r#"CASE
    WHEN ({alias}.properties->>'amount') ~ '^-?[0-9]+(\.[0-9]+)?$' THEN ({alias}.properties->>'amount')::double precision
    WHEN ({alias}.properties->'amount'->>'amountMicros') ~ '^-?[0-9]+$' THEN ({alias}.properties->'amount'->>'amountMicros')::double precision / 1000000.0
    WHEN ({alias}.properties->>'amount_micros') ~ '^-?[0-9]+$' THEN ({alias}.properties->>'amount_micros')::double precision / 1000000.0
    WHEN ({alias}.properties->>'value') ~ '^-?[0-9]+(\.[0-9]+)?$' THEN ({alias}.properties->>'value')::double precision
    WHEN ({alias}.properties->>'deal_value') ~ '^-?[0-9]+(\.[0-9]+)?$' THEN ({alias}.properties->>'deal_value')::double precision
    WHEN ({alias}.properties->>'arr') ~ '^-?[0-9]+(\.[0-9]+)?$' THEN ({alias}.properties->>'arr')::double precision
    WHEN ({alias}.properties->>'mrr') ~ '^-?[0-9]+(\.[0-9]+)?$' THEN ({alias}.properties->>'mrr')::double precision
    WHEN ({alias}.properties->'twenty'->'amount'->>'amountMicros') ~ '^-?[0-9]+$' THEN ({alias}.properties->'twenty'->'amount'->>'amountMicros')::double precision / 1000000.0
    ELSE NULL
END"#
    )
}

fn jsonb_safe_count(expr: &str, key: &str) -> String {
    format!(
        "(CASE WHEN jsonb_typeof(({expr})->'{key}') = 'array' \
         THEN jsonb_array_length(({expr})->'{key}')::bigint \
         WHEN (({expr})->>'{key}') ~ '^[0-9]{{1,9}}$' \
         THEN (({expr})->>'{key}')::bigint \
         ELSE 0::bigint END)"
    )
}

fn twenty_event_predicate(alias: &str) -> String {
    format!(
        "(lower({alias}.kind) LIKE '%twenty%' \
          OR lower(coalesce({alias}.detail->>'source', '')) LIKE '%twenty%' \
          OR lower(coalesce({alias}.detail->>'provider', '')) LIKE '%twenty%' \
          OR lower(coalesce({alias}.detail->>'origin', '')) LIKE '%twenty%' \
          OR lower(coalesce({alias}.detail->>'imported_from', '')) LIKE '%twenty%' \
          OR lower(coalesce({alias}.detail->>'crm', '')) LIKE '%twenty%' \
          OR (jsonb_typeof({alias}.detail) = 'object' \
              AND ({alias}.detail ? 'twenty' OR {alias}.detail ? 'twenty_id' OR {alias}.detail ? 'twenty_record_id')))"
    )
}

fn twenty_record_predicate(alias: &str) -> String {
    format!(
        "(lower(coalesce({alias}.properties->>'source', '')) LIKE '%twenty%' \
          OR lower(coalesce({alias}.properties->>'provider', '')) LIKE '%twenty%' \
          OR lower(coalesce({alias}.properties->>'origin', '')) LIKE '%twenty%' \
          OR lower(coalesce({alias}.properties->>'imported_from', '')) LIKE '%twenty%' \
          OR lower(coalesce({alias}.properties->>'external_source', '')) LIKE '%twenty%' \
          OR {alias}.properties ? 'twenty' \
          OR {alias}.properties ? 'twenty_id' \
          OR {alias}.properties ? 'twenty_record_id')"
    )
}

fn simulated_event_predicate(alias: &str) -> String {
    format!(
        "(lower(coalesce({alias}.detail->>'source', '')) IN ('owner simulation', 'simulation') \
          OR lower(coalesce({alias}.detail->>'provider', '')) = 'simulation' \
          OR lower(coalesce({alias}.detail->>'simulated', '')) = 'true' \
          OR {alias}.kind = 'message.simulated')"
    )
}

fn event_occurred_at_sql(alias: &str) -> String {
    let tw = twenty_event_predicate(alias);
    format!(
        "CASE \
            WHEN nullif({alias}.detail->>'occurred_at', '') ~ '{ISO_TS_REGEX}' AND pg_input_is_valid({alias}.detail->>'occurred_at', 'timestamptz') THEN ({alias}.detail->>'occurred_at')::timestamptz \
            WHEN nullif({alias}.detail->>'original_created_at', '') ~ '{ISO_TS_REGEX}' AND pg_input_is_valid({alias}.detail->>'original_created_at', 'timestamptz') THEN ({alias}.detail->>'original_created_at')::timestamptz \
            WHEN nullif({alias}.detail->>'twenty_created_at', '') ~ '{ISO_TS_REGEX}' AND pg_input_is_valid({alias}.detail->>'twenty_created_at', 'timestamptz') THEN ({alias}.detail->>'twenty_created_at')::timestamptz \
            WHEN ({tw}) AND nullif({alias}.detail->>'created_at', '') ~ '{ISO_TS_REGEX}' AND pg_input_is_valid({alias}.detail->>'created_at', 'timestamptz') THEN ({alias}.detail->>'created_at')::timestamptz \
            ELSE {alias}.created_at \
         END"
    )
}

fn twenty_counts_lateral(json_expr: &str, guard_expr: Option<&str>) -> String {
    let out = [
        "emails_sent",
        "outbound_count",
        "messages_sent",
        "emails",
        "outbound",
        "messages",
        "twenty_emails_sent",
        "twenty_outbound_count",
    ]
    .iter()
    .map(|k| jsonb_safe_count("tm.m", k))
    .collect::<Vec<_>>()
    .join(", ");
    let rep = [
        "replies",
        "reply_count",
        "replies_count",
        "inbound",
        "inbound_count",
        "twenty_replies",
    ]
    .iter()
    .map(|k| jsonb_safe_count("tm.m", k))
    .collect::<Vec<_>>()
    .join(", ");
    let notes = ["notes", "notes_count", "note_count"]
        .iter()
        .map(|k| jsonb_safe_count("tm.m", k))
        .collect::<Vec<_>>()
        .join(", ");
    let meetings = ["meetings", "meetings_count", "meeting_count"]
        .iter()
        .map(|k| jsonb_safe_count("tm.m", k))
        .collect::<Vec<_>>()
        .join(", ");
    let tasks = ["tasks", "tasks_count", "task_count"]
        .iter()
        .map(|k| jsonb_safe_count("tm.m", k))
        .collect::<Vec<_>>()
        .join(", ");
    let calls = ["calls", "calls_count", "call_count"]
        .iter()
        .map(|k| jsonb_safe_count("tm.m", k))
        .collect::<Vec<_>>()
        .join(", ");
    let totals = [
        "history_count",
        "activities_count",
        "activity_count",
        "timeline_count",
        "events_count",
        "total_history",
        "activities",
        "history",
    ]
    .iter()
    .map(|k| jsonb_safe_count("tm.m", k))
    .collect::<Vec<_>>()
    .join(", ");

    let merge_expr = match guard_expr {
        Some(g) => format!(
            "CASE WHEN ({g}) THEN (\
                (CASE WHEN jsonb_typeof({json_expr}) = 'object' THEN {json_expr} ELSE '{{}}'::jsonb END) \
                || (CASE WHEN jsonb_typeof(({json_expr})->'counts') = 'object' THEN ({json_expr})->'counts' ELSE '{{}}'::jsonb END) \
                || (CASE WHEN jsonb_typeof(({json_expr})->'history') = 'object' THEN ({json_expr})->'history' ELSE '{{}}'::jsonb END) \
                || (CASE WHEN jsonb_typeof(({json_expr})->'twenty') = 'object' THEN ({json_expr})->'twenty' ELSE '{{}}'::jsonb END)\
             ) ELSE '{{}}'::jsonb END"
        ),
        None => format!(
            "(CASE WHEN jsonb_typeof({json_expr}) = 'object' THEN {json_expr} ELSE '{{}}'::jsonb END) \
             || (CASE WHEN jsonb_typeof(({json_expr})->'counts') = 'object' THEN ({json_expr})->'counts' ELSE '{{}}'::jsonb END) \
             || (CASE WHEN jsonb_typeof(({json_expr})->'history') = 'object' THEN ({json_expr})->'history' ELSE '{{}}'::jsonb END) \
             || (CASE WHEN jsonb_typeof(({json_expr})->'twenty') = 'object' THEN ({json_expr})->'twenty' ELSE '{{}}'::jsonb END)"
        ),
    };
    let wrap = |expr: &str| match guard_expr {
        Some(g) => format!("CASE WHEN ({g}) THEN GREATEST({expr}) ELSE 0::bigint END"),
        None => format!("GREATEST({expr})"),
    };

    format!(
        r#"CROSS JOIN LATERAL (
    SELECT ({merge_expr}) AS m
    OFFSET 0
) tm
CROSS JOIN LATERAL (
    SELECT
        {exp_out} AS exp_outbound,
        {exp_rep} AS exp_replies,
        {exp_notes} AS exp_notes,
        {exp_meetings} AS exp_meetings,
        {exp_tasks} AS exp_tasks,
        {exp_calls} AS exp_calls,
        {exp_total} AS exp_total
    OFFSET 0
) tc"#,
        exp_out = wrap(&out),
        exp_rep = wrap(&rep),
        exp_notes = wrap(&notes),
        exp_meetings = wrap(&meetings),
        exp_tasks = wrap(&tasks),
        exp_calls = wrap(&calls),
        exp_total = wrap(&totals),
    )
}

fn tw_outbound_case(alias: &str) -> String {
    format!(
        "CASE \
            WHEN tc.exp_outbound > 0 THEN tc.exp_outbound \
            WHEN (tc.exp_outbound + tc.exp_replies + tc.exp_notes + tc.exp_meetings + tc.exp_tasks + tc.exp_calls) = 0 \
                 AND tc.exp_total = 0 \
                 AND ( \
                     lower({alias}.kind) IN ('twenty.email', 'twenty.email_sent', 'twenty.message', 'twenty.message_sent', 'twenty.outbound') \
                     OR lower(coalesce({alias}.detail->>'category', '')) IN ('email', 'outbound', 'outreach', 'message_sent', 'sent_email') \
                     OR lower(coalesce({alias}.detail->>'direction', '')) = 'outbound' \
                 ) \
            THEN 1::bigint \
            ELSE 0::bigint \
         END"
    )
}

fn tw_replies_case(alias: &str) -> String {
    format!(
        "CASE \
            WHEN tc.exp_replies > 0 THEN tc.exp_replies \
            WHEN (tc.exp_outbound + tc.exp_replies + tc.exp_notes + tc.exp_meetings + tc.exp_tasks + tc.exp_calls) = 0 \
                 AND tc.exp_total = 0 \
                 AND ( \
                     {alias}.kind = 'message.inbound' \
                     OR lower({alias}.kind) IN ('twenty.reply', 'twenty.inbound', 'twenty.message_received') \
                     OR lower(coalesce({alias}.detail->>'category', '')) IN ('reply', 'inbound', 'message_received') \
                     OR lower(coalesce({alias}.detail->>'direction', '')) = 'inbound' \
                 ) \
            THEN 1::bigint \
            ELSE 0::bigint \
         END"
    )
}

fn tw_meetings_case(alias: &str) -> String {
    format!(
        "CASE \
            WHEN tc.exp_meetings > 0 THEN tc.exp_meetings \
            WHEN (tc.exp_outbound + tc.exp_replies + tc.exp_notes + tc.exp_meetings + tc.exp_tasks + tc.exp_calls) = 0 \
                 AND tc.exp_total = 0 \
                 AND ( \
                     lower({alias}.kind) = 'twenty.meeting' \
                     OR lower(coalesce({alias}.detail->>'category', '')) = 'meeting' \
                 ) \
            THEN 1::bigint \
            ELSE 0::bigint \
         END"
    )
}

/// CTE fragment yielding per-event rows with classified native, simulated, and imported Twenty counts.
fn twenty_events_cte(date_clause: &str) -> String {
    let pred = twenty_event_predicate("e");
    let sim_pred = simulated_event_predicate("e");
    let lateral = twenty_counts_lateral("ev.detail", Some("ev.is_twenty"));
    let out_case = tw_outbound_case("ev");
    let rep_case = tw_replies_case("ev");
    let mtg_case = tw_meetings_case("ev");
    format!(
        r#"SELECT
    ev.id,
    ev.contact_id,
    ev.actor_id,
    ev.kind,
    ev.detail,
    ev.created_at,
    ev.occurred_at,
    ev.is_twenty,
    ev.is_simulated,
    CASE WHEN ev.is_twenty THEN
        GREATEST(
            1::bigint,
            tc.exp_total,
            tc.exp_outbound + tc.exp_replies + tc.exp_notes + tc.exp_meetings + tc.exp_tasks + tc.exp_calls
        )
    ELSE 0::bigint END AS tw_items,
    CASE WHEN ev.is_twenty THEN {out_case} ELSE 0::bigint END AS tw_outbound,
    CASE WHEN ev.is_twenty THEN {rep_case} ELSE 0::bigint END AS tw_replies,
    CASE WHEN ev.is_twenty THEN {mtg_case} ELSE 0::bigint END AS tw_meetings
FROM (
    SELECT
        e.id,
        e.contact_id,
        e.actor_id,
        e.kind,
        e.detail,
        e.created_at,
        tp.occurred_at,
        tp0.is_twenty,
        tp1.is_simulated
    FROM events e
    CROSS JOIN LATERAL (
        SELECT ({pred}) AS is_twenty
        OFFSET 0
    ) tp0
    CROSS JOIN LATERAL (
        SELECT (NOT tp0.is_twenty AND ({sim_pred})) AS is_simulated
        OFFSET 0
    ) tp1
    CROSS JOIN LATERAL (
        SELECT coalesce(
            nullif(e.detail->>'occurred_at', ''),
            nullif(e.detail->>'original_created_at', ''),
            nullif(e.detail->>'twenty_created_at', ''),
            CASE WHEN tp0.is_twenty THEN nullif(e.detail->>'created_at', '') ELSE NULL END
        ) AS raw_ts
        OFFSET 0
    ) ts0
    CROSS JOIN LATERAL (
        SELECT CASE
            WHEN ts0.raw_ts IS NOT NULL AND ts0.raw_ts ~ '{ISO_TS_REGEX}' AND pg_input_is_valid(ts0.raw_ts, 'timestamptz')
            THEN ts0.raw_ts::timestamptz
            ELSE e.created_at
        END AS occurred_at
    ) tp
    WHERE e.workspace_id = $1 AND ({date_clause})
) ev
{lateral}"#
    )
}

/// CTE fragment yielding per-record imported Twenty details.
fn twenty_records_cte() -> String {
    let pred = twenty_record_predicate("r");
    let lateral = twenty_counts_lateral("r.properties", Some("tr0.is_twenty"));
    format!(
        r#"SELECT
    r.id,
    r.kind,
    tr0.is_twenty,
    CASE WHEN tr0.is_twenty THEN
        GREATEST(
            tc.exp_total,
            tc.exp_outbound + tc.exp_replies + tc.exp_notes + tc.exp_meetings + tc.exp_tasks + tc.exp_calls
        )
    ELSE 0::bigint END AS tw_items,
    CASE WHEN tr0.is_twenty THEN tc.exp_outbound ELSE 0::bigint END AS tw_outbound,
    CASE WHEN tr0.is_twenty THEN tc.exp_replies ELSE 0::bigint END AS tw_replies,
    CASE WHEN tr0.is_twenty THEN tc.exp_meetings ELSE 0::bigint END AS tw_meetings
FROM records r
CROSS JOIN LATERAL (
    SELECT ({pred}) AS is_twenty
    OFFSET 0
) tr0
{lateral}
WHERE r.workspace_id = $1"#
    )
}

/// CTE fragment aggregating record-linked events once by record ID (`detail->>'id'` or
/// `detail->>'record_id'`, deduplicated when both match) for hash-joining against records.
fn record_events_agg_cte(p_sim: &str) -> String {
    let pred = twenty_event_predicate("e");
    let sim_pred = simulated_event_predicate("e");
    let lateral = twenty_counts_lateral("ev.detail", Some("ev.is_twenty"));
    let branch = |key_expr: &str, extra_where: &str| {
        format!(
            r#"SELECT
            {key_expr} AS rid,
            e.detail,
            tp.occurred_at,
            tp0.is_twenty,
            tp1.is_simulated
        FROM events e
        CROSS JOIN LATERAL (SELECT ({pred}) AS is_twenty OFFSET 0) tp0
        CROSS JOIN LATERAL (SELECT (NOT tp0.is_twenty AND ({sim_pred})) AS is_simulated OFFSET 0) tp1
        CROSS JOIN LATERAL (
            SELECT coalesce(
                nullif(e.detail->>'occurred_at', ''),
                nullif(e.detail->>'original_created_at', ''),
                nullif(e.detail->>'twenty_created_at', ''),
                CASE WHEN tp0.is_twenty THEN nullif(e.detail->>'created_at', '') ELSE NULL END
            ) AS raw_ts
            OFFSET 0
        ) ts0
        CROSS JOIN LATERAL (
            SELECT CASE
                WHEN ts0.raw_ts IS NOT NULL AND ts0.raw_ts ~ '{ISO_TS_REGEX}' AND pg_input_is_valid(ts0.raw_ts, 'timestamptz')
                THEN ts0.raw_ts::timestamptz
                ELSE e.created_at
            END AS occurred_at
        ) tp
        WHERE e.workspace_id = $1 AND length({key_expr}) = 36 {extra_where}"#
        )
    };
    let b1 = branch("e.detail->>'id'", "");
    let b2 = branch(
        "e.detail->>'record_id'",
        "AND e.detail->>'record_id' IS DISTINCT FROM e.detail->>'id'",
    );
    format!(
        r#"SELECT
    ev.rid,
    count(*) FILTER (WHERE NOT ev.is_twenty AND (NOT ev.is_simulated OR {p_sim}::boolean))::bigint AS native_events,
    count(*) FILTER (WHERE ev.is_twenty)::bigint AS twenty_events,
    coalesce(sum(CASE WHEN ev.is_twenty THEN
        GREATEST(
            1::bigint,
            tc.exp_total,
            tc.exp_outbound + tc.exp_replies + tc.exp_notes + tc.exp_meetings + tc.exp_tasks + tc.exp_calls
        )
    ELSE 0::bigint END), 0)::bigint AS twenty_event_items,
    max(ev.occurred_at) FILTER (WHERE NOT ev.is_simulated OR {p_sim}::boolean) AS last_event_at
FROM (
    {b1}
    UNION ALL
    {b2}
) ev
{lateral}
GROUP BY ev.rid"#
    )
}

/// Pre-aggregated company domains per record (company self, parent company, or contact-linked company).
fn record_company_domains_ctes() -> String {
    let comp_domains = record_domains_subquery("comp");
    format!(
        r#"comp_domains AS (
    SELECT comp.id AS company_id, d.domain
    FROM records comp
    CROSS JOIN LATERAL ({comp_domains}) d
    WHERE comp.workspace_id = $1 AND comp.kind = 'company'
),
contact_comp_domains AS (
    SELECT DISTINCT rc.contact_id, cd.domain
    FROM record_contacts rc
    JOIN comp_domains cd ON cd.company_id = rc.record_id
    WHERE rc.workspace_id = $1
),
rec_domains AS (
    SELECT
        rd.record_id,
        array_agg(DISTINCT rd.domain ORDER BY rd.domain) AS domains
    FROM (
        SELECT cd.company_id AS record_id, cd.domain
        FROM comp_domains cd
        UNION ALL
        SELECT r.id AS record_id, cd.domain
        FROM records r
        JOIN comp_domains cd ON cd.company_id = r.parent_id
        WHERE r.workspace_id = $1 AND r.kind <> 'company' AND r.parent_id IS NOT NULL
        UNION ALL
        SELECT rc.record_id, ccd.domain
        FROM record_contacts rc
        JOIN records r ON r.workspace_id = rc.workspace_id AND r.id = rc.record_id AND r.kind <> 'company'
        JOIN contact_comp_domains ccd ON ccd.contact_id = rc.contact_id
        WHERE rc.workspace_id = $1
    ) rd
    GROUP BY rd.record_id
)"#
    )
}

// ============================================================================
// Compound Predicate Model & Compiler
// ============================================================================

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct ActivityWindowInput {
    from: Option<String>,
    to: Option<String>,
    last_days: Option<i64>,
    kinds: Option<Vec<String>>,
    has_activity: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct PredicateNode {
    and: Option<Vec<PredicateNode>>,
    or: Option<Vec<PredicateNode>>,
    not: Option<Box<PredicateNode>>,
    field: Option<String>,
    op: Option<String>,
    value: Option<Value>,
    values: Option<Vec<Value>>,
    property_key: Option<String>,
    window: Option<ActivityWindowInput>,
}

fn validate_activity_kinds(raw: Option<&[String]>) -> Result<Vec<String>> {
    let Some(list) = raw else {
        return Ok(vec!["any".to_owned()]);
    };
    if list.is_empty() {
        return Ok(vec!["any".to_owned()]);
    }
    let mut out = Vec::with_capacity(list.len());
    for item in list {
        let k = item.trim().to_ascii_lowercase();
        ensure!(
            ACTIVITY_KINDS.contains(&k.as_str()),
            "Unknown activity kind: {item}"
        );
        if !out.contains(&k) {
            out.push(k);
        }
    }
    Ok(out)
}

fn resolve_activity_window(
    input: &ActivityWindowInput,
    now: DateTime<Utc>,
) -> Result<(ResolvedDateRange, Vec<String>, bool)> {
    let range = resolve_date_range(
        Some(&DateRangeInput {
            from: input.from.clone(),
            to: input.to.clone(),
            last_days: input.last_days,
            preset: None,
        }),
        now,
    )?;
    ensure!(
        range.from.is_some() || range.to.is_some(),
        "activity_window requires from, to, or last_days"
    );
    let kinds = validate_activity_kinds(input.kinds.as_deref())?;
    let has_activity = input.has_activity.unwrap_or(true);
    Ok((range, kinds, has_activity))
}

fn compile_contact_activity_exists(
    sql: &mut SqlBuilder,
    range: &ResolvedDateRange,
    kinds: &[String],
    include_simulated: bool,
) -> String {
    let any = kinds.iter().any(|k| k == "any");
    let act_statuses = if include_simulated {
        "('accepted', 'delivered', 'simulated', 'simulated_accepted')"
    } else {
        "('accepted', 'delivered')"
    };
    let sim_guard = |alias: &str| {
        if include_simulated {
            "TRUE".to_owned()
        } else {
            let tw = twenty_event_predicate(alias);
            let sim = simulated_event_predicate(alias);
            format!("(({tw}) OR NOT ({sim}))")
        }
    };
    let mut clauses = Vec::new();
    if any || kinds.iter().any(|k| k == "event") {
        let occ = event_occurred_at_sql("ae");
        let w = ts_window_clause(sql, &occ, range);
        let guard = sim_guard("ae");
        clauses.push(format!(
            "EXISTS(SELECT 1 FROM events ae WHERE ae.workspace_id = $1 AND ae.contact_id = c.id AND {guard} AND {w})"
        ));
    }
    if any || kinds.iter().any(|k| k == "outbound") {
        let w_act = ts_window_clause(sql, "aa.created_at", range);
        let w_bd = ts_window_clause(sql, "coalesce(abd.sent_at, abd.created_at)", range);
        if any {
            // Twenty outbound events are already covered by the `event` clause above when `any` is set.
            clauses.push(format!(
                "(EXISTS(SELECT 1 FROM actions aa WHERE aa.workspace_id = $1 AND aa.contact_id = c.id \
                    AND aa.status IN {act_statuses} AND {w_act}) \
                  OR EXISTS(SELECT 1 FROM broadcast_deliveries abd WHERE abd.workspace_id = $1 AND abd.contact_id = c.id \
                    AND abd.status IN ('dispatching', 'accepted', 'delivered', 'bounced', 'complained', 'unsubscribed', 'unknown') \
                    AND {w_bd}))"
            ));
        } else {
            let occ_tw = event_occurred_at_sql("ate");
            let w_tw = ts_window_clause(sql, &occ_tw, range);
            let tw_pred = twenty_event_predicate("ate");
            let lateral = twenty_counts_lateral("ate.detail", None);
            let out_case = tw_outbound_case("ate");
            clauses.push(format!(
                "(EXISTS(SELECT 1 FROM actions aa WHERE aa.workspace_id = $1 AND aa.contact_id = c.id \
                    AND aa.status IN {act_statuses} AND {w_act}) \
                  OR EXISTS(SELECT 1 FROM broadcast_deliveries abd WHERE abd.workspace_id = $1 AND abd.contact_id = c.id \
                    AND abd.status IN ('dispatching', 'accepted', 'delivered', 'bounced', 'complained', 'unsubscribed', 'unknown') \
                    AND {w_bd}) \
                  OR EXISTS(SELECT 1 FROM ( \
                        SELECT ate.kind, ate.detail FROM events ate \
                        WHERE ate.workspace_id = $1 AND ate.contact_id = c.id AND ({tw_pred}) AND {w_tw} \
                    ) ate {lateral} WHERE ({out_case}) > 0))"
            ));
        }
    }
    if !any && kinds.iter().any(|k| k == "reply") {
        let occ_nat = event_occurred_at_sql("are");
        let w_nat = ts_window_clause(sql, &occ_nat, range);
        let occ_tw = event_occurred_at_sql("are");
        let w_tw = ts_window_clause(sql, &occ_tw, range);
        let tw_pred = twenty_event_predicate("are");
        let guard = sim_guard("are");
        let lateral = twenty_counts_lateral("are.detail", None);
        let rep_case = tw_replies_case("are");
        clauses.push(format!(
            "(EXISTS(SELECT 1 FROM events are WHERE are.workspace_id = $1 AND are.contact_id = c.id \
                AND NOT ({tw_pred}) AND {guard} AND are.kind = 'message.inbound' AND {w_nat}) \
              OR EXISTS(SELECT 1 FROM ( \
                    SELECT are.kind, are.detail FROM events are \
                    WHERE are.workspace_id = $1 AND are.contact_id = c.id AND ({tw_pred}) AND {w_tw} \
                ) are {lateral} WHERE ({rep_case}) > 0))"
        ));
    }
    if !any && kinds.iter().any(|k| k == "memory") {
        let occ = event_occurred_at_sql("ame");
        let w = ts_window_clause(sql, &occ, range);
        clauses.push(format!(
            "EXISTS(SELECT 1 FROM events ame WHERE ame.workspace_id = $1 AND ame.contact_id = c.id \
              AND ame.kind = 'memory.added' AND {w})"
        ));
    }
    if !any && kinds.iter().any(|k| k == "broadcast") {
        let w = ts_window_clause(sql, "abd.created_at", range);
        clauses.push(format!(
            "EXISTS(SELECT 1 FROM broadcast_deliveries abd WHERE abd.workspace_id = $1 AND abd.contact_id = c.id AND {w})"
        ));
    }
    if any || kinds.iter().any(|k| k == "linkedin") {
        let w = ts_window_clause(
            sql,
            "coalesce(ali.accepted_at, ali.sent_at, ali.prepared_at)",
            range,
        );
        clauses.push(format!(
            "EXISTS(SELECT 1 FROM linkedin_invitations ali WHERE ali.workspace_id = $1 AND ali.contact_id = c.id AND {w})"
        ));
    }
    if !any && kinds.iter().any(|k| k == "twenty") {
        let occ = event_occurred_at_sql("atw");
        let w = ts_window_clause(sql, &occ, range);
        let tw_pred = twenty_event_predicate("atw");
        clauses.push(format!(
            "EXISTS(SELECT 1 FROM events atw WHERE atw.workspace_id = $1 AND atw.contact_id = c.id AND ({tw_pred}) AND {w})"
        ));
    }
    format!("({})", clauses.join(" OR "))
}

fn compile_record_activity_exists(
    sql: &mut SqlBuilder,
    range: &ResolvedDateRange,
    kinds: &[String],
    include_simulated: bool,
) -> String {
    let any = kinds.iter().any(|k| k == "any");
    let act_statuses = if include_simulated {
        "('accepted', 'delivered', 'simulated', 'simulated_accepted')"
    } else {
        "('accepted', 'delivered')"
    };
    let sim_guard = |alias: &str| {
        if include_simulated {
            "TRUE".to_owned()
        } else {
            let tw = twenty_event_predicate(alias);
            let sim = simulated_event_predicate(alias);
            format!("(({tw}) OR NOT ({sim}))")
        }
    };
    let mut clauses = Vec::new();
    if any {
        let w_upd = ts_window_clause(sql, "r.updated_at", range);
        clauses.push(format!("({w_upd})"));
    }
    if any
        || kinds
            .iter()
            .any(|k| k == "event" || k == "memory" || k == "twenty")
    {
        let occ = event_occurred_at_sql("re");
        let w_ev_id = ts_window_clause(sql, &occ, range);
        let w_ev_rid = ts_window_clause(sql, &occ, range);
        let w_ev_c = ts_window_clause(sql, &occ, range);
        let guard = sim_guard("re");
        let extra = if !any && kinds.iter().any(|k| k == "twenty") {
            format!(" AND {}", twenty_event_predicate("re"))
        } else if !any && kinds.iter().any(|k| k == "memory") {
            " AND re.kind = 'memory.added'".to_owned()
        } else {
            format!(" AND {guard}")
        };
        clauses.push(format!(
            "(r.id::text IN (SELECT re.detail->>'id' FROM events re WHERE re.workspace_id = $1 AND re.detail->>'id' IS NOT NULL {extra} AND {w_ev_id}) \
              OR r.id::text IN (SELECT re.detail->>'record_id' FROM events re WHERE re.workspace_id = $1 AND re.detail->>'record_id' IS NOT NULL {extra} AND {w_ev_rid}) \
              OR EXISTS(SELECT 1 FROM record_contacts rc JOIN events re ON re.workspace_id = rc.workspace_id AND re.contact_id = rc.contact_id \
                        WHERE rc.workspace_id = $1 AND rc.record_id = r.id {extra} AND {w_ev_c}))"
        ));
    }
    if !any && kinds.iter().any(|k| k == "reply") {
        let occ = event_occurred_at_sql("rr");
        let w_rep = ts_window_clause(sql, &occ, range);
        let guard = sim_guard("rr");
        clauses.push(format!(
            "EXISTS(SELECT 1 FROM record_contacts rc JOIN events rr ON rr.workspace_id = rc.workspace_id AND rr.contact_id = rc.contact_id \
              WHERE rc.workspace_id = $1 AND rc.record_id = r.id AND {guard} AND rr.kind = 'message.inbound' AND {w_rep})"
        ));
    }
    if !any && kinds.iter().any(|k| k == "outbound") {
        let w_act = ts_window_clause(sql, "ra.created_at", range);
        clauses.push(format!(
            "EXISTS(SELECT 1 FROM record_contacts rc JOIN actions ra ON ra.workspace_id = rc.workspace_id AND ra.contact_id = rc.contact_id \
              WHERE rc.workspace_id = $1 AND rc.record_id = r.id AND ra.status IN {act_statuses} AND {w_act})"
        ));
    }
    if !any && kinds.iter().any(|k| k == "broadcast") {
        let w_bd = ts_window_clause(sql, "rbd.created_at", range);
        clauses.push(format!(
            "EXISTS(SELECT 1 FROM record_contacts rc JOIN broadcast_deliveries rbd ON rbd.workspace_id = rc.workspace_id AND rbd.contact_id = rc.contact_id \
              WHERE rc.workspace_id = $1 AND rc.record_id = r.id AND {w_bd})"
        ));
    }
    if !any && kinds.iter().any(|k| k == "linkedin") {
        let w_li = ts_window_clause(
            sql,
            "coalesce(rli.accepted_at, rli.sent_at, rli.prepared_at)",
            range,
        );
        clauses.push(format!(
            "EXISTS(SELECT 1 FROM record_contacts rc JOIN linkedin_invitations rli ON rli.workspace_id = rc.workspace_id AND rli.contact_id = rc.contact_id \
              WHERE rc.workspace_id = $1 AND rc.record_id = r.id AND {w_li})"
        ));
    }
    format!("({})", clauses.join(" OR "))
}

fn req_str<'a>(value: Option<&'a Value>, field: &str) -> Result<&'a str> {
    let s = value
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Expected string value for {field}"))?
        .trim();
    ensure!(
        !s.is_empty() && s.len() <= 320 && !s.contains('\0'),
        "Invalid string value for {field}"
    );
    Ok(s)
}

fn req_bool(value: Option<&Value>, field: &str) -> Result<bool> {
    value
        .and_then(Value::as_bool)
        .ok_or_else(|| anyhow!("Expected boolean value for {field}"))
}

fn req_i64(value: Option<&Value>, field: &str) -> Result<i64> {
    value
        .and_then(Value::as_i64)
        .ok_or_else(|| anyhow!("Expected integer value for {field}"))
}

fn req_f64(value: Option<&Value>, field: &str) -> Result<f64> {
    let n = value
        .and_then(Value::as_f64)
        .ok_or_else(|| anyhow!("Expected numeric value for {field}"))?;
    ensure!(n.is_finite(), "Numeric value for {field} must be finite");
    Ok(n)
}

fn req_uuid(value: Option<&Value>, field: &str) -> Result<Uuid> {
    let raw = req_str(value, field)?;
    let parsed: Uuid = raw
        .parse()
        .map_err(|_| anyhow!("Expected UUID value for {field}"))?;
    ensure!(!parsed.is_nil(), "Invalid nil UUID for {field}");
    Ok(parsed)
}

fn req_str_list(values: Option<&[Value]>, field: &str) -> Result<Vec<String>> {
    let list = values.ok_or_else(|| anyhow!("Expected values array for {field}"))?;
    ensure!(
        !list.is_empty() && list.len() <= 100,
        "Expected 1..=100 values for {field}"
    );
    let mut out = Vec::with_capacity(list.len());
    for item in list {
        let s = req_str(Some(item), field)?;
        out.push(s.to_ascii_lowercase());
    }
    Ok(out)
}

fn req_uuid_list(values: Option<&[Value]>, field: &str) -> Result<Vec<Uuid>> {
    let list = values.ok_or_else(|| anyhow!("Expected values array for {field}"))?;
    ensure!(
        !list.is_empty() && list.len() <= 100,
        "Expected 1..=100 UUID values for {field}"
    );
    let mut out = Vec::with_capacity(list.len());
    for item in list {
        out.push(req_uuid(Some(item), field)?);
    }
    Ok(out)
}

fn compile_text_op(
    sql: &mut SqlBuilder,
    col: &str,
    op: &str,
    value: Option<&Value>,
    values: Option<&[Value]>,
    field: &str,
) -> Result<String> {
    match op {
        "eq" => {
            let p = sql.bind(SqlBind::Text(req_str(value, field)?.to_ascii_lowercase()));
            Ok(format!("lower(coalesce({col}, '')) = {p}::text"))
        }
        "neq" => {
            let p = sql.bind(SqlBind::Text(req_str(value, field)?.to_ascii_lowercase()));
            Ok(format!("lower(coalesce({col}, '')) <> {p}::text"))
        }
        "contains" => {
            let p = sql.bind(SqlBind::Text(req_str(value, field)?.to_ascii_lowercase()));
            Ok(format!("strpos(lower(coalesce({col}, '')), {p}::text) > 0"))
        }
        "not_contains" => {
            let p = sql.bind(SqlBind::Text(req_str(value, field)?.to_ascii_lowercase()));
            Ok(format!("strpos(lower(coalesce({col}, '')), {p}::text) = 0"))
        }
        "starts_with" => {
            let s = req_str(value, field)?.to_ascii_lowercase();
            let p = sql.bind(SqlBind::Text(s));
            Ok(format!(
                "left(lower(coalesce({col}, '')), length({p}::text)) = {p}::text"
            ))
        }
        "ends_with" => {
            let s = req_str(value, field)?.to_ascii_lowercase();
            let p = sql.bind(SqlBind::Text(s));
            Ok(format!(
                "right(lower(coalesce({col}, '')), length({p}::text)) = {p}::text"
            ))
        }
        "in" => {
            let p = sql.bind(SqlBind::TextList(req_str_list(values, field)?));
            Ok(format!("lower(coalesce({col}, '')) = ANY({p}::text[])"))
        }
        "not_in" => {
            let p = sql.bind(SqlBind::TextList(req_str_list(values, field)?));
            Ok(format!(
                "NOT (lower(coalesce({col}, '')) = ANY({p}::text[]))"
            ))
        }
        "is_null" => Ok(format!("({col} IS NULL OR btrim({col}) = '')")),
        "not_null" => Ok(format!("({col} IS NOT NULL AND btrim({col}) <> '')")),
        _ => bail!("Unsupported operator '{op}' for text field '{field}'"),
    }
}

fn compile_domain_array_op(
    sql: &mut SqlBuilder,
    arr_col: &str,
    op: &str,
    value: Option<&Value>,
    values: Option<&[Value]>,
    field: &str,
) -> Result<String> {
    match op {
        "eq" => {
            let d = normalize_domain(req_str(value, field)?)?;
            let p = sql.bind(SqlBind::Text(d));
            Ok(format!("{p}::text = ANY({arr_col})"))
        }
        "neq" => {
            let d = normalize_domain(req_str(value, field)?)?;
            let p = sql.bind(SqlBind::Text(d));
            Ok(format!("NOT ({p}::text = ANY({arr_col}))"))
        }
        "contains" => {
            let s = req_str(value, field)?.to_ascii_lowercase();
            let p = sql.bind(SqlBind::Text(s));
            Ok(format!(
                "EXISTS(SELECT 1 FROM unnest({arr_col}) dom WHERE strpos(dom, {p}::text) > 0)"
            ))
        }
        "not_contains" => {
            let s = req_str(value, field)?.to_ascii_lowercase();
            let p = sql.bind(SqlBind::Text(s));
            Ok(format!(
                "NOT EXISTS(SELECT 1 FROM unnest({arr_col}) dom WHERE strpos(dom, {p}::text) > 0)"
            ))
        }
        "ends_with" => {
            let s = req_str(value, field)?.to_ascii_lowercase();
            let p = sql.bind(SqlBind::Text(s));
            Ok(format!(
                "EXISTS(SELECT 1 FROM unnest({arr_col}) dom WHERE right(dom, length({p}::text)) = {p}::text)"
            ))
        }
        "in" => {
            let raw_list = values.ok_or_else(|| anyhow!("Expected values array for {field}"))?;
            ensure!(
                !raw_list.is_empty() && raw_list.len() <= 100,
                "Invalid values for {field}"
            );
            let mut domains = Vec::with_capacity(raw_list.len());
            for item in raw_list {
                domains.push(normalize_domain(req_str(Some(item), field)?)?);
            }
            let p = sql.bind(SqlBind::TextList(domains));
            Ok(format!("{arr_col} && {p}::text[]"))
        }
        "not_in" => {
            let raw_list = values.ok_or_else(|| anyhow!("Expected values array for {field}"))?;
            ensure!(
                !raw_list.is_empty() && raw_list.len() <= 100,
                "Invalid values for {field}"
            );
            let mut domains = Vec::with_capacity(raw_list.len());
            for item in raw_list {
                domains.push(normalize_domain(req_str(Some(item), field)?)?);
            }
            let p = sql.bind(SqlBind::TextList(domains));
            Ok(format!("NOT ({arr_col} && {p}::text[])"))
        }
        "is_null" | "not_exists" => Ok(format!("cardinality({arr_col}) = 0")),
        "not_null" | "exists" => Ok(format!("cardinality({arr_col}) > 0")),
        _ => bail!("Unsupported operator '{op}' for {field}"),
    }
}

fn compile_bool_op(
    sql: &mut SqlBuilder,
    col: &str,
    op: &str,
    value: Option<&Value>,
    field: &str,
) -> Result<String> {
    match op {
        "eq" => {
            let p = sql.bind(SqlBind::Bool(req_bool(value, field)?));
            Ok(format!("({col}) = {p}::boolean"))
        }
        "neq" => {
            let p = sql.bind(SqlBind::Bool(req_bool(value, field)?));
            Ok(format!("({col}) <> {p}::boolean"))
        }
        _ => bail!("Unsupported operator '{op}' for boolean field '{field}'"),
    }
}

fn compile_int_op(
    sql: &mut SqlBuilder,
    col: &str,
    op: &str,
    value: Option<&Value>,
    field: &str,
) -> Result<String> {
    let cmp = match op {
        "eq" => "=",
        "neq" => "<>",
        "gt" => ">",
        "gte" => ">=",
        "lt" => "<",
        "lte" => "<=",
        _ => bail!("Unsupported operator '{op}' for integer field '{field}'"),
    };
    let p = sql.bind(SqlBind::Int(req_i64(value, field)?));
    Ok(format!("{col} {cmp} {p}::bigint"))
}

fn compile_float_op(
    sql: &mut SqlBuilder,
    col: &str,
    op: &str,
    value: Option<&Value>,
    field: &str,
) -> Result<String> {
    match op {
        "is_null" => return Ok(format!("{col} IS NULL")),
        "not_null" => return Ok(format!("{col} IS NOT NULL")),
        _ => {}
    }
    let cmp = match op {
        "eq" => "=",
        "neq" => "<>",
        "gt" => ">",
        "gte" => ">=",
        "lt" => "<",
        "lte" => "<=",
        _ => bail!("Unsupported operator '{op}' for numeric field '{field}'"),
    };
    let p = sql.bind(SqlBind::Float(req_f64(value, field)?));
    Ok(format!(
        "({col} IS NOT NULL AND {col} {cmp} {p}::double precision)"
    ))
}

fn compile_ts_op(
    sql: &mut SqlBuilder,
    col: &str,
    op: &str,
    value: Option<&Value>,
    field: &str,
) -> Result<String> {
    match op {
        "is_null" => return Ok(format!("{col} IS NULL")),
        "not_null" => return Ok(format!("{col} IS NOT NULL")),
        _ => {}
    }
    let end_of_day = matches!(op, "lte" | "gt");
    let ts = parse_timestamp(req_str(value, field)?, end_of_day)?;
    let cmp = match op {
        "eq" => "=",
        "neq" => "<>",
        "gt" => ">",
        "gte" => ">=",
        "lt" => "<",
        "lte" => "<=",
        _ => bail!("Unsupported operator '{op}' for timestamp field '{field}'"),
    };
    let p = sql.bind(SqlBind::Timestamp(ts));
    Ok(format!(
        "({col} IS NOT NULL AND {col} {cmp} {p}::timestamptz)"
    ))
}

fn compile_tree<F>(
    node: &PredicateNode,
    sql: &mut SqlBuilder,
    depth: usize,
    nodes_seen: &mut usize,
    leaf_fn: &F,
) -> Result<String>
where
    F: Fn(&PredicateNode, &mut SqlBuilder) -> Result<String>,
{
    ensure!(
        depth <= MAX_PREDICATE_DEPTH,
        "Predicate nesting exceeds maximum depth of {MAX_PREDICATE_DEPTH}"
    );
    *nodes_seen += 1;
    ensure!(
        *nodes_seen <= MAX_PREDICATE_NODES,
        "Predicate exceeds maximum of {MAX_PREDICATE_NODES} nodes"
    );

    let has_and = node.and.is_some();
    let has_or = node.or.is_some();
    let has_not = node.not.is_some();
    let has_leaf = node.field.is_some() || node.op.is_some();
    let forms =
        usize::from(has_and) + usize::from(has_or) + usize::from(has_not) + usize::from(has_leaf);
    ensure!(
        forms == 1,
        "Each predicate node must specify exactly one of: and, or, not, or field+op"
    );

    if let Some(children) = &node.and {
        ensure!(
            !children.is_empty() && children.len() <= 20,
            "and requires 1..=20 items"
        );
        let mut compiled = Vec::with_capacity(children.len());
        for child in children {
            compiled.push(compile_tree(child, sql, depth + 1, nodes_seen, leaf_fn)?);
        }
        return Ok(format!("({})", compiled.join(" AND ")));
    }
    if let Some(children) = &node.or {
        ensure!(
            !children.is_empty() && children.len() <= 20,
            "or requires 1..=20 items"
        );
        let mut compiled = Vec::with_capacity(children.len());
        for child in children {
            compiled.push(compile_tree(child, sql, depth + 1, nodes_seen, leaf_fn)?);
        }
        return Ok(format!("({})", compiled.join(" OR ")));
    }
    if let Some(inner) = &node.not {
        let expr = compile_tree(inner, sql, depth + 1, nodes_seen, leaf_fn)?;
        return Ok(format!("(NOT ({expr}))"));
    }
    leaf_fn(node, sql)
}

fn compile_contact_leaf(
    node: &PredicateNode,
    sql: &mut SqlBuilder,
    now: DateTime<Utc>,
    include_simulated: bool,
) -> Result<String> {
    let field = node
        .field
        .as_deref()
        .ok_or_else(|| anyhow!("Leaf predicate requires field"))?;
    let op = node
        .op
        .as_deref()
        .ok_or_else(|| anyhow!("Leaf predicate requires op"))?;
    let val = node.value.as_ref();
    let vals = node.values.as_deref();

    match field {
        "name" => compile_text_op(sql, "c.name", op, val, vals, field),
        "email" => compile_text_op(sql, "c.email", op, val, vals, field),
        "company" => compile_text_op(sql, "c.company", op, val, vals, field),
        "notes" => compile_text_op(sql, "c.notes", op, val, vals, field),
        "email_domain" => compile_text_op(sql, "c.email_domain", op, val, vals, field),
        "missing_email" => compile_bool_op(sql, "c.missing_email", op, val, field),
        "suppressed" => compile_bool_op(sql, "c.suppressed", op, val, field),
        "has_ses_suppression" => compile_bool_op(sql, "c.has_ses_suppression", op, val, field),
        "has_opt_out_guard" => compile_bool_op(sql, "c.has_opt_out_guard", op, val, field),
        "has_bounce_guard" => compile_bool_op(sql, "c.has_bounce_guard", op, val, field),
        "has_reply_guard" => compile_bool_op(sql, "c.has_reply_guard", op, val, field),
        "has_linked_company" => compile_bool_op(sql, "c.has_linked_company", op, val, field),
        "has_replied" => compile_bool_op(sql, "c.reply_count > 0", op, val, field),
        "has_outbound" => compile_bool_op(sql, "c.outbound_count > 0", op, val, field),
        "has_twenty_history" => compile_bool_op(
            sql,
            "(c.twenty_events_count > 0 OR c.twenty_record_items > 0 OR c.twenty_records_count > 0)",
            op,
            val,
            field,
        ),
        "company_domain" => compile_domain_array_op(sql, "c.company_domains", op, val, vals, field),
        "channel" => match op {
            "eq" | "exists" => {
                let ch = req_str(val, field)?.to_ascii_lowercase();
                ensure!(CHANNELS.contains(&ch.as_str()), "Unknown channel: {ch}");
                let p = sql.bind(SqlBind::Text(ch));
                Ok(format!("{p}::text = ANY(c.channels)"))
            }
            "neq" | "not_exists" => {
                let ch = req_str(val, field)?.to_ascii_lowercase();
                ensure!(CHANNELS.contains(&ch.as_str()), "Unknown channel: {ch}");
                let p = sql.bind(SqlBind::Text(ch));
                Ok(format!("NOT ({p}::text = ANY(c.channels))"))
            }
            "in" => {
                let list = req_str_list(vals, field)?;
                for ch in &list {
                    ensure!(CHANNELS.contains(&ch.as_str()), "Unknown channel: {ch}");
                }
                let p = sql.bind(SqlBind::TextList(list));
                Ok(format!("c.channels && {p}::text[]"))
            }
            _ => bail!("Unsupported operator '{op}' for channel"),
        },
        "subscribed_topic" => match op {
            "eq" | "exists" => {
                let p = sql.bind(SqlBind::Text(req_str(val, field)?.to_ascii_lowercase()));
                Ok(format!("{p}::text = ANY(c.topics)"))
            }
            "neq" | "not_exists" => {
                let p = sql.bind(SqlBind::Text(req_str(val, field)?.to_ascii_lowercase()));
                Ok(format!("NOT ({p}::text = ANY(c.topics))"))
            }
            "in" => {
                let p = sql.bind(SqlBind::TextList(req_str_list(vals, field)?));
                Ok(format!("c.topics && {p}::text[]"))
            }
            _ => bail!("Unsupported operator '{op}' for subscribed_topic"),
        },
        "unsubscribed_topic" => {
            let topic = req_str(val, field)?.to_ascii_lowercase();
            let p = sql.bind(SqlBind::Text(topic));
            let exists = format!(
                "EXISTS(SELECT 1 FROM subscriptions s WHERE s.workspace_id = $1 \
                  AND s.contact_id = c.id AND lower(s.topic) = {p}::text AND NOT s.subscribed)"
            );
            match op {
                "eq" | "exists" => Ok(exists),
                "neq" | "not_exists" => Ok(format!("NOT {exists}")),
                _ => bail!("Unsupported operator '{op}' for unsubscribed_topic"),
            }
        }
        "audience_id" => match op {
            "eq" | "exists" => {
                let p = sql.bind(SqlBind::Uuid(req_uuid(val, field)?));
                Ok(format!(
                    "EXISTS(SELECT 1 FROM audience_members am WHERE am.workspace_id = $1 \
                      AND am.audience_id = {p}::uuid AND am.contact_id = c.id AND am.active)"
                ))
            }
            "neq" | "not_exists" => {
                let p = sql.bind(SqlBind::Uuid(req_uuid(val, field)?));
                Ok(format!(
                    "NOT EXISTS(SELECT 1 FROM audience_members am WHERE am.workspace_id = $1 \
                      AND am.audience_id = {p}::uuid AND am.contact_id = c.id AND am.active)"
                ))
            }
            "in" => {
                let p = sql.bind(SqlBind::UuidList(req_uuid_list(vals, field)?));
                Ok(format!(
                    "EXISTS(SELECT 1 FROM audience_members am WHERE am.workspace_id = $1 \
                      AND am.audience_id = ANY({p}::uuid[]) AND am.contact_id = c.id AND am.active)"
                ))
            }
            _ => bail!("Unsupported operator '{op}' for audience_id"),
        },
        "campaign_id" => match op {
            "eq" | "exists" => {
                let p = sql.bind(SqlBind::Uuid(req_uuid(val, field)?));
                Ok(format!(
                    "EXISTS(SELECT 1 FROM outreach_plans op WHERE op.workspace_id = $1 \
                      AND op.campaign_id = {p}::uuid AND op.contact_id = c.id)"
                ))
            }
            "neq" | "not_exists" => {
                let p = sql.bind(SqlBind::Uuid(req_uuid(val, field)?));
                Ok(format!(
                    "NOT EXISTS(SELECT 1 FROM outreach_plans op WHERE op.workspace_id = $1 \
                      AND op.campaign_id = {p}::uuid AND op.contact_id = c.id)"
                ))
            }
            "in" => {
                let p = sql.bind(SqlBind::UuidList(req_uuid_list(vals, field)?));
                Ok(format!(
                    "EXISTS(SELECT 1 FROM outreach_plans op WHERE op.workspace_id = $1 \
                      AND op.campaign_id = ANY({p}::uuid[]) AND op.contact_id = c.id)"
                ))
            }
            _ => bail!("Unsupported operator '{op}' for campaign_id"),
        },
        "plan_status" => {
            let st = req_str(val, field)?.to_ascii_lowercase();
            ensure!(
                PLAN_STATUSES.contains(&st.as_str()),
                "Unknown plan_status: {st}"
            );
            let p = sql.bind(SqlBind::Text(st));
            let exists = format!(
                "EXISTS(SELECT 1 FROM outreach_plans op WHERE op.workspace_id = $1 \
                  AND op.contact_id = c.id AND op.status = {p}::text)"
            );
            match op {
                "eq" | "exists" => Ok(exists),
                "neq" | "not_exists" => Ok(format!("NOT {exists}")),
                _ => bail!("Unsupported operator '{op}' for plan_status"),
            }
        }
        "plan_approval" => {
            let ap = req_str(val, field)?.to_ascii_lowercase();
            ensure!(
                PLAN_APPROVALS.contains(&ap.as_str()),
                "Unknown plan_approval: {ap}"
            );
            let p = sql.bind(SqlBind::Text(ap));
            let exists = format!(
                "EXISTS(SELECT 1 FROM plan_details pd WHERE pd.workspace_id = $1 \
                  AND pd.contact_id = c.id AND pd.approval = {p}::text)"
            );
            match op {
                "eq" | "exists" => Ok(exists),
                "neq" | "not_exists" => Ok(format!("NOT {exists}")),
                _ => bail!("Unsupported operator '{op}' for plan_approval"),
            }
        }
        "linked_record_kind" => {
            let k = req_str(val, field)?.to_ascii_lowercase();
            ensure!(
                RECORD_KINDS.contains(&k.as_str()),
                "Unknown record kind: {k}"
            );
            let p = sql.bind(SqlBind::Text(k));
            let exists = format!(
                "EXISTS(SELECT 1 FROM record_contacts rc JOIN records r \
                  ON r.workspace_id = rc.workspace_id AND r.id = rc.record_id \
                  WHERE rc.workspace_id = $1 AND rc.contact_id = c.id AND r.kind = {p}::text)"
            );
            match op {
                "eq" | "exists" => Ok(exists),
                "neq" | "not_exists" => Ok(format!("NOT {exists}")),
                _ => bail!("Unsupported operator '{op}' for linked_record_kind"),
            }
        }
        "linked_record_stage" => {
            let st = req_str(val, field)?.to_ascii_lowercase();
            let p = sql.bind(SqlBind::Text(st));
            let exists = format!(
                "EXISTS(SELECT 1 FROM record_contacts rc JOIN records r \
                  ON r.workspace_id = rc.workspace_id AND r.id = rc.record_id \
                  WHERE rc.workspace_id = $1 AND rc.contact_id = c.id AND lower(r.stage) = {p}::text)"
            );
            match op {
                "eq" | "exists" => Ok(exists),
                "neq" | "not_exists" => Ok(format!("NOT {exists}")),
                _ => bail!("Unsupported operator '{op}' for linked_record_stage"),
            }
        }
        "activity_in_window" => {
            let win = node
                .window
                .as_ref()
                .ok_or_else(|| anyhow!("activity_in_window predicate requires window"))?;
            let (range, kinds, _) = resolve_activity_window(win, now)?;
            let exists = compile_contact_activity_exists(sql, &range, &kinds, include_simulated);
            let want = match op {
                "exists" => true,
                "not_exists" => false,
                "eq" => req_bool(val, field)?,
                "neq" => !req_bool(val, field)?,
                _ => bail!("Unsupported operator '{op}' for activity_in_window"),
            };
            Ok(if want {
                exists
            } else {
                format!("NOT {exists}")
            })
        }
        "last_activity_at" => compile_ts_op(sql, "c.last_activity_at", op, val, field),
        "updated_at" => compile_ts_op(sql, "c.updated_at", op, val, field),
        "history_count" => compile_int_op(sql, "c.history_count", op, val, field),
        "outbound_count" => compile_int_op(sql, "c.outbound_count", op, val, field),
        "reply_count" => compile_int_op(sql, "c.reply_count", op, val, field),
        "twenty_history_count" => compile_int_op(sql, "c.twenty_history_count", op, val, field),
        _ => bail!("Unknown contact filter field: {field}"),
    }
}

fn compile_record_leaf(
    node: &PredicateNode,
    sql: &mut SqlBuilder,
    now: DateTime<Utc>,
    include_simulated: bool,
) -> Result<String> {
    let field = node
        .field
        .as_deref()
        .ok_or_else(|| anyhow!("Leaf predicate requires field"))?;
    let op = node
        .op
        .as_deref()
        .ok_or_else(|| anyhow!("Leaf predicate requires op"))?;
    let val = node.value.as_ref();
    let vals = node.values.as_deref();

    match field {
        "kind" => match op {
            "eq" | "neq" | "in" | "not_in" => {
                if let Some(v) = val {
                    let s = req_str(Some(v), field)?.to_ascii_lowercase();
                    ensure!(
                        RECORD_KINDS.contains(&s.as_str()),
                        "Unknown record kind: {s}"
                    );
                }
                if let Some(list) = vals {
                    for v in list {
                        let s = req_str(Some(v), field)?.to_ascii_lowercase();
                        ensure!(
                            RECORD_KINDS.contains(&s.as_str()),
                            "Unknown record kind: {s}"
                        );
                    }
                }
                compile_text_op(sql, "r.kind", op, val, vals, field)
            }
            _ => bail!("Unsupported operator '{op}' for kind"),
        },
        "title" => compile_text_op(sql, "r.title", op, val, vals, field),
        "stage" => compile_text_op(sql, "r.stage", op, val, vals, field),
        "notes" => compile_text_op(sql, "r.notes", op, val, vals, field),
        "parent_id" => match op {
            "eq" => {
                let p = sql.bind(SqlBind::Uuid(req_uuid(val, field)?));
                Ok(format!("r.parent_id = {p}::uuid"))
            }
            "neq" => {
                let p = sql.bind(SqlBind::Uuid(req_uuid(val, field)?));
                Ok(format!("r.parent_id IS DISTINCT FROM {p}::uuid"))
            }
            "is_null" => Ok("r.parent_id IS NULL".to_owned()),
            "not_null" => Ok("r.parent_id IS NOT NULL".to_owned()),
            _ => bail!("Unsupported operator '{op}' for parent_id"),
        },
        "has_parent" => compile_bool_op(sql, "r.parent_id IS NOT NULL", op, val, field),
        "contact_id" => match op {
            "eq" | "exists" => {
                let p = sql.bind(SqlBind::Uuid(req_uuid(val, field)?));
                Ok(format!("{p}::uuid = ANY(r.contact_ids)"))
            }
            "neq" | "not_exists" => {
                let p = sql.bind(SqlBind::Uuid(req_uuid(val, field)?));
                Ok(format!("NOT ({p}::uuid = ANY(r.contact_ids))"))
            }
            "in" => {
                let p = sql.bind(SqlBind::UuidList(req_uuid_list(vals, field)?));
                Ok(format!("r.contact_ids && {p}::uuid[]"))
            }
            _ => bail!("Unsupported operator '{op}' for contact_id"),
        },
        "contact_count" => compile_int_op(sql, "r.contact_count", op, val, field),
        "company_domain" => compile_domain_array_op(sql, "r.company_domains", op, val, vals, field),
        "has_company_domain" => {
            compile_bool_op(sql, "cardinality(r.company_domains) > 0", op, val, field)
        }
        "amount" => compile_float_op(sql, "r.amount", op, val, field),
        "has_property" => {
            let path = validate_property_key(
                node.property_key
                    .as_deref()
                    .ok_or_else(|| anyhow!("has_property requires property_key"))?,
            )?;
            let p = sql.bind(SqlBind::TextList(path));
            let exists = format!("(r.properties #> {p}::text[]) IS NOT NULL");
            match op {
                "exists" => Ok(exists),
                "not_exists" => Ok(format!("NOT ({exists})")),
                "eq" => {
                    let b = req_bool(val, field)?;
                    Ok(if b { exists } else { format!("NOT ({exists})") })
                }
                "neq" => {
                    let b = req_bool(val, field)?;
                    Ok(if b { format!("NOT ({exists})") } else { exists })
                }
                _ => bail!("Unsupported operator '{op}' for has_property"),
            }
        }
        "property" => {
            let path = validate_property_key(
                node.property_key
                    .as_deref()
                    .ok_or_else(|| anyhow!("property predicate requires property_key"))?,
            )?;
            let p_path = sql.bind(SqlBind::TextList(path));
            let expr = format!("(r.properties #>> {p_path}::text[])");
            match op {
                "gt" | "gte" | "lt" | "lte" => {
                    let n = req_f64(val, field)?;
                    let p_val = sql.bind(SqlBind::Float(n));
                    let cmp = match op {
                        "gt" => ">",
                        "gte" => ">=",
                        "lt" => "<",
                        _ => "<=",
                    };
                    Ok(format!(
                        "({expr} ~ '^-?[0-9]+(\\.[0-9]+)?$' AND ({expr})::double precision {cmp} {p_val}::double precision)"
                    ))
                }
                "eq" | "neq" => match val {
                    Some(Value::Bool(b)) => {
                        let p_val = sql.bind(SqlBind::Text(b.to_string()));
                        let cmp = if op == "eq" { "=" } else { "<>" };
                        Ok(format!(
                            "lower(coalesce({expr}, '')) {cmp} lower({p_val}::text)"
                        ))
                    }
                    Some(Value::Number(n)) => {
                        let p_val = sql.bind(SqlBind::Text(n.to_string()));
                        let cmp = if op == "eq" { "=" } else { "<>" };
                        Ok(format!(
                            "lower(coalesce({expr}, '')) {cmp} lower({p_val}::text)"
                        ))
                    }
                    _ => compile_text_op(sql, &expr, op, val, vals, field),
                },
                _ => compile_text_op(sql, &expr, op, val, vals, field),
            }
        }
        "has_suppressed_contact" => {
            compile_bool_op(sql, "r.has_suppressed_contact", op, val, field)
        }
        "has_missing_email_contact" => {
            compile_bool_op(sql, "r.has_missing_email_contact", op, val, field)
        }
        "has_twenty_details" => compile_bool_op(
            sql,
            "(r.twenty_imported OR r.twenty_detail_items > 0 OR r.twenty_record_event_items > 0)",
            op,
            val,
            field,
        ),
        "twenty_history_count" => compile_int_op(
            sql,
            "(r.twenty_detail_items + r.twenty_record_event_items)",
            op,
            val,
            field,
        ),
        "activity_in_window" => {
            let win = node
                .window
                .as_ref()
                .ok_or_else(|| anyhow!("activity_in_window predicate requires window"))?;
            let (range, kinds, _) = resolve_activity_window(win, now)?;
            let exists = compile_record_activity_exists(sql, &range, &kinds, include_simulated);
            let want = match op {
                "exists" => true,
                "not_exists" => false,
                "eq" => req_bool(val, field)?,
                "neq" => !req_bool(val, field)?,
                _ => bail!("Unsupported operator '{op}' for activity_in_window"),
            };
            Ok(if want {
                exists
            } else {
                format!("NOT {exists}")
            })
        }
        "created_at" => compile_ts_op(sql, "r.created_at", op, val, field),
        "updated_at" => compile_ts_op(sql, "r.updated_at", op, val, field),
        "last_activity_at" => compile_ts_op(sql, "r.last_activity_at", op, val, field),
        _ => bail!("Unknown record filter field: {field}"),
    }
}

// ============================================================================
// Tool 1: contact_filter
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ContactFilterInput {
    #[serde(rename = "where")]
    predicate: Option<PredicateNode>,
    query: Option<String>,
    missing_email: Option<bool>,
    suppressed: Option<bool>,
    company_domain: Option<String>,
    activity_window: Option<ActivityWindowInput>,
    include_simulated: Option<bool>,
    include_history_counts: Option<bool>,
    include_total: Option<bool>,
    sort_by: Option<String>,
    sort_dir: Option<String>,
    offset: Option<i64>,
    limit: Option<i64>,
}

async fn run_contact_filter(
    t: &mut PgConnection,
    w: Uuid,
    input: &ContactFilterInput,
    now: DateTime<Utc>,
) -> Result<Value> {
    let limit = input.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let offset = input.offset.unwrap_or(0).clamp(0, MAX_OFFSET);
    let include_simulated = input.include_simulated.unwrap_or(false);
    let include_history = input.include_history_counts.unwrap_or(true);
    let include_total = input.include_total.unwrap_or(true);
    let desc = match input.sort_dir.as_deref() {
        None | Some("desc") => true,
        Some("asc") => false,
        Some(other) => bail!("Invalid sort_dir: {other}"),
    };
    let dir = if desc {
        "DESC NULLS LAST"
    } else {
        "ASC NULLS LAST"
    };
    let order_expr = match input.sort_by.as_deref().unwrap_or("updated_at") {
        "updated_at" => format!("c.updated_at {dir}, c.id ASC"),
        "name" => format!("lower(c.name) {dir}, c.id ASC"),
        "email" => format!("lower(c.email) {dir}, c.id ASC"),
        "company" => format!("lower(c.company) {dir}, c.id ASC"),
        "last_activity_at" => format!("c.last_activity_at {dir}, c.id ASC"),
        "history_count" => format!("c.history_count {dir}, c.id ASC"),
        "id" => format!("c.id {}", if desc { "DESC" } else { "ASC" }),
        other => bail!("Invalid sort_by: {other}"),
    };

    let comp_domains = record_domains_subquery("comp");
    let tw_events = twenty_events_cte("TRUE");
    let tw_records = twenty_records_cte();

    let mut sql = SqlBuilder::new(w);
    let p_sim = sql.bind(SqlBind::Bool(include_simulated));
    sql.push(&format!(
        r#"WITH tw_ev AS ({tw_events}),
ev_by_contact AS (
    SELECT
        e.contact_id,
        count(*) FILTER (WHERE NOT e.is_twenty AND (NOT e.is_simulated OR {p_sim}::boolean))::bigint AS native_events_count,
        count(*) FILTER (WHERE NOT e.is_twenty AND NOT e.is_simulated AND e.kind = 'message.inbound')::bigint AS native_replies_count,
        count(*) FILTER (WHERE NOT e.is_twenty AND e.is_simulated AND e.kind = 'message.inbound')::bigint AS simulated_replies_count,
        count(*) FILTER (WHERE e.is_twenty)::bigint AS twenty_events_count,
        coalesce(sum(e.tw_items), 0)::bigint AS twenty_event_items,
        coalesce(sum(e.tw_outbound), 0)::bigint AS twenty_event_outbound,
        coalesce(sum(e.tw_replies), 0)::bigint AS twenty_event_replies,
        max(e.occurred_at) FILTER (WHERE NOT e.is_simulated OR {p_sim}::boolean) AS last_event_at
    FROM tw_ev e
    WHERE e.contact_id IS NOT NULL
    GROUP BY e.contact_id
),
tw_rec AS ({tw_records}),
rec_by_contact AS (
    SELECT
        rc.contact_id,
        count(*)::bigint AS records_count,
        count(*) FILTER (WHERE tr.is_twenty)::bigint AS twenty_records_count,
        coalesce(sum(tr.tw_items), 0)::bigint AS twenty_record_items,
        coalesce(sum(tr.tw_outbound), 0)::bigint AS twenty_record_outbound,
        coalesce(sum(tr.tw_replies), 0)::bigint AS twenty_record_replies
    FROM record_contacts rc
    JOIN tw_rec tr ON tr.id = rc.record_id
    WHERE rc.workspace_id = $1
    GROUP BY rc.contact_id
),
act_by_contact AS (
    SELECT
        a.contact_id,
        count(*) FILTER (WHERE {p_sim}::boolean OR a.status NOT IN ('simulated', 'simulated_accepted'))::bigint AS actions_count,
        count(*) FILTER (WHERE a.status IN ('accepted', 'delivered'))::bigint AS live_outbound_actions_count,
        count(*) FILTER (WHERE a.status IN ('simulated', 'simulated_accepted'))::bigint AS simulated_outbound_actions_count,
        max(a.created_at) FILTER (
            WHERE a.status IN ('accepted', 'delivered')
               OR ({p_sim}::boolean AND a.status IN ('simulated', 'simulated_accepted'))
        ) AS last_action_at
    FROM actions a
    WHERE a.workspace_id = $1
    GROUP BY a.contact_id
),
bd_by_contact AS (
    SELECT
        bd.contact_id,
        count(*) FILTER (WHERE bd.status IN ('dispatching', 'accepted', 'delivered', 'bounced', 'complained', 'unsubscribed', 'unknown'))::bigint AS broadcasts_count,
        max(coalesce(bd.sent_at, bd.created_at)) AS last_broadcast_at
    FROM broadcast_deliveries bd
    WHERE bd.workspace_id = $1
    GROUP BY bd.contact_id
),
li_by_contact AS (
    SELECT
        li.contact_id,
        count(*)::bigint AS linkedin_count,
        max(coalesce(li.accepted_at, li.sent_at, li.prepared_at)) AS last_linkedin_at
    FROM linkedin_invitations li
    WHERE li.workspace_id = $1
    GROUP BY li.contact_id
),
grd_by_contact AS (
    SELECT
        dg.contact_id,
        bool_or(dg.reason = 'opt_out') AS has_opt_out_guard,
        bool_or(dg.reason = 'bounce') AS has_bounce_guard,
        bool_or(dg.reason = 'reply') AS has_reply_guard
    FROM dispatch_guards dg
    WHERE dg.workspace_id = $1 AND dg.active
    GROUP BY dg.contact_id
),
sub_by_contact AS (
    SELECT
        s.contact_id,
        array_agg(lower(s.topic) ORDER BY lower(s.topic)) AS topics
    FROM subscriptions s
    WHERE s.workspace_id = $1 AND s.subscribed
    GROUP BY s.contact_id
),
addr_by_contact AS (
    SELECT
        ca.contact_id,
        array_agg(DISTINCT ca.channel ORDER BY ca.channel) AS extra_channels
    FROM contact_addresses ca
    WHERE ca.workspace_id = $1 AND btrim(ca.address) <> ''
    GROUP BY ca.contact_id
),
comp_domains AS (
    SELECT comp.id AS company_id, d.domain
    FROM records comp
    CROSS JOIN LATERAL ({comp_domains}) d
    WHERE comp.workspace_id = $1 AND comp.kind = 'company'
),
contact_companies AS (
    SELECT DISTINCT rc.contact_id, comp.id AS company_id
    FROM record_contacts rc
    JOIN records lr ON lr.workspace_id = rc.workspace_id AND lr.id = rc.record_id
    JOIN records comp ON comp.workspace_id = lr.workspace_id
        AND comp.kind = 'company'
        AND (comp.id = lr.id OR comp.id = lr.parent_id)
    WHERE rc.workspace_id = $1
),
dom_by_contact AS (
    SELECT
        cc.contact_id,
        true AS has_company,
        coalesce(array_agg(DISTINCT cd.domain ORDER BY cd.domain) FILTER (WHERE cd.domain IS NOT NULL), ARRAY[]::text[]) AS domains
    FROM contact_companies cc
    LEFT JOIN comp_domains cd ON cd.company_id = cc.company_id
    GROUP BY cc.contact_id
),
ses_by_contact AS (
    SELECT DISTINCT ON (ss.contact_id) ss.contact_id, ss.reason, ss.updated_at
    FROM ses_suppressions ss
    WHERE ss.workspace_id = $1 AND ss.contact_id IS NOT NULL
    ORDER BY ss.contact_id, ss.updated_at DESC
),
ses_by_email AS (
    SELECT DISTINCT ON (ss.email) ss.email, ss.reason, ss.updated_at
    FROM ses_suppressions ss
    WHERE ss.workspace_id = $1
    ORDER BY ss.email, ss.updated_at DESC
),
contact_base AS (
    SELECT
        c.id,
        c.name,
        c.email,
        c.company,
        c.notes,
        c.suppressed,
        c.version,
        c.updated_at,
        ({MISSING_EMAIL_SQL}) AS missing_email,
        CASE WHEN NOT ({MISSING_EMAIL_SQL})
            THEN lower(split_part(btrim(c.email), '@', 2))
            ELSE NULL
        END AS email_domain,
        coalesce(dom.domains, ARRAY[]::text[]) AS company_domains,
        coalesce(dom.has_company, false) AS has_linked_company,
        CASE
            WHEN NOT ({MISSING_EMAIL_SQL})
            THEN array_prepend('email'::text, coalesce(addr.extra_channels, ARRAY[]::text[]))
            ELSE coalesce(addr.extra_channels, ARRAY[]::text[])
        END AS channels,
        coalesce(sub.topics, ARRAY[]::text[]) AS topics,
        (ses_c.contact_id IS NOT NULL OR ses_e.email IS NOT NULL) AS has_ses_suppression,
        CASE
            WHEN ses_c.updated_at IS NOT NULL AND (ses_e.updated_at IS NULL OR ses_c.updated_at >= ses_e.updated_at)
            THEN ses_c.reason
            ELSE coalesce(ses_e.reason, '')
        END AS ses_reason,
        coalesce(grd.has_opt_out_guard, false) AS has_opt_out_guard,
        coalesce(grd.has_bounce_guard, false) AS has_bounce_guard,
        coalesce(grd.has_reply_guard, false) AS has_reply_guard,
        coalesce(act.actions_count, 0)::bigint AS actions_count,
        coalesce(act.live_outbound_actions_count, 0)::bigint AS live_outbound_actions_count,
        coalesce(act.simulated_outbound_actions_count, 0)::bigint AS simulated_outbound_actions_count,
        (coalesce(act.live_outbound_actions_count, 0) + CASE WHEN {p_sim}::boolean THEN coalesce(act.simulated_outbound_actions_count, 0) ELSE 0::bigint END)::bigint AS outbound_actions_count,
        coalesce(bd.broadcasts_count, 0)::bigint AS broadcasts_count,
        coalesce(li.linkedin_count, 0)::bigint AS linkedin_count,
        coalesce(ev.native_events_count, 0)::bigint AS native_events_count,
        coalesce(ev.native_replies_count, 0)::bigint AS native_replies_count,
        coalesce(ev.simulated_replies_count, 0)::bigint AS simulated_replies_count,
        coalesce(ev.twenty_events_count, 0)::bigint AS twenty_events_count,
        coalesce(ev.twenty_event_items, 0)::bigint AS twenty_event_items,
        coalesce(ev.twenty_event_outbound, 0)::bigint AS twenty_event_outbound,
        coalesce(ev.twenty_event_replies, 0)::bigint AS twenty_event_replies,
        coalesce(rec.records_count, 0)::bigint AS records_count,
        coalesce(rec.twenty_records_count, 0)::bigint AS twenty_records_count,
        coalesce(rec.twenty_record_items, 0)::bigint AS twenty_record_items,
        coalesce(rec.twenty_record_outbound, 0)::bigint AS twenty_record_outbound,
        coalesce(rec.twenty_record_replies, 0)::bigint AS twenty_record_replies,
        GREATEST(act.last_action_at, bd.last_broadcast_at, li.last_linkedin_at, ev.last_event_at) AS last_activity_at
    FROM contacts c
    LEFT JOIN dom_by_contact dom ON dom.contact_id = c.id
    LEFT JOIN addr_by_contact addr ON addr.contact_id = c.id
    LEFT JOIN sub_by_contact sub ON sub.contact_id = c.id
    LEFT JOIN ses_by_contact ses_c ON ses_c.contact_id = c.id
    LEFT JOIN ses_by_email ses_e ON ses_e.email = lower(btrim(c.email))
    LEFT JOIN grd_by_contact grd ON grd.contact_id = c.id
    LEFT JOIN act_by_contact act ON act.contact_id = c.id
    LEFT JOIN bd_by_contact bd ON bd.contact_id = c.id
    LEFT JOIN li_by_contact li ON li.contact_id = c.id
    LEFT JOIN ev_by_contact ev ON ev.contact_id = c.id
    LEFT JOIN rec_by_contact rec ON rec.contact_id = c.id
    WHERE c.workspace_id = $1
),
enriched AS (
    SELECT
        b.*,
        (b.twenty_event_items + b.twenty_record_items)::bigint AS twenty_history_count,
        (b.outbound_actions_count + b.broadcasts_count + b.twenty_event_outbound + b.twenty_record_outbound)::bigint AS outbound_count,
        (b.native_replies_count + CASE WHEN {p_sim}::boolean THEN b.simulated_replies_count ELSE 0::bigint END + b.twenty_event_replies + b.twenty_record_replies)::bigint AS reply_count,
        (b.actions_count + b.broadcasts_count + b.linkedin_count + b.native_events_count + b.twenty_event_items + b.twenty_record_items)::bigint AS history_count
    FROM contact_base b
),
filtered AS (
    SELECT c.* FROM enriched c WHERE TRUE"#
    ));

    let mut clauses = Vec::new();
    if let Some(q) = input
        .query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        ensure!(q.len() <= 200 && !q.contains('\0'), "Invalid query");
        let p = sql.bind(SqlBind::Text(q.to_ascii_lowercase()));
        clauses.push(format!(
            "strpos(lower(c.name || ' ' || c.email || ' ' || c.company || ' ' || c.notes), {p}::text) > 0"
        ));
    }
    if let Some(miss) = input.missing_email {
        let p = sql.bind(SqlBind::Bool(miss));
        clauses.push(format!("c.missing_email = {p}::boolean"));
    }
    if let Some(sup) = input.suppressed {
        let p = sql.bind(SqlBind::Bool(sup));
        clauses.push(format!("c.suppressed = {p}::boolean"));
    }
    if let Some(dom) = input.company_domain.as_deref() {
        let norm = normalize_domain(dom)?;
        let p = sql.bind(SqlBind::Text(norm));
        clauses.push(format!("{p}::text = ANY(c.company_domains)"));
    }
    if let Some(win) = &input.activity_window {
        let (range, kinds, has_activity) = resolve_activity_window(win, now)?;
        let exists = compile_contact_activity_exists(&mut sql, &range, &kinds, include_simulated);
        clauses.push(if has_activity {
            exists
        } else {
            format!("NOT {exists}")
        });
    }
    if let Some(tree) = &input.predicate {
        let mut seen = 0usize;
        let expr = compile_tree(tree, &mut sql, 0, &mut seen, &|leaf, b| {
            compile_contact_leaf(leaf, b, now, include_simulated)
        })?;
        clauses.push(expr);
    }
    for clause in clauses {
        sql.push(" AND (");
        sql.push(&clause);
        sql.push(")");
    }

    let p_limit = sql.bind(SqlBind::Int(limit));
    let p_offset = sql.bind(SqlBind::Int(offset));
    let history_json = if include_history {
        r#", 'history', jsonb_build_object(
            'total', c.history_count,
            'actions', c.actions_count,
            'broadcasts', c.broadcasts_count,
            'linkedin_invitations', c.linkedin_count,
            'native_events', c.native_events_count,
            'outbound', c.outbound_count,
            'simulated_outbound', c.simulated_outbound_actions_count,
            'replies', c.reply_count,
            'simulated_replies', c.simulated_replies_count,
            'records', c.records_count,
            'twenty_events', c.twenty_events_count,
            'twenty_detail_items', c.twenty_event_items,
            'twenty_record_items', c.twenty_record_items,
            'twenty_outbound', (c.twenty_event_outbound + c.twenty_record_outbound),
            'twenty_replies', (c.twenty_event_replies + c.twenty_record_replies),
            'twenty_total', c.twenty_history_count
        )"#
    } else {
        ""
    };
    let total_expr = if include_total {
        "(SELECT count(*)::bigint FROM filtered)"
    } else {
        "NULL::bigint"
    };

    sql.push(&format!(
        r#"
)
SELECT jsonb_build_object(
    'total', {total_expr},
    'contacts', coalesce((
        SELECT jsonb_agg(p.item ORDER BY p.ord)
        FROM (
            SELECT
                jsonb_build_object(
                    'id', c.id,
                    'name', c.name,
                    'email', c.email,
                    'missing_email', c.missing_email,
                    'email_domain', c.email_domain,
                    'company', c.company,
                    'suppressed', c.suppressed,
                    'version', c.version,
                    'updated_at', c.updated_at,
                    'company_domains', to_jsonb(c.company_domains),
                    'channels', to_jsonb(c.channels),
                    'topics', to_jsonb(c.topics),
                    'suppression_reasons', to_jsonb(array_remove(ARRAY[
                        CASE WHEN c.suppressed THEN 'contact_suppressed' END,
                        CASE WHEN c.has_opt_out_guard THEN 'opt_out_guard' END,
                        CASE WHEN c.has_bounce_guard THEN 'bounce_guard' END,
                        CASE WHEN c.has_ses_suppression THEN 'ses_' || coalesce(nullif(c.ses_reason, ''), 'suppressed') END
                    ], NULL)),
                    'last_activity_at', c.last_activity_at
                    {history_json}
                ) AS item,
                row_number() OVER (ORDER BY {order_expr}) AS ord
            FROM filtered c
            ORDER BY {order_expr}
            LIMIT {p_limit}::bigint OFFSET {p_offset}::bigint
        ) p
    ), '[]'::jsonb)
)"#
    ));

    let raw = sql.fetch_one_json(t).await?;
    let contacts = raw["contacts"].as_array().cloned().unwrap_or_default();
    let total = raw["total"].as_i64();
    let returned = contacts.len() as i64;
    let has_more = match total {
        Some(tot) => offset + returned < tot,
        None => returned == limit,
    };
    Ok(json!({
        "total": total,
        "offset": offset,
        "limit": limit,
        "has_more": has_more,
        "next_offset": if has_more { json!(offset + returned) } else { Value::Null },
        "contacts": contacts,
    }))
}

// ============================================================================
// Tool 2: record_filter
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordFilterInput {
    #[serde(rename = "where")]
    predicate: Option<PredicateNode>,
    kind: Option<String>,
    stage: Option<String>,
    query: Option<String>,
    company_domain: Option<String>,
    parent_id: Option<String>,
    contact_id: Option<String>,
    activity_window: Option<ActivityWindowInput>,
    include_simulated: Option<bool>,
    include_total: Option<bool>,
    sort_by: Option<String>,
    sort_dir: Option<String>,
    offset: Option<i64>,
    limit: Option<i64>,
}

async fn run_record_filter(
    t: &mut PgConnection,
    w: Uuid,
    input: &RecordFilterInput,
    now: DateTime<Utc>,
) -> Result<Value> {
    let limit = input.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let offset = input.offset.unwrap_or(0).clamp(0, MAX_OFFSET);
    let include_simulated = input.include_simulated.unwrap_or(false);
    let include_total = input.include_total.unwrap_or(true);
    let desc = match input.sort_dir.as_deref() {
        None | Some("desc") => true,
        Some("asc") => false,
        Some(other) => bail!("Invalid sort_dir: {other}"),
    };
    let dir = if desc {
        "DESC NULLS LAST"
    } else {
        "ASC NULLS LAST"
    };
    let order_expr = match input.sort_by.as_deref().unwrap_or("updated_at") {
        "updated_at" => format!("r.updated_at {dir}, r.id ASC"),
        "created_at" => format!("r.created_at {dir}, r.id ASC"),
        "title" => format!("lower(r.title) {dir}, r.id ASC"),
        "stage" => format!("lower(r.stage) {dir}, r.id ASC"),
        "kind" => format!("r.kind {dir}, r.id ASC"),
        "amount" => format!("r.amount {dir}, r.id ASC"),
        "contact_count" => format!("r.contact_count {dir}, r.id ASC"),
        "id" => format!("r.id {}", if desc { "DESC" } else { "ASC" }),
        other => bail!("Invalid sort_by: {other}"),
    };

    let amount_sql = deal_amount_sql("r");
    let tw_records = twenty_records_cte();
    let rec_dom_ctes = record_company_domains_ctes();
    let tw_ev_pred = twenty_event_predicate("e");
    let sim_ev_pred = simulated_event_predicate("e");
    let ev_occ = event_occurred_at_sql("e");

    let mut sql = SqlBuilder::new(w);
    let p_sim = sql.bind(SqlBind::Bool(include_simulated));
    let ev_by_rec = record_events_agg_cte(&p_sim);
    sql.push(&format!(
        r#"WITH tw_rec AS ({tw_records}),
ev_by_record AS ({ev_by_rec}),
{rec_dom_ctes},
contact_last_ev AS (
    SELECT e.contact_id, max({ev_occ}) AS last_at
    FROM events e
    WHERE e.workspace_id = $1 AND e.contact_id IS NOT NULL
      AND ({p_sim}::boolean OR ({tw_ev_pred}) OR NOT ({sim_ev_pred}))
    GROUP BY e.contact_id
),
contact_last_act AS (
    SELECT a.contact_id, max(a.created_at) AS last_at
    FROM actions a
    WHERE a.workspace_id = $1
      AND (a.status IN ('accepted', 'delivered') OR ({p_sim}::boolean AND a.status IN ('simulated', 'simulated_accepted')))
    GROUP BY a.contact_id
),
cs_by_record AS (
    SELECT
        rc.record_id,
        bool_or(c.suppressed) AS has_suppressed_contact,
        bool_or({MISSING_EMAIL_SQL}) AS has_missing_email_contact,
        max(GREATEST(cle.last_at, cla.last_at)) AS last_contact_activity_at
    FROM record_contacts rc
    JOIN contacts c ON c.workspace_id = rc.workspace_id AND c.id = rc.contact_id
    LEFT JOIN contact_last_ev cle ON cle.contact_id = c.id
    LEFT JOIN contact_last_act cla ON cla.contact_id = c.id
    WHERE rc.workspace_id = $1
    GROUP BY rc.record_id
),
record_base AS (
    SELECT
        r.id,
        r.kind,
        r.title,
        r.stage,
        r.notes,
        r.parent_id,
        pr.title AS parent_title,
        pr.kind AS parent_kind,
        r.properties,
        r.version,
        r.created_at,
        r.updated_at,
        r.contact_ids,
        cardinality(r.contact_ids)::bigint AS contact_count,
        ({amount_sql}) AS amount,
        tr.is_twenty AS twenty_imported,
        tr.tw_items AS twenty_detail_items,
        coalesce(dom.domains, ARRAY[]::text[]) AS company_domains,
        coalesce(cs.has_suppressed_contact, false) AS has_suppressed_contact,
        coalesce(cs.has_missing_email_contact, false) AS has_missing_email_contact,
        coalesce(ev.native_events, 0)::bigint AS record_events_count,
        coalesce(ev.twenty_events, 0)::bigint AS twenty_record_events,
        coalesce(ev.twenty_event_items, 0)::bigint AS twenty_record_event_items,
        GREATEST(r.updated_at, ev.last_event_at, cs.last_contact_activity_at) AS last_activity_at
    FROM record_details r
    JOIN tw_rec tr ON tr.id = r.id
    LEFT JOIN records pr ON pr.workspace_id = r.workspace_id AND pr.id = r.parent_id
    LEFT JOIN rec_domains dom ON dom.record_id = r.id
    LEFT JOIN cs_by_record cs ON cs.record_id = r.id
    LEFT JOIN ev_by_record ev ON ev.rid = r.id::text
    WHERE r.workspace_id = $1
),
filtered AS (
    SELECT r.* FROM record_base r WHERE TRUE"#
    ));

    let mut clauses = Vec::new();
    if let Some(kind) = input.kind.as_deref() {
        let k = kind.trim().to_ascii_lowercase();
        ensure!(
            RECORD_KINDS.contains(&k.as_str()),
            "Unknown record kind: {kind}"
        );
        let p = sql.bind(SqlBind::Text(k));
        clauses.push(format!("r.kind = {p}::text"));
    }
    if let Some(stage) = input
        .stage
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        ensure!(stage.len() <= 120 && !stage.contains('\0'), "Invalid stage");
        let p = sql.bind(SqlBind::Text(stage.to_ascii_lowercase()));
        clauses.push(format!("lower(r.stage) = {p}::text"));
    }
    if let Some(q) = input
        .query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        ensure!(q.len() <= 200 && !q.contains('\0'), "Invalid query");
        let p = sql.bind(SqlBind::Text(q.to_ascii_lowercase()));
        clauses.push(format!(
            "strpos(lower(r.title || ' ' || r.stage || ' ' || r.notes), {p}::text) > 0"
        ));
    }
    if let Some(dom) = input.company_domain.as_deref() {
        let norm = normalize_domain(dom)?;
        let p = sql.bind(SqlBind::Text(norm));
        clauses.push(format!("{p}::text = ANY(r.company_domains)"));
    }
    if let Some(pid) = input.parent_id.as_deref() {
        let id: Uuid = pid
            .trim()
            .parse()
            .map_err(|_| anyhow!("Invalid parent_id"))?;
        let p = sql.bind(SqlBind::Uuid(id));
        clauses.push(format!("r.parent_id = {p}::uuid"));
    }
    if let Some(cid) = input.contact_id.as_deref() {
        let id: Uuid = cid
            .trim()
            .parse()
            .map_err(|_| anyhow!("Invalid contact_id"))?;
        let p = sql.bind(SqlBind::Uuid(id));
        clauses.push(format!("{p}::uuid = ANY(r.contact_ids)"));
    }
    if let Some(win) = &input.activity_window {
        let (range, kinds, has_activity) = resolve_activity_window(win, now)?;
        let exists = compile_record_activity_exists(&mut sql, &range, &kinds, include_simulated);
        clauses.push(if has_activity {
            exists
        } else {
            format!("NOT {exists}")
        });
    }
    if let Some(tree) = &input.predicate {
        let mut seen = 0usize;
        let expr = compile_tree(tree, &mut sql, 0, &mut seen, &|leaf, b| {
            compile_record_leaf(leaf, b, now, include_simulated)
        })?;
        clauses.push(expr);
    }
    for clause in clauses {
        sql.push(" AND (");
        sql.push(&clause);
        sql.push(")");
    }

    let p_limit = sql.bind(SqlBind::Int(limit));
    let p_offset = sql.bind(SqlBind::Int(offset));
    let total_expr = if include_total {
        "(SELECT count(*)::bigint FROM filtered)"
    } else {
        "NULL::bigint"
    };

    sql.push(&format!(
        r#"
)
SELECT jsonb_build_object(
    'total', {total_expr},
    'records', coalesce((
        SELECT jsonb_agg(p.item ORDER BY p.ord)
        FROM (
            SELECT
                jsonb_build_object(
                    'id', r.id,
                    'kind', r.kind,
                    'title', r.title,
                    'stage', r.stage,
                    'notes', r.notes,
                    'parent_id', r.parent_id,
                    'parent_title', r.parent_title,
                    'parent_kind', r.parent_kind,
                    'properties', r.properties,
                    'version', r.version,
                    'created_at', r.created_at,
                    'updated_at', r.updated_at,
                    'contact_ids', to_jsonb(r.contact_ids),
                    'contact_count', r.contact_count,
                    'amount', r.amount,
                    'company_domains', to_jsonb(r.company_domains),
                    'has_suppressed_contact', r.has_suppressed_contact,
                    'has_missing_email_contact', r.has_missing_email_contact,
                    'last_activity_at', r.last_activity_at,
                    'history', jsonb_build_object(
                        'native_events', r.record_events_count,
                        'twenty_imported', r.twenty_imported,
                        'twenty_detail_items', r.twenty_detail_items,
                        'twenty_events', r.twenty_record_events,
                        'twenty_event_items', r.twenty_record_event_items,
                        'total', (r.record_events_count + r.twenty_detail_items + r.twenty_record_event_items)
                    )
                ) AS item,
                row_number() OVER (ORDER BY {order_expr}) AS ord
            FROM filtered r
            ORDER BY {order_expr}
            LIMIT {p_limit}::bigint OFFSET {p_offset}::bigint
        ) p
    ), '[]'::jsonb)
)"#
    ));

    let raw = sql.fetch_one_json(t).await?;
    let records = raw["records"].as_array().cloned().unwrap_or_default();
    let total = raw["total"].as_i64();
    let returned = records.len() as i64;
    let has_more = match total {
        Some(tot) => offset + returned < tot,
        None => returned == limit,
    };
    Ok(json!({
        "total": total,
        "offset": offset,
        "limit": limit,
        "has_more": has_more,
        "next_offset": if has_more { json!(offset + returned) } else { Value::Null },
        "records": records,
    }))
}

// ============================================================================
// Tool 3: report_funnel
// ============================================================================

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FunnelReportInput {
    date_range: Option<DateRangeInput>,
    campaign_id: Option<String>,
    audience_id: Option<String>,
    channel: Option<String>,
    company_domain: Option<String>,
    include_simulated: Option<bool>,
    include_twenty_history: Option<bool>,
}

async fn run_funnel_report(
    t: &mut PgConnection,
    w: Uuid,
    input: &FunnelReportInput,
    now: DateTime<Utc>,
) -> Result<Value> {
    let range = resolve_date_range(input.date_range.as_ref(), now)?;
    let campaign_id = input
        .campaign_id
        .as_deref()
        .map(|s| {
            s.trim()
                .parse::<Uuid>()
                .map_err(|_| anyhow!("Invalid campaign_id"))
        })
        .transpose()?;
    let audience_id = input
        .audience_id
        .as_deref()
        .map(|s| {
            s.trim()
                .parse::<Uuid>()
                .map_err(|_| anyhow!("Invalid audience_id"))
        })
        .transpose()?;
    let channel = input
        .channel
        .as_deref()
        .map(|s| {
            let k = s.trim().to_ascii_lowercase();
            ensure!(CHANNELS.contains(&k.as_str()), "Unknown channel: {s}");
            Ok(k)
        })
        .transpose()?;
    let company_domain = input
        .company_domain
        .as_deref()
        .map(normalize_domain)
        .transpose()?;
    let include_simulated = input.include_simulated.unwrap_or(false);
    let include_twenty = input.include_twenty_history.unwrap_or(true);
    let date_bounded = range.from.is_some() || range.to.is_some();
    let tw_rec_date_ok = !date_bounded && channel.is_none();

    let comp_domains = record_domains_subquery("comp");
    let tw_records = twenty_records_cte();

    let mut sql = SqlBuilder::new(w);
    let ev_date = ts_window_clause(&mut sql, "tp.occurred_at", &range);
    let act_date = ts_window_clause(&mut sql, "h.created_at", &range);
    let bd_date = ts_window_clause(&mut sql, "coalesce(bd.sent_at, bd.created_at)", &range);
    let rec_date = ts_window_clause(&mut sql, "r.created_at", &range);
    let tw_events = twenty_events_cte(&ev_date);

    let mut contact_scope = String::new();
    if let Some(aid) = audience_id {
        let p = sql.bind(SqlBind::Uuid(aid));
        contact_scope.push_str(&format!(
            " AND EXISTS(SELECT 1 FROM audience_members am WHERE am.workspace_id = $1 AND am.audience_id = {p}::uuid AND am.contact_id = c.id AND am.active)"
        ));
    }
    if let Some(cid) = campaign_id {
        let p = sql.bind(SqlBind::Uuid(cid));
        contact_scope.push_str(&format!(
            " AND (EXISTS(SELECT 1 FROM outreach_plans op WHERE op.workspace_id = $1 AND op.campaign_id = {p}::uuid AND op.contact_id = c.id) \
                   OR EXISTS(SELECT 1 FROM campaigns camp JOIN audience_members am ON am.workspace_id = camp.workspace_id AND am.audience_id = camp.audience_id \
                             WHERE camp.workspace_id = $1 AND camp.id = {p}::uuid AND am.contact_id = c.id AND am.active))"
        ));
    }
    if let Some(dom) = &company_domain {
        let p = sql.bind(SqlBind::Text(dom.clone()));
        contact_scope.push_str(&format!(
            " AND EXISTS(SELECT 1 FROM record_contacts rc \
                JOIN records lr ON lr.workspace_id = rc.workspace_id AND lr.id = rc.record_id \
                JOIN records comp ON comp.workspace_id = lr.workspace_id AND comp.kind = 'company' AND (comp.id = lr.id OR comp.id = lr.parent_id) \
                CROSS JOIN LATERAL ({comp_domains}) d \
                WHERE rc.workspace_id = $1 AND rc.contact_id = c.id AND d.domain = {p}::text)"
        ));
    }

    let plan_camp_clause = if let Some(cid) = campaign_id {
        let p = sql.bind(SqlBind::Uuid(cid));
        format!(" AND p.campaign_id = {p}::uuid")
    } else {
        String::new()
    };
    let dh_camp_clause = if let Some(cid) = campaign_id {
        let p = sql.bind(SqlBind::Uuid(cid));
        format!(" AND h.campaign_id = {p}::uuid")
    } else {
        String::new()
    };
    let dh_chan_clause = if let Some(ch) = &channel {
        let p = sql.bind(SqlBind::Text(ch.clone()));
        format!(" AND h.channel = {p}::text")
    } else {
        String::new()
    };
    let rep_chan_cond = if let Some(ch) = &channel {
        let p = sql.bind(SqlBind::Text(ch.clone()));
        format!("lower(coalesce(nullif(e.detail->>'channel', ''), 'email')) = {p}::text")
    } else {
        "TRUE".to_owned()
    };
    let allow_broadcast = campaign_id.is_none() && channel.as_deref().is_none_or(|c| c == "email");
    let bd_allow_clause = if allow_broadcast { "TRUE" } else { "FALSE" };
    let include_unlinked_tw =
        campaign_id.is_none() && audience_id.is_none() && company_domain.is_none();
    let tw_ev_scope = if include_unlinked_tw {
        "e.contact_id IS NULL OR e.contact_id IN (SELECT id FROM scoped_contacts)"
    } else {
        "e.contact_id IN (SELECT id FROM scoped_contacts)"
    };
    let tw_rec_scope = if include_unlinked_tw {
        "NOT EXISTS(SELECT 1 FROM record_contacts rc WHERE rc.workspace_id = $1 AND rc.record_id = tr.id) OR EXISTS(SELECT 1 FROM record_contacts rc WHERE rc.workspace_id = $1 AND rc.record_id = tr.id AND rc.contact_id IN (SELECT id FROM scoped_contacts))"
    } else {
        "EXISTS(SELECT 1 FROM record_contacts rc WHERE rc.workspace_id = $1 AND rc.record_id = tr.id AND rc.contact_id IN (SELECT id FROM scoped_contacts))"
    };
    let p_sim = sql.bind(SqlBind::Bool(include_simulated));
    let p_tw = sql.bind(SqlBind::Bool(include_twenty));
    let p_tw_rec_ok = sql.bind(SqlBind::Bool(tw_rec_date_ok));

    sql.push(&format!(
        r#"WITH opt_out_guards AS (
    SELECT DISTINCT dg.contact_id
    FROM dispatch_guards dg
    WHERE dg.workspace_id = $1 AND dg.active AND dg.reason = 'opt_out'
),
scoped_contacts AS (
    SELECT
        c.id,
        c.suppressed,
        ({MISSING_EMAIL_SQL}) AS missing_email,
        (oog.contact_id IS NOT NULL) AS has_opt_out_guard
    FROM contacts c
    LEFT JOIN opt_out_guards oog ON oog.contact_id = c.id
    WHERE c.workspace_id = $1 {contact_scope}
),
tw_ev AS ({tw_events}),
ev_by_contact AS (
    SELECT
        e.contact_id,
        bool_or(e.tw_outbound > 0 AND ({rep_chan_cond})) AS has_tw_outbound,
        bool_or(NOT e.is_twenty AND NOT e.is_simulated AND e.kind = 'message.inbound' AND ({rep_chan_cond})) AS has_native_reply,
        bool_or(NOT e.is_twenty AND e.is_simulated AND e.kind = 'message.inbound' AND ({rep_chan_cond})) AS has_sim_reply,
        bool_or(e.tw_replies > 0 AND ({rep_chan_cond})) AS has_tw_reply,
        bool_or(e.tw_meetings > 0) AS has_tw_meeting
    FROM tw_ev e
    WHERE e.contact_id IS NOT NULL
    GROUP BY e.contact_id
),
tw_rec AS ({tw_records}),
tw_rec_by_contact AS (
    SELECT
        rc.contact_id,
        bool_or(tr.tw_outbound > 0) AS has_tw_outbound,
        bool_or(tr.tw_replies > 0) AS has_tw_reply,
        bool_or(tr.tw_meetings > 0) AS has_tw_meeting
    FROM record_contacts rc
    JOIN tw_rec tr ON tr.id = rc.record_id
    WHERE {p_tw_rec_ok}::boolean AND rc.workspace_id = $1
    GROUP BY rc.contact_id
),
enrolled_contacts AS (
    SELECT DISTINCT am.contact_id
    FROM audience_members am
    WHERE am.workspace_id = $1 AND am.active
),
planned_contacts AS (
    SELECT DISTINCT p.contact_id
    FROM outreach_plans p
    WHERE p.workspace_id = $1 {plan_camp_clause}
),
approved_contacts AS (
    SELECT DISTINCT p.contact_id
    FROM plan_details p
    WHERE p.workspace_id = $1 AND p.approval = 'approved' {plan_camp_clause}
),
dh_by_contact AS (
    SELECT
        h.contact_id,
        bool_or(h.status IN ('accepted', 'delivered')) AS delivered_live,
        bool_or(h.status IN ('simulated', 'simulated_accepted')) AS delivered_sim
    FROM delivery_history h
    WHERE h.workspace_id = $1
      AND h.status IN ('accepted', 'delivered', 'simulated', 'simulated_accepted')
      {dh_camp_clause} {dh_chan_clause} AND {act_date}
    GROUP BY h.contact_id
),
bd_contacts AS (
    SELECT DISTINCT bd.contact_id
    FROM broadcast_deliveries bd
    WHERE {bd_allow_clause}
      AND bd.workspace_id = $1
      AND bd.status IN ('accepted', 'delivered', 'complained', 'unsubscribed')
      AND {bd_date}
),
rec_by_contact AS (
    SELECT
        rc.contact_id,
        bool_or(r.kind = 'meeting') AS has_meeting,
        bool_or(r.kind = 'deal') AS has_deal
    FROM record_contacts rc
    JOIN records r ON r.workspace_id = rc.workspace_id AND r.id = rc.record_id
    WHERE rc.workspace_id = $1 AND r.kind IN ('meeting', 'deal') AND {rec_date}
    GROUP BY rc.contact_id
),
per_contact AS (
    SELECT
        sc.id,
        sc.suppressed,
        sc.missing_email,
        (NOT sc.suppressed AND NOT sc.has_opt_out_guard) AS reachable,
        (ec.contact_id IS NOT NULL) AS enrolled,
        (pc.contact_id IS NOT NULL) AS planned,
        (ac.contact_id IS NOT NULL) AS approved,
        coalesce(dh.delivered_live, false) AS delivered_live,
        coalesce(dh.delivered_sim, false) AS delivered_sim,
        (bc.contact_id IS NOT NULL) AS delivered_broadcast,
        (coalesce(ev.has_tw_outbound, false) OR ({p_tw_rec_ok}::boolean AND coalesce(trc.has_tw_outbound, false))) AS twenty_outbound,
        coalesce(ev.has_native_reply, false) AS native_replied,
        coalesce(ev.has_sim_reply, false) AS simulated_replied,
        (coalesce(ev.has_tw_reply, false) OR ({p_tw_rec_ok}::boolean AND coalesce(trc.has_tw_reply, false))) AS twenty_replied,
        (
            coalesce(rc.has_meeting, false)
            OR ({p_tw}::boolean AND (
                coalesce(ev.has_tw_meeting, false)
                OR ({p_tw_rec_ok}::boolean AND coalesce(trc.has_tw_meeting, false))
            ))
        ) AS has_meeting,
        coalesce(rc.has_deal, false) AS has_deal
    FROM scoped_contacts sc
    LEFT JOIN enrolled_contacts ec ON ec.contact_id = sc.id
    LEFT JOIN planned_contacts pc ON pc.contact_id = sc.id
    LEFT JOIN approved_contacts ac ON ac.contact_id = sc.id
    LEFT JOIN dh_by_contact dh ON dh.contact_id = sc.id
    LEFT JOIN bd_contacts bc ON bc.contact_id = sc.id
    LEFT JOIN ev_by_contact ev ON ev.contact_id = sc.id
    LEFT JOIN tw_rec_by_contact trc ON trc.contact_id = sc.id
    LEFT JOIN rec_by_contact rc ON rc.contact_id = sc.id
),
tw_ev_totals AS (
    SELECT
        count(*) FILTER (WHERE e.is_twenty AND ({rep_chan_cond}))::bigint AS events,
        coalesce(sum(e.tw_items) FILTER (WHERE e.is_twenty AND ({rep_chan_cond})), 0)::bigint AS detail_items,
        coalesce(sum(e.tw_outbound) FILTER (WHERE e.is_twenty AND ({rep_chan_cond})), 0)::bigint AS ev_outbound,
        coalesce(sum(e.tw_replies) FILTER (WHERE e.is_twenty AND ({rep_chan_cond})), 0)::bigint AS ev_replies
    FROM tw_ev e
    WHERE {tw_ev_scope}
),
tw_rec_totals AS (
    SELECT
        coalesce(sum(tr.tw_items), 0)::bigint AS record_items,
        coalesce(sum(tr.tw_outbound), 0)::bigint AS rec_outbound,
        coalesce(sum(tr.tw_replies), 0)::bigint AS rec_replies
    FROM tw_rec tr
    WHERE {p_tw_rec_ok}::boolean AND tr.is_twenty AND ({tw_rec_scope})
),
tw_totals AS (
    SELECT
        et.events,
        et.detail_items,
        et.ev_outbound,
        et.ev_replies,
        rt.record_items,
        rt.rec_outbound,
        rt.rec_replies
    FROM tw_ev_totals et
    CROSS JOIN tw_rec_totals rt
)
SELECT jsonb_build_object(
    'contacts_total', count(*)::bigint,
    'contacts_with_email', count(*) FILTER (WHERE NOT missing_email)::bigint,
    'contacts_reachable', count(*) FILTER (WHERE reachable)::bigint,
    'suppressed_contacts', count(*) FILTER (WHERE suppressed)::bigint,
    'missing_email_contacts', count(*) FILTER (WHERE missing_email)::bigint,
    'enrolled', count(*) FILTER (WHERE enrolled)::bigint,
    'planned', count(*) FILTER (WHERE planned)::bigint,
    'approved', count(*) FILTER (WHERE approved)::bigint,
    'delivered', count(*) FILTER (
        WHERE delivered_live
           OR delivered_broadcast
           OR ({p_sim}::boolean AND delivered_sim)
           OR ({p_tw}::boolean AND twenty_outbound)
    )::bigint,
    'delivered_live_contacts', count(*) FILTER (WHERE delivered_live)::bigint,
    'delivered_simulated_contacts', count(*) FILTER (WHERE delivered_sim)::bigint,
    'broadcast_delivered_contacts', count(*) FILTER (WHERE delivered_broadcast)::bigint,
    'twenty_outbound_contacts', count(*) FILTER (WHERE twenty_outbound)::bigint,
    'replied', count(*) FILTER (
        WHERE native_replied
           OR ({p_sim}::boolean AND simulated_replied)
           OR ({p_tw}::boolean AND twenty_replied)
    )::bigint,
    'native_replied_contacts', count(*) FILTER (WHERE native_replied)::bigint,
    'simulated_replied_contacts', count(*) FILTER (WHERE simulated_replied)::bigint,
    'twenty_replied_contacts', count(*) FILTER (WHERE twenty_replied)::bigint,
    'meeting', count(*) FILTER (WHERE has_meeting)::bigint,
    'deal', count(*) FILTER (WHERE has_deal)::bigint,
    'twenty_history', (
        SELECT jsonb_build_object(
            'events', tt.events,
            'detail_items', tt.detail_items,
            'record_items', tt.record_items,
            'outbound', tt.ev_outbound + tt.rec_outbound,
            'replies', tt.ev_replies + tt.rec_replies,
            'total', tt.detail_items + tt.record_items
        ) FROM tw_totals tt
    )
) FROM per_contact"#
    ));

    let row = sql.fetch_one_json(t).await?;
    let top = row["contacts_total"].as_i64().unwrap_or(0);
    let ordered = [
        (
            "contacts_total",
            row["contacts_total"].as_i64().unwrap_or(0),
        ),
        (
            "contacts_with_email",
            row["contacts_with_email"].as_i64().unwrap_or(0),
        ),
        (
            "contacts_reachable",
            row["contacts_reachable"].as_i64().unwrap_or(0),
        ),
        ("enrolled", row["enrolled"].as_i64().unwrap_or(0)),
        ("planned", row["planned"].as_i64().unwrap_or(0)),
        ("approved", row["approved"].as_i64().unwrap_or(0)),
        ("delivered", row["delivered"].as_i64().unwrap_or(0)),
        ("replied", row["replied"].as_i64().unwrap_or(0)),
        ("meeting", row["meeting"].as_i64().unwrap_or(0)),
        ("deal", row["deal"].as_i64().unwrap_or(0)),
    ];
    let mut stages = Vec::with_capacity(ordered.len());
    let mut prev: Option<i64> = None;
    for (stage, count) in ordered {
        stages.push(json!({
            "stage": stage,
            "count": count,
            "rate_from_previous": prev.map_or(json!(1.0), |p| rate(count, p)),
            "rate_from_top": rate(count, top),
        }));
        prev = Some(count);
    }

    Ok(json!({
        "scope": {
            "from": range.from,
            "to": range.to,
            "campaign_id": campaign_id,
            "audience_id": audience_id,
            "channel": channel,
            "company_domain": company_domain,
            "include_simulated": include_simulated,
            "include_twenty_history": include_twenty,
        },
        "stages": stages,
        "breakdown": {
            "suppressed_contacts": row["suppressed_contacts"],
            "missing_email_contacts": row["missing_email_contacts"],
            "delivered_live_contacts": row["delivered_live_contacts"],
            "delivered_simulated_contacts": row["delivered_simulated_contacts"],
            "broadcast_delivered_contacts": row["broadcast_delivered_contacts"],
            "twenty_outbound_contacts": row["twenty_outbound_contacts"],
            "native_replied_contacts": row["native_replied_contacts"],
            "simulated_replied_contacts": row["simulated_replied_contacts"],
            "twenty_replied_contacts": row["twenty_replied_contacts"],
            "twenty_history": row["twenty_history"],
        },
    }))
}

// ============================================================================
// Tool 4: report_delivery
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeliveryReportInput {
    date_range: Option<DateRangeInput>,
    channel: Option<String>,
    source: Option<String>,
    provider: Option<String>,
    campaign_id: Option<String>,
    sender_id: Option<String>,
    group_by: Option<String>,
    include_simulated: Option<bool>,
    include_twenty_history: Option<bool>,
    limit: Option<i64>,
}

async fn run_delivery_report(
    t: &mut PgConnection,
    w: Uuid,
    input: &DeliveryReportInput,
    now: DateTime<Utc>,
) -> Result<Value> {
    let range = resolve_date_range(input.date_range.as_ref(), now)?;
    let limit = input.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let include_simulated = input.include_simulated.unwrap_or(false);
    let include_twenty = input.include_twenty_history.unwrap_or(true);
    let date_bounded = range.from.is_some() || range.to.is_some();
    let channel = input
        .channel
        .as_deref()
        .map(|s| {
            let k = s.trim().to_ascii_lowercase();
            ensure!(CHANNELS.contains(&k.as_str()), "Unknown channel: {s}");
            Ok(k)
        })
        .transpose()?;
    let source = input
        .source
        .as_deref()
        .map(|s| {
            let k = s.trim().to_ascii_lowercase();
            ensure!(
                matches!(
                    k.as_str(),
                    "campaign"
                        | "edition"
                        | "one_off"
                        | "broadcast"
                        | "linkedin_invitation"
                        | "twenty"
                ),
                "Unknown source: {s}"
            );
            Ok(k)
        })
        .transpose()?;
    let provider = input
        .provider
        .as_deref()
        .map(|s| {
            let k = s.trim().to_ascii_lowercase();
            ensure!(
                matches!(k.as_str(), "simulation" | "unipile" | "resend" | "twenty"),
                "Unknown provider: {s}"
            );
            Ok(k)
        })
        .transpose()?;
    let campaign_id = input
        .campaign_id
        .as_deref()
        .map(|s| {
            s.trim()
                .parse::<Uuid>()
                .map_err(|_| anyhow!("Invalid campaign_id"))
        })
        .transpose()?;
    let sender_id = input
        .sender_id
        .as_deref()
        .map(|s| {
            s.trim()
                .parse::<Uuid>()
                .map_err(|_| anyhow!("Invalid sender_id"))
        })
        .transpose()?;
    let group_by = input.group_by.as_deref().unwrap_or("status");
    let group_expr = match group_by {
        "status" => "u.status",
        "channel" => "u.channel",
        "provider" => "u.provider",
        "source" => "u.source",
        "campaign" => "coalesce(camp.name, u.campaign_id::text, 'none')",
        "sender" => "coalesce(sa.name, u.sender_id::text, 'none')",
        "day" => "to_char(date_trunc('day', u.occurred_at AT TIME ZONE 'UTC'), 'YYYY-MM-DD')",
        "week" => "to_char(date_trunc('week', u.occurred_at AT TIME ZONE 'UTC'), 'YYYY-MM-DD')",
        "month" => "to_char(date_trunc('month', u.occurred_at AT TIME ZONE 'UTC'), 'YYYY-MM')",
        other => bail!("Invalid group_by: {other}"),
    };

    let mut sql = SqlBuilder::new(w);
    let act_date = ts_window_clause(&mut sql, "h.created_at", &range);
    let bd_date = ts_window_clause(&mut sql, "coalesce(bd.sent_at, bd.created_at)", &range);
    let li_date = ts_window_clause(&mut sql, "li.created_at", &range);
    let ev_date = ts_window_clause(&mut sql, "tp.occurred_at", &range);
    let tw_events = twenty_events_cte(&ev_date);
    let tw_records = twenty_records_cte();

    let mut dh_where = format!("h.workspace_id = $1 AND {act_date}");
    if let Some(ch) = &channel {
        let p = sql.bind(SqlBind::Text(ch.clone()));
        dh_where.push_str(&format!(" AND h.channel = {p}::text"));
    }
    if let Some(src) = &source {
        let p = sql.bind(SqlBind::Text(src.clone()));
        dh_where.push_str(&format!(" AND h.source = {p}::text"));
    }
    if let Some(prov) = &provider {
        let p = sql.bind(SqlBind::Text(prov.clone()));
        dh_where.push_str(&format!(" AND h.provider = {p}::text"));
    }
    if let Some(cid) = campaign_id {
        let p = sql.bind(SqlBind::Uuid(cid));
        dh_where.push_str(&format!(" AND h.campaign_id = {p}::uuid"));
    }
    if let Some(sid) = sender_id {
        let p = sql.bind(SqlBind::Uuid(sid));
        dh_where.push_str(&format!(" AND h.sender_id = {p}::uuid"));
    }

    let bd_enabled = campaign_id.is_none()
        && sender_id.is_none()
        && channel.as_deref().is_none_or(|c| c == "email")
        && source.as_deref().is_none_or(|s| s == "broadcast")
        && provider.as_deref().is_none_or(|p| p == "resend");
    let li_enabled = campaign_id.is_none()
        && channel.as_deref().is_none_or(|c| c == "linkedin")
        && source.as_deref().is_none_or(|s| s == "linkedin_invitation")
        && provider.as_deref().is_none_or(|p| p == "unipile");
    let tw_enabled = include_twenty
        && campaign_id.is_none()
        && sender_id.is_none()
        && source.as_deref().is_none_or(|s| s == "twenty")
        && provider.as_deref().is_none_or(|p| p == "twenty");
    let tw_rec_enabled = tw_enabled && !date_bounded && channel.is_none();

    let li_sender_clause = if let Some(sid) = sender_id {
        let p = sql.bind(SqlBind::Uuid(sid));
        format!(" AND li.sender_id = {p}::uuid")
    } else {
        String::new()
    };
    let hold_camp_clause = if let Some(cid) = campaign_id {
        let p = sql.bind(SqlBind::Uuid(cid));
        format!(" AND op.campaign_id = {p}::uuid")
    } else {
        String::new()
    };
    let tw_chan_clause = if let Some(ch) = &channel {
        let p = sql.bind(SqlBind::Text(ch.clone()));
        format!(" AND lower(coalesce(nullif(e.detail->>'channel', ''), 'email')) = {p}::text")
    } else {
        String::new()
    };
    let p_sim = sql.bind(SqlBind::Bool(include_simulated));
    let p_bd_on = sql.bind(SqlBind::Bool(bd_enabled));
    let p_li_on = sql.bind(SqlBind::Bool(li_enabled));
    let p_tw_on = sql.bind(SqlBind::Bool(tw_enabled));
    let p_tw_rec_on = sql.bind(SqlBind::Bool(tw_rec_enabled));
    let p_limit = sql.bind(SqlBind::Int(limit));

    sql.push(&format!(
        r#"WITH dh AS (
    SELECT h.id, h.source, h.contact_id, h.channel, h.sender_id, h.campaign_id, h.status, h.provider, h.created_at
    FROM delivery_history h
    WHERE {dh_where}
),
bd AS (
    SELECT bd.id, bd.contact_id, bd.status, bd.opened_at, bd.clicked_at, coalesce(bd.sent_at, bd.created_at) AS occurred_at
    FROM broadcast_deliveries bd
    WHERE {p_bd_on}::boolean AND bd.workspace_id = $1 AND {bd_date}
),
li AS (
    SELECT li.id, li.contact_id, li.sender_id, li.status, li.created_at
    FROM linkedin_invitations li
    WHERE {p_li_on}::boolean AND li.workspace_id = $1 AND {li_date} {li_sender_clause}
),
tw_ev AS ({tw_events}),
tw_rec AS ({tw_records}),
unified AS (
    SELECT
        dh.status,
        dh.channel,
        dh.provider,
        dh.source,
        dh.campaign_id,
        dh.sender_id,
        dh.created_at AS occurred_at,
        1::bigint AS weight,
        CASE WHEN dh.status = 'delivered' OR ({p_sim}::boolean AND dh.status = 'simulated') THEN 1::bigint ELSE 0::bigint END AS confirmed,
        CASE WHEN dh.status IN ('accepted', 'dispatching', 'unknown') OR ({p_sim}::boolean AND dh.status = 'simulated_accepted') THEN 1::bigint ELSE 0::bigint END AS unconfirmed,
        CASE WHEN dh.status = 'failed' THEN 1::bigint ELSE 0::bigint END AS failed
    FROM dh
    WHERE {p_sim}::boolean OR dh.status NOT IN ('simulated', 'simulated_accepted')
    UNION ALL
    SELECT
        bd.status,
        'email'::text AS channel,
        'resend'::text AS provider,
        'broadcast'::text AS source,
        NULL::uuid AS campaign_id,
        NULL::uuid AS sender_id,
        bd.occurred_at,
        1::bigint AS weight,
        CASE WHEN bd.status = 'delivered' THEN 1::bigint ELSE 0::bigint END AS confirmed,
        CASE WHEN bd.status IN ('accepted', 'dispatching', 'unknown') THEN 1::bigint ELSE 0::bigint END AS unconfirmed,
        CASE WHEN bd.status IN ('failed', 'bounced', 'complained') THEN 1::bigint ELSE 0::bigint END AS failed
    FROM bd
    UNION ALL
    SELECT
        li.status,
        'linkedin'::text AS channel,
        'unipile'::text AS provider,
        'linkedin_invitation'::text AS source,
        NULL::uuid AS campaign_id,
        li.sender_id,
        li.created_at AS occurred_at,
        1::bigint AS weight,
        CASE WHEN li.status = 'accepted' THEN 1::bigint ELSE 0::bigint END AS confirmed,
        CASE WHEN li.status IN ('prepared', 'sent') THEN 1::bigint ELSE 0::bigint END AS unconfirmed,
        CASE WHEN li.status IN ('declined', 'cancelled') THEN 1::bigint ELSE 0::bigint END AS failed
    FROM li
    UNION ALL
    SELECT
        'imported'::text AS status,
        lower(coalesce(nullif(e.detail->>'channel', ''), 'email')) AS channel,
        'twenty'::text AS provider,
        'twenty'::text AS source,
        NULL::uuid AS campaign_id,
        NULL::uuid AS sender_id,
        e.occurred_at,
        e.tw_outbound AS weight,
        0::bigint AS confirmed,
        e.tw_outbound AS unconfirmed,
        0::bigint AS failed
    FROM tw_ev e
    WHERE {p_tw_on}::boolean AND e.tw_outbound > 0 {tw_chan_clause}
),
grouped AS (
    SELECT
        {group_expr} AS grp,
        coalesce(sum(u.weight), 0)::bigint AS total,
        coalesce(sum(u.confirmed), 0)::bigint AS confirmed,
        coalesce(sum(u.unconfirmed), 0)::bigint AS unconfirmed,
        coalesce(sum(u.failed), 0)::bigint AS failed
    FROM unified u
    LEFT JOIN campaigns camp ON camp.workspace_id = $1 AND camp.id = u.campaign_id
    LEFT JOIN sender_accounts sa ON sa.workspace_id = $1 AND sa.id = u.sender_id
    GROUP BY 1
    ORDER BY total DESC, grp ASC
    LIMIT {p_limit}::bigint
)
SELECT jsonb_build_object(
    'actions_total', (SELECT count(*) FILTER (WHERE {p_sim}::boolean OR status NOT IN ('simulated', 'simulated_accepted'))::bigint FROM dh),
    'delivered_live', (SELECT count(*) FILTER (WHERE status = 'delivered')::bigint FROM dh),
    'accepted_live', (SELECT count(*) FILTER (WHERE status = 'accepted')::bigint FROM dh),
    'simulated_confirmed', (SELECT count(*) FILTER (WHERE status = 'simulated')::bigint FROM dh),
    'simulated_accepted', (SELECT count(*) FILTER (WHERE status = 'simulated_accepted')::bigint FROM dh),
    'pending', (SELECT count(*) FILTER (WHERE status = 'pending')::bigint FROM dh),
    'dispatching', (SELECT count(*) FILTER (WHERE status = 'dispatching')::bigint FROM dh),
    'failed', (SELECT count(*) FILTER (WHERE status = 'failed')::bigint FROM dh),
    'unknown', (SELECT count(*) FILTER (WHERE status = 'unknown')::bigint FROM dh),
    'rejected', (SELECT count(*) FILTER (WHERE status = 'rejected')::bigint FROM dh),
    'cancelled', (SELECT count(*) FILTER (WHERE status = 'cancelled')::bigint FROM dh),
    'active_holds', (
        SELECT count(*)::bigint
        FROM touch_holds th
        JOIN plan_touches pt ON pt.workspace_id = th.workspace_id AND pt.id = th.touch_id
        JOIN outreach_plans op ON op.workspace_id = pt.workspace_id AND op.id = pt.plan_id
        WHERE th.workspace_id = $1 {hold_camp_clause}
    ),
    'broadcasts', (
        SELECT jsonb_build_object(
            'total', count(*)::bigint,
            'sent', count(*) FILTER (WHERE status IN ('accepted', 'delivered', 'bounced', 'complained', 'unsubscribed'))::bigint,
            'accepted', count(*) FILTER (WHERE status = 'accepted')::bigint,
            'delivered', count(*) FILTER (WHERE status = 'delivered')::bigint,
            'bounced', count(*) FILTER (WHERE status = 'bounced')::bigint,
            'complained', count(*) FILTER (WHERE status = 'complained')::bigint,
            'unsubscribed', count(*) FILTER (WHERE status = 'unsubscribed')::bigint,
            'failed', count(*) FILTER (WHERE status = 'failed')::bigint,
            'unknown', count(*) FILTER (WHERE status = 'unknown')::bigint,
            'skipped', count(*) FILTER (WHERE status = 'skipped')::bigint,
            'blocked', count(*) FILTER (WHERE status = 'blocked')::bigint,
            'opened', count(*) FILTER (WHERE opened_at IS NOT NULL)::bigint,
            'clicked', count(*) FILTER (WHERE clicked_at IS NOT NULL)::bigint
        ) FROM bd
    ),
    'linkedin_invitations', (
        SELECT jsonb_build_object(
            'total', count(*)::bigint,
            'prepared', count(*) FILTER (WHERE status = 'prepared')::bigint,
            'sent', count(*) FILTER (WHERE status = 'sent')::bigint,
            'accepted', count(*) FILTER (WHERE status = 'accepted')::bigint,
            'declined', count(*) FILTER (WHERE status = 'declined')::bigint,
            'cancelled', count(*) FILTER (WHERE status = 'cancelled')::bigint
        ) FROM li
    ),
    'twenty_history', (
        SELECT jsonb_build_object(
            'events', et.events,
            'detail_items', et.detail_items,
            'record_items', rt.record_items,
            'outbound', et.outbound + rt.outbound,
            'total', et.detail_items + rt.record_items
        )
        FROM (
            SELECT
                count(*) FILTER (WHERE e.is_twenty {tw_chan_clause})::bigint AS events,
                coalesce(sum(e.tw_items) FILTER (WHERE e.is_twenty {tw_chan_clause}), 0)::bigint AS detail_items,
                coalesce(sum(e.tw_outbound) FILTER (WHERE e.is_twenty {tw_chan_clause}), 0)::bigint AS outbound
            FROM tw_ev e
            WHERE {p_tw_on}::boolean
        ) et
        CROSS JOIN (
            SELECT
                coalesce(sum(tw_items), 0)::bigint AS record_items,
                coalesce(sum(tw_outbound), 0)::bigint AS outbound
            FROM tw_rec
            WHERE {p_tw_rec_on}::boolean
        ) rt
    ),
    'groups', coalesce((
        SELECT jsonb_agg(jsonb_build_object(
            'group', g.grp,
            'total', g.total,
            'confirmed', g.confirmed,
            'unconfirmed', g.unconfirmed,
            'failed', g.failed
        ) ORDER BY g.total DESC, g.grp ASC)
        FROM grouped g
    ), '[]'::jsonb)
)"#
    ));

    let row = sql.fetch_one_json(t).await?;
    let actions_total = row["actions_total"].as_i64().unwrap_or(0);
    let delivered_live = row["delivered_live"].as_i64().unwrap_or(0);
    let accepted_live = row["accepted_live"].as_i64().unwrap_or(0);
    let simulated_confirmed = row["simulated_confirmed"].as_i64().unwrap_or(0);
    let simulated_accepted = row["simulated_accepted"].as_i64().unwrap_or(0);
    let simulated_total = simulated_confirmed + simulated_accepted;
    let dispatching = row["dispatching"].as_i64().unwrap_or(0);
    let failed_actions = row["failed"].as_i64().unwrap_or(0);
    let unknown_actions = row["unknown"].as_i64().unwrap_or(0);
    let live_outbound_actions = delivered_live + accepted_live;
    let outbound_actions = live_outbound_actions
        + if include_simulated {
            simulated_total
        } else {
            0
        };
    let confirmed_actions = delivered_live
        + if include_simulated {
            simulated_confirmed
        } else {
            0
        };
    let rate_denom = delivered_live
        + accepted_live
        + dispatching
        + failed_actions
        + unknown_actions
        + if include_simulated {
            simulated_total
        } else {
            0
        };

    let bd_sent = row["broadcasts"]["sent"].as_i64().unwrap_or(0);
    let bd_deliv = row["broadcasts"]["delivered"].as_i64().unwrap_or(0);
    let bd_bounced = row["broadcasts"]["bounced"].as_i64().unwrap_or(0);
    let bd_opened = row["broadcasts"]["opened"].as_i64().unwrap_or(0);
    let bd_clicked = row["broadcasts"]["clicked"].as_i64().unwrap_or(0);
    let li_sent = row["linkedin_invitations"]["sent"].as_i64().unwrap_or(0)
        + row["linkedin_invitations"]["accepted"]
            .as_i64()
            .unwrap_or(0)
        + row["linkedin_invitations"]["declined"]
            .as_i64()
            .unwrap_or(0);
    let li_acc = row["linkedin_invitations"]["accepted"]
        .as_i64()
        .unwrap_or(0);
    let tw_out = row["twenty_history"]["outbound"].as_i64().unwrap_or(0);

    let mut broadcasts = row["broadcasts"].clone();
    broadcasts["delivery_rate"] = rate(bd_deliv, bd_sent);
    broadcasts["bounce_rate"] = rate(bd_bounced, bd_sent);
    broadcasts["open_rate"] = rate(bd_opened, bd_deliv);
    broadcasts["click_rate"] = rate(bd_clicked, bd_deliv);

    let mut linkedin = row["linkedin_invitations"].clone();
    linkedin["acceptance_rate"] = rate(li_acc, li_sent);

    let combined_outbound = outbound_actions + bd_sent + if tw_enabled { tw_out } else { 0 };

    Ok(json!({
        "scope": {
            "from": range.from,
            "to": range.to,
            "channel": channel,
            "source": source,
            "provider": provider,
            "campaign_id": campaign_id,
            "sender_id": sender_id,
            "group_by": group_by,
            "include_simulated": include_simulated,
            "include_twenty_history": include_twenty,
            "limit": limit,
        },
        "totals": {
            "actions_total": actions_total,
            "live_outbound_actions": live_outbound_actions,
            "delivered_live": delivered_live,
            "accepted_live": accepted_live,
            "simulated_total": simulated_total,
            "simulated_confirmed": simulated_confirmed,
            "simulated_accepted": simulated_accepted,
            "pending": row["pending"],
            "dispatching": dispatching,
            "failed": failed_actions,
            "unknown": unknown_actions,
            "rejected": row["rejected"],
            "cancelled": row["cancelled"],
            "active_holds": row["active_holds"],
            "confirmation_rate": rate(confirmed_actions, rate_denom),
            "failure_rate": rate(failed_actions, rate_denom),
            "broadcasts": broadcasts,
            "linkedin_invitations": linkedin,
            "twenty_history": row["twenty_history"],
            "combined_outbound_total": combined_outbound,
        },
        "groups": row["groups"],
    }))
}

// ============================================================================
// Tool 5: report_replies
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplyReportInput {
    date_range: Option<DateRangeInput>,
    channel: Option<String>,
    source: Option<String>,
    campaign_id: Option<String>,
    sender_id: Option<String>,
    group_by: Option<String>,
    include_opt_outs: Option<bool>,
    include_simulated: Option<bool>,
    include_twenty_history: Option<bool>,
    limit: Option<i64>,
}

async fn run_reply_report(
    t: &mut PgConnection,
    w: Uuid,
    input: &ReplyReportInput,
    now: DateTime<Utc>,
) -> Result<Value> {
    let range = resolve_date_range(input.date_range.as_ref(), now)?;
    let limit = input.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let include_opt_outs = input.include_opt_outs.unwrap_or(true);
    let include_simulated = input.include_simulated.unwrap_or(false);
    let include_twenty = input.include_twenty_history.unwrap_or(true);
    let date_bounded = range.from.is_some() || range.to.is_some();
    let channel = input
        .channel
        .as_deref()
        .map(|s| {
            let k = s.trim().to_ascii_lowercase();
            ensure!(CHANNELS.contains(&k.as_str()), "Unknown channel: {s}");
            Ok(k)
        })
        .transpose()?;
    let source = input
        .source
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            ensure!(s.len() <= 80 && !s.contains('\0'), "Invalid source");
            Ok(s.to_ascii_lowercase())
        })
        .transpose()?;
    let campaign_id = input
        .campaign_id
        .as_deref()
        .map(|s| {
            s.trim()
                .parse::<Uuid>()
                .map_err(|_| anyhow!("Invalid campaign_id"))
        })
        .transpose()?;
    let sender_id = input
        .sender_id
        .as_deref()
        .map(|s| {
            s.trim()
                .parse::<Uuid>()
                .map_err(|_| anyhow!("Invalid sender_id"))
        })
        .transpose()?;
    let group_by = input.group_by.as_deref().unwrap_or("channel");
    let group_expr = match group_by {
        "channel" => "r.channel",
        "source" => "r.source",
        "campaign" => "coalesce(camp.name, r.campaign_id::text, 'none')",
        "sender" => "coalesce(sa.name, r.sender_id::text, 'none')",
        "day" => "to_char(date_trunc('day', r.occurred_at AT TIME ZONE 'UTC'), 'YYYY-MM-DD')",
        "week" => "to_char(date_trunc('week', r.occurred_at AT TIME ZONE 'UTC'), 'YYYY-MM-DD')",
        "month" => "to_char(date_trunc('month', r.occurred_at AT TIME ZONE 'UTC'), 'YYYY-MM')",
        other => bail!("Invalid group_by: {other}"),
    };

    let mut sql = SqlBuilder::new(w);
    let ev_date = ts_window_clause(&mut sql, "tp.occurred_at", &range);
    let act_date = ts_window_clause(&mut sql, "h.created_at", &range);
    let bd_date = ts_window_clause(&mut sql, "coalesce(bd.sent_at, bd.created_at)", &range);
    let tw_events = twenty_events_cte(&ev_date);
    let tw_records = twenty_records_cte();

    let mut rep_filters = String::new();
    let mut bounce_filters = String::new();
    if let Some(ch) = &channel {
        let p_r = sql.bind(SqlBind::Text(ch.clone()));
        rep_filters.push_str(&format!(" AND r.channel = {p_r}::text"));
        let p_b = sql.bind(SqlBind::Text(ch.clone()));
        bounce_filters.push_str(&format!(" AND b.channel = {p_b}::text"));
    }
    if let Some(src) = &source {
        let p_r = sql.bind(SqlBind::Text(src.clone()));
        rep_filters.push_str(&format!(" AND lower(r.source) = {p_r}::text"));
        let p_b = sql.bind(SqlBind::Text(src.clone()));
        bounce_filters.push_str(&format!(" AND lower(b.source) = {p_b}::text"));
    }
    if let Some(cid) = campaign_id {
        let p_r = sql.bind(SqlBind::Uuid(cid));
        rep_filters.push_str(&format!(" AND r.campaign_id = {p_r}::uuid"));
        let p_b = sql.bind(SqlBind::Uuid(cid));
        bounce_filters.push_str(&format!(" AND b.campaign_id = {p_b}::uuid"));
    }
    if let Some(sid) = sender_id {
        let p_r = sql.bind(SqlBind::Uuid(sid));
        rep_filters.push_str(&format!(" AND r.sender_id = {p_r}::uuid"));
        let p_b = sql.bind(SqlBind::Uuid(sid));
        bounce_filters.push_str(&format!(" AND b.sender_id = {p_b}::uuid"));
    }
    if !include_opt_outs {
        rep_filters.push_str(" AND NOT r.opt_out");
    }

    let dh_statuses = if include_simulated {
        "('delivered', 'accepted', 'simulated', 'simulated_accepted')"
    } else {
        "('delivered', 'accepted')"
    };
    let mut deliv_where =
        format!("h.workspace_id = $1 AND h.status IN {dh_statuses} AND {act_date}");
    if let Some(ch) = &channel {
        let p = sql.bind(SqlBind::Text(ch.clone()));
        deliv_where.push_str(&format!(" AND h.channel = {p}::text"));
    }
    if let Some(cid) = campaign_id {
        let p = sql.bind(SqlBind::Uuid(cid));
        deliv_where.push_str(&format!(" AND h.campaign_id = {p}::uuid"));
    }
    if let Some(sid) = sender_id {
        let p = sql.bind(SqlBind::Uuid(sid));
        deliv_where.push_str(&format!(" AND h.sender_id = {p}::uuid"));
    }
    let tw_chan_clause = if let Some(ch) = &channel {
        let p = sql.bind(SqlBind::Text(ch.clone()));
        format!(" AND lower(coalesce(nullif(e.detail->>'channel', ''), 'email')) = {p}::text")
    } else {
        String::new()
    };

    let bd_bounces_enabled = campaign_id.is_none()
        && sender_id.is_none()
        && channel.as_deref().is_none_or(|c| c == "email")
        && source
            .as_deref()
            .is_none_or(|s| s == "broadcast" || s == "resend");
    let dh_denom_enabled = source
        .as_deref()
        .is_none_or(|s| s != "twenty" && s != "broadcast" && s != "resend");
    let bd_denom_enabled = bd_bounces_enabled;
    let tw_denom_enabled = include_twenty
        && campaign_id.is_none()
        && sender_id.is_none()
        && source.as_deref().is_none_or(|s| s == "twenty");
    let tw_rec_enabled = include_twenty
        && !date_bounded
        && channel.is_none()
        && source.is_none()
        && campaign_id.is_none()
        && sender_id.is_none();

    let p_sim = sql.bind(SqlBind::Bool(include_simulated));
    let p_tw = sql.bind(SqlBind::Bool(include_twenty));
    let p_tw_rec_on = sql.bind(SqlBind::Bool(tw_rec_enabled));
    let p_bd_bounces = sql.bind(SqlBind::Bool(bd_bounces_enabled));
    let p_dh_denom = sql.bind(SqlBind::Bool(dh_denom_enabled));
    let p_bd_denom = sql.bind(SqlBind::Bool(bd_denom_enabled));
    let p_tw_denom = sql.bind(SqlBind::Bool(tw_denom_enabled));
    let p_limit = sql.bind(SqlBind::Int(limit));

    sql.push(&format!(
        r#"WITH tw_ev AS ({tw_events}),
tw_rec AS ({tw_records}),
reply_rows AS (
    SELECT
        e.id,
        e.contact_id,
        e.occurred_at,
        lower(coalesce(nullif(e.detail->>'channel', ''), 'email')) AS channel,
        coalesce(nullif(e.detail->>'source', ''), CASE WHEN e.is_twenty THEN 'twenty' ELSE 'unknown' END) AS source,
        coalesce((e.detail->>'opt_out') = 'true', false) AS opt_out,
        e.is_twenty,
        e.is_simulated,
        CASE WHEN e.is_twenty THEN GREATEST(1::bigint, e.tw_replies) ELSE 1::bigint END AS weight,
        CASE
            WHEN e.detail->>'sender_id' ~ '{UUID_REGEX}'
            THEN (e.detail->>'sender_id')::uuid
            ELSE ra.sender_id
        END AS sender_id,
        op.campaign_id,
        CASE
            WHEN ra.created_at IS NOT NULL AND e.occurred_at >= ra.created_at
            THEN EXTRACT(EPOCH FROM (e.occurred_at - ra.created_at)) / 3600.0
            ELSE NULL
        END AS hours_to_reply
    FROM tw_ev e
    LEFT JOIN actions ra
      ON ra.workspace_id = $1
     AND ra.id = CASE WHEN e.detail->>'related_action_id' ~ '{UUID_REGEX}'
                       THEN (e.detail->>'related_action_id')::uuid END
     AND ra.contact_id = e.contact_id
     AND ra.created_at <= e.occurred_at
    LEFT JOIN outreach_plans op ON op.workspace_id = ra.workspace_id AND op.id = ra.plan_id
    WHERE (NOT e.is_twenty AND e.kind = 'message.inbound')
       OR ({p_tw}::boolean AND e.is_twenty AND e.tw_replies > 0)
),
all_filtered_replies AS (
    SELECT r.* FROM reply_rows r WHERE TRUE {rep_filters}
),
filtered_replies AS (
    SELECT r.* FROM all_filtered_replies r WHERE NOT r.is_simulated OR {p_sim}::boolean
),
bounce_rows AS (
    SELECT
        e.id,
        lower(coalesce(nullif(e.detail->>'channel', ''), 'email')) AS channel,
        coalesce(nullif(e.detail->>'source', ''), CASE WHEN e.is_twenty THEN 'twenty' ELSE 'unknown' END) AS source,
        CASE
            WHEN e.detail->>'sender_id' ~ '{UUID_REGEX}'
            THEN (e.detail->>'sender_id')::uuid
            ELSE ra.sender_id
        END AS sender_id,
        op.campaign_id
    FROM tw_ev e
    LEFT JOIN actions ra
      ON ra.workspace_id = $1
     AND ra.id = CASE WHEN e.detail->>'related_action_id' ~ '{UUID_REGEX}'
                       THEN (e.detail->>'related_action_id')::uuid END
     AND ra.contact_id = e.contact_id
     AND ra.created_at <= e.occurred_at
    LEFT JOIN outreach_plans op ON op.workspace_id = ra.workspace_id AND op.id = ra.plan_id
    WHERE e.kind = 'message.bounced'
      AND (NOT e.is_simulated OR {p_sim}::boolean)
      AND (NOT e.is_twenty OR {p_tw}::boolean)
),
filtered_bounces AS (
    SELECT b.* FROM bounce_rows b WHERE TRUE {bounce_filters}
),
delivered_contacts AS (
    SELECT h.contact_id
    FROM delivery_history h
    WHERE {p_dh_denom}::boolean AND {deliv_where}
    UNION
    SELECT bd.contact_id
    FROM broadcast_deliveries bd
    WHERE {p_bd_denom}::boolean
      AND bd.workspace_id = $1
      AND bd.status IN ('accepted', 'delivered', 'bounced', 'complained', 'unsubscribed')
      AND {bd_date}
    UNION
    SELECT e.contact_id
    FROM tw_ev e
    WHERE {p_tw_denom}::boolean
      AND e.contact_id IS NOT NULL
      AND e.tw_outbound > 0 {tw_chan_clause}
),
grouped AS (
    SELECT
        {group_expr} AS grp,
        coalesce(sum(r.weight), 0)::bigint AS replies,
        coalesce(sum(r.weight) FILTER (WHERE r.opt_out), 0)::bigint AS opt_outs,
        count(DISTINCT r.contact_id)::bigint AS unique_contacts,
        coalesce(sum(r.weight) FILTER (WHERE r.is_twenty), 0)::bigint AS twenty_replies
    FROM filtered_replies r
    LEFT JOIN campaigns camp ON camp.workspace_id = $1 AND camp.id = r.campaign_id
    LEFT JOIN sender_accounts sa ON sa.workspace_id = $1 AND sa.id = r.sender_id
    GROUP BY 1
    ORDER BY replies DESC, grp ASC
    LIMIT {p_limit}::bigint
)
SELECT jsonb_build_object(
    'native_replies', (SELECT coalesce(sum(weight) FILTER (WHERE NOT is_twenty AND NOT is_simulated), 0)::bigint FROM filtered_replies),
    'simulated_replies', (SELECT coalesce(sum(weight) FILTER (WHERE is_simulated), 0)::bigint FROM all_filtered_replies),
    'twenty_event_replies', (SELECT coalesce(sum(weight) FILTER (WHERE is_twenty), 0)::bigint FROM filtered_replies),
    'twenty_record_replies', CASE WHEN {p_tw_rec_on}::boolean THEN (SELECT coalesce(sum(tw_replies), 0)::bigint FROM tw_rec) ELSE 0::bigint END,
    'opt_out_replies', (SELECT coalesce(sum(weight) FILTER (WHERE opt_out), 0)::bigint FROM filtered_replies),
    'non_opt_out_replies', (SELECT coalesce(sum(weight) FILTER (WHERE NOT opt_out), 0)::bigint FROM filtered_replies),
    'unique_contacts_replied', (SELECT count(DISTINCT contact_id)::bigint FROM filtered_replies),
    'unique_contacts_delivered', (SELECT count(DISTINCT contact_id)::bigint FROM delivered_contacts),
    'bounces', (
        (SELECT count(*)::bigint FROM filtered_bounces)
        + CASE WHEN {p_bd_bounces}::boolean THEN (SELECT count(*)::bigint FROM broadcast_deliveries bd WHERE bd.workspace_id = $1 AND bd.status = 'bounced' AND {bd_date}) ELSE 0::bigint END
    ),
    'avg_hours_to_reply', (SELECT round(avg(hours_to_reply)::numeric, 2)::double precision FROM filtered_replies WHERE hours_to_reply IS NOT NULL),
    'twenty_history', (
        SELECT jsonb_build_object(
            'events', et.events,
            'detail_items', et.detail_items,
            'record_items', rt.record_items,
            'replies', et.replies + rt.replies,
            'total', et.detail_items + rt.record_items
        )
        FROM (
            SELECT
                count(*) FILTER (WHERE is_twenty)::bigint AS events,
                coalesce(sum(tw_items), 0)::bigint AS detail_items,
                coalesce(sum(tw_replies), 0)::bigint AS replies
            FROM tw_ev
        ) et
        CROSS JOIN (
            SELECT
                coalesce(sum(tw_items), 0)::bigint AS record_items,
                coalesce(sum(tw_replies), 0)::bigint AS replies
            FROM tw_rec
            WHERE {p_tw_rec_on}::boolean
        ) rt
    ),
    'groups', coalesce((
        SELECT jsonb_agg(jsonb_build_object(
            'group', g.grp,
            'replies', g.replies,
            'opt_outs', g.opt_outs,
            'unique_contacts', g.unique_contacts,
            'twenty_replies', g.twenty_replies
        ) ORDER BY g.replies DESC, g.grp ASC)
        FROM grouped g
    ), '[]'::jsonb)
)"#
    ));

    let row = sql.fetch_one_json(t).await?;
    let native_replies = row["native_replies"].as_i64().unwrap_or(0);
    let simulated_replies = row["simulated_replies"].as_i64().unwrap_or(0);
    let tw_ev_replies = row["twenty_event_replies"].as_i64().unwrap_or(0);
    let tw_rec_replies = if tw_rec_enabled {
        row["twenty_record_replies"].as_i64().unwrap_or(0)
    } else {
        0
    };
    let twenty_replies = tw_ev_replies + tw_rec_replies;
    let replies_total = native_replies
        + twenty_replies
        + if include_simulated {
            simulated_replies
        } else {
            0
        };
    let uniq_rep = row["unique_contacts_replied"].as_i64().unwrap_or(0);
    let uniq_deliv = row["unique_contacts_delivered"].as_i64().unwrap_or(0);

    Ok(json!({
        "scope": {
            "from": range.from,
            "to": range.to,
            "channel": channel,
            "source": source,
            "campaign_id": campaign_id,
            "sender_id": sender_id,
            "group_by": group_by,
            "include_opt_outs": include_opt_outs,
            "include_simulated": include_simulated,
            "include_twenty_history": include_twenty,
            "limit": limit,
        },
        "ingestion": crate::inbound::ingestion_mode(),
        "totals": {
            "replies_total": replies_total,
            "native_replies": native_replies,
            "simulated_replies": simulated_replies,
            "twenty_replies": twenty_replies,
            "opt_out_replies": row["opt_out_replies"],
            "non_opt_out_replies": row["non_opt_out_replies"],
            "bounces": row["bounces"],
            "unique_contacts_replied": uniq_rep,
            "unique_contacts_delivered": uniq_deliv,
            "reply_rate": rate(uniq_rep, uniq_deliv),
            "avg_hours_to_reply": row["avg_hours_to_reply"],
            "twenty_history": row["twenty_history"],
        },
        "groups": row["groups"],
    }))
}

// ============================================================================
// Tool 6: report_campaigns
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CampaignReportInput {
    campaign_id: Option<String>,
    status: Option<String>,
    date_range: Option<DateRangeInput>,
    sort_by: Option<String>,
    sort_dir: Option<String>,
    include_simulated: Option<bool>,
    include_twenty_history: Option<bool>,
    limit: Option<i64>,
}

async fn run_campaign_report(
    t: &mut PgConnection,
    w: Uuid,
    input: &CampaignReportInput,
    now: DateTime<Utc>,
) -> Result<Value> {
    let range = resolve_date_range(input.date_range.as_ref(), now)?;
    let limit = input.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let include_simulated = input.include_simulated.unwrap_or(false);
    let include_twenty = input.include_twenty_history.unwrap_or(true);
    let date_bounded = range.from.is_some() || range.to.is_some();
    let tw_rec_enabled = include_twenty && !date_bounded;
    let campaign_id = input
        .campaign_id
        .as_deref()
        .map(|s| {
            s.trim()
                .parse::<Uuid>()
                .map_err(|_| anyhow!("Invalid campaign_id"))
        })
        .transpose()?;
    let status = input
        .status
        .as_deref()
        .map(|s| {
            let k = s.trim().to_ascii_lowercase();
            ensure!(
                CAMPAIGN_STATUSES.contains(&k.as_str()),
                "Unknown campaign status: {s}"
            );
            Ok(k)
        })
        .transpose()?;
    let desc = match input.sort_dir.as_deref() {
        None | Some("desc") => true,
        Some("asc") => false,
        Some(other) => bail!("Invalid sort_dir: {other}"),
    };
    let dir = if desc {
        "DESC NULLS LAST"
    } else {
        "ASC NULLS LAST"
    };
    let order_expr = match input.sort_by.as_deref().unwrap_or("updated_at") {
        "updated_at" => format!("m.updated_at {dir}, m.id ASC"),
        "name" => format!("lower(m.name) {dir}, m.id ASC"),
        "delivered" => format!("m.touches_delivered {dir}, m.id ASC"),
        "replies" => format!("m.replies {dir}, m.id ASC"),
        "reply_rate" => format!("m.reply_rate {dir}, m.id ASC"),
        "plans" => format!("m.plans_total {dir}, m.id ASC"),
        "audience_size" => format!("m.audience_size {dir}, m.id ASC"),
        other => bail!("Invalid sort_by: {other}"),
    };

    let amount_sql = deal_amount_sql("r");
    let mut sql = SqlBuilder::new(w);
    let act_date = ts_window_clause(&mut sql, "a.created_at", &range);
    let ev_date = ts_window_clause(&mut sql, "tp.occurred_at", &range);
    let rec_date = ts_window_clause(&mut sql, "r.created_at", &range);
    let tw_events = twenty_events_cte(&ev_date);
    let tw_records = twenty_records_cte();

    let mut camp_where = "camp.workspace_id = $1".to_owned();
    if let Some(cid) = campaign_id {
        let p = sql.bind(SqlBind::Uuid(cid));
        camp_where.push_str(&format!(" AND camp.id = {p}::uuid"));
    }
    if let Some(st) = &status {
        let p = sql.bind(SqlBind::Text(st.clone()));
        camp_where.push_str(&format!(" AND camp.status = {p}::text"));
    }
    let p_sim = sql.bind(SqlBind::Bool(include_simulated));
    let p_tw = sql.bind(SqlBind::Bool(include_twenty));
    let p_tw_rec_on = sql.bind(SqlBind::Bool(tw_rec_enabled));
    let p_limit = sql.bind(SqlBind::Int(limit));

    sql.push(&format!(
        r#"WITH scoped_campaigns AS (
    SELECT
        camp.id,
        camp.name,
        camp.status,
        camp.audience_id,
        aud.name AS audience_name,
        camp.version,
        camp.updated_at
    FROM campaigns camp
    JOIN audiences aud ON aud.workspace_id = camp.workspace_id AND aud.id = camp.audience_id
    WHERE {camp_where}
),
tw_ev AS ({tw_events}),
tw_rec AS ({tw_records}),
aud_sizes AS (
    SELECT am.audience_id, count(*)::bigint AS audience_size
    FROM audience_members am
    WHERE am.workspace_id = $1 AND am.active
    GROUP BY am.audience_id
),
pl_by_camp AS (
    SELECT
        p.campaign_id,
        count(*)::bigint AS plans_total,
        count(*) FILTER (WHERE p.status = 'active')::bigint AS plans_active,
        count(*) FILTER (WHERE p.status = 'paused')::bigint AS plans_paused,
        count(*) FILTER (WHERE p.status = 'stopped')::bigint AS plans_stopped,
        count(*) FILTER (WHERE p.status = 'completed')::bigint AS plans_completed,
        count(*) FILTER (WHERE p.status = 'cancelled')::bigint AS plans_cancelled,
        count(*) FILTER (WHERE p.approval = 'approved')::bigint AS plans_approved,
        count(*) FILTER (WHERE p.approval = 'pending')::bigint AS plans_pending,
        count(*) FILTER (WHERE p.approval = 'rejected')::bigint AS plans_rejected,
        count(*) FILTER (WHERE p.approval = 'invalidated')::bigint AS plans_invalidated
    FROM plan_details p
    JOIN scoped_campaigns sc ON sc.id = p.campaign_id
    WHERE p.workspace_id = $1
    GROUP BY p.campaign_id
),
camp_touches AS (
    SELECT
        op.campaign_id,
        pt.contact_id,
        a.id AS action_id,
        a.status AS action_status,
        (a.id IS NOT NULL AND ({act_date})) AS in_date,
        (th.touch_id IS NOT NULL AND a.id IS NULL) AS is_held
    FROM scoped_campaigns sc
    JOIN outreach_plans op ON op.workspace_id = $1 AND op.campaign_id = sc.id
    JOIN plan_touches pt ON pt.workspace_id = op.workspace_id AND pt.plan_id = op.id
    LEFT JOIN actions a ON a.workspace_id = pt.workspace_id AND a.touch_id = pt.id
    LEFT JOIN touch_holds th ON th.workspace_id = pt.workspace_id AND th.touch_id = pt.id
),
tc_by_camp AS (
    SELECT
        ct.campaign_id,
        count(*)::bigint AS touches_scheduled,
        count(*) FILTER (WHERE ct.in_date AND ct.action_status = 'delivered')::bigint AS touches_delivered_live,
        count(*) FILTER (WHERE ct.in_date AND ct.action_status = 'accepted')::bigint AS touches_accepted_live,
        count(*) FILTER (WHERE ct.in_date AND ct.action_status = 'simulated')::bigint AS touches_simulated,
        count(*) FILTER (WHERE ct.in_date AND ct.action_status = 'simulated_accepted')::bigint AS touches_simulated_accepted,
        count(*) FILTER (
            WHERE ct.in_date
              AND (ct.action_status = 'delivered' OR ({p_sim}::boolean AND ct.action_status = 'simulated'))
        )::bigint AS touches_delivered,
        count(*) FILTER (
            WHERE ct.in_date
              AND (ct.action_status IN ('dispatching', 'accepted', 'unknown')
                   OR ({p_sim}::boolean AND ct.action_status = 'simulated_accepted'))
        )::bigint AS touches_unconfirmed,
        count(*) FILTER (WHERE ct.in_date AND ct.action_status = 'failed')::bigint AS touches_failed,
        count(*) FILTER (WHERE ct.is_held)::bigint AS touches_held,
        count(DISTINCT ct.contact_id) FILTER (
            WHERE ct.in_date
              AND (ct.action_status IN ('delivered', 'accepted')
                   OR ({p_sim}::boolean AND ct.action_status IN ('simulated', 'simulated_accepted')))
        )::bigint AS unique_contacts_delivered
    FROM camp_touches ct
    GROUP BY ct.campaign_id
),
camp_events AS (
    SELECT
        op.campaign_id,
        e.contact_id,
        e.kind,
        e.is_twenty,
        e.is_simulated,
        coalesce((e.detail->>'opt_out') = 'true', false) AS opt_out
    FROM tw_ev e
    JOIN actions ra
      ON ra.workspace_id = $1
     AND ra.id = CASE WHEN e.detail->>'related_action_id' ~ '{UUID_REGEX}'
                       THEN (e.detail->>'related_action_id')::uuid END
     AND ra.contact_id = e.contact_id
     AND ra.created_at <= e.occurred_at
    JOIN outreach_plans op
      ON op.workspace_id = ra.workspace_id
     AND op.id = ra.plan_id
    JOIN scoped_campaigns sc ON sc.id = op.campaign_id
    WHERE e.kind IN ('message.inbound', 'message.bounced', 'contact.opted_out')
),
ev_by_camp AS (
    SELECT
        ce.campaign_id,
        count(*) FILTER (WHERE NOT ce.is_twenty AND NOT ce.is_simulated AND ce.kind = 'message.inbound')::bigint AS native_replies,
        count(*) FILTER (WHERE NOT ce.is_twenty AND ce.is_simulated AND ce.kind = 'message.inbound')::bigint AS simulated_replies,
        count(*) FILTER (
            WHERE NOT ce.is_twenty
              AND (NOT ce.is_simulated OR {p_sim}::boolean)
              AND ce.kind = 'message.inbound'
        )::bigint AS replies,
        count(DISTINCT ce.contact_id) FILTER (
            WHERE NOT ce.is_twenty
              AND (NOT ce.is_simulated OR {p_sim}::boolean)
              AND ce.kind = 'message.inbound'
        )::bigint AS unique_contacts_replied,
        count(*) FILTER (
            WHERE (NOT ce.is_simulated OR {p_sim}::boolean)
              AND (ce.kind = 'contact.opted_out' OR (ce.kind = 'message.inbound' AND ce.opt_out))
        )::bigint AS opt_outs,
        count(*) FILTER (
            WHERE (NOT ce.is_simulated OR {p_sim}::boolean)
              AND ce.kind = 'message.bounced'
        )::bigint AS bounces
    FROM camp_events ce
    GROUP BY ce.campaign_id
),
ev_tw_by_contact AS (
    SELECT
        e.contact_id,
        coalesce(sum(e.tw_outbound), 0)::bigint AS tw_outbound,
        coalesce(sum(e.tw_replies), 0)::bigint AS tw_replies,
        coalesce(sum(e.tw_items), 0)::bigint AS tw_items
    FROM tw_ev e
    WHERE {p_tw}::boolean AND e.is_twenty AND e.contact_id IS NOT NULL
    GROUP BY e.contact_id
),
camp_tw AS (
    SELECT
        cp.campaign_id,
        coalesce(sum(et.tw_outbound), 0)::bigint AS twenty_outbound,
        coalesce(sum(et.tw_replies), 0)::bigint AS twenty_replies,
        coalesce(sum(et.tw_items), 0)::bigint AS twenty_history
    FROM (
        SELECT DISTINCT op.campaign_id, op.contact_id
        FROM scoped_campaigns sc
        JOIN outreach_plans op ON op.workspace_id = $1 AND op.campaign_id = sc.id
    ) cp
    JOIN ev_tw_by_contact et ON et.contact_id = cp.contact_id
    GROUP BY cp.campaign_id
),
outc_by_camp AS (
    SELECT
        cr.campaign_id,
        count(DISTINCT cr.id) FILTER (WHERE cr.kind = 'meeting')::bigint AS meetings,
        count(DISTINCT cr.id) FILTER (WHERE cr.kind = 'deal')::bigint AS deals,
        coalesce(sum(cr.amount) FILTER (WHERE cr.kind = 'deal'), 0.0::double precision) AS deal_value
    FROM (
        SELECT DISTINCT op.campaign_id, r.id, r.kind, ({amount_sql}) AS amount
        FROM scoped_campaigns sc
        JOIN outreach_plans op ON op.workspace_id = $1 AND op.campaign_id = sc.id
        JOIN record_contacts rc ON rc.workspace_id = $1 AND rc.contact_id = op.contact_id
        JOIN records r ON r.workspace_id = $1 AND r.id = rc.record_id
        WHERE r.kind IN ('meeting', 'deal') AND {rec_date}
    ) cr
    GROUP BY cr.campaign_id
),
gr_by_camp AS (
    SELECT
        sc.id AS campaign_id,
        coalesce(g.active_grants, 0)::bigint AS active_grants,
        coalesce(u.grant_touches_used, 0)::bigint AS grant_touches_used
    FROM scoped_campaigns sc
    LEFT JOIN (
        SELECT g.campaign_id, count(*) FILTER (WHERE g.revoked_at IS NULL AND g.expires_at > now())::bigint AS active_grants
        FROM campaign_grants g
        WHERE g.workspace_id = $1
        GROUP BY g.campaign_id
    ) g ON g.campaign_id = sc.id
    LEFT JOIN (
        SELECT cg.campaign_id, count(*)::bigint AS grant_touches_used
        FROM campaign_grant_usage u
        JOIN campaign_grants cg ON cg.workspace_id = u.workspace_id AND cg.id = u.grant_id
        WHERE u.workspace_id = $1
        GROUP BY cg.campaign_id
    ) u ON u.campaign_id = sc.id
),
camp_metrics AS (
    SELECT
        sc.id,
        sc.name,
        sc.status,
        sc.audience_id,
        sc.audience_name,
        sc.version,
        sc.updated_at,
        coalesce(aud.audience_size, 0)::bigint AS audience_size,
        coalesce(pl.plans_total, 0)::bigint AS plans_total,
        coalesce(pl.plans_active, 0)::bigint AS plans_active,
        coalesce(pl.plans_paused, 0)::bigint AS plans_paused,
        coalesce(pl.plans_stopped, 0)::bigint AS plans_stopped,
        coalesce(pl.plans_completed, 0)::bigint AS plans_completed,
        coalesce(pl.plans_cancelled, 0)::bigint AS plans_cancelled,
        coalesce(pl.plans_approved, 0)::bigint AS plans_approved,
        coalesce(pl.plans_pending, 0)::bigint AS plans_pending,
        coalesce(pl.plans_rejected, 0)::bigint AS plans_rejected,
        coalesce(pl.plans_invalidated, 0)::bigint AS plans_invalidated,
        coalesce(tc.touches_scheduled, 0)::bigint AS touches_scheduled,
        coalesce(tc.touches_delivered_live, 0)::bigint AS touches_delivered_live,
        coalesce(tc.touches_accepted_live, 0)::bigint AS touches_accepted_live,
        coalesce(tc.touches_simulated, 0)::bigint AS touches_simulated,
        coalesce(tc.touches_simulated_accepted, 0)::bigint AS touches_simulated_accepted,
        coalesce(tc.touches_delivered, 0)::bigint AS touches_delivered,
        coalesce(tc.touches_unconfirmed, 0)::bigint AS touches_unconfirmed,
        coalesce(tc.touches_failed, 0)::bigint AS touches_failed,
        coalesce(tc.touches_held, 0)::bigint AS touches_held,
        coalesce(tc.unique_contacts_delivered, 0)::bigint AS unique_contacts_delivered,
        coalesce(ev.replies, 0)::bigint AS replies,
        coalesce(ev.simulated_replies, 0)::bigint AS simulated_replies,
        coalesce(ev.unique_contacts_replied, 0)::bigint AS unique_contacts_replied,
        coalesce(ev.opt_outs, 0)::bigint AS opt_outs,
        coalesce(ev.bounces, 0)::bigint AS bounces,
        coalesce(ctw.twenty_outbound, 0)::bigint AS twenty_outbound,
        coalesce(ctw.twenty_replies, 0)::bigint AS twenty_replies,
        coalesce(ctw.twenty_history, 0)::bigint AS twenty_history,
        coalesce(outc.meetings, 0)::bigint AS meetings,
        coalesce(outc.deals, 0)::bigint AS deals,
        coalesce(outc.deal_value, 0.0::double precision) AS deal_value,
        coalesce(gr.active_grants, 0)::bigint AS active_grants,
        coalesce(gr.grant_touches_used, 0)::bigint AS grant_touches_used,
        CASE WHEN coalesce(tc.unique_contacts_delivered, 0) > 0
            THEN round((coalesce(ev.unique_contacts_replied, 0)::numeric / tc.unique_contacts_delivered::numeric), 4)::double precision
            ELSE NULL
        END AS reply_rate
    FROM scoped_campaigns sc
    LEFT JOIN aud_sizes aud ON aud.audience_id = sc.audience_id
    LEFT JOIN pl_by_camp pl ON pl.campaign_id = sc.id
    LEFT JOIN tc_by_camp tc ON tc.campaign_id = sc.id
    LEFT JOIN ev_by_camp ev ON ev.campaign_id = sc.id
    LEFT JOIN camp_tw ctw ON ctw.campaign_id = sc.id
    LEFT JOIN outc_by_camp outc ON outc.campaign_id = sc.id
    LEFT JOIN gr_by_camp gr ON gr.campaign_id = sc.id
)
SELECT jsonb_build_object(
    'summary', jsonb_build_object(
        'campaigns_count', (SELECT count(*)::bigint FROM camp_metrics),
        'total_audience_members', (SELECT coalesce(sum(audience_size), 0)::bigint FROM camp_metrics),
        'total_plans', (SELECT coalesce(sum(plans_total), 0)::bigint FROM camp_metrics),
        'approved_plans', (SELECT coalesce(sum(plans_approved), 0)::bigint FROM camp_metrics),
        'touches_scheduled', (SELECT coalesce(sum(touches_scheduled), 0)::bigint FROM camp_metrics),
        'touches_delivered', (SELECT coalesce(sum(touches_delivered), 0)::bigint FROM camp_metrics),
        'touches_delivered_live', (SELECT coalesce(sum(touches_delivered_live), 0)::bigint FROM camp_metrics),
        'touches_accepted_live', (SELECT coalesce(sum(touches_accepted_live), 0)::bigint FROM camp_metrics),
        'touches_simulated', (SELECT coalesce(sum(touches_simulated), 0)::bigint FROM camp_metrics),
        'touches_simulated_accepted', (SELECT coalesce(sum(touches_simulated_accepted), 0)::bigint FROM camp_metrics),
        'touches_unconfirmed', (SELECT coalesce(sum(touches_unconfirmed), 0)::bigint FROM camp_metrics),
        'touches_failed', (SELECT coalesce(sum(touches_failed), 0)::bigint FROM camp_metrics),
        'touches_held', (SELECT coalesce(sum(touches_held), 0)::bigint FROM camp_metrics),
        'unique_contacts_delivered', (
            SELECT count(DISTINCT ct.contact_id)::bigint
            FROM camp_touches ct
            WHERE ct.in_date
              AND (ct.action_status IN ('delivered', 'accepted')
                   OR ({p_sim}::boolean AND ct.action_status IN ('simulated', 'simulated_accepted')))
        ),
        'unique_contacts_replied', (
            SELECT count(DISTINCT ce.contact_id)::bigint
            FROM camp_events ce
            WHERE NOT ce.is_twenty
              AND (NOT ce.is_simulated OR {p_sim}::boolean)
              AND ce.kind = 'message.inbound'
        ),
        'replies', (SELECT coalesce(sum(replies), 0)::bigint FROM camp_metrics),
        'simulated_replies', (SELECT coalesce(sum(simulated_replies), 0)::bigint FROM camp_metrics),
        'opt_outs', (SELECT coalesce(sum(opt_outs), 0)::bigint FROM camp_metrics),
        'bounces', (SELECT coalesce(sum(bounces), 0)::bigint FROM camp_metrics),
        'meetings', (SELECT coalesce(sum(meetings), 0)::bigint FROM camp_metrics),
        'deals', (SELECT coalesce(sum(deals), 0)::bigint FROM camp_metrics),
        'deal_value', (SELECT round(coalesce(sum(deal_value), 0)::numeric, 2)::double precision FROM camp_metrics),
        'twenty_history', (
            SELECT jsonb_build_object(
                'events', et.events,
                'detail_items', et.detail_items,
                'record_items', rt.record_items,
                'total', et.detail_items + rt.record_items
            )
            FROM (
                SELECT
                    count(*) FILTER (WHERE is_twenty)::bigint AS events,
                    coalesce(sum(tw_items), 0)::bigint AS detail_items
                FROM tw_ev
            ) et
            CROSS JOIN (
                SELECT coalesce(sum(tw_items), 0)::bigint AS record_items
                FROM tw_rec
                WHERE {p_tw_rec_on}::boolean
            ) rt
        )
    ),
    'campaigns', coalesce((
        SELECT jsonb_agg(p.item ORDER BY p.ord)
        FROM (
            SELECT
                jsonb_build_object(
                    'id', m.id,
                    'name', m.name,
                    'status', m.status,
                    'audience_id', m.audience_id,
                    'audience_name', m.audience_name,
                    'audience_size', m.audience_size,
                    'version', m.version,
                    'updated_at', m.updated_at,
                    'plans', jsonb_build_object(
                        'total', m.plans_total,
                        'active', m.plans_active,
                        'paused', m.plans_paused,
                        'stopped', m.plans_stopped,
                        'completed', m.plans_completed,
                        'cancelled', m.plans_cancelled,
                        'approved', m.plans_approved,
                        'pending', m.plans_pending,
                        'rejected', m.plans_rejected,
                        'invalidated', m.plans_invalidated
                    ),
                    'touches', jsonb_build_object(
                        'scheduled', m.touches_scheduled,
                        'delivered', m.touches_delivered,
                        'delivered_live', m.touches_delivered_live,
                        'accepted_live', m.touches_accepted_live,
                        'simulated', m.touches_simulated,
                        'simulated_accepted', m.touches_simulated_accepted,
                        'unconfirmed', m.touches_unconfirmed,
                        'failed', m.touches_failed,
                        'held', m.touches_held,
                        'unique_contacts_delivered', m.unique_contacts_delivered
                    ),
                    'engagement', jsonb_build_object(
                        'replies', m.replies,
                        'simulated_replies', m.simulated_replies,
                        'unique_contacts_replied', m.unique_contacts_replied,
                        'reply_rate', m.reply_rate,
                        'opt_outs', m.opt_outs,
                        'bounces', m.bounces,
                        'meetings', m.meetings,
                        'deals', m.deals,
                        'deal_value', round(m.deal_value::numeric, 2)::double precision
                    ),
                    'grants', jsonb_build_object(
                        'active', m.active_grants,
                        'touches_used', m.grant_touches_used
                    ),
                    'twenty_history', jsonb_build_object(
                        'outbound', m.twenty_outbound,
                        'replies', m.twenty_replies,
                        'total', m.twenty_history
                    )
                ) AS item,
                row_number() OVER (ORDER BY {order_expr}) AS ord
            FROM camp_metrics m
            ORDER BY {order_expr}
            LIMIT {p_limit}::bigint
        ) p
    ), '[]'::jsonb)
)"#
    ));

    let mut row = sql.fetch_one_json(t).await?;
    let deliv = row["summary"]["unique_contacts_delivered"]
        .as_i64()
        .unwrap_or(0);
    let reps = row["summary"]["unique_contacts_replied"]
        .as_i64()
        .unwrap_or(0);
    row["summary"]["reply_rate"] = rate(reps, deliv);

    Ok(json!({
        "scope": {
            "campaign_id": campaign_id,
            "status": status,
            "from": range.from,
            "to": range.to,
            "include_simulated": include_simulated,
            "include_twenty_history": include_twenty,
            "limit": limit,
        },
        "summary": row["summary"],
        "campaigns": row["campaigns"],
    }))
}

// ============================================================================
// Tool 7: report_pipeline
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PipelineReportInput {
    kind: Option<String>,
    stage: Option<String>,
    company_domain: Option<String>,
    date_range: Option<DateRangeInput>,
    date_field: Option<String>,
    stale_days: Option<i64>,
    group_by: Option<String>,
    include_simulated: Option<bool>,
    include_twenty_history: Option<bool>,
    limit: Option<i64>,
}

async fn run_pipeline_report(
    t: &mut PgConnection,
    w: Uuid,
    input: &PipelineReportInput,
    now: DateTime<Utc>,
) -> Result<Value> {
    let range = resolve_date_range(input.date_range.as_ref(), now)?;
    let limit = input.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let include_simulated = input.include_simulated.unwrap_or(false);
    let include_twenty = input.include_twenty_history.unwrap_or(true);
    let kind = input
        .kind
        .as_deref()
        .unwrap_or("deal")
        .trim()
        .to_ascii_lowercase();
    ensure!(
        RECORD_KINDS.contains(&kind.as_str()),
        "Unknown record kind: {kind}"
    );
    let stage = input
        .stage
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            ensure!(s.len() <= 120 && !s.contains('\0'), "Invalid stage");
            Ok(s.to_ascii_lowercase())
        })
        .transpose()?;
    let company_domain = input
        .company_domain
        .as_deref()
        .map(normalize_domain)
        .transpose()?;
    let date_col = match input.date_field.as_deref().unwrap_or("updated_at") {
        "created_at" => "r.created_at",
        "updated_at" => "r.updated_at",
        other => bail!("Invalid date_field: {other}"),
    };
    let stale_days = input.stale_days.unwrap_or(14).clamp(1, MAX_LOOKBACK_DAYS);
    let stale_cutoff = now - ChronoDuration::seconds(stale_days * 86_400);
    let group_by = input.group_by.as_deref().unwrap_or("stage");
    let group_expr = match group_by {
        "stage" => "coalesce(nullif(btrim(p.stage), ''), '(unstaged)')",
        "kind" => "p.kind",
        "company" => "coalesce(nullif(btrim(p.company_name), ''), '(unassigned)')",
        "company_domain" => "coalesce(p.primary_domain, '(no domain)')",
        "month" => "to_char(date_trunc('month', p.created_at AT TIME ZONE 'UTC'), 'YYYY-MM')",
        "week" => "to_char(date_trunc('week', p.created_at AT TIME ZONE 'UTC'), 'YYYY-MM-DD')",
        other => bail!("Invalid group_by: {other}"),
    };

    let amount_sql = deal_amount_sql("r");
    let tw_records = twenty_records_cte();
    let rec_dom_ctes = record_company_domains_ctes();

    let mut sql = SqlBuilder::new(w);
    let p_sim = sql.bind(SqlBind::Bool(include_simulated));
    let p_tw = sql.bind(SqlBind::Bool(include_twenty));
    let ev_by_rec = record_events_agg_cte(&p_sim);
    let p_kind = sql.bind(SqlBind::Text(kind.clone()));
    let p_stale = sql.bind(SqlBind::Timestamp(stale_cutoff));
    let mut rec_where = format!("r.workspace_id = $1 AND r.kind = {p_kind}::text");
    let date_clause = ts_window_clause(&mut sql, date_col, &range);
    rec_where.push_str(&format!(" AND {date_clause}"));
    if let Some(st) = &stage {
        let p = sql.bind(SqlBind::Text(st.clone()));
        rec_where.push_str(&format!(" AND lower(r.stage) = {p}::text"));
    }
    let dom_filter = if let Some(dom) = &company_domain {
        let p = sql.bind(SqlBind::Text(dom.clone()));
        format!(" AND {p}::text = ANY(p.company_domains)")
    } else {
        String::new()
    };
    let p_limit = sql.bind(SqlBind::Int(limit));

    sql.push(&format!(
        r#"WITH tw_rec AS ({tw_records}),
ev_by_record AS ({ev_by_rec}),
{rec_dom_ctes},
contact_companies_name AS (
    SELECT DISTINCT ON (rc.contact_id) rc.contact_id, ccomp.title AS company_title
    FROM record_contacts rc
    JOIN records ccomp ON ccomp.workspace_id = rc.workspace_id AND ccomp.id = rc.record_id AND ccomp.kind = 'company'
    WHERE rc.workspace_id = $1
    ORDER BY rc.contact_id, ccomp.title
),
rec_contact_company AS (
    SELECT DISTINCT ON (rc.record_id) rc.record_id, ccn.company_title
    FROM record_contacts rc
    JOIN contact_companies_name ccn ON ccn.contact_id = rc.contact_id
    WHERE rc.workspace_id = $1
    ORDER BY rc.record_id, ccn.company_title
),
pipe_raw AS (
    SELECT
        r.id,
        r.kind,
        r.title,
        r.stage,
        r.created_at,
        r.updated_at,
        r.contact_ids,
        ({amount_sql}) AS amount,
        CASE
            WHEN r.kind = 'company' THEN r.title
            WHEN pr.kind = 'company' THEN pr.title
            ELSE rcc.company_title
        END AS company_name,
        coalesce(dom.domains, ARRAY[]::text[]) AS company_domains,
        dom.domains[1] AS primary_domain,
        tr.is_twenty AS twenty_imported,
        CASE WHEN {p_tw}::boolean THEN tr.tw_items ELSE 0::bigint END AS twenty_detail_items,
        coalesce(ev.native_events, 0)::bigint AS native_events,
        CASE WHEN {p_tw}::boolean THEN coalesce(ev.twenty_event_items, 0)::bigint ELSE 0::bigint END AS twenty_event_items,
        GREATEST(r.updated_at, ev.last_event_at) < {p_stale}::timestamptz AS is_stale
    FROM record_details r
    JOIN tw_rec tr ON tr.id = r.id
    LEFT JOIN records pr ON pr.workspace_id = r.workspace_id AND pr.id = r.parent_id
    LEFT JOIN rec_domains dom ON dom.record_id = r.id
    LEFT JOIN rec_contact_company rcc ON rcc.record_id = r.id
    LEFT JOIN ev_by_record ev ON ev.rid = r.id::text
    WHERE {rec_where}
),
pipe AS (
    SELECT p.* FROM pipe_raw p WHERE TRUE {dom_filter}
),
grouped AS (
    SELECT
        {group_expr} AS grp,
        count(*)::bigint AS record_count,
        count(p.amount)::bigint AS valued_count,
        round(coalesce(sum(p.amount), 0)::numeric, 2)::double precision AS total_value,
        round(avg(p.amount)::numeric, 2)::double precision AS avg_value,
        count(*) FILTER (WHERE p.is_stale)::bigint AS stale_count,
        count(*) FILTER (WHERE p.twenty_imported)::bigint AS twenty_records,
        coalesce(sum(p.twenty_detail_items + p.twenty_event_items), 0)::bigint AS twenty_detail_items,
        coalesce(sum(p.native_events + p.twenty_detail_items + p.twenty_event_items), 0)::bigint AS total_history
    FROM pipe p
    GROUP BY 1
    ORDER BY total_value DESC, record_count DESC, grp ASC
    LIMIT {p_limit}::bigint
)
SELECT jsonb_build_object(
    'summary', jsonb_build_object(
        'record_count', (SELECT count(*)::bigint FROM pipe),
        'valued_count', (SELECT count(amount)::bigint FROM pipe),
        'unvalued_count', (SELECT count(*) FILTER (WHERE amount IS NULL)::bigint FROM pipe),
        'total_value', (SELECT round(coalesce(sum(amount), 0)::numeric, 2)::double precision FROM pipe),
        'avg_value', (SELECT round(avg(amount)::numeric, 2)::double precision FROM pipe),
        'min_value', (SELECT round(min(amount)::numeric, 2)::double precision FROM pipe),
        'max_value', (SELECT round(max(amount)::numeric, 2)::double precision FROM pipe),
        'unique_contacts', (
            SELECT count(DISTINCT cid)::bigint
            FROM pipe p, LATERAL unnest(p.contact_ids) cid
        ),
        'stale_count', (SELECT count(*) FILTER (WHERE is_stale)::bigint FROM pipe),
        'twenty_records', (SELECT count(*) FILTER (WHERE twenty_imported)::bigint FROM pipe),
        'twenty_detail_items', (SELECT coalesce(sum(twenty_detail_items + twenty_event_items), 0)::bigint FROM pipe),
        'total_history', (SELECT coalesce(sum(native_events + twenty_detail_items + twenty_event_items), 0)::bigint FROM pipe)
    ),
    'groups', coalesce((
        SELECT jsonb_agg(jsonb_build_object(
            'group', g.grp,
            'record_count', g.record_count,
            'valued_count', g.valued_count,
            'total_value', g.total_value,
            'avg_value', g.avg_value,
            'stale_count', g.stale_count,
            'twenty_records', g.twenty_records,
            'twenty_detail_items', g.twenty_detail_items,
            'total_history', g.total_history
        ) ORDER BY g.total_value DESC, g.record_count DESC, g.grp ASC)
        FROM grouped g
    ), '[]'::jsonb)
)"#
    ));

    let row = sql.fetch_one_json(t).await?;
    Ok(json!({
        "scope": {
            "kind": kind,
            "stage": stage,
            "company_domain": company_domain,
            "from": range.from,
            "to": range.to,
            "date_field": input.date_field.as_deref().unwrap_or("updated_at"),
            "stale_days": stale_days,
            "group_by": group_by,
            "include_simulated": include_simulated,
            "include_twenty_history": include_twenty,
            "limit": limit,
        },
        "summary": row["summary"],
        "groups": row["groups"],
    }))
}

// ============================================================================
// Tool 8: report_query (Deterministic NL Parser + Typed Reporting Engine)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum QueryDataset {
    Contacts,
    Records,
    Deals,
    Deliveries,
    Replies,
    Campaigns,
    Plans,
    Broadcasts,
    Events,
    Funnel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum QueryGroupDim {
    Status,
    Stage,
    Kind,
    Channel,
    Source,
    Provider,
    Company,
    CompanyDomain,
    EmailDomain,
    Suppressed,
    MissingEmail,
    Campaign,
    Sender,
    Topic,
    Approval,
    EventKind,
    Day,
    Week,
    Month,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum MeasureOp {
    Count,
    CountDistinct,
    Sum,
    Avg,
    Min,
    Max,
    Rate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum MeasureField {
    Records,
    Contacts,
    Value,
    Amount,
    Delivered,
    Failed,
    Replies,
    OptOuts,
    Bounces,
    Opened,
    Clicked,
    History,
    TwentyHistory,
    Plans,
    Touches,
    ReplyRate,
    DeliveryRate,
    OpenRate,
    ClickRate,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct MeasureSpec {
    op: MeasureOp,
    field: Option<MeasureField>,
    alias: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct QueryFilterSpec {
    field: String,
    op: String,
    value: Option<Value>,
    values: Option<Vec<Value>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReportQueryInput {
    question: Option<String>,
    dataset: Option<QueryDataset>,
    measures: Option<Vec<MeasureSpec>>,
    group_by: Option<Vec<QueryGroupDim>>,
    date_range: Option<DateRangeInput>,
    filters: Option<Vec<QueryFilterSpec>>,
    sort_by: Option<String>,
    sort_dir: Option<String>,
    limit: Option<i64>,
    include_simulated: Option<bool>,
    include_twenty_history: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
struct ResolvedQueryPlan {
    dataset: QueryDataset,
    measures: Vec<ResolvedMeasure>,
    group_by: Vec<QueryGroupDim>,
    date_range: ResolvedDateRange,
    filters: Vec<QueryFilterSpec>,
    sort_by: Option<String>,
    sort_dir: String,
    limit: i64,
    include_simulated: bool,
    include_twenty_history: bool,
    parsed_from_question: bool,
    matched_rules: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct ResolvedMeasure {
    op: MeasureOp,
    field: Option<MeasureField>,
    alias: String,
}

#[derive(Default)]
struct ParsedQuestion {
    dataset: Option<QueryDataset>,
    measures: Vec<MeasureSpec>,
    group_by: Vec<QueryGroupDim>,
    date_range: Option<DateRangeInput>,
    filters: Vec<QueryFilterSpec>,
    sort_by: Option<String>,
    sort_dir: Option<String>,
    limit: Option<i64>,
    matched_rules: Vec<String>,
}

fn contains_word(haystack: &str, needle: &str) -> bool {
    if needle.contains(' ') {
        return haystack.contains(needle);
    }
    haystack
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .any(|tok| tok == needle)
}

fn looks_like_raw_sql(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    let tokens: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|s| !s.is_empty())
        .collect();
    let has = |w: &str| tokens.contains(&w);
    if lower.contains(';')
        || lower.contains("--")
        || lower.contains("/*")
        || lower.contains("pg_catalog")
        || lower.contains("information_schema")
    {
        return true;
    }
    (has("select") && has("from"))
        || (has("union") && has("select"))
        || (has("drop") && has("table"))
        || (has("delete") && has("from"))
        || (has("insert") && has("into"))
        || (has("update") && has("set"))
        || (has("alter") && has("table"))
        || (has("truncate") && has("table"))
}

fn extract_number_after<'a>(words: &'a [&'a str], keywords: &[&str]) -> Option<i64> {
    for (idx, w) in words.iter().enumerate() {
        if keywords.contains(w)
            && let Some(next) = words.get(idx + 1)
            && let Ok(n) = next.parse::<i64>()
        {
            return Some(n);
        }
    }
    None
}

fn extract_iso_dates(raw: &str) -> Vec<String> {
    raw.split(|c: char| !c.is_ascii_digit() && c != '-')
        .filter(|tok| {
            tok.len() == 10
                && tok.as_bytes()[4] == b'-'
                && tok.as_bytes()[7] == b'-'
                && NaiveDate::parse_from_str(tok, "%Y-%m-%d").is_ok()
        })
        .map(str::to_owned)
        .collect()
}

fn extract_domain_token(raw: &str) -> Option<String> {
    let words: Vec<&str> = raw.split_whitespace().collect();
    for (i, w) in words.iter().enumerate() {
        let lw = w
            .trim_matches(|c: char| !c.is_ascii_alphanumeric())
            .to_ascii_lowercase();
        let trigger = matches!(lw.as_str(), "domain" | "at" | "for" | "from" | "to");
        if trigger && let Some(next) = words.get(i + 1) {
            let cand =
                next.trim_matches(|c: char| matches!(c, '?' | ',' | ';' | '"' | '\'' | ')' | '('));
            if cand.contains('.')
                && !cand.contains('@')
                && !cand.chars().all(|c| c.is_ascii_digit() || c == '.')
                && let Ok(norm) = normalize_domain(cand)
            {
                return Some(norm);
            }
        }
    }
    None
}

fn parse_english_question(question: &str) -> Result<ParsedQuestion> {
    let trimmed = question.trim();
    ensure!(
        !trimmed.is_empty() && trimmed.len() <= MAX_QUESTION_LEN && !trimmed.contains('\0'),
        "Invalid question"
    );
    ensure!(
        !looks_like_raw_sql(trimmed),
        "Arbitrary SQL is not supported. Ask a plain-English CRM question or supply typed dataset/measures/group_by/filters."
    );

    let lower = trimmed.to_ascii_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .filter(|s| !s.is_empty())
        .collect();
    let mut out = ParsedQuestion::default();

    // 1. Row limits & sort direction ("top N", "bottom N", "limit N")
    if let Some(n) = extract_number_after(&words, &["top", "first"]) {
        out.limit = Some(n.clamp(1, MAX_LIMIT));
        out.sort_dir = Some("desc".to_owned());
        out.matched_rules.push(format!("limit:top_{n}"));
    } else if let Some(n) = extract_number_after(&words, &["bottom", "lowest"]) {
        out.limit = Some(n.clamp(1, MAX_LIMIT));
        out.sort_dir = Some("asc".to_owned());
        out.matched_rules.push(format!("limit:bottom_{n}"));
    } else if let Some(n) = extract_number_after(&words, &["limit"]) {
        out.limit = Some(n.clamp(1, MAX_LIMIT));
        out.matched_rules.push(format!("limit:{n}"));
    }

    // 2. Date range extraction
    let iso_dates = extract_iso_dates(trimmed);
    if iso_dates.len() >= 2 {
        out.date_range = Some(DateRangeInput {
            from: Some(iso_dates[0].clone()),
            to: Some(iso_dates[1].clone()),
            last_days: None,
            preset: None,
        });
        out.matched_rules.push("date:between_iso".to_owned());
    } else if iso_dates.len() == 1
        && (contains_word(&lower, "since")
            || contains_word(&lower, "after")
            || contains_word(&lower, "from"))
    {
        out.date_range = Some(DateRangeInput {
            from: Some(iso_dates[0].clone()),
            to: None,
            last_days: None,
            preset: None,
        });
        out.matched_rules.push("date:since_iso".to_owned());
    } else if let Some(n) = extract_number_after(&words, &["last", "past"]) {
        let idx = words
            .iter()
            .position(|w| *w == "last" || *w == "past")
            .unwrap_or(0);
        let unit = words.get(idx + 2).copied().unwrap_or("days");
        let mult = if unit.starts_with("week") {
            7
        } else if unit.starts_with("month") {
            30
        } else {
            1
        };
        let days = (n.saturating_mul(mult)).clamp(1, MAX_LOOKBACK_DAYS);
        out.date_range = Some(DateRangeInput {
            from: None,
            to: None,
            last_days: Some(days),
            preset: None,
        });
        out.matched_rules.push(format!("date:last_{days}_days"));
    } else if contains_word(&lower, "today") {
        out.date_range = Some(DateRangeInput {
            preset: Some(DatePreset::Today),
            ..Default::default()
        });
        out.matched_rules.push("date:today".to_owned());
    } else if contains_word(&lower, "yesterday") {
        out.date_range = Some(DateRangeInput {
            preset: Some(DatePreset::Yesterday),
            ..Default::default()
        });
        out.matched_rules.push("date:yesterday".to_owned());
    } else if lower.contains("last week") || lower.contains("past week") {
        out.date_range = Some(DateRangeInput {
            preset: Some(DatePreset::Last7Days),
            ..Default::default()
        });
        out.matched_rules.push("date:last_7_days".to_owned());
    } else if lower.contains("this month") {
        out.date_range = Some(DateRangeInput {
            preset: Some(DatePreset::ThisMonth),
            ..Default::default()
        });
        out.matched_rules.push("date:this_month".to_owned());
    } else if lower.contains("last month") {
        out.date_range = Some(DateRangeInput {
            preset: Some(DatePreset::LastMonth),
            ..Default::default()
        });
        out.matched_rules.push("date:last_month".to_owned());
    } else if lower.contains("this quarter") {
        out.date_range = Some(DateRangeInput {
            preset: Some(DatePreset::ThisQuarter),
            ..Default::default()
        });
        out.matched_rules.push("date:this_quarter".to_owned());
    } else if lower.contains("this year") || contains_word(&lower, "ytd") {
        out.date_range = Some(DateRangeInput {
            preset: Some(DatePreset::ThisYear),
            ..Default::default()
        });
        out.matched_rules.push("date:this_year".to_owned());
    }

    // 3. Group-by extraction
    let group_rules: [(&[&str], QueryGroupDim, &str); 19] = [
        (
            &["by stage", "per stage", "across stage"],
            QueryGroupDim::Stage,
            "group:stage",
        ),
        (
            &["by status", "per status"],
            QueryGroupDim::Status,
            "group:status",
        ),
        (
            &["by kind", "by type", "per kind"],
            QueryGroupDim::Kind,
            "group:kind",
        ),
        (
            &["by channel", "per channel"],
            QueryGroupDim::Channel,
            "group:channel",
        ),
        (
            &["by source", "per source"],
            QueryGroupDim::Source,
            "group:source",
        ),
        (
            &["by provider", "per provider"],
            QueryGroupDim::Provider,
            "group:provider",
        ),
        (
            &["by email domain", "per email domain"],
            QueryGroupDim::EmailDomain,
            "group:email_domain",
        ),
        (
            &[
                "by company domain",
                "per company domain",
                "by domain",
                "per domain",
            ],
            QueryGroupDim::CompanyDomain,
            "group:company_domain",
        ),
        (
            &["by company", "per company"],
            QueryGroupDim::Company,
            "group:company",
        ),
        (
            &["by campaign", "per campaign"],
            QueryGroupDim::Campaign,
            "group:campaign",
        ),
        (
            &["by sender", "per sender"],
            QueryGroupDim::Sender,
            "group:sender",
        ),
        (
            &["by topic", "per topic"],
            QueryGroupDim::Topic,
            "group:topic",
        ),
        (
            &["by approval", "per approval"],
            QueryGroupDim::Approval,
            "group:approval",
        ),
        (
            &["by event kind", "by event type", "by event"],
            QueryGroupDim::EventKind,
            "group:event_kind",
        ),
        (
            &["by suppression", "by suppressed"],
            QueryGroupDim::Suppressed,
            "group:suppressed",
        ),
        (
            &["by missing email"],
            QueryGroupDim::MissingEmail,
            "group:missing_email",
        ),
        (
            &["by day", "per day", "daily"],
            QueryGroupDim::Day,
            "group:day",
        ),
        (
            &["by week", "per week", "weekly"],
            QueryGroupDim::Week,
            "group:week",
        ),
        (
            &["by month", "per month", "monthly", "over time"],
            QueryGroupDim::Month,
            "group:month",
        ),
    ];
    for (patterns, dim, rule) in group_rules {
        if patterns.iter().any(|p| contains_word(&lower, p)) && !out.group_by.contains(&dim) {
            if dim == QueryGroupDim::Company && out.group_by.contains(&QueryGroupDim::CompanyDomain)
            {
                continue;
            }
            out.group_by.push(dim);
            out.matched_rules.push(rule.to_owned());
            if out.group_by.len() == 3 {
                break;
            }
        }
    }

    // 4. Dataset resolution (priority-ordered deterministic rules)
    let mentions_by_campaign = lower.contains("by campaign") || lower.contains("per campaign");
    let mentions_open_rate = lower.contains("open rate")
        || (contains_word(&lower, "open")
            && (contains_word(&lower, "rate") || contains_word(&lower, "rates")));
    let mentions_click_rate = lower.contains("click rate")
        || (contains_word(&lower, "click")
            && (contains_word(&lower, "rate") || contains_word(&lower, "rates")));
    let dataset = if contains_word(&lower, "funnel") || contains_word(&lower, "conversion") {
        out.matched_rules.push("dataset:funnel".to_owned());
        Some(QueryDataset::Funnel)
    } else if contains_word(&lower, "pipeline")
        || contains_word(&lower, "deal")
        || contains_word(&lower, "deals")
        || contains_word(&lower, "revenue")
        || contains_word(&lower, "arr")
        || contains_word(&lower, "mrr")
    {
        out.matched_rules.push("dataset:deals".to_owned());
        Some(QueryDataset::Deals)
    } else if contains_word(&lower, "broadcast")
        || contains_word(&lower, "broadcasts")
        || contains_word(&lower, "newsletter")
        || contains_word(&lower, "newsletters")
        || contains_word(&lower, "edition")
        || mentions_open_rate
        || mentions_click_rate
    {
        out.matched_rules.push("dataset:broadcasts".to_owned());
        Some(QueryDataset::Broadcasts)
    } else if (contains_word(&lower, "campaign") || contains_word(&lower, "campaigns"))
        && !mentions_by_campaign
        && !contains_word(&lower, "delivery")
        && !contains_word(&lower, "deliveries")
    {
        out.matched_rules.push("dataset:campaigns".to_owned());
        Some(QueryDataset::Campaigns)
    } else if contains_word(&lower, "reply")
        || contains_word(&lower, "replies")
        || contains_word(&lower, "response")
        || contains_word(&lower, "responses")
        || contains_word(&lower, "inbound")
        || lower.contains("opt-out")
        || lower.contains("opt out")
    {
        out.matched_rules.push("dataset:replies".to_owned());
        Some(QueryDataset::Replies)
    } else if contains_word(&lower, "delivery")
        || contains_word(&lower, "deliveries")
        || contains_word(&lower, "delivered")
        || contains_word(&lower, "bounce")
        || contains_word(&lower, "bounces")
        || contains_word(&lower, "outreach")
        || contains_word(&lower, "message")
        || contains_word(&lower, "messages")
    {
        out.matched_rules.push("dataset:deliveries".to_owned());
        Some(QueryDataset::Deliveries)
    } else if contains_word(&lower, "plan")
        || contains_word(&lower, "plans")
        || contains_word(&lower, "approval")
        || contains_word(&lower, "approvals")
    {
        out.matched_rules.push("dataset:plans".to_owned());
        Some(QueryDataset::Plans)
    } else if contains_word(&lower, "contact")
        || contains_word(&lower, "contacts")
        || contains_word(&lower, "people")
        || contains_word(&lower, "person")
        || contains_word(&lower, "lead")
        || contains_word(&lower, "leads")
        || contains_word(&lower, "prospect")
        || contains_word(&lower, "prospects")
        || lower.contains("missing email")
        || lower.contains("without email")
        || contains_word(&lower, "suppressed")
    {
        out.matched_rules.push("dataset:contacts".to_owned());
        Some(QueryDataset::Contacts)
    } else if contains_word(&lower, "record")
        || contains_word(&lower, "records")
        || contains_word(&lower, "company")
        || contains_word(&lower, "companies")
        || contains_word(&lower, "meeting")
        || contains_word(&lower, "meetings")
        || contains_word(&lower, "task")
        || contains_word(&lower, "tasks")
        || contains_word(&lower, "ticket")
        || contains_word(&lower, "tickets")
    {
        out.matched_rules.push("dataset:records".to_owned());
        Some(QueryDataset::Records)
    } else if contains_word(&lower, "event")
        || contains_word(&lower, "events")
        || contains_word(&lower, "activity")
        || contains_word(&lower, "activities")
        || contains_word(&lower, "history")
        || contains_word(&lower, "twenty")
    {
        out.matched_rules.push("dataset:events".to_owned());
        Some(QueryDataset::Events)
    } else {
        None
    };
    out.dataset = dataset;

    // 5. Inline filter extraction (only emitting dataset-compatible filters)
    if out.dataset == Some(QueryDataset::Contacts) {
        if lower.contains("missing email")
            || lower.contains("without email")
            || lower.contains("no email")
        {
            out.filters.push(QueryFilterSpec {
                field: "missing_email".to_owned(),
                op: "eq".to_owned(),
                value: Some(json!(true)),
                values: None,
            });
            out.matched_rules
                .push("filter:missing_email=true".to_owned());
        } else if lower.contains("with email") || lower.contains("has email") {
            out.filters.push(QueryFilterSpec {
                field: "missing_email".to_owned(),
                op: "eq".to_owned(),
                value: Some(json!(false)),
                values: None,
            });
            out.matched_rules
                .push("filter:missing_email=false".to_owned());
        }
        if lower.contains("unsuppressed")
            || lower.contains("not suppressed")
            || lower.contains("reachable")
        {
            out.filters.push(QueryFilterSpec {
                field: "suppressed".to_owned(),
                op: "eq".to_owned(),
                value: Some(json!(false)),
                values: None,
            });
            out.matched_rules.push("filter:suppressed=false".to_owned());
        } else if contains_word(&lower, "suppressed") {
            out.filters.push(QueryFilterSpec {
                field: "suppressed".to_owned(),
                op: "eq".to_owned(),
                value: Some(json!(true)),
                values: None,
            });
            out.matched_rules.push("filter:suppressed=true".to_owned());
        }
    }
    if matches!(
        out.dataset,
        Some(
            QueryDataset::Deliveries
                | QueryDataset::Replies
                | QueryDataset::Events
                | QueryDataset::Funnel
        )
    ) {
        for ch in CHANNELS {
            if lower.contains(&format!("via {ch}"))
                || lower.contains(&format!("on {ch}"))
                || lower.contains(&format!("{ch} channel"))
            {
                out.filters.push(QueryFilterSpec {
                    field: "channel".to_owned(),
                    op: "eq".to_owned(),
                    value: Some(json!(ch)),
                    values: None,
                });
                out.matched_rules.push(format!("filter:channel={ch}"));
                break;
            }
        }
    }
    if out.dataset == Some(QueryDataset::Records) {
        for (word, kind) in [
            ("meeting", "meeting"),
            ("meetings", "meeting"),
            ("task", "task"),
            ("tasks", "task"),
            ("ticket", "ticket"),
            ("tickets", "ticket"),
            ("company", "company"),
            ("companies", "company"),
        ] {
            if contains_word(&lower, word)
                && !lower.contains("by company")
                && !lower.contains("company domain")
            {
                out.filters.push(QueryFilterSpec {
                    field: "kind".to_owned(),
                    op: "eq".to_owned(),
                    value: Some(json!(kind)),
                    values: None,
                });
                out.matched_rules.push(format!("filter:kind={kind}"));
                break;
            }
        }
    }
    if matches!(
        out.dataset,
        Some(
            QueryDataset::Contacts
                | QueryDataset::Records
                | QueryDataset::Deals
                | QueryDataset::Funnel
        )
    ) && let Some(dom) = extract_domain_token(trimmed)
    {
        out.filters.push(QueryFilterSpec {
            field: "company_domain".to_owned(),
            op: "eq".to_owned(),
            value: Some(json!(dom)),
            values: None,
        });
        out.matched_rules
            .push(format!("filter:company_domain={dom}"));
    }
    if (lower.contains("imported from twenty") || lower.contains("only twenty"))
        && matches!(
            out.dataset,
            Some(
                QueryDataset::Contacts
                    | QueryDataset::Records
                    | QueryDataset::Deals
                    | QueryDataset::Deliveries
                    | QueryDataset::Replies
                    | QueryDataset::Campaigns
                    | QueryDataset::Events
            )
        )
    {
        out.filters.push(QueryFilterSpec {
            field: "has_twenty_history".to_owned(),
            op: "eq".to_owned(),
            value: Some(json!(true)),
            values: None,
        });
        out.matched_rules
            .push("filter:has_twenty_history=true".to_owned());
    }
    if lower.contains("active campaigns") && out.dataset == Some(QueryDataset::Campaigns) {
        out.filters.push(QueryFilterSpec {
            field: "status".to_owned(),
            op: "eq".to_owned(),
            value: Some(json!("active")),
            values: None,
        });
        out.matched_rules.push("filter:status=active".to_owned());
    }
    if (lower.contains("pending approval") || lower.contains("pending plans"))
        && out.dataset == Some(QueryDataset::Plans)
    {
        out.filters.push(QueryFilterSpec {
            field: "approval".to_owned(),
            op: "eq".to_owned(),
            value: Some(json!("pending")),
            values: None,
        });
        out.matched_rules.push("filter:approval=pending".to_owned());
    }

    // 6. Measures extraction (only emitting dataset-compatible measures)
    if (lower.contains("reply rate") || lower.contains("response rate"))
        && matches!(
            out.dataset,
            Some(QueryDataset::Replies | QueryDataset::Campaigns | QueryDataset::Contacts)
        )
    {
        out.measures.push(MeasureSpec {
            op: MeasureOp::Rate,
            field: Some(MeasureField::ReplyRate),
            alias: Some("reply_rate".to_owned()),
        });
        out.sort_by = Some("reply_rate".to_owned());
        out.matched_rules.push("measure:reply_rate".to_owned());
    }
    if lower.contains("delivery rate")
        && matches!(
            out.dataset,
            Some(QueryDataset::Deliveries | QueryDataset::Broadcasts)
        )
    {
        out.measures.push(MeasureSpec {
            op: MeasureOp::Rate,
            field: Some(MeasureField::DeliveryRate),
            alias: Some("delivery_rate".to_owned()),
        });
        out.sort_by = Some("delivery_rate".to_owned());
        out.matched_rules.push("measure:delivery_rate".to_owned());
    }
    if mentions_open_rate && out.dataset == Some(QueryDataset::Broadcasts) {
        out.measures.push(MeasureSpec {
            op: MeasureOp::Rate,
            field: Some(MeasureField::OpenRate),
            alias: Some("open_rate".to_owned()),
        });
        out.matched_rules.push("measure:open_rate".to_owned());
    }
    if mentions_click_rate && out.dataset == Some(QueryDataset::Broadcasts) {
        out.measures.push(MeasureSpec {
            op: MeasureOp::Rate,
            field: Some(MeasureField::ClickRate),
            alias: Some("click_rate".to_owned()),
        });
        out.matched_rules.push("measure:click_rate".to_owned());
    }
    if matches!(
        out.dataset,
        Some(QueryDataset::Deals | QueryDataset::Records)
    ) && (lower.contains("value")
        || lower.contains("pipeline")
        || lower.contains("revenue")
        || lower.contains("amount"))
    {
        if lower.contains("average") || contains_word(&lower, "avg") {
            out.measures.push(MeasureSpec {
                op: MeasureOp::Avg,
                field: Some(MeasureField::Value),
                alias: Some("avg_value".to_owned()),
            });
            out.sort_by = Some("avg_value".to_owned());
        } else {
            out.measures.push(MeasureSpec {
                op: MeasureOp::Sum,
                field: Some(MeasureField::Value),
                alias: Some("total_value".to_owned()),
            });
            out.sort_by = Some("total_value".to_owned());
        }
        out.matched_rules.push("measure:value".to_owned());
    }
    if (contains_word(&lower, "twenty") || contains_word(&lower, "history"))
        && out.dataset != Some(QueryDataset::Funnel)
    {
        out.measures.push(MeasureSpec {
            op: MeasureOp::Sum,
            field: Some(MeasureField::TwentyHistory),
            alias: Some("twenty_history".to_owned()),
        });
        out.measures.push(MeasureSpec {
            op: MeasureOp::Sum,
            field: Some(MeasureField::History),
            alias: Some("total_history".to_owned()),
        });
        out.matched_rules
            .push("measure:history_with_twenty".to_owned());
    }
    if out.dataset == Some(QueryDataset::Campaigns) {
        if (contains_word(&lower, "replies") || contains_word(&lower, "reply"))
            && !lower.contains("reply rate")
        {
            out.measures.push(MeasureSpec {
                op: MeasureOp::Sum,
                field: Some(MeasureField::Replies),
                alias: Some("replies".to_owned()),
            });
            out.sort_by = Some("replies".to_owned());
            out.matched_rules
                .push("measure:campaign_replies".to_owned());
        } else if contains_word(&lower, "delivered") {
            out.measures.push(MeasureSpec {
                op: MeasureOp::Sum,
                field: Some(MeasureField::Delivered),
                alias: Some("delivered".to_owned()),
            });
            out.sort_by = Some("delivered".to_owned());
            out.matched_rules
                .push("measure:campaign_delivered".to_owned());
        }
        if out.group_by.is_empty() {
            out.group_by.push(QueryGroupDim::Campaign);
            out.matched_rules.push("group:default_campaign".to_owned());
        }
    }
    if out.dataset == Some(QueryDataset::Deals)
        && out.group_by.is_empty()
        && lower.contains("pipeline")
    {
        out.group_by.push(QueryGroupDim::Stage);
        out.matched_rules.push("group:default_stage".to_owned());
    }

    Ok(out)
}

fn default_alias(op: MeasureOp, field: Option<MeasureField>) -> String {
    match (op, field) {
        (MeasureOp::Count, None) => "count".to_owned(),
        (MeasureOp::Rate, Some(f)) => serde_json::to_value(f)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "rate".to_owned()),
        (op, Some(f)) => {
            let op_s = serde_json::to_value(op)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_else(|| "m".to_owned());
            let f_s = serde_json::to_value(f)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_else(|| "val".to_owned());
            format!("{op_s}_{f_s}")
        }
        (op, None) => serde_json::to_value(op)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "value".to_owned()),
    }
}

fn validate_alias(raw: &str) -> Result<String> {
    let s = raw.trim();
    ensure!(
        !s.is_empty()
            && s.len() <= 48
            && s.as_bytes()[0].is_ascii_lowercase()
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
        "Invalid measure alias: {raw}"
    );
    Ok(s.to_owned())
}

fn resolve_query_plan(input: &ReportQueryInput, now: DateTime<Utc>) -> Result<ResolvedQueryPlan> {
    ensure!(
        input.question.is_some() || input.dataset.is_some(),
        "Provide either a natural-language question or an explicit dataset"
    );

    let parsed = match input.question.as_deref() {
        Some(q) => Some(parse_english_question(q)?),
        None => None,
    };

    let dataset = input
        .dataset
        .or_else(|| parsed.as_ref().and_then(|p| p.dataset))
        .ok_or_else(|| {
            anyhow!(
                "Could not deterministically map question to a CRM dataset. Specify a dataset \
                 (contacts, records, deals, deliveries, replies, campaigns, plans, broadcasts, \
                 events, funnel) or ask about contacts, pipeline/deals, campaigns, deliveries, \
                 replies, broadcasts, records, events, or funnel."
            )
        })?;

    let mut group_by = if let Some(explicit) = &input.group_by {
        ensure!(explicit.len() <= 3, "At most 3 group_by dimensions allowed");
        explicit.clone()
    } else {
        parsed
            .as_ref()
            .map(|p| p.group_by.clone())
            .unwrap_or_default()
    };
    group_by.dedup();

    let raw_measures = if let Some(explicit) = &input.measures {
        ensure!(
            !explicit.is_empty() && explicit.len() <= 10,
            "Supply 1..=10 measures"
        );
        explicit.clone()
    } else {
        let mut ms = parsed
            .as_ref()
            .map(|p| p.measures.clone())
            .unwrap_or_default();
        if !ms
            .iter()
            .any(|m| m.op == MeasureOp::Count && m.field.is_none())
        {
            ms.insert(
                0,
                MeasureSpec {
                    op: MeasureOp::Count,
                    field: None,
                    alias: Some("count".to_owned()),
                },
            );
        }
        ms
    };

    let mut measures = Vec::with_capacity(raw_measures.len());
    let mut seen_aliases = Vec::new();
    for m in raw_measures {
        let alias = match m.alias.as_deref() {
            Some(a) => validate_alias(a)?,
            None => default_alias(m.op, m.field),
        };
        ensure!(
            !seen_aliases.contains(&alias),
            "Duplicate measure alias: {alias}"
        );
        seen_aliases.push(alias.clone());
        measures.push(ResolvedMeasure {
            op: m.op,
            field: m.field,
            alias,
        });
    }

    let date_input = input
        .date_range
        .as_ref()
        .or_else(|| parsed.as_ref().and_then(|p| p.date_range.as_ref()));
    let date_range = resolve_date_range(date_input, now)?;

    let mut filters = parsed
        .as_ref()
        .map(|p| p.filters.clone())
        .unwrap_or_default();
    if let Some(explicit) = &input.filters {
        ensure!(explicit.len() <= 10, "At most 10 filters allowed");
        filters.extend(explicit.iter().cloned());
    }
    ensure!(filters.len() <= 15, "At most 15 combined filters allowed");

    let limit = input
        .limit
        .or_else(|| parsed.as_ref().and_then(|p| p.limit))
        .unwrap_or(DEFAULT_LIMIT)
        .clamp(1, MAX_LIMIT);
    let sort_dir = input
        .sort_dir
        .clone()
        .or_else(|| parsed.as_ref().and_then(|p| p.sort_dir.clone()))
        .unwrap_or_else(|| "desc".to_owned());
    ensure!(
        matches!(sort_dir.as_str(), "asc" | "desc"),
        "Invalid sort_dir: {sort_dir}"
    );
    let sort_by = input
        .sort_by
        .clone()
        .or_else(|| parsed.as_ref().and_then(|p| p.sort_by.clone()));
    let include_simulated = input.include_simulated.unwrap_or(false);
    let include_twenty_history = input.include_twenty_history.unwrap_or(true);
    let matched_rules = parsed
        .as_ref()
        .map(|p| p.matched_rules.clone())
        .unwrap_or_default();

    Ok(ResolvedQueryPlan {
        dataset,
        measures,
        group_by,
        date_range,
        filters,
        sort_by,
        sort_dir,
        limit,
        include_simulated,
        include_twenty_history,
        parsed_from_question: input.question.is_some(),
        matched_rules,
    })
}

fn dim_key(dim: QueryGroupDim) -> &'static str {
    match dim {
        QueryGroupDim::Status => "status",
        QueryGroupDim::Stage => "stage",
        QueryGroupDim::Kind => "kind",
        QueryGroupDim::Channel => "channel",
        QueryGroupDim::Source => "source",
        QueryGroupDim::Provider => "provider",
        QueryGroupDim::Company => "company",
        QueryGroupDim::CompanyDomain => "company_domain",
        QueryGroupDim::EmailDomain => "email_domain",
        QueryGroupDim::Suppressed => "suppressed",
        QueryGroupDim::MissingEmail => "missing_email",
        QueryGroupDim::Campaign => "campaign",
        QueryGroupDim::Sender => "sender",
        QueryGroupDim::Topic => "topic",
        QueryGroupDim::Approval => "approval",
        QueryGroupDim::EventKind => "event_kind",
        QueryGroupDim::Day => "day",
        QueryGroupDim::Week => "week",
        QueryGroupDim::Month => "month",
    }
}

fn dataset_dim_sql(dataset: QueryDataset, dim: QueryGroupDim) -> Result<&'static str> {
    let expr = match (dataset, dim) {
        (QueryDataset::Contacts, QueryGroupDim::Company) => {
            "coalesce(nullif(btrim(d.company), ''), '(none)')"
        }
        (QueryDataset::Contacts, QueryGroupDim::CompanyDomain) => {
            "coalesce(d.company_domain, '(none)')"
        }
        (QueryDataset::Contacts, QueryGroupDim::EmailDomain) => {
            "coalesce(d.email_domain, '(missing)')"
        }
        (QueryDataset::Contacts, QueryGroupDim::Suppressed) => {
            "CASE WHEN d.suppressed THEN 'suppressed' ELSE 'active' END"
        }
        (QueryDataset::Contacts, QueryGroupDim::MissingEmail) => {
            "CASE WHEN d.missing_email THEN 'missing_email' ELSE 'has_email' END"
        }
        (QueryDataset::Contacts, QueryGroupDim::Day) => {
            "to_char(date_trunc('day', d.ts AT TIME ZONE 'UTC'), 'YYYY-MM-DD')"
        }
        (QueryDataset::Contacts, QueryGroupDim::Week) => {
            "to_char(date_trunc('week', d.ts AT TIME ZONE 'UTC'), 'YYYY-MM-DD')"
        }
        (QueryDataset::Contacts, QueryGroupDim::Month) => {
            "to_char(date_trunc('month', d.ts AT TIME ZONE 'UTC'), 'YYYY-MM')"
        }

        (QueryDataset::Records | QueryDataset::Deals, QueryGroupDim::Kind) => "d.kind",
        (QueryDataset::Records | QueryDataset::Deals, QueryGroupDim::Stage) => {
            "coalesce(nullif(btrim(d.stage), ''), '(unstaged)')"
        }
        (QueryDataset::Records | QueryDataset::Deals, QueryGroupDim::Company) => {
            "coalesce(nullif(btrim(d.company), ''), '(none)')"
        }
        (QueryDataset::Records | QueryDataset::Deals, QueryGroupDim::CompanyDomain) => {
            "coalesce(d.company_domain, '(none)')"
        }
        (QueryDataset::Records | QueryDataset::Deals, QueryGroupDim::Day) => {
            "to_char(date_trunc('day', d.ts AT TIME ZONE 'UTC'), 'YYYY-MM-DD')"
        }
        (QueryDataset::Records | QueryDataset::Deals, QueryGroupDim::Week) => {
            "to_char(date_trunc('week', d.ts AT TIME ZONE 'UTC'), 'YYYY-MM-DD')"
        }
        (QueryDataset::Records | QueryDataset::Deals, QueryGroupDim::Month) => {
            "to_char(date_trunc('month', d.ts AT TIME ZONE 'UTC'), 'YYYY-MM')"
        }

        (QueryDataset::Deliveries, QueryGroupDim::Status) => "d.status",
        (QueryDataset::Deliveries, QueryGroupDim::Channel) => "d.channel",
        (QueryDataset::Deliveries, QueryGroupDim::Source) => "d.source",
        (QueryDataset::Deliveries, QueryGroupDim::Provider) => "d.provider",
        (QueryDataset::Deliveries, QueryGroupDim::Campaign) => {
            "coalesce(d.campaign_name, '(none)')"
        }
        (QueryDataset::Deliveries, QueryGroupDim::Sender) => "coalesce(d.sender_name, '(none)')",
        (QueryDataset::Deliveries, QueryGroupDim::Day) => {
            "to_char(date_trunc('day', d.ts AT TIME ZONE 'UTC'), 'YYYY-MM-DD')"
        }
        (QueryDataset::Deliveries, QueryGroupDim::Week) => {
            "to_char(date_trunc('week', d.ts AT TIME ZONE 'UTC'), 'YYYY-MM-DD')"
        }
        (QueryDataset::Deliveries, QueryGroupDim::Month) => {
            "to_char(date_trunc('month', d.ts AT TIME ZONE 'UTC'), 'YYYY-MM')"
        }

        (QueryDataset::Replies, QueryGroupDim::Channel) => "d.channel",
        (QueryDataset::Replies, QueryGroupDim::Source) => "d.source",
        (QueryDataset::Replies, QueryGroupDim::Campaign) => "coalesce(d.campaign_name, '(none)')",
        (QueryDataset::Replies, QueryGroupDim::Sender) => "coalesce(d.sender_name, '(none)')",
        (QueryDataset::Replies, QueryGroupDim::Day) => {
            "to_char(date_trunc('day', d.ts AT TIME ZONE 'UTC'), 'YYYY-MM-DD')"
        }
        (QueryDataset::Replies, QueryGroupDim::Week) => {
            "to_char(date_trunc('week', d.ts AT TIME ZONE 'UTC'), 'YYYY-MM-DD')"
        }
        (QueryDataset::Replies, QueryGroupDim::Month) => {
            "to_char(date_trunc('month', d.ts AT TIME ZONE 'UTC'), 'YYYY-MM')"
        }

        (QueryDataset::Campaigns, QueryGroupDim::Campaign) => "d.campaign_name",
        (QueryDataset::Campaigns, QueryGroupDim::Status) => "d.status",
        (QueryDataset::Campaigns, QueryGroupDim::Day) => {
            "to_char(date_trunc('day', d.ts AT TIME ZONE 'UTC'), 'YYYY-MM-DD')"
        }
        (QueryDataset::Campaigns, QueryGroupDim::Week) => {
            "to_char(date_trunc('week', d.ts AT TIME ZONE 'UTC'), 'YYYY-MM-DD')"
        }
        (QueryDataset::Campaigns, QueryGroupDim::Month) => {
            "to_char(date_trunc('month', d.ts AT TIME ZONE 'UTC'), 'YYYY-MM')"
        }

        (QueryDataset::Plans, QueryGroupDim::Status) => "d.status",
        (QueryDataset::Plans, QueryGroupDim::Approval) => "d.approval",
        (QueryDataset::Plans, QueryGroupDim::Campaign) => "coalesce(d.campaign_name, '(none)')",
        (QueryDataset::Plans, QueryGroupDim::Day) => {
            "to_char(date_trunc('day', d.ts AT TIME ZONE 'UTC'), 'YYYY-MM-DD')"
        }
        (QueryDataset::Plans, QueryGroupDim::Week) => {
            "to_char(date_trunc('week', d.ts AT TIME ZONE 'UTC'), 'YYYY-MM-DD')"
        }
        (QueryDataset::Plans, QueryGroupDim::Month) => {
            "to_char(date_trunc('month', d.ts AT TIME ZONE 'UTC'), 'YYYY-MM')"
        }

        (QueryDataset::Broadcasts, QueryGroupDim::Status) => "d.status",
        (QueryDataset::Broadcasts, QueryGroupDim::Topic) => "d.topic",
        (QueryDataset::Broadcasts, QueryGroupDim::Day) => {
            "to_char(date_trunc('day', d.ts AT TIME ZONE 'UTC'), 'YYYY-MM-DD')"
        }
        (QueryDataset::Broadcasts, QueryGroupDim::Week) => {
            "to_char(date_trunc('week', d.ts AT TIME ZONE 'UTC'), 'YYYY-MM-DD')"
        }
        (QueryDataset::Broadcasts, QueryGroupDim::Month) => {
            "to_char(date_trunc('month', d.ts AT TIME ZONE 'UTC'), 'YYYY-MM')"
        }

        (QueryDataset::Events, QueryGroupDim::EventKind) => "d.event_kind",
        (QueryDataset::Events, QueryGroupDim::Source) => "d.source",
        (QueryDataset::Events, QueryGroupDim::Channel) => "d.channel",
        (QueryDataset::Events, QueryGroupDim::Day) => {
            "to_char(date_trunc('day', d.ts AT TIME ZONE 'UTC'), 'YYYY-MM-DD')"
        }
        (QueryDataset::Events, QueryGroupDim::Week) => {
            "to_char(date_trunc('week', d.ts AT TIME ZONE 'UTC'), 'YYYY-MM-DD')"
        }
        (QueryDataset::Events, QueryGroupDim::Month) => {
            "to_char(date_trunc('month', d.ts AT TIME ZONE 'UTC'), 'YYYY-MM')"
        }

        _ => bail!(
            "Dimension '{}' is not supported on dataset '{dataset:?}'",
            dim_key(dim),
        ),
    };
    Ok(expr)
}

fn dataset_measure_sql(dataset: QueryDataset, m: &ResolvedMeasure) -> Result<&'static str> {
    let expr = match (dataset, m.op, m.field) {
        (_, MeasureOp::Count, None | Some(MeasureField::Records)) => {
            "coalesce(sum(d.row_weight), 0)::bigint"
        }
        (_, MeasureOp::CountDistinct, Some(MeasureField::Contacts)) => {
            "count(DISTINCT d.contact_id)::bigint"
        }
        (_, MeasureOp::Sum, Some(MeasureField::History)) => {
            "coalesce(sum(d.history_count), 0)::bigint"
        }
        (_, MeasureOp::Sum, Some(MeasureField::TwentyHistory)) => {
            "coalesce(sum(d.twenty_history_count), 0)::bigint"
        }

        (
            QueryDataset::Records | QueryDataset::Deals,
            MeasureOp::Sum,
            Some(MeasureField::Value | MeasureField::Amount),
        ) => "round(coalesce(sum(d.amount), 0)::numeric, 2)::double precision",
        (
            QueryDataset::Records | QueryDataset::Deals,
            MeasureOp::Avg,
            Some(MeasureField::Value | MeasureField::Amount),
        ) => "round(avg(d.amount)::numeric, 2)::double precision",
        (
            QueryDataset::Records | QueryDataset::Deals,
            MeasureOp::Min,
            Some(MeasureField::Value | MeasureField::Amount),
        ) => "round(min(d.amount)::numeric, 2)::double precision",
        (
            QueryDataset::Records | QueryDataset::Deals,
            MeasureOp::Max,
            Some(MeasureField::Value | MeasureField::Amount),
        ) => "round(max(d.amount)::numeric, 2)::double precision",

        (QueryDataset::Contacts, MeasureOp::Sum, Some(MeasureField::Delivered)) => {
            "coalesce(sum(d.outbound_count), 0)::bigint"
        }
        (QueryDataset::Contacts, MeasureOp::Sum, Some(MeasureField::Replies)) => {
            "coalesce(sum(d.reply_count), 0)::bigint"
        }
        (QueryDataset::Contacts, MeasureOp::Rate, Some(MeasureField::ReplyRate)) => {
            "CASE WHEN count(*) FILTER (WHERE d.outbound_count > 0) > 0 THEN round((count(*) FILTER (WHERE d.reply_count > 0)::numeric / count(*) FILTER (WHERE d.outbound_count > 0)::numeric), 4)::double precision ELSE NULL END"
        }

        (QueryDataset::Deliveries, MeasureOp::Sum, Some(MeasureField::Delivered)) => {
            "coalesce(sum(d.delivered_weight), 0)::bigint"
        }
        (QueryDataset::Deliveries, MeasureOp::Sum, Some(MeasureField::Failed)) => {
            "coalesce(sum(d.failed_weight), 0)::bigint"
        }
        (QueryDataset::Deliveries, MeasureOp::Rate, Some(MeasureField::DeliveryRate)) => {
            "CASE WHEN sum(d.attempted_weight) > 0 THEN round((sum(d.delivered_weight)::numeric / sum(d.attempted_weight)::numeric), 4)::double precision ELSE NULL END"
        }

        (QueryDataset::Replies, MeasureOp::Sum, Some(MeasureField::Replies)) => {
            "coalesce(sum(d.row_weight), 0)::bigint"
        }
        (QueryDataset::Replies, MeasureOp::Sum, Some(MeasureField::OptOuts)) => {
            "coalesce(sum(d.opt_out_weight), 0)::bigint"
        }
        (QueryDataset::Replies, MeasureOp::Rate, Some(MeasureField::ReplyRate)) => {
            "CASE WHEN (SELECT delivered_contacts FROM reply_denom) > 0 THEN round((count(DISTINCT d.contact_id)::numeric / (SELECT delivered_contacts FROM reply_denom)::numeric), 4)::double precision ELSE NULL END"
        }

        (QueryDataset::Campaigns, MeasureOp::Sum, Some(MeasureField::Delivered)) => {
            "coalesce(sum(d.delivered_count), 0)::bigint"
        }
        (QueryDataset::Campaigns, MeasureOp::Sum, Some(MeasureField::Replies)) => {
            "coalesce(sum(d.reply_count), 0)::bigint"
        }
        (QueryDataset::Campaigns, MeasureOp::Sum, Some(MeasureField::Plans)) => {
            "coalesce(sum(d.plan_count), 0)::bigint"
        }
        (QueryDataset::Campaigns, MeasureOp::Sum, Some(MeasureField::Touches)) => {
            "coalesce(sum(d.touch_count), 0)::bigint"
        }
        (QueryDataset::Campaigns, MeasureOp::Sum, Some(MeasureField::OptOuts)) => {
            "coalesce(sum(d.opt_out_count), 0)::bigint"
        }
        (QueryDataset::Campaigns, MeasureOp::Sum, Some(MeasureField::Bounces)) => {
            "coalesce(sum(d.bounce_count), 0)::bigint"
        }
        (QueryDataset::Campaigns, MeasureOp::Rate, Some(MeasureField::ReplyRate)) => {
            "CASE WHEN sum(d.unique_delivered) > 0 THEN round((sum(d.unique_replied)::numeric / sum(d.unique_delivered)::numeric), 4)::double precision ELSE NULL END"
        }

        (QueryDataset::Broadcasts, MeasureOp::Sum, Some(MeasureField::Delivered)) => {
            "count(*) FILTER (WHERE d.status = 'delivered')::bigint"
        }
        (QueryDataset::Broadcasts, MeasureOp::Sum, Some(MeasureField::Bounces)) => {
            "count(*) FILTER (WHERE d.status = 'bounced')::bigint"
        }
        (QueryDataset::Broadcasts, MeasureOp::Sum, Some(MeasureField::Opened)) => {
            "count(*) FILTER (WHERE d.opened)::bigint"
        }
        (QueryDataset::Broadcasts, MeasureOp::Sum, Some(MeasureField::Clicked)) => {
            "count(*) FILTER (WHERE d.clicked)::bigint"
        }
        (QueryDataset::Broadcasts, MeasureOp::Rate, Some(MeasureField::DeliveryRate)) => {
            "CASE WHEN count(*) FILTER (WHERE d.sent) > 0 THEN round((count(*) FILTER (WHERE d.status = 'delivered')::numeric / count(*) FILTER (WHERE d.sent)::numeric), 4)::double precision ELSE NULL END"
        }
        (QueryDataset::Broadcasts, MeasureOp::Rate, Some(MeasureField::OpenRate)) => {
            "CASE WHEN count(*) FILTER (WHERE d.status = 'delivered') > 0 THEN round((count(*) FILTER (WHERE d.opened)::numeric / count(*) FILTER (WHERE d.status = 'delivered')::numeric), 4)::double precision ELSE NULL END"
        }
        (QueryDataset::Broadcasts, MeasureOp::Rate, Some(MeasureField::ClickRate)) => {
            "CASE WHEN count(*) FILTER (WHERE d.status = 'delivered') > 0 THEN round((count(*) FILTER (WHERE d.clicked)::numeric / count(*) FILTER (WHERE d.status = 'delivered')::numeric), 4)::double precision ELSE NULL END"
        }

        (QueryDataset::Plans, MeasureOp::Sum, Some(MeasureField::Touches)) => {
            "coalesce(sum(d.touch_count), 0)::bigint"
        }
        (QueryDataset::Plans, MeasureOp::Sum, Some(MeasureField::Delivered)) => {
            "coalesce(sum(d.delivered_count), 0)::bigint"
        }

        (QueryDataset::Events, MeasureOp::Sum, Some(MeasureField::Delivered)) => {
            "coalesce(sum(d.tw_outbound), 0)::bigint"
        }
        (QueryDataset::Events, MeasureOp::Sum, Some(MeasureField::Replies)) => {
            "coalesce(sum(d.reply_weight), 0)::bigint"
        }

        _ => bail!(
            "Measure '{}' ({:?}/{:?}) is not supported on dataset '{dataset:?}'",
            m.alias,
            m.op,
            m.field,
        ),
    };
    Ok(expr)
}

fn compile_query_filter(
    dataset: QueryDataset,
    f: &QueryFilterSpec,
    sql: &mut SqlBuilder,
) -> Result<String> {
    let field = f.field.as_str();
    let op = f.op.as_str();
    let val = f.value.as_ref();
    let vals = f.values.as_deref();
    match (dataset, field) {
        (QueryDataset::Contacts, "company") => {
            compile_text_op(sql, "d.company", op, val, vals, field)
        }
        (QueryDataset::Contacts, "company_domain") => {
            compile_domain_array_op(sql, "d.company_domains", op, val, vals, field)
        }
        (QueryDataset::Contacts, "email_domain") => {
            compile_text_op(sql, "d.email_domain", op, val, vals, field)
        }
        (QueryDataset::Contacts, "suppressed") => {
            compile_bool_op(sql, "d.suppressed", op, val, field)
        }
        (QueryDataset::Contacts, "missing_email") => {
            compile_bool_op(sql, "d.missing_email", op, val, field)
        }
        (QueryDataset::Contacts, "has_twenty_history") => {
            compile_bool_op(sql, "d.twenty_history_count > 0", op, val, field)
        }

        (QueryDataset::Records | QueryDataset::Deals, "kind") => {
            compile_text_op(sql, "d.kind", op, val, vals, field)
        }
        (QueryDataset::Records | QueryDataset::Deals, "stage") => {
            compile_text_op(sql, "d.stage", op, val, vals, field)
        }
        (QueryDataset::Records | QueryDataset::Deals, "company") => {
            compile_text_op(sql, "d.company", op, val, vals, field)
        }
        (QueryDataset::Records | QueryDataset::Deals, "company_domain") => {
            compile_domain_array_op(sql, "d.company_domains", op, val, vals, field)
        }
        (QueryDataset::Records | QueryDataset::Deals, "amount") => {
            compile_float_op(sql, "d.amount", op, val, field)
        }
        (QueryDataset::Records | QueryDataset::Deals, "has_twenty_history") => {
            compile_bool_op(sql, "d.has_twenty", op, val, field)
        }

        (QueryDataset::Deliveries, "status") => {
            compile_text_op(sql, "d.status", op, val, vals, field)
        }
        (QueryDataset::Deliveries, "channel") => {
            compile_text_op(sql, "d.channel", op, val, vals, field)
        }
        (QueryDataset::Deliveries, "source") => {
            compile_text_op(sql, "d.source", op, val, vals, field)
        }
        (QueryDataset::Deliveries, "provider") => {
            compile_text_op(sql, "d.provider", op, val, vals, field)
        }
        (QueryDataset::Deliveries, "campaign_id") => {
            let p = sql.bind(SqlBind::Uuid(req_uuid(val, field)?));
            Ok(format!("d.campaign_id = {p}::uuid"))
        }
        (QueryDataset::Deliveries, "sender_id") => {
            let p = sql.bind(SqlBind::Uuid(req_uuid(val, field)?));
            Ok(format!("d.sender_id = {p}::uuid"))
        }
        (QueryDataset::Deliveries, "has_twenty_history") => {
            compile_bool_op(sql, "d.source = 'twenty'", op, val, field)
        }

        (QueryDataset::Replies, "channel") => {
            compile_text_op(sql, "d.channel", op, val, vals, field)
        }
        (QueryDataset::Replies, "source") => compile_text_op(sql, "d.source", op, val, vals, field),
        (QueryDataset::Replies, "campaign_id") => {
            let p = sql.bind(SqlBind::Uuid(req_uuid(val, field)?));
            Ok(format!("d.campaign_id = {p}::uuid"))
        }
        (QueryDataset::Replies, "sender_id") => {
            let p = sql.bind(SqlBind::Uuid(req_uuid(val, field)?));
            Ok(format!("d.sender_id = {p}::uuid"))
        }
        (QueryDataset::Replies, "has_twenty_history") => {
            compile_bool_op(sql, "d.twenty_history_count > 0", op, val, field)
        }

        (QueryDataset::Campaigns, "status") => {
            compile_text_op(sql, "d.status", op, val, vals, field)
        }
        (QueryDataset::Campaigns, "campaign_id") => {
            let p = sql.bind(SqlBind::Uuid(req_uuid(val, field)?));
            Ok(format!("d.campaign_id = {p}::uuid"))
        }
        (QueryDataset::Campaigns, "has_twenty_history") => {
            compile_bool_op(sql, "d.twenty_history_count > 0", op, val, field)
        }

        (QueryDataset::Plans, "status") => compile_text_op(sql, "d.status", op, val, vals, field),
        (QueryDataset::Plans, "approval") => {
            compile_text_op(sql, "d.approval", op, val, vals, field)
        }
        (QueryDataset::Plans, "campaign_id") => {
            let p = sql.bind(SqlBind::Uuid(req_uuid(val, field)?));
            Ok(format!("d.campaign_id = {p}::uuid"))
        }

        (QueryDataset::Broadcasts, "status") => {
            compile_text_op(sql, "d.status", op, val, vals, field)
        }
        (QueryDataset::Broadcasts, "topic") => {
            compile_text_op(sql, "d.topic", op, val, vals, field)
        }

        (QueryDataset::Events, "event_kind") => {
            compile_text_op(sql, "d.event_kind", op, val, vals, field)
        }
        (QueryDataset::Events, "source") => compile_text_op(sql, "d.source", op, val, vals, field),
        (QueryDataset::Events, "channel") => {
            compile_text_op(sql, "d.channel", op, val, vals, field)
        }
        (QueryDataset::Events, "has_twenty_history") => {
            compile_bool_op(sql, "d.twenty_history_count > 0", op, val, field)
        }

        _ => bail!("Filter field '{field}' is not supported on dataset '{dataset:?}'"),
    }
}

async fn run_query_plan(
    t: &mut PgConnection,
    w: Uuid,
    plan: &ResolvedQueryPlan,
    now: DateTime<Utc>,
) -> Result<Value> {
    if plan.dataset == QueryDataset::Funnel {
        let mut campaign_id = None;
        let mut channel = None;
        let mut company_domain = None;
        for f in &plan.filters {
            ensure!(
                f.op == "eq",
                "Filter operator '{}' is not supported on dataset 'Funnel' (only 'eq' is supported)",
                f.op
            );
            let val = req_str(f.value.as_ref(), &f.field)?.to_owned();
            match f.field.as_str() {
                "campaign_id" => campaign_id = Some(val),
                "channel" => channel = Some(val),
                "company_domain" => company_domain = Some(val),
                other => bail!("Filter field '{other}' is not supported on dataset 'Funnel'"),
            }
        }
        let funnel = run_funnel_report(
            t,
            w,
            &FunnelReportInput {
                date_range: Some(DateRangeInput {
                    from: plan.date_range.from.map(|d| d.to_rfc3339()),
                    to: plan.date_range.to.map(|d| d.to_rfc3339()),
                    last_days: None,
                    preset: None,
                }),
                campaign_id,
                audience_id: None,
                channel,
                company_domain,
                include_simulated: Some(plan.include_simulated),
                include_twenty_history: Some(plan.include_twenty_history),
            },
            now,
        )
        .await?;
        let rows = funnel["stages"].as_array().cloned().unwrap_or_default();
        return Ok(json!({
            "plan": plan,
            "summary": funnel["breakdown"],
            "row_count": rows.len(),
            "truncated": false,
            "rows": rows,
        }));
    }

    let mut sql = SqlBuilder::new(w);
    let comp_domains = record_domains_subquery("comp");
    let rec_dom_ctes = record_company_domains_ctes();
    let amount_sql = deal_amount_sql("r");
    let tw_events_all = twenty_events_cte("TRUE");
    let tw_records = twenty_records_cte();

    let dataset_cte = match plan.dataset {
        QueryDataset::Contacts => {
            let p_sim = sql.bind(SqlBind::Bool(plan.include_simulated));
            let p_tw = sql.bind(SqlBind::Bool(plan.include_twenty_history));
            format!(
                r#"tw_ev AS ({tw_events_all}),
ev_by_contact AS (
    SELECT
        e.contact_id,
        count(*) FILTER (WHERE NOT e.is_twenty AND (NOT e.is_simulated OR {p_sim}::boolean))::bigint AS native_events,
        count(*) FILTER (WHERE NOT e.is_twenty AND (NOT e.is_simulated OR {p_sim}::boolean) AND e.kind = 'message.inbound')::bigint AS native_replies,
        coalesce(sum(e.tw_items), 0)::bigint AS tw_items,
        coalesce(sum(e.tw_outbound), 0)::bigint AS tw_outbound,
        coalesce(sum(e.tw_replies), 0)::bigint AS tw_replies
    FROM tw_ev e
    WHERE e.contact_id IS NOT NULL
    GROUP BY e.contact_id
),
tw_rec AS ({tw_records}),
rec_by_contact AS (
    SELECT
        rc.contact_id,
        coalesce(sum(tr.tw_items), 0)::bigint AS tw_items,
        coalesce(sum(tr.tw_outbound), 0)::bigint AS tw_outbound,
        coalesce(sum(tr.tw_replies), 0)::bigint AS tw_replies
    FROM record_contacts rc
    JOIN tw_rec tr ON tr.id = rc.record_id
    WHERE rc.workspace_id = $1
    GROUP BY rc.contact_id
),
act_by_contact AS (
    SELECT
        a.contact_id,
        count(*) FILTER (WHERE {p_sim}::boolean OR a.status NOT IN ('simulated', 'simulated_accepted'))::bigint AS all_actions,
        count(*) FILTER (
            WHERE a.status IN ('delivered', 'accepted')
               OR ({p_sim}::boolean AND a.status IN ('simulated', 'simulated_accepted'))
        )::bigint AS outbound_count
    FROM actions a
    WHERE a.workspace_id = $1
    GROUP BY a.contact_id
),
bd_by_contact AS (
    SELECT
        bd.contact_id,
        count(*) FILTER (WHERE bd.status IN ('dispatching', 'accepted', 'delivered', 'bounced', 'complained', 'unsubscribed', 'unknown'))::bigint AS broadcasts_count
    FROM broadcast_deliveries bd
    WHERE bd.workspace_id = $1
    GROUP BY bd.contact_id
),
comp_domains AS (
    SELECT comp.id AS company_id, d.domain
    FROM records comp
    CROSS JOIN LATERAL ({comp_domains}) d
    WHERE comp.workspace_id = $1 AND comp.kind = 'company'
),
contact_companies AS (
    SELECT DISTINCT rc.contact_id, comp.id AS company_id
    FROM record_contacts rc
    JOIN records lr ON lr.workspace_id = rc.workspace_id AND lr.id = rc.record_id
    JOIN records comp ON comp.workspace_id = lr.workspace_id AND comp.kind = 'company' AND (comp.id = lr.id OR comp.id = lr.parent_id)
    WHERE rc.workspace_id = $1
),
dom_by_contact AS (
    SELECT
        cc.contact_id,
        coalesce(array_agg(DISTINCT cd.domain ORDER BY cd.domain) FILTER (WHERE cd.domain IS NOT NULL), ARRAY[]::text[]) AS domains
    FROM contact_companies cc
    LEFT JOIN comp_domains cd ON cd.company_id = cc.company_id
    GROUP BY cc.contact_id
),
dataset AS (
    SELECT
        c.id AS contact_id,
        c.company,
        c.suppressed,
        ({MISSING_EMAIL_SQL}) AS missing_email,
        CASE WHEN NOT ({MISSING_EMAIL_SQL}) THEN lower(split_part(btrim(c.email), '@', 2)) ELSE NULL END AS email_domain,
        coalesce(dom.domains, ARRAY[]::text[]) AS company_domains,
        dom.domains[1] AS company_domain,
        c.updated_at AS ts,
        1::bigint AS row_weight,
        (coalesce(act.outbound_count, 0) + coalesce(bd.broadcasts_count, 0) + CASE WHEN {p_tw}::boolean THEN coalesce(ev.tw_outbound, 0) + coalesce(rec.tw_outbound, 0) ELSE 0::bigint END)::bigint AS outbound_count,
        (coalesce(ev.native_replies, 0) + CASE WHEN {p_tw}::boolean THEN coalesce(ev.tw_replies, 0) + coalesce(rec.tw_replies, 0) ELSE 0::bigint END)::bigint AS reply_count,
        (CASE WHEN {p_tw}::boolean THEN coalesce(ev.tw_items, 0) + coalesce(rec.tw_items, 0) ELSE 0::bigint END)::bigint AS twenty_history_count,
        (coalesce(act.all_actions, 0) + coalesce(bd.broadcasts_count, 0) + coalesce(ev.native_events, 0) + CASE WHEN {p_tw}::boolean THEN coalesce(ev.tw_items, 0) + coalesce(rec.tw_items, 0) ELSE 0::bigint END)::bigint AS history_count
    FROM contacts c
    LEFT JOIN dom_by_contact dom ON dom.contact_id = c.id
    LEFT JOIN act_by_contact act ON act.contact_id = c.id
    LEFT JOIN bd_by_contact bd ON bd.contact_id = c.id
    LEFT JOIN ev_by_contact ev ON ev.contact_id = c.id
    LEFT JOIN rec_by_contact rec ON rec.contact_id = c.id
    WHERE c.workspace_id = $1
)"#
            )
        }
        QueryDataset::Records | QueryDataset::Deals => {
            let p_sim = sql.bind(SqlBind::Bool(plan.include_simulated));
            let p_tw = sql.bind(SqlBind::Bool(plan.include_twenty_history));
            let ev_by_rec = record_events_agg_cte(&p_sim);
            let kind_clause = if plan.dataset == QueryDataset::Deals {
                " AND r.kind = 'deal'"
            } else {
                ""
            };
            format!(
                r#"tw_rec AS ({tw_records}),
ev_by_record AS ({ev_by_rec}),
{rec_dom_ctes},
first_contact AS (
    SELECT DISTINCT ON (rc.record_id) rc.record_id, rc.contact_id
    FROM record_contacts rc
    WHERE rc.workspace_id = $1
    ORDER BY rc.record_id, rc.contact_id
),
dataset AS (
    SELECT
        r.id,
        fc.contact_id,
        r.kind,
        r.stage,
        CASE WHEN r.kind = 'company' THEN r.title WHEN pr.kind = 'company' THEN pr.title ELSE '' END AS company,
        coalesce(dom.domains, ARRAY[]::text[]) AS company_domains,
        dom.domains[1] AS company_domain,
        ({amount_sql}) AS amount,
        r.updated_at AS ts,
        1::bigint AS row_weight,
        (tr.is_twenty OR tr.tw_items > 0 OR coalesce(ev.twenty_event_items, 0) > 0) AS has_twenty,
        (CASE WHEN {p_tw}::boolean THEN tr.tw_items + coalesce(ev.twenty_event_items, 0) ELSE 0::bigint END)::bigint AS twenty_history_count,
        (coalesce(ev.native_events, 0) + CASE WHEN {p_tw}::boolean THEN tr.tw_items + coalesce(ev.twenty_event_items, 0) ELSE 0::bigint END)::bigint AS history_count
    FROM records r
    JOIN tw_rec tr ON tr.id = r.id
    LEFT JOIN records pr ON pr.workspace_id = r.workspace_id AND pr.id = r.parent_id
    LEFT JOIN first_contact fc ON fc.record_id = r.id
    LEFT JOIN rec_domains dom ON dom.record_id = r.id
    LEFT JOIN ev_by_record ev ON ev.rid = r.id::text
    WHERE r.workspace_id = $1 {kind_clause}
)"#
            )
        }
        QueryDataset::Deliveries => {
            let p_sim = sql.bind(SqlBind::Bool(plan.include_simulated));
            let p_tw = sql.bind(SqlBind::Bool(plan.include_twenty_history));
            format!(
                r#"tw_ev AS ({tw_events_all}),
dataset AS (
    SELECT
        h.contact_id,
        h.status,
        h.channel,
        h.source,
        h.provider,
        h.campaign_id,
        camp.name AS campaign_name,
        h.sender_id,
        sa.name AS sender_name,
        h.created_at AS ts,
        1::bigint AS row_weight,
        CASE
            WHEN h.status IN ('delivered', 'accepted', 'dispatching', 'failed', 'unknown')
                 OR ({p_sim}::boolean AND h.status IN ('simulated', 'simulated_accepted'))
            THEN 1::bigint
            ELSE 0::bigint
        END AS attempted_weight,
        CASE WHEN h.status = 'delivered' OR ({p_sim}::boolean AND h.status = 'simulated') THEN 1::bigint ELSE 0::bigint END AS delivered_weight,
        CASE WHEN h.status = 'failed' THEN 1::bigint ELSE 0::bigint END AS failed_weight,
        1::bigint AS history_count,
        0::bigint AS twenty_history_count
    FROM delivery_history h
    LEFT JOIN campaigns camp ON camp.workspace_id = h.workspace_id AND camp.id = h.campaign_id
    LEFT JOIN sender_accounts sa ON sa.workspace_id = h.workspace_id AND sa.id = h.sender_id
    WHERE h.workspace_id = $1
      AND ({p_sim}::boolean OR h.status NOT IN ('simulated', 'simulated_accepted'))
    UNION ALL
    SELECT
        bd.contact_id,
        bd.status,
        'email'::text AS channel,
        'broadcast'::text AS source,
        'resend'::text AS provider,
        NULL::uuid AS campaign_id,
        NULL::text AS campaign_name,
        NULL::uuid AS sender_id,
        NULL::text AS sender_name,
        coalesce(bd.sent_at, bd.created_at) AS ts,
        1::bigint AS row_weight,
        CASE
            WHEN bd.status IN ('accepted', 'delivered', 'bounced', 'complained', 'unsubscribed')
            THEN 1::bigint
            ELSE 0::bigint
        END AS attempted_weight,
        CASE WHEN bd.status = 'delivered' THEN 1::bigint ELSE 0::bigint END AS delivered_weight,
        CASE WHEN bd.status IN ('failed', 'bounced', 'complained') THEN 1::bigint ELSE 0::bigint END AS failed_weight,
        1::bigint AS history_count,
        0::bigint AS twenty_history_count
    FROM broadcast_deliveries bd
    WHERE bd.workspace_id = $1
    UNION ALL
    SELECT
        e.contact_id,
        'imported'::text AS status,
        lower(coalesce(nullif(e.detail->>'channel', ''), 'email')) AS channel,
        'twenty'::text AS source,
        'twenty'::text AS provider,
        NULL::uuid AS campaign_id,
        NULL::text AS campaign_name,
        NULL::uuid AS sender_id,
        NULL::text AS sender_name,
        e.occurred_at AS ts,
        e.tw_outbound AS row_weight,
        0::bigint AS attempted_weight,
        0::bigint AS delivered_weight,
        0::bigint AS failed_weight,
        e.tw_items AS history_count,
        e.tw_items AS twenty_history_count
    FROM tw_ev e
    WHERE {p_tw}::boolean AND e.tw_outbound > 0
)"#
            )
        }
        QueryDataset::Replies => {
            let eq_str_filter = |name: &str| -> Option<String> {
                plan.filters
                    .iter()
                    .find(|f| f.field == name && f.op == "eq")
                    .and_then(|f| f.value.as_ref().and_then(Value::as_str))
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
            };
            let eq_uuid_filter = |name: &str| -> Option<Uuid> {
                plan.filters
                    .iter()
                    .find(|f| f.field == name && f.op == "eq")
                    .and_then(|f| f.value.as_ref().and_then(Value::as_str))
                    .and_then(|s| s.trim().parse::<Uuid>().ok())
            };
            let eq_chan = eq_str_filter("channel");
            let eq_src = eq_str_filter("source");
            let eq_camp = eq_uuid_filter("campaign_id");
            let eq_sender = eq_uuid_filter("sender_id");

            let ev_date = ts_window_clause(&mut sql, "tp.occurred_at", &plan.date_range);
            let dh_date = ts_window_clause(&mut sql, "h.created_at", &plan.date_range);
            let bd_date = ts_window_clause(
                &mut sql,
                "coalesce(bd.sent_at, bd.created_at)",
                &plan.date_range,
            );
            let tw_ev_rep = twenty_events_cte(&ev_date);

            let dh_statuses = if plan.include_simulated {
                "('delivered', 'accepted', 'simulated', 'simulated_accepted')"
            } else {
                "('delivered', 'accepted')"
            };
            let mut dh_extra = String::new();
            if let Some(ch) = &eq_chan {
                let p = sql.bind(SqlBind::Text(ch.clone()));
                dh_extra.push_str(&format!(" AND h.channel = {p}::text"));
            }
            if let Some(cid) = eq_camp {
                let p = sql.bind(SqlBind::Uuid(cid));
                dh_extra.push_str(&format!(" AND h.campaign_id = {p}::uuid"));
            }
            if let Some(sid) = eq_sender {
                let p = sql.bind(SqlBind::Uuid(sid));
                dh_extra.push_str(&format!(" AND h.sender_id = {p}::uuid"));
            }
            let tw_chan_extra = if let Some(ch) = &eq_chan {
                let p = sql.bind(SqlBind::Text(ch.clone()));
                format!(
                    " AND lower(coalesce(nullif(e.detail->>'channel', ''), 'email')) = {p}::text"
                )
            } else {
                String::new()
            };
            let dh_denom_on = eq_src
                .as_deref()
                .is_none_or(|s| s != "twenty" && s != "broadcast" && s != "resend");
            let bd_denom_on = eq_camp.is_none()
                && eq_sender.is_none()
                && eq_chan.as_deref().is_none_or(|c| c == "email")
                && eq_src
                    .as_deref()
                    .is_none_or(|s| s == "broadcast" || s == "resend");
            let tw_denom_on = plan.include_twenty_history
                && eq_camp.is_none()
                && eq_sender.is_none()
                && eq_src.as_deref().is_none_or(|s| s == "twenty");

            let p_sim = sql.bind(SqlBind::Bool(plan.include_simulated));
            let p_tw = sql.bind(SqlBind::Bool(plan.include_twenty_history));
            let p_dh_on = sql.bind(SqlBind::Bool(dh_denom_on));
            let p_bd_on = sql.bind(SqlBind::Bool(bd_denom_on));
            let p_tw_on = sql.bind(SqlBind::Bool(tw_denom_on));
            format!(
                r#"tw_ev AS ({tw_ev_rep}),
reply_denom AS (
    SELECT count(DISTINCT contact_id)::bigint AS delivered_contacts
    FROM (
        SELECT h.contact_id
        FROM delivery_history h
        WHERE {p_dh_on}::boolean
          AND h.workspace_id = $1
          AND h.status IN {dh_statuses}
          AND {dh_date} {dh_extra}
        UNION
        SELECT bd.contact_id
        FROM broadcast_deliveries bd
        WHERE {p_bd_on}::boolean
          AND bd.workspace_id = $1
          AND bd.status IN ('accepted', 'delivered', 'bounced', 'complained', 'unsubscribed')
          AND {bd_date}
        UNION
        SELECT e.contact_id
        FROM tw_ev e
        WHERE {p_tw_on}::boolean
          AND e.contact_id IS NOT NULL
          AND e.tw_outbound > 0 {tw_chan_extra}
    ) dc
),
dataset AS (
    SELECT
        e.contact_id,
        lower(coalesce(nullif(e.detail->>'channel', ''), 'email')) AS channel,
        coalesce(nullif(e.detail->>'source', ''), CASE WHEN e.is_twenty THEN 'twenty' ELSE 'unknown' END) AS source,
        op.campaign_id,
        camp.name AS campaign_name,
        coalesce(
            CASE
                WHEN e.detail->>'sender_id' ~ '{UUID_REGEX}'
                THEN (e.detail->>'sender_id')::uuid
            END,
            ra.sender_id
        ) AS sender_id,
        sa.name AS sender_name,
        e.occurred_at AS ts,
        CASE WHEN e.is_twenty THEN GREATEST(1::bigint, e.tw_replies) ELSE 1::bigint END AS row_weight,
        CASE WHEN coalesce((e.detail->>'opt_out') = 'true', false) THEN CASE WHEN e.is_twenty THEN GREATEST(1::bigint, e.tw_replies) ELSE 1::bigint END ELSE 0::bigint END AS opt_out_weight,
        CASE WHEN e.is_twenty THEN e.tw_items ELSE 1::bigint END AS history_count,
        CASE WHEN e.is_twenty THEN e.tw_items ELSE 0::bigint END AS twenty_history_count
    FROM tw_ev e
    LEFT JOIN actions ra
      ON ra.workspace_id = $1
     AND ra.id = CASE WHEN e.detail->>'related_action_id' ~ '{UUID_REGEX}'
                       THEN (e.detail->>'related_action_id')::uuid END
     AND ra.contact_id = e.contact_id
     AND ra.created_at <= e.occurred_at
    LEFT JOIN outreach_plans op ON op.workspace_id = ra.workspace_id AND op.id = ra.plan_id
    LEFT JOIN campaigns camp ON camp.workspace_id = op.workspace_id AND camp.id = op.campaign_id
    LEFT JOIN sender_accounts sa ON sa.workspace_id = $1 AND sa.id = coalesce(
        CASE
            WHEN e.detail->>'sender_id' ~ '{UUID_REGEX}'
            THEN (e.detail->>'sender_id')::uuid
        END,
        ra.sender_id
    )
    WHERE (NOT e.is_twenty AND (NOT e.is_simulated OR {p_sim}::boolean) AND e.kind = 'message.inbound')
       OR ({p_tw}::boolean AND e.is_twenty AND e.tw_replies > 0)
)"#
            )
        }
        QueryDataset::Campaigns => {
            let p_sim = sql.bind(SqlBind::Bool(plan.include_simulated));
            let p_tw = sql.bind(SqlBind::Bool(plan.include_twenty_history));
            let ev_date = ts_window_clause(&mut sql, "tp.occurred_at", &plan.date_range);
            let dh_date = ts_window_clause(&mut sql, "h.created_at", &plan.date_range);
            let tw_ev_camp = twenty_events_cte(&ev_date);
            format!(
                r#"tw_ev AS ({tw_ev_camp}),
camp_plans AS (
    SELECT op.campaign_id, count(*)::bigint AS plan_count
    FROM outreach_plans op
    WHERE op.workspace_id = $1
    GROUP BY op.campaign_id
),
camp_touches_cnt AS (
    SELECT op.campaign_id, count(*)::bigint AS touch_count
    FROM outreach_plans op
    JOIN plan_touches pt ON pt.workspace_id = op.workspace_id AND pt.plan_id = op.id
    WHERE op.workspace_id = $1
    GROUP BY op.campaign_id
),
camp_deliv_rows AS (
    SELECT h.campaign_id, h.contact_id, h.status
    FROM delivery_history h
    WHERE h.workspace_id = $1
      AND h.campaign_id IS NOT NULL
      AND ({dh_date})
      AND (h.status IN ('delivered', 'accepted')
           OR ({p_sim}::boolean AND h.status IN ('simulated', 'simulated_accepted')))
),
camp_deliv_contacts AS (
    SELECT DISTINCT campaign_id, contact_id FROM camp_deliv_rows
),
camp_deliv_agg AS (
    SELECT
        campaign_id,
        count(*) FILTER (WHERE status = 'delivered' OR ({p_sim}::boolean AND status = 'simulated'))::bigint AS delivered_count,
        count(DISTINCT contact_id)::bigint AS unique_delivered
    FROM camp_deliv_rows
    GROUP BY campaign_id
),
camp_events_rows AS (
    SELECT
        op.campaign_id,
        e.contact_id,
        e.kind,
        e.is_twenty,
        e.is_simulated,
        coalesce((e.detail->>'opt_out') = 'true', false) AS opt_out
    FROM tw_ev e
    JOIN actions ra
      ON ra.workspace_id = $1
     AND ra.id = CASE WHEN e.detail->>'related_action_id' ~ '{UUID_REGEX}'
                       THEN (e.detail->>'related_action_id')::uuid END
     AND ra.contact_id = e.contact_id
     AND ra.created_at <= e.occurred_at
    JOIN outreach_plans op ON op.workspace_id = ra.workspace_id AND op.id = ra.plan_id
    WHERE e.kind IN ('message.inbound', 'message.bounced', 'contact.opted_out')
),
camp_reply_contacts AS (
    SELECT DISTINCT campaign_id, contact_id
    FROM camp_events_rows
    WHERE NOT is_twenty
      AND (NOT is_simulated OR {p_sim}::boolean)
      AND kind = 'message.inbound'
      AND contact_id IS NOT NULL
),
camp_events_agg AS (
    SELECT
        campaign_id,
        count(*) FILTER (WHERE NOT is_twenty AND (NOT is_simulated OR {p_sim}::boolean) AND kind = 'message.inbound')::bigint AS reply_count,
        count(DISTINCT contact_id) FILTER (WHERE NOT is_twenty AND (NOT is_simulated OR {p_sim}::boolean) AND kind = 'message.inbound')::bigint AS unique_replied,
        count(*) FILTER (WHERE (NOT is_simulated OR {p_sim}::boolean) AND (kind = 'contact.opted_out' OR (kind = 'message.inbound' AND opt_out)))::bigint AS opt_out_count,
        count(*) FILTER (WHERE (NOT is_simulated OR {p_sim}::boolean) AND kind = 'message.bounced')::bigint AS bounce_count
    FROM camp_events_rows
    GROUP BY campaign_id
),
ev_by_contact AS (
    SELECT
        e.contact_id,
        count(*) FILTER (WHERE NOT e.is_twenty AND (NOT e.is_simulated OR {p_sim}::boolean))::bigint AS native_events,
        coalesce(sum(e.tw_items), 0)::bigint AS tw_items
    FROM tw_ev e
    WHERE e.contact_id IS NOT NULL
    GROUP BY e.contact_id
),
camp_hist AS (
    SELECT
        cp.campaign_id,
        coalesce(sum(ev.native_events), 0)::bigint AS native_events,
        CASE WHEN {p_tw}::boolean THEN coalesce(sum(ev.tw_items), 0)::bigint ELSE 0::bigint END AS tw_items
    FROM (
        SELECT DISTINCT op.campaign_id, op.contact_id
        FROM outreach_plans op
        WHERE op.workspace_id = $1
    ) cp
    JOIN ev_by_contact ev ON ev.contact_id = cp.contact_id
    GROUP BY cp.campaign_id
),
dataset AS (
    SELECT
        camp.id AS campaign_id,
        NULL::uuid AS contact_id,
        camp.name AS campaign_name,
        camp.status,
        camp.updated_at AS ts,
        1::bigint AS row_weight,
        coalesce(pl.plan_count, 0)::bigint AS plan_count,
        coalesce(tc.touch_count, 0)::bigint AS touch_count,
        coalesce(dl.delivered_count, 0)::bigint AS delivered_count,
        coalesce(dl.unique_delivered, 0)::bigint AS unique_delivered,
        coalesce(ev.reply_count, 0)::bigint AS reply_count,
        coalesce(ev.unique_replied, 0)::bigint AS unique_replied,
        coalesce(ev.opt_out_count, 0)::bigint AS opt_out_count,
        coalesce(ev.bounce_count, 0)::bigint AS bounce_count,
        coalesce(ch.tw_items, 0)::bigint AS twenty_history_count,
        (coalesce(ch.native_events, 0) + coalesce(ch.tw_items, 0))::bigint AS history_count
    FROM campaigns camp
    LEFT JOIN camp_plans pl ON pl.campaign_id = camp.id
    LEFT JOIN camp_touches_cnt tc ON tc.campaign_id = camp.id
    LEFT JOIN camp_deliv_agg dl ON dl.campaign_id = camp.id
    LEFT JOIN camp_events_agg ev ON ev.campaign_id = camp.id
    LEFT JOIN camp_hist ch ON ch.campaign_id = camp.id
    WHERE camp.workspace_id = $1
)"#
            )
        }
        QueryDataset::Plans => {
            let p_sim = sql.bind(SqlBind::Bool(plan.include_simulated));
            format!(
                r#"plan_touch_cnt AS (
    SELECT pt.plan_id, count(*)::bigint AS touch_count
    FROM plan_touches pt
    WHERE pt.workspace_id = $1
    GROUP BY pt.plan_id
),
plan_deliv_cnt AS (
    SELECT
        a.plan_id,
        count(*) FILTER (WHERE a.status = 'delivered' OR ({p_sim}::boolean AND a.status = 'simulated'))::bigint AS delivered_count
    FROM actions a
    WHERE a.workspace_id = $1 AND a.plan_id IS NOT NULL
    GROUP BY a.plan_id
),
dataset AS (
    SELECT
        p.contact_id,
        p.campaign_id,
        camp.name AS campaign_name,
        p.status,
        p.approval,
        p.updated_at AS ts,
        1::bigint AS row_weight,
        coalesce(pt.touch_count, 0)::bigint AS touch_count,
        coalesce(pd.delivered_count, 0)::bigint AS delivered_count,
        1::bigint AS history_count,
        0::bigint AS twenty_history_count
    FROM plan_details p
    JOIN campaigns camp ON camp.workspace_id = p.workspace_id AND camp.id = p.campaign_id
    LEFT JOIN plan_touch_cnt pt ON pt.plan_id = p.id
    LEFT JOIN plan_deliv_cnt pd ON pd.plan_id = p.id
    WHERE p.workspace_id = $1
)"#
            )
        }
        QueryDataset::Broadcasts => r#"dataset AS (
    SELECT
        bd.contact_id,
        bd.topic,
        bd.status,
        bd.status IN ('accepted', 'delivered', 'bounced', 'complained', 'unsubscribed') AS sent,
        bd.opened_at IS NOT NULL AS opened,
        bd.clicked_at IS NOT NULL AS clicked,
        coalesce(bd.sent_at, bd.created_at) AS ts,
        1::bigint AS row_weight,
        1::bigint AS history_count,
        0::bigint AS twenty_history_count
    FROM broadcast_deliveries bd
    WHERE bd.workspace_id = $1
)"#
        .to_owned(),
        QueryDataset::Events => {
            let p_sim = sql.bind(SqlBind::Bool(plan.include_simulated));
            let p_tw = sql.bind(SqlBind::Bool(plan.include_twenty_history));
            format!(
                r#"tw_ev AS ({tw_events_all}),
dataset AS (
    SELECT
        e.contact_id,
        e.kind AS event_kind,
        coalesce(nullif(e.detail->>'source', ''), CASE WHEN e.is_twenty THEN 'twenty' ELSE 'comet' END) AS source,
        lower(coalesce(nullif(e.detail->>'channel', ''), 'none')) AS channel,
        e.occurred_at AS ts,
        CASE WHEN e.is_twenty AND {p_tw}::boolean THEN e.tw_items ELSE 1::bigint END AS row_weight,
        CASE WHEN {p_tw}::boolean THEN e.tw_outbound ELSE 0::bigint END AS tw_outbound,
        CASE
            WHEN NOT e.is_twenty AND (NOT e.is_simulated OR {p_sim}::boolean) AND e.kind = 'message.inbound' THEN 1::bigint
            WHEN {p_tw}::boolean THEN e.tw_replies
            ELSE 0::bigint
        END AS reply_weight,
        CASE WHEN e.is_twenty AND {p_tw}::boolean THEN e.tw_items ELSE 1::bigint END AS history_count,
        CASE WHEN e.is_twenty AND {p_tw}::boolean THEN e.tw_items ELSE 0::bigint END AS twenty_history_count
    FROM tw_ev e
    WHERE (NOT e.is_twenty OR {p_tw}::boolean)
      AND (NOT e.is_simulated OR {p_sim}::boolean)
)"#
            )
        }
        QueryDataset::Funnel => unreachable!(),
    };

    sql.push("WITH ");
    sql.push(&dataset_cte);
    sql.push(",\nfiltered AS (\n    SELECT d.* FROM dataset d WHERE TRUE");
    if plan.dataset != QueryDataset::Campaigns {
        push_ts_window(&mut sql, "d.ts", &plan.date_range);
    }
    for f in &plan.filters {
        let clause = compile_query_filter(plan.dataset, f, &mut sql)?;
        sql.push(" AND (");
        sql.push(&clause);
        sql.push(")");
    }
    sql.push("\n),\n");

    let mut group_selects = Vec::new();
    let mut group_positions = Vec::new();
    let mut json_pairs = Vec::new();
    let mut valid_sort_cols: Vec<(String, String)> = Vec::new();

    for (idx, dim) in plan.group_by.iter().enumerate() {
        let expr = dataset_dim_sql(plan.dataset, *dim)?;
        let col = format!("g_{idx}");
        let key = dim_key(*dim);
        group_selects.push(format!("{expr} AS {col}"));
        group_positions.push(format!("{}", idx + 1));
        json_pairs.push(format!("'{key}', r.{col}"));
        valid_sort_cols.push((key.to_owned(), format!("r.{col}")));
    }

    let group_clause = if group_positions.is_empty() {
        String::new()
    } else {
        format!("GROUP BY {}", group_positions.join(", "))
    };

    let has_camp_reply_rate = plan.dataset == QueryDataset::Campaigns
        && plan
            .measures
            .iter()
            .any(|m| m.op == MeasureOp::Rate && m.field == Some(MeasureField::ReplyRate));

    for (idx, m) in plan.measures.iter().enumerate() {
        let _ = dataset_measure_sql(plan.dataset, m)?;
        let col = format!("m_{idx}");
        json_pairs.push(format!("'{}', r.{col}", m.alias));
        valid_sort_cols.push((m.alias.clone(), format!("r.{col}")));
    }

    let sort_col = if let Some(req_sort) = &plan.sort_by {
        valid_sort_cols
            .iter()
            .find(|(name, _)| name == req_sort)
            .map(|(_, sql_col)| sql_col.clone())
            .ok_or_else(|| anyhow!("Unknown sort_by column: {req_sort}"))?
    } else {
        "r.m_0".to_owned()
    };
    let sort_dir_sql = if plan.sort_dir == "asc" {
        "ASC NULLS LAST"
    } else {
        "DESC NULLS LAST"
    };
    let tie_breaker = if plan.group_by.is_empty() {
        String::new()
    } else {
        ", r.g_0 ASC NULLS LAST".to_owned()
    };
    let order_sql = format!("{sort_col} {sort_dir_sql}{tie_breaker}");
    let p_limit_plus = sql.bind(SqlBind::Int(plan.limit + 1));

    if has_camp_reply_rate {
        let camp_rate_expr = |ids_ref: &str| {
            format!(
                "CASE WHEN (SELECT count(DISTINCT ct.contact_id) FROM camp_deliv_contacts ct WHERE ct.campaign_id = ANY({ids_ref})) > 0 \
                 THEN round(((SELECT count(DISTINCT ce.contact_id) FROM camp_reply_contacts ce WHERE ce.campaign_id = ANY({ids_ref}))::numeric \
                             / (SELECT count(DISTINCT ct.contact_id) FROM camp_deliv_contacts ct WHERE ct.campaign_id = ANY({ids_ref}))::numeric), 4)::double precision \
                 ELSE NULL END"
            )
        };
        let mut raw_selects = group_selects;
        raw_selects.push("array_agg(d.campaign_id) AS _camp_ids".to_owned());
        let mut agg_selects: Vec<String> = (0..plan.group_by.len())
            .map(|idx| format!("ar.g_{idx}"))
            .collect();
        let mut summary_raw_selects = Vec::new();
        let mut summary_pairs = Vec::new();
        for (idx, m) in plan.measures.iter().enumerate() {
            if m.op == MeasureOp::Rate && m.field == Some(MeasureField::ReplyRate) {
                agg_selects.push(format!("{} AS m_{idx}", camp_rate_expr("ar._camp_ids")));
                summary_pairs.push(format!(
                    "'{}', ({})",
                    m.alias,
                    camp_rate_expr("s._camp_ids")
                ));
            } else {
                let expr = dataset_measure_sql(plan.dataset, m)?;
                raw_selects.push(format!("{expr} AS m_{idx}"));
                agg_selects.push(format!("ar.m_{idx}"));
                summary_raw_selects.push(format!(", {expr} AS m_{idx}"));
                summary_pairs.push(format!("'{}', s.m_{idx}", m.alias));
            }
        }
        sql.push(&format!(
            r#"agg_raw AS (
    SELECT {}
    FROM filtered d
    {group_clause}
),
aggregated AS (
    SELECT {}
    FROM agg_raw ar
),
paged AS (
    SELECT
        jsonb_build_object({}) AS item,
        row_number() OVER (ORDER BY {order_sql}) AS ord
    FROM aggregated r
    ORDER BY {order_sql}
    LIMIT {p_limit_plus}::bigint
)
SELECT jsonb_build_object(
    'summary', (
        SELECT jsonb_build_object(
            'matched_rows', s.matched_rows,
            'history_total', s.history_total,
            'twenty_history_total', s.twenty_history_total,
            'totals', jsonb_build_object({})
        )
        FROM (
            SELECT
                count(*)::bigint AS matched_rows,
                coalesce(sum(d.history_count), 0)::bigint AS history_total,
                coalesce(sum(d.twenty_history_count), 0)::bigint AS twenty_history_total,
                array_agg(d.campaign_id) AS _camp_ids{}
            FROM filtered d
        ) s
    ),
    'rows', coalesce((SELECT jsonb_agg(p.item ORDER BY p.ord) FROM paged p), '[]'::jsonb)
)"#,
            raw_selects.join(", "),
            agg_selects.join(", "),
            json_pairs.join(", "),
            summary_pairs.join(", "),
            summary_raw_selects.join("")
        ));
    } else {
        let mut measure_selects = Vec::new();
        let mut summary_pairs = Vec::new();
        for (idx, m) in plan.measures.iter().enumerate() {
            let expr = dataset_measure_sql(plan.dataset, m)?;
            let col = format!("m_{idx}");
            measure_selects.push(format!("{expr} AS {col}"));
            summary_pairs.push(format!("'{}', ({expr})", m.alias));
        }
        let mut all_selects = group_selects;
        all_selects.extend(measure_selects);
        sql.push(&format!(
            r#"aggregated AS (
    SELECT {}
    FROM filtered d
    {group_clause}
),
paged AS (
    SELECT
        jsonb_build_object({}) AS item,
        row_number() OVER (ORDER BY {order_sql}) AS ord
    FROM aggregated r
    ORDER BY {order_sql}
    LIMIT {p_limit_plus}::bigint
)
SELECT jsonb_build_object(
    'summary', (
        SELECT jsonb_build_object(
            'matched_rows', count(*)::bigint,
            'history_total', coalesce(sum(d.history_count), 0)::bigint,
            'twenty_history_total', coalesce(sum(d.twenty_history_count), 0)::bigint,
            'totals', jsonb_build_object({})
        ) FROM filtered d
    ),
    'rows', coalesce((SELECT jsonb_agg(p.item ORDER BY p.ord) FROM paged p), '[]'::jsonb)
)"#,
            all_selects.join(", "),
            json_pairs.join(", "),
            summary_pairs.join(", ")
        ));
    }

    let raw = sql.fetch_one_json(t).await?;
    let mut rows = raw["rows"].as_array().cloned().unwrap_or_default();
    let truncated = (rows.len() as i64) > plan.limit;
    if truncated {
        rows.truncate(plan.limit as usize);
    }

    Ok(json!({
        "plan": plan,
        "summary": raw["summary"],
        "row_count": rows.len(),
        "truncated": truncated,
        "rows": rows,
    }))
}

#[cfg(test)]
#[path = "insights_test.rs"]
mod tests;
