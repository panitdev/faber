//! The integration plugin: an app's tools, called over the app's stream.
//!
//! Every managed project has one binding of type `integration:<client_id>`,
//! whose config is the app's toolset ([`crate::integration`]). One plugin
//! serves them all, registered as the `integration` family, so a binding
//! resolves whatever version its toolset is at and whichever app it is.
//! Its tools are its config's, and the model sees them as
//! `integration__<name>`.
//!
//! The plugin does no work of its own. A call is published to the project's
//! streams as a `tool_call` event under a fresh `call_id`, and waits for the
//! app to post the result to
//! `POST …/sessions/{sid}/tool-results/{call_id}`. The dispatcher has
//! checked the input against the tool's schema by then.
//!
//! - **Not connected.** While no project stream is open, a call fails at
//!   once with text saying the app is not connected, rather than waiting
//!   out its timeout. This is decided per call, not when the run starts, so
//!   an app that reconnects mid-run serves the run's next call.
//! - **Timeout.** A call waits as long as its tool's `timeout` says (60
//!   seconds by default, ten minutes at most, unless the operator sets
//!   others), then ends as a
//!   `handler-failure` saying the app did not answer.
//! - **Late results.** A call the run stopped waiting for (an interrupt)
//!   still waits here, and when the app answers, the dispatcher posts the
//!   result to the session as its late-result notice. A call that timed out
//!   has already ended here, so a result posted after that is posted to the
//!   session as the same notice from here. Either way the app's post
//!   succeeds. A second post for one call answers 409.
//! - **Unknown calls.** A `call_id` this process never issued, or ended
//!   longer ago than [`ENDED_KEEP`], answers 404. Pending calls live in
//!   memory, as runs do, so the calls in flight when Faber restarts fail
//!   with their runs, and their ids are unknown afterwards.
//!
//! What the app posts is the app's data, put in front of the model as the
//! tool's result. It is size-capped at [`RESULT_MAX_BYTES`] and is otherwise
//! what any tool's result is.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use plugin::manifest::{ConfigSpec, ToolDefinition, tool_name};
use plugin::run::{LATE_DELIVERY, late_result};
use plugin::{
    ConfigError, Content, Failure, Json, Manifest, Message, Phase, Plugin, SessionCtx, ToolCall,
    ToolResult, text_len,
};
use serde_json::json;
use tokio::sync::oneshot;
use tokio::time::Instant;
use uuid::Uuid;

use crate::db::DbPool;
use crate::error::ApiResult;
use crate::external_stream::{self, ExternalStreams, Lineage};
use crate::integration::{IntegrationTool, ToolTimeouts};

/// The family's id: the type of every integration binding is `<ID>:<client
/// id>`, and its tools are sent as `<ID>__<name>`.
pub const ID: &str = "integration";

/// Bytes of text one result may carry.
pub const RESULT_MAX_BYTES: usize = 64 * 1024;

/// How long a call that ended is remembered, so a late result is told to
/// the session and a repeated one answers 409 rather than 404.
pub const ENDED_KEEP: Duration = Duration::from_secs(60 * 60);

/// Ended calls remembered at most, the oldest forgotten first.
const ENDED_MAX: usize = 16 * 1024;

/// Where a session sits, which is how a call finds its project and the
/// session the app opened at the top of its chain.
#[async_trait]
pub trait Locate: Send + Sync + 'static {
    async fn lineage(&self, session: Uuid) -> ApiResult<Option<Lineage>>;
}

/// [`Locate`] from the database.
pub struct InDb(pub DbPool);

#[async_trait]
impl Locate for InDb {
    async fn lineage(&self, session: Uuid) -> ApiResult<Option<Lineage>> {
        let mut conn = self.0.get().await?;
        external_stream::lineage_of(&mut conn, session, None).await
    }
}

/// The result an app posts.
#[derive(Clone, Debug, PartialEq)]
pub struct Posted {
    pub content: Vec<Content>,
    pub is_error: bool,
}

impl Posted {
    fn into_result(self) -> ToolResult {
        ToolResult {
            content: self.content,
            // The app is the tool's handler: an error it reports is the
            // handler's, as a plugin's own would be.
            error: self.is_error.then_some(Failure::HandlerFailure),
        }
    }
}

