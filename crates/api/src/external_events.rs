//! The events an app reads from the external API, version 1: from its
//! streams, and from what a session has stored ([`crate::external_history`]).
//!
//! These are the UI's run events (`GET /api/sessions/{id}/stream`) seen from
//! outside: the same source, re-expressed in a shape of their own so that
//! the app's contract does not move when the UI's does, and so that nothing
//! internal reaches the app. The mapping is an allowlist: an internal event
//! kind this module does not name is dropped, so a kind added to the run
//! stream later stays internal until it is mapped here on purpose.
//!
//! Every event is one JSON object, `{"v": 1, "type": ..., ...}`, sent as an
//! SSE event whose name is the same `type`. A session's events carry its
//! `session_id`, and a subagent's carry the `parent_session_id` of the
//! session that spawned it, so an app can tell a child's work from its
//! parent's on either stream.
//!
//! What is dropped, and why:
//!
//! - Run ids and sequence numbers, and the model's own message and tool-use
//!   ids. Only session UUIDs, which the app already names, and the `call_id`s
//!   of the app's own tool calls cross over.
//! - The model and provider behind a run, token usage, and thinking,
//!   including its signatures: provider details the app has no use for.
//! - Notices about environments and plugins, whose text names hosts and
//!   binding failures, and compaction, whose summary is the model's own
//!   working material.
//! - The text of a run's failure, which can carry a provider's error. The
//!   app is told that the run failed, not why.
//! - The content of a built-in tool's result. An app's own tools' results are
//!   the app's to begin with.
//!
//! Every event that stands for something that happened in a session carries
//! an `event_id`, which an app dedupes by: two streams open at once deliver
//! the same event under the same id, and so does a read of what a session
//! has stored. So the id is derived from what is stored with a run event,
//! never drawn at random as the event is sent. `lagged` and `stream_end`
//! describe one connection and carry none. Ids are unordered: they say
//! whether two events are one, not which came first.
//!
//! Adding a field or an event type is not a new version: apps ignore what
//! they do not know. Changing or removing one is.

use serde::Serialize;
use serde_json::Value;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::run::{KIND_INPUT, KIND_RUN_END, KIND_RUN_ERROR, KIND_RUN_INTERRUPTED};

/// The version every event carries as `v`.
pub const VERSION: u32 = 1;

/// The UUIDv5 namespaces of event ids, one for each thing an id is derived
/// from. Apps remember ids across connections and Faber's restarts, so
/// neither these nor what is hashed under them may change.
const RUN_EVENT_IDS: Uuid = Uuid::from_u128(0x6f1c0b5e_8a2d_4e7b_9c41_2b7d5a0e93f4);
const TOOL_CALL_IDS: Uuid = Uuid::from_u128(0xd3a97e12_4c58_4b06_8f2a_71e9c4b05d6a);

/// One event. Ignore fields and event types you do not know: adding one does
/// not change the version.
#[derive(Clone, Debug, PartialEq, Serialize, ToSchema)]
pub struct Event {
    /// The version of the event format.
    pub v: u32,
    /// Absent on `lagged` and `stream_end`. The same event has the same id on
    /// every stream and in stored events, so use it to skip duplicates. Ids
    /// have no order.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub event_id: Option<Uuid>,
    #[serde(flatten)]
    pub body: Body,
}

impl Event {
    /// An event about the connection it is sent on, which has no id.
    pub fn new(body: Body) -> Self {
        Event {
            v: VERSION,
            event_id: None,
            body,
        }
    }

    /// The app's [`Body::ToolCall`], which no run event stands for: its id
    /// comes from the session that made the call and the call's own id.
    pub fn tool_call(source: Source, call_id: String, name: String, input: Value) -> Self {
        let named = [source.session_id.as_bytes(), call_id.as_bytes()].concat();
        Event {
            event_id: Some(Uuid::new_v5(&TOOL_CALL_IDS, &named)),
            ..Event::new(Body::ToolCall {
                source,
                call_id,
                name,
                input,
            })
        }
    }

    /// The SSE event name: the same as `type`.
    pub fn name(&self) -> &'static str {
        self.body.name()
    }
}

/// Which session an event is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[schema(as = EventSource)]
pub struct Source {
    pub session_id: Uuid,
    /// For a subagent, the session that spawned it. Absent for a session your
    /// app opened.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub parent_session_id: Option<Uuid>,
}

