//! A session's inbox: messages waiting for its next run, from any sender.
//!
//! A message is accepted once its row is written (`session_inbox`), in the
//! same transaction that records its dedupe id (`session_inbox_dedupe`). An
//! idle session starts a run with everything waiting on it; a session runs
//! one at a time, so a message put during a run does not start another: the
//! run reads it after its next tool result, or as its turn ends
//! ([`RunInbox`]), and one the run never reads is taken by the next.
//!
//! Each row carries who sent it, and that is all a sender decides. The run a
//! message starts is the session's own: its owner's credentials, and the
//! model its settings name.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use diesel::OptionalExtension;
use diesel::sql_types::{BigInt, Integer, Jsonb, Text, Uuid as SqlUuid};
use diesel_async::scoped_futures::ScopedFutureExt;
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use plugin::daemon::{DEDUPE_WINDOW, PENDING_CAP};
use uuid::Uuid;

use crate::db::DbPool;
use crate::said::{Author, Origin};

/// The dedupe scope of messages a plugin's binding sends.
pub const PLUGIN: &str = "plugin";

/// The dedupe scope of messages a third-party app sends through the external
/// API, kept apart from any plugin's.
pub const INTEGRATION: &str = "integration";

/// One waiting message, as its run takes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Said {
    pub text: String,
    pub origin: Origin,
}

/// An id a sender gives a message so that sending it again is a no-op. Ids
/// are per session and per `scope`, the kind of sender, so one kind can
/// neither replay nor block another's.
#[derive(Clone, Copy, Debug)]
pub struct Dedupe<'a> {
    pub scope: &'a str,
    /// 1 to 128 printable ASCII characters.
    pub id: &'a str,
}

/// Why a message was not accepted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// No such session in any project.
    Missing,
    /// The session is closed.
    Closed,
    /// As many messages as may wait on one session already do.
    Full,
}

/// Why [`Inbox::put`] failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PutError {
    Refused(Refused),
    /// The database could not be reached; the message was not accepted.
    Unavailable,
}

/// Starts the run that takes a session's waiting messages. The host's is
/// [`StateLauncher`]; tests use a fake.
#[async_trait]
pub trait Launcher: Send + Sync + 'static {
    /// Whether a run of `session` is under way in this process.
    fn running(&self, session: Uuid) -> bool;

    /// Starts a run of `session` with `said` as the user's turn, in order.
    /// Returns once the run is claimed, so `running` answers `true` from then
    /// until it ends.
    async fn launch(&self, session: Uuid, said: Vec<Said>) -> Result<(), String>;

    /// Stops the agents `session` spawned, for one being closed.
    async fn stop_under(&self, session: Uuid);

    /// Stops `session`'s own runs under way and its agents', for one closed
    /// because nobody may spend on it any more.
    async fn stop(&self, session: Uuid);
}

/// Decides whether a session with waiting messages may start a run now, for
/// limits on how many runs something has at once.
#[async_trait]
pub trait Admission: Send + Sync + 'static {
    /// Takes a place for a run of `session`, or answers `false` to leave its
    /// messages waiting.
    async fn admit(&self, session: Uuid, launcher: &dyn Launcher) -> bool;

    /// The run `admit` let through has started.
    fn started(&self, session: Uuid);

    /// Gives back the place `admit` took, for a run that did not start.
    fn withdraw(&self, session: Uuid);

    /// A run of `session` ended. Returns the other sessions that may now be
    /// able to start one.
    async fn ended(&self, session: Uuid) -> Vec<Uuid>;
}

/// The runs something has under way, by what they count against: what an
/// [`Admission`] holds a session back with when its key already runs as many
/// as it may.
pub struct Places<K> {
    held: Mutex<HashMap<K, HashSet<Uuid>>>,
    /// Admitted and not started yet: not running, and not to be reclaimed.
    starting: Mutex<HashSet<Uuid>>,
}

impl<K> Default for Places<K> {
    fn default() -> Self {
        Places {
            held: Mutex::new(HashMap::new()),
            starting: Mutex::new(HashSet::new()),
        }
    }
}

