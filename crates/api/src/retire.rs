//! Retiring managed projects, and deleting them once retired long enough.
//!
//! A managed project is retired when the user disconnects its app, which
//! Faber learns when introspection answers `active: false` for a token whose
//! signature is valid, or when the app has made no request for the idle
//! period, since an app that stops calling presents no token to introspect.
//! Retiring stops the project's runs, archives its sessions, disables its
//! binding and stamps `retired_at`. Nothing reaches a retired project again:
//! every external lookup asks for the live one, and a reconnected app gets a
//! fresh project. A retired project is kept for a while, then deleted with
//! everything under it.
//!
//! Retiring is one transaction that claims the project by stamping it, so
//! two retirements of one project (two requests with the dead token, or a
//! request and the sweep) leave exactly one to do the work, and a crash
//! leaves the project either live or retired with every session closed. The
//! runs are stopped after the commit; a crash in between ends them anyway.

use std::sync::Arc;
use std::time::Duration;

use diesel::OptionalExtension;
use diesel::sql_types::{Array, Double, Text, Uuid as SqlUuid};
use diesel_async::scoped_futures::ScopedFutureExt;
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use surge::resource::ResourceClaims;
use uuid::Uuid;

use crate::db::DbPool;
use crate::error::{ApiResult, AppError};
use crate::inbox::{self, Inbox};
use crate::managed;
use crate::plugins::daemon::BindingKey;
use crate::plugins::daemon::sessions::hold_opens;
use crate::state::AppState;

/// How often the sweep runs. Idleness and keeping are counted in days.
const SWEEP_EVERY: Duration = Duration::from_secs(60 * 60);
/// How many projects one statement of the sweep takes on.
const BATCH: i64 = 100;

// The derive expands each field as `field: field`, which clippy flags.
#[allow(clippy::redundant_field_names)]
mod rows {
    use diesel::sql_types::{Text, Uuid as SqlUuid};
    use uuid::Uuid;

    #[derive(diesel::QueryableByName)]
    pub struct Claimed {
        #[diesel(sql_type = SqlUuid)]
        pub id: Uuid,
        #[diesel(sql_type = Text)]
        pub managed_by_client: String,
    }

    #[derive(diesel::QueryableByName)]
    pub struct Id {
        #[diesel(sql_type = SqlUuid)]
        pub id: Uuid,
    }
}

/// Which project to retire, and the condition it must still meet when the
/// retirement claims it.
enum Claim<'a> {
    /// The live project `client` manages for the user with this identity.
    Disconnected { identity: Uuid, client: &'a str },
    /// `project`, if it is still live and still unused for `idle`.
    Idle { project: Uuid, idle: Duration },
}

impl Claim<'_> {
    /// Stamps the project retired, answering it, or nothing when there is no
    /// such project or another retirement already claimed it.
    async fn stamp(&self, conn: &mut AsyncPgConnection) -> ApiResult<Option<rows::Claimed>> {
        let stamped = match self {
            Claim::Disconnected { identity, client } => {
                diesel::sql_query(
                    "UPDATE project p SET retired_at = now() FROM users u \
                     WHERE u.identity_id = $1 AND p.owner_id = u.id \
                       AND p.managed_by_client = $2 AND p.retired_at IS NULL \
                     RETURNING p.id, p.managed_by_client",
                )
                .bind::<SqlUuid, _>(*identity)
                .bind::<Text, _>(*client)
                .get_result(conn)
                .await
            }
            Claim::Idle { project, idle } => {
                diesel::sql_query(
                    "UPDATE project SET retired_at = now() \
                     WHERE id = $1 AND managed_by_client IS NOT NULL AND retired_at IS NULL \
                       AND last_used_at < now() - make_interval(secs => $2) \
                     RETURNING id, managed_by_client",
                )
                .bind::<SqlUuid, _>(*project)
                .bind::<Double, _>(idle.as_secs_f64())
                .get_result(conn)
                .await
            }
        };
        stamped
            .optional()
            .map_err(|err| AppError::db(err, "retire.stamp"))
    }
}