/// What happened, told apart by `type`.
#[derive(Clone, Debug, PartialEq, Serialize, ToSchema)]
#[schema(as = EventBody)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Body {
    /// What started a run: your message, or for a subagent what its parent
    /// asked of it. Text only.
    Input {
        #[serde(flatten)]
        source: Source,
        text: String,
    },
    /// A fragment of the text the model is writing, as it writes it.
    TextDelta {
        #[serde(flatten)]
        source: Source,
        text: String,
    },
    /// One whole message the model wrote, once it is done.
    Message {
        #[serde(flatten)]
        source: Source,
        content: Vec<Block>,
    },
    /// The agent started using a tool. This is only for information: act on
    /// `tool_call`.
    ToolUse {
        #[serde(flatten)]
        source: Source,
        name: String,
        input: Value,
    },
    /// A tool the agent used answered.
    ToolResult {
        #[serde(flatten)]
        source: Source,
        name: String,
        is_error: bool,
    },
    /// A run of the session ended.
    RunEnd {
        #[serde(flatten)]
        source: Source,
        outcome: Outcome,
    },
    /// **Deprecated**, along with the tools set by `PUT …/tools`.
    ///
    /// The agent called one of your tools. Answer it through the tool-results
    /// route with `call_id`. `session_id` is the session whose agent made the
    /// call.
    ToolCall {
        #[serde(flatten)]
        source: Source,
        call_id: String,
        name: String,
        input: Value,
    },
    /// Events were dropped because this stream, or the session named, fell too
    /// far behind. They are not sent again. A tool call among them ends as
    /// unanswered.
    Lagged {
        #[serde(skip_serializing_if = "Option::is_none")]
        #[schema(nullable = false)]
        session_id: Option<Uuid>,
        missed: u64,
    },
    /// The last event of a stream, saying why it ends.
    StreamEnd { reason: EndReason },
}

impl Body {
    fn name(&self) -> &'static str {
        match self {
            Body::Input { .. } => "input",
            Body::TextDelta { .. } => "text_delta",
            Body::Message { .. } => "message",
            Body::ToolUse { .. } => "tool_use",
            Body::ToolResult { .. } => "tool_result",
            Body::RunEnd { .. } => "run_end",
            Body::ToolCall { .. } => "tool_call",
            Body::Lagged { .. } => "lagged",
            Body::StreamEnd { .. } => "stream_end",
        }
    }
}

/// A block of a model's message.
#[derive(Clone, Debug, PartialEq, Serialize, ToSchema)]
#[schema(as = MessageBlock)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    Text { text: String },
    ToolUse { name: String, input: Value },
}

/// How a run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[schema(as = RunOutcome)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The run did what it set out to.
    Finished,
    /// The run broke.
    Failed,
    /// It was stopped: your app archived the session, or a parent stopped its
    /// subagent.
    Stopped,
}

/// Why a stream ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[schema(as = StreamEndReason)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    /// The project was retired: the user disconnected your app, or it went
    /// unused too long. Reconnecting does not bring it back.
    ProjectRetired,
    /// The access token the stream was opened with expired. Open the stream
    /// again with a fresh one.
    TokenExpired,
    /// The access token is no longer active.
    TokenInactive,
    /// Whether the token is still active could not be checked. Try again.
    Unavailable,
}

/// The app's view of one run event of `source`, or `None` for an event that
/// stays internal. `run`, `seq` and `kind` are the event's own, the same as
/// it is sent live and as its transcript row holds them.
pub fn from_run(source: Source, run: Uuid, seq: i64, kind: &str, payload: &Value) -> Option<Event> {
    let body = body_of(source, kind, payload)?;
    Some(Event {
        event_id: Some(run_event_id(run, seq, kind)),
        ..Event::new(body)
    })
}

/// The id of a run event. The kind is part of it because `(run, seq)` can
/// name two events: a run that fails partway numbers its terminal after the
/// last event it stored, which may be a `seq` that a delta, sent but never
/// stored, already used.
fn run_event_id(run: Uuid, seq: i64, kind: &str) -> Uuid {
    let named = [&run.as_bytes()[..], &seq.to_be_bytes(), kind.as_bytes()].concat();
    Uuid::new_v5(&RUN_EVENT_IDS, &named)
}

fn body_of(source: Source, kind: &str, payload: &Value) -> Option<Body> {
    match kind {
        KIND_INPUT => {
            let text = text_of(payload)?;
            Some(Body::Input { source, text })
        }
        "message" => {
            if payload.get("role").and_then(Value::as_str) != Some("assistant") {
                return None;
            }
            let content: Vec<Block> = payload
                .get("content")
                .and_then(Value::as_array)?
                .iter()
                .filter_map(block)
                .collect();
            Some(Body::Message { source, content })
        }
        "block_delta" => {
            let delta = payload.get("delta")?;
            if delta.get("type").and_then(Value::as_str) != Some("text") {
                return None;
            }
            let text = delta.get("text").and_then(Value::as_str)?.to_owned();
            Some(Body::TextDelta { source, text })
        }
        "tool_call" => Some(Body::ToolUse {
            source,
            name: payload.get("name").and_then(Value::as_str)?.to_owned(),
            input: payload.get("input").cloned().unwrap_or(Value::Null),
        }),
        "tool_result" => Some(Body::ToolResult {
            source,
            name: payload.get("name").and_then(Value::as_str)?.to_owned(),
            is_error: payload
                .get("isError")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }),
        _ => Some(Body::RunEnd {
            source,
            outcome: outcome_of(kind)?,
        }),
    }
}

