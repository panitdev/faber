//! Projects, their plugin bindings, and the plugin types this server hosts.
//!
//! | Method | Path | |
//! |---|---|---|
//! | `GET`, `POST` | `/api/projects` | `POST { name, description? }` returns the project with default bindings |
//! | `GET`, `PATCH`, `DELETE` | `/api/projects/{id}` | `PATCH` changes name and description only |
//! | `GET` | `/api/plugin-types` | Registered types with their manifests |
//! | `PUT` | `/api/projects/{id}/plugins/{type}` | Bind, or replace the config, version, `model` or `thinking_effort`; `config-error`s on refusal |
//! | `PATCH` | `/api/projects/{id}/plugins/{type}` | `{ enabled }` |
//! | `DELETE` | `/api/projects/{id}/plugins/{type}` | 409 while another binding imports what it provides |
//! | `GET`, `POST` | `/api/projects/{id}/sessions` | Sessions in the project; `opened_by` names a plugin that opened one |
//! | `GET`, `POST` | `/api/projects/{id}/agents` | The project's agent definitions; see `agent_definitions` |
//! | `GET` | `/api/projects/{id}/plugins/{type}/daemon` | The binding's daemon status and storage use |
//! | `POST` | `/api/projects/{id}/plugins/{type}/daemon/retry` | Restarts a degraded daemon |
//! | `GET` | `/api/projects/{id}/plugin-storage` | Every plugin store in the project, bound or not |
//! | `DELETE` | `/api/projects/{id}/plugin-storage/{type}` | Purges an unbound plugin's store; 409 while bound |
//!
//! Every write takes `If-Match: <rev>` and answers 409 when it does not match;
//! every project response carries the current `rev` and an `ETag` of it.
//! Bind-time refusals reach the user here and never the model.

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, put},
};
use chrono::{DateTime, Utc};
use diesel::{ExpressionMethods, OptionalExtension, QueryDsl, SelectableHelper};
use diesel_async::{
    AsyncConnection, AsyncPgConnection, RunQueryDsl, scoped_futures::ScopedFutureExt,
};
use plugin::{BindError, Manifest};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::{
    access::personal_workspace,
    auth::AuthUser,
    error::{ApiResult, AppError},
    models::{
        now_epoch,
        project::{NewProject, Project, ProjectBinding},
        session::{NewSession, Session},
        thread::{NewThread, Thread},
    },
    plugins::environments::mounts::drop_plugin,
    routes::{
        clamp_limit,
        sessions::{CreatedSessionResponse, session_response, validate_title},
        threads::thread_response,
    },
    schema::{project, project_binding, session, thread},
    state::AppState,
};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/projects", get(list).post(create))
        .route(
            "/api/projects/{id}",
            get(get_project).patch(update).delete(remove),
        )
        .route("/api/plugin-types", get(plugin_types))
        .route(
            "/api/projects/{id}/plugins/{plugin_type}",
            put(bind).patch(set_enabled).delete(unbind),
        )
        .route(
            "/api/projects/{id}/sessions",
            get(list_sessions).post(create_session),
        )
        .route(
            "/api/projects/{id}/plugins/{plugin_type}/daemon",
            get(daemon_status),
        )
        .route(
            "/api/projects/{id}/plugins/{plugin_type}/daemon/retry",
            axum::routing::post(daemon_retry),
        )
        .route("/api/projects/{id}/plugin-storage", get(list_storage))
        .route(
            "/api/projects/{id}/plugin-storage/{plugin_type}",
            axum::routing::delete(purge_storage),
        )
}

const MAX_NAME_CHARS: usize = 120;
const MAX_DESCRIPTION_CHARS: usize = 4000;

// ---------------------------------------------------------------------------
// Responses
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct ProjectResponse {
    id: Uuid,
    name: String,
    description: String,
    owner_id: Uuid,
    rev: i64,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    /// In creation order, which is tool, notice and head order.
    bindings: Vec<BindingResponse>,
    /// The owner's limits on the agents the project's sessions spawn; `null`
    /// is the operator's ceiling.
    agent_limits: AgentLimits,
}

#[derive(Serialize)]
struct AgentLimits {
    /// Runs of spawned sessions at once.
    runs: Option<i32>,
    /// Open sessions one session may have spawned.
    children: Option<i32>,
}

#[derive(Serialize)]
struct BindingResponse {
    #[serde(rename = "type")]
    plugin_type: String,
    version: String,
    config_version: i32,
    config: Value,
    enabled: bool,
    created_at: DateTime<Utc>,
    /// The model alias sessions this binding opens run on; `null` until the
    /// owner picks one.
    model: Option<String>,
    thinking_effort: Option<String>,
    /// The owner's limits on what this binding may start; `null` is no limit
    /// beyond the operator's ceiling, if one is set.
    limits: BindingLimits,
    /// The plugins sessions this binding opens may use besides itself;
    /// `null` is all of them.
    session_plugins: Option<Vec<String>>,
}

#[derive(Serialize)]
struct BindingLimits {
    sessions: Option<i32>,
    runs: Option<i32>,
    messages_per_minute: Option<i32>,
}

fn binding_response(row: &ProjectBinding) -> BindingResponse {
    BindingResponse {
        plugin_type: row.plugin_type.clone(),
        version: row.version.clone(),
        config_version: row.config_version,
        config: row.config.clone(),
        enabled: row.enabled,
        created_at: row.created_at,
        model: row.model_alias.clone(),
        thinking_effort: row.thinking_effort.clone(),
        limits: BindingLimits {
            sessions: row.max_sessions,
            runs: row.max_runs,
            messages_per_minute: row.messages_per_minute,
        },
        session_plugins: row.session_plugins.clone(),
    }
}

/// The project, with an `ETag` a client sends back as `If-Match`.
fn project_reply(status: StatusCode, found: &Project, bindings: &[ProjectBinding]) -> Response {
    let body = ProjectResponse {
        id: found.id,
        name: found.name.clone(),
        description: found.description.clone(),
        owner_id: found.owner_id,
        rev: found.rev,
        created_at: found.created_at,
        updated_at: found.updated_at,
        bindings: bindings.iter().map(binding_response).collect(),
        agent_limits: AgentLimits {
            runs: found.max_agent_runs,
            children: found.max_session_agents,
        },
    };
    let mut response = (status, Json(body)).into_response();
    if let Ok(etag) = HeaderValue::from_str(&format!("\"{}\"", found.rev)) {
        response.headers_mut().insert(header::ETAG, etag);
    }
    response
}

