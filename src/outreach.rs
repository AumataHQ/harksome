//! Workspace-scoped delivery capabilities. Never expose destinations or provider secrets here.
use super::*;

pub(crate) fn status_tool() -> rmcp::model::Tool {
    rmcp::model::Tool::new(
        "outreach_status",
        "Read the workspace delivery switches and your permissions. For each recipient check plan_preview, the applicable grant, and sender readiness before scheduling. A disabled switch cannot be overridden by an agent.",
        json!({"type":"object","properties":{},"additionalProperties":false})
            .as_object()
            .unwrap()
            .clone(),
    )
}

#[derive(Clone, Copy)]
struct StatusInputs {
    transport_configured: bool,
    webhook_ready: bool,
    prospects_flag: bool,
    production_workspace: bool,
    autonomy_enabled: bool,
    linkedin_authorized: bool,
    linkedin_inmail: bool,
}

fn resend_ready_with(
    w: Uuid,
    policy: &broadcast::BroadcastPolicy,
    transport_configured: bool,
    webhook_ready: bool,
) -> bool {
    policy.workspace_authorized(w)
        && policy.public_url.is_some()
        && policy.has_sender_config(w)
        && policy.can_authorize_any_recipient(w)
        && transport_configured
        && webhook_ready
}

fn newsletters_ready_multi(
    policy: &broadcast::BroadcastPolicy,
    transport_configured_for: impl Fn(Uuid) -> bool,
    webhook_ready_for: impl Fn(Uuid) -> bool,
) -> bool {
    policy
        .candidate_workspaces()
        .into_iter()
        .any(|w| resend_ready_with(w, policy, transport_configured_for(w), webhook_ready_for(w)))
}

#[cfg(test)]
fn newsletters_ready_with(
    policy: &broadcast::BroadcastPolicy,
    transport_configured: bool,
    webhook_ready_for: impl Fn(Uuid) -> bool,
) -> bool {
    newsletters_ready_multi(policy, |_| transport_configured, webhook_ready_for)
}

fn status_with(a: &Actor, policy: &broadcast::BroadcastPolicy, inputs: StatusInputs) -> Value {
    let ready = resend_ready_with(
        a.workspace_id,
        policy,
        inputs.transport_configured,
        inputs.webhook_ready,
    );
    let newsletter_broadcasts = ready && policy.broadcasts_enabled_for(a.workspace_id);
    let prospects = inputs.prospects_flag && inputs.production_workspace;
    json!({
        "prospects_enabled": prospects,
        "autonomy_enabled": inputs.autonomy_enabled,
        "resend_ready": ready,
        "newsletter_broadcasts_enabled": newsletter_broadcasts,
        "newsletter_provider": "resend",
        "linkedin_authorized": inputs.linkedin_authorized,
        "linkedin_inmail": inputs.linkedin_authorized && inputs.linkedin_inmail,
        "manual_invitations": true,
        "can_publish": a.can_publish,
        "send_mode": a.send_mode,
        "autonomy_mode": a.autonomy_mode(),
        "can_write": a.can_write,
        "message_send": "simulation",
        "newsletter_publish": "simulation"
    })
}

pub(crate) fn newsletters_ready() -> bool {
    let policy = broadcast::BroadcastPolicy::from_env();
    newsletters_ready_multi(
        &policy,
        crate::resend::configured_for_workspace,
        resend_events::webhook_ready,
    )
}

pub(crate) fn resend_ready(w: Uuid) -> bool {
    let policy = broadcast::BroadcastPolicy::from_env();
    let configured = crate::resend::configured_for_workspace(w);
    let webhook = resend_events::webhook_ready(w);
    resend_ready_with(w, &policy, configured, webhook)
}

