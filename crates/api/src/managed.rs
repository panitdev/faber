//! Managed projects: the one project a third-party app holds in a user's
//! account, which the user never sees.
//!
//! A managed project is an ordinary `project` row with `managed_by_client`
//! set to the app's OAuth client id. Three things keep it out of the user's
//! sight:
//!
//! - Its sessions live in a workspace of kind `managed`, which has no
//!   members (the database refuses one). Every session, thread, run and
//!   exchange route reaches a row only through a workspace the caller is a
//!   member of, so none reaches these, and no list includes them.
//! - Project routes authorize by owner, so they filter on
//!   `managed_by_client IS NULL` and answer 404 as for anyone else's project.
//! - Project names are unique only among the user's own projects, so a name
//!   the user picks is never refused because a hidden project has it.
//!
//! A retired project (the user disconnected the app) is never reused: the
//! next request makes a fresh one.

use chrono::{DateTime, Utc};
use diesel::OptionalExtension;
use diesel::sql_types::{Text, Uuid as SqlUuid};
use diesel_async::scoped_futures::ScopedFutureExt;
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use crate::error::{ApiResult, AppError};

/// The workspace kind a managed project's sessions live in.
pub const WORKSPACE_KIND: &str = "managed";

/// The plugin version and config version the integration binding is made
/// with. The binding's config is the app's toolset, empty until the app
/// declares one.
const INTEGRATION_VERSION: &str = "1.0.0";
const INTEGRATION_CONFIG_VERSION: i32 = 1;

/// The plugin type of the binding through which `client_id` serves its
/// tools to its managed project.
pub fn integration_type(client_id: &str) -> String {
    format!("{}:{client_id}", crate::remote_tools::ID)
}

/// Whether `plugin_type` is an app's integration binding.
pub fn is_integration_type(plugin_type: &str) -> bool {
    plugin_type
        .strip_prefix(crate::remote_tools::ID)
        .and_then(|rest| rest.strip_prefix(':'))
        .is_some_and(|client| !client.is_empty())
}

/// A live managed project, with the workspace its sessions live in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedProject {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub created_at: DateTime<Utc>,
}

// The derive expands each field as `field: field`, which clippy flags.
#[allow(clippy::redundant_field_names)]
mod rows {
    use chrono::{DateTime, Utc};
    use diesel::sql_types::{Timestamptz, Uuid as SqlUuid};
    use uuid::Uuid;

    #[derive(diesel::QueryableByName)]
    pub struct Managed {
        #[diesel(sql_type = SqlUuid)]
        pub id: Uuid,
        #[diesel(sql_type = SqlUuid)]
        pub workspace_id: Uuid,
        #[diesel(sql_type = Timestamptz)]
        pub created_at: DateTime<Utc>,
    }

    #[derive(diesel::QueryableByName)]
    pub struct Inserted {
        #[diesel(sql_type = SqlUuid)]
        pub id: Uuid,
        #[diesel(sql_type = Timestamptz)]
        pub created_at: DateTime<Utc>,
    }
}

/// The project `client_id` manages for `owner`, unless it has none or the
/// one it had is retired.
pub async fn live(
    conn: &mut AsyncPgConnection,
    owner: Uuid,
    client_id: &str,
) -> ApiResult<Option<ManagedProject>> {
    let found: Option<rows::Managed> = diesel::sql_query(
        "SELECT p.id, w.id AS workspace_id, p.created_at \
         FROM project p JOIN workspace w ON w.project_id = p.id \
         WHERE p.owner_id = $1 AND p.managed_by_client = $2 AND p.retired_at IS NULL",
    )
    .bind::<SqlUuid, _>(owner)
    .bind::<Text, _>(client_id)
    .get_result(conn)
    .await
    .optional()
    .map_err(|err| AppError::db(err, "managed.live"))?;
    Ok(found.map(|row| ManagedProject {
        id: row.id,
        workspace_id: row.workspace_id,
        created_at: row.created_at,
    }))
}