impl<K: Clone + Eq + std::hash::Hash> Places<K> {
    /// Takes a place of `key` for `session`, or `false` when `key` already
    /// holds `cap`. Places of runs that ended without saying so are
    /// reclaimed first.
    pub fn take(&self, launcher: &dyn Launcher, key: &K, session: Uuid, cap: Option<u32>) -> bool {
        let mut starting = self.starting.lock().expect("places poisoned");
        let mut held = self.held.lock().expect("places poisoned");
        let sessions = held.entry(key.clone()).or_default();
        sessions.retain(|other| starting.contains(other) || launcher.running(*other));
        if sessions.contains(&session) {
            return true;
        }
        if cap.is_some_and(|cap| sessions.len() >= cap as usize) {
            return false;
        }
        sessions.insert(session);
        starting.insert(session);
        true
    }

    /// The run of `session` started: it holds its place while it runs.
    pub fn started(&self, session: Uuid) {
        self.starting
            .lock()
            .expect("places poisoned")
            .remove(&session);
    }

    /// Frees the place `session` holds, and names the key it was of.
    pub fn free(&self, session: Uuid) -> Option<K> {
        self.starting
            .lock()
            .expect("places poisoned")
            .remove(&session);
        let mut held = self.held.lock().expect("places poisoned");
        let key = held
            .iter_mut()
            .find_map(|(key, sessions)| sessions.remove(&session).then(|| key.clone()))?;
        if held.get(&key).is_some_and(HashSet::is_empty) {
            held.remove(&key);
        }
        Some(key)
    }
}

/// Rows of the raw queries below.
// The derive expands each field as `field: field`, which clippy flags.
#[allow(clippy::redundant_field_names)]
mod rows {
    use diesel::sql_types::{BigInt, Jsonb, Nullable, Text, Uuid as SqlUuid};
    use uuid::Uuid;

    #[derive(diesel::QueryableByName)]
    pub struct Session {
        #[diesel(sql_type = Nullable<SqlUuid>)]
        pub project_id: Option<Uuid>,
        #[diesel(sql_type = Nullable<BigInt>)]
        pub closed_at: Option<i64>,
    }

    #[derive(diesel::QueryableByName)]
    pub struct Waiting {
        #[diesel(sql_type = BigInt)]
        pub id: i64,
        #[diesel(sql_type = Text)]
        pub content: String,
        #[diesel(sql_type = Jsonb)]
        pub origin: serde_json::Value,
    }

    #[derive(diesel::QueryableByName)]
    pub struct Count {
        #[diesel(sql_type = BigInt)]
        pub count: i64,
    }

    #[derive(diesel::QueryableByName)]
    pub struct SessionId {
        #[diesel(sql_type = SqlUuid)]
        pub session_id: Uuid,
    }

    /// Whose run a session's is, and on what model.
    #[derive(diesel::QueryableByName)]
    pub struct RunsAs {
        #[diesel(sql_type = SqlUuid)]
        pub owner_id: Uuid,
        #[diesel(sql_type = Nullable<Text>)]
        pub model_alias: Option<String>,
        #[diesel(sql_type = Nullable<Text>)]
        pub thinking_effort: Option<String>,
        /// The plugin whose binding opened the session, if one did.
        #[diesel(sql_type = Nullable<Text>)]
        pub plugin_type: Option<String>,
        #[diesel(sql_type = Nullable<Text>)]
        pub binding_model: Option<String>,
        #[diesel(sql_type = Nullable<Text>)]
        pub binding_thinking: Option<String>,
        /// The app that manages the session's project, if one does.
        #[diesel(sql_type = Nullable<Text>)]
        pub managed_by_client: Option<String>,
    }
}

fn logged(error: impl std::fmt::Display) {
    tracing::warn!(%error, "session inbox call failed");
}

/// A waiting row as a run takes it. A column that no longer decodes loses
/// the sender, never the message.
fn said(row: rows::Waiting) -> Said {
    Said {
        text: row.content,
        origin: serde_json::from_value(row.origin).unwrap_or_else(|_| Origin {
            author: Author {
                source: "unknown".to_owned(),
                id: None,
                name: None,
                avatar: None,
            },
            reply_to: None,
        }),
    }
}

/// Holds `session`'s inbox for the rest of the transaction, so accepting a
/// message and closing the session cannot interleave.
pub async fn lock(
    conn: &mut AsyncPgConnection,
    session: Uuid,
) -> Result<(), diesel::result::Error> {
    diesel::sql_query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind::<Text, _>(format!("session_inbox:{session}"))
        .execute(conn)
        .await
        .map(|_| ())
}