/// Retires the live project `client` manages for the user `identity` names,
/// for a disconnected app. Answers the project, or nothing when there is none
/// to retire, which includes one another call is retiring or has retired.
pub async fn disconnected(
    db: &DbPool,
    inbox: &Inbox,
    identity: Uuid,
    client: &str,
) -> ApiResult<Option<Uuid>> {
    retire(db, inbox, Claim::Disconnected { identity, client }).await
}

/// Retires `project` if it is still live and unused for `idle`.
async fn idle(db: &DbPool, inbox: &Inbox, project: Uuid, idle: Duration) -> ApiResult<bool> {
    Ok(retire(db, inbox, Claim::Idle { project, idle })
        .await?
        .is_some())
}

async fn retire(db: &DbPool, inbox: &Inbox, claim: Claim<'_>) -> ApiResult<Option<Uuid>> {
    let mut conn = db.get().await?;
    let retired = conn
        .transaction::<_, AppError, _>(|conn| {
            async move {
                let Some(claimed) = claim.stamp(conn).await? else {
                    return Ok(None);
                };
                let project = claimed.id;
                let binding = BindingKey::new(
                    project,
                    managed::integration_type(&claimed.managed_by_client),
                );
                // An open that started before the stamp finishes first, and
                // its session is closed below; one after it reads the stamp
                // and makes nothing.
                hold_opens(conn, &binding)
                    .await
                    .map_err(|err| AppError::db(err, "retire.hold_opens"))?;
                diesel::sql_query(
                    "UPDATE project_binding SET enabled = false \
                     WHERE project_id = $1 AND plugin_type = $2",
                )
                .bind::<SqlUuid, _>(project)
                .bind::<Text, _>(&binding.plugin)
                .execute(conn)
                .await
                .map_err(|err| AppError::db(err, "retire.binding"))?;
                let open: Vec<rows::Id> = diesel::sql_query(
                    "SELECT s.id FROM session s JOIN workspace w ON w.id = s.workspace_id \
                     WHERE w.project_id = $1 AND s.parent_session_id IS NULL \
                       AND s.closed_at IS NULL",
                )
                .bind::<SqlUuid, _>(project)
                .load(conn)
                .await
                .map_err(|err| AppError::db(err, "retire.sessions"))?;
                // What to stop is more than what to close: archiving a session
                // stops only the agents it spawned, so one the app archived
                // may still have its own run going, on the user's credentials.
                let running: Vec<rows::Id> = diesel::sql_query(
                    "SELECT s.id FROM session s JOIN workspace w ON w.id = s.workspace_id \
                     WHERE w.project_id = $1 AND ( \
                       (s.parent_session_id IS NULL AND s.closed_at IS NULL) \
                       OR EXISTS (SELECT 1 FROM thread t JOIN run r ON r.thread_id = t.id \
                                  WHERE t.session_id = s.id AND r.completed_at IS NULL))",
                )
                .bind::<SqlUuid, _>(project)
                .load(conn)
                .await
                .map_err(|err| AppError::db(err, "retire.running"))?;
                let now = crate::models::now_epoch();
                // Archived as the app archives one: closed with the agents it
                // spawned, and what waits on it dropped. Under the session's
                // lock, so a message being accepted lands before and is
                // dropped, or after and is refused.
                for session in &open {
                    let archived = async {
                        inbox::lock(conn, session.id).await?;
                        crate::children::close(conn, session.id, now).await?;
                        inbox::clear(conn, session.id).await
                    }
                    .await;
                    archived.map_err(|err| AppError::db(err, "retire.archive"))?;
                }
                Ok(Some((project, running)))
            }
            .scope_boxed()
        })
        .await?;
    drop(conn);
    let Some((project, running)) = retired else {
        return Ok(None);
    };
    for session in running {
        inbox.stop(session.id).await;
    }
    tracing::info!(%project, "retired a managed project");
    Ok(Some(project))
}