// ---------------------------------------------------------------------------
// Shared steps
// ---------------------------------------------------------------------------

/// The caller's project, or 404 — whether someone else's project exists is
/// not the caller's business.
///
/// A project an app manages for the caller is not one of theirs here: the
/// app holds it, and the user has no view of it, so it answers 404 exactly
/// as someone else's does. Every `/api/projects*` route finds its project
/// through this, [`locked`] or [`listed`].
pub(super) async fn owned(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
    id: Uuid,
) -> ApiResult<Project> {
    project::table
        .filter(project::id.eq(id))
        .filter(project::owner_id.eq(user_id))
        .filter(project::managed_by_client.is_null())
        .select(Project::as_select())
        .first(conn)
        .await
        .optional()
        .map_err(|err| AppError::db(err, "projects.owned"))?
        .ok_or(AppError::NotFound)
}

/// [`owned`], locked for the rest of the transaction, with `If-Match`
/// checked against it.
async fn locked(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
    id: Uuid,
    expected: Option<i64>,
) -> ApiResult<Project> {
    let found: Project = project::table
        .filter(project::id.eq(id))
        .filter(project::owner_id.eq(user_id))
        .filter(project::managed_by_client.is_null())
        .for_update()
        .select(Project::as_select())
        .first(conn)
        .await
        .optional()
        .map_err(|err| AppError::db(err, "projects.locked"))?
        .ok_or(AppError::NotFound)?;
    if let Some(expected) = expected
        && expected != found.rev
    {
        return Err(AppError::Coded {
            status: StatusCode::CONFLICT,
            code: "rev-mismatch",
            message: format!(
                "the project is at rev {}, not {expected}; reload it and try again",
                found.rev
            ),
            details: None,
        });
    }
    Ok(found)
}

/// `If-Match: <rev>`, with or without quotes. Absent is no precondition.
fn if_match(headers: &HeaderMap) -> ApiResult<Option<i64>> {
    let Some(value) = headers.get(header::IF_MATCH) else {
        return Ok(None);
    };
    let text = value
        .to_str()
        .map_err(|_| AppError::BadRequest("If-Match is not text".into()))?
        .trim()
        .trim_start_matches("W/")
        .trim_matches('"');
    text.parse()
        .map(Some)
        .map_err(|_| AppError::BadRequest("If-Match must be the project's rev".into()))
}

/// Bumps `rev` and `updated_at` after a change.
async fn touch(conn: &mut AsyncPgConnection, id: Uuid) -> ApiResult<Project> {
    diesel::update(project::table.filter(project::id.eq(id)))
        .set((
            project::rev.eq(project::rev + 1),
            project::updated_at.eq(diesel::dsl::now),
        ))
        .returning(Project::as_returning())
        .get_result(conn)
        .await
        .map_err(|err| AppError::db(err, "projects.touch"))
}

async fn bindings_of(conn: &mut AsyncPgConnection, id: Uuid) -> ApiResult<Vec<ProjectBinding>> {
    project_binding::table
        .filter(project_binding::project_id.eq(id))
        .order((
            project_binding::created_at.asc(),
            project_binding::plugin_type.asc(),
        ))
        .select(ProjectBinding::as_select())
        .load(conn)
        .await
        .map_err(|err| AppError::db(err, "projects.bindings"))
}

/// A name in use for this owner is a conflict, not a server error.
fn name_taken(err: diesel::result::Error, context: &'static str) -> AppError {
    match err {
        diesel::result::Error::DatabaseError(
            diesel::result::DatabaseErrorKind::UniqueViolation,
            _,
        ) => AppError::Coded {
            status: StatusCode::CONFLICT,
            code: "name-taken",
            message: "you already have a project with that name".into(),
            details: None,
        },
        other => AppError::db(other, context),
    }
}

fn check_name(name: &str) -> ApiResult<()> {
    if name.is_empty() {
        return Err(AppError::BadRequest("name cannot be empty".into()));
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(AppError::BadRequest(format!(
            "name must be {MAX_NAME_CHARS} characters or fewer"
        )));
    }
    Ok(())
}

fn check_description(description: &str) -> ApiResult<()> {
    if description.chars().count() > MAX_DESCRIPTION_CHARS {
        return Err(AppError::BadRequest(format!(
            "description must be {MAX_DESCRIPTION_CHARS} characters or fewer"
        )));
    }
    Ok(())
}

/// Refuses an Environments config that names an environment the project's
/// owner does not have. `owner` is the caller: only the owner writes a
/// project's config. An id that is someone else's and one that does not
/// exist read the same, so the refusal tells nothing about other users.
async fn owned_environments(
    conn: &mut diesel_async::AsyncPgConnection,
    owner: Uuid,
    config: &Value,
) -> ApiResult<()> {
    let Ok(config) = crate::plugins::environments::config::EnvironmentsConfig::parse(config) else {
        // `validate` already accepted it; nothing here to check.
        return Ok(());
    };
    let named: Vec<(usize, Uuid)> = config
        .environments
        .iter()
        .enumerate()
        .filter_map(|(i, entry)| entry.environment_id.map(|id| (i, id)))
        .collect();
    if named.is_empty() {
        return Ok(());
    }
    let ids: Vec<Uuid> = named.iter().map(|(_, id)| *id).collect();
    let found: Vec<Uuid> = crate::environments::registered(conn, owner, &ids)
        .await?
        .iter()
        .map(crate::environments::Registered::id)
        .collect();
    let errors: Vec<plugin::ConfigError> = named
        .iter()
        .filter(|(_, id)| !found.contains(id))
        .map(|(i, _)| {
            plugin::ConfigError::new(
                format!("/environments/{i}/environmentId"),
                "not one of your registered environments",
            )
        })
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(bind_error(BindError::ConfigInvalid(errors)))
    }
}

/// A bind-time refusal, as the user sees it.
fn bind_error(error: BindError) -> AppError {
    let code = error.code();
    match error {
        BindError::UnknownType(_) | BindError::UnknownVersion { .. } => AppError::Coded {
            status: StatusCode::NOT_FOUND,
            code,
            message: error.to_string(),
            details: None,
        },
        BindError::ConfigInvalid(errors) => AppError::Coded {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            code,
            message: "the plugin refused this config".into(),
            details: serde_json::to_value(errors).ok(),
        },
        BindError::LinkRefused(_)
        | BindError::DependencyCycle(_)
        | BindError::DuplicateProvider { .. } => AppError::Coded {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            code,
            message: error.to_string(),
            details: None,
        },
        BindError::StillImported(_) => AppError::Coded {
            status: StatusCode::CONFLICT,
            code,
            message: format!("this plugin is {error}; unbind those first"),
            details: None,
        },
    }
}

