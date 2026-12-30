//! Tightly scoped MCP parity surface for human console, tenant, and owner CRM capabilities.
//!
//! Every operation requires an explicit mandate resolved by `crate::mandates::authorize(db, agent, op)`
//! to an enabled human owner actor in the same workspace. Agents are never promoted to human actors
//! and cannot self-approve, self-grant, self-delegate, escalate workspace ownership, or mint
//! bearer credentials for themselves. Root consent (mandate management, human sign-in, raw agent
//! token creation, and workspace ownership transfer acceptance) stays strictly human-only.
//!
//! No provider HTTP clients or secrets live in this module: every operation routes through the
//! shared `crate::crm::run`, `crate::tenants::manage`, `crate::tenants::context`,
//! `crate::console::*`, and `crate::crm::overview` entry points.

use anyhow::{Result, anyhow, bail, ensure};
use rmcp::model::Tool;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use std::sync::LazyLock;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpKind {
    ConsoleSnapshot,
    ConsoleOverview,
    ConsoleContactDetail,
    ConsoleRevision,
    ConsoleEditionDecide,
    TenantContext,
    TenantManage {
        action: &'static str,
        mutate: bool,
        redact_url: bool,
    },
    OwnerCrm {
        command: &'static str,
        mutate: bool,
    },
}

impl OpKind {
    fn is_mutation(self) -> bool {
        match self {
            Self::ConsoleSnapshot
            | Self::ConsoleOverview
            | Self::ConsoleContactDetail
            | Self::TenantContext => false,
            Self::ConsoleRevision | Self::ConsoleEditionDecide => true,
            Self::TenantManage { mutate, .. } | Self::OwnerCrm { mutate, .. } => mutate,
        }
    }
}

struct OpSpec {
    name: &'static str,
    description: &'static str,
    kind: OpKind,
}