pub(crate) fn status(a: &Actor) -> Value {
    let policy = broadcast::BroadcastPolicy::from_env();
    let inputs = StatusInputs {
        transport_configured: crate::resend::configured_for_workspace(a.workspace_id),
        webhook_ready: resend_events::webhook_ready(a.workspace_id),
        prospects_flag: live::prospects_enabled(),
        production_workspace: live::production_workspace(a.workspace_id),
        autonomy_enabled: live::autonomy_enabled(),
        linkedin_authorized: live::linkedin_authorized(),
        linkedin_inmail: env::var("COMET_LINKEDIN_INMAIL").as_deref() == Ok("enabled"),
    };
    status_with(a, &policy, inputs)
}
pub(crate) async fn snapshot(t: &mut PgConnection, a: &Actor) -> Result<Value> {
    let mut data = status(a);
    let w = a.workspace_id;
    ensure!(a.human, "Owner access required");
    if data["resend_ready"] == true && !broadcast::sender_domain_ready(&mut *t, w).await? {
        data["resend_ready"] = json!(false);
        data["newsletter_broadcasts_enabled"] = json!(false);
    }
    data["campaigns"]=sqlx::query_scalar::<_,Value>(r#"SELECT coalesce(jsonb_agg(c),'[]') FROM (
        SELECT id, name, audience_id, version, status FROM campaigns
        WHERE workspace_id=$1 AND status NOT IN ('completed','cancelled') ORDER BY updated_at DESC,id LIMIT 200) c"#)
        .bind(w).fetch_one(&mut *t).await?;
    data["audiences"]=sqlx::query_scalar::<_,Value>(r#"SELECT coalesce(jsonb_agg(a),'[]') FROM (
        SELECT id,name,version FROM audiences WHERE workspace_id=$1 ORDER BY updated_at DESC,id LIMIT 200) a"#)
        .bind(w).fetch_one(&mut *t).await?;
    data["grants"]=sqlx::query_scalar::<_,Value>(r#"SELECT coalesce(jsonb_agg(g),'[]') FROM (
        SELECT id,agent_id,campaign_id,scope,audience_id,audience_version,sender_id,channel,expires_at,
            outreach_cutoff_at,max_new_contacts_per_day,max_touches,total_budget,revoked_at,version,
            CASE WHEN revoked_at IS NOT NULL THEN 'revoked'
                WHEN least(expires_at,outreach_cutoff_at)<=now() THEN 'expired'
                ELSE 'active' END AS status
        FROM campaign_grants WHERE workspace_id=$1 ORDER BY (revoked_at IS NULL) DESC,updated_at DESC,id LIMIT 100) g"#)
        .bind(w).fetch_one(&mut *t).await?;
    data["editions"]=sqlx::query_scalar::<_,Value>(r#"SELECT coalesce(jsonb_agg(e),'[]') FROM (
        SELECT id,actor_id,topic,subject,heading,preheader,body_text,scheduled_at,recipient_count,status,content_sha256,
            prospect_outreach_authorized AS newsletter_broadcasts_authorized
        FROM broadcast_editions WHERE workspace_id=$1 ORDER BY (status='pending_authorization') DESC,created_at DESC,id LIMIT 50) e"#)
        .bind(w).fetch_one(&mut *t).await?;
    data["invitations"]=sqlx::query_scalar::<_,Value>(r#"SELECT coalesce(jsonb_agg(i),'[]') FROM (
        SELECT l.id,l.version,l.contact_id,c.name AS contact_name,l.sender_id,l.status,l.linkedin_url,
        l.note_draft,l.message_draft,l.reason,l.updated_at
        FROM linkedin_invitations l JOIN contacts c ON c.workspace_id=l.workspace_id AND c.id=l.contact_id
        WHERE l.workspace_id=$1 ORDER BY (l.status='prepared') DESC,l.updated_at DESC,l.id LIMIT 100) i"#)
        .bind(w).fetch_one(&mut *t).await?;
    Ok(data)
}
pub(crate) async fn worker(db: PgPool, mut stop: tokio::sync::watch::Receiver<bool>) {
    if !newsletters_ready() {
        return;
    }
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    while !*stop.borrow() {
        tokio::select! {
            biased;
            _ = stop.changed() => break,
            _ = interval.tick() => {
                if broadcast::tick(&db).await.is_err(){
                    eprintln!("Newsletter worker tick failed (details withheld)");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn test_actor(workspace_id: Uuid) -> Actor {
        Actor {
            id: Uuid::new_v4(),
            workspace_id,
            name: "Owner".to_owned(),
            human: true,
            can_write: true,
            can_publish: true,
            send_mode: "review".to_owned(),
            autonomy_mode: "review".to_owned(),
        }
    }

    fn policy_from(vars: &[(&str, &str)]) -> broadcast::BroadcastPolicy {
        let map: HashMap<&str, &str> = vars.iter().copied().collect();
        broadcast::BroadcastPolicy::from_lookup(|k| map.get(k).map(|v| (*v).to_owned()))
    }

    #[test]
    fn prospect_outreach_flag_does_not_enable_resend_readiness_or_broadcasts() {
        let w = Uuid::new_v4();
        let ws = w.to_string();
        let policy = policy_from(&[
            ("COMET_RESEND_DELIVERY", "enabled"),
            ("COMET_NEWSLETTER_WORKSPACE", &ws),
            ("COMET_RESEND_FROM", "news@example.invalid"),
            ("COMET_PUBLIC_URL", "https://comet.example.invalid"),
            ("COMET_PROSPECT_OUTREACH", "enabled"),
        ]);

        assert!(!policy.newsletter_broadcasts_enabled);
        assert!(!resend_ready_with(w, &policy, true, true));
        assert!(!newsletters_ready_with(&policy, true, |_| true));

        let actor = test_actor(w);
        let st_no_unipile = status_with(
            &actor,
            &policy,
            StatusInputs {
                transport_configured: true,
                webhook_ready: true,
                prospects_flag: true,
                production_workspace: false,
                autonomy_enabled: false,
                linkedin_authorized: false,
                linkedin_inmail: false,
            },
        );
        assert_eq!(st_no_unipile["resend_ready"], false);
        assert_eq!(st_no_unipile["newsletter_broadcasts_enabled"], false);
        assert_eq!(st_no_unipile["prospects_enabled"], false);

        let st_with_unipile = status_with(
            &actor,
            &policy,
            StatusInputs {
                transport_configured: true,
                webhook_ready: true,
                prospects_flag: true,
                production_workspace: true,
                autonomy_enabled: false,
                linkedin_authorized: false,
                linkedin_inmail: false,
            },
        );
        assert_eq!(st_with_unipile["resend_ready"], false);
        assert_eq!(st_with_unipile["newsletter_broadcasts_enabled"], false);
        assert_eq!(st_with_unipile["prospects_enabled"], true);
    }

    #[test]
    fn test_recipient_only_stays_separate_from_prospects_enabled_in_status() {
        let w = Uuid::new_v4();
        let ws = w.to_string();
        let policy = policy_from(&[
            ("COMET_RESEND_DELIVERY", "enabled"),
            ("COMET_NEWSLETTER_WORKSPACE", &ws),
            ("COMET_RESEND_FROM", "news@example.invalid"),
            ("COMET_PUBLIC_URL", "https://comet.example.invalid"),
            ("COMET_NEWSLETTER_TEST_RECIPIENT", "owner@example.invalid"),
            ("COMET_PROSPECT_OUTREACH", "enabled"),
        ]);

        assert!(!policy.newsletter_broadcasts_enabled);
        assert!(resend_ready_with(w, &policy, true, true));
        assert!(newsletters_ready_with(&policy, true, |_| true));

        let actor = test_actor(w);
        // Resend test readiness must NOT flip prospects_enabled on without Unipile prospect senders.
        let st_no_unipile = status_with(
            &actor,
            &policy,
            StatusInputs {
                transport_configured: true,
                webhook_ready: true,
                prospects_flag: true,
                production_workspace: false,
                autonomy_enabled: false,
                linkedin_authorized: false,
                linkedin_inmail: false,
            },
        );
        assert_eq!(st_no_unipile["resend_ready"], true);
        assert_eq!(st_no_unipile["newsletter_broadcasts_enabled"], false);
        assert_eq!(st_no_unipile["prospects_enabled"], false);

        // Unipile prospect outreach being enabled must NOT flip newsletter_broadcasts_enabled on.
        let st_with_unipile = status_with(
            &actor,
            &policy,
            StatusInputs {
                transport_configured: true,
                webhook_ready: true,
                prospects_flag: true,
                production_workspace: true,
                autonomy_enabled: false,
                linkedin_authorized: false,
                linkedin_inmail: false,
            },
        );
        assert_eq!(st_with_unipile["resend_ready"], true);
        assert_eq!(st_with_unipile["newsletter_broadcasts_enabled"], false);
        assert_eq!(st_with_unipile["prospects_enabled"], true);
    }

    #[test]
    fn explicit_newsletter_broadcasts_switch_enables_broadcasts_without_prospects() {
        let w = Uuid::new_v4();
        let other = Uuid::new_v4();
        let ws = w.to_string();
        let policy = policy_from(&[
            ("COMET_RESEND_DELIVERY", "enabled"),
            ("COMET_NEWSLETTER_WORKSPACE", &ws),
            ("COMET_RESEND_FROM", "news@example.invalid"),
            ("COMET_PUBLIC_URL", "https://comet.example.invalid"),
            ("COMET_NEWSLETTER_BROADCASTS", "enabled"),
        ]);

        assert!(policy.newsletter_broadcasts_enabled);
        assert!(resend_ready_with(w, &policy, true, true));
        assert!(newsletters_ready_with(&policy, true, |_| true));
        assert!(!resend_ready_with(other, &policy, true, true));
        assert!(!resend_ready_with(w, &policy, false, true));
        assert!(!resend_ready_with(w, &policy, true, false));

        let actor = test_actor(w);
        let st = status_with(
            &actor,
            &policy,
            StatusInputs {
                transport_configured: true,
                webhook_ready: true,
                prospects_flag: false,
                production_workspace: false,
                autonomy_enabled: false,
                linkedin_authorized: false,
                linkedin_inmail: false,
            },
        );
        assert_eq!(st["resend_ready"], true);
        assert_eq!(st["newsletter_broadcasts_enabled"], true);
        assert_eq!(st["prospects_enabled"], false);

        // Wrong workspace or unready transport/webhook must keep newsletter_broadcasts_enabled false.
        let other_actor = test_actor(other);
        let st_other = status_with(
            &other_actor,
            &policy,
            StatusInputs {
                transport_configured: true,
                webhook_ready: true,
                prospects_flag: false,
                production_workspace: false,
                autonomy_enabled: false,
                linkedin_authorized: false,
                linkedin_inmail: false,
            },
        );
        assert_eq!(st_other["resend_ready"], false);
        assert_eq!(st_other["newsletter_broadcasts_enabled"], false);

        let st_no_webhook = status_with(
            &actor,
            &policy,
            StatusInputs {
                transport_configured: true,
                webhook_ready: false,
                prospects_flag: false,
                production_workspace: false,
                autonomy_enabled: false,
                linkedin_authorized: false,
                linkedin_inmail: false,
            },
        );
        assert_eq!(st_no_webhook["resend_ready"], false);
        assert_eq!(st_no_webhook["newsletter_broadcasts_enabled"], false);
    }

    #[test]
    fn multi_tenant_readiness_isolates_workspaces_and_preserves_broadcast_gates() {
        let ws_a = Uuid::new_v4();
        let ws_b = Uuid::new_v4();
        let ws_disabled = Uuid::new_v4();
        let ws_unknown = Uuid::new_v4();

        let tenants = json!({
            ws_a.to_string(): {
                "enabled": true,
                "api_key_ref": "env:COMET_RESEND_KEY_A",
                "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_A",
                "domain": "mail.a.example.invalid",
                "broadcasts_enabled": true
            },
            ws_b.to_string(): {
                "enabled": true,
                "api_key_ref": "env:COMET_RESEND_KEY_B",
                "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_B",
                "domain": "mail.b.example.invalid",
                "broadcasts_enabled": false,
                "test_recipient": "owner@b.example.invalid"
            },
            ws_disabled.to_string(): {
                "enabled": false,
                "api_key_ref": "env:COMET_RESEND_KEY_C",
                "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_A",
                "domain": "mail.c.example.invalid",
                "broadcasts_enabled": true,
                "test_recipient": "owner@c.example.invalid"
            }
        })
        .to_string();

        // With global COMET_NEWSLETTER_BROADCASTS OFF:
        // - Tenant A (no test_recipient) is NOT ready despite broadcasts_enabled: true.
        // - Tenant B (has test_recipient) IS ready in test-only mode (broadcasts false).
        // - Tenant disabled and unknown workspaces are NOT ready.
        let policy_global_off = policy_from(&[
            ("COMET_RESEND_DELIVERY", "enabled"),
            ("COMET_PUBLIC_URL", "https://harksome.example.invalid"),
            ("COMET_RESEND_TENANTS", &tenants),
            ("COMET_RESEND_KEY_A", "re_fictional_key_a_0001"),
            ("COMET_RESEND_KEY_B", "re_fictional_key_b_0002"),
            ("COMET_RESEND_KEY_C", "re_fictional_key_c_0003"),
            (
                "COMET_RESEND_WEBHOOK_A",
                "whsec_n0wqjht9A2X0qcHoLWswdKXhydL4tAdj",
            ),
            (
                "COMET_RESEND_WEBHOOK_B",
                "whsec_PI8abpLUC3XhWow/YLkk134qQci1A59tSnwukfCzhlQ=",
            ),
            ("COMET_PROSPECT_OUTREACH", "enabled"),
        ]);
        assert!(!resend_ready_with(ws_a, &policy_global_off, true, true));
        assert!(resend_ready_with(ws_b, &policy_global_off, true, true));
        assert!(!resend_ready_with(
            ws_disabled,
            &policy_global_off,
            true,
            true
        ));
        assert!(!resend_ready_with(
            ws_unknown,
            &policy_global_off,
            true,
            true
        ));
        assert!(newsletters_ready_multi(
            &policy_global_off,
            |_| true,
            |_| true
        ));

        // With global COMET_NEWSLETTER_BROADCASTS=enabled:
        // - Tenant A has resend_ready=true and newsletter_broadcasts_enabled=true.
        // - Tenant B stays resend_ready=true and newsletter_broadcasts_enabled=false (test-only).
        // - Disabled and unknown workspaces remain false.
        let policy_global_on = policy_from(&[
            ("COMET_RESEND_DELIVERY", "enabled"),
            ("COMET_NEWSLETTER_BROADCASTS", "enabled"),
            ("COMET_PUBLIC_URL", "https://harksome.example.invalid"),
            ("COMET_RESEND_TENANTS", &tenants),
            ("COMET_RESEND_KEY_A", "re_fictional_key_a_0001"),
            ("COMET_RESEND_KEY_B", "re_fictional_key_b_0002"),
            ("COMET_RESEND_KEY_C", "re_fictional_key_c_0003"),
            (
                "COMET_RESEND_WEBHOOK_A",
                "whsec_n0wqjht9A2X0qcHoLWswdKXhydL4tAdj",
            ),
            (
                "COMET_RESEND_WEBHOOK_B",
                "whsec_PI8abpLUC3XhWow/YLkk134qQci1A59tSnwukfCzhlQ=",
            ),
        ]);
        let st_a = status_with(
            &test_actor(ws_a),
            &policy_global_on,
            StatusInputs {
                transport_configured: true,
                webhook_ready: true,
                prospects_flag: false,
                production_workspace: false,
                autonomy_enabled: false,
                linkedin_authorized: false,
                linkedin_inmail: false,
            },
        );
        assert_eq!(st_a["resend_ready"], true);
        assert_eq!(st_a["newsletter_broadcasts_enabled"], true);

        let st_b = status_with(
            &test_actor(ws_b),
            &policy_global_on,
            StatusInputs {
                transport_configured: true,
                webhook_ready: true,
                prospects_flag: false,
                production_workspace: false,
                autonomy_enabled: false,
                linkedin_authorized: false,
                linkedin_inmail: false,
            },
        );
        assert_eq!(st_b["resend_ready"], true);
        assert_eq!(st_b["newsletter_broadcasts_enabled"], false);

        let st_unknown = status_with(
            &test_actor(ws_unknown),
            &policy_global_on,
            StatusInputs {
                transport_configured: false,
                webhook_ready: false,
                prospects_flag: false,
                production_workspace: false,
                autonomy_enabled: false,
                linkedin_authorized: false,
                linkedin_inmail: false,
            },
        );
        assert_eq!(st_unknown["resend_ready"], false);
        assert_eq!(st_unknown["newsletter_broadcasts_enabled"], false);
    }
}