/// Drops every message waiting on `session`, for one being closed.
pub async fn clear(
    conn: &mut AsyncPgConnection,
    session: Uuid,
) -> Result<(), diesel::result::Error> {
    diesel::sql_query("DELETE FROM session_inbox WHERE session_id = $1")
        .bind::<SqlUuid, _>(session)
        .execute(conn)
        .await
        .map(|_| ())
}

/// Every session's inbox.
pub struct Inbox {
    db: DbPool,
    cap: usize,
    launcher: OnceLock<Arc<dyn Launcher>>,
    /// Each may hold a session back; a run starts once all admit it.
    admissions: Mutex<Vec<Arc<dyn Admission>>>,
    /// One gate per session with a kick under way, so two kicks never both
    /// see "idle" and start two runs.
    gates: Mutex<HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>,
}

impl Inbox {
    pub fn new(db: DbPool) -> Self {
        Inbox {
            db,
            cap: PENDING_CAP,
            launcher: OnceLock::new(),
            admissions: Mutex::new(Vec::new()),
            gates: Mutex::new(HashMap::new()),
        }
    }

    /// At most `cap` messages wait on one session.
    pub fn with_cap(mut self, cap: usize) -> Self {
        self.cap = cap;
        self
    }

    /// What starts runs. Set once, after the server state exists; until then
    /// accepted messages wait.
    pub fn attach(&self, launcher: Arc<dyn Launcher>) {
        let _ = self.launcher.set(launcher);
    }

    /// Adds something that may hold a session's run back.
    pub fn govern(&self, admission: Arc<dyn Admission>) {
        self.admissions
            .lock()
            .expect("inbox admissions poisoned")
            .push(admission);
    }

    fn admissions(&self) -> Vec<Arc<dyn Admission>> {
        self.admissions
            .lock()
            .expect("inbox admissions poisoned")
            .clone()
    }

    /// Writes `said` to `session`'s inbox inside the caller's transaction,
    /// which must be rolled back on a refusal: the dedupe id of a refused
    /// message is not to be kept. `Ok(Ok(false))` is a replayed dedupe id,
    /// which changes nothing. The caller kicks the session once it commits.
    pub async fn accept(
        &self,
        conn: &mut AsyncPgConnection,
        session: Uuid,
        said: &Said,
        dedupe: Option<Dedupe<'_>>,
    ) -> Result<Result<bool, Refused>, diesel::result::Error> {
        lock(conn, session).await?;
        let found: Option<rows::Session> =
            diesel::sql_query("SELECT project_id, closed_at FROM session WHERE id = $1")
                .bind::<SqlUuid, _>(session)
                .get_result(conn)
                .await
                .optional()?;
        match found {
            // Outside a project there is no owner to run as.
            None
            | Some(rows::Session {
                project_id: None, ..
            }) => return Ok(Err(Refused::Missing)),
            Some(rows::Session {
                closed_at: Some(_), ..
            }) => return Ok(Err(Refused::Closed)),
            Some(_) => {}
        }
        if let Some(dedupe) = dedupe {
            diesel::sql_query(
                "DELETE FROM session_inbox_dedupe WHERE session_id = $1 \
                 AND created_at < now() - make_interval(secs => $2)",
            )
            .bind::<SqlUuid, _>(session)
            .bind::<Integer, _>(DEDUPE_WINDOW.as_secs() as i32)
            .execute(conn)
            .await?;
            let recorded = diesel::sql_query(
                "INSERT INTO session_inbox_dedupe (session_id, scope, dedupe_id) \
                 VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
            )
            .bind::<SqlUuid, _>(session)
            .bind::<Text, _>(dedupe.scope)
            .bind::<Text, _>(dedupe.id)
            .execute(conn)
            .await?;
            if recorded == 0 {
                return Ok(Ok(false));
            }
        }
        let waiting: rows::Count =
            diesel::sql_query("SELECT count(*) AS count FROM session_inbox WHERE session_id = $1")
                .bind::<SqlUuid, _>(session)
                .get_result(conn)
                .await?;
        if waiting.count >= self.cap as i64 {
            return Ok(Err(Refused::Full));
        }
        // Cannot fail to encode: an origin is strings all the way down.
        let origin = serde_json::to_value(&said.origin).unwrap_or_default();
        diesel::sql_query(
            "INSERT INTO session_inbox (session_id, content, origin) VALUES ($1, $2, $3)",
        )
        .bind::<SqlUuid, _>(session)
        .bind::<Text, _>(&said.text)
        .bind::<Jsonb, _>(origin)
        .execute(conn)
        .await?;
        Ok(Ok(true))
    }

