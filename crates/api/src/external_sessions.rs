//! The session calls of the external API: an app opens a session of its
//! managed project by key, sends messages into it and archives it.
//!
//! These are the calls a plugin daemon makes on its binding, on the same path
//! ([`Sessions`]), with the app's integration binding as the opener. So the
//! same rules hold: a key is get-or-create, a dedupe id makes a resend a
//! no-op, archiving is soft and idempotent, and the binding's limits (live
//! sessions, runs at once, messages a minute, each held to the operator's
//! ceilings) bound what an app can spend of the user's credentials.
//!
//! What differs from a daemon:
//!
//! - The sessions live in the managed project's memberless workspace, so the
//!   user never sees them ([`Sessions::open`] places them).
//! - The app names the model with each message, and the run uses it.
//! - A message is attributed to the app ([`Origin::integration`]), and its
//!   dedupe ids are kept apart from any plugin's.
//! - The only answer for a project or session the app cannot reach is 404,
//!   whoever's it is.

use axum::http::StatusCode;
use diesel_async::AsyncPgConnection;
use plugin::Message;
use plugin::daemon::{Envelope, SendError, SessionError, SessionRef, check_send};
use uuid::Uuid;

use crate::error::{ApiResult, AppError};
use crate::inbox::{self, Dedupe, Said};
use crate::managed;
use crate::model_choice::Chosen;
use crate::plugins::daemon::BindingKey;
use crate::plugins::daemon::sessions::Sessions;
use crate::said::Origin;

/// The integration binding of `project`, which must be the live project
/// `client_id` manages for `owner`. Any other project, whoever's it is, is
/// [`AppError::NotFound`].
pub async fn binding(
    conn: &mut AsyncPgConnection,
    owner: Uuid,
    client_id: &str,
    project: Uuid,
) -> ApiResult<BindingKey> {
    match managed::live(conn, owner, client_id).await? {
        Some(found) if found.id == project => Ok(BindingKey::new(
            project,
            managed::integration_type(client_id),
        )),
        _ => Err(AppError::NotFound),
    }
}

fn coded(status: StatusCode, code: &'static str, message: &str) -> AppError {
    AppError::Coded {
        status,
        code,
        message: message.to_owned(),
        details: None,
    }
}

fn session_error(error: SessionError) -> AppError {
    match error {
        // Not this app's session, or not there: the same answer, so an app
        // cannot tell another's sessions from ones that do not exist.
        SessionError::NotFound | SessionError::NotOwned | SessionError::Gone => AppError::NotFound,
        SessionError::Limit => coded(
            StatusCode::TOO_MANY_REQUESTS,
            "session_limit",
            "this app holds as many live sessions as it may; archive one first",
        ),
        SessionError::InvalidKey => coded(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_key",
            "a key is 1 to 128 bytes of printable ASCII",
        ),
        SessionError::Unavailable => {
            AppError::ServiceUnavailable("the session could not be reached; try again".to_owned())
        }
    }
}

fn send_error(error: SendError) -> AppError {
    match error {
        SendError::NotFound | SendError::NotOwned | SendError::Gone => AppError::NotFound,
        SendError::Archived => coded(
            StatusCode::CONFLICT,
            "session_archived",
            "the session is archived; open its key again for a new one",
        ),
        SendError::Busy => coded(
            StatusCode::TOO_MANY_REQUESTS,
            "busy",
            "too many messages wait on this session, or this app sent too many this minute; \
             send again later, with the same dedupe id",
        ),
        SendError::Empty => coded(
            StatusCode::UNPROCESSABLE_ENTITY,
            "empty_message",
            "the message is empty",
        ),
        SendError::TooLarge | SendError::RoleRefused => coded(
            StatusCode::UNPROCESSABLE_ENTITY,
            "message_too_large",
            "the message is over 8 KiB, or its dedupe id is not 1 to 128 bytes of printable ASCII",
        ),
        SendError::Unavailable => AppError::ServiceUnavailable(
            "the message was not accepted; send it again, with the same dedupe id".to_owned(),
        ),
    }
}

/// Get-or-create the session `key` names in `binding`'s project.
pub async fn open(sessions: &Sessions, binding: &BindingKey, key: &str) -> ApiResult<SessionRef> {
    sessions
        .open(binding, key, None)
        .await
        .map_err(session_error)
}