/// How a run ended, for the kind of a run's terminal event.
pub fn outcome_of(kind: &str) -> Option<Outcome> {
    match kind {
        KIND_RUN_END => Some(Outcome::Finished),
        KIND_RUN_ERROR => Some(Outcome::Failed),
        KIND_RUN_INTERRUPTED => Some(Outcome::Stopped),
        _ => None,
    }
}

/// A model block the app may see: text, and the tools it used by name and
/// input. Thinking, and the model's ids, stay behind.
fn block(value: &Value) -> Option<Block> {
    match value.get("type").and_then(Value::as_str)? {
        "text" => Some(Block::Text {
            text: value.get("text").and_then(Value::as_str)?.to_owned(),
        }),
        "tool_use" => Some(Block::ToolUse {
            name: value.get("name").and_then(Value::as_str)?.to_owned(),
            input: value.get("input").cloned().unwrap_or(Value::Null),
        }),
        _ => None,
    }
}

/// The text blocks of a message, joined. `None` when it has none.
fn text_of(message: &Value) -> Option<String> {
    let texts: Vec<&str> = message
        .get("content")
        .and_then(Value::as_array)?
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .collect();
    (!texts.is_empty()).then(|| texts.join("\n"))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn source() -> Source {
        Source {
            session_id: Uuid::from_u128(1),
            parent_session_id: None,
        }
    }

    fn wire(body: Body) -> Value {
        serde_json::to_value(Event::new(body)).unwrap()
    }

    #[test]
    fn an_assistant_message_keeps_text_and_tool_uses_and_drops_the_rest() {
        let payload = json!({
            "role": "assistant",
            "model": "fast",
            "usage": { "inputTokens": 10, "outputTokens": 3 },
            "stopReason": { "type": "tool_use" },
            "content": [
                { "type": "thinking", "thinking": "secret", "signature": "sig" },
                { "type": "text", "text": "Looking." },
                { "type": "tool_use", "id": "toolu_1", "name": "lookup", "input": { "q": 1 } },
                { "type": "unknown", "raw": { "x": 1 } },
            ],
        });
        let body = body_of(source(), "message", &payload).unwrap();
        assert_eq!(
            wire(body),
            json!({
                "v": 1,
                "type": "message",
                "session_id": Uuid::from_u128(1),
                "content": [
                    { "type": "text", "text": "Looking." },
                    { "type": "tool_use", "name": "lookup", "input": { "q": 1 } },
                ],
            })
        );
    }

    #[test]
    fn input_is_its_text_without_who_sent_it() {
        let payload = json!({
            "role": "user",
            "content": [{ "type": "text", "text": "hello" }],
            "origin": { "kind": "integration", "client": "app_1" },
            "user_id": "00000000-0000-0000-0000-000000000009",
        });
        assert_eq!(
            wire(body_of(source(), KIND_INPUT, &payload).unwrap()),
            json!({ "v": 1, "type": "input", "session_id": Uuid::from_u128(1), "text": "hello" })
        );
    }

    #[test]
    fn only_text_deltas_stream() {
        let text =
            json!({ "type": "block_delta", "index": 0, "delta": { "type": "text", "text": "Hi" } });
        assert_eq!(
            body_of(source(), "block_delta", &text),
            Some(Body::TextDelta {
                source: source(),
                text: "Hi".into()
            })
        );
        for delta in [
            json!({ "type": "thinking", "thinking": "hm" }),
            json!({ "type": "thinking_signature", "signature": "sig" }),
            json!({ "type": "tool_input_json", "partialJson": "{" }),
        ] {
            let payload = json!({ "type": "block_delta", "index": 0, "delta": delta });
            assert_eq!(body_of(source(), "block_delta", &payload), None);
        }
    }

    #[test]
    fn internal_kinds_are_dropped() {
        let anything =
            json!({ "role": "user", "content": [{ "type": "text", "text": "host-1 is down" }] });
        for kind in [
            "environments",
            "plugins",
            "message_start",
            "block_start",
            "block_stop",
            "message_delta",
            "message_stop",
            "compaction_start",
            "compaction",
            "compaction_failed",
            "unknown",
            "something_new",
        ] {
            assert_eq!(body_of(source(), kind, &anything), None, "{kind}");
        }
        // A user's turn replayed as a message is not the model's.
        assert_eq!(body_of(source(), "message", &anything), None);
    }

    #[test]
    fn a_failed_run_says_only_that_it_failed() {
        let payload = json!({ "message": "401 from https://api.provider.example: bad key sk-123" });
        let body = body_of(source(), KIND_RUN_ERROR, &payload).unwrap();
        let wire = wire(body);
        assert_eq!(
            wire,
            json!({ "v": 1, "type": "run_end", "session_id": Uuid::from_u128(1), "outcome": "failed" })
        );
        assert!(!wire.to_string().contains("sk-123"));
        assert_eq!(
            body_of(source(), KIND_RUN_INTERRUPTED, &Value::Null),
            Some(Body::RunEnd {
                source: source(),
                outcome: Outcome::Stopped
            })
        );
    }

    #[test]
    fn tool_use_and_result_carry_no_ids_or_content() {
        let call =
            json!({ "type": "tool_call", "id": "toolu_9", "name": "lookup", "input": { "q": 2 } });
        assert_eq!(
            wire(body_of(source(), "tool_call", &call).unwrap()),
            json!({ "v": 1, "type": "tool_use", "session_id": Uuid::from_u128(1), "name": "lookup", "input": { "q": 2 } })
        );
        let result = json!({ "type": "tool_result", "id": "toolu_9", "name": "lookup", "content": "/etc/passwd", "isError": true });
        assert_eq!(
            wire(body_of(source(), "tool_result", &result).unwrap()),
            json!({ "v": 1, "type": "tool_result", "session_id": Uuid::from_u128(1), "name": "lookup", "is_error": true })
        );
    }

    #[test]
    fn a_child_is_tagged_with_its_parent_and_the_app_s_tool_call_has_its_call_id() {
        let child = Source {
            session_id: Uuid::from_u128(2),
            parent_session_id: Some(Uuid::from_u128(1)),
        };
        let event = Event::tool_call(child, "c1".into(), "lookup".into(), json!({ "q": 3 }));
        assert_eq!(event.name(), "tool_call");
        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            json!({
                "v": 1, "type": "tool_call", "event_id": event.event_id.unwrap(),
                "session_id": Uuid::from_u128(2), "parent_session_id": Uuid::from_u128(1),
                "call_id": "c1", "name": "lookup", "input": { "q": 3 },
            })
        );
        assert_eq!(
            wire(Body::StreamEnd {
                reason: EndReason::ProjectRetired
            }),
            json!({ "v": 1, "type": "stream_end", "reason": "project_retired" })
        );
        assert_eq!(
            wire(Body::Lagged {
                session_id: None,
                missed: 4
            }),
            json!({ "v": 1, "type": "lagged", "missed": 4 })
        );
    }

    #[test]
    fn an_event_id_follows_from_the_run_event_alone() {
        let delta =
            json!({ "type": "block_delta", "index": 0, "delta": { "type": "text", "text": "Hi" } });
        let run = Uuid::from_u128(7);
        let id = |run, seq, kind: &str, payload: &Value| {
            from_run(source(), run, seq, kind, payload)
                .unwrap()
                .event_id
                .unwrap()
        };
        let first = id(run, 4, "block_delta", &delta);
        // Pinned: apps remember ids, so a change to how they are derived
        // would make an old event look new.
        assert_eq!(first.to_string(), "9b1fbb58-82c1-5a86-8316-e33ee99a255b");
        assert_eq!(first, id(run, 4, "block_delta", &delta));
        assert_ne!(first, id(run, 5, "block_delta", &delta));
        assert_ne!(first, id(Uuid::from_u128(8), 4, "block_delta", &delta));
        // A failed run's terminal may take the seq an unstored delta used.
        assert_ne!(first, id(run, 4, KIND_RUN_ERROR, &Value::Null));
    }

    #[test]
    fn a_tool_call_s_id_follows_from_its_session_and_call_id() {
        let id = |session: u128, call: &str| {
            let source = Source {
                session_id: Uuid::from_u128(session),
                parent_session_id: None,
            };
            Event::tool_call(source, call.into(), "lookup".into(), Value::Null).event_id
        };
        assert_eq!(id(1, "c1"), id(1, "c1"));
        assert_ne!(id(1, "c1"), id(1, "c2"));
        assert_ne!(id(1, "c1"), id(2, "c1"));
    }

    #[test]
    fn events_about_a_connection_have_no_id() {
        for body in [
            Body::Lagged {
                session_id: None,
                missed: 1,
            },
            Body::StreamEnd {
                reason: EndReason::TokenExpired,
            },
        ] {
            assert_eq!(Event::new(body).event_id, None);
        }
    }
}