    /// Accepts `said` for `session` and returns once it is written. A dedupe
    /// id already recorded against the session makes this a successful no-op.
    /// An idle session starts its run now; a busy one takes the message when
    /// its run ends.
    pub async fn put(
        &self,
        session: Uuid,
        said: Said,
        dedupe: Option<Dedupe<'_>>,
    ) -> Result<(), PutError> {
        enum Failed {
            Refused(Refused),
            Db(diesel::result::Error),
        }
        impl From<diesel::result::Error> for Failed {
            fn from(error: diesel::result::Error) -> Self {
                Failed::Db(error)
            }
        }
        let mut conn = self.db.get().await.map_err(|error| {
            logged(error);
            PutError::Unavailable
        })?;
        let accepted = conn
            .transaction::<bool, Failed, _>(|conn| {
                async move {
                    self.accept(conn, session, &said, dedupe)
                        .await?
                        .map_err(Failed::Refused)
                }
                .scope_boxed()
            })
            .await;
        drop(conn);
        match accepted {
            Ok(true) => self.kick(session).await,
            Ok(false) => {}
            Err(Failed::Refused(refused)) => return Err(PutError::Refused(refused)),
            Err(Failed::Db(error)) => {
                logged(error);
                return Err(PutError::Unavailable);
            }
        }
        Ok(())
    }

    /// Stops the agents `session` spawned, for one being closed.
    pub async fn stop_under(&self, session: Uuid) {
        if let Some(launcher) = self.launcher.get() {
            launcher.stop_under(session).await;
        }
    }

    /// Stops `session`'s runs under way, and those of the agents it spawned.
    pub async fn stop(&self, session: Uuid) {
        if let Some(launcher) = self.launcher.get() {
            launcher.stop(session).await;
        }
    }

    /// A run of `session` ended: its next run takes what waits on it, and
    /// sessions that were held back behind it may start theirs.
    pub async fn run_ended(&self, session: Uuid) {
        let mut others: Vec<Uuid> = Vec::new();
        for admission in self.admissions() {
            for other in admission.ended(session).await {
                if other != session && !others.contains(&other) {
                    others.push(other);
                }
            }
        }
        self.kick(session).await;
        // Oldest waiting first: each takes a freed place before the next
        // is asked.
        for other in others {
            self.kick(other).await;
        }
    }

    /// Kicks every session with waiting messages: what a process that died
    /// before running them left behind. Called once at startup.
    pub async fn recover(&self) {
        let Ok(mut conn) = self.db.get().await.map_err(logged) else {
            return;
        };
        let waiting: Vec<rows::SessionId> =
            match diesel::sql_query("SELECT DISTINCT session_id FROM session_inbox")
                .load(&mut conn)
                .await
            {
                Ok(rows) => rows,
                Err(error) => return logged(error),
            };
        drop(conn);
        for row in waiting {
            self.kick(row.session_id).await;
        }
    }