const CATALOG: &[OpSpec] = &[
    // Console & reporting
    OpSpec {
        name: "console_snapshot",
        description: "Read the full owner console snapshot for this workspace, including contacts, records, goals, agents, senders, campaigns, plans, editions, outreach state, delivery issues, and tenant context. Requires explicit mandate.",
        kind: OpKind::ConsoleSnapshot,
    },
    OpSpec {
        name: "console_overview",
        description: "Read the owner workspace overview (records, contacts, events, agents, actions, goals, delivery issues). Requires explicit mandate.",
        kind: OpKind::ConsoleOverview,
    },
    OpSpec {
        name: "console_contact_detail",
        description: "Read owner-level detail for one contact (subscriptions, addresses, linked records, timeline events, latest prompt). Requires explicit mandate.",
        kind: OpKind::ConsoleContactDetail,
    },
    OpSpec {
        name: "console_revision",
        description: "Request revisions on a pending one-off action, simulated newsletter edition, or outreach plan authored by another actor and record feedback. Requires explicit mandate; an agent cannot decide its own work.",
        kind: OpKind::ConsoleRevision,
    },
    OpSpec {
        name: "console_edition_decide",
        description: "Approve or decline all pending recipients of a simulated newsletter edition authored by another actor. Requires explicit mandate; an agent cannot approve its own edition.",
        kind: OpKind::ConsoleEditionDecide,
    },
    // Tenant, reporting, brand, team, agency links, sender domain setup, test-only billing, transfer offers
    OpSpec {
        name: "tenant_context",
        description: "Read organization, accessible workspaces, workspace members, plan limits, usage reporting, and test billing status. Requires explicit mandate.",
        kind: OpKind::TenantContext,
    },
    OpSpec {
        name: "tenant_inbox",
        description: "Read the current workspace inbox of pending approvals and recent inbound replies. Requires explicit mandate.",
        kind: OpKind::TenantManage {
            action: "inbox",
            mutate: false,
            redact_url: false,
        },
    },
    OpSpec {
        name: "tenant_create_workspace",
        description: "Create a new client workspace in an active agency organization. Requires explicit mandate.",
        kind: OpKind::TenantManage {
            action: "create_workspace",
            mutate: true,
            redact_url: false,
        },
    },
    OpSpec {
        name: "tenant_brand",
        description: "Update workspace branding (display_name and 6-digit hex color). Requires explicit mandate.",
        kind: OpKind::TenantManage {
            action: "brand",
            mutate: true,
            redact_url: false,
        },
    },
    OpSpec {
        name: "tenant_invite",
        description: "Provision a new operator or viewer membership. Cannot grant owner role or send mail directly. Requires explicit mandate.",
        kind: OpKind::TenantManage {
            action: "invite",
            mutate: true,
            redact_url: false,
        },
    },
    OpSpec {
        name: "tenant_revoke",
        description: "Revoke a non-owner workspace member and invalidate their sessions. Requires explicit mandate.",
        kind: OpKind::TenantManage {
            action: "revoke",
            mutate: true,
            redact_url: false,
        },
    },
    OpSpec {
        name: "tenant_agent_links",
        description: "List active cross-workspace agency agent links originating from this workspace. Requires explicit mandate.",
        kind: OpKind::TenantManage {
            action: "agent_links",
            mutate: false,
            redact_url: false,
        },
    },
    OpSpec {
        name: "tenant_agent_link",
        description: "Link another enabled agent in this workspace to target_workspace_id within the same agency organization (target_workspace_id is distinct from call-scoping workspace_id). An agent cannot link itself. Requires explicit mandate.",
        kind: OpKind::TenantManage {
            action: "agent_link",
            mutate: true,
            redact_url: false,
        },
    },
    OpSpec {
        name: "tenant_agent_unlink",
        description: "Revoke an agency agent link to target_workspace_id (distinct from call-scoping workspace_id) and disable the linked target actor. Requires explicit mandate.",
        kind: OpKind::TenantManage {
            action: "agent_unlink",
            mutate: true,
            redact_url: false,
        },
    },
    OpSpec {
        name: "tenant_sender_status",
        description: "Read Resend sending domain onboarding status and DNS records for this workspace. Requires explicit mandate.",
        kind: OpKind::TenantManage {
            action: "sender_status",
            mutate: false,
            redact_url: false,
        },
    },
    OpSpec {
        name: "tenant_sender_save_domain",
        description: "Save a local draft or register a unique workspace Resend sending domain from from_address. Never enables delivery. Requires explicit mandate.",
        kind: OpKind::TenantManage {
            action: "sender_save_domain",
            mutate: true,
            redact_url: false,
        },
    },
    OpSpec {
        name: "tenant_sender_verify_domain",
        description: "Check or trigger Resend sending domain DNS verification for this workspace. Never enables delivery. Requires explicit mandate.",
        kind: OpKind::TenantManage {
            action: "sender_verify_domain",
            mutate: true,
            redact_url: false,
        },
    },
    OpSpec {
        name: "tenant_checkout",
        description: "Create a Stripe test-mode billing checkout session URL for starter or agency plan. Strictly test-only; fails closed when unconfigured or on internal orgs. Requires explicit mandate.",
        kind: OpKind::TenantManage {
            action: "checkout",
            mutate: true,
            redact_url: true,
        },
    },
    OpSpec {
        name: "tenant_portal",
        description: "Create a Stripe test-mode billing portal session URL. Strictly test-only; fails closed when unconfigured or on internal orgs. Requires explicit mandate.",
        kind: OpKind::TenantManage {
            action: "portal",
            mutate: true,
            redact_url: true,
        },
    },
    OpSpec {
        name: "tenant_transfers",
        description: "List pending non-expired workspace transfer offers for this workspace. Requires explicit mandate.",
        kind: OpKind::TenantManage {
            action: "transfers",
            mutate: false,
            redact_url: false,
        },
    },
    OpSpec {
        name: "owner_approval_decide",
        description: "Approve or reject a pending one-off simulated message authored by another actor. Requires explicit mandate; an agent cannot approve its own message.",
        kind: OpKind::OwnerCrm {
            command: "approval_decide",
            mutate: true,
        },
    },
    OpSpec {
        name: "owner_plan_decide",
        description: "Approve or reject an exact outreach plan version authored by another actor. Requires explicit mandate; an agent cannot approve its own plan.",
        kind: OpKind::OwnerCrm {
            command: "plan_decide",
            mutate: true,
        },
    },
    OpSpec {
        name: "owner_newsletter_authorize",
        description: "Authorize or reject a scheduled Resend newsletter edition authored by another actor. Requires explicit mandate; an agent cannot authorize its own edition.",
        kind: OpKind::OwnerCrm {
            command: "newsletter_authorize",
            mutate: true,
        },
    },
    OpSpec {
        name: "owner_linkedin_invitation_record",
        description: "Record manual LinkedIn invitation status (sent, declined, cancelled, or accepted) for an invitation prepared by another actor. Never sends remotely. Requires explicit mandate.",
        kind: OpKind::OwnerCrm {
            command: "linkedin_invitation_record",
            mutate: true,
        },
    },
    OpSpec {
        name: "owner_delivery_resolve",
        description: "Resolve a failed or unknown delivery (retry, delivered, or not_delivered) for an action authored by another actor. Requires explicit mandate.",
        kind: OpKind::OwnerCrm {
            command: "delivery_resolve",
            mutate: true,
        },
    },
    // Owner grants, agent permissions & delegations (anti-escalation enforced)
    OpSpec {
        name: "owner_grant_list",
        description: "List bounded autonomous campaign and standing grants across the workspace, optionally filtered by agent_id, campaign_id, sender_id, scope, or active_only. Requires explicit mandate.",
        kind: OpKind::OwnerCrm {
            command: "grant_list",
            mutate: false,
        },
    },
    OpSpec {
        name: "owner_grant_save",
        description: "Create or update a bounded autonomous outreach grant for another agent. Requires autonomous outreach enabled on the server and explicit mandate; an agent cannot grant to or edit grants for itself.",
        kind: OpKind::OwnerCrm {
            command: "grant_save",
            mutate: true,
        },
    },
    OpSpec {
        name: "owner_grant_revoke",
        description: "Revoke an autonomous outreach grant and invalidate dependent approvals. Requires explicit mandate.",
        kind: OpKind::OwnerCrm {
            command: "grant_revoke",
            mutate: true,
        },
    },
    OpSpec {
        name: "owner_agent_set",
        description: "Update permissions (enabled, can_write, can_publish, send_mode, autonomy_mode) of another non-human agent. Cannot modify self or an agent administering self. Requires explicit mandate.",
        kind: OpKind::OwnerCrm {
            command: "agent_set",
            mutate: true,
        },
    },
    OpSpec {
        name: "owner_delegation_set",
        description: "Grant or revoke administrative delegation between two other non-human agents. Cannot delegate to or targeting self. Requires explicit mandate.",
        kind: OpKind::OwnerCrm {
            command: "delegation_set",
            mutate: true,
        },
    },
    // Owner sender, contact, consent, goals, campaigns, plans, newsletters & reporting
    OpSpec {
        name: "owner_sender_save",
        description: "Create or update a sender account (simulation or unipile using env: credential alias, never raw secrets). Live senders stay disabled unless explicitly enabled and verified. Requires explicit mandate.",
        kind: OpKind::OwnerCrm {
            command: "sender_save",
            mutate: true,
        },
    },
    OpSpec {
        name: "owner_contact_address_set",
        description: "Set a contact's non-email channel address (linkedin, whatsapp, or sms) against its current version. Requires explicit mandate.",
        kind: OpKind::OwnerCrm {
            command: "contact_address_set",
            mutate: true,
        },
    },
    OpSpec {
        name: "owner_contact_update",
        description: "Change contact fields or correct an email. A global opt-out requires human review. Requires explicit mandate.",
        kind: OpKind::OwnerCrm {
            command: "contact_update",
            mutate: true,
        },
    },
    OpSpec {
        name: "owner_subscription_set",
        description: "Set a contact's topic subscription including owner-verified opt-in with supporting evidence. Requires explicit mandate.",
        kind: OpKind::OwnerCrm {
            command: "subscription_set",
            mutate: true,
        },
    },
    OpSpec {
        name: "owner_inbound_record",
        description: "Record a simulated owner inbound reply for a contact. Requires explicit mandate.",
        kind: OpKind::OwnerCrm {
            command: "inbound_record",
            mutate: true,
        },
    },
    OpSpec {
        name: "owner_goal_save",
        description: "Assign a new goal to a workspace agent (actor_id) or update any agent's goal by id and version. Requires explicit mandate.",
        kind: OpKind::OwnerCrm {
            command: "goal_save",
            mutate: true,
        },
    },
    OpSpec {
        name: "owner_campaign_save",
        description: "Create or update a campaign with owner authority, including setting or lifting owner_hold. Requires explicit mandate.",
        kind: OpKind::OwnerCrm {
            command: "campaign_save",
            mutate: true,
        },
    },
    OpSpec {
        name: "owner_plan_save",
        description: "Change plan status with owner authority. Use plan_save as yourself to author or edit content. Requires explicit mandate.",
        kind: OpKind::OwnerCrm {
            command: "plan_save",
            mutate: true,
        },
    },
    OpSpec {
        name: "owner_newsletter_report",
        description: "Read Resend newsletter editions and delivery reporting with owner authority. Requires explicit mandate.",
        kind: OpKind::OwnerCrm {
            command: "newsletter_report",
            mutate: false,
        },
    },
    OpSpec {
        name: "owner_newsletter_cancel",
        description: "Cancel a pending, authorized, or in-progress Resend newsletter edition with owner authority. Requires explicit mandate.",
        kind: OpKind::OwnerCrm {
            command: "newsletter_cancel",
            mutate: true,
        },
    },
    OpSpec {
        name: "owner_outreach_history",
        description: "Read full version history for a sender, audience, campaign, or plan with owner authority. Requires explicit mandate.",
        kind: OpKind::OwnerCrm {
            command: "outreach_history",
            mutate: false,
        },
    },
    // Owner Unipile setup & inspection (covers all crate::unipile::OWNER_COMMANDS + linkedin_credits)
    OpSpec {
        name: "owner_linkedin_credits",
        description: "Inspect LinkedIn InMail credits for a configured Unipile LinkedIn sender. Requires explicit mandate.",
        kind: OpKind::OwnerCrm {
            command: "linkedin_credits",
            mutate: false,
        },
    },
    OpSpec {
        name: "owner_unipile_account_list",
        description: "List Unipile sender accounts, connection bindings, and delivery readiness for this workspace. Requires explicit mandate.",
        kind: OpKind::OwnerCrm {
            command: "unipile_account_list",
            mutate: false,
        },
    },
    OpSpec {
        name: "owner_unipile_account_get",
        description: "Inspect one Unipile sender's account binding, readiness, and recent connect sessions. Requires explicit mandate.",
        kind: OpKind::OwnerCrm {
            command: "unipile_account_get",
            mutate: false,
        },
    },
    OpSpec {
        name: "owner_unipile_delivery_list",
        description: "List Unipile delivery records filtered by sender_id, action_id, status, or correlation_id. Requires explicit mandate.",
        kind: OpKind::OwnerCrm {
            command: "unipile_delivery_list",
            mutate: false,
        },
    },
    OpSpec {
        name: "owner_unipile_account_import",
        description: "Import and verify an existing Unipile V2 account for a disabled Unipile sender. Requires explicit mandate.",
        kind: OpKind::OwnerCrm {
            command: "unipile_account_import",
            mutate: true,
        },
    },
    OpSpec {
        name: "owner_unipile_connect_start",
        description: "Start a Unipile Hosted Auth connection session for a sender using server-configured callbacks. Requires explicit mandate.",
        kind: OpKind::OwnerCrm {
            command: "unipile_connect_start",
            mutate: true,
        },
    },
    OpSpec {
        name: "owner_unipile_connect_complete",
        description: "Complete a Unipile Hosted Auth connection using authoritative signed callback proof (notify_body and unipile_signature). Requires explicit mandate.",
        kind: OpKind::OwnerCrm {
            command: "unipile_connect_complete",
            mutate: true,
        },
    },
    OpSpec {
        name: "owner_unipile_reconnect_start",
        description: "Start a Unipile Hosted Auth reconnect session for a sender using server-configured callbacks. Requires explicit mandate.",
        kind: OpKind::OwnerCrm {
            command: "unipile_reconnect_start",
            mutate: true,
        },
    },
    OpSpec {
        name: "owner_unipile_account_sync",
        description: "Sync remote Unipile account status and capabilities for a sender. Requires explicit mandate.",
        kind: OpKind::OwnerCrm {
            command: "unipile_account_sync",
            mutate: true,
        },
    },
    OpSpec {
        name: "owner_unipile_account_disconnect",
        description: "Disconnect a Unipile account binding from a sender (local-only in V2 mode). Requires explicit mandate.",
        kind: OpKind::OwnerCrm {
            command: "unipile_account_disconnect",
            mutate: true,
        },
    },
];