/// How a posted result was taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Taken {
    /// The call was still waiting, and this is its result.
    OnTime,
    /// The call had ended; the result was posted to the session as a notice.
    Late,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AnswerError {
    #[error("no call with this id is waiting in this session")]
    Unknown,
    #[error("this call was already answered")]
    Answered,
    #[error("the result is over {RESULT_MAX_BYTES} bytes")]
    TooLarge,
}

enum State {
    Waiting(oneshot::Sender<ToolResult>),
    /// Ended before the app answered: what a late answer is posted through.
    Ended {
        ctx: SessionCtx,
        sent: String,
        at: Instant,
    },
    Answered {
        at: Instant,
    },
}

struct Pending {
    session: Uuid,
    root: Uuid,
    state: State,
}

impl Pending {
    fn finished_at(&self) -> Option<Instant> {
        match &self.state {
            State::Waiting(_) => None,
            State::Ended { at, .. } | State::Answered { at } => Some(*at),
        }
    }
}

/// The calls waiting for an app, and those that ended recently, by project
/// and `call_id`.
#[derive(Default)]
struct Calls {
    inner: Mutex<HashMap<(Uuid, String), Pending>>,
}

impl Calls {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<(Uuid, String), Pending>> {
        self.inner.lock().expect("remote tool calls poisoned")
    }

    /// Starts waiting for `call_id`, before the app can have heard of it.
    fn wait(
        &self,
        project: Uuid,
        call_id: &str,
        lineage: &Lineage,
    ) -> oneshot::Receiver<ToolResult> {
        let (tx, rx) = oneshot::channel();
        let mut calls = self.lock();
        forget_old(&mut calls);
        calls.insert(
            (project, call_id.to_owned()),
            Pending {
                session: lineage.session,
                root: lineage.root,
                state: State::Waiting(tx),
            },
        );
        rx
    }

    /// Ends a call the app did not answer in time. `false` when the app's
    /// answer won the race, which is then in the call's receiver.
    fn end(&self, project: Uuid, call_id: &str, ctx: &SessionCtx, sent: &str) -> bool {
        let mut calls = self.lock();
        let Some(pending) = calls.get_mut(&(project, call_id.to_owned())) else {
            return true;
        };
        match pending.state {
            State::Waiting(_) => {
                pending.state = State::Ended {
                    ctx: ctx.clone(),
                    sent: sent.to_owned(),
                    at: Instant::now(),
                };
                true
            }
            State::Ended { .. } => true,
            State::Answered { .. } => false,
        }
    }

    /// Takes the app's result for `call_id`, posted to `session`: the
    /// session the call was made in, or the session the app opened at the
    /// top of its chain. The app reads both from the `tool_call` event, as
    /// `session_id` and the stream it came on, so either names the call.
    fn answer(
        &self,
        project: Uuid,
        session: Uuid,
        call_id: &str,
        result: ToolResult,
    ) -> Result<Taken, AnswerError> {
        let mut calls = self.lock();
        forget_old(&mut calls);
        let Some(pending) = calls.get_mut(&(project, call_id.to_owned())) else {
            return Err(AnswerError::Unknown);
        };
        if session != pending.session && session != pending.root {
            return Err(AnswerError::Unknown);
        }
        let answered = State::Answered { at: Instant::now() };
        match std::mem::replace(&mut pending.state, answered) {
            State::Waiting(tx) => {
                // A receiver gone is a call whose runtime went away; there
                // is no one left to tell.
                let _ = tx.send(result);
                Ok(Taken::OnTime)
            }
            State::Ended { ctx, sent, .. } => {
                drop(calls);
                if let Err(error) = ctx.post(late_result(&sent, &result), LATE_DELIVERY) {
                    tracing::warn!(tool = %sent, %error, "a late remote tool result could not be posted");
                }
                Ok(Taken::Late)
            }
            earlier @ State::Answered { .. } => {
                pending.state = earlier;
                Err(AnswerError::Answered)
            }
        }
    }
}

