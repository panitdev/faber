//! What a session has stored, read back by the app: `GET
//! …/sessions/{sid}/events`, which an app calls to recover what it missed
//! while no stream was open, or after a `lagged`.
//!
//! It covers what the session's stream does, the session and the subagents
//! under it, and maps each transcript row through
//! [`crate::external_events::from_run`], so the allowlist is the stream's and
//! an event has the `event_id` it was streamed under. Not everything streamed
//! is stored: there are no `text_delta`s, only the whole `message`s, and no
//! `tool_call`. A row is written before its event is sent live, so an app
//! that connects a stream and then reads, deduping by `event_id`, has every
//! stored event from one or the other.
//!
//! # Order and cursors
//!
//! Events are ordered by run, oldest first, and by their order within the
//! run. Runs of a session and its subagents overlap, so this order is not
//! the order things were written in: a run can still gain rows when rows of
//! a later one have already been read. A cursor that only remembered the last
//! row read would skip those for good once the app came back with it.
//!
//! So the cursor a read ends on (`has_more` false) goes back to the earliest
//! point that could still change as of any page of that read: the start of
//! the first run not yet complete, and no later than [`SETTLE_SECS`] ago,
//! since runs created at about the same moment need not become visible in
//! order. Reading from it again repeats some events, which the app drops by
//! `event_id`. While there are more pages, the cursor carries that point
//! along beside the position.
//!
//! A cursor is opaque to the app, which is given no run id or `seq` to
//! depend on.

use axum::http::StatusCode;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use diesel::OptionalExtension as _;
use diesel::sql_types::{Array, BigInt, Text, Uuid as SqlUuid};
use diesel_async::scoped_futures::ScopedFutureExt as _;
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use serde::Serialize;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::error::{ApiResult, AppError};
use crate::external_events::{Event, Outcome, Source, from_run, outcome_of};
use crate::run::{KIND_RUN_END, KIND_RUN_ERROR, KIND_RUN_INTERRUPTED};

/// How long after a run is created the cursor a read ends on stays behind
/// it. A run's creation time is taken before its row commits, so for a
/// moment a run can be invisible while a later one is not.
const SETTLE_SECS: i64 = 60;

/// How deep the subagents under a session are followed, as the streams
/// follow them up.
const MAX_DEPTH: i32 = 64;

/// One page of what a session has stored.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = EventPage)]
pub struct Page {
    /// The session and its subagents, each with the status of its runs as of
    /// this page.
    pub sessions: Vec<SessionStatus>,
    pub events: Vec<Event>,
    /// Where to read from next, whether or not there is more now.
    pub cursor: String,
    /// Whether there is more to read now. A page may hold fewer events than
    /// you asked for, or none, and still have more after it.
    pub has_more: bool,
}

/// A session and the status of its runs.
#[derive(Debug, PartialEq, Serialize, ToSchema)]
pub struct SessionStatus {
    #[serde(flatten)]
    pub source: Source,
    pub status: Status,
}

/// The status of a session's runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[schema(as = RunStatus)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// No run yet.
    Idle,
    /// A run has not ended.
    Running,
    /// The latest run finished.
    Finished,
    /// The latest run failed.
    Failed,
    /// The latest run was stopped.
    Stopped,
}

impl From<Outcome> for Status {
    fn from(outcome: Outcome) -> Self {
        match outcome {
            Outcome::Finished => Status::Finished,
            Outcome::Failed => Status::Failed,
            Outcome::Stopped => Status::Stopped,
        }
    }
}

/// A place in the order of a session's rows: after the row `seq` of the run
/// created at `created` with id `run`. Field order is the sort order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Position {
    created: i64,
    run: Uuid,
    seq: i64,
}

impl Position {
    const START: Position = Position::before(0, Uuid::nil());