static TOOLS: LazyLock<Vec<Tool>> = LazyLock::new(|| {
    CATALOG
        .iter()
        .map(|spec| {
            let (properties, required) = schema_for(spec.name);
            let schema = json!({
                "type": "object",
                "properties": properties,
                "required": required,
                "additionalProperties": false
            });
            Tool::new(
                spec.name,
                spec.description,
                schema.as_object().unwrap().clone(),
            )
        })
        .collect()
});

/// Exact catalog of privileged parity operation names exposed over MCP.
pub fn operations() -> Vec<&'static str> {
    CATALOG.iter().map(|spec| spec.name).collect()
}

/// Strict MCP tool definitions for every operation in [`operations`].
pub fn tools() -> Vec<Tool> {
    TOOLS.clone()
}

/// Execute one privileged parity operation on behalf of an authenticated MCP agent after
/// validating its explicit mandate via `crate::mandates::authorize`.
pub async fn run(
    db: &PgPool,
    agent: &crate::Actor,
    op: &str,
    v: Value,
    worker: &crate::crm::WorkerHealth,
) -> anyhow::Result<Value> {
    let (spec, v) = prepare_call(agent, op, v)?;
    let owner = crate::mandates::authorize(db, agent, spec.name).await?;
    run_authorized(db, agent, &owner, spec, v, worker).await
}

pub fn readable(name: &str) -> bool {
    find_spec(name).is_some_and(|spec| !spec.kind.is_mutation())
}
fn find_spec(op: &str) -> Option<&'static OpSpec> {
    CATALOG.iter().find(|spec| spec.name == op)
}

fn prepare_call(agent: &crate::Actor, op: &str, v: Value) -> Result<(&'static OpSpec, Value)> {
    ensure!(!agent.human, "Agent access required");
    ensure!(v.is_object(), "Arguments must be an object");
    let spec = find_spec(op).ok_or_else(|| anyhow!("Unknown parity operation"))?;
    let tool = TOOLS
        .iter()
        .find(|t| t.name == spec.name)
        .ok_or_else(|| anyhow!("Unknown parity operation"))?;
    ensure!(
        !unknown_argument(&v, &tool.input_schema),
        "Unknown argument"
    );
    Ok((spec, v))
}