    fn gate(&self, session: Uuid) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(
            self.gates
                .lock()
                .expect("session gates poisoned")
                .entry(session)
                .or_default(),
        )
    }

    /// Starts a run of `session` with everything waiting on it, unless one is
    /// under way (its end kicks again) or nothing waits. Serialized per
    /// session: the "idle?" check and the claim of the new run happen under
    /// one gate, so two kicks cannot both start a run.
    pub async fn kick(&self, session: Uuid) {
        let Some(launcher) = self.launcher.get() else {
            return;
        };
        let gate = self.gate(session);
        {
            let _held = gate.lock().await;
            if !launcher.running(session) {
                self.start(launcher.as_ref(), session).await;
            }
        }
        // Forget the gate once nobody else holds it.
        let mut gates = self.gates.lock().expect("session gates poisoned");
        if Arc::strong_count(&gate) == 2 {
            gates.remove(&session);
        }
    }

    async fn start(&self, launcher: &dyn Launcher, session: Uuid) {
        let Ok(mut conn) = self.db.get().await.map_err(logged) else {
            return;
        };
        // Nothing waits on a closed session: closing one clears its inbox,
        // and this leaves alone what a close in another process has not
        // cleared yet.
        let waiting: Vec<rows::Waiting> = match diesel::sql_query(
            "SELECT i.id, i.content, i.origin FROM session_inbox i \
             JOIN session s ON s.id = i.session_id \
             WHERE i.session_id = $1 AND s.closed_at IS NULL ORDER BY i.id",
        )
        .bind::<SqlUuid, _>(session)
        .load(&mut conn)
        .await
        {
            Ok(rows) => rows,
            Err(error) => return logged(error),
        };
        drop(conn);
        let Some(last) = waiting.last().map(|row| row.id) else {
            return;
        };
        let admissions = self.admissions();
        for (at, admission) in admissions.iter().enumerate() {
            if !admission.admit(session, launcher).await {
                // Held back: the places taken so far go back.
                for taken in &admissions[..at] {
                    taken.withdraw(session);
                }
                return;
            }
        }

        let said = waiting.into_iter().map(said).collect();
        let launched = launcher.launch(session, said).await;
        for admission in &admissions {
            match launched {
                Ok(()) => admission.started(session),
                Err(_) => admission.withdraw(session),
            }
        }
        if let Err(error) = launched {
            // Left waiting: the session getting a model, or the next
            // message, kicks again.
            tracing::warn!(%session, %error, "inbox messages wait: no run started");
            return;
        }
        // The run has recorded them as its input. A crash before this line
        // delivers them twice; one after it, never — the run already has them.
        let Ok(mut conn) = self.db.get().await.map_err(logged) else {
            return;
        };
        if let Err(error) =
            diesel::sql_query("DELETE FROM session_inbox WHERE session_id = $1 AND id <= $2")
                .bind::<SqlUuid, _>(session)
                .bind::<BigInt, _>(last)
                .execute(&mut conn)
                .await
        {
            logged(error);
        }
    }
}

/// One run's view of its session's inbox: the messages that arrive while the
/// run is under way, which it reads instead of leaving them for the next.
///
/// A message a run reads stays in the inbox until the run commits. A run
/// that fails first leaves it waiting, and the next run takes it.
pub struct RunInbox {
    inbox: Arc<Inbox>,
    session: Uuid,
    /// The last row this run read; every row up to it was read.
    through: Mutex<i64>,
}

impl RunInbox {
    pub fn new(inbox: Arc<Inbox>, session: Uuid) -> Self {
        RunInbox {
            inbox,
            session,
            through: Mutex::new(0),
        }
    }

    /// The messages put since this run last looked, in order. Nothing when
    /// the database cannot be reached: they wait.
    pub async fn take(&self) -> Vec<Said> {
        let through = *self.through.lock().expect("inbox cursor poisoned");
        let Ok(mut conn) = self.inbox.db.get().await.map_err(logged) else {
            return Vec::new();
        };
        let waiting: Vec<rows::Waiting> = match diesel::sql_query(
            "SELECT id, content, origin FROM session_inbox \
             WHERE session_id = $1 AND id > $2 ORDER BY id",
        )
        .bind::<SqlUuid, _>(self.session)
        .bind::<BigInt, _>(through)
        .load(&mut conn)
        .await
        {
            Ok(rows) => rows,
            Err(error) => {
                logged(error);
                return Vec::new();
            }
        };
        if let Some(last) = waiting.last() {
            *self.through.lock().expect("inbox cursor poisoned") = last.id;
        }
        waiting.into_iter().map(said).collect()
    }

    /// The run committed: what it read is delivered, and leaves the inbox.
    pub async fn delivered(&self) {
        let through = *self.through.lock().expect("inbox cursor poisoned");
        if through == 0 {
            return;
        }
        let Ok(mut conn) = self.inbox.db.get().await.map_err(logged) else {
            return;
        };
        // A crash before this line delivers them again, to the next run;
        // one after it, never.
        if let Err(error) =
            diesel::sql_query("DELETE FROM session_inbox WHERE session_id = $1 AND id <= $2")
                .bind::<SqlUuid, _>(self.session)
                .bind::<BigInt, _>(through)
                .execute(&mut conn)
                .await
        {
            logged(error);
        }
    }
}