/// Drops ended calls older than [`ENDED_KEEP`], then the oldest beyond
/// [`ENDED_MAX`]. A call still waiting is never dropped.
fn forget_old(calls: &mut HashMap<(Uuid, String), Pending>) {
    let now = Instant::now();
    calls.retain(|_, pending| {
        pending
            .finished_at()
            .is_none_or(|at| now.duration_since(at) < ENDED_KEEP)
    });
    let mut finished: Vec<(Instant, (Uuid, String))> = calls
        .iter()
        .filter_map(|(key, pending)| Some((pending.finished_at()?, key.clone())))
        .collect();
    if finished.len() > ENDED_MAX {
        finished.sort_by_key(|(at, _)| *at);
        let over = finished.len() - ENDED_MAX;
        for (_, key) in finished.into_iter().take(over) {
            calls.remove(&key);
        }
    }
}

/// The integration family: see the module docs.
pub struct Integration {
    manifest: Manifest,
    streams: Arc<ExternalStreams>,
    locate: Arc<dyn Locate>,
    timeouts: ToolTimeouts,
    calls: Calls,
}

impl Integration {
    pub fn new(
        streams: Arc<ExternalStreams>,
        locate: Arc<dyn Locate>,
        timeouts: ToolTimeouts,
    ) -> Self {
        Integration {
            manifest: Manifest {
                id: ID.to_owned(),
                name: "App".to_owned(),
                version: "1.0.0".to_owned(),
                description: "The tools of the app that manages this project.".to_owned(),
                capabilities: Default::default(),
                tools: Vec::new(),
                config: ConfigSpec {
                    version: 1,
                    schema: json!({ "type": "array" }),
                    default: json!([]),
                },
            },
            streams,
            locate,
            timeouts,
            calls: Calls::default(),
        }
    }

    /// Takes the result `posted` to `session` of `project` for `call_id`.
    /// The caller has checked that `project` is the app's.
    pub fn answer(
        &self,
        project: Uuid,
        session: Uuid,
        call_id: &str,
        posted: Posted,
    ) -> Result<Taken, AnswerError> {
        if text_len(&posted.content) > RESULT_MAX_BYTES {
            return Err(AnswerError::TooLarge);
        }
        self.calls
            .answer(project, session, call_id, posted.into_result())
    }
}

fn toolset(config: &Json) -> Vec<IntegrationTool> {
    serde_json::from_value(config.clone()).unwrap_or_default()
}

fn not_connected(sent: &str) -> ToolResult {
    ToolResult::failed(
        Failure::UpstreamFailure,
        format!(
            "`{sent}` cannot be used right now: the app that provides it is not connected. \
             Your call did not cause this, and calling again will not help until the app is \
             back. Tell the user the app is not connected."
        ),
    )
}

fn unreachable(sent: &str) -> ToolResult {
    ToolResult::failed(
        Failure::UpstreamFailure,
        format!(
            "`{sent}` could not reach the app that provides it just now, and the call was not \
             made. Your call did not cause this; you may try again shortly."
        ),
    )
}

fn timed_out(sent: &str, seconds: u64) -> ToolResult {
    ToolResult::failed(
        Failure::HandlerFailure,
        format!(
            "`{sent}` got no result: the app that provides it did not answer within {seconds} \
             seconds. The call may or may not have taken effect, and its result is told to you \
             if the app answers later. Your call did not cause this; tell the user if the app \
             keeps not answering."
        ),
    )
}

#[async_trait]
impl Plugin for Integration {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn tools(&self, config: &Json) -> Vec<ToolDefinition> {
        toolset(config)
            .iter()
            .map(IntegrationTool::definition)
            .collect()
    }

    /// Nothing to start, and no head text. Whether the app is connected is
    /// asked at each call, not here: a binding degraded at run start would
    /// stay so for the whole run, even once the app is back.
    async fn open(
        &self,
        _ctx: &SessionCtx,
        _phase: Phase,
        _config: &Json,
    ) -> Result<Vec<Content>, String> {
        Ok(Vec::new())
    }