async fn scoped_context(db: &PgPool, owner: &crate::Actor) -> Result<Value> {
    let mut ctx = crate::tenants::context(db, owner).await?;
    if let Some(items) = ctx["workspaces"].as_array_mut() {
        items.retain(|item| item["id"] == json!(owner.workspace_id));
    }
    Ok(ctx)
}
async fn run_authorized(
    db: &PgPool,
    agent: &crate::Actor,
    owner: &crate::Actor,
    spec: &OpSpec,
    mut v: Value,
    worker: &crate::crm::WorkerHealth,
) -> Result<Value> {
    ensure!(!agent.human, "Agent access required");
    ensure!(owner.human, "Mandate must resolve to a human owner actor");
    ensure!(owner.id != agent.id, "Agent cannot act as its own owner");
    ensure!(
        owner.workspace_id == agent.workspace_id,
        "Mandate workspace mismatch"
    );
    verify_active_actors(db, agent, owner).await?;

    let req_id = if spec.kind.is_mutation() {
        Some(extract_request_id(&mut v)?)
    } else {
        None
    };

    match spec.kind {
        OpKind::ConsoleSnapshot => {
            let mut data = crate::console::snapshot(db, owner).await?;
            let tenant = scoped_context(db, owner).await?;
            if !tenant.is_null() {
                data["tenant"] = tenant;
            }
            Ok(data)
        }
        OpKind::ConsoleOverview => crate::crm::overview(db, owner).await,
        OpKind::ConsoleContactDetail => {
            let contact_id = req_uuid(&v, "id")?;
            crate::console::contact_detail(db, owner, contact_id).await
        }
        OpKind::ConsoleRevision => {
            guard_console_revision(db, agent, owner, &v).await?;
            let key = scoped_request_key(agent.id, req_id.as_deref().unwrap_or(""));
            crate::console::run_revision(db, owner, v, Some(&key)).await
        }
        OpKind::ConsoleEditionDecide => {
            let edition_id = req_uuid(&v, "id")?;
            guard_distinct_edition_author(db, agent, owner.workspace_id, edition_id).await?;
            let key = scoped_request_key(agent.id, req_id.as_deref().unwrap_or(""));
            crate::console::run_edition_decide(db, owner, v, Some(&key)).await
        }
        OpKind::TenantContext => {
            let ctx = scoped_context(db, owner).await?;
            if ctx.is_object() {
                Ok(ctx)
            } else {
                Ok(json!({
                    "configured": false,
                    "organization": Value::Null,
                    "workspaces": [],
                    "members": []
                }))
            }
        }
        OpKind::TenantManage {
            action: "inbox", ..
        } => {
            let email: String = sqlx::query_scalar(
                "SELECT email FROM workspace_members WHERE workspace_id=$1 AND actor_id=$2",
            )
            .bind(owner.workspace_id)
            .bind(owner.id)
            .fetch_one(db)
            .await?;
            crate::tenant_metrics::inbox_for(db, &email, Some(owner.workspace_id)).await
        }
        OpKind::TenantManage {
            action,
            mutate: false,
            ..
        } => crate::tenants::manage(db, owner, action, &v, worker).await,
        OpKind::TenantManage {
            action,
            mutate: true,
            redact_url,
        } => {
            let raw_req_id = req_id.as_deref().unwrap_or("");
            let mapped =
                guard_and_map_tenant_mutation(db, agent, owner, action, &v, raw_req_id).await?;
            run_idempotent_tenant_mutation(
                db, agent, owner, spec.name, action, &v, &mapped, raw_req_id, redact_url, worker,
            )
            .await
        }
        OpKind::OwnerCrm { command, mutate } => {
            guard_owner_command(db, agent, owner, command, &v).await?;
            let header = req_id
                .as_deref()
                .filter(|_| mutate)
                .map(|r| scoped_request_key(agent.id, r));
            crate::crm::run(db, owner, command, v, header.as_deref()).await
        }
    }
}

async fn verify_active_actors(
    db: &PgPool,
    agent: &crate::Actor,
    owner: &crate::Actor,
) -> Result<()> {
    let ok: bool = sqlx::query_scalar(
        r#"SELECT
            EXISTS(
                SELECT 1 FROM actors
                WHERE workspace_id = $1 AND id = $2 AND NOT human AND enabled
                  AND id NOT IN (SELECT actor_id FROM system_actors)
            )
            AND EXISTS(
                SELECT 1 FROM actors
                WHERE workspace_id = $1 AND id = $3 AND human AND enabled
                  AND id NOT IN (SELECT actor_id FROM system_actors)
            )"#,
    )
    .bind(owner.workspace_id)
    .bind(agent.id)
    .bind(owner.id)
    .fetch_one(db)
    .await?;
    ensure!(ok, "Active agent and human owner actors required");
    Ok(())
}

async fn is_same_or_linked_agent(db: &PgPool, caller_id: Uuid, target_id: Uuid) -> Result<bool> {
    if caller_id == target_id {
        return Ok(true);
    }
    let linked: bool = sqlx::query_scalar(
        r#"SELECT EXISTS(
            SELECT 1 FROM agency_agent_links
            WHERE (source_actor_id = $1 AND target_actor_id = $2)
               OR (source_actor_id = $2 AND target_actor_id = $1)
        )"#,
    )
    .bind(caller_id)
    .bind(target_id)
    .fetch_one(db)
    .await?;
    Ok(linked)
}

async fn guard_distinct_action_author(
    db: &PgPool,
    agent: &crate::Actor,
    workspace_id: Uuid,
    action_id: Uuid,
) -> Result<()> {
    let row: Option<(Uuid, Option<Uuid>, Option<Uuid>)> = sqlx::query_as(
        r#"SELECT a.actor_id, e.actor_id, p.actor_id
           FROM actions a
           LEFT JOIN editions e
             ON e.workspace_id = a.workspace_id AND e.id = a.edition_id
           LEFT JOIN outreach_plans p
             ON p.workspace_id = a.workspace_id AND p.id = a.plan_id
           WHERE a.workspace_id = $1 AND a.id = $2"#,
    )
    .bind(workspace_id)
    .bind(action_id)
    .fetch_optional(db)
    .await?;
    if let Some((action_author, edition_author, plan_author)) = row {
        for author in [Some(action_author), edition_author, plan_author]
            .into_iter()
            .flatten()
        {
            ensure!(
                !is_same_or_linked_agent(db, agent.id, author).await?,
                "Approvals require a distinct decision maker; an agent cannot decide its own action"
            );
        }
    }
    Ok(())
}

async fn guard_distinct_edition_author(
    db: &PgPool,
    agent: &crate::Actor,
    workspace_id: Uuid,
    edition_id: Uuid,
) -> Result<()> {
    let author: Option<Uuid> =
        sqlx::query_scalar("SELECT actor_id FROM editions WHERE workspace_id = $1 AND id = $2")
            .bind(workspace_id)
            .bind(edition_id)
            .fetch_optional(db)
            .await?;
    if let Some(author_id) = author {
        ensure!(
            !is_same_or_linked_agent(db, agent.id, author_id).await?,
            "Approvals require a distinct decision maker; an agent cannot decide its own edition"
        );
    }
    Ok(())
}