/// Stamps the live project `client_id` manages for `owner` as used now,
/// unless it was stamped within `every`, so that a busy app costs a write per
/// `every` rather than one per request. No project, no write.
pub async fn touch(
    conn: &mut AsyncPgConnection,
    owner: Uuid,
    client_id: &str,
    every: std::time::Duration,
) -> ApiResult<()> {
    diesel::sql_query(
        "UPDATE project SET last_used_at = now() \
         WHERE owner_id = $1 AND managed_by_client = $2 AND retired_at IS NULL \
           AND last_used_at < now() - make_interval(secs => $3)",
    )
    .bind::<SqlUuid, _>(owner)
    .bind::<Text, _>(client_id)
    .bind::<diesel::sql_types::Double, _>(every.as_secs_f64())
    .execute(conn)
    .await
    .map(|_| ())
    .map_err(|err| AppError::db(err, "managed.touch"))
}

/// [`live`], creating the project, its workspace and its integration binding
/// in one transaction when there is none. Concurrent first calls converge
/// on one project: the unique index on live managed projects decides which
/// insert wins, and the others read the winner's row.
pub async fn get_or_create(
    conn: &mut AsyncPgConnection,
    owner: Uuid,
    client_id: &str,
) -> ApiResult<ManagedProject> {
    if client_id.trim().is_empty() {
        return Err(AppError::internal(
            "managed.get_or_create",
            "an app with no client id cannot manage a project",
        ));
    }
    let client_id = client_id.to_owned();
    conn.transaction::<_, AppError, _>(|conn| {
        async move {
            let project = Uuid::now_v7();
            // The conflict target names the partial unique index, so only a
            // live project of this owner and app makes the insert a no-op;
            // any other violation is still an error. Waiting on a concurrent
            // insert of the same pair ends when that one commits, and the
            // next statement, with a new snapshot, sees it.
            let inserted: Option<rows::Inserted> = diesel::sql_query(
                "INSERT INTO project (id, owner_id, name, managed_by_client) \
                 VALUES ($1, $2, $3, $3) \
                 ON CONFLICT (owner_id, managed_by_client) \
                   WHERE managed_by_client IS NOT NULL AND retired_at IS NULL \
                 DO NOTHING \
                 RETURNING id, created_at",
            )
            .bind::<SqlUuid, _>(project)
            .bind::<SqlUuid, _>(owner)
            .bind::<Text, _>(&client_id)
            .get_result(conn)
            .await
            .optional()
            .map_err(|err| AppError::db(err, "managed.create.project"))?;

            let Some(inserted) = inserted else {
                return live(conn, owner, &client_id).await?.ok_or_else(|| {
                    AppError::internal(
                        "managed.create",
                        "a managed project conflicted on insert but is not there",
                    )
                });
            };

            let workspace = Uuid::now_v7();
            diesel::sql_query(
                "INSERT INTO workspace (id, kind, user_id, project_id, created_at) \
                 VALUES ($1, $2, NULL, $3, $4)",
            )
            .bind::<SqlUuid, _>(workspace)
            .bind::<Text, _>(WORKSPACE_KIND)
            .bind::<SqlUuid, _>(inserted.id)
            .bind::<diesel::sql_types::BigInt, _>(crate::models::now_epoch())
            .execute(conn)
            .await
            .map_err(|err| AppError::db(err, "managed.create.workspace"))?;

            // No limits of its own: a binding with none is held to the
            // operator's `FABER_BINDING_*` ceilings, as a daemon's binding
            // is by default.
            diesel::sql_query(
                "INSERT INTO project_binding \
                   (project_id, plugin_type, version, config_version, config, enabled) \
                 VALUES ($1, $2, $3, $4, '[]'::jsonb, true)",
            )
            .bind::<SqlUuid, _>(inserted.id)
            .bind::<Text, _>(integration_type(&client_id))
            .bind::<Text, _>(INTEGRATION_VERSION)
            .bind::<diesel::sql_types::Integer, _>(INTEGRATION_CONFIG_VERSION)
            .execute(conn)
            .await
            .map_err(|err| AppError::db(err, "managed.create.binding"))?;

            Ok(ManagedProject {
                id: inserted.id,
                workspace_id: workspace,
                created_at: inserted.created_at,
            })
        }
        .scope_boxed()
    })
    .await
}