/// What one sweep did.
#[derive(Debug, Default)]
pub struct Swept {
    /// Projects retired for idleness.
    pub retired: Vec<Uuid>,
    /// Retired projects deleted.
    pub deleted: Vec<Uuid>,
    /// The sessions that went with them, whose state outside the database
    /// is for the caller to drop.
    pub sessions: Vec<Uuid>,
}

/// Retires live managed projects unused for `idle_for`, and deletes retired
/// ones retired for longer than `keep`. A failure ends that part of the
/// sweep and is logged; what was done before it is still answered, and the
/// next sweep takes up the rest.
pub async fn sweep(db: &DbPool, inbox: &Inbox, idle_for: Duration, keep: Duration) -> Swept {
    let mut swept = Swept::default();
    if let Err(error) = retire_idle(db, inbox, idle_for, &mut swept).await {
        tracing::warn!(%error, "retiring idle managed projects stopped");
    }
    if let Err(error) = delete_kept(db, keep, &mut swept).await {
        tracing::warn!(%error, "deleting retired managed projects stopped");
    }
    swept
}

async fn retire_idle(
    db: &DbPool,
    inbox: &Inbox,
    idle_for: Duration,
    swept: &mut Swept,
) -> ApiResult<()> {
    loop {
        let candidates: Vec<rows::Id> = {
            let mut conn = db.get().await?;
            diesel::sql_query(
                "SELECT id FROM project \
                 WHERE managed_by_client IS NOT NULL AND retired_at IS NULL \
                   AND last_used_at < now() - make_interval(secs => $1) \
                 ORDER BY last_used_at LIMIT $2",
            )
            .bind::<Double, _>(idle_for.as_secs_f64())
            .bind::<diesel::sql_types::BigInt, _>(BATCH)
            .load(&mut conn)
            .await
            .map_err(|err| AppError::db(err, "retire.idle.candidates"))?
        };
        let full = candidates.len() as i64 == BATCH;
        // Each one claimed on its own, with idleness checked again: one used
        // since it was listed stays live.
        for candidate in candidates {
            if idle(db, inbox, candidate.id, idle_for).await? {
                swept.retired.push(candidate.id);
            }
        }
        if !full {
            return Ok(());
        }
    }
}

async fn delete_kept(db: &DbPool, keep: Duration, swept: &mut Swept) -> ApiResult<()> {
    loop {
        let mut conn = db.get().await?;
        let (projects, sessions) = conn
            .transaction::<_, AppError, _>(|conn| {
                async move {
                    let projects: Vec<Uuid> = diesel::sql_query(
                        "SELECT id FROM project \
                         WHERE managed_by_client IS NOT NULL \
                           AND retired_at < now() - make_interval(secs => $1) \
                         ORDER BY retired_at LIMIT $2 FOR UPDATE SKIP LOCKED",
                    )
                    .bind::<Double, _>(keep.as_secs_f64())
                    .bind::<diesel::sql_types::BigInt, _>(BATCH)
                    .load::<rows::Id>(conn)
                    .await
                    .map_err(|err| AppError::db(err, "retire.delete.candidates"))?
                    .into_iter()
                    .map(|row| row.id)
                    .collect();
                    if projects.is_empty() {
                        return Ok((projects, Vec::new()));
                    }
                    // Named before the cascade takes them, for their state
                    // outside the database.
                    let sessions: Vec<Uuid> = diesel::sql_query(
                        "SELECT s.id FROM session s JOIN workspace w ON w.id = s.workspace_id \
                         WHERE w.project_id = ANY($1) \
                         UNION SELECT id FROM session WHERE project_id = ANY($1)",
                    )
                    .bind::<Array<SqlUuid>, _>(&projects)
                    .load::<rows::Id>(conn)
                    .await
                    .map_err(|err| AppError::db(err, "retire.delete.sessions"))?
                    .into_iter()
                    .map(|row| row.id)
                    .collect();
                    // The workspace, its sessions with their threads, runs
                    // and transcripts, the binding with its records and its
                    // sessions' keys all go by cascade.
                    diesel::sql_query("DELETE FROM project WHERE id = ANY($1)")
                        .bind::<Array<SqlUuid>, _>(&projects)
                        .execute(conn)
                        .await
                        .map_err(|err| AppError::db(err, "retire.delete"))?;
                    Ok((projects, sessions))
                }
                .scope_boxed()
            })
            .await?;
        drop(conn);
        let full = projects.len() as i64 == BATCH;
        swept.deleted.extend(projects);
        swept.sessions.extend(sessions);
        if !full {
            return Ok(());
        }
    }
}

