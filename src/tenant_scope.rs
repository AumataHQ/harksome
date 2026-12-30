//! Transaction-local PostgreSQL row-level security scope for tenant-owned CRM queries.
//!
//! Enters the database's configured non-`BYPASSRLS` tenant role via `SET LOCAL ROLE` and sets the
//! transaction-local `comet.workspace_id` GUC. Both automatically revert when the transaction
//! commits or rolls back, leaving background workers, auth/login, webhooks and provisioning
//! unscoped on the default connection role.

use anyhow::{Context, Result, ensure};
use sqlx::PgConnection;
use uuid::Uuid;

/// Enter tenant RLS scope for workspace `w` on an active PostgreSQL transaction.
///
/// Always queries the database's own `comet_tenant_role()` via `comet_enter_tenant_scope($1)`
/// rather than caching a process-wide role name or hashing `current_database()`, so cloned
/// databases (including SQLx `CREATE DATABASE ... TEMPLATE ...` clones) resolve the exact role
/// holding their cloned grants and RLS policies.
pub(crate) async fn enter(t: &mut PgConnection, w: Uuid) -> Result<()> {
    ensure!(!w.is_nil(), "Tenant scope requires a non-nil workspace id");

    let expected_role: String = sqlx::query_scalar("SELECT comet_enter_tenant_scope($1)")
        .bind(w)
        .fetch_one(&mut *t)
        .await
        .context("Failed to enter tenant RLS scope")?;

    // Verify in a separate statement that SET LOCAL ROLE and set_config(..., true) survived across
    // statements (proving an active transaction block) and that the active role cannot bypass RLS.
    let (role, workspace, privileged): (String, Option<String>, bool) = sqlx::query_as(
        "SELECT current_user::text,
                pg_catalog.current_setting('comet.workspace_id', true),
                coalesce(
                    (SELECT r.rolsuper OR r.rolbypassrls
                     FROM pg_catalog.pg_roles r
                     WHERE r.rolname = current_user),
                    true
                )",
    )
    .fetch_one(&mut *t)
    .await
    .context("Failed to verify active tenant RLS scope")?;

    ensure!(
        role == expected_role && !privileged,
        "Tenant scope role switch did not persist (must run inside an active transaction)"
    );
    ensure!(
        workspace.as_deref() == Some(w.to_string().as_str()),
        "Tenant workspace setting did not persist (must run inside an active transaction)"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::{Connection, PgPool};

    struct Seed {
        ws_a: Uuid,
        ws_b: Uuid,
        actor_a: Uuid,
        alice: Uuid,
        bob: Uuid,
        record_a: Uuid,
        action_a: Uuid,
    }

    async fn seed(db: &PgPool) -> Seed {
        let ws_a: Uuid =
            sqlx::query_scalar("INSERT INTO workspaces(name) VALUES('Tenant A') RETURNING id")
                .fetch_one(db)
                .await
                .unwrap();
        let ws_b: Uuid =
            sqlx::query_scalar("INSERT INTO workspaces(name) VALUES('Tenant B') RETURNING id")
                .fetch_one(db)
                .await
                .unwrap();
        let actor_a: Uuid = sqlx::query_scalar(
            "INSERT INTO actors(workspace_id, name, key_hash, human, can_write, send_mode)
             VALUES($1, 'Owner A', $2, true, true, 'deny')
             RETURNING id",
        )
        .bind(ws_a)
        .bind(Uuid::new_v4().as_bytes().to_vec())
        .fetch_one(db)
        .await
        .unwrap();
        let actor_b: Uuid = sqlx::query_scalar(
            "INSERT INTO actors(workspace_id, name, key_hash, human, can_write, send_mode)
             VALUES($1, 'Owner B', $2, true, true, 'deny')
             RETURNING id",
        )
        .bind(ws_b)
        .bind(Uuid::new_v4().as_bytes().to_vec())
        .fetch_one(db)
        .await
        .unwrap();
        let alice: Uuid = sqlx::query_scalar(
            "INSERT INTO contacts(workspace_id, name, email)
             VALUES($1, 'Alice A', 'alice@a.invalid')
             RETURNING id",
        )
        .bind(ws_a)
        .fetch_one(db)
        .await
        .unwrap();
        let bob: Uuid = sqlx::query_scalar(
            "INSERT INTO contacts(workspace_id, name, email)
             VALUES($1, 'Bob B', 'bob@b.invalid')
             RETURNING id",
        )
        .bind(ws_b)
        .fetch_one(db)
        .await
        .unwrap();
        let record_a: Uuid = sqlx::query_scalar(
            "INSERT INTO records(workspace_id, kind, title)
             VALUES($1, 'deal', 'Deal A')
             RETURNING id",
        )
        .bind(ws_a)
        .fetch_one(db)
        .await
        .unwrap();
        let record_b: Uuid = sqlx::query_scalar(
            "INSERT INTO records(workspace_id, kind, title)
             VALUES($1, 'deal', 'Deal B')
             RETURNING id",
        )
        .bind(ws_b)
        .fetch_one(db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO record_contacts(workspace_id, record_id, contact_id)
             VALUES($1, $2, $3), ($4, $5, $6)",
        )
        .bind(ws_a)
        .bind(record_a)
        .bind(alice)
        .bind(ws_b)
        .bind(record_b)
        .bind(bob)
        .execute(db)
        .await
        .unwrap();
        let action_a: Uuid = sqlx::query_scalar(
            "INSERT INTO actions(
                 workspace_id, actor_id, contact_id, contact_version,
                 recipient, subject, body, status
             )
             VALUES($1, $2, $3, 1, 'alice@a.invalid', 'Hello A', 'Body A', 'simulated')
             RETURNING id",
        )
        .bind(ws_a)
        .bind(actor_a)
        .bind(alice)
        .fetch_one(db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO actions(
                 workspace_id, actor_id, contact_id, contact_version,
                 recipient, subject, body, status
             )
             VALUES($1, $2, $3, 1, 'bob@b.invalid', 'Hello B', 'Body B', 'simulated')",
        )
        .bind(ws_b)
        .bind(actor_b)
        .bind(bob)
        .execute(db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO owner_sign_ins(link_hash, workspace_id, actor_id, binding, actor_key_hash)
             VALUES($1, $2, $3, $4, $5)",
        )
        .bind(Uuid::new_v4().as_bytes().to_vec())
        .bind(ws_a)
        .bind(actor_a)
        .bind(b"binding-a".to_vec())
        .bind(b"key-a".to_vec())
        .execute(db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO simulated_messages(key, content, mode, calls, sent, state)
             VALUES($1, $2, 'ok', 1, 1, 'accepted')",
        )
        .bind(Uuid::new_v4())
        .bind(b"msg".to_vec())
        .execute(db)
        .await
        .unwrap();

        Seed {
            ws_a,
            ws_b,
            actor_a,
            alice,
            bob,
            record_a,
            action_a,
        }
    }

    fn assert_denied(err: sqlx::Error, needle: &str) {
        let db_err = err
            .as_database_error()
            .expect("expected PostgreSQL database error");
        assert_eq!(
            db_err.code().as_deref(),
            Some("42501"),
            "unexpected SQLSTATE: {db_err}"
        );
        assert!(
            db_err.message().contains(needle),
            "expected '{needle}' in error message: {db_err}"
        );
    }

    async fn assert_scoped_query_denied(
        db: &PgPool,
        workspace: Uuid,
        sql: &'static str,
        needle: &str,
    ) {
        let mut tx = db.begin().await.unwrap();
        enter(&mut tx, workspace).await.unwrap();
        let err = sqlx::query(sql).execute(&mut *tx).await.unwrap_err();
        assert_denied(err, needle);
        tx.rollback().await.unwrap();
    }

    #[sqlx::test]
    async fn allowed_and_hidden_reads_enforce_rls_and_minimal_grants(db: PgPool) {
        let s = seed(&db).await;

        // Default main role stays unscoped and no table uses FORCE ROW LEVEL SECURITY.
        let forced: i64 =
            sqlx::query_scalar("SELECT count(*) FROM pg_class WHERE relforcerowsecurity")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(forced, 0);
        let all_workspaces: i64 = sqlx::query_scalar("SELECT count(*) FROM workspaces")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(all_workspaces, 2);

        // Read-only transaction enters the non-BYPASSRLS role and hides Tenant B rows across
        // base tables and security_invoker views without explicit WHERE workspace_id filters.
        let mut tx = db.begin().await.unwrap();
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await
            .unwrap();
        enter(&mut tx, s.ws_a).await.unwrap();
        // Re-entering the same workspace in the same transaction is idempotent.
        enter(&mut tx, s.ws_a).await.unwrap();

        let (role, expected, superuser, bypass): (String, String, bool, bool) = sqlx::query_as(
            "SELECT current_user::text, comet_tenant_role(), r.rolsuper, r.rolbypassrls
             FROM pg_catalog.pg_roles r
             WHERE r.rolname = current_user",
        )
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        assert_eq!(role, expected);
        assert!(!superuser);
        assert!(!bypass);

        let visible_workspaces: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM workspaces")
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        assert_eq!(visible_workspaces, vec![s.ws_a]);

        let visible_contacts: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM contacts")
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        assert_eq!(visible_contacts, vec![s.alice]);

        let visible_actors: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM actors")
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        assert_eq!(visible_actors, vec![s.actor_a]);

        let visible_records: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM record_details")
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        assert_eq!(visible_records, vec![s.record_a]);

        let visible_deliveries: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM delivery_history")
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        assert_eq!(visible_deliveries, vec![s.action_a]);

        let visible_plans: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM plan_details")
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        assert!(visible_plans.is_empty());

        // Switching to another workspace inside an already-scoped transaction fails closed.
        assert!(enter(&mut tx, s.ws_b).await.is_err());
        tx.rollback().await.unwrap();

        // Auth, simulated-provider, webhook and organization tables have zero tenant grants.
        for sql in [
            "SELECT count(*) FROM owner_sign_ins",
            "SELECT count(*) FROM simulated_messages",
            "SELECT count(*) FROM inbound_events",
            "SELECT count(*) FROM ses_events",
            "SELECT count(*) FROM unipile_account_callbacks",
        ] {
            assert_scoped_query_denied(&db, s.ws_a, sql, "permission denied").await;
        }
        let has_orgs: bool =
            sqlx::query_scalar("SELECT pg_catalog.to_regclass('organizations') IS NOT NULL")
                .fetch_one(&db)
                .await
                .unwrap();
        if has_orgs {
            assert_scoped_query_denied(
                &db,
                s.ws_a,
                "SELECT count(*) FROM organizations",
                "permission denied",
            )
            .await;
        }
    }

    #[sqlx::test]
    async fn allowed_own_writes_and_denied_cross_workspace_and_restricted_writes(db: PgPool) {
        let s = seed(&db).await;

        // Own-workspace inserts, updates and identity sequences succeed under the tenant role,
        // while cross-workspace UPDATE targets match zero rows.
        let mut tx = db.begin().await.unwrap();
        enter(&mut tx, s.ws_a).await.unwrap();

        let created: Uuid = sqlx::query_scalar(
            "INSERT INTO contacts(workspace_id, name, email)
             VALUES($1, 'Cara A', 'cara@a.invalid')
             RETURNING id",
        )
        .bind(s.ws_a)
        .fetch_one(&mut *tx)
        .await
        .unwrap();

        let own_updated = sqlx::query("UPDATE contacts SET notes = 'Updated' WHERE id = $1")
            .bind(s.alice)
            .execute(&mut *tx)
            .await
            .unwrap()
            .rows_affected();
        assert_eq!(own_updated, 1);

        let cross_updated = sqlx::query("UPDATE contacts SET name = 'Tampered' WHERE id = $1")
            .bind(s.bob)
            .execute(&mut *tx)
            .await
            .unwrap()
            .rows_affected();
        assert_eq!(cross_updated, 0);

        let event_id: i64 = sqlx::query_scalar(
            "INSERT INTO events(workspace_id, actor_id, contact_id, kind, detail)
             VALUES($1, $2, $3, 'contact.created', '{}'::jsonb)
             RETURNING id",
        )
        .bind(s.ws_a)
        .bind(s.actor_a)
        .bind(created)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        assert!(event_id > 0);
        tx.commit().await.unwrap();

        let bob_name: String = sqlx::query_scalar("SELECT name FROM contacts WHERE id = $1")
            .bind(s.bob)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(bob_name, "Bob B");

        // Cross-workspace INSERT is denied by RLS WITH CHECK.
        let mut tx = db.begin().await.unwrap();
        enter(&mut tx, s.ws_a).await.unwrap();
        let insert_err = sqlx::query(
            "INSERT INTO contacts(workspace_id, name, email)
             VALUES($1, 'Intruder', 'intruder@b.invalid')",
        )
        .bind(s.ws_b)
        .execute(&mut *tx)
        .await
        .unwrap_err();
        assert_denied(insert_err, "row-level security");
        tx.rollback().await.unwrap();

        // Moving an existing row into another workspace is denied by RLS WITH CHECK.
        let mut tx = db.begin().await.unwrap();
        enter(&mut tx, s.ws_a).await.unwrap();
        let move_err = sqlx::query("UPDATE contacts SET workspace_id = $1 WHERE id = $2")
            .bind(s.ws_b)
            .bind(s.alice)
            .execute(&mut *tx)
            .await
            .unwrap_err();
        assert_denied(move_err, "row-level security");
        tx.rollback().await.unwrap();

        // Read-only and append-only tables reject disallowed DML by table privileges.
        for sql in [
            "INSERT INTO workspaces(name) VALUES('Rogue Workspace')",
            "UPDATE workspaces SET name = 'Renamed'",
            "DELETE FROM contacts",
            "DELETE FROM events",
        ] {
            assert_scoped_query_denied(&db, s.ws_a, sql, "permission denied").await;
        }
    }

    #[sqlx::test]
    async fn transaction_cleanup_reverts_role_and_workspace_and_rejects_invalid_entry(db: PgPool) {
        let s = seed(&db).await;
        let mut conn = db.acquire().await.unwrap();

        let (base_role, tenant_role): (String, String) =
            sqlx::query_as("SELECT current_user::text, comet_tenant_role()")
                .fetch_one(&mut *conn)
                .await
                .unwrap();
        assert_ne!(base_role, tenant_role);

        // Calling enter() outside an active transaction fails closed and leaves conn clean.
        assert!(enter(&mut conn, s.ws_a).await.is_err());
        let (role, setting): (String, Option<String>) = sqlx::query_as(
            "SELECT current_user::text, pg_catalog.current_setting('comet.workspace_id', true)",
        )
        .fetch_one(&mut *conn)
        .await
        .unwrap();
        assert_eq!(role, base_role);
        assert!(setting.unwrap_or_default().is_empty());

        // Nil workspace UUID is rejected before touching PostgreSQL state.
        let mut tx = Connection::begin(&mut *conn).await.unwrap();
        assert!(enter(&mut tx, Uuid::nil()).await.is_err());
        tx.rollback().await.unwrap();

        // Commit on a pooled connection restores the original role and clears comet.workspace_id.
        let mut tx = Connection::begin(&mut *conn).await.unwrap();
        enter(&mut tx, s.ws_a).await.unwrap();
        let scoped_a: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM contacts")
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        assert_eq!(scoped_a, vec![s.alice]);
        tx.commit().await.unwrap();

        let (after_commit_role, after_commit_ws, unscoped_count): (String, Option<String>, i64) =
            sqlx::query_as(
                "SELECT current_user::text,
                        pg_catalog.current_setting('comet.workspace_id', true),
                        (SELECT count(*) FROM contacts)",
            )
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        assert_eq!(after_commit_role, base_role);
        assert!(after_commit_ws.unwrap_or_default().is_empty());
        assert_eq!(unscoped_count, 2);

        // Reusing the same connection for Tenant B after a failed write and rollback also cleans up.
        let mut tx = Connection::begin(&mut *conn).await.unwrap();
        enter(&mut tx, s.ws_b).await.unwrap();
        let scoped_b: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM contacts")
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        assert_eq!(scoped_b, vec![s.bob]);
        let denied = sqlx::query(
            "INSERT INTO contacts(workspace_id, name, email)
             VALUES($1, 'Wrong Tenant', 'wrong@a.invalid')",
        )
        .bind(s.ws_a)
        .execute(&mut *tx)
        .await
        .unwrap_err();
        assert_denied(denied, "row-level security");
        tx.rollback().await.unwrap();

        let (after_rb_role, after_rb_ws, after_rb_count): (String, Option<String>, i64) =
            sqlx::query_as(
                "SELECT current_user::text,
                        pg_catalog.current_setting('comet.workspace_id', true),
                        (SELECT count(*) FROM contacts)",
            )
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        assert_eq!(after_rb_role, base_role);
        assert!(after_rb_ws.unwrap_or_default().is_empty());
        assert_eq!(after_rb_count, 2);
    }
}