// ---------------------------------------------------------------------------
// Projects
// ---------------------------------------------------------------------------

/// The caller's projects, most recently changed first. Those an app manages
/// for them are left out, as [`owned`] leaves them out.
async fn listed(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
    limit: i64,
) -> ApiResult<Vec<Project>> {
    project::table
        .filter(project::owner_id.eq(user_id))
        .filter(project::managed_by_client.is_null())
        .order(project::updated_at.desc())
        .limit(limit)
        .select(Project::as_select())
        .load(conn)
        .await
        .map_err(|err| AppError::db(err, "projects.list"))
}

#[derive(Deserialize)]
struct ListQuery {
    limit: Option<i64>,
}

async fn list(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Query(query): Query<ListQuery>,
) -> ApiResult<Json<Vec<ProjectResponse>>> {
    let mut conn = state.db.get().await?;
    let projects = listed(&mut conn, user.id, clamp_limit(query.limit)).await?;

    let ids: Vec<Uuid> = projects.iter().map(|found| found.id).collect();
    let mut rows: Vec<ProjectBinding> = project_binding::table
        .filter(project_binding::project_id.eq_any(&ids))
        .order((
            project_binding::created_at.asc(),
            project_binding::plugin_type.asc(),
        ))
        .select(ProjectBinding::as_select())
        .load(&mut conn)
        .await
        .map_err(|err| AppError::db(err, "projects.list.bindings"))?;

    Ok(Json(
        projects
            .into_iter()
            .map(|found| {
                let (mine, rest): (Vec<_>, Vec<_>) =
                    rows.drain(..).partition(|row| row.project_id == found.id);
                rows = rest;
                ProjectResponse {
                    id: found.id,
                    name: found.name,
                    description: found.description,
                    owner_id: found.owner_id,
                    rev: found.rev,
                    created_at: found.created_at,
                    updated_at: found.updated_at,
                    bindings: mine.iter().map(binding_response).collect(),
                    agent_limits: AgentLimits {
                        runs: found.max_agent_runs,
                        children: found.max_session_agents,
                    },
                }
            })
            .collect(),
    ))
}

#[derive(Deserialize)]
struct CreateRequest {
    name: String,
    #[serde(default)]
    description: Option<String>,
}

/// A new project gets every built-in plugin bound with its default config.
async fn create(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Json(input): Json<CreateRequest>,
) -> ApiResult<Response> {
    let name = input.name.trim().to_owned();
    check_name(&name)?;
    let description = input.description.unwrap_or_default().trim().to_owned();
    check_description(&description)?;

    let registry = std::sync::Arc::clone(&state.plugins.registry);
    let mut conn = state.db.get().await?;
    let (created, bindings) = conn
        .transaction::<_, AppError, _>(|conn| {
            async move {
                let id = Uuid::now_v7();
                diesel::insert_into(project::table)
                    .values(&NewProject {
                        id,
                        owner_id: user.id,
                        name: &name,
                        description: &description,
                    })
                    .execute(conn)
                    .await
                    .map_err(|err| name_taken(err, "projects.create"))?;

                // One statement per binding, so each gets its own
                // `clock_timestamp()` and the registry's order is kept.
                for default in registry.defaults() {
                    let manifest = default.manifest();
                    let prepared = plugin::bind::prepare(
                        &registry,
                        &manifest.id,
                        Some(&manifest.version),
                        manifest.config.default.clone(),
                        None,
                    )
                    .map_err(bind_error)?;
                    insert_binding(conn, id, &manifest.id, &prepared).await?;
                }

                let created = owned(conn, user.id, id).await?;
                let bindings = bindings_of(conn, id).await?;
                Ok((created, bindings))
            }
            .scope_boxed()
        })
        .await?;

    Ok(project_reply(StatusCode::CREATED, &created, &bindings))
}

async fn insert_binding(
    conn: &mut AsyncPgConnection,
    project_id: Uuid,
    plugin_type: &str,
    prepared: &plugin::Prepared,
) -> ApiResult<()> {
    diesel::insert_into(project_binding::table)
        .values((
            project_binding::project_id.eq(project_id),
            project_binding::plugin_type.eq(plugin_type),
            project_binding::version.eq(&prepared.version),
            project_binding::config_version.eq(prepared.config_version as i32),
            project_binding::config.eq(&prepared.config),
            project_binding::enabled.eq(true),
        ))
        .execute(conn)
        .await
        .map_err(|err| AppError::db(err, "projects.bind.insert"))?;
    Ok(())
}

async fn get_project(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<Uuid>,
) -> ApiResult<Response> {
    let mut conn = state.db.get().await?;
    let found = owned(&mut conn, user.id, id).await?;
    let bindings = bindings_of(&mut conn, id).await?;
    Ok(project_reply(StatusCode::OK, &found, &bindings))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateRequest {
    name: Option<String>,
    description: Option<String>,
    agent_limits: Option<AgentLimitsRequest>,
}

/// Absent keeps a limit; `null` is the operator's ceiling.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentLimitsRequest {
    #[serde(default, deserialize_with = "super::deserialize_optional_field")]
    runs: Option<Option<i32>>,
    #[serde(default, deserialize_with = "super::deserialize_optional_field")]
    children: Option<Option<i32>>,
}