/// Runs [`sweep`] every hour, from now, for the life of the process.
pub fn spawn_sweep(state: AppState) {
    tokio::spawn(async move {
        let mut every = tokio::time::interval(SWEEP_EVERY);
        loop {
            every.tick().await;
            // One bad pass must not end the sweep for the life of the process.
            let pass = std::panic::AssertUnwindSafe(sweep_once(&state));
            if futures::FutureExt::catch_unwind(pass).await.is_err() {
                tracing::error!("a managed project sweep panicked; trying again next hour");
            }
        }
    });
}

async fn sweep_once(state: &AppState) {
    let settings = &state.config.external;
    let swept = sweep(
        &state.db,
        &state.inbox,
        settings.idle_retire,
        settings.retired_keep,
    )
    .await;
    for project in &swept.retired {
        state.external_streams.retired(*project);
    }
    for session in &swept.sessions {
        state.plugins.session_deleted(*session).await;
    }
    if !swept.deleted.is_empty() {
        state.plugins.refresh_daemons().await;
    }
    if !swept.retired.is_empty() || !swept.deleted.is_empty() {
        tracing::info!(
            retired = swept.retired.len(),
            deleted = swept.deleted.len(),
            "swept managed projects"
        );
    }
}

/// Retires the disconnected app's project when introspection answers that
/// its token is no longer active.
pub struct OnDisconnect {
    db: DbPool,
    inbox: Arc<Inbox>,
    streams: Arc<crate::external_stream::ExternalStreams>,
}

impl OnDisconnect {
    pub fn new(state: &AppState) -> Self {
        OnDisconnect {
            db: state.db.clone(),
            inbox: Arc::clone(&state.inbox),
            streams: Arc::clone(&state.external_streams),
        }
    }
}

#[async_trait::async_trait]
impl crate::external::OnInactive for OnDisconnect {
    async fn inactive(&self, claims: &ResourceClaims) {
        // A subject that names no identity has no user, and so no project.
        let Ok(identity) = claims.sub.parse::<Uuid>() else {
            return;
        };
        if claims.client_id.trim().is_empty() {
            return;
        }
        match disconnected(&self.db, &self.inbox, identity, &claims.client_id).await {
            Ok(Some(project)) => self.streams.retired(project),
            Ok(None) => {}
            Err(error) => tracing::warn!(
                %error,
                client = %claims.client_id,
                "a disconnected app's project was not retired; the next request tries again"
            ),
        }
    }
}

#[cfg(test)]
// The derive expands each field as `field: field`, which clippy flags.
#[allow(clippy::redundant_field_names)]
mod tests {
    use diesel::sql_types::{BigInt, Bool, Nullable};

    use super::*;
    use crate::external_sessions;
    use crate::inbox::Launcher as _;
    use crate::inbox::testing::FakeLauncher;
    use crate::managed::tests::{forget, pool, user};
    use crate::model_choice::Chosen;
    use crate::plugins::daemon::sessions::{Ceilings, Sessions};
    use crate::plugins::daemon::storage::{Limits, Stores};

    /// Further back than any real row in a shared database, so the sweep in
    /// these tests only finds what they backdate.
    const AGES: Duration = Duration::from_secs(10 * 365 * 24 * 60 * 60);
    /// Longer than anything these tests backdate, for the part of a sweep a
    /// test is not about, so that it leaves another test's rows alone.
    const NEVER: Duration = Duration::from_secs(100 * 365 * 24 * 60 * 60);