/// The model, and the stored thinking selection, a run of the session
/// `runs_as` describes uses. A session a binding opened runs on the model
/// the owner picked for that binding, except in a managed project: there the
/// app names the model with each message, and it is remembered on the
/// session. Any other session runs on the model it remembers.
fn run_model(runs_as: rows::RunsAs) -> Result<(String, Option<String>), &'static str> {
    if runs_as.managed_by_client.is_some() {
        return Ok((
            runs_as
                .model_alias
                .ok_or("the app named no model for this session")?,
            runs_as.thinking_effort,
        ));
    }
    match runs_as.plugin_type {
        Some(_) => Ok((
            runs_as
                .binding_model
                .ok_or("the owner has not picked a model for this binding")?,
            runs_as.binding_thinking,
        )),
        None => Ok((
            runs_as
                .model_alias
                .ok_or("no model has been picked for this session")?,
            runs_as.thinking_effort,
        )),
    }
}

/// The host's [`Launcher`]: a run as the session's owner would start one, on
/// the model [`run_model`] picks.
pub struct StateLauncher(pub crate::state::AppState);

#[async_trait]
impl Launcher for StateLauncher {
    fn running(&self, session: Uuid) -> bool {
        crate::run::is_running(&self.0.runs, session)
    }

    async fn launch(&self, session: Uuid, said: Vec<Said>) -> Result<(), String> {
        let state = &self.0;
        let mut conn = state.db.get().await.map_err(|error| error.to_string())?;
        let runs_as: rows::RunsAs = diesel::sql_query(
            "SELECT p.owner_id, s.model_alias, s.thinking_effort, b.plugin_type, \
                    pb.model_alias AS binding_model, pb.thinking_effort AS binding_thinking, \
                    p.managed_by_client \
             FROM session s JOIN project p ON p.id = s.project_id \
             LEFT JOIN binding_session b ON b.session_id = s.id \
             LEFT JOIN project_binding pb \
               ON pb.project_id = b.project_id AND pb.plugin_type = b.plugin_type \
             WHERE s.id = $1",
        )
        .bind::<SqlUuid, _>(session)
        .get_result(&mut conn)
        .await
        .map_err(|error| format!("the session is not in a project: {error}"))?;
        let owner = runs_as.owner_id;
        let (model, thinking) = run_model(runs_as)?;
        let resolved = crate::resolve::resolve_model(state, owner, &model)
            .await
            .map_err(|error| format!("model `{model}`: {error}"))?;
        let thinking = crate::models::thinking::ThinkingSelection::from_stored(thinking.as_deref());
        let thread = crate::routes::sessions::resolve_thread(&mut conn, session, None)
            .await
            .map_err(|error| error.to_string())?;
        // One user turn of several messages: they were all said before the
        // agent could answer any of them.
        let input = said
            .into_iter()
            .map(|said| crate::run::TurnMessage::said(said.text, said.origin))
            .collect();
        crate::routes::sessions::launch_run(
            state,
            conn,
            crate::routes::sessions::Launch {
                session_id: session,
                thread_id: thread,
                user_id: owner,
                resolved,
                thinking,
                input,
                compact: None,
            },
        )
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
    }

    async fn stop_under(&self, session: Uuid) {
        let state = &self.0;
        crate::subagents::stop_under(&state.db, &state.interrupts, &state.agent_stops, session)
            .await;
    }