/// Name, description and agent limits; bindings have their own routes.
async fn update(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Json(input): Json<UpdateRequest>,
) -> ApiResult<Response> {
    let expected = if_match(&headers)?;
    let name = input.name.map(|name| name.trim().to_owned());
    if let Some(name) = &name {
        check_name(name)?;
    }
    let description = input.description.map(|text| text.trim().to_owned());
    if let Some(description) = &description {
        check_description(description)?;
    }
    let agent_limits = input.agent_limits;
    if let Some(limits) = &agent_limits {
        for (name, value) in [("runs", limits.runs), ("children", limits.children)] {
            if let Some(Some(value)) = value
                && value < 1
            {
                return Err(AppError::BadRequest(format!(
                    "agent_limits.{name} must be at least 1, or null for the ceiling"
                )));
            }
        }
    }

    let mut conn = state.db.get().await?;
    let (updated, bindings) = conn
        .transaction::<_, AppError, _>(|conn| {
            async move {
                locked(conn, user.id, id, expected).await?;
                if let Some(name) = &name {
                    diesel::update(project::table.filter(project::id.eq(id)))
                        .set(project::name.eq(name))
                        .execute(conn)
                        .await
                        .map_err(|err| name_taken(err, "projects.update.name"))?;
                }
                if let Some(description) = &description {
                    diesel::update(project::table.filter(project::id.eq(id)))
                        .set(project::description.eq(description))
                        .execute(conn)
                        .await
                        .map_err(|err| AppError::db(err, "projects.update.description"))?;
                }
                if let Some(limits) = &agent_limits {
                    if let Some(runs) = limits.runs {
                        diesel::update(project::table.filter(project::id.eq(id)))
                            .set(project::max_agent_runs.eq(runs))
                            .execute(conn)
                            .await
                            .map_err(|err| AppError::db(err, "projects.update.agent_runs"))?;
                    }
                    if let Some(children) = limits.children {
                        diesel::update(project::table.filter(project::id.eq(id)))
                            .set(project::max_session_agents.eq(children))
                            .execute(conn)
                            .await
                            .map_err(|err| AppError::db(err, "projects.update.agent_children"))?;
                    }
                }
                let updated = touch(conn, id).await?;
                let bindings = bindings_of(conn, id).await?;
                Ok((updated, bindings))
            }
            .scope_boxed()
        })
        .await?;

    Ok(project_reply(StatusCode::OK, &updated, &bindings))
}