/// The app's client id: what follows `integration:` in its binding's type.
fn client_of(binding: &BindingKey) -> &str {
    binding
        .plugin
        .strip_prefix("integration:")
        .unwrap_or(&binding.plugin)
}

/// Accepts `text` for `session`, which `binding` must have opened, to run on
/// `model`. Returns once it is written; `false` when `dedupe` was already
/// recorded and nothing changed.
pub async fn send(
    sessions: &Sessions,
    binding: &BindingKey,
    session: Uuid,
    text: &str,
    dedupe: Option<&str>,
    model: &Chosen,
) -> ApiResult<bool> {
    let envelope = Envelope::from(Message::user(text));
    check_send(&envelope, dedupe).map_err(send_error)?;
    let said = Said {
        text: envelope.message.text(),
        origin: Origin::integration(client_of(binding)),
    };
    let dedupe = dedupe.map(|id| Dedupe {
        scope: inbox::INTEGRATION,
        id,
    });
    let thinking = model.thinking.map(|thinking| thinking.as_str());
    sessions
        .deliver(
            binding,
            session,
            said,
            dedupe,
            Some((model.alias.as_str(), thinking)),
        )
        .await
        .map_err(send_error)
}

/// Refuses `session` unless `binding` opened it. A subagent under one of
/// the app's sessions is not one it opened: it is reached through its
/// parent. An archived session is still the app's, and its stream still
/// carries what its last runs say while they finish.
// The derive expands each field as `field: field`, which clippy flags.
#[allow(clippy::redundant_field_names)]
pub async fn opened(
    conn: &mut AsyncPgConnection,
    binding: &BindingKey,
    session: Uuid,
) -> ApiResult<()> {
    use diesel::OptionalExtension;
    use diesel::sql_types::{Text, Uuid as SqlUuid};
    use diesel_async::RunQueryDsl;

    #[derive(diesel::QueryableByName)]
    struct Found {
        #[diesel(sql_type = diesel::sql_types::Integer)]
        #[allow(dead_code)]
        one: i32,
    }

    let found: Option<Found> = diesel::sql_query(
        "SELECT 1 AS one FROM binding_session \
         WHERE session_id = $1 AND project_id = $2 AND plugin_type = $3",
    )
    .bind::<SqlUuid, _>(session)
    .bind::<SqlUuid, _>(binding.project)
    .bind::<Text, _>(&binding.plugin)
    .get_result(conn)
    .await
    .optional()
    .map_err(|err| AppError::db(err, "external_sessions.opened"))?;
    found.map(|_| ()).ok_or(AppError::NotFound)
}

/// Archives `session`, which `binding` must have opened. Archiving one that
/// is already archived succeeds and changes nothing.
pub async fn archive(sessions: &Sessions, binding: &BindingKey, session: Uuid) -> ApiResult<()> {
    sessions
        .archive(binding, &session.to_string())
        .await
        .map_err(session_error)
}

#[cfg(test)]
// The derive expands each field as `field: field`, which clippy flags.
#[allow(clippy::redundant_field_names)]
mod tests {
    use std::sync::Arc;

    use diesel::sql_types::{Integer, Jsonb, Nullable, Text, Uuid as SqlUuid};
    use diesel_async::RunQueryDsl;
    use serde_json::json;

    use super::*;
    use crate::db::DbPool;
    use crate::inbox::Inbox;
    use crate::inbox::testing::FakeLauncher;
    use crate::managed::tests::{forget, pool, user};
    use crate::models::thinking::ThinkingSelection;
    use crate::plugins::daemon::sessions::Ceilings;
    use crate::plugins::daemon::storage::{Limits, Stores};

    fn sessions(pool: &DbPool, ceilings: Ceilings) -> (Arc<Sessions>, Arc<FakeLauncher>) {
        let inbox = Arc::new(Inbox::new(pool.clone()));
        let launcher = Arc::new(FakeLauncher::default());
        inbox.attach(launcher.clone());
        let sessions = Arc::new(Sessions::new(
            pool.clone(),
            Stores::new(pool.clone(), Limits::default()),
            inbox,
            ceilings,
        ));
        (sessions, launcher)
    }