    async fn stop(&self, session: Uuid) {
        let state = &self.0;
        match state.db.get().await {
            // Not as its spawner would: a top-level session has none to
            // report to.
            Ok(mut conn) => {
                if let Err(error) =
                    crate::subagents::halt(&mut conn, &state.interrupts, None, session).await
                {
                    tracing::warn!(%session, %error, "its runs were not stopped");
                }
            }
            Err(error) => tracing::warn!(%session, %error, "its runs were not stopped"),
        }
        self.stop_under(session).await;
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use std::collections::HashSet;

    use super::*;

    /// Records launches; a session is "running" until the test ends it.
    #[derive(Default)]
    pub struct FakeLauncher {
        running: Mutex<HashSet<Uuid>>,
        launched: Mutex<Vec<(Uuid, String)>>,
        pub said: Mutex<Vec<Said>>,
        pub refuse: std::sync::atomic::AtomicBool,
        /// The sessions whose agents were stopped.
        pub stopped_under: Mutex<Vec<Uuid>>,
        /// The sessions whose own runs were stopped.
        pub stopped: Mutex<Vec<Uuid>>,
    }

    impl FakeLauncher {
        /// Each run started: its session and its messages, joined.
        pub fn launched(&self) -> Vec<(Uuid, String)> {
            self.launched.lock().unwrap().clone()
        }

        pub fn end(&self, session: Uuid) {
            self.running.lock().unwrap().remove(&session);
        }
    }

    #[async_trait]
    impl Launcher for FakeLauncher {
        fn running(&self, session: Uuid) -> bool {
            self.running.lock().unwrap().contains(&session)
        }

        async fn launch(&self, session: Uuid, said: Vec<Said>) -> Result<(), String> {
            // Spelled out: `load` on its own is the query method in scope.
            if std::sync::atomic::AtomicBool::load(
                &self.refuse,
                std::sync::atomic::Ordering::SeqCst,
            ) {
                return Err("no model".into());
            }
            self.running.lock().unwrap().insert(session);
            let text = said
                .iter()
                .map(|said| said.text.as_str())
                .collect::<Vec<_>>()
                .join("\n\n");
            self.launched.lock().unwrap().push((session, text));
            self.said.lock().unwrap().extend(said);
            Ok(())
        }

        async fn stop_under(&self, session: Uuid) {
            self.stopped_under.lock().unwrap().push(session);
        }

        async fn stop(&self, session: Uuid) {
            self.end(session);
            self.stopped.lock().unwrap().push(session);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::FakeLauncher;
    use super::*;
    use crate::plugins::daemon::fixture::Fixture;

    fn inbox(fixture: &Fixture) -> (Inbox, Arc<FakeLauncher>) {
        let inbox = Inbox::new(fixture.pool.clone()).with_cap(2);
        let launcher = Arc::new(FakeLauncher::default());
        inbox.attach(launcher.clone());
        (inbox, launcher)
    }

    fn from_agent(text: &str) -> Said {
        Said {
            text: text.to_owned(),
            origin: Origin::agent(Uuid::nil(), Some("reviewer")),
        }
    }

    const AGENT: &str = "agent";

    fn runs_as(plugin: Option<&str>, managed: Option<&str>) -> rows::RunsAs {
        rows::RunsAs {
            owner_id: Uuid::nil(),
            model_alias: Some("session-model".into()),
            thinking_effort: Some("high".into()),
            plugin_type: plugin.map(str::to_owned),
            binding_model: Some("binding-model".into()),
            binding_thinking: None,
            managed_by_client: managed.map(str::to_owned),
        }
    }

    #[test]
    fn a_run_uses_the_binding_s_model_except_in_a_managed_project() {
        let session = Ok(("session-model".to_owned(), Some("high".to_owned())));
        assert_eq!(run_model(runs_as(None, None)), session);
        assert_eq!(
            run_model(runs_as(Some("discord"), None)),
            Ok(("binding-model".to_owned(), None))
        );
        // The app named the model with its message; the binding names none.
        assert_eq!(
            run_model(runs_as(Some("integration:app"), Some("app"))),
            session
        );
        let mut unnamed = runs_as(Some("integration:app"), Some("app"));
        unnamed.model_alias = None;
        assert!(run_model(unnamed).is_err());
    }

    #[tokio::test]
    #[ignore = "needs the database: set DATABASE_URL"]
    async fn a_message_starts_a_run_of_an_idle_session_no_binding_opened() {
        let fixture = Fixture::new(1).await;
        let (inbox, launcher) = inbox(&fixture);
        let session = fixture.sessions[0];

        inbox.put(session, from_agent("first"), None).await.unwrap();
        assert_eq!(launcher.launched(), [(session, "first".to_owned())]);
        assert_eq!(*launcher.said.lock().unwrap(), [from_agent("first")]);

        // The run is under way: these wait, and its end starts the next.
        for text in ["second", "third"] {
            inbox.put(session, from_agent(text), None).await.unwrap();
        }
        assert_eq!(launcher.launched().len(), 1);
        launcher.end(session);
        inbox.run_ended(session).await;
        assert_eq!(
            launcher.launched()[1],
            (session, "second\n\nthird".to_owned())
        );
        // Taken: the next run end finds nothing.
        launcher.end(session);
        inbox.run_ended(session).await;
        assert_eq!(launcher.launched().len(), 2);
        fixture.cleanup().await;
    }

    #[tokio::test]
    #[ignore = "needs the database: set DATABASE_URL"]
    async fn a_run_reads_what_is_put_while_it_is_under_way() {
        let fixture = Fixture::new(1).await;
        let (inbox, launcher) = inbox(&fixture);
        let inbox = Arc::new(inbox);
        let session = fixture.sessions[0];
        let texts = |said: Vec<Said>| said.into_iter().map(|s| s.text).collect::<Vec<_>>();

        inbox.put(session, from_agent("first"), None).await.unwrap();
        let run = RunInbox::new(Arc::clone(&inbox), session);
        // What started the run is not read again.
        assert!(run.take().await.is_empty());
        inbox
            .put(session, from_agent("second"), None)
            .await
            .unwrap();
        assert_eq!(run.take().await, [from_agent("second")]);
        assert!(run.take().await.is_empty());
        inbox.put(session, from_agent("third"), None).await.unwrap();
        assert_eq!(texts(run.take().await), ["third"]);

        // The run fails before committing: both are still waiting, and the
        // next run takes them.
        launcher.end(session);
        inbox.run_ended(session).await;
        assert_eq!(
            launcher.launched()[1],
            (session, "second\n\nthird".to_owned())
        );

        // A run that commits delivers what it read; what arrived after it
        // last looked is left for the next.
        let run = RunInbox::new(Arc::clone(&inbox), session);
        inbox
            .put(session, from_agent("fourth"), None)
            .await
            .unwrap();
        assert_eq!(texts(run.take().await), ["fourth"]);
        inbox.put(session, from_agent("fifth"), None).await.unwrap();
        run.delivered().await;
        launcher.end(session);
        inbox.run_ended(session).await;
        assert_eq!(launcher.launched()[2], (session, "fifth".to_owned()));
        fixture.cleanup().await;
    }

    #[tokio::test]
    #[ignore = "needs the database: set DATABASE_URL"]
    async fn a_replayed_dedupe_id_is_a_no_op_within_its_scope() {
        let fixture = Fixture::new(1).await;
        let (inbox, launcher) = inbox(&fixture);
        let session = fixture.sessions[0];
        let id = |scope| Some(Dedupe { scope, id: "m1" });

        inbox
            .put(session, from_agent("hello"), id(AGENT))
            .await
            .unwrap();
        launcher.end(session);
        inbox
            .put(session, from_agent("hello"), id(AGENT))
            .await
            .unwrap();
        assert_eq!(launcher.launched().len(), 1);
        // Another kind of sender's `m1` is another message.
        inbox
            .put(session, from_agent("theirs"), id(PLUGIN))
            .await
            .unwrap();
        assert_eq!(launcher.launched().len(), 2);
        fixture.cleanup().await;
    }

    #[tokio::test]
    #[ignore = "needs the database: set DATABASE_URL"]
    async fn a_full_closed_or_missing_inbox_refuses() {
        let fixture = Fixture::new(2).await;
        let (inbox, launcher) = inbox(&fixture);
        let [busy, closed] = fixture.sessions[..] else {
            unreachable!()
        };
        let m9 = Some(Dedupe {
            scope: AGENT,
            id: "m9",
        });

        inbox
            .put(busy, from_agent("starts a run"), None)
            .await
            .unwrap();
        for n in 0..2 {
            let said = from_agent(&format!("waits {n}"));
            inbox.put(busy, said, None).await.unwrap();
        }
        assert_eq!(
            inbox.put(busy, from_agent("one too many"), m9).await,
            Err(PutError::Refused(Refused::Full))
        );
        // The refused message's dedupe id was not kept: once there is room,
        // the same id goes through.
        launcher.end(busy);
        inbox.run_ended(busy).await;
        inbox
            .put(busy, from_agent("one too many"), m9)
            .await
            .unwrap();

        let mut conn = fixture.pool.get().await.unwrap();
        diesel::sql_query("UPDATE session SET closed_at = 1 WHERE id = $1")
            .bind::<SqlUuid, _>(closed)
            .execute(&mut conn)
            .await
            .unwrap();
        drop(conn);
        assert_eq!(
            inbox.put(closed, from_agent("late"), None).await,
            Err(PutError::Refused(Refused::Closed))
        );
        assert_eq!(
            inbox.put(Uuid::now_v7(), from_agent("x"), None).await,
            Err(PutError::Refused(Refused::Missing))
        );
        fixture.cleanup().await;
    }
}