async fn guard_distinct_plan_author(
    db: &PgPool,
    agent: &crate::Actor,
    workspace_id: Uuid,
    plan_id: Uuid,
    version: Option<i64>,
) -> Result<()> {
    let version = version.ok_or_else(|| anyhow!("Exact plan version required"))?;
    let authors: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT pv.actor_id FROM plan_versions pv JOIN outreach_plans p
            ON p.workspace_id=pv.workspace_id AND p.id=pv.id
            JOIN plan_versions current_version ON current_version.workspace_id=p.workspace_id
             AND current_version.id=p.id AND current_version.version=p.version
         WHERE p.workspace_id=$1 AND p.id=$2 AND p.version=$3 AND pv.version<=$3",
    )
    .bind(workspace_id)
    .bind(plan_id)
    .bind(version)
    .fetch_all(db)
    .await?;
    ensure!(
        !authors.is_empty(),
        "Plan version unavailable. Read the current plan."
    );
    for author in authors {
        ensure!(
            !is_same_or_linked_agent(db, agent.id, author).await?,
            "Only a separate decision maker can approve or revise a plan"
        );
    }
    Ok(())
}

async fn guard_distinct_broadcast_author(
    db: &PgPool,
    agent: &crate::Actor,
    workspace_id: Uuid,
    edition_id: Uuid,
) -> Result<()> {
    let author: Option<Uuid> = sqlx::query_scalar(
        "SELECT actor_id FROM broadcast_editions WHERE workspace_id = $1 AND id = $2",
    )
    .bind(workspace_id)
    .bind(edition_id)
    .fetch_optional(db)
    .await?;
    if let Some(author_id) = author {
        ensure!(
            !is_same_or_linked_agent(db, agent.id, author_id).await?,
            "Approvals require a distinct decision maker; an agent cannot authorize its own newsletter edition"
        );
    }
    Ok(())
}

async fn guard_distinct_invitation_author(
    db: &PgPool,
    agent: &crate::Actor,
    workspace_id: Uuid,
    invitation_id: Uuid,
) -> Result<()> {
    let author: Option<Uuid> = sqlx::query_scalar(
        "SELECT prepared_by_actor_id FROM linkedin_invitations WHERE workspace_id = $1 AND id = $2",
    )
    .bind(workspace_id)
    .bind(invitation_id)
    .fetch_optional(db)
    .await?;
    if let Some(author_id) = author {
        ensure!(
            !is_same_or_linked_agent(db, agent.id, author_id).await?,
            "Decisions require a distinct actor; an agent cannot record its own LinkedIn invitation"
        );
    }
    Ok(())
}

async fn guard_console_revision(
    db: &PgPool,
    agent: &crate::Actor,
    owner: &crate::Actor,
    v: &Value,
) -> Result<()> {
    let kind = req_str(v, "kind", 20)?;
    let target_id = req_uuid(v, "id")?;
    match kind {
        "action" => guard_distinct_action_author(db, agent, owner.workspace_id, target_id).await,
        "edition" => guard_distinct_edition_author(db, agent, owner.workspace_id, target_id).await,
        "plan" => {
            let ver = v["version"].as_i64().filter(|n| *n > 0);
            guard_distinct_plan_author(db, agent, owner.workspace_id, target_id, ver).await
        }
        _ => bail!("Unknown revision target kind"),
    }
}

async fn guard_owner_command(
    db: &PgPool,
    agent: &crate::Actor,
    owner: &crate::Actor,
    command: &str,
    v: &Value,
) -> Result<()> {
    let w = owner.workspace_id;
    match command {
        "contact_update" => {
            ensure!(
                v["suppressed"] != false,
                "Removing a global opt-out requires human review"
            );
            if let Some(email) = v["email"].as_str() {
                let blocked:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM ses_suppressions WHERE workspace_id=$1 AND email=lower(btrim($2)))")
                .bind(w).bind(email).fetch_one(db).await?;
                ensure!(!blocked, "Email address unavailable");
            }
        }
        "approval_decide" | "delivery_resolve" => {
            let action_id = req_uuid(v, "id")?;
            guard_distinct_action_author(db, agent, w, action_id).await?;
        }
        "plan_decide" => {
            let plan_id = req_uuid(v, "id")?;
            let ver = v["version"].as_i64().filter(|n| *n > 0);
            guard_distinct_plan_author(db, agent, w, plan_id, ver).await?;
        }
        "newsletter_authorize" => {
            let edition_id = req_uuid(v, "id")?;
            guard_distinct_broadcast_author(db, agent, w, edition_id).await?;
        }
        "linkedin_invitation_record" => {
            let invitation_id = req_uuid(v, "id")?;
            guard_distinct_invitation_author(db, agent, w, invitation_id).await?;
        }
        "grant_save" => {
            if v.get("agent_id").is_some() {
                let grantee = req_uuid(v, "agent_id")?;
                ensure!(
                    !is_same_or_linked_agent(db, agent.id, grantee).await?,
                    "An agent cannot grant autonomous outreach authority to itself"
                );
            }
            if v.get("id").is_some() {
                let grant_id = req_uuid(v, "id")?;
                let existing: Option<Uuid> = sqlx::query_scalar(
                    "SELECT agent_id FROM campaign_grants WHERE workspace_id = $1 AND id = $2",
                )
                .bind(w)
                .bind(grant_id)
                .fetch_optional(db)
                .await?;
                if let Some(grantee) = existing {
                    ensure!(
                        !is_same_or_linked_agent(db, agent.id, grantee).await?,
                        "An agent cannot modify its own outreach grant"
                    );
                }
            }
        }
        "agent_set" => {
            let target_id = req_uuid(v, "id")?;
            ensure!(
                !is_same_or_linked_agent(db, agent.id, target_id).await?,
                "An agent cannot modify its own permissions"
            );
            let administers_caller: bool = sqlx::query_scalar(
                "SELECT EXISTS(
                    SELECT 1 FROM agent_delegations
                    WHERE workspace_id = $1 AND admin_id = $2 AND agent_id = $3
                )",
            )
            .bind(w)
            .bind(target_id)
            .bind(agent.id)
            .fetch_one(db)
            .await?;
            ensure!(
                !administers_caller,
                "An agent cannot modify permissions of an agent that administers it"
            );
        }
        "delegation_set" => {
            let admin_id = req_uuid(v, "admin_id")?;
            let target_agent_id = req_uuid(v, "agent_id")?;
            ensure!(
                !is_same_or_linked_agent(db, agent.id, admin_id).await?,
                "An agent cannot delegate administrative authority to itself"
            );
            ensure!(
                !is_same_or_linked_agent(db, agent.id, target_agent_id).await?,
                "An agent cannot modify delegations targeting itself"
            );
        }
        _ => {}
    }
    Ok(())
}