#[cfg(test)]
// The derive expands each field as `field: field`, which clippy flags.
#[allow(clippy::redundant_field_names)]
pub(crate) mod tests {
    use diesel::sql_types::{Array, Bool, Integer, Jsonb, Nullable, Text, Uuid as SqlUuid};

    use super::*;
    use crate::db::DbPool;

    pub(crate) async fn pool() -> DbPool {
        let url = std::env::var("DATABASE_URL").expect("set DATABASE_URL (see .env)");
        crate::db::init_pool(&url).await
    }

    pub(crate) async fn user(conn: &mut AsyncPgConnection) -> Uuid {
        let id = Uuid::now_v7();
        diesel::sql_query("INSERT INTO users (id, identity_id) VALUES ($1, $2)")
            .bind::<SqlUuid, _>(id)
            .bind::<SqlUuid, _>(Uuid::now_v7())
            .execute(conn)
            .await
            .unwrap();
        id
    }

    /// Deletes the users, and with them their projects, workspaces and
    /// sessions.
    pub(crate) async fn forget(conn: &mut AsyncPgConnection, users: &[Uuid]) {
        diesel::sql_query("DELETE FROM users WHERE id = ANY($1)")
            .bind::<Array<SqlUuid>, _>(users.to_vec())
            .execute(conn)
            .await
            .unwrap();
    }

    #[derive(diesel::QueryableByName, Debug)]
    struct Binding {
        #[diesel(sql_type = Text)]
        plugin_type: String,
        #[diesel(sql_type = Jsonb)]
        config: serde_json::Value,
        #[diesel(sql_type = Bool)]
        enabled: bool,
        #[diesel(sql_type = Nullable<Integer>)]
        max_sessions: Option<i32>,
        #[diesel(sql_type = Nullable<Integer>)]
        max_runs: Option<i32>,
        #[diesel(sql_type = Nullable<Integer>)]
        messages_per_minute: Option<i32>,
    }

    #[derive(diesel::QueryableByName)]
    struct Count {
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        count: i64,
    }

    async fn count(conn: &mut AsyncPgConnection, sql: &str, owner: Uuid) -> i64 {
        diesel::sql_query(sql)
            .bind::<SqlUuid, _>(owner)
            .get_result::<Count>(conn)
            .await
            .unwrap()
            .count
    }

    #[tokio::test]
    #[ignore = "needs the database: set DATABASE_URL"]
    async fn concurrent_first_calls_converge_on_one_project() {
        let pool = pool().await;
        let owner = user(&mut pool.get().await.unwrap()).await;

        let calls = (0..8).map(|_| {
            let pool = pool.clone();
            tokio::spawn(async move {
                let mut conn = pool.get().await.unwrap();
                get_or_create(&mut conn, owner, "app_one").await.unwrap()
            })
        });
        let made: Vec<ManagedProject> = futures::future::join_all(calls)
            .await
            .into_iter()
            .map(Result::unwrap)
            .collect();
        assert!(made.iter().all(|found| *found == made[0]), "{made:?}");

        let mut conn = pool.get().await.unwrap();
        assert_eq!(
            live(&mut conn, owner, "app_one").await.unwrap(),
            Some(made[0].clone())
        );
        assert_eq!(
            count(
                &mut conn,
                "SELECT count(*) FROM project WHERE owner_id = $1",
                owner
            )
            .await,
            1
        );
        assert_eq!(
            count(
                &mut conn,
                "SELECT count(*) FROM workspace w JOIN project p ON p.id = w.project_id \
                 WHERE p.owner_id = $1 AND w.kind = 'managed' AND w.user_id IS NULL",
                owner
            )
            .await,
            1
        );
        let bindings: Vec<Binding> = diesel::sql_query(
            "SELECT plugin_type, config, enabled, max_sessions, max_runs, messages_per_minute \
             FROM project_binding WHERE project_id = $1",
        )
        .bind::<SqlUuid, _>(made[0].id)
        .load(&mut conn)
        .await
        .unwrap();
        assert_eq!(bindings.len(), 1, "{bindings:?}");
        let binding = &bindings[0];
        assert_eq!(binding.plugin_type, "integration:app_one");
        assert_eq!(binding.config, serde_json::json!([]));
        assert!(binding.enabled);
        // The ceilings hold it, as they hold a daemon's binding by default.
        assert_eq!(
            (
                binding.max_sessions,
                binding.max_runs,
                binding.messages_per_minute
            ),
            (None, None, None)
        );
        assert_eq!(
            count(
                &mut conn,
                "SELECT count(*) FROM workspace_member m \
                 JOIN workspace w ON w.id = m.workspace_id \
                 JOIN project p ON p.id = w.project_id WHERE p.owner_id = $1",
                owner
            )
            .await,
            0,
            "a managed workspace has no members"
        );

        // Another app of the same user gets a project of its own.
        let other = get_or_create(&mut conn, owner, "app_two").await.unwrap();
        assert_ne!(other.id, made[0].id);
        assert_ne!(other.workspace_id, made[0].workspace_id);

        forget(&mut conn, &[owner]).await;
    }