    async fn handle_tool(&self, ctx: &SessionCtx, config: &Json, call: ToolCall) -> ToolResult {
        let sent = tool_name(ID, &call.name);
        let seconds = toolset(config)
            .iter()
            .find(|tool| tool.name == call.name)
            .map_or(self.timeouts.default, |tool| {
                tool.timeout_secs(self.timeouts)
            });

        let Ok(session) = ctx.session_id().parse::<Uuid>() else {
            return not_connected(&sent);
        };
        let lineage = match self.locate.lineage(session).await {
            Ok(Some(lineage)) => lineage,
            // Not a session of a live managed project: no app to ask.
            Ok(None) => return not_connected(&sent),
            Err(error) => {
                tracing::warn!(%session, %error, "a remote tool call's session was not found");
                return unreachable(&sent);
            }
        };
        let project = lineage.project;
        if !self.streams.has_listener(project) {
            return not_connected(&sent);
        }

        // Not the model's tool-use id, which stays inside Faber, and unique
        // across the project, which the dispatcher's own numbering is not.
        let call_id = Uuid::now_v7().to_string();
        let mut rx = self.calls.wait(project, &call_id, &lineage);
        // The listener was there a moment ago. If it left since, the call
        // waits out its timeout like one the app took and did not answer.
        self.streams.publish_tool_call(
            &lineage,
            external_stream::ToolCall {
                call_id: call_id.clone(),
                name: call.name,
                input: call.input,
            },
        );

        match tokio::time::timeout(Duration::from_secs(seconds), &mut rx).await {
            Ok(Ok(result)) => result,
            _ => {
                if self.calls.end(project, &call_id, ctx, &sent) {
                    timed_out(&sent, seconds)
                } else {
                    rx.try_recv().unwrap_or_else(|_| timed_out(&sent, seconds))
                }
            }
        }
    }

    /// The toolset as stored: every check on it ran when it was put, so
    /// this only reads it back.
    fn validate(&self, config: Json) -> Result<Json, Vec<ConfigError>> {
        let tools: Vec<IntegrationTool> = serde_json::from_value(config)
            .map_err(|error| vec![ConfigError::whole(error.to_string())])?;
        serde_json::to_value(tools).map_err(|error| vec![ConfigError::whole(error.to_string())])
    }

    fn migrate(&self, config: Json, _from: u32) -> Result<Json, Vec<ConfigError>> {
        Ok(config)
    }

    /// Tells the agent which of the app's tools came, went or changed since
    /// its last run.
    fn on_changed(&self, old: &Json, new: &Json) -> Vec<Message> {
        changed_message(&toolset(old), &toolset(new))
            .into_iter()
            .collect()
    }

    /// Only a retired project loses its binding, and its sessions with it.
    fn on_removed(&self, _config: &Json) -> Vec<Message> {
        Vec::new()
    }
}