async fn guard_and_map_tenant_mutation(
    db: &PgPool,
    agent: &crate::Actor,
    owner: &crate::Actor,
    action: &str,
    v: &Value,
    raw_req_id: &str,
) -> Result<Value> {
    match action {
        "create_workspace" => {
            let name = req_str(v, "name", 96)?;
            ensure!(
                !name.chars().any(char::is_control),
                "Enter a name of up to 96 bytes"
            );
            let derived_request_id = scoped_workspace_request_uuid(agent.id, raw_req_id);
            Ok(json!({
                "name": name,
                "request_id": derived_request_id,
            }))
        }
        "invite" => {
            let role = req_str(v, "role", 20)?;
            ensure!(
                !role.eq_ignore_ascii_case("owner"),
                "Cannot grant or escalate workspace owner role"
            );
            ensure!(
                matches!(role, "operator" | "viewer"),
                "Only new operator and viewer memberships are permitted"
            );
            let mut payload = v.clone();
            payload["new_member_only"] = json!(true);
            Ok(payload)
        }
        "agent_link" | "agent_unlink" => {
            let target_agent_id = req_uuid(v, "agent_id")?;
            let target_workspace_id = req_uuid(v, "target_workspace_id")?;
            ensure!(
                target_workspace_id != owner.workspace_id,
                "target_workspace_id must be distinct from the current workspace"
            );
            if action == "agent_link" {
                ensure!(
                    !is_same_or_linked_agent(db, agent.id, target_agent_id).await?,
                    "An agent cannot link itself to another workspace"
                );
            }
            Ok(json!({
                "agent_id": target_agent_id,
                "workspace_id": target_workspace_id,
            }))
        }
        _ => Ok(v.clone()),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_idempotent_tenant_mutation(
    db: &PgPool,
    agent: &crate::Actor,
    owner: &crate::Actor,
    op: &str,
    action: &str,
    canonical_v: &Value,
    mapped_v: &Value,
    raw_req_id: &str,
    redact_url: bool,
    worker: &crate::crm::WorkerHealth,
) -> Result<Value> {
    let key = scoped_request_key(agent.id, raw_req_id);
    let hash = Sha256::digest(serde_json::to_vec(&(op, canonical_v))?).to_vec();

    // Reserve before calling services that may commit independently. If we
    // lose the result, stop automatic replay until the owner reconciles it.
    let reserved = sqlx::query(
        "INSERT INTO commands(workspace_id,actor_id,request_key,request_hash,result)
        VALUES($1,$2,$3,$4,'null'::jsonb) ON CONFLICT DO NOTHING",
    )
    .bind(owner.workspace_id)
    .bind(owner.id)
    .bind(&key)
    .bind(&hash)
    .execute(db)
    .await?
    .rows_affected();
    if reserved == 0 {
        let prev = sqlx::query(
        "SELECT request_hash, result FROM commands WHERE workspace_id = $1 AND actor_id = $2 AND request_key = $3",
    )
    .bind(owner.workspace_id)
    .bind(owner.id)
    .bind(&key)
    .fetch_one(db)
    .await?;
        ensure!(
            prev.get::<Vec<u8>, _>(0) == hash,
            "Idempotency key belongs to a different intent"
        );
        let result: Value = prev.get(1);
        ensure!(
            !result.is_null(),
            "Request in progress or result unavailable. Inspect current state before retrying."
        );
        return Ok(result);
    }

    let response = crate::tenants::manage(db, owner, action, mapped_v, worker).await?;
    let stored = if redact_url {
        json!({
            "url": Value::Null,
            "note": "Billing session URL is returned once; start a new request if expired."
        })
    } else {
        response.clone()
    };

    sqlx::query(
        "UPDATE commands SET result=$5 WHERE workspace_id=$1 AND actor_id=$2 AND request_key=$3 AND request_hash=$4 AND result='null'::jsonb",
    )
    .bind(owner.workspace_id)
    .bind(owner.id)
    .bind(&key)
    .bind(&hash)
    .bind(&stored)
    .execute(db)
    .await?;

    Ok(response)
}

fn req_str<'a>(v: &'a Value, key: &str, max: usize) -> Result<&'a str> {
    let s = v
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Missing string: {key}"))?
        .trim();
    ensure!(
        !s.is_empty() && s.len() <= max && !s.contains('\0'),
        "Invalid {key} (1–{max} bytes)"
    );
    Ok(s)
}

fn req_uuid(v: &Value, key: &str) -> Result<Uuid> {
    let parsed: Uuid = req_str(v, key, 36)?
        .parse()
        .map_err(|_| anyhow!("Invalid UUID: {key}"))?;
    ensure!(!parsed.is_nil(), "Invalid UUID: {key}");
    Ok(parsed)
}

fn extract_request_id(v: &mut Value) -> Result<String> {
    let raw = v
        .as_object_mut()
        .ok_or_else(|| anyhow!("Arguments must be an object"))?
        .remove("request_id")
        .ok_or_else(|| anyhow!("Missing string: request_id"))?;
    let s = raw
        .as_str()
        .ok_or_else(|| anyhow!("Missing string: request_id"))?;
    ensure!(
        !s.chars().any(char::is_control),
        "Invalid request_id: control characters are not allowed"
    );
    let trimmed = s.trim();
    ensure!(
        !trimmed.is_empty() && trimmed.len() <= 128,
        "Invalid request_id (1–128 bytes)"
    );
    Ok(trimmed.to_owned())
}

pub(crate) fn scoped_request_key(agent_id: Uuid, request_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"comet-parity-key:");
    hasher.update(agent_id.as_bytes());
    hasher.update([0]);
    hasher.update(request_id.as_bytes());
    format!("p:{}", hex::encode(hasher.finalize()))
}