    fn fast() -> Chosen {
        Chosen {
            alias: "fast".into(),
            thinking: None,
        }
    }

    fn client() -> String {
        format!("app-{}", Uuid::now_v7())
    }

    /// A user, an app's managed project for them, and its binding.
    async fn managed_binding(
        conn: &mut AsyncPgConnection,
        client: &str,
    ) -> (Uuid, managed::ManagedProject, BindingKey) {
        let owner = user(conn).await;
        let project = managed::get_or_create(conn, owner, client).await.unwrap();
        let binding = binding(conn, owner, client, project.id).await.unwrap();
        (owner, project, binding)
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

    #[derive(diesel::QueryableByName)]
    struct Placed {
        #[diesel(sql_type = SqlUuid)]
        workspace_id: Uuid,
        #[diesel(sql_type = Nullable<Text>)]
        model_alias: Option<String>,
        #[diesel(sql_type = Nullable<Text>)]
        thinking_effort: Option<String>,
    }

    async fn placed(conn: &mut AsyncPgConnection, session: &str) -> Placed {
        diesel::sql_query(
            "SELECT workspace_id, model_alias, thinking_effort FROM session WHERE id = $1",
        )
        .bind::<SqlUuid, _>(session.parse::<Uuid>().unwrap())
        .get_result(conn)
        .await
        .unwrap()
    }

    #[tokio::test]
    #[ignore = "needs the database: set DATABASE_URL"]
    async fn open_is_get_or_create_and_the_user_never_sees_the_session() {
        let pool = pool().await;
        let mut conn = pool.get().await.unwrap();
        let (sessions, _) = sessions(&pool, Ceilings::default());
        let client = client();
        let (owner, project, binding) = managed_binding(&mut conn, &client).await;

        let key = "chat/42?x=1#y z";
        let first = open(&sessions, &binding, key).await.unwrap();
        assert!(first.created);
        let again = open(&sessions, &binding, key).await.unwrap();
        assert_eq!(
            (again.id.as_str(), again.created),
            (first.id.as_str(), false)
        );

        // In the managed workspace, which no user route reaches.
        assert_eq!(
            placed(&mut conn, &first.id).await.workspace_id,
            project.workspace_id
        );
        let reached =
            crate::access::authorize_session(&mut conn, owner, first.id.parse().unwrap()).await;
        assert!(matches!(reached, Err(AppError::NotFound)), "{reached:?}");

        let error = open(&sessions, &binding, "").await.unwrap_err();
        assert!(
            matches!(
                error,
                AppError::Coded {
                    code: "invalid_key",
                    ..
                }
            ),
            "{error:?}"
        );
        cleanup(&mut conn, &[owner]).await;
    }

    #[tokio::test]
    #[ignore = "needs the database: set DATABASE_URL"]
    async fn only_the_app_s_own_live_project_and_sessions_answer() {
        let pool = pool().await;
        let mut conn = pool.get().await.unwrap();
        let (sessions, _) = sessions(&pool, Ceilings::default());
        let (app, other_app) = (client(), client());
        let (alice, alices, alices_binding) = managed_binding(&mut conn, &app).await;
        let bob = user(&mut conn).await;
        let bobs = managed::get_or_create(&mut conn, bob, &app).await.unwrap();
        let alices_other = managed::get_or_create(&mut conn, alice, &other_app)
            .await
            .unwrap();

        // Another user's project, another app's, one that does not exist, and
        // the right project named with the wrong app.
        for (owner, client, project) in [
            (alice, &app, bobs.id),
            (bob, &app, alices.id),
            (alice, &app, alices_other.id),
            (alice, &other_app, alices.id),
            (alice, &app, Uuid::now_v7()),
        ] {
            let error = binding(&mut conn, owner, client, project)
                .await
                .unwrap_err();
            assert!(matches!(error, AppError::NotFound), "{error:?}");
        }

        // A session of another app's project, of another user's, or of the
        // user's own, is not one this binding reaches.
        let other_binding = binding(&mut conn, alice, &other_app, alices_other.id)
            .await
            .unwrap();
        let theirs = open(&sessions, &other_binding, "k").await.unwrap().id;
        let bobs_binding = binding(&mut conn, bob, &app, bobs.id).await.unwrap();
        let bobs_session = open(&sessions, &bobs_binding, "k").await.unwrap().id;
        let fixture_like = {
            let personal = crate::access::personal_workspace(&mut conn, alice)
                .await
                .unwrap();
            let id = Uuid::now_v7();
            diesel::insert_into(crate::schema::session::table)
                .values(crate::models::session::NewSession {
                    id,
                    workspace_id: personal.id,
                    title: None,
                    created_at: crate::models::now_epoch(),
                    project_id: Some(alices.id),
                })
                .execute(&mut conn)
                .await
                .unwrap();
            id.to_string()
        };
        for session in [
            &theirs,
            &bobs_session,
            &fixture_like,
            &Uuid::now_v7().to_string(),
        ] {
            let id: Uuid = session.parse().unwrap();
            let error = send(&sessions, &alices_binding, id, "hi", None, &fast())
                .await
                .unwrap_err();
            assert!(matches!(error, AppError::NotFound), "{error:?}");
            let error = archive(&sessions, &alices_binding, id).await.unwrap_err();
            assert!(matches!(error, AppError::NotFound), "{error:?}");
        }

        // A retired project answers for nothing.
        diesel::sql_query("UPDATE project SET retired_at = now() WHERE id = $1")
            .bind::<SqlUuid, _>(alices.id)
            .execute(&mut conn)
            .await
            .unwrap();
        let error = binding(&mut conn, alice, &app, alices.id)
            .await
            .unwrap_err();
        assert!(matches!(error, AppError::NotFound), "{error:?}");
        cleanup(&mut conn, &[alice, bob]).await;
    }

    #[tokio::test]
    #[ignore = "needs the database: set DATABASE_URL"]
    async fn a_message_runs_on_the_named_model_as_the_app_and_a_replay_does_nothing() {
        let pool = pool().await;
        let mut conn = pool.get().await.unwrap();
        let (sessions, launcher) = sessions(&pool, Ceilings::default());
        let client = client();
        let (owner, _, binding) = managed_binding(&mut conn, &client).await;
        let session = open(&sessions, &binding, "k").await.unwrap().id;
        let id: Uuid = session.parse().unwrap();

        let deep = Chosen {
            alias: "deep".into(),
            thinking: Some(ThinkingSelection::Effort(llm::Effort::High)),
        };
        assert!(
            send(&sessions, &binding, id, "hello", Some("m1"), &deep)
                .await
                .unwrap()
        );
        let row = placed(&mut conn, &session).await;
        assert_eq!(
            (row.model_alias.as_deref(), row.thinking_effort.as_deref()),
            (Some("deep"), Some("high"))
        );
        assert_eq!(launcher.launched(), [(id, "hello".to_owned())]);
        assert_eq!(
            launcher.said.lock().unwrap()[0].origin,
            Origin::integration(&client)
        );

        // The same dedupe id again: accepted, and nothing changes, not even
        // the model.
        launcher.end(id);
        assert!(
            !send(&sessions, &binding, id, "hello", Some("m1"), &fast())
                .await
                .unwrap()
        );
        assert_eq!(launcher.launched().len(), 1);
        assert_eq!(
            placed(&mut conn, &session).await.model_alias.as_deref(),
            Some("deep")
        );

        // A new message names a new model.
        assert!(
            send(&sessions, &binding, id, "again", Some("m2"), &fast())
                .await
                .unwrap()
        );
        let row = placed(&mut conn, &session).await;
        assert_eq!(
            (row.model_alias.as_deref(), row.thinking_effort),
            (Some("fast"), None)
        );
        assert_eq!(launcher.launched().len(), 2);

        let error = send(&sessions, &binding, id, " ", None, &fast())
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                AppError::Coded {
                    code: "empty_message",
                    ..
                }
            ),
            "{error:?}"
        );
        cleanup(&mut conn, &[owner]).await;
    }

    #[tokio::test]
    #[ignore = "needs the database: set DATABASE_URL"]
    async fn archive_is_idempotent_and_the_key_moves_on() {
        let pool = pool().await;
        let mut conn = pool.get().await.unwrap();
        let (sessions, _) = sessions(&pool, Ceilings::default());
        let client = client();
        let (owner, _, binding) = managed_binding(&mut conn, &client).await;
        let old: Uuid = open(&sessions, &binding, "k")
            .await
            .unwrap()
            .id
            .parse()
            .unwrap();

        archive(&sessions, &binding, old).await.unwrap();
        archive(&sessions, &binding, old).await.unwrap();
        let error = send(&sessions, &binding, old, "late", None, &fast())
            .await
            .unwrap_err();
        assert!(
            matches!(&error, AppError::Coded { status, code: "session_archived", .. } if *status == StatusCode::CONFLICT),
            "{error:?}"
        );
        let new = open(&sessions, &binding, "k").await.unwrap();
        assert!(new.created);
        assert_ne!(new.id, old.to_string());
        cleanup(&mut conn, &[owner]).await;
    }

    #[tokio::test]
    #[ignore = "needs the database: set DATABASE_URL"]
    async fn the_binding_s_limits_and_the_ceilings_hold() {
        let pool = pool().await;
        let mut conn = pool.get().await.unwrap();
        // The operator allows two messages a minute; the binding sets two
        // live sessions of its own.
        let (sessions, _) = sessions(
            &pool,
            Ceilings {
                messages_per_minute: Some(2),
                ..Ceilings::default()
            },
        );
        let client = client();
        let (owner, project, binding) = managed_binding(&mut conn, &client).await;
        diesel::sql_query(
            "UPDATE project_binding SET max_sessions = $3 \
             WHERE project_id = $1 AND plugin_type = $2",
        )
        .bind::<SqlUuid, _>(project.id)
        .bind::<Text, _>(&binding.plugin)
        .bind::<Nullable<Integer>, _>(Some(2))
        .execute(&mut conn)
        .await
        .unwrap();

        let one: Uuid = open(&sessions, &binding, "1")
            .await
            .unwrap()
            .id
            .parse()
            .unwrap();
        open(&sessions, &binding, "2").await.unwrap();
        let error = open(&sessions, &binding, "3").await.unwrap_err();
        assert!(
            matches!(&error, AppError::Coded { status, code: "session_limit", .. } if *status == StatusCode::TOO_MANY_REQUESTS),
            "{error:?}"
        );

        send(&sessions, &binding, one, "a", None, &fast())
            .await
            .unwrap();
        send(&sessions, &binding, one, "b", None, &fast())
            .await
            .unwrap();
        let error = send(&sessions, &binding, one, "c", None, &fast())
            .await
            .unwrap_err();
        assert!(
            matches!(&error, AppError::Coded { status, code: "busy", .. } if *status == StatusCode::TOO_MANY_REQUESTS),
            "{error:?}"
        );
        cleanup(&mut conn, &[owner]).await;
    }

    #[tokio::test]
    #[ignore = "needs the database: set DATABASE_URL"]
    async fn a_model_the_user_does_not_have_is_refused_before_anything_is_sent() {
        let pool = pool().await;
        let mut conn = pool.get().await.unwrap();
        let client = client();
        let (owner, _, _) = managed_binding(&mut conn, &client).await;
        diesel::sql_query(
            "INSERT INTO models (id, user_id, alias, base_url, wire, wire_id, params) \
             VALUES ($1, $2, 'fast', 'https://example.invalid', 'openai', 'w', $3)",
        )
        .bind::<SqlUuid, _>(Uuid::now_v7())
        .bind::<SqlUuid, _>(owner)
        .bind::<Jsonb, _>(json!({}))
        .execute(&mut conn)
        .await
        .unwrap();

        let choice = |model: &str| crate::model_choice::ModelChoice {
            model: model.to_owned(),
            effort: None,
        };
        let error = crate::model_choice::check(&mut conn, owner, &choice("slow"))
            .await
            .unwrap_err();
        assert!(
            matches!(&error, AppError::Coded { status, code: "unknown_model", .. } if *status == StatusCode::UNPROCESSABLE_ENTITY),
            "{error:?}"
        );
        assert_eq!(
            crate::model_choice::check(&mut conn, owner, &choice("fast"))
                .await
                .unwrap(),
            fast()
        );
        diesel::sql_query("DELETE FROM models WHERE user_id = $1")
            .bind::<SqlUuid, _>(owner)
            .execute(&mut conn)
            .await
            .unwrap();
        cleanup(&mut conn, &[owner]).await;
    }
}
