//! The external API's event streams, and who is listening to them.
//!
//! An app reads its project's events from `GET …/projects/{id}/stream`, which
//! carries every session of the project, subagents included, or one
//! session's from `GET …/sessions/{sid}/stream`, which carries that session
//! and the subagents under it. Both are server-sent events in the shape
//! [`crate::external_events`] defines.
//!
//! The source is the UI's: each session's run broadcast in [`crate::run`].
//! That bus is per session, and an app's stream spans sessions that do not
//! exist yet when it connects, so each managed project with a stream open
//! gets one channel here. A forwarder per session copies the session's run
//! events into it, mapped and tagged. A forwarder is started when a run of
//! one of the project's sessions is launched, subscribed before the run's
//! first event is sent, so a stream misses nothing of a run that starts
//! while it is open; and when a stream opens, for the project's runs already
//! under way, which it then joins midway. The app's tool calls are published
//! into the same channel.
//!
//! Nothing is done for a run while no external stream is open anywhere, and
//! a project's channel exists only while one of its streams is open.
//!
//! The project streams are counted per project, which is how a tool call
//! knows whether the app is there to answer it. A stream is counted from the
//! moment it is opened until its response body is dropped. A client that
//! goes away is noticed on the next write, which the keep-alive makes at
//! most [`KEEP_ALIVE`] later, so the count can say an app is listening for
//! that long after it left.
//!
//! All of this is in-process, as the run broadcast is: a stream sees the
//! runs of the process it connected to.

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::response::sse;
use diesel::sql_types::{Nullable, Uuid as SqlUuid};
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use futures::Stream;
use serde_json::Value;
use tokio::sync::broadcast::{self, error::RecvError};
use tokio::time::Instant;
use uuid::Uuid;

use crate::db::DbPool;
use crate::error::{ApiResult, AppError};
use crate::external_events::{Body, EndReason, Event, Source, from_run};
use crate::run::{RunRegistry, StreamEvent};

/// How often an idle stream writes a comment, so a client that left is
/// noticed and a proxy does not time the connection out.
pub const KEEP_ALIVE: Duration = Duration::from_secs(15);
/// How far a stream may fall behind its project's channel before it is told
/// it missed events.
const CAPACITY: usize = 1024;
/// How often an idle forwarder checks whether its session's runs are over.
const FORWARD_IDLE: Duration = Duration::from_secs(5);
/// How deep a chain of subagents is followed up to the session the app
/// opened. Far deeper than spawning allows; a bound so a cycle cannot loop.
const MAX_DEPTH: i32 = 64;

/// One event in a project's channel. `root` is the session the app opened
/// that the event's session is, or is under; `None` for an event about the
/// whole project.
#[derive(Clone, Debug)]
struct Tagged {
    root: Option<Uuid>,
    event: Event,
}

/// Where a session sits: its project, the session that spawned it, and the
/// session the app opened at the top of its chain (itself, for one the app
/// opened).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lineage {
    pub project: Uuid,
    pub session: Uuid,
    pub parent: Option<Uuid>,
    pub root: Uuid,
}

impl Lineage {
    fn source(&self) -> Source {
        Source {
            session_id: self.session,
            parent_session_id: self.parent,
        }
    }
}

/// What one stream carries.
#[derive(Clone, Copy, Debug)]
pub enum Scope {
    /// Every session of the project. Counted as the app listening.
    Project,
    /// The session the app opened, and the subagents under it.
    Session(Uuid),
}

impl Scope {
    fn admits(&self, tagged: &Tagged) -> bool {
        match (self, tagged.root) {
            (Scope::Project, _) | (_, None) => true,
            (Scope::Session(session), Some(root)) => *session == root,
        }
    }
}

/// An app's call of one of its tools, to publish to its streams.
#[derive(Clone, Debug)]
pub struct ToolCall {
    pub call_id: String,
    pub name: String,
    pub input: Value,
}

struct Project {
    sender: broadcast::Sender<Tagged>,
    /// Streams of either scope open on the project.
    streams: usize,
    /// Project streams open on it.
    listeners: usize,
}

#[derive(Default)]
struct Inner {
    projects: HashMap<Uuid, Project>,
    /// Sessions with a forwarder running.
    forwarded: HashSet<Uuid>,
}