fn scoped_workspace_request_uuid(agent_id: Uuid, request_id: &str) -> Uuid {
    let mut hasher = Sha256::new();
    hasher.update(b"comet-parity-workspace-request:");
    hasher.update(agent_id.as_bytes());
    hasher.update([0]);
    hasher.update(request_id.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

fn unknown_argument(value: &Value, schema: &Map<String, Value>) -> bool {
    match value {
        Value::Object(map) => {
            let strict = schema.get("additionalProperties") == Some(&Value::Bool(false));
            let props = schema.get("properties").and_then(Value::as_object);
            for (field, item) in map {
                match props.and_then(|p| p.get(field)) {
                    Some(Value::Object(prop)) if unknown_argument(item, prop) => return true,
                    Some(_) => {}
                    None if strict => return true,
                    None => {}
                }
            }
            false
        }
        Value::Array(items) => {
            schema
                .get("items")
                .and_then(Value::as_object)
                .is_some_and(|item_schema| {
                    items.iter().any(|item| unknown_argument(item, item_schema))
                })
        }
        _ => false,
    }
}

fn schema_for(op: &str) -> (Value, Vec<&'static str>) {
    let uuid = json!({"type": "string", "format": "uuid"});
    let key = json!({
        "type": "string",
        "description": "New unique key per intended mutation. Reuse only when retrying exactly the same request.",
        "minLength": 1,
        "maxLength": 128
    });
    let version = json!({"type": "integer", "minimum": 1});
    let limit = json!({"type": "integer", "minimum": 1, "maximum": 100, "default": 25});
    let channel = json!({"type": "string", "enum": ["email", "linkedin", "whatsapp", "sms"]});
    let nullable_str = |desc: &str| json!({"type": ["string", "null"], "description": desc});

    match op {
        "console_snapshot"
        | "console_overview"
        | "tenant_context"
        | "tenant_inbox"
        | "tenant_agent_links"
        | "tenant_sender_status"
        | "tenant_transfers" => (json!({}), vec![]),

        "console_contact_detail" => (json!({"id": uuid}), vec!["id"]),

        "console_revision" => (
            json!({
                "request_id": key,
                "kind": {"type": "string", "enum": ["action", "edition", "plan"]},
                "id": uuid,
                "version": version,
                "feedback": {"type": "string", "minLength": 1, "maxLength": 2000}
            }),
            vec!["request_id", "kind", "id", "feedback"],
        ),

        "console_edition_decide" => (
            json!({
                "request_id": key,
                "id": uuid,
                "approve": {"type": "boolean"}
            }),
            vec!["request_id", "id", "approve"],
        ),

        "tenant_create_workspace" => (
            json!({
                "request_id": key,
                "name": {"type": "string", "minLength": 1, "maxLength": 96}
            }),
            vec!["request_id", "name"],
        ),

        "tenant_brand" => (
            json!({
                "request_id": key,
                "display_name": {"type": "string", "minLength": 1, "maxLength": 120},
                "color": {"type": "string", "minLength": 7, "maxLength": 7, "description": "6-digit hex color like #1a2b3c"}
            }),
            vec!["request_id", "display_name", "color"],
        ),

        "tenant_invite" => (
            json!({
                "request_id": key,
                "email": {"type": "string", "minLength": 3, "maxLength": 320},
                "role": {"type": "string", "enum": ["operator", "viewer"]},
                "name": {"type": "string", "minLength": 1, "maxLength": 120}
            }),
            vec!["request_id", "email", "role"],
        ),

        "tenant_revoke" => (
            json!({
                "request_id": key,
                "email": {"type": "string", "minLength": 3, "maxLength": 320}
            }),
            vec!["request_id", "email"],
        ),

        "tenant_agent_link" | "tenant_agent_unlink" => (
            json!({
                "request_id": key,
                "agent_id": uuid,
                "target_workspace_id": {
                    "type": "string",
                    "format": "uuid",
                    "description": "Destination workspace UUID in the same agency organization, distinct from the current workspace_id."
                }
            }),
            vec!["request_id", "agent_id", "target_workspace_id"],
        ),

        "tenant_sender_save_domain" => (
            json!({
                "request_id": key,
                "from_address": {"type": "string", "minLength": 5, "maxLength": 320}
            }),
            vec!["request_id", "from_address"],
        ),

        "tenant_sender_verify_domain" | "tenant_portal" => {
            (json!({"request_id": key}), vec!["request_id"])
        }

        "tenant_checkout" => (
            json!({
                "request_id": key,
                "plan": {"type": "string", "enum": ["starter", "agency"]}
            }),
            vec!["request_id", "plan"],
        ),

        "owner_approval_decide" => (
            json!({
                "request_id": key,
                "id": uuid,
                "approve": {"type": "boolean"}
            }),
            vec!["request_id", "id", "approve"],
        ),

        "owner_plan_decide" => (
            json!({
                "request_id": key,
                "id": uuid,
                "version": version,
                "approve": {"type": "boolean"}
            }),
            vec!["request_id", "id", "version", "approve"],
        ),

        "owner_newsletter_authorize" => (
            json!({
                "request_id": key,
                "id": uuid,
                "approve": {"type": "boolean"},
                "content_sha256": {"type": "string", "minLength": 1, "maxLength": 64},
                "reason": {"type": "string", "maxLength": 500}
            }),
            vec!["request_id", "id", "approve"],
        ),

        "owner_linkedin_invitation_record" => (
            json!({
                "request_id": key,
                "id": uuid,
                "version": version,
                "status": {"type": "string", "enum": ["sent", "declined", "cancelled", "accepted"]},
                "occurred_at": {"type": "string", "format": "date-time"},
                "note": {"type": "string", "maxLength": 500},
                "provider_event_id": {"type": "string", "minLength": 1, "maxLength": 256}
            }),
            vec!["request_id", "id", "version", "status"],
        ),

        "owner_delivery_resolve" => (
            json!({
                "request_id": key,
                "id": uuid,
                "outcome": {"type": "string", "enum": ["retry", "delivered", "not_delivered"]}
            }),
            vec!["request_id", "id", "outcome"],
        ),

        "owner_grant_list" => (
            json!({
                "agent_id": uuid,
                "campaign_id": uuid,
                "sender_id": uuid,
                "scope": {"type": "string", "enum": ["campaign", "standing"]},
                "active_only": {"type": "boolean"},
                "after_id": uuid,
                "limit": limit
            }),
            vec![],
        ),

        "owner_grant_save" => (
            json!({
                "request_id": key,
                "id": uuid,
                "version": version,
                "agent_id": uuid,
                "campaign_id": uuid,
                "audience_version": version,
                "sender_id": uuid,
                "channel": {"type": "string", "enum": ["email", "linkedin"]},
                "scope": {"type": "string", "enum": ["campaign", "standing"]},
                "expires_at": {"type": "string", "format": "date-time"},
                "outreach_cutoff_at": nullable_str("Optional RFC 3339 outreach cutoff timestamp, or null to clear."),
                "max_new_contacts_per_day": {"type": "integer", "minimum": 1, "maximum": 1000},
                "max_touches": {"type": "integer", "minimum": 1, "maximum": 50},
                "total_budget": {"type": "integer", "minimum": 1, "maximum": 100000}
            }),
            vec!["request_id"],
        ),

        "owner_grant_revoke" => (
            json!({
                "request_id": key,
                "id": uuid,
                "version": version,
                "reason": {"type": "string", "maxLength": 500}
            }),
            vec!["request_id", "id"],
        ),

        "owner_agent_set" => (
            json!({
                "request_id": key,
                "id": uuid,
                "enabled": {"type": "boolean"},
                "can_write": {"type": "boolean"},
                "can_publish": {"type": "boolean"},
                "send_mode": {"type": "string", "enum": ["deny", "review", "allow"]},
                "autonomy_mode": {"type": "string", "enum": ["review", "campaign", "autonomous"]}
            }),
            vec!["request_id", "id", "enabled", "can_write"],
        ),

        "owner_delegation_set" => (
            json!({
                "request_id": key,
                "admin_id": uuid,
                "agent_id": uuid,
                "active": {"type": "boolean"}
            }),
            vec!["request_id", "admin_id", "agent_id", "active"],
        ),

        "owner_sender_save" => (
            json!({
                "request_id": key,
                "id": uuid,
                "version": version,
                "name": {"type": "string", "minLength": 1, "maxLength": 200},
                "channel": channel,
                "address": {"type": "string", "minLength": 1, "maxLength": 320},
                "provider": {"type": "string", "enum": ["simulation", "unipile"]},
                "credential_ref": {"type": "string", "minLength": 5, "maxLength": 104, "description": "Server env alias such as env:UNIPILE_PRIMARY. Never pass a secret."},
                "enabled": {"type": "boolean"},
                "daily_limit": {"type": "integer", "minimum": 0, "maximum": 1000}
            }),
            vec!["request_id"],
        ),

        "owner_contact_address_set" => (
            json!({
                "request_id": key,
                "contact_id": uuid,
                "version": version,
                "channel": {"type": "string", "enum": ["linkedin", "whatsapp", "sms"]},
                "address": {"type": "string", "minLength": 1, "maxLength": 320}
            }),
            vec!["request_id", "contact_id", "version", "channel", "address"],
        ),

        "owner_contact_update" => (
            json!({
                "request_id": key,
                "id": uuid,
                "version": version,
                "name": {"type": "string", "minLength": 1, "maxLength": 200},
                "email": {"type": "string", "minLength": 3, "maxLength": 320},
                "company": {"type": "string", "maxLength": 200},
                "notes": {"type": "string", "maxLength": 10000},
                "suppressed": {"type": "boolean","enum":[true]}
            }),
            vec!["request_id", "id", "version"],
        ),

        "owner_subscription_set" => (
            json!({
                "request_id": key,
                "contact_id": uuid,
                "topic": {"type": "string", "minLength": 1, "maxLength": 80},
                "subscribed": {"type": "boolean"},
                "evidence": {"type": "string", "maxLength": 500}
            }),
            vec!["request_id", "contact_id", "topic", "subscribed"],
        ),

        "owner_inbound_record" => (
            json!({
                "request_id": key,
                "contact_id": uuid,
                "body": {"type": "string", "minLength": 1, "maxLength": 10000}
            }),
            vec!["request_id", "contact_id", "body"],
        ),

        "owner_goal_save" => (
            json!({
                "request_id": key,
                "id": uuid,
                "version": version,
                "actor_id": uuid,
                "title": {"type": "string", "minLength": 1, "maxLength": 300},
                "notes": {"type": "string", "maxLength": 10000},
                "status": {"type": "string", "enum": ["active", "paused", "closed"]}
            }),
            vec!["request_id"],
        ),

        "owner_campaign_save" => (
            json!({
                "request_id": key,
                "id": uuid,
                "version": version,
                "audience_id": uuid,
                "name": {"type": "string", "minLength": 1, "maxLength": 200},
                "brief": {"type": "string", "maxLength": 10000},
                "status": {"type": "string", "enum": ["draft", "active", "paused", "completed", "cancelled"]}
            }),
            vec!["request_id"],
        ),

        "owner_plan_save" => (
            json!({"request_id":key,"id":uuid,"version":version,
              "status":{"type":"string","enum":["active","paused","cancelled"]}}),
            vec!["request_id", "id", "version", "status"],
        ),

        "owner_newsletter_report" => (
            json!({
                "id": uuid,
                "topic": {"type": "string", "maxLength": 80},
                "status": {"type": "string", "enum": ["pending_authorization", "authorized", "sending", "completed", "cancelled", "rejected"]},
                "after_id": uuid,
                "limit": limit
            }),
            vec![],
        ),

        "owner_newsletter_cancel" => (
            json!({
                "request_id": key,
                "id": uuid,
                "reason": {"type": "string", "maxLength": 500}
            }),
            vec!["request_id", "id"],
        ),

        "owner_outreach_history" => (
            json!({
                "kind": {"type": "string", "enum": ["sender", "audience", "campaign", "plan"]},
                "id": uuid,
                "before": version,
                "limit": limit
            }),
            vec!["kind", "id"],
        ),

        "owner_linkedin_credits" | "owner_unipile_account_get" => {
            (json!({"sender_id": uuid}), vec!["sender_id"])
        }

        "owner_unipile_account_list" => (
            json!({
                "channel": channel,
                "after_id": uuid,
                "limit": limit
            }),
            vec![],
        ),

        "owner_unipile_delivery_list" => (
            json!({
                "sender_id": uuid,
                "action_id": uuid,
                "status": {"type": "string", "minLength": 1, "maxLength": 30},
                "correlation_id": {"type": "string", "minLength": 1, "maxLength": 128},
                "limit": limit
            }),
            vec![],
        ),

        "owner_unipile_account_import" | "owner_unipile_account_sync" => (
            json!({
                "request_id": key,
                "sender_id": uuid
            }),
            vec!["request_id", "sender_id"],
        ),

        "owner_unipile_connect_start" => (
            json!({
                "request_id": key,
                "sender_id": uuid,
                "providers": {"type": "array", "items": {"type": "string", "minLength": 1, "maxLength": 64}, "maxItems": 20},
                "ttl_minutes": {"type": "integer", "minimum": 5, "maximum": 1440}
            }),
            vec!["request_id", "sender_id"],
        ),

        "owner_unipile_connect_complete" => (
            json!({
                "request_id": key,
                "sender_id": uuid,
                "notify_body": {"type": "string", "minLength": 1, "maxLength": 8192},
                "unipile_signature": {"type": "string", "minLength": 1, "maxLength": 512},
                "provider_account_id": {"type": "string", "minLength": 1, "maxLength": 200}
            }),
            vec![
                "request_id",
                "sender_id",
                "notify_body",
                "unipile_signature",
            ],
        ),

        "owner_unipile_reconnect_start" => (
            json!({
                "request_id": key,
                "sender_id": uuid,
                "ttl_minutes": {"type": "integer", "minimum": 5, "maximum": 1440}
            }),
            vec!["request_id", "sender_id"],
        ),

        "owner_unipile_account_disconnect" => (
            json!({
                "request_id": key,
                "sender_id": uuid,
                "revoke_remote": {"type": "boolean"},
                "revoke_provider_session": {"type": "boolean"}
            }),
            vec!["request_id", "sender_id"],
        ),

        _ => unreachable!("Unhandled parity operation schema: {op}"),
    }
}

#[cfg(test)]
#[path = "parity_test.rs"]
mod tests;