fn changed_message(old: &[IntegrationTool], new: &[IntegrationTool]) -> Option<Message> {
    let old: BTreeMap<&str, &IntegrationTool> = old.iter().map(|t| (t.name.as_str(), t)).collect();
    let new: BTreeMap<&str, &IntegrationTool> = new.iter().map(|t| (t.name.as_str(), t)).collect();
    let names = |found: Vec<&str>| {
        found
            .iter()
            .map(|name| format!("`{}`", tool_name(ID, name)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let added: Vec<&str> = new
        .keys()
        .filter(|n| !old.contains_key(*n))
        .copied()
        .collect();
    let removed: Vec<&str> = old
        .keys()
        .filter(|n| !new.contains_key(*n))
        .copied()
        .collect();
    let changed: Vec<&str> = new
        .iter()
        .filter(|(name, tool)| old.get(*name).is_some_and(|before| before != *tool))
        .map(|(name, _)| *name)
        .collect();
    let mut parts = Vec::new();
    if !added.is_empty() {
        parts.push(format!("new: {}", names(added)));
    }
    if !removed.is_empty() {
        parts.push(format!("gone: {}", names(removed)));
    }
    if !changed.is_empty() {
        parts.push(format!("changed: {}", names(changed)));
    }
    if parts.is_empty() {
        return None;
    }
    Some(Message::user(format!(
        "<integration>The app's tools changed since your last run ({}). Use them as they are listed now.</integration>",
        parts.join("; ")
    )))
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;

    use diesel_async::pooled_connection::AsyncDieselConnectionManager;
    use futures::{Stream, StreamExt as _};
    use plugin::{Moment, Notices, Registry};
    use serde_json::Value;

    use super::*;
    use crate::external_events::{Body, Event, Source};
    use crate::external_stream::{Scope, test_stream};

    /// Sessions placed by hand.
    #[derive(Default)]
    struct Placed(Mutex<HashMap<Uuid, Lineage>>);

    #[async_trait]
    impl Locate for Placed {
        async fn lineage(&self, session: Uuid) -> ApiResult<Option<Lineage>> {
            Ok(self.0.lock().unwrap().get(&session).copied())
        }
    }

    struct World {
        streams: Arc<ExternalStreams>,
        integration: Arc<Integration>,
        registry: Registry,
        project: Uuid,
        /// The session the app opened, and an agent it spawned.
        opened: Uuid,
        child: Uuid,
    }

    fn world() -> World {
        let db = DbPool::builder().build_unchecked(AsyncDieselConnectionManager::new(
            "postgres://nobody@127.0.0.1:9/none",
        ));
        let streams = ExternalStreams::new(db, Default::default());
        let placed = Placed::default();
        let (project, opened, child) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        placed.0.lock().unwrap().extend([
            (
                opened,
                Lineage {
                    project,
                    session: opened,
                    parent: None,
                    root: opened,
                },
            ),
            (
                child,
                Lineage {
                    project,
                    session: child,
                    parent: Some(opened),
                    root: opened,
                },
            ),
        ]);
        let integration = Arc::new(Integration::new(
            Arc::clone(&streams),
            Arc::new(placed),
            ToolTimeouts::default(),
        ));
        let mut registry = Registry::new();
        registry
            .register_family(Arc::clone(&integration) as Arc<dyn Plugin>)
            .unwrap();
        World {
            streams,
            integration,
            registry,
            project,
            opened,
            child,
        }
    }

    fn toolset() -> Value {
        json!([
            {
                "name": "lookup",
                "description": "Looks something up.",
                "input_schema": {
                    "type": "object",
                    "properties": { "q": { "type": "string" } },
                    "required": ["q"]
                }
            },
            { "name": "slow", "description": "Takes a while.", "input_schema": { "type": "object" }, "timeout": 2 }
        ])
    }

    async fn started(world: &World, session: Uuid, notices: &Arc<Notices>) -> plugin::Started {
        let binding = plugin::Binding {
            plugin: crate::managed::integration_type("app-1"),
            version: "1.0.4".into(),
            config_version: 1,
            config: toolset(),
            enabled: true,
            order: 1,
        };
        plugin::run::start(
            &world.registry,
            &session.to_string(),
            &[binding],
            None,
            notices,
            "",
        )
        .await
    }

    type Events = Pin<Box<dyn Stream<Item = Event> + Send>>;

    fn listen(world: &World) -> Events {
        Box::pin(test_stream(&world.streams, world.project, Scope::Project))
    }

    /// The next `tool_call` on the stream: its session, call id, name and
    /// input.
    async fn next_call(events: &mut Events) -> (Source, String, String, Value) {
        loop {
            let event = tokio::time::timeout(Duration::from_secs(5), events.next())
                .await
                .expect("no tool call came")
                .expect("the stream ended");
            if let Body::ToolCall {
                source,
                call_id,
                name,
                input,
            } = event.body
            {
                return (source, call_id, name, input);
            }
        }
    }

    fn text(text: &str) -> Posted {
        Posted {
            content: vec![Content::text(text)],
            is_error: false,
        }
    }

    /// The app has its stream open; the agent calls one of its tools, the
    /// app sees the call and answers it, and the agent gets the answer.
    #[tokio::test]
    async fn a_call_reaches_the_app_and_its_answer_reaches_the_agent() {
        let world = world();
        let notices = Notices::new();
        let started = started(&world, world.opened, &notices).await;
        let names: Vec<&str> = started.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["integration__lookup", "integration__slow"]);
        assert!(started.report.iter().all(|r| r.degraded.is_none()));

        let mut events = listen(&world);
        let dispatcher = started.dispatcher.clone();
        let call = tokio::spawn(async move {
            dispatcher
                .invoke(
                    "integration__lookup",
                    json!({ "q": "cats" }),
                    Some("toolu_1".into()),
                )
                .await
        });

        let (source, call_id, name, input) = next_call(&mut events).await;
        assert_eq!(
            source,
            Source {
                session_id: world.opened,
                parent_session_id: None
            }
        );
        assert_eq!((name.as_str(), input), ("lookup", json!({ "q": "cats" })));
        // The model's own id stays inside Faber.
        assert_ne!(call_id, "toolu_1");

        // Not this project's call, nor this session's.
        for (project, session) in [
            (Uuid::now_v7(), world.opened),
            (world.project, Uuid::now_v7()),
        ] {
            assert_eq!(
                world
                    .integration
                    .answer(project, session, &call_id, text("x")),
                Err(AnswerError::Unknown)
            );
        }
        assert_eq!(
            world
                .integration
                .answer(world.project, world.opened, "nope", text("x")),
            Err(AnswerError::Unknown)
        );

        assert_eq!(
            world
                .integration
                .answer(world.project, world.opened, &call_id, text("three cats")),
            Ok(Taken::OnTime)
        );
        assert_eq!(call.await.unwrap(), ToolResult::ok("three cats"));
        assert_eq!(
            world
                .integration
                .answer(world.project, world.opened, &call_id, text("again")),
            Err(AnswerError::Answered)
        );

        // An error the app reports is the handler's.
        let dispatcher = started.dispatcher.clone();
        let call = tokio::spawn(async move {
            dispatcher
                .invoke("integration__lookup", json!({ "q": "dogs" }), None)
                .await
        });
        let (_, call_id, _, _) = next_call(&mut events).await;
        let failed = Posted {
            content: vec![Content::text("no dogs here")],
            is_error: true,
        };
        world
            .integration
            .answer(world.project, world.opened, &call_id, failed)
            .unwrap();
        assert_eq!(
            call.await.unwrap(),
            ToolResult::failed(Failure::HandlerFailure, "no dogs here")
        );
        assert!(notices.drain(Moment::Message).is_empty());
    }

    /// A spawned agent has the app's tools too, and its calls are tagged
    /// with its own session; the app may answer under it or under the
    /// session it opened.
    #[tokio::test]
    async fn a_child_s_call_is_its_own_and_answers_under_either_session() {
        let world = world();
        let notices = Notices::new();
        let started = started(&world, world.child, &notices).await;
        let mut events = listen(&world);
        for answer_under in [world.child, world.opened] {
            let dispatcher = started.dispatcher.clone();
            let call = tokio::spawn(async move {
                dispatcher
                    .invoke("integration__lookup", json!({ "q": "x" }), None)
                    .await
            });
            let (source, call_id, _, _) = next_call(&mut events).await;
            assert_eq!(
                source,
                Source {
                    session_id: world.child,
                    parent_session_id: Some(world.opened)
                }
            );
            world
                .integration
                .answer(world.project, answer_under, &call_id, text("ok"))
                .unwrap();
            assert_eq!(call.await.unwrap(), ToolResult::ok("ok"));
        }
    }

    /// With no project stream open the call fails at once, saying the app is
    /// not connected. A session stream is not the app listening.
    #[tokio::test]
    async fn without_a_listener_a_call_fails_at_once() {
        let world = world();
        let notices = Notices::new();
        let started = started(&world, world.opened, &notices).await;
        let _session_only =
            test_stream(&world.streams, world.project, Scope::Session(world.opened));
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            started
                .dispatcher
                .invoke("integration__slow", json!({}), None),
        )
        .await
        .expect("the call waited for an app that is not there");
        assert_eq!(result.error, Some(Failure::UpstreamFailure));
        assert!(
            result.content[0].as_text().contains("not connected"),
            "{result:?}"
        );
        assert!(world.integration.calls.lock().is_empty());

        // A session not in a live managed project has no app either.
        let elsewhere = started_elsewhere(&world, &notices).await;
        let _listening = listen(&world);
        let result = elsewhere
            .dispatcher
            .invoke("integration__slow", json!({}), None)
            .await;
        assert!(
            result.content[0].as_text().contains("not connected"),
            "{result:?}"
        );
    }

    async fn started_elsewhere(world: &World, notices: &Arc<Notices>) -> plugin::Started {
        started(world, Uuid::now_v7(), notices).await
    }

    /// A call the app does not answer ends at its tool's timeout as a
    /// handler failure; the answer that comes after is told to the session,
    /// and one more is a conflict.
    #[tokio::test(start_paused = true)]
    async fn an_unanswered_call_times_out_and_its_late_answer_is_a_notice() {
        let world = world();
        let notices = Notices::new();
        let started = started(&world, world.opened, &notices).await;
        let mut events = listen(&world);
        let dispatcher = started.dispatcher.clone();
        let call = tokio::spawn(async move {
            dispatcher
                .invoke("integration__slow", json!({}), None)
                .await
        });
        let (_, call_id, _, _) = next_call(&mut events).await;
        let before = Instant::now();
        let result = call.await.unwrap();
        assert_eq!(Instant::now() - before, Duration::from_secs(2));
        assert_eq!(result.error, Some(Failure::HandlerFailure));
        assert!(
            result.content[0]
                .as_text()
                .contains("did not answer within 2 seconds"),
            "{result:?}"
        );
        assert!(notices.drain(Moment::Message).is_empty());

        assert_eq!(
            world
                .integration
                .answer(world.project, world.opened, &call_id, text("finally")),
            Ok(Taken::Late)
        );
        let late = notices.drain(Moment::Message);
        assert_eq!(late.len(), 1);
        let said = late[0].text();
        assert!(
            said.contains("`integration__slow`") && said.contains("finally"),
            "{said}"
        );
        assert_eq!(
            world
                .integration
                .answer(world.project, world.opened, &call_id, text("again")),
            Err(AnswerError::Answered)
        );

        // Long after, the call is forgotten.
        tokio::time::advance(ENDED_KEEP + Duration::from_secs(1)).await;
        let dispatcher = started.dispatcher.clone();
        let next = tokio::spawn(async move {
            dispatcher
                .invoke("integration__lookup", json!({ "q": "x" }), None)
                .await
        });
        let (_, next_id, _, _) = next_call(&mut events).await;
        assert_eq!(
            world
                .integration
                .answer(world.project, world.opened, &call_id, text("again")),
            Err(AnswerError::Unknown)
        );
        world
            .integration
            .answer(world.project, world.opened, &next_id, text("ok"))
            .unwrap();
        next.await.unwrap();
    }

    /// A call the run stopped waiting for keeps waiting for the app, and the
    /// app's answer reaches the session through the dispatcher's late
    /// result notice.
    #[tokio::test]
    async fn an_interrupted_call_s_answer_is_a_late_notice() {
        let world = world();
        let notices = Notices::new();
        let started = started(&world, world.opened, &notices).await;
        let mut events = listen(&world);
        let interrupted = tokio::time::timeout(
            Duration::from_millis(100),
            started
                .dispatcher
                .invoke("integration__lookup", json!({ "q": "x" }), None),
        );
        let (interrupted, (_, call_id, _, _)) = tokio::join!(interrupted, next_call(&mut events));
        assert!(interrupted.is_err());

        assert_eq!(
            world
                .integration
                .answer(world.project, world.opened, &call_id, text("found it")),
            Ok(Taken::OnTime)
        );
        let mut late = Vec::new();
        for _ in 0..50 {
            late = notices.drain(Moment::Message);
            if !late.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(late.len(), 1, "the late result never arrived");
        assert!(late[0].text().contains("found it"));
    }

    #[tokio::test]
    async fn an_oversized_result_is_refused_and_the_call_still_waits() {
        let world = world();
        let notices = Notices::new();
        let started = started(&world, world.opened, &notices).await;
        let mut events = listen(&world);
        let dispatcher = started.dispatcher.clone();
        let call = tokio::spawn(async move {
            dispatcher
                .invoke("integration__lookup", json!({ "q": "x" }), None)
                .await
        });
        let (_, call_id, _, _) = next_call(&mut events).await;
        assert_eq!(
            world.integration.answer(
                world.project,
                world.opened,
                &call_id,
                text(&"x".repeat(RESULT_MAX_BYTES + 1))
            ),
            Err(AnswerError::TooLarge)
        );
        world
            .integration
            .answer(world.project, world.opened, &call_id, text("small"))
            .unwrap();
        assert_eq!(call.await.unwrap(), ToolResult::ok("small"));
    }

    #[tokio::test]
    async fn the_agent_is_told_which_tools_changed() {
        let tool = |name: &str, description: &str| IntegrationTool {
            name: name.into(),
            description: description.into(),
            input_schema: json!({ "type": "object" }),
            timeout: None,
        };
        let integration = world().integration;
        let old = json!([tool("a", "A"), tool("b", "B"), tool("c", "C")]);
        let new = json!([tool("a", "A"), tool("c", "C, now better"), tool("d", "D")]);
        let told = integration.on_changed(&old, &new);
        assert_eq!(told.len(), 1);
        let text = told[0].text();
        assert!(text.contains("new: `integration__d`"), "{text}");
        assert!(text.contains("gone: `integration__b`"), "{text}");
        assert!(text.contains("changed: `integration__c`"), "{text}");
        assert!(!text.contains("integration__a"), "{text}");
        assert!(integration.on_changed(&old, &old).is_empty());
    }

    /// The same round trip with the session placed by the database: a real
    /// managed project, a session the app opened, and the app's binding as
    /// it is stored.
    #[tokio::test]
    #[ignore = "needs the database: set DATABASE_URL"]
    async fn a_call_round_trips_in_a_real_managed_project() {
        use crate::managed::tests::{forget, pool, user};
        use crate::plugins::daemon::sessions::{Ceilings, Sessions};
        use crate::plugins::daemon::storage::{Limits, Stores};
        use diesel_async::RunQueryDsl;

        let pool = pool().await;
        let mut conn = pool.get().await.unwrap();
        let owner = user(&mut conn).await;
        let client = format!("app-{}", Uuid::now_v7());
        let project = crate::managed::get_or_create(&mut conn, owner, &client)
            .await
            .unwrap();
        let tools: Vec<IntegrationTool> = serde_json::from_value(toolset()).unwrap();
        crate::integration::replace_tools(
            &mut conn,
            owner,
            &client,
            project.id,
            &tools,
            ToolTimeouts::default(),
        )
        .await
        .unwrap();
        let sessions = Sessions::new(
            pool.clone(),
            Stores::new(pool.clone(), Limits::default()),
            Arc::new(crate::inbox::Inbox::new(pool.clone())),
            Ceilings::default(),
        );
        let binding = crate::external_sessions::binding(&mut conn, owner, &client, project.id)
            .await
            .unwrap();
        let opened: Uuid = crate::external_sessions::open(&sessions, &binding, "k")
            .await
            .unwrap()
            .id
            .parse()
            .unwrap();

        let streams = ExternalStreams::new(pool.clone(), Default::default());
        let integration = Arc::new(Integration::new(
            Arc::clone(&streams),
            Arc::new(InDb(pool.clone())),
            ToolTimeouts::default(),
        ));
        let mut registry = Registry::new();
        registry
            .register_family(Arc::clone(&integration) as Arc<dyn Plugin>)
            .unwrap();
        let row: crate::models::project::ProjectBinding = {
            use crate::schema::project_binding::dsl;
            use diesel::{ExpressionMethods, QueryDsl, SelectableHelper};
            dsl::project_binding
                .filter(dsl::project_id.eq(project.id))
                .select(crate::models::project::ProjectBinding::as_select())
                .first(&mut conn)
                .await
                .unwrap()
        };
        let notices = Notices::new();
        let started = plugin::run::start(
            &registry,
            &opened.to_string(),
            &[row.to_binding()],
            None,
            &notices,
            "",
        )
        .await;
        assert!(
            started.report.iter().all(|r| r.degraded.is_none()),
            "{:?}",
            started.report
        );

        let mut events: Events = Box::pin(test_stream(&streams, project.id, Scope::Project));
        let dispatcher = started.dispatcher.clone();
        let call = tokio::spawn(async move {
            dispatcher
                .invoke("integration__lookup", json!({ "q": "x" }), None)
                .await
        });
        let (source, call_id, _, _) = next_call(&mut events).await;
        assert_eq!(source.session_id, opened);
        integration
            .answer(project.id, opened, &call_id, text("real"))
            .unwrap();
        assert_eq!(call.await.unwrap(), ToolResult::ok("real"));

        diesel::sql_query("DELETE FROM session WHERE project_id = $1")
            .bind::<diesel::sql_types::Uuid, _>(project.id)
            .execute(&mut conn)
            .await
            .unwrap();
        forget(&mut conn, &[owner]).await;
    }
}