/// Deletes the project, its bindings, and by cascade every session in it.
async fn remove(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> ApiResult<StatusCode> {
    let expected = if_match(&headers)?;
    let mut conn = state.db.get().await?;
    let sessions: Vec<Uuid> = conn
        .transaction::<_, AppError, _>(|conn| {
            async move {
                locked(conn, user.id, id, expected).await?;
                let sessions = session::table
                    .filter(session::project_id.eq(id))
                    .select(session::id)
                    .load(conn)
                    .await
                    .map_err(|err| AppError::db(err, "projects.delete.sessions"))?;
                diesel::delete(project::table.filter(project::id.eq(id)))
                    .execute(conn)
                    .await
                    .map_err(|err| AppError::db(err, "projects.delete"))?;
                Ok(sessions)
            }
            .scope_boxed()
        })
        .await?;
    // The cascade took the sessions; their scratches go with them.
    for session in sessions {
        state.plugins.session_deleted(session).await;
    }
    state.plugins.refresh_daemons().await;
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// Plugin types and bindings
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct PluginTypeResponse {
    #[serde(flatten)]
    manifest: Manifest,
    /// Interfaces this type provides to other bindings.
    exports: Vec<String>,
    /// Interfaces it needs a provider for.
    imports: Vec<String>,
    /// Bound to new projects.
    default: bool,
}

/// Registered types with their manifests: tools, capabilities, config schema
/// and default.
async fn plugin_types(
    State(state): State<AppState>,
    AuthUser(_user): AuthUser,
) -> Json<Vec<PluginTypeResponse>> {
    let registry = &state.plugins.registry;
    let defaults: Vec<String> = registry
        .defaults()
        .iter()
        .map(|found| found.manifest().id.clone())
        .collect();
    Json(
        registry
            .manifests()
            .into_iter()
            .map(|manifest| {
                let found = registry
                    .get(&manifest.id, &manifest.version)
                    .expect("a listed manifest is registered");
                PluginTypeResponse {
                    exports: found.exports(),
                    imports: found.imports(),
                    default: defaults.contains(&manifest.id),
                    manifest,
                }
            })
            .collect(),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BindRequest {
    /// The plugin's config. Absent keeps the current one, or binds the
    /// manifest's default.
    config: Option<Value>,
    /// The config version `config` was written under; absent is the
    /// manifest's current one.
    config_version: Option<u32>,
    /// The plugin version to bind; absent keeps the bound one, or binds the
    /// newest. Naming a newer one upgrades.
    version: Option<String>,
    /// One of the owner's model aliases: what the sessions this binding's
    /// daemon opens run on. Absent keeps it; `null` clears it, and their
    /// messages then wait until one is chosen.
    #[serde(default, deserialize_with = "super::deserialize_optional_field")]
    model: Option<Option<String>>,
    /// Their thinking selection, as a session takes one. Absent keeps it;
    /// `null` clears it.
    #[serde(default, deserialize_with = "super::deserialize_optional_field")]
    thinking_effort: Option<Option<String>>,
    /// The owner's limits on the sessions, runs and messages this binding's
    /// daemon may start. Absent keeps them; a field set to `null` clears it,
    /// leaving no limit but the operator's ceiling, if one is set, which also
    /// caps any value set here.
    limits: Option<LimitsRequest>,
    /// The plugin types the sessions this binding's daemon opens may use,
    /// besides the binding itself. Absent keeps them; `null` allows every
    /// plugin of the project.
    #[serde(default, deserialize_with = "super::deserialize_optional_field")]
    session_plugins: Option<Option<Vec<String>>>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct LimitsRequest {
    #[serde(default, deserialize_with = "super::deserialize_optional_field")]
    sessions: Option<Option<i32>>,
    #[serde(default, deserialize_with = "super::deserialize_optional_field")]
    runs: Option<Option<i32>>,
    #[serde(default, deserialize_with = "super::deserialize_optional_field")]
    messages_per_minute: Option<Option<i32>>,
}

impl LimitsRequest {
    fn check(&self) -> ApiResult<()> {
        for (name, value) in [
            ("sessions", self.sessions),
            ("runs", self.runs),
            ("messages_per_minute", self.messages_per_minute),
        ] {
            if let Some(Some(value)) = value
                && value < 1
            {
                return Err(AppError::BadRequest(format!(
                    "limits.{name} must be at least 1, or null for no limit"
                )));
            }
        }
        Ok(())
    }
}

/// What the request sets the binding's model and thinking to: `None` keeps
/// the stored value. An alias must be one the owner has.
async fn run_settings(
    conn: &mut AsyncPgConnection,
    owner: Uuid,
    input: &BindRequest,
) -> ApiResult<(Option<Option<String>>, Option<Option<String>>)> {
    let model = match &input.model {
        Some(Some(alias)) => {
            let alias = alias.trim();
            let known: Option<Uuid> = crate::schema::models::table
                .filter(crate::schema::models::user_id.eq(owner))
                .filter(crate::schema::models::alias.eq(alias))
                .select(crate::schema::models::id)
                .first(conn)
                .await
                .optional()
                .map_err(|err| AppError::db(err, "projects.bind.model"))?;
            if known.is_none() {
                return Err(AppError::BadRequest(format!("you have no model `{alias}`")));
            }
            Some(Some(alias.to_owned()))
        }
        Some(None) => Some(None),
        None => None,
    };
    let thinking = match &input.thinking_effort {
        Some(Some(value)) => {
            let parsed = crate::models::thinking::ThinkingSelection::parse(value.trim())
                .map_err(AppError::BadRequest)?;
            Some(Some(parsed.as_str().to_owned()))
        }
        Some(None) => Some(None),
        None => None,
    };
    Ok((model, thinking))
}

/// Binds a plugin type, or replaces its config (or version). Runs `migrate`
/// and `validate`; refuses a config either rejects, a second provider of an
/// interface, and an import cycle.
async fn bind(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path((id, plugin_type)): Path<(Uuid, String)>,
    headers: HeaderMap,
    body: Option<Json<BindRequest>>,
) -> ApiResult<Response> {
    let expected = if_match(&headers)?;
    let input = body.map(|Json(input)| input).unwrap_or(BindRequest {
        config: None,
        config_version: None,
        version: None,
        model: None,
        thinking_effort: None,
        limits: None,
        session_plugins: None,
    });
    if let Some(limits) = &input.limits {
        limits.check()?;
    }
    if let Some(Some(plugins)) = &input.session_plugins
        && let Some(unknown) = plugins
            .iter()
            .find(|plugin| state.plugins.registry.latest(plugin).is_none())
    {
        return Err(AppError::BadRequest(format!(
            "session_plugins names `{unknown}`, which is not a plugin type"
        )));
    }
    let registry = std::sync::Arc::clone(&state.plugins.registry);

    let mut conn = state.db.get().await?;
    let (status, updated, bindings) = conn
        .transaction::<_, AppError, _>(|conn| {
            async move {
                locked(conn, user.id, id, expected).await?;
                let mut rows = bindings_of(conn, id).await?;
                let existing = rows
                    .iter()
                    .find(|row| row.plugin_type == plugin_type)
                    .cloned();

                let latest = registry
                    .latest(&plugin_type)
                    .ok_or_else(|| bind_error(BindError::UnknownType(plugin_type.clone())))?;
                let version = input
                    .version
                    .clone()
                    .or_else(|| existing.as_ref().map(|row| row.version.clone()))
                    .unwrap_or_else(|| latest.manifest().version.clone());
                let (config, config_version) = match (&input.config, &existing) {
                    (Some(config), _) => (config.clone(), input.config_version),
                    (None, Some(row)) => {
                        (row.config.clone(), Some(row.config_version.max(1) as u32))
                    }
                    (None, None) => (latest.manifest().config.default.clone(), None),
                };
                let prepared = plugin::bind::prepare(
                    &registry,
                    &plugin_type,
                    Some(&version),
                    config,
                    config_version,
                )
                .map_err(bind_error)?;
                if plugin_type == crate::plugins::environments::ID {
                    owned_environments(conn, user.id, &prepared.config).await?;
                }

                // The graph as it would be after this change.
                let mut after: Vec<plugin::Binding> = rows
                    .iter()
                    .filter(|row| row.plugin_type != plugin_type)
                    .map(ProjectBinding::to_binding)
                    .collect();
                after.push(plugin::Binding {
                    plugin: plugin_type.clone(),
                    version: prepared.version.clone(),
                    config_version: prepared.config_version,
                    config: prepared.config.clone(),
                    enabled: existing.as_ref().is_none_or(|row| row.enabled),
                    order: existing
                        .as_ref()
                        .map_or(i64::MAX, |row| row.created_at.timestamp_micros()),
                });
                plugin::bind::check_graph(&registry, &after).map_err(bind_error)?;
                let (model, thinking) = run_settings(conn, user.id, &input).await?;

                let status = if existing.is_some() {
                    diesel::update(
                        project_binding::table
                            .filter(project_binding::project_id.eq(id))
                            .filter(project_binding::plugin_type.eq(&plugin_type)),
                    )
                    .set((
                        project_binding::version.eq(&prepared.version),
                        project_binding::config_version.eq(prepared.config_version as i32),
                        project_binding::config.eq(&prepared.config),
                    ))
                    .execute(conn)
                    .await
                    .map_err(|err| AppError::db(err, "projects.bind.update"))?;
                    StatusCode::OK
                } else {
                    insert_binding(conn, id, &plugin_type, &prepared).await?;
                    StatusCode::CREATED
                };
                let target = project_binding::table
                    .filter(project_binding::project_id.eq(id))
                    .filter(project_binding::plugin_type.eq(&plugin_type));
                if let Some(model) = model {
                    diesel::update(target)
                        .set(project_binding::model_alias.eq(model))
                        .execute(conn)
                        .await
                        .map_err(|err| AppError::db(err, "projects.bind.set_model"))?;
                }
                if let Some(thinking) = thinking {
                    diesel::update(target)
                        .set(project_binding::thinking_effort.eq(thinking))
                        .execute(conn)
                        .await
                        .map_err(|err| AppError::db(err, "projects.bind.set_thinking"))?;
                }
                if let Some(plugins) = &input.session_plugins {
                    diesel::update(target)
                        .set(project_binding::session_plugins.eq(plugins))
                        .execute(conn)
                        .await
                        .map_err(|err| AppError::db(err, "projects.bind.set_session_plugins"))?;
                }
                if let Some(limits) = &input.limits {
                    for (column, value) in [
                        ("max_sessions", limits.sessions),
                        ("max_runs", limits.runs),
                        ("messages_per_minute", limits.messages_per_minute),
                    ] {
                        let Some(value) = value else { continue };
                        // The column name is one of the three above, never
                        // the caller's.
                        diesel::sql_query(format!(
                            "UPDATE project_binding SET {column} = $3 \
                             WHERE project_id = $1 AND plugin_type = $2"
                        ))
                        .bind::<diesel::sql_types::Uuid, _>(id)
                        .bind::<diesel::sql_types::Text, _>(&plugin_type)
                        .bind::<diesel::sql_types::Nullable<diesel::sql_types::Integer>, _>(value)
                        .execute(conn)
                        .await
                        .map_err(|err| AppError::db(err, "projects.bind.set_limits"))?;
                    }
                }

                let updated = touch(conn, id).await?;
                rows = bindings_of(conn, id).await?;
                Ok((status, updated, rows))
            }
            .scope_boxed()
        })
        .await?;

    // A daemon sees the new config (or version) as `changed` (or as a move).
    state.plugins.refresh_daemons().await;
    Ok(project_reply(status, &updated, &bindings))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnabledRequest {
    enabled: bool,
}

/// Turns a binding off or on. A disabled provider degrades its importers at
/// their next run start rather than being refused here.
async fn set_enabled(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path((id, plugin_type)): Path<(Uuid, String)>,
    headers: HeaderMap,
    Json(input): Json<EnabledRequest>,
) -> ApiResult<Response> {
    let expected = if_match(&headers)?;
    let mut conn = state.db.get().await?;
    let (updated, bindings) = conn
        .transaction::<_, AppError, _>(|conn| {
            async move {
                locked(conn, user.id, id, expected).await?;
                let changed = diesel::update(
                    project_binding::table
                        .filter(project_binding::project_id.eq(id))
                        .filter(project_binding::plugin_type.eq(&plugin_type)),
                )
                .set(project_binding::enabled.eq(input.enabled))
                .execute(conn)
                .await
                .map_err(|err| AppError::db(err, "projects.enable"))?;
                if changed == 0 {
                    return Err(AppError::NotFound);
                }
                let updated = touch(conn, id).await?;
                let bindings = bindings_of(conn, id).await?;
                Ok((updated, bindings))
            }
            .scope_boxed()
        })
        .await?;
    // A plugin turned off keeps its mounts declared, unserved until it is
    // turned on again.
    state.plugins.plugin_toggled(id).await;
    state.plugins.refresh_daemons().await;
    Ok(project_reply(StatusCode::OK, &updated, &bindings))
}

/// Unbinds a plugin type. Refused while another binding imports an interface
/// it provides.
async fn unbind(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path((id, plugin_type)): Path<(Uuid, String)>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let expected = if_match(&headers)?;
    let registry = std::sync::Arc::clone(&state.plugins.registry);
    let mut conn = state.db.get().await?;
    let (updated, bindings, lost) = conn
        .transaction::<_, AppError, _>(|conn| {
            async move {
                locked(conn, user.id, id, expected).await?;
                let rows = bindings_of(conn, id).await?;
                if !rows.iter().any(|row| row.plugin_type == plugin_type) {
                    return Err(AppError::NotFound);
                }
                let all: Vec<plugin::Binding> =
                    rows.iter().map(ProjectBinding::to_binding).collect();
                let importers = plugin::bind::importers(&registry, &all, &plugin_type);
                if !importers.is_empty() {
                    return Err(bind_error(BindError::StillImported(importers)));
                }
                diesel::delete(
                    project_binding::table
                        .filter(project_binding::project_id.eq(id))
                        .filter(project_binding::plugin_type.eq(&plugin_type)),
                )
                .execute(conn)
                .await
                .map_err(|err| AppError::db(err, "projects.unbind"))?;
                // Its mounts go with the binding, in the same transaction.
                let lost = drop_plugin(conn, id, &plugin_type)
                    .await
                    .map_err(|err| AppError::db(err, "projects.unbind.mounts"))?;
                let updated = touch(conn, id).await?;
                let bindings = bindings_of(conn, id).await?;
                Ok((updated, bindings, lost))
            }
            .scope_boxed()
        })
        .await?;
    state.plugins.plugin_removed(lost).await;
    state.plugins.refresh_daemons().await;
    Ok(project_reply(StatusCode::OK, &updated, &bindings))
}

// ---------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
#[serde(default)]
struct CreateSessionRequest {
    title: Option<String>,
}

/// A session in the project. It lands in the owner's personal workspace, so
/// every session route reaches it as usual; its runs go through the project's
/// plugins.
async fn create_session(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<Uuid>,
    body: Option<Json<CreateSessionRequest>>,
) -> ApiResult<(StatusCode, Json<CreatedSessionResponse>)> {
    let input = body.map(|Json(input)| input).unwrap_or_default();
    let title = input.title.as_deref().map(str::trim);
    if let Some(title) = title {
        validate_title(title)?;
    }

    let mut conn = state.db.get().await?;
    owned(&mut conn, user.id, id).await?;
    let workspace = personal_workspace(&mut conn, user.id).await?;
    let now = now_epoch();
    let session_id = Uuid::now_v7();

    let (created, root) = conn
        .transaction::<_, AppError, _>(|conn| {
            async move {
                let created: Session = diesel::insert_into(session::table)
                    .values(&NewSession {
                        id: session_id,
                        workspace_id: workspace.id,
                        title,
                        created_at: now,
                        project_id: Some(id),
                    })
                    .returning(Session::as_returning())
                    .get_result(conn)
                    .await
                    .map_err(|err| AppError::db(err, "projects.sessions.insert"))?;
                let root: Thread = diesel::insert_into(thread::table)
                    .values(&NewThread {
                        id: Uuid::now_v7(),
                        session_id,
                        parent_id: None,
                        forked_at_seq: None,
                        created_at: now,
                    })
                    .returning(Thread::as_returning())
                    .get_result(conn)
                    .await
                    .map_err(|err| AppError::db(err, "projects.sessions.insert_root_thread"))?;
                Ok((created, root))
            }
            .scope_boxed()
        })
        .await?;

    Ok((
        StatusCode::CREATED,
        Json(CreatedSessionResponse {
            session: session_response(&created),
            root_thread: thread_response(&root),
            default_environments: Vec::new(),
        }),
    ))
}

async fn list_sessions(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<Uuid>,
    Query(query): Query<ListQuery>,
) -> ApiResult<Json<Vec<super::sessions::SessionResponse>>> {
    let mut conn = state.db.get().await?;
    owned(&mut conn, user.id, id).await?;
    // Sessions an agent spawned are listed under the one that spawned them.
    let rows: Vec<Session> = session::table
        .filter(session::project_id.eq(id))
        .filter(session::parent_session_id.is_null())
        .order(session::created_at.desc())
        .limit(clamp_limit(query.limit))
        .select(Session::as_select())
        .load(&mut conn)
        .await
        .map_err(|err| AppError::db(err, "projects.sessions.list"))?;
    let ids: Vec<Uuid> = rows.iter().map(|row| row.id).collect();
    let openers: std::collections::HashMap<Uuid, String> = crate::schema::binding_session::table
        .filter(crate::schema::binding_session::session_id.eq_any(&ids))
        .select((
            crate::schema::binding_session::session_id,
            crate::schema::binding_session::plugin_type,
        ))
        .load::<(Uuid, String)>(&mut conn)
        .await
        .map_err(|err| AppError::db(err, "projects.sessions.openers"))?
        .into_iter()
        .collect();
    Ok(Json(
        rows.iter()
            .map(|row| {
                let mut response = session_response(row);
                response.opened_by = openers.get(&row.id).cloned();
                response
            })
            .collect(),
    ))
}

// ---------------------------------------------------------------------------
// Daemons and plugin storage
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct StorageUse {
    used: u64,
    allowed: u64,
}

#[derive(Serialize)]
struct DaemonResponse {
    /// `null` for a plugin without a daemon. `stopped` when no instance
    /// runs: the binding is off, or nothing is bound at that version yet.
    /// An error here is the daemon's, shared by every project bound to it.
    daemon: Option<Value>,
    storage: StorageUse,
}

async fn binding_row(
    conn: &mut AsyncPgConnection,
    id: Uuid,
    plugin_type: &str,
) -> ApiResult<ProjectBinding> {
    project_binding::table
        .filter(project_binding::project_id.eq(id))
        .filter(project_binding::plugin_type.eq(plugin_type))
        .select(ProjectBinding::as_select())
        .first(conn)
        .await
        .optional()
        .map_err(|err| AppError::db(err, "projects.daemon.binding"))?
        .ok_or(AppError::NotFound)
}

fn storage_error(error: plugin::daemon::StorageError) -> AppError {
    tracing::warn!(%error, "plugin storage could not be read");
    AppError::Internal
}

/// The binding's daemon, as its owner sees it, and what its store holds.
async fn daemon_status(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path((id, plugin_type)): Path<(Uuid, String)>,
) -> ApiResult<Json<DaemonResponse>> {
    let mut conn = state.db.get().await?;
    owned(&mut conn, user.id, id).await?;
    let row = binding_row(&mut conn, id, &plugin_type).await?;
    drop(conn);
    let has_daemon = state
        .plugins
        .registry
        .get(&row.plugin_type, &row.version)
        .is_some_and(|plugin| plugin.daemon().is_some());
    let daemon =
        has_daemon.then(
            || match state.plugins.daemons.status(&row.plugin_type, &row.version) {
                Some(status) if row.enabled => serde_json::to_value(status).unwrap_or(Value::Null),
                _ => serde_json::json!({ "state": "stopped" }),
            },
        );
    let key = crate::plugins::daemon::BindingKey::new(id, plugin_type);
    let (used, allowed) = state
        .plugins
        .stores
        .for_binding(key)
        .usage()
        .await
        .map_err(storage_error)?;
    Ok(Json(DaemonResponse {
        daemon,
        storage: StorageUse { used, allowed },
    }))
}

/// Restarts a degraded daemon now. It serves every project bound to that
/// plugin version, so this is a restart for them too.
async fn daemon_retry(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path((id, plugin_type)): Path<(Uuid, String)>,
) -> ApiResult<StatusCode> {
    let mut conn = state.db.get().await?;
    owned(&mut conn, user.id, id).await?;
    let row = binding_row(&mut conn, id, &plugin_type).await?;
    drop(conn);
    state
        .plugins
        .daemons
        .retry(&row.plugin_type, &row.version)
        .await;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize)]
struct StoreResponse {
    #[serde(rename = "type")]
    plugin_type: String,
    used: u64,
    /// `false` once the plugin is unbound: its store stays until purged.
    bound: bool,
}

/// Every plugin store the project has, bound or not.
async fn list_storage(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Vec<StoreResponse>>> {
    let mut conn = state.db.get().await?;
    owned(&mut conn, user.id, id).await?;
    let types: Vec<String> = crate::schema::binding_record::table
        .filter(crate::schema::binding_record::project_id.eq(id))
        .select(crate::schema::binding_record::plugin_type)
        .distinct()
        .order(crate::schema::binding_record::plugin_type.asc())
        .load(&mut conn)
        .await
        .map_err(|err| AppError::db(err, "projects.storage.list"))?;
    let bound: Vec<String> = project_binding::table
        .filter(project_binding::project_id.eq(id))
        .select(project_binding::plugin_type)
        .load(&mut conn)
        .await
        .map_err(|err| AppError::db(err, "projects.storage.bound"))?;
    drop(conn);
    let mut stores = Vec::new();
    for plugin_type in types {
        let key = crate::plugins::daemon::BindingKey::new(id, plugin_type.clone());
        let used = state
            .plugins
            .stores
            .used(&key)
            .await
            .map_err(storage_error)?;
        stores.push(StoreResponse {
            bound: bound.contains(&plugin_type),
            plugin_type,
            used,
        });
    }
    Ok(Json(stores))
}

/// Deletes an unbound plugin's store. A bound plugin's store is its own to
/// manage; unbind it first.
async fn purge_storage(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path((id, plugin_type)): Path<(Uuid, String)>,
) -> ApiResult<StatusCode> {
    let mut conn = state.db.get().await?;
    owned(&mut conn, user.id, id).await?;
    let bound: Option<String> = project_binding::table
        .filter(project_binding::project_id.eq(id))
        .filter(project_binding::plugin_type.eq(&plugin_type))
        .select(project_binding::plugin_type)
        .first(&mut conn)
        .await
        .optional()
        .map_err(|err| AppError::db(err, "projects.storage.purge.bound"))?;
    drop(conn);
    if bound.is_some() {
        return Err(AppError::Conflict(format!(
            "`{plugin_type}` is still bound; unbind it before purging its data"
        )));
    }
    let key = crate::plugins::daemon::BindingKey::new(id, plugin_type);
    state
        .plugins
        .stores
        .purge(&key)
        .await
        .map_err(storage_error)?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use diesel::sql_types;

    async fn user(conn: &mut diesel_async::AsyncPgConnection) -> Uuid {
        let id = Uuid::now_v7();
        diesel::sql_query("INSERT INTO users (id, identity_id) VALUES ($1, $2)")
            .bind::<sql_types::Uuid, _>(id)
            .bind::<sql_types::Uuid, _>(Uuid::now_v7())
            .execute(conn)
            .await
            .unwrap();
        id
    }

    async fn host(conn: &mut diesel_async::AsyncPgConnection, owner: Uuid, mode: &str) -> Uuid {
        let id = Uuid::now_v7();
        diesel::sql_query(
            "INSERT INTO host (id, user_id, name, transport, exec_mode, root_path) \
             VALUES ($1, $2, $3, 'agent', $4, '/srv')",
        )
        .bind::<sql_types::Uuid, _>(id)
        .bind::<sql_types::Uuid, _>(owner)
        .bind::<sql_types::Text, _>(format!("h-{id}"))
        .bind::<sql_types::Text, _>(mode)
        .execute(conn)
        .await
        .unwrap();
        id
    }

    async fn container(
        conn: &mut diesel_async::AsyncPgConnection,
        owner: Uuid,
        host: Uuid,
        unregistered: bool,
    ) -> Uuid {
        let id = Uuid::now_v7();
        diesel::sql_query(
            "INSERT INTO host_container (id, host_id, container_ref, root_path, user_id, unregistered_at) \
             VALUES ($1, $2, $3, '/work', $4, CASE WHEN $5 THEN now() END)",
        )
        .bind::<sql_types::Uuid, _>(id)
        .bind::<sql_types::Uuid, _>(host)
        .bind::<sql_types::Text, _>(format!("c-{id}"))
        .bind::<sql_types::Uuid, _>(owner)
        .bind::<sql_types::Bool, _>(unregistered)
        .execute(conn)
        .await
        .unwrap();
        id
    }

    /// A project an app manages for the user is out of reach of every
    /// project route, which all find their project through `owned`, `locked`
    /// or `listed`, and it takes none of the user's project names.
    #[tokio::test]
    #[ignore = "needs the database: set DATABASE_URL"]
    async fn a_managed_project_is_hidden_from_its_owner() {
        let url = std::env::var("DATABASE_URL").expect("set DATABASE_URL (see .env)");
        let pool = crate::db::init_pool(&url).await;
        let mut conn = pool.get().await.unwrap();
        let ann = user(&mut conn).await;
        let managed = crate::managed::get_or_create(&mut conn, ann, "app_one")
            .await
            .unwrap();

        let found = owned(&mut conn, ann, managed.id).await;
        assert!(matches!(found, Err(AppError::NotFound)), "{found:?}");
        let found = locked(&mut conn, ann, managed.id, None).await;
        assert!(matches!(found, Err(AppError::NotFound)), "{found:?}");
        assert!(listed(&mut conn, ann, 100).await.unwrap().is_empty());

        // The name the managed project has is still free for the user.
        let mine = Uuid::now_v7();
        diesel::insert_into(project::table)
            .values(&NewProject {
                id: mine,
                owner_id: ann,
                name: "app_one",
                description: "",
            })
            .execute(&mut conn)
            .await
            .unwrap();
        // And the user's own projects are unaffected.
        assert_eq!(owned(&mut conn, ann, mine).await.unwrap().id, mine);
        let ids: Vec<Uuid> = listed(&mut conn, ann, 100)
            .await
            .unwrap()
            .iter()
            .map(|found| found.id)
            .collect();
        assert_eq!(ids, [mine]);
        // Two of the user's own still cannot share one.
        let again = diesel::insert_into(project::table)
            .values(&NewProject {
                id: Uuid::now_v7(),
                owner_id: ann,
                name: "app_one",
                description: "",
            })
            .execute(&mut conn)
            .await
            .map_err(|err| name_taken(err, "test"));
        assert!(
            matches!(
                again,
                Err(AppError::Coded {
                    code: "name-taken",
                    ..
                })
            ),
            "{again:?}"
        );

        crate::managed::tests::forget(&mut conn, &[ann]).await;
    }

    #[tokio::test]
    #[ignore = "needs the database: set DATABASE_URL"]
    async fn a_config_may_name_only_the_owners_registered_environments() {
        let url = std::env::var("DATABASE_URL").expect("set DATABASE_URL (see .env)");
        let pool = crate::db::init_pool(&url).await;
        let mut conn = pool.get().await.unwrap();
        let (ann, bob) = (user(&mut conn).await, user(&mut conn).await);
        let ann_host = host(&mut conn, ann, "docker").await;
        let ann_box = container(&mut conn, ann, ann_host, false).await;
        let ann_gone = container(&mut conn, ann, ann_host, true).await;
        let bob_host = host(&mut conn, bob, "direct").await;

        // A container id resolves to the container, on its host.
        let found = crate::environments::registered(&mut conn, ann, &[ann_box])
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id(), ann_box);
        assert_eq!(found[0].host.id, ann_host);
        assert!(found[0].container.is_some());

        let entry = |i: usize, id: Uuid| {
            serde_json::json!({ "id": format!("e{i}"), "name": format!("e{i}"), "enabled": true,
                                "type": "user", "environmentId": id })
        };
        let config = serde_json::json!({ "environments": [
            { "id": "scratch", "name": "scratch", "enabled": true, "type": "scratch" },
            entry(1, ann_host),
            entry(2, ann_box),
            entry(3, bob_host),
            entry(4, ann_gone),
            entry(5, Uuid::now_v7()),
        ]});
        let refused = owned_environments(&mut conn, ann, &config)
            .await
            .unwrap_err();
        let AppError::Coded {
            status, details, ..
        } = refused
        else {
            panic!("expected a coded refusal, got {refused:?}");
        };
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let paths: Vec<String> = details
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|error| error["path"].as_str().unwrap().to_owned())
            .collect();
        // Another user's host, an unregistered container and an id that is
        // nobody's are refused alike; the owner's host and container pass.
        assert_eq!(
            paths,
            [
                "/environments/3/environmentId",
                "/environments/4/environmentId",
                "/environments/5/environmentId"
            ]
        );
        // Bob may name his own.
        let mine = serde_json::json!({ "environments": [entry(0, bob_host)] });
        owned_environments(&mut conn, bob, &mine).await.unwrap();

        for statement in [
            "DELETE FROM host_container WHERE user_id = ANY($1)",
            "DELETE FROM host WHERE user_id = ANY($1)",
            "DELETE FROM users WHERE id = ANY($1)",
        ] {
            diesel::sql_query(statement)
                .bind::<sql_types::Array<sql_types::Uuid>, _>(vec![ann, bob])
                .execute(&mut conn)
                .await
                .unwrap();
        }
    }
}
