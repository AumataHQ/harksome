//! Link an existing V2 account without creating another connection or signing in again.
//! The owner selects a sender. Only the scoped provider key can supply the account ID.
use super::*;

pub(super) async fn existing(
    db: &PgPool,
    a: &Actor,
    v: &Value,
    policy: DsnPolicy,
    key: &str,
    hash: &[u8],
) -> Result<Value> {
    ensure!(crate::live::v2(), "Existing accounts require Unipile V2");
    ensure!(
        v.as_object().is_some_and(|o| o.len() == 1),
        "Only sender_id is accepted"
    );
    let sender_id = req_uuid(v, "sender_id")?;
    let w = a.workspace_id;
    let s = load_unipile_sender(db, w, sender_id).await?;
    ensure!(
        !s.enabled,
        "Disable the sender before connecting an existing account"
    );
    ensure!(
        !is_self_service_credential_ref(s.credential_ref.as_deref()),
        "Self-service mailbox senders must connect via Hosted Auth (unipile_connect_start), not account import"
    );
    let allowlist = WorkspaceCredentialAllowlist::from_env()?;
    let client = resolve_sender_client(db, w, sender_id, &allowlist, policy).await?;
    let page = client.list_accounts(50, None).await?;
    ensure!(
        page.cursor.is_none(),
        "Use a dedicated Unipile scope with at most 50 accounts"
    );
    let mut matches = page.items.iter().filter(|r| {
        account_type_matches_channel(&s.channel, &r.account_type)
            && verify_remote_account_identity(&s.channel, &s.address, r).is_ok()
    });
    let found = matches
        .next()
        .ok_or_else(|| anyhow!("No matching verified account in this Unipile scope"))?;
    ensure!(
        matches.next().is_none(),
        "Multiple matches in this scope. Use a dedicated account scope"
    );
    let remote = client.get_account(&found.id).await?;
    ensure!(
        remote.id == found.id && account_type_matches_channel(&s.channel, &remote.account_type),
        "Unipile account changed during verification"
    );
    let identity = verify_remote_account_identity(&s.channel, &s.address, &remote)?;
    let (status, raw, mut caps) = normalize_remote_account(&remote);
    ensure!(
        status == AccountStatus::Ok,
        "Reconnect the account in Unipile before importing"
    );
    caps["verified_identity"] = json!(identity);
    caps["imported"] = json!(true);

    let mut tx = db.begin().await?;
    workspace_lock(&mut tx, w).await?;
    if let Some(prev)=sqlx::query("SELECT request_hash,result FROM commands WHERE workspace_id=$1 AND actor_id=$2 AND request_key=$3")
        .bind(w).bind(a.id).bind(key).fetch_optional(&mut *tx).await? {
        ensure!(prev.get::<Vec<u8>,_>(0)==hash,"Idempotency key belongs to a different intent");
        return Ok(prev.get(1));
    }
    let unchanged:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sender_accounts s JOIN actors a ON s.workspace_id=a.workspace_id WHERE s.workspace_id=$1 AND s.id=$2 AND a.id=$3 AND a.human AND a.enabled AND NOT s.enabled AND s.provider='unipile' AND s.channel=$4 AND s.address=$5 AND s.credential_ref=$6)")
        .bind(w).bind(sender_id).bind(a.id).bind(&s.channel).bind(&s.address).bind(&s.credential_ref).fetch_one(&mut *tx).await?;
    ensure!(unchanged, "Sender or owner changed during verification");
    let id:Uuid=sqlx::query_scalar(r#"INSERT INTO unipile_accounts
        (workspace_id,sender_id,provider_account_id,provider_type,status,provider_status,capabilities,last_synced_at)
        VALUES($1,$2,$3,$4,'ok',$5,$6,now())
        ON CONFLICT(provider_account_id) DO UPDATE SET status='ok',provider_status=excluded.provider_status,
        capabilities=excluded.capabilities,provider_type=excluded.provider_type,last_synced_at=now(),updated_at=now(),
        reconnected_at=now(),disconnected_at=NULL,last_error_code=NULL,last_error_detail=NULL
        WHERE unipile_accounts.workspace_id=excluded.workspace_id AND unipile_accounts.sender_id=excluded.sender_id
          AND unipile_accounts.disconnected_at IS NOT NULL RETURNING id"#)
        .bind(w).bind(sender_id).bind(&remote.id).bind(remote.account_type.to_ascii_uppercase())
        .bind(raw).bind(caps).fetch_optional(&mut *tx).await?.ok_or_else(||anyhow!("Account is already linked"))?;
    sqlx::query("UPDATE unipile_connect_sessions SET cancelled_at=now() WHERE workspace_id=$1 AND sender_id=$2 AND completed_at IS NULL AND cancelled_at IS NULL")
        .bind(w).bind(sender_id).execute(&mut *tx).await?;
    invalidate_sender_plans(&mut tx, w, a.id, sender_id, "sender account connected").await?;
    let out = json!({"id":id,"sender_id":sender_id,"status":"ok","enabled":false});
    emit_event(
        &mut tx,
        w,
        a.id,
        "unipile.account_connected",
        None,
        out.clone(),
    )
    .await?;
    sqlx::query("INSERT INTO commands(workspace_id,actor_id,request_key,request_hash,result) VALUES($1,$2,$3,$4,$5)")
        .bind(w).bind(a.id).bind(key).bind(hash).bind(&out).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(out)
}

pub(crate) async fn live_senders(t: &mut PgConnection, w: Uuid) -> Result<i64> {
    if !crate::live::enabled() {
        return Ok(0);
    }
    let ids:Vec<Uuid>=sqlx::query_scalar("SELECT s.id FROM sender_accounts s JOIN unipile_accounts u ON u.workspace_id=s.workspace_id AND u.sender_id=s.id WHERE s.workspace_id=$1 AND s.provider='unipile' AND s.enabled AND u.status='ok' AND u.disconnected_at IS NULL")
        .bind(w).fetch_all(t).await?;
    Ok(ids
        .iter()
        .filter(|id| crate::live::sender_allowed(w, **id))
        .count() as i64)
}