    struct World {
        pool: DbPool,
        inbox: Arc<Inbox>,
        sessions: Arc<Sessions>,
        launcher: Arc<FakeLauncher>,
    }

    async fn world() -> World {
        let pool = pool().await;
        let inbox = Arc::new(Inbox::new(pool.clone()));
        let launcher = Arc::new(FakeLauncher::default());
        inbox.attach(launcher.clone());
        let sessions = Arc::new(Sessions::new(
            pool.clone(),
            Stores::new(pool.clone(), Limits::default()),
            Arc::clone(&inbox),
            Ceilings::default(),
        ));
        World {
            pool,
            inbox,
            sessions,
            launcher,
        }
    }

    fn client() -> String {
        format!("app-{}", Uuid::now_v7())
    }

    fn fast() -> Chosen {
        Chosen {
            alias: "fast".into(),
            thinking: None,
        }
    }

    /// A user, their identity, and an app's managed project for them.
    async fn managed_for(
        conn: &mut AsyncPgConnection,
        client: &str,
    ) -> (Uuid, Uuid, managed::ManagedProject) {
        let owner = user(conn).await;
        let identity = identity_of(conn, owner).await;
        let project = managed::get_or_create(conn, owner, client).await.unwrap();
        (owner, identity, project)
    }

    async fn identity_of(conn: &mut AsyncPgConnection, owner: Uuid) -> Uuid {
        #[derive(diesel::QueryableByName)]
        struct Identity {
            #[diesel(sql_type = SqlUuid)]
            identity_id: Uuid,
        }
        diesel::sql_query("SELECT identity_id FROM users WHERE id = $1")
            .bind::<SqlUuid, _>(owner)
            .get_result::<Identity>(conn)
            .await
            .unwrap()
            .identity_id
    }

    #[derive(diesel::QueryableByName, Debug, PartialEq)]
    struct State {
        #[diesel(sql_type = Bool)]
        retired: bool,
        #[diesel(sql_type = Nullable<Bool>)]
        enabled: Option<bool>,
    }

    async fn state(conn: &mut AsyncPgConnection, project: Uuid) -> Option<State> {
        diesel::sql_query(
            "SELECT p.retired_at IS NOT NULL AS retired, b.enabled FROM project p \
             LEFT JOIN project_binding b ON b.project_id = p.id WHERE p.id = $1",
        )
        .bind::<SqlUuid, _>(project)
        .get_result(conn)
        .await
        .optional()
        .unwrap()
    }

    #[derive(diesel::QueryableByName)]
    struct Count {
        #[diesel(sql_type = BigInt)]
        count: i64,
    }

    async fn count(conn: &mut AsyncPgConnection, sql: &str, id: Uuid) -> i64 {
        diesel::sql_query(sql)
            .bind::<SqlUuid, _>(id)
            .get_result::<Count>(conn)
            .await
            .unwrap()
            .count
    }

    async fn backdate(conn: &mut AsyncPgConnection, column: &str, project: Uuid) {
        diesel::sql_query(format!(
            "UPDATE project SET {column} = now() - make_interval(secs => $2) WHERE id = $1"
        ))
        .bind::<SqlUuid, _>(project)
        .bind::<Double, _>(AGES.as_secs_f64() + 86_400.0)
        .execute(conn)
        .await
        .unwrap();
    }

    /// A run under way in `session`'s thread, with one transcript entry.
    async fn live_run(conn: &mut AsyncPgConnection, session: Uuid) -> Uuid {
        let run = Uuid::now_v7();
        diesel::sql_query(
            "INSERT INTO run (id, thread_id, created_at) \
             SELECT $1, id, 1 FROM thread WHERE session_id = $2",
        )
        .bind::<SqlUuid, _>(run)
        .bind::<SqlUuid, _>(session)
        .execute(conn)
        .await
        .unwrap();
        diesel::sql_query(
            "INSERT INTO transcript (id, run_id, seq, kind, payload, created_at) \
             VALUES ($1, $2, 0, 'note', '{}'::jsonb, 1)",
        )
        .bind::<SqlUuid, _>(Uuid::now_v7())
        .bind::<SqlUuid, _>(run)
        .execute(conn)
        .await
        .unwrap();
        run
    }