    #[tokio::test]
    #[ignore = "needs the database: set DATABASE_URL"]
    async fn a_retired_project_is_not_reused() {
        let pool = pool().await;
        let mut conn = pool.get().await.unwrap();
        let owner = user(&mut conn).await;

        let first = get_or_create(&mut conn, owner, "app_one").await.unwrap();
        diesel::sql_query("UPDATE project SET retired_at = now() WHERE id = $1")
            .bind::<SqlUuid, _>(first.id)
            .execute(&mut conn)
            .await
            .unwrap();
        assert_eq!(live(&mut conn, owner, "app_one").await.unwrap(), None);

        let fresh = get_or_create(&mut conn, owner, "app_one").await.unwrap();
        assert_ne!(fresh.id, first.id);
        assert_ne!(fresh.workspace_id, first.workspace_id);
        assert_eq!(
            live(&mut conn, owner, "app_one").await.unwrap(),
            Some(fresh)
        );
        assert_eq!(
            count(
                &mut conn,
                "SELECT count(*) FROM project WHERE owner_id = $1",
                owner
            )
            .await,
            2,
            "the retired one is kept"
        );

        forget(&mut conn, &[owner]).await;
    }

    /// No member can join a managed workspace, so no user route can reach a
    /// session in it.
    #[tokio::test]
    #[ignore = "needs the database: set DATABASE_URL"]
    async fn nobody_reaches_a_managed_workspace_or_its_sessions() {
        let pool = pool().await;
        let mut conn = pool.get().await.unwrap();
        let owner = user(&mut conn).await;
        let managed = get_or_create(&mut conn, owner, "app_one").await.unwrap();

        let joined = diesel::sql_query(
            "INSERT INTO workspace_member (workspace_id, user_id, role, joined_at) \
             VALUES ($1, $2, 'member', 0)",
        )
        .bind::<SqlUuid, _>(managed.workspace_id)
        .bind::<SqlUuid, _>(owner)
        .execute(&mut conn)
        .await;
        assert!(joined.is_err(), "a managed workspace has no members");

        let session = Uuid::now_v7();
        diesel::insert_into(crate::schema::session::table)
            .values(crate::models::session::NewSession {
                id: session,
                workspace_id: managed.workspace_id,
                title: None,
                created_at: crate::models::now_epoch(),
                project_id: Some(managed.id),
            })
            .execute(&mut conn)
            .await
            .unwrap();

        let reached = crate::access::authorize_session(&mut conn, owner, session).await;
        assert!(matches!(reached, Err(AppError::NotFound)), "{reached:?}");
        let reached =
            crate::access::authorize_workspace(&mut conn, owner, managed.workspace_id).await;
        assert!(matches!(reached, Err(AppError::NotFound)), "{reached:?}");
        // The owner's personal workspace is still theirs.
        let personal = crate::access::personal_workspace(&mut conn, owner)
            .await
            .unwrap();
        assert_ne!(personal.id, managed.workspace_id);

        forget(&mut conn, &[owner]).await;
    }
}