/// Every external stream open in this process, by managed project.
pub struct ExternalStreams {
    db: DbPool,
    runs: RunRegistry,
    inner: Mutex<Inner>,
    /// Streams open across every project, so a run launched while there are
    /// none costs nothing.
    open: AtomicUsize,
}

impl ExternalStreams {
    pub fn new(db: DbPool, runs: RunRegistry) -> Arc<Self> {
        Arc::new(ExternalStreams {
            db,
            runs,
            inner: Mutex::new(Inner::default()),
            open: AtomicUsize::new(0),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().expect("external streams poisoned")
    }

    /// Whether a project stream of `project` is open in this process: the
    /// app is there to answer a tool call.
    pub fn has_listener(&self, project: Uuid) -> bool {
        self.lock()
            .projects
            .get(&project)
            .is_some_and(|found| found.listeners > 0)
    }

    /// Opens a stream of `project`: its receiver, and the guard that counts
    /// it until dropped.
    fn watch(
        self: &Arc<Self>,
        project: Uuid,
        scope: Scope,
    ) -> (broadcast::Receiver<Tagged>, Watch) {
        let counted = matches!(scope, Scope::Project);
        let mut inner = self.lock();
        let found = inner.projects.entry(project).or_insert_with(|| Project {
            sender: broadcast::channel(CAPACITY).0,
            streams: 0,
            listeners: 0,
        });
        found.streams += 1;
        if counted {
            found.listeners += 1;
        }
        let receiver = found.sender.subscribe();
        self.open.fetch_add(1, Ordering::SeqCst);
        (
            receiver,
            Watch {
                streams: Arc::clone(self),
                project,
                counted,
            },
        )
    }

    /// Opens a stream of `scope` in `project`, which the caller has checked
    /// is the app's, and joins the project's runs already under way. The
    /// stream runs until the client leaves or `liveness` ends it.
    pub async fn open<L: Liveness>(
        self: Arc<Self>,
        project: Uuid,
        scope: Scope,
        liveness: L,
    ) -> impl Stream<Item = Result<sse::Event, Infallible>> + Send + use<L> {
        // Watched first, so a run launched from here on is forwarded, and
        // one already under way is found below.
        let (receiver, watch) = self.watch(project, scope);
        if let Err(error) = self.join_running(project).await {
            tracing::warn!(%error, %project, "an external stream did not join the runs under way");
        }
        use futures::StreamExt as _;
        events(receiver, watch, scope, liveness).map(|event| Ok(sse_event(event)))
    }

    /// Forwards the runs of `project`'s sessions that are under way here.
    async fn join_running(self: &Arc<Self>, project: Uuid) -> ApiResult<()> {
        let running = {
            let mut conn = self.db.get().await?;
            running_in(&mut conn, project).await?
        };
        for lineage in running {
            if crate::run::is_running(&self.runs, lineage.session) {
                let receiver = crate::run::subscribe(&self.runs, lineage.session);
                tokio::spawn(Arc::clone(self).forward(lineage, receiver));
            }
        }
        Ok(())
    }

    /// Called as a run of `session` is launched, with the sender it is about
    /// to publish on, before it publishes anything. Forwards the run to the
    /// session's project's streams, if the session is in a managed project
    /// with one open.
    pub fn run_opened(self: &Arc<Self>, session: Uuid, sender: &broadcast::Sender<StreamEvent>) {
        if AtomicUsize::load(&self.open, Ordering::SeqCst) == 0 {
            return;
        }
        // Subscribed now, before the run's first event; where the session
        // belongs is looked up after.
        let receiver = sender.subscribe();
        let streams = Arc::clone(self);
        tokio::spawn(async move {
            let lineage = async {
                let mut conn = streams.db.get().await?;
                lineage_of(&mut conn, session, None).await
            }
            .await;
            match lineage {
                Ok(Some(lineage)) => streams.forward(lineage, receiver).await,
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(%error, %session, "a run was not forwarded to external streams");
                }
            }
        });
    }

    /// Copies a session's run events into its project's channel while the
    /// project has a stream open and the session has runs under way. One per
    /// session: a second finds the first and leaves.
    async fn forward(
        self: Arc<Self>,
        lineage: Lineage,
        mut receiver: broadcast::Receiver<StreamEvent>,
    ) {
        let mut sender = {
            let mut inner = self.lock();
            let Some(project) = inner.projects.get(&lineage.project) else {
                return;
            };
            let sender = project.sender.clone();
            if !inner.forwarded.insert(lineage.session) {
                return;
            }
            sender
        };
        let source = lineage.source();
        let tag = |event| Tagged {
            root: Some(lineage.root),
            event,
        };
        loop {
            // Every stream of the project closed: carry on into the channel
            // a stream opened since, if one did, or stop.
            if sender.receiver_count() == 0 && !self.refresh(&lineage, &mut sender) {
                return;
            }
            match tokio::time::timeout(FORWARD_IDLE, receiver.recv()).await {
                Ok(Ok(event)) => {
                    let mapped =
                        from_run(source, event.run_id, event.seq, &event.kind, &event.payload);
                    if let Some(mapped) = mapped {
                        let _ = sender.send(tag(mapped));
                    }
                }
                Ok(Err(RecvError::Lagged(missed))) => {
                    let _ = sender.send(tag(Event::new(Body::Lagged {
                        session_id: Some(lineage.session),
                        missed,
                    })));
                }
                Ok(Err(RecvError::Closed)) => break,
                Err(_idle) => {
                    if crate::run::is_running(&self.runs, lineage.session) {
                        continue;
                    }
                    // Checked again under the lock a new run's forwarder
                    // takes: a run launched now is either seen running here,
                    // or finds this forwarder gone and starts its own.
                    let mut inner = self.lock();
                    if crate::run::is_running(&self.runs, lineage.session) || !receiver.is_empty() {
                        continue;
                    }
                    inner.forwarded.remove(&lineage.session);
                    return;
                }
            }
        }
        self.lock().forwarded.remove(&lineage.session);
    }

    /// Points `sender` at the project's current channel, or, with none,
    /// forgets this forwarder and answers `false`.
    fn refresh(&self, lineage: &Lineage, sender: &mut broadcast::Sender<Tagged>) -> bool {
        let mut inner = self.lock();
        match inner.projects.get(&lineage.project) {
            Some(project) => {
                *sender = project.sender.clone();
                true
            }
            None => {
                inner.forwarded.remove(&lineage.session);
                false
            }
        }
    }

    /// Publishes the agent's call of one of the app's tools in the session
    /// `lineage` places, for the app's streams: its project streams, and the
    /// session streams of the session it is, or is under. Answers whether
    /// any stream took it.
    ///
    /// This only tells the app. Waiting for its answer is the caller's.
    pub fn publish_tool_call(&self, lineage: &Lineage, call: ToolCall) -> bool {
        match self.sender_of(lineage.project) {
            Some(sender) => publish_call(&sender, lineage, call),
            None => false,
        }
    }

    fn sender_of(&self, project: Uuid) -> Option<broadcast::Sender<Tagged>> {
        self.lock()
            .projects
            .get(&project)
            .map(|found| found.sender.clone())
    }

    /// Ends every stream of `project`, which was just retired.
    pub fn retired(&self, project: Uuid) {
        if let Some(sender) = self.sender_of(project) {
            let _ = sender.send(Tagged {
                root: None,
                event: Event::new(Body::StreamEnd {
                    reason: EndReason::ProjectRetired,
                }),
            });
        }
    }
}

fn publish_call(sender: &broadcast::Sender<Tagged>, lineage: &Lineage, call: ToolCall) -> bool {
    sender
        .send(Tagged {
            root: Some(lineage.root),
            event: Event::tool_call(lineage.source(), call.call_id, call.name, call.input),
        })
        .is_ok()
}

/// Counts one open stream until it is dropped, with the response body it
/// lives in.
pub struct Watch {
    streams: Arc<ExternalStreams>,
    project: Uuid,
    counted: bool,
}

impl Drop for Watch {
    fn drop(&mut self) {
        let mut inner = self.streams.lock();
        if let Some(found) = inner.projects.get_mut(&self.project) {
            found.streams = found.streams.saturating_sub(1);
            if self.counted {
                found.listeners = found.listeners.saturating_sub(1);
            }
            if found.streams == 0 {
                inner.projects.remove(&self.project);
            }
        }
        self.streams.open.fetch_sub(1, Ordering::SeqCst);
    }
}

/// What keeps a stream open: the caller's token staying good, and the
/// project staying live. Asked again at [`Liveness::next_check`].
#[async_trait::async_trait]
pub trait Liveness: Send + 'static {
    /// When to check again.
    fn next_check(&self) -> Instant;
    /// Why the stream must end now, or `None` to carry on.
    async fn check(&mut self) -> Option<EndReason>;
}

