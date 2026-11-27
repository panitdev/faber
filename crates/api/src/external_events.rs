//! The events an app reads from the external API's streams, version 1.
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
//! Adding a field or an event type is not a new version: apps ignore what
//! they do not know. Changing or removing one is.

use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use crate::run::{KIND_INPUT, KIND_RUN_END, KIND_RUN_ERROR, KIND_RUN_INTERRUPTED};

/// The version every event carries as `v`.
pub const VERSION: u32 = 1;

/// One event as the app reads it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Event {
    pub v: u32,
    #[serde(flatten)]
    pub body: Body,
}

impl Event {
    pub fn new(body: Body) -> Self {
        Event { v: VERSION, body }
    }

    /// The SSE event name: the same as `type`.
    pub fn name(&self) -> &'static str {
        self.body.name()
    }
}

/// Which session an event is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Source {
    pub session_id: Uuid,
    /// The session that spawned this one, for a subagent. Absent for a
    /// session the app opened.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<Uuid>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Body {
    /// What was said into the session to start a run: the app's message, or
    /// for a subagent what its parent asked of it. Text only.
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
    /// The agent started using a tool, any tool. Informational: only
    /// [`Body::ToolCall`] asks the app to do something.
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
    /// The agent called one of the app's tools, and waits for the app's
    /// answer through the tool-results route, quoting `call_id`.
    /// `session_id` is the session whose agent called it, a subagent's own
    /// for a subagent's call.
    ToolCall {
        #[serde(flatten)]
        source: Source,
        call_id: String,
        name: String,
        input: Value,
    },
    /// Events were dropped because this stream, or the session named, fell
    /// too far behind. What was missed is not sent again; a tool call among
    /// it ends as one the app did not answer.
    Lagged {
        #[serde(skip_serializing_if = "Option::is_none")]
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
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    Text { text: String },
    ToolUse { name: String, input: Value },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The run did what it set out to.
    Finished,
    /// The run broke.
    Failed,
    /// Someone stopped it: the app archived the session, or a parent stopped
    /// its subagent.
    Stopped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    /// The project was retired: the user disconnected the app, or the app
    /// went unused too long. Reconnecting will not bring it back.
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
/// stays internal.
pub fn from_run(source: Source, kind: &str, payload: &Value) -> Option<Body> {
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
        KIND_RUN_END => Some(Body::RunEnd {
            source,
            outcome: Outcome::Finished,
        }),
        KIND_RUN_ERROR => Some(Body::RunEnd {
            source,
            outcome: Outcome::Failed,
        }),
        KIND_RUN_INTERRUPTED => Some(Body::RunEnd {
            source,
            outcome: Outcome::Stopped,
        }),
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
        let body = from_run(source(), "message", &payload).unwrap();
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
            wire(from_run(source(), KIND_INPUT, &payload).unwrap()),
            json!({ "v": 1, "type": "input", "session_id": Uuid::from_u128(1), "text": "hello" })
        );
    }

    #[test]
    fn only_text_deltas_stream() {
        let text =
            json!({ "type": "block_delta", "index": 0, "delta": { "type": "text", "text": "Hi" } });
        assert_eq!(
            from_run(source(), "block_delta", &text),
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
            assert_eq!(from_run(source(), "block_delta", &payload), None);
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
            assert_eq!(from_run(source(), kind, &anything), None, "{kind}");
        }
        // A user's turn replayed as a message is not the model's.
        assert_eq!(from_run(source(), "message", &anything), None);
    }

    #[test]
    fn a_failed_run_says_only_that_it_failed() {
        let payload = json!({ "message": "401 from https://api.provider.example: bad key sk-123" });
        let body = from_run(source(), KIND_RUN_ERROR, &payload).unwrap();
        let wire = wire(body);
        assert_eq!(
            wire,
            json!({ "v": 1, "type": "run_end", "session_id": Uuid::from_u128(1), "outcome": "failed" })
        );
        assert!(!wire.to_string().contains("sk-123"));
        assert_eq!(
            from_run(source(), KIND_RUN_INTERRUPTED, &Value::Null),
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
            wire(from_run(source(), "tool_call", &call).unwrap()),
            json!({ "v": 1, "type": "tool_use", "session_id": Uuid::from_u128(1), "name": "lookup", "input": { "q": 2 } })
        );
        let result = json!({ "type": "tool_result", "id": "toolu_9", "name": "lookup", "content": "/etc/passwd", "isError": true });
        assert_eq!(
            wire(from_run(source(), "tool_result", &result).unwrap()),
            json!({ "v": 1, "type": "tool_result", "session_id": Uuid::from_u128(1), "name": "lookup", "is_error": true })
        );
    }

    #[test]
    fn a_child_is_tagged_with_its_parent_and_the_app_s_tool_call_has_its_call_id() {
        let child = Source {
            session_id: Uuid::from_u128(2),
            parent_session_id: Some(Uuid::from_u128(1)),
        };
        let event = Event::new(Body::ToolCall {
            source: child,
            call_id: "c1".into(),
            name: "lookup".into(),
            input: json!({ "q": 3 }),
        });
        assert_eq!(event.name(), "tool_call");
        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            json!({
                "v": 1, "type": "tool_call",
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
}