    /// Ahead of every row of the run.
    const fn before(created: i64, run: Uuid) -> Position {
        Position {
            created,
            run,
            seq: -1,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Cursor {
    /// The last row read.
    at: Position,
    /// While paging: the earliest point that could still change as of any
    /// page so far, which the last page goes back to.
    hold: Option<Position>,
}

const POSITION_BYTES: usize = 32;

impl Cursor {
    const START: Cursor = Cursor {
        at: Position::START,
        hold: None,
    };

    /// The cursor after a page that read up to `at`, when `safe` is the
    /// earliest point that could still change as of that page.
    fn after(self, at: Position, safe: Position, has_more: bool) -> Cursor {
        let hold = self.hold.map_or(safe, |hold| hold.min(safe));
        if has_more {
            Cursor {
                at,
                hold: Some(hold),
            }
        } else {
            Cursor {
                at: at.min(hold),
                hold: None,
            }
        }
    }

    fn encode(&self) -> String {
        let mut bytes = Vec::with_capacity(2 * POSITION_BYTES);
        for position in std::iter::once(self.at).chain(self.hold) {
            bytes.extend_from_slice(&position.created.to_be_bytes());
            bytes.extend_from_slice(position.run.as_bytes());
            bytes.extend_from_slice(&position.seq.to_be_bytes());
        }
        URL_SAFE_NO_PAD.encode(bytes)
    }

    fn decode(text: &str) -> Option<Cursor> {
        let bytes = URL_SAFE_NO_PAD.decode(text).ok()?;
        let position = |bytes: &[u8]| -> Option<Position> {
            Some(Position {
                created: i64::from_be_bytes(bytes.get(..8)?.try_into().ok()?),
                run: Uuid::from_slice(bytes.get(8..24)?).ok()?,
                seq: i64::from_be_bytes(bytes.get(24..POSITION_BYTES)?.try_into().ok()?),
            })
        };
        let hold = match bytes.len() {
            POSITION_BYTES => None,
            len if len == 2 * POSITION_BYTES => Some(position(&bytes[POSITION_BYTES..])?),
            _ => return None,
        };
        Some(Cursor {
            at: position(&bytes)?,
            hold,
        })
    }
}

fn invalid_cursor() -> AppError {
    AppError::Coded {
        status: StatusCode::UNPROCESSABLE_ENTITY,
        code: "invalid_cursor",
        message: "`after` is not a cursor this route returned; leave it out to read from the start"
            .to_owned(),
        details: None,
    }
}

// The derive expands each field as `field: field`, which clippy flags.
#[allow(clippy::redundant_field_names)]
mod rows {
    use diesel::sql_types::{BigInt, Bool, Jsonb, Nullable, Text, Uuid as SqlUuid};
    use uuid::Uuid;

    #[derive(diesel::QueryableByName)]
    pub struct Session {
        #[diesel(sql_type = SqlUuid)]
        pub session_id: Uuid,
        #[diesel(sql_type = Nullable<SqlUuid>)]
        pub parent_id: Option<Uuid>,
        #[diesel(sql_type = Bool)]
        pub running: bool,
        #[diesel(sql_type = Bool)]
        pub ran: bool,
        /// The terminal kind of the latest run.
        #[diesel(sql_type = Nullable<Text>)]
        pub ended: Option<String>,
    }

    #[derive(diesel::QueryableByName)]
    pub struct Run {
        #[diesel(sql_type = BigInt)]
        pub created_at: i64,
        #[diesel(sql_type = SqlUuid)]
        pub id: Uuid,
    }

    #[derive(diesel::QueryableByName)]
    pub struct Row {
        #[diesel(sql_type = SqlUuid)]
        pub session_id: Uuid,
        #[diesel(sql_type = BigInt)]
        pub created_at: i64,
        #[diesel(sql_type = SqlUuid)]
        pub run_id: Uuid,
        #[diesel(sql_type = BigInt)]
        pub seq: i64,
        #[diesel(sql_type = Text)]
        pub kind: String,
        #[diesel(sql_type = Jsonb)]
        pub payload: serde_json::Value,
    }
}

/// Every session of the tree under `$1`, within the workspace of the project
/// `$2`.
fn tree() -> String {
    format!(
        "WITH RECURSIVE tree AS ( \
           SELECT s.id, s.parent_session_id AS parent_id, s.created_at, 0 AS depth \
           FROM session s JOIN workspace w ON w.id = s.workspace_id \
           WHERE s.id = $1 AND w.project_id = $2 \
           UNION ALL \
           SELECT s.id, s.parent_session_id, s.created_at, tree.depth + 1 \
           FROM tree JOIN session s ON s.parent_session_id = tree.id \
           JOIN workspace w ON w.id = s.workspace_id \
           WHERE w.project_id = $2 AND tree.depth < {MAX_DEPTH}) "
    )
}

async fn statuses(
    conn: &mut AsyncPgConnection,
    project: Uuid,
    session: Uuid,
) -> Result<Vec<SessionStatus>, diesel::result::Error> {
    // A run's terminal row is written just before the run is stamped
    // complete, so the row says it ended first. A run stamped complete with
    // no terminal row is one whose terminal could not be written.
    let query = tree()
        + ", runs AS ( \
             SELECT t.session_id, r.id, r.created_at, r.completed_at, \
                    (SELECT x.kind FROM transcript x \
                     WHERE x.run_id = r.id AND x.kind = ANY($3) \
                     ORDER BY x.seq DESC LIMIT 1) AS ended \
             FROM tree JOIN thread t ON t.session_id = tree.id \
             JOIN run r ON r.thread_id = t.id) \
           SELECT tree.id AS session_id, tree.parent_id, \
                  EXISTS (SELECT 1 FROM runs WHERE runs.session_id = tree.id \
                          AND runs.completed_at IS NULL AND runs.ended IS NULL) AS running, \
                  latest.id IS NOT NULL AS ran, latest.ended \
           FROM tree LEFT JOIN LATERAL ( \
             SELECT runs.id, runs.ended FROM runs WHERE runs.session_id = tree.id \
             ORDER BY runs.created_at DESC, runs.id DESC LIMIT 1) latest ON TRUE \
           ORDER BY tree.depth, tree.created_at, tree.id";
    let found: Vec<rows::Session> = diesel::sql_query(query)
        .bind::<SqlUuid, _>(session)
        .bind::<SqlUuid, _>(project)
        .bind::<Array<Text>, _>(vec![KIND_RUN_END, KIND_RUN_ERROR, KIND_RUN_INTERRUPTED])
        .load(conn)
        .await?;
    Ok(found
        .into_iter()
        .map(|row| SessionStatus {
            source: Source {
                session_id: row.session_id,
                // The session asked for is one the app opened, so it has
                // none.
                parent_session_id: row.parent_id,
            },
            status: if row.running {
                Status::Running
            } else if !row.ran {
                Status::Idle
            } else {
                row.ended
                    .as_deref()
                    .and_then(outcome_of)
                    .map_or(Status::Failed, Status::from)
            },
        })
        .collect())
}

/// The first run of the tree, in reading order, not yet complete.
async fn first_incomplete(
    conn: &mut AsyncPgConnection,
    project: Uuid,
    session: Uuid,
) -> Result<Option<rows::Run>, diesel::result::Error> {
    let query = tree()
        + "SELECT r.created_at, r.id FROM tree JOIN thread t ON t.session_id = tree.id \
           JOIN run r ON r.thread_id = t.id WHERE r.completed_at IS NULL \
           ORDER BY r.created_at, r.id LIMIT 1";
    diesel::sql_query(query)
        .bind::<SqlUuid, _>(session)
        .bind::<SqlUuid, _>(project)
        .get_result(conn)
        .await
        .optional()
}

async fn rows_after(
    conn: &mut AsyncPgConnection,
    project: Uuid,
    session: Uuid,
    after: Position,
    limit: i64,
) -> Result<Vec<rows::Row>, diesel::result::Error> {
    let query = tree()
        + "SELECT t.session_id, r.created_at, r.id AS run_id, x.seq, x.kind, x.payload \
           FROM tree JOIN thread t ON t.session_id = tree.id \
           JOIN run r ON r.thread_id = t.id JOIN transcript x ON x.run_id = r.id \
           WHERE (r.created_at, r.id, x.seq) > ($3, $4, $5) \
           ORDER BY r.created_at, r.id, x.seq LIMIT $6";
    diesel::sql_query(query)
        .bind::<SqlUuid, _>(session)
        .bind::<SqlUuid, _>(project)
        .bind::<BigInt, _>(after.created)
        .bind::<SqlUuid, _>(after.run)
        .bind::<BigInt, _>(after.seq)
        .bind::<BigInt, _>(limit)
        .load(conn)
        .await
}

/// One page of what `session` and the subagents under it have stored, from
/// the cursor `after`, or the start. It scans at most `limit` rows, which
/// must be at least 1. `now` is the time in epoch seconds.
///
/// The caller has checked that `session` is one the app opened in `project`.
pub async fn read(
    conn: &mut AsyncPgConnection,
    project: Uuid,
    session: Uuid,
    after: Option<&str>,
    limit: i64,
    now: i64,
) -> ApiResult<Page> {
    let from = match after {
        None => Cursor::START,
        Some(text) => Cursor::decode(text).ok_or_else(invalid_cursor)?,
    };
    // One snapshot for all three: a status that says a run ended comes with
    // that run's rows in reach, and a run the cursor must stay behind is not
    // one that completed between two of the queries.
    let (sessions, incomplete, mut found) = conn
        .build_transaction()
        .repeatable_read()
        .read_only()
        .run::<_, diesel::result::Error, _>(|conn| {
            async move {
                let sessions = statuses(conn, project, session).await?;
                let incomplete = first_incomplete(conn, project, session).await?;
                // One more than the page, to know whether there is more.
                let found = rows_after(conn, project, session, from.at, limit + 1).await?;
                Ok((sessions, incomplete, found))
            }
            .scope_boxed()
        })
        .await
        .map_err(|err| AppError::db(err, "external_history.read"))?;

    let has_more = found.len() as i64 > limit;
    found.truncate(limit as usize);
    let at = found.last().map_or(from.at, |row| Position {
        created: row.created_at,
        run: row.run_id,
        seq: row.seq,
    });
    let settled = Position::before(now - SETTLE_SECS, Uuid::nil());
    let safe = incomplete.map_or(settled, |run| {
        settled.min(Position::before(run.created_at, run.id))
    });

    let events = found
        .iter()
        .filter_map(|row| {
            let session = sessions
                .iter()
                .find(|known| known.source.session_id == row.session_id)?;
            from_run(session.source, row.run_id, row.seq, &row.kind, &row.payload)
        })
        .collect();
    Ok(Page {
        sessions,
        events,
        cursor: from.after(at, safe, has_more).encode(),
        has_more,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(created: i64, run: u128, seq: i64) -> Position {
        Position {
            created,
            run: Uuid::from_u128(run),
            seq,
        }
    }

    #[test]
    fn a_cursor_reads_back_as_it_was_written_and_nothing_else_reads() {
        for cursor in [
            Cursor::START,
            Cursor {
                at: at(1_800_000_000, 7, 12),
                hold: Some(at(1_700_000_000, 3, -1)),
            },
        ] {
            assert_eq!(Cursor::decode(&cursor.encode()), Some(cursor));
        }
        for text in ["", "7", "not a cursor", &URL_SAFE_NO_PAD.encode([0; 33])] {
            assert_eq!(Cursor::decode(text), None, "{text}");
        }
    }

    /// A run that was incomplete on an earlier page holds the final cursor
    /// back, even once it has completed.
    #[test]
    fn the_last_page_goes_back_to_what_could_still_change_on_any_page() {
        let open_run = Position::before(10, Uuid::from_u128(1));
        let later = Position::before(500, Uuid::nil());
        let first = Cursor::START.after(at(20, 2, 3), open_run, true);
        assert_eq!(first.at, at(20, 2, 3));
        let last = first.after(at(30, 3, 4), later, false);
        assert_eq!(
            last,
            Cursor {
                at: open_run,
                hold: None
            }
        );
        // With nothing able to change behind it, a read ends where it got to.
        let settled = Cursor::START.after(at(30, 3, 4), later, false);
        assert_eq!(settled.at, at(30, 3, 4));
    }

    mod db {
        use std::sync::Arc;

        use diesel::sql_types::Jsonb;
        use serde_json::{Value, json};

        use super::*;
        use crate::db::DbPool;
        use crate::external_events::Body;
        use crate::external_sessions;
        use crate::inbox::Inbox;
        use crate::managed;
        use crate::managed::tests::{forget, pool, user};
        use crate::plugins::daemon::sessions::{Ceilings, Sessions};
        use crate::plugins::daemon::storage::{Limits, Stores};

        const LONG_AGO: i64 = 1_000;
        const NOW: i64 = 1_000_000;

        fn sessions(pool: &DbPool) -> Sessions {
            Sessions::new(
                pool.clone(),
                Stores::new(pool.clone(), Limits::default()),
                Arc::new(Inbox::new(pool.clone())),
                Ceilings::default(),
            )
        }

        async fn run_in(conn: &mut AsyncPgConnection, session: Uuid, created: i64) -> Uuid {
            let run = Uuid::now_v7();
            let inserted = diesel::sql_query(
                "INSERT INTO run (id, thread_id, created_at) \
                 SELECT $1, id, $3 FROM thread WHERE session_id = $2 LIMIT 1",
            )
            .bind::<SqlUuid, _>(run)
            .bind::<SqlUuid, _>(session)
            .bind::<BigInt, _>(created)
            .execute(conn)
            .await
            .unwrap();
            assert_eq!(inserted, 1);
            run
        }

        async fn row(
            conn: &mut AsyncPgConnection,
            run: Uuid,
            seq: i64,
            kind: &str,
            payload: Value,
        ) {
            diesel::sql_query(
                "INSERT INTO transcript (id, run_id, seq, kind, payload, created_at) \
                 VALUES ($1, $2, $3, $4, $5, 1)",
            )
            .bind::<SqlUuid, _>(Uuid::now_v7())
            .bind::<SqlUuid, _>(run)
            .bind::<BigInt, _>(seq)
            .bind::<Text, _>(kind)
            .bind::<Jsonb, _>(payload)
            .execute(conn)
            .await
            .unwrap();
        }

        async fn complete(conn: &mut AsyncPgConnection, run: Uuid) {
            diesel::sql_query("UPDATE run SET completed_at = created_at WHERE id = $1")
                .bind::<SqlUuid, _>(run)
                .execute(conn)
                .await
                .unwrap();
        }

        fn said(role: &str, text: &str) -> Value {
            json!({ "role": role, "content": [{ "type": "text", "text": text }] })
        }

        fn texts(events: &[Event]) -> Vec<String> {
            events
                .iter()
                .map(|event| match &event.body {
                    Body::Input { text, .. } => text.clone(),
                    Body::Message { content, .. } => format!("{content:?}"),
                    other => format!("{other:?}"),
                })
                .collect()
        }

        /// Reads every page from `after`, answering the events and the
        /// cursor to come back with.
        async fn drain(
            conn: &mut AsyncPgConnection,
            project: Uuid,
            session: Uuid,
            mut after: Option<String>,
            limit: i64,
        ) -> (Vec<Event>, String) {
            let mut events = Vec::new();
            for _ in 0..100 {
                let page = read(conn, project, session, after.as_deref(), limit, NOW)
                    .await
                    .unwrap();
                events.extend(page.events);
                if !page.has_more {
                    return (events, page.cursor);
                }
                after = Some(page.cursor);
            }
            panic!("the pages did not end");
        }

        #[tokio::test]
        #[ignore = "needs the database: set DATABASE_URL"]
        async fn a_session_reads_back_its_tree_and_a_cursor_skips_nothing() {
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
            let mut opened = Vec::new();
            for key in ["k", "other"] {
                let session = external_sessions::open(&sessions, &binding, key)
                    .await
                    .unwrap();
                opened.push(session.id.parse::<Uuid>().unwrap());
            }
            let (parent, other) = (opened[0], opened[1]);

            let empty = read(&mut conn, project.id, parent, None, 100, NOW)
                .await
                .unwrap();
            assert_eq!(
                empty.sessions,
                [SessionStatus {
                    source: Source {
                        session_id: parent,
                        parent_session_id: None,
                    },
                    status: Status::Idle,
                }]
            );
            assert!(empty.events.is_empty() && !empty.has_more);

            let child = crate::children::spawn(
                &mut conn,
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
            .id;

            // The parent's run is still under way when the child's, created
            // later, has ended.
            let parents = run_in(&mut conn, parent, LONG_AGO).await;
            row(&mut conn, parents, 0, "input", said("user", "one")).await;
            row(
                &mut conn,
                parents,
                1,
                "environments",
                said("user", "host-1"),
            )
            .await;
            let childs = run_in(&mut conn, child, LONG_AGO + 1).await;
            row(&mut conn, childs, 0, "input", said("user", "two")).await;
            row(&mut conn, childs, 5, KIND_RUN_INTERRUPTED, Value::Null).await;
            complete(&mut conn, childs).await;
            // Another session of the app is not part of this one.
            let elsewhere = run_in(&mut conn, other, LONG_AGO).await;
            row(&mut conn, elsewhere, 0, "input", said("user", "elsewhere")).await;

            let page = read(&mut conn, project.id, parent, None, 100, NOW)
                .await
                .unwrap();
            assert_eq!(
                page.sessions
                    .iter()
                    .map(|found| (
                        found.source.session_id,
                        found.source.parent_session_id,
                        found.status
                    ))
                    .collect::<Vec<_>>(),
                [
                    (parent, None, Status::Running),
                    (child, Some(parent), Status::Stopped),
                ]
            );
            assert_eq!(page.events.len(), 3, "{:?}", page.events);
            // As the stream would have sent it, id and all.
            let live = from_run(
                page.sessions[1].source,
                childs,
                0,
                "input",
                &said("user", "two"),
            );
            assert_eq!(Some(&page.events[1]), live.as_ref());

            // One row a page: the dropped row makes an empty page that still
            // has more, and the pages add up to the same events.
            let (paged, cursor) = drain(&mut conn, project.id, parent, None, 1).await;
            assert_eq!(paged, page.events);

            // The parent's run writes behind the child's rows, which have
            // been read. Coming back with the cursor still finds it.
            row(&mut conn, parents, 2, "message", said("assistant", "late")).await;
            row(&mut conn, parents, 3, KIND_RUN_END, Value::Null).await;
            let (again, _) = drain(&mut conn, project.id, parent, Some(cursor), 1).await;
            assert!(
                texts(&again).iter().any(|text| text.contains("late")),
                "{again:?}"
            );
            // The terminal row says the run ended before its stamp does.
            let ended = read(&mut conn, project.id, parent, None, 100, NOW)
                .await
                .unwrap();
            assert_eq!(ended.sessions[0].status, Status::Finished);

            // The same when the run completes between two pages of a read
            // that already passed it.
            complete(&mut conn, parents).await;
            let next = run_in(&mut conn, parent, LONG_AGO + 2).await;
            row(&mut conn, next, 0, "input", said("user", "three")).await;
            let last = run_in(&mut conn, child, LONG_AGO + 3).await;
            row(&mut conn, last, 0, "input", said("user", "four")).await;
            row(&mut conn, last, 1, KIND_RUN_END, Value::Null).await;
            complete(&mut conn, last).await;
            // Eight rows reach into the last run, past the incomplete one.
            let first = read(&mut conn, project.id, parent, None, 8, NOW)
                .await
                .unwrap();
            assert!(first.has_more);
            row(&mut conn, next, 1, "message", said("assistant", "behind")).await;
            complete(&mut conn, next).await;
            let (rest, cursor) =
                drain(&mut conn, project.id, parent, Some(first.cursor), 100).await;
            assert!(!texts(&rest).iter().any(|text| text.contains("behind")));
            let (again, cursor) = drain(&mut conn, project.id, parent, Some(cursor), 100).await;
            assert!(
                texts(&again).iter().any(|text| text.contains("behind")),
                "{again:?}"
            );

            // With every run complete and settled, the cursor moves past
            // them all.
            let (_, cursor) = drain(&mut conn, project.id, parent, Some(cursor), 100).await;
            let (nothing, _) = drain(&mut conn, project.id, parent, Some(cursor), 100).await;
            assert!(nothing.is_empty(), "{nothing:?}");
            // A run completed but only just created is read again.
            let recent = read(&mut conn, project.id, parent, None, 100, LONG_AGO + 4)
                .await
                .unwrap()
                .cursor;
            let (repeated, _) = drain(&mut conn, project.id, parent, Some(recent), 100).await;
            assert!(!repeated.is_empty());

            // Completed with no terminal row: the terminal was never written.
            let lost = read(&mut conn, project.id, parent, None, 100, NOW)
                .await
                .unwrap();
            assert_eq!(lost.sessions[0].status, Status::Failed);

            let error = read(&mut conn, project.id, parent, Some("nope"), 100, NOW)
                .await
                .unwrap_err();
            assert!(
                matches!(
                    error,
                    AppError::Coded {
                        code: "invalid_cursor",
                        ..
                    }
                ),
                "{error:?}"
            );

            diesel::sql_query(
                "DELETE FROM session WHERE project_id IN \
                 (SELECT id FROM project WHERE owner_id = $1)",
            )
            .bind::<SqlUuid, _>(owner)
            .execute(&mut conn)
            .await
            .unwrap();
            forget(&mut conn, &[owner]).await;
        }
    }
}