/// The stream's events: those of `receiver` that `scope` admits, until the
/// client leaves, the project's channel says it was retired, or `liveness`
/// says the stream must end. An ending is told as a last `stream_end`.
fn events(
    mut receiver: broadcast::Receiver<Tagged>,
    watch: Watch,
    scope: Scope,
    mut liveness: impl Liveness,
) -> impl Stream<Item = Event> + Send {
    async_stream::stream! {
        // Held for as long as the response body is, and dropped with it.
        let _watch = watch;
        loop {
            let next = liveness.next_check();
            let event = tokio::select! {
                got = receiver.recv() => match got {
                    Ok(tagged) if scope.admits(&tagged) => tagged.event,
                    Ok(_) => continue,
                    Err(RecvError::Lagged(missed)) => {
                        Event::new(Body::Lagged { session_id: None, missed })
                    }
                    Err(RecvError::Closed) => break,
                },
                () = tokio::time::sleep_until(next) => match liveness.check().await {
                    None => continue,
                    Some(reason) => Event::new(Body::StreamEnd { reason }),
                },
            };
            let ends = matches!(event.body, Body::StreamEnd { .. });
            yield event;
            if ends {
                break;
            }
        }
    }
}

/// A project's stream as [`ExternalStreams::open`] makes it, without the
/// runs under way it would join or a token to keep alive, for tests of what
/// is published into it.
#[cfg(test)]
pub(crate) fn test_stream(
    streams: &Arc<ExternalStreams>,
    project: Uuid,
    scope: Scope,
) -> impl Stream<Item = Event> + Send + use<> {
    struct Forever;
    #[async_trait::async_trait]
    impl Liveness for Forever {
        fn next_check(&self) -> Instant {
            Instant::now() + Duration::from_secs(24 * 60 * 60)
        }
        async fn check(&mut self) -> Option<EndReason> {
            None
        }
    }
    let (receiver, watch) = streams.watch(project, scope);
    events(receiver, watch, scope, Forever)
}