    async fn cleanup(conn: &mut AsyncPgConnection, users: &[Uuid]) {
        diesel::sql_query(
            "DELETE FROM session WHERE project_id IN \
             (SELECT id FROM project WHERE owner_id = ANY($1))",
        )
        .bind::<Array<SqlUuid>, _>(users.to_vec())
        .execute(conn)
        .await
        .unwrap();
        forget(conn, users).await;
    }

    #[tokio::test]
    #[ignore = "needs the database: set DATABASE_URL"]
    async fn a_disconnect_stops_runs_archives_sessions_and_disables_the_binding() {
        let world = world().await;
        let mut conn = world.pool.get().await.unwrap();
        let client = client();
        let (owner, identity, project) = managed_for(&mut conn, &client).await;
        let binding = external_sessions::binding(&mut conn, owner, &client, project.id)
            .await
            .unwrap();

        let busy: Uuid = external_sessions::open(&world.sessions, &binding, "busy")
            .await
            .unwrap()
            .id
            .parse()
            .unwrap();
        let quiet: Uuid = external_sessions::open(&world.sessions, &binding, "quiet")
            .await
            .unwrap()
            .id
            .parse()
            .unwrap();
        // One run under way, and a message waiting behind it.
        for text in ["first", "waiting"] {
            external_sessions::send(&world.sessions, &binding, busy, text, None, &fast())
                .await
                .unwrap();
        }
        assert_eq!(world.launcher.launched().len(), 1);
        assert_eq!(
            count(
                &mut conn,
                "SELECT count(*) FROM session_inbox WHERE session_id = $1",
                busy
            )
            .await,
            1
        );

        // Archived by the app while its run went on, and archived with
        // nothing running: only the first has anything to stop.
        let mut archived = Vec::new();
        for key in ["archived_running", "archived_done"] {
            let session: Uuid = external_sessions::open(&world.sessions, &binding, key)
                .await
                .unwrap()
                .id
                .parse()
                .unwrap();
            external_sessions::archive(&world.sessions, &binding, session)
                .await
                .unwrap();
            archived.push(session);
        }
        live_run(&mut conn, archived[0]).await;

        let retired = disconnected(&world.pool, &world.inbox, identity, &client)
            .await
            .unwrap();
        assert_eq!(retired, Some(project.id));
        assert_eq!(
            state(&mut conn, project.id).await,
            Some(State {
                retired: true,
                enabled: Some(false)
            })
        );
        for session in [busy, quiet] {
            assert_eq!(
                count(
                    &mut conn,
                    "SELECT count(*) FROM session WHERE id = $1 AND closed_at IS NOT NULL",
                    session
                )
                .await,
                1,
                "the session is archived"
            );
        }
        assert_eq!(
            count(
                &mut conn,
                "SELECT count(*) FROM session_inbox WHERE session_id = $1",
                busy
            )
            .await,
            0,
            "what waited is dropped"
        );
        let mut stopped = world.launcher.stopped.lock().unwrap().clone();
        stopped.sort();
        let mut expected = vec![busy, quiet, archived[0]];
        expected.sort();
        assert_eq!(stopped, expected);
        assert!(!world.launcher.running(busy));

        // Nothing reaches it any more, not even an open that held the old
        // binding.
        assert_eq!(
            managed::live(&mut conn, owner, &client).await.unwrap(),
            None
        );
        let error = external_sessions::binding(&mut conn, owner, &client, project.id)
            .await
            .unwrap_err();
        assert!(matches!(error, AppError::NotFound), "{error:?}");
        let error = external_sessions::open(&world.sessions, &binding, "late")
            .await
            .unwrap_err();
        assert!(matches!(error, AppError::NotFound), "{error:?}");
        let error = external_sessions::send(&world.sessions, &binding, quiet, "x", None, &fast())
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                AppError::Coded {
                    code: "session_archived",
                    ..
                }
            ),
            "{error:?}"
        );
        cleanup(&mut conn, &[owner]).await;
    }

    /// However many requests carry the dead token at once, one retires the
    /// project; the rest, and any later one, find nothing to do.
    #[tokio::test]
    #[ignore = "needs the database: set DATABASE_URL"]
    async fn retiring_is_idempotent_under_concurrency() {
        let world = world().await;
        let mut conn = world.pool.get().await.unwrap();
        let client = client();
        let (owner, identity, project) = managed_for(&mut conn, &client).await;
        let other_app = managed::get_or_create(&mut conn, owner, "another_app")
            .await
            .unwrap();

        let calls = (0..8).map(|_| {
            let (pool, inbox, client) =
                (world.pool.clone(), Arc::clone(&world.inbox), client.clone());
            tokio::spawn(async move {
                disconnected(&pool, &inbox, identity, &client)
                    .await
                    .unwrap()
            })
        });
        let answers: Vec<Option<Uuid>> = futures::future::join_all(calls)
            .await
            .into_iter()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            answers.iter().flatten().collect::<Vec<_>>(),
            [&project.id],
            "{answers:?}"
        );
        assert_eq!(
            disconnected(&world.pool, &world.inbox, identity, &client)
                .await
                .unwrap(),
            None
        );
        // Another identity, and another app of the same user, are untouched.
        assert_eq!(
            disconnected(&world.pool, &world.inbox, Uuid::now_v7(), &client)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            managed::live(&mut conn, owner, "another_app")
                .await
                .unwrap(),
            Some(other_app)
        );
        cleanup(&mut conn, &[owner]).await;
    }

    #[tokio::test]
    #[ignore = "needs the database: set DATABASE_URL"]
    async fn a_reconnect_after_retirement_gets_a_fresh_project() {
        let world = world().await;
        let mut conn = world.pool.get().await.unwrap();
        let client = client();
        let (owner, identity, old) = managed_for(&mut conn, &client).await;
        disconnected(&world.pool, &world.inbox, identity, &client)
            .await
            .unwrap()
            .unwrap();

        let fresh = managed::get_or_create(&mut conn, owner, &client)
            .await
            .unwrap();
        assert_ne!(fresh.id, old.id);
        assert_ne!(fresh.workspace_id, old.workspace_id);
        assert_eq!(
            state(&mut conn, fresh.id).await,
            Some(State {
                retired: false,
                enabled: Some(true)
            })
        );
        assert_eq!(
            state(&mut conn, old.id).await,
            Some(State {
                retired: true,
                enabled: Some(false)
            })
        );
        let binding = external_sessions::binding(&mut conn, owner, &client, fresh.id)
            .await
            .unwrap();
        external_sessions::open(&world.sessions, &binding, "k")
            .await
            .unwrap();
        cleanup(&mut conn, &[owner]).await;
    }

    /// The last use is written only once it is stale, and a fresh stamp keeps
    /// a project out of the idle sweep.
    #[tokio::test]
    #[ignore = "needs the database: set DATABASE_URL"]
    async fn the_sweep_retires_only_projects_idle_long_enough() {
        let world = world().await;
        let mut conn = world.pool.get().await.unwrap();
        let client = client();
        let (owner, _, idle_one) = managed_for(&mut conn, &client).await;
        let used = managed::get_or_create(&mut conn, owner, "used_app")
            .await
            .unwrap();
        let touched = managed::get_or_create(&mut conn, owner, "touched_app")
            .await
            .unwrap();
        let binding = external_sessions::binding(&mut conn, owner, &client, idle_one.id)
            .await
            .unwrap();
        let session: Uuid = external_sessions::open(&world.sessions, &binding, "k")
            .await
            .unwrap()
            .id
            .parse()
            .unwrap();
        for project in [idle_one.id, touched.id] {
            backdate(&mut conn, "last_used_at", project).await;
        }
        let recent = |project: Uuid| {
            let pool = world.pool.clone();
            async move {
                let mut conn = pool.get().await.unwrap();
                count(
                    &mut conn,
                    "SELECT count(*) FROM project \
                     WHERE id = $1 AND last_used_at > now() - interval '1 minute'",
                    project,
                )
                .await
                    == 1
            }
        };
        // A stale stamp is renewed; a fresh one is left as it is.
        managed::touch(&mut conn, owner, "touched_app", Duration::from_secs(3600))
            .await
            .unwrap();
        assert!(recent(touched.id).await);
        assert!(!recent(idle_one.id).await);

        let swept = sweep(&world.pool, &world.inbox, AGES, NEVER).await;
        assert!(swept.retired.contains(&idle_one.id), "{swept:?}");
        for project in [used.id, touched.id] {
            assert!(!swept.retired.contains(&project), "{swept:?}");
        }
        assert_eq!(
            state(&mut conn, idle_one.id).await,
            Some(State {
                retired: true,
                enabled: Some(false)
            })
        );
        assert_eq!(
            count(
                &mut conn,
                "SELECT count(*) FROM session WHERE id = $1 AND closed_at IS NOT NULL",
                session
            )
            .await,
            1
        );
        assert_eq!(*world.launcher.stopped.lock().unwrap(), [session]);
        for project in [used.id, touched.id] {
            assert!(!state(&mut conn, project).await.unwrap().retired);
        }
        // Retired once: the next sweep has nothing to retire.
        let again = sweep(&world.pool, &world.inbox, AGES, NEVER).await;
        assert!(!again.retired.contains(&idle_one.id), "{again:?}");
        cleanup(&mut conn, &[owner]).await;
    }

    #[tokio::test]
    #[ignore = "needs the database: set DATABASE_URL"]
    async fn a_retired_project_is_deleted_with_everything_under_it_after_keeping() {
        let world = world().await;
        let mut conn = world.pool.get().await.unwrap();
        let client = client();
        let (owner, identity, old) = managed_for(&mut conn, &client).await;
        let binding = external_sessions::binding(&mut conn, owner, &client, old.id)
            .await
            .unwrap();
        let session: Uuid = external_sessions::open(&world.sessions, &binding, "k")
            .await
            .unwrap()
            .id
            .parse()
            .unwrap();
        external_sessions::send(&world.sessions, &binding, session, "hi", None, &fast())
            .await
            .unwrap();
        let run = live_run(&mut conn, session).await;
        disconnected(&world.pool, &world.inbox, identity, &client)
            .await
            .unwrap()
            .unwrap();
        backdate(&mut conn, "retired_at", old.id).await;
        // Retired just now: kept.
        let kept = managed::get_or_create(&mut conn, owner, &client)
            .await
            .unwrap();
        disconnected(&world.pool, &world.inbox, identity, &client)
            .await
            .unwrap()
            .unwrap();

        let swept = sweep(&world.pool, &world.inbox, NEVER, AGES).await;
        assert!(swept.deleted.contains(&old.id), "{swept:?}");
        assert!(!swept.deleted.contains(&kept.id), "{swept:?}");
        assert!(swept.sessions.contains(&session), "{swept:?}");
        assert_eq!(state(&mut conn, old.id).await, None);
        for (sql, id) in [
            (
                "SELECT count(*) FROM workspace WHERE id = $1",
                old.workspace_id,
            ),
            ("SELECT count(*) FROM session WHERE id = $1", session),
            ("SELECT count(*) FROM thread WHERE session_id = $1", session),
            (
                "SELECT count(*) FROM binding_session WHERE session_id = $1",
                session,
            ),
            (
                "SELECT count(*) FROM project_binding WHERE project_id = $1",
                old.id,
            ),
            ("SELECT count(*) FROM run WHERE id = $1", run),
            ("SELECT count(*) FROM transcript WHERE run_id = $1", run),
        ] {
            assert_eq!(count(&mut conn, sql, id).await, 0, "{sql}");
        }
        assert!(state(&mut conn, kept.id).await.unwrap().retired);
        cleanup(&mut conn, &[owner]).await;
    }
}