fn sse_event(event: Event) -> sse::Event {
    let name = event.name();
    sse::Event::default()
        .event(name)
        .json_data(&event)
        .unwrap_or_else(|_| sse::Event::default().event(name))
}

// The derive expands each field as `field: field`, which clippy flags.
#[allow(clippy::redundant_field_names)]
mod rows {
    use diesel::sql_types::{Nullable, Uuid as SqlUuid};
    use uuid::Uuid;

    #[derive(diesel::QueryableByName)]
    pub struct Lineage {
        #[diesel(sql_type = SqlUuid)]
        pub session_id: Uuid,
        #[diesel(sql_type = SqlUuid)]
        pub project_id: Uuid,
        #[diesel(sql_type = Nullable<SqlUuid>)]
        pub parent_id: Option<Uuid>,
        #[diesel(sql_type = SqlUuid)]
        pub root_id: Uuid,
    }
}

/// Walks from each session `start` selects up to the session at the top of
/// its chain. `start` is a condition on `s` (the session) and `w` (its
/// workspace). Only sessions in the workspace of a live managed project are
/// taken: a session that names the project but sits in someone's own
/// workspace is not the app's.
fn lineage_query(start: &str) -> String {
    format!(
        "WITH RECURSIVE up AS ( \
           SELECT s.id AS session_id, w.project_id AS project_id, \
                  s.parent_session_id AS parent_id, s.id AS at, \
                  s.parent_session_id AS next, 0 AS depth \
           FROM session s JOIN workspace w ON w.id = s.workspace_id \
           JOIN project p ON p.id = w.project_id \
           WHERE ({start}) AND p.managed_by_client IS NOT NULL AND p.retired_at IS NULL \
           UNION ALL \
           SELECT up.session_id, up.project_id, up.parent_id, s.id, s.parent_session_id, \
                  up.depth + 1 \
           FROM up JOIN session s ON s.id = up.next WHERE up.depth < {MAX_DEPTH}) \
         SELECT session_id, project_id, parent_id, at AS root_id FROM up WHERE next IS NULL"
    )
}

fn lineage(row: rows::Lineage) -> Lineage {
    Lineage {
        project: row.project_id,
        session: row.session_id,
        parent: row.parent_id,
        root: row.root_id,
    }
}

/// Where `session` sits, if it is in a live managed project, and in
/// `project` when one is named.
pub async fn lineage_of(
    conn: &mut AsyncPgConnection,
    session: Uuid,
    project: Option<Uuid>,
) -> ApiResult<Option<Lineage>> {
    let rows: Vec<rows::Lineage> = diesel::sql_query(lineage_query(
        "s.id = $1 AND ($2::uuid IS NULL OR w.project_id = $2)",
    ))
    .bind::<SqlUuid, _>(session)
    .bind::<Nullable<SqlUuid>, _>(project)
    .load(conn)
    .await
    .map_err(|err| AppError::db(err, "external_stream.lineage"))?;
    Ok(rows.into_iter().next().map(lineage))
}

/// The sessions of `project` with a run not yet complete.
async fn running_in(conn: &mut AsyncPgConnection, project: Uuid) -> ApiResult<Vec<Lineage>> {
    let rows: Vec<rows::Lineage> = diesel::sql_query(lineage_query(
        "w.project_id = $1 AND EXISTS (SELECT 1 FROM thread t JOIN run r ON r.thread_id = t.id \
         WHERE t.session_id = s.id AND r.completed_at IS NULL)",
    ))
    .bind::<SqlUuid, _>(project)
    .load(conn)
    .await
    .map_err(|err| AppError::db(err, "external_stream.running"))?;
    Ok(rows.into_iter().map(lineage).collect())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use diesel_async::pooled_connection::AsyncDieselConnectionManager;
    use futures::StreamExt as _;
    use serde_json::json;

    use super::*;
    use crate::external_events::Outcome;

    /// A pool that never connects, for what needs no database.
    fn no_db() -> DbPool {
        DbPool::builder().build_unchecked(AsyncDieselConnectionManager::new(
            "postgres://nobody@127.0.0.1:9/none",
        ))
    }

    fn hub() -> Arc<ExternalStreams> {
        ExternalStreams::new(no_db(), Default::default())
    }

    /// Never asks to end, unless told to; checks at `at`.
    struct Fake {
        at: Instant,
        end: Option<EndReason>,
        checked: Arc<AtomicBool>,
    }

    fn never() -> Fake {
        Fake {
            at: Instant::now() + Duration::from_secs(3600),
            end: None,
            checked: Arc::default(),
        }
    }

    #[async_trait::async_trait]
    impl Liveness for Fake {
        fn next_check(&self) -> Instant {
            self.at
        }

        async fn check(&mut self) -> Option<EndReason> {
            self.checked.store(true, Ordering::SeqCst);
            self.at = Instant::now() + Duration::from_secs(3600);
            self.end
        }
    }

    fn stream_of(
        hub: &Arc<ExternalStreams>,
        project: Uuid,
        scope: Scope,
        liveness: Fake,
    ) -> std::pin::Pin<Box<dyn Stream<Item = Event> + Send>> {
        let (receiver, watch) = hub.watch(project, scope);
        Box::pin(events(receiver, watch, scope, liveness))
    }

    async fn next(stream: &mut (impl Stream<Item = Event> + Unpin)) -> Option<Event> {
        tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("the stream said nothing")
    }

    /// Nothing more arrives soon.
    async fn quiet(stream: &mut (impl Stream<Item = Event> + Unpin)) {
        let got = tokio::time::timeout(Duration::from_millis(200), stream.next()).await;
        assert!(got.is_err(), "{got:?}");
    }

    fn top(project: Uuid, session: Uuid) -> Lineage {
        Lineage {
            project,
            session,
            parent: None,
            root: session,
        }
    }

    fn run_event(kind: &str, payload: Value) -> StreamEvent {
        StreamEvent {
            run_id: Uuid::now_v7(),
            seq: 7,
            kind: kind.to_owned(),
            payload,
        }
    }

    #[tokio::test]
    async fn listeners_are_counted_per_project_and_go_with_their_stream() {
        let hub = hub();
        let (project, other) = (Uuid::now_v7(), Uuid::now_v7());
        assert!(!hub.has_listener(project));

        let first = stream_of(&hub, project, Scope::Project, never());
        let second = stream_of(&hub, project, Scope::Project, never());
        assert!(hub.has_listener(project));
        assert!(!hub.has_listener(other));

        // A session stream is not the app listening for its tool calls.
        let session = stream_of(&hub, other, Scope::Session(Uuid::now_v7()), never());
        assert!(!hub.has_listener(other));

        drop(first);
        assert!(hub.has_listener(project));
        drop(second);
        assert!(!hub.has_listener(project));
        assert!(!hub.lock().projects.contains_key(&project));
        drop(session);
        assert!(hub.lock().projects.is_empty());
        assert_eq!(AtomicUsize::load(&hub.open, Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_run_is_not_watched_while_no_stream_is_open() {
        let hub = hub();
        let (sender, _) = broadcast::channel::<StreamEvent>(8);
        hub.run_opened(Uuid::now_v7(), &sender);
        assert_eq!(sender.receiver_count(), 0);
    }

    /// A child's events reach the project stream and its parent's session
    /// stream tagged with the child's own id, mapped to the app's shape, and
    /// another session's stream sees none of them.
    #[tokio::test]
    async fn runs_are_forwarded_mapped_and_tagged_to_the_streams_that_cover_them() {
        let hub = hub();
        let project = Uuid::now_v7();
        let (parent, child, stranger) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let mut everything = stream_of(&hub, project, Scope::Project, never());
        let mut parents = stream_of(&hub, project, Scope::Session(parent), never());
        let mut strangers = stream_of(&hub, project, Scope::Session(stranger), never());

        let (runs, _) = broadcast::channel::<StreamEvent>(64);
        let lineage = Lineage {
            project,
            session: child,
            parent: Some(parent),
            root: parent,
        };
        tokio::spawn(Arc::clone(&hub).forward(lineage, runs.subscribe()));
        // A second forwarder of the same session leaves at once.
        tokio::spawn(Arc::clone(&hub).forward(lineage, runs.subscribe()));
        tokio::time::sleep(Duration::from_millis(50)).await;

        runs.send(run_event(
            "environments",
            json!({ "role": "user", "content": [{ "type": "text", "text": "host-1 down" }] }),
        ))
        .unwrap();
        runs.send(run_event(
            "block_delta",
            json!({ "type": "block_delta", "index": 0, "delta": { "type": "text", "text": "Hi" } }),
        ))
        .unwrap();
        runs.send(run_event(crate::run::KIND_RUN_END, Value::Null))
            .unwrap();

        let source = Source {
            session_id: child,
            parent_session_id: Some(parent),
        };
        // Both streams name an event alike, by an id of its own.
        let mut ids = HashSet::new();
        for stream in [&mut everything, &mut parents] {
            let delta = next(stream).await.unwrap();
            let id = delta.event_id.unwrap();
            ids.insert(id);
            assert_eq!(
                serde_json::to_value(&delta).unwrap(),
                json!({
                    "v": 1, "type": "text_delta", "text": "Hi", "event_id": id,
                    "session_id": child, "parent_session_id": parent,
                })
            );
            let end = next(stream).await.unwrap();
            ids.insert(end.event_id.unwrap());
            assert_eq!(
                end.body,
                Body::RunEnd {
                    source,
                    outcome: Outcome::Finished
                }
            );
            quiet(stream).await;
        }
        assert_eq!(ids.len(), 2);
        quiet(&mut strangers).await;
    }

    #[tokio::test]
    async fn a_tool_call_reaches_the_project_and_its_session_s_streams() {
        let hub = hub();
        let project = Uuid::now_v7();
        let (parent, child, stranger) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let mut everything = stream_of(&hub, project, Scope::Project, never());
        let mut parents = stream_of(&hub, project, Scope::Session(parent), never());
        let mut strangers = stream_of(&hub, project, Scope::Session(stranger), never());

        let lineage = Lineage {
            project,
            session: child,
            parent: Some(parent),
            root: parent,
        };
        let call = ToolCall {
            call_id: "c1".into(),
            name: "lookup".into(),
            input: json!({ "q": 1 }),
        };
        assert!(publish_call(
            &hub.sender_of(project).unwrap(),
            &lineage,
            call
        ));
        for stream in [&mut everything, &mut parents] {
            assert_eq!(
                next(stream).await.unwrap().body,
                Body::ToolCall {
                    source: Source {
                        session_id: child,
                        parent_session_id: Some(parent),
                    },
                    call_id: "c1".into(),
                    name: "lookup".into(),
                    input: json!({ "q": 1 }),
                }
            );
        }
        quiet(&mut strangers).await;

        // No stream of the project open: nobody took it.
        drop((everything, parents, strangers));
        assert!(hub.sender_of(project).is_none());
        let call = ToolCall {
            call_id: "c2".into(),
            name: "lookup".into(),
            input: Value::Null,
        };
        assert!(!hub.publish_tool_call(&lineage, call));
    }

    #[tokio::test]
    async fn every_stream_of_a_retired_project_ends_and_stops_counting() {
        let hub = hub();
        let (project, other) = (Uuid::now_v7(), Uuid::now_v7());
        let mut everything = stream_of(&hub, project, Scope::Project, never());
        let mut session = stream_of(&hub, project, Scope::Session(Uuid::now_v7()), never());
        let mut elsewhere = stream_of(&hub, other, Scope::Project, never());

        hub.retired(project);
        for stream in [&mut everything, &mut session] {
            assert_eq!(
                serde_json::to_value(next(stream).await.unwrap()).unwrap(),
                json!({ "v": 1, "type": "stream_end", "reason": "project_retired" })
            );
            assert!(next(stream).await.is_none());
        }
        // Ended streams count for nothing even before they are dropped.
        assert!(!hub.has_listener(project));
        assert!(hub.has_listener(other));
        quiet(&mut elsewhere).await;
    }

    #[tokio::test]
    async fn a_stream_ends_when_its_liveness_says_so() {
        let hub = hub();
        let project = Uuid::now_v7();
        let checked = Arc::new(AtomicBool::new(false));
        let mut stream = stream_of(
            &hub,
            project,
            Scope::Project,
            Fake {
                at: Instant::now() + Duration::from_millis(50),
                end: Some(EndReason::TokenInactive),
                checked: Arc::clone(&checked),
            },
        );
        assert_eq!(
            next(&mut stream).await.unwrap().body,
            Body::StreamEnd {
                reason: EndReason::TokenInactive
            }
        );
        assert!(AtomicBool::load(&checked, Ordering::SeqCst));
        assert!(next(&mut stream).await.is_none());
        assert!(!hub.has_listener(project));
    }

    #[tokio::test]
    async fn a_stream_that_falls_behind_is_told_how_much_it_missed() {
        let hub = hub();
        let project = Uuid::now_v7();
        let mut stream = stream_of(&hub, project, Scope::Project, never());
        let sender = hub.sender_of(project).unwrap();
        let lineage = top(project, Uuid::now_v7());
        for n in 0..CAPACITY + 10 {
            publish_call(
                &sender,
                &lineage,
                ToolCall {
                    call_id: n.to_string(),
                    name: "t".into(),
                    input: Value::Null,
                },
            );
        }
        assert_eq!(
            next(&mut stream).await.unwrap().body,
            Body::Lagged {
                session_id: None,
                missed: 10
            }
        );
        match next(&mut stream).await.unwrap().body {
            Body::ToolCall { call_id, .. } => assert_eq!(call_id, "10"),
            other => panic!("{other:?}"),
        }
    }

    mod db {
        use super::*;
        use crate::external_sessions;
        use crate::inbox::Inbox;
        use crate::managed;
        use crate::managed::tests::{forget, pool, user};
        use crate::plugins::daemon::sessions::{Ceilings, Sessions};
        use crate::plugins::daemon::storage::{Limits, Stores};

        fn sessions(pool: &DbPool) -> Sessions {
            Sessions::new(
                pool.clone(),
                Stores::new(pool.clone(), Limits::default()),
                Arc::new(Inbox::new(pool.clone())),
                Ceilings::default(),
            )
        }

        async fn spawn_child(conn: &mut AsyncPgConnection, parent: Uuid) -> Uuid {
            crate::children::spawn(
                conn,
                parent,
                crate::children::Spawn {
                    run: None,
                    agent_type: "helper",
                    name: None,
                    model_alias: None,
                    thinking_effort: None,
                    plugins: None,
                    limit: None,
                },
            )
            .await
            .map_err(|error| format!("{error:?}"))
            .unwrap()
            .id
        }

        async fn cleanup(conn: &mut AsyncPgConnection, users: &[Uuid]) {
            diesel::sql_query(
                "DELETE FROM session WHERE project_id IN \
                 (SELECT id FROM project WHERE owner_id = ANY($1))",
            )
            .bind::<diesel::sql_types::Array<SqlUuid>, _>(users.to_vec())
            .execute(conn)
            .await
            .unwrap();
            forget(conn, users).await;
        }

        /// Where a session sits, only within its managed workspace; which
        /// sessions an app's session stream may name; and which of the
        /// project's runs a new stream joins.
        #[tokio::test]
        #[ignore = "needs the database: set DATABASE_URL"]
        async fn sessions_are_placed_under_their_root_and_only_the_app_s_own_answer() {
            let pool = pool().await;
            let mut conn = pool.get().await.unwrap();
            let sessions = sessions(&pool);
            let client = format!("app-{}", Uuid::now_v7());
            let owner = user(&mut conn).await;
            let project = managed::get_or_create(&mut conn, owner, &client)
                .await
                .unwrap();
            let binding = external_sessions::binding(&mut conn, owner, &client, project.id)
                .await
                .unwrap();
            let opened: Uuid = external_sessions::open(&sessions, &binding, "k")
                .await
                .unwrap()
                .id
                .parse()
                .unwrap();
            let child = spawn_child(&mut conn, opened).await;
            let grandchild = spawn_child(&mut conn, child).await;

            assert_eq!(
                lineage_of(&mut conn, opened, None).await.unwrap(),
                Some(top(project.id, opened))
            );
            assert_eq!(
                lineage_of(&mut conn, grandchild, Some(project.id))
                    .await
                    .unwrap(),
                Some(Lineage {
                    project: project.id,
                    session: grandchild,
                    parent: Some(child),
                    root: opened,
                })
            );
            assert_eq!(
                lineage_of(&mut conn, child, Some(Uuid::now_v7()))
                    .await
                    .unwrap(),
                None
            );

            // A session that names the project but sits in the user's own
            // workspace is not the app's.
            let personal = crate::access::personal_workspace(&mut conn, owner)
                .await
                .unwrap();
            let planted = Uuid::now_v7();
            diesel::insert_into(crate::schema::session::table)
                .values(crate::models::session::NewSession {
                    id: planted,
                    workspace_id: personal.id,
                    title: None,
                    created_at: crate::models::now_epoch(),
                    project_id: Some(project.id),
                })
                .execute(&mut conn)
                .await
                .unwrap();
            assert_eq!(lineage_of(&mut conn, planted, None).await.unwrap(), None);

            // The app's stream names only a session it opened.
            external_sessions::opened(&mut conn, &binding, opened)
                .await
                .unwrap();
            for session in [child, grandchild, planted, Uuid::now_v7()] {
                let error = external_sessions::opened(&mut conn, &binding, session)
                    .await
                    .unwrap_err();
                assert!(matches!(error, AppError::NotFound), "{error:?}");
            }
            // Another user's binding for the same app reaches none of them.
            let other = user(&mut conn).await;
            let others = managed::get_or_create(&mut conn, other, &client)
                .await
                .unwrap();
            let other_binding = external_sessions::binding(&mut conn, other, &client, others.id)
                .await
                .unwrap();
            let error = external_sessions::opened(&mut conn, &other_binding, opened)
                .await
                .unwrap_err();
            assert!(matches!(error, AppError::NotFound), "{error:?}");

            // Only a session with a run under way is joined.
            assert!(running_in(&mut conn, project.id).await.unwrap().is_empty());
            diesel::sql_query(
                "INSERT INTO run (id, thread_id, created_at) \
                 SELECT $1, id, 0 FROM thread WHERE session_id = $2 LIMIT 1",
            )
            .bind::<SqlUuid, _>(Uuid::now_v7())
            .bind::<SqlUuid, _>(grandchild)
            .execute(&mut conn)
            .await
            .unwrap();
            let running = running_in(&mut conn, project.id).await.unwrap();
            assert_eq!(running.len(), 1);
            assert_eq!(running[0].session, grandchild);
            assert_eq!(running[0].root, opened);

            // A retired project's sessions are nowhere.
            diesel::sql_query("UPDATE project SET retired_at = now() WHERE id = $1")
                .bind::<SqlUuid, _>(project.id)
                .execute(&mut conn)
                .await
                .unwrap();
            assert_eq!(lineage_of(&mut conn, opened, None).await.unwrap(), None);
            cleanup(&mut conn, &[owner, other]).await;
        }
    }
}
