//! The external API: `/external/v1/*`, where a third-party app acts for a
//! Faber user with an OAuth access token Surge issued for Faber's resource.
//!
//! Faber is only a resource server here. `surge::resource` verifies each
//! token offline (signature against Surge's JWKS, `typ: at+jwt`, `iss`, `aud`
//! equal to the resource URI, `exp`, and the route's scopes) and serves the
//! protected resource metadata its `WWW-Authenticate` challenge points at.
//! On top of that, Faber introspects each token at most once per
//! `introspect_ttl`, because an offline check cannot see a user disconnecting
//! the app, and Faber owns the resource, so Surge answers it.
//!
//! The protected resource metadata is Faber's own document rather than the one
//! `surge::resource` generates. Surge lists `required_scopes` as
//! `scopes_supported`, but that field is also the floor every guarded route
//! enforces, which is only `projects:use`. An app that requests exactly what
//! the metadata names would then never ask for `models:use`, which the routes
//! that start runs need.
//!
//! Only an `Authorization: Bearer` access token gets in. Surge session
//! tokens, and the `surge_session` cookie, belong to `/api/*`: the guard
//! never reads cookies, and a session token is not a JWT, so it fails
//! verification like any other malformed token.

use std::sync::Arc;
use std::time::Duration;

use axum::{
    Extension, Json, Router,
    extract::{FromRequestParts, Path, Query, State},
    http::{HeaderMap, StatusCode, header, request::Parts},
    response::{IntoResponse, Response},
    routing::get,
};
use moka::future::Cache;
use serde::{Deserialize, Serialize};
use serde_json::json;
use surge::resource::{
    AccessToken, ResourceClaims, ResourceServer, ResourceServerConfig, ScopeGuard, require_scope,
};
use tokio::sync::OnceCell;
use utoipa::{IntoParams, ToSchema};
use utoipa_axum::{router::OpenApiRouter, routes};
use uuid::Uuid;

use crate::{
    auth::SurgeIdentity,
    config::ExternalSettings,
    error::AppError,
    external_events, external_history,
    external_openapi::{ErrorBody, OAuthErrorBody},
    external_sessions, external_stream, integration, managed, mcp_connections, model_choice,
    models::{now_epoch, user::User},
    plugins::daemon::BindingKey,
    remote_tools,
    routes::clamp_limit,
    state::AppState,
};

/// Everything on an app's managed project for this user.
pub const PROJECTS_USE: &str = "projects:use";
/// Runs that spend the user's models and credentials. Routes that start a run
/// take [`ModelsUse`], so that they can say which scope is missing.
pub const MODELS_USE: &str = "models:use";

/// Every scope the external API understands, as the metadata lists them.
const ADVERTISED_SCOPES: [&str; 2] = [PROJECTS_USE, MODELS_USE];

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// How long one introspection call may take.
const INTROSPECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How many introspection answers are remembered at once.
const INTROSPECT_CACHE_ENTRIES: u64 = 100_000;
/// How often, at most, a managed project's last use is written. Idleness is
/// counted in days, so an hour is fine enough, and a busy app costs one
/// write an hour rather than one a request.
const TOUCH_EVERY: Duration = Duration::from_secs(60 * 60);

/// What Faber does when introspection answers that a token whose signature
/// checked out is no longer active: the user disconnected the app, so the
/// project the app manages for them is retired.
#[async_trait::async_trait]
pub trait OnInactive: Send + Sync {
    async fn inactive(&self, claims: &ResourceClaims);
}

/// The resource server and its introspection client. Built once at boot.
pub struct ExternalApi {
    server: Arc<ResourceServer>,
    issuer: String,
    /// Surge service token with the `introspect` grant.
    service_token: secrecy::SecretString,
    http: reqwest::Client,
    /// Read from the issuer's metadata on first use rather than assumed, so
    /// Surge can move it.
    introspection_endpoint: OnceCell<String>,
    /// Tokens, by `jti`, that introspection recently answered as active. Only
    /// active answers are kept: an inactive token is refused, and never
    /// becomes active again.
    active: Cache<String, ()>,
    /// Called on every inactive answer, before the 401. Unset, an inactive
    /// token is only refused.
    on_inactive: std::sync::OnceLock<Arc<dyn OnInactive>>,
    /// The (user, app) pairs whose managed project's last use was written
    /// within [`TOUCH_EVERY`].
    touched: Cache<(Uuid, String), ()>,
}

/// Why an external API could not be built from the configuration.
#[derive(Debug)]
pub struct Unconfigured(String);

impl std::fmt::Display for Unconfigured {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl ExternalApi {
    /// `None` when the issuer or the resource URI is unset: the deployment
    /// serves no external API. An error when the rest cannot work, so that a
    /// half-configured deployment fails at boot rather than on every request.
    pub fn from_settings(
        settings: &ExternalSettings,
        service_token: Option<&str>,
    ) -> Result<Option<Arc<Self>>, Unconfigured> {
        let (Some(issuer), Some(resource_uri)) = (&settings.issuer, &settings.resource_uri) else {
            return Ok(None);
        };
        // Introspection is how a disconnect reaches Faber before the token
        // expires. Without the service token Faber could not ask, and would
        // trust every unexpired token, so it refuses to serve instead.
        let service_token = service_token
            .filter(|token| !token.trim().is_empty())
            .ok_or_else(|| {
                Unconfigured(
                    "the external API needs SURGE_SERVICE_TOKEN, with the `introspect` grant"
                        .to_owned(),
                )
            })?;
        let server = ResourceServer::new(ResourceServerConfig {
            issuer: issuer.clone(),
            resource_uri: resource_uri.clone(),
            required_scopes: vec![PROJECTS_USE.to_owned()],
            jwks_cache_ttl: settings.jwks_cache_ttl,
        })
        .map_err(|error| Unconfigured(error.to_string()))?;
        let http = reqwest::Client::builder()
            .timeout(INTROSPECT_TIMEOUT)
            .build()
            .map_err(|error| Unconfigured(error.to_string()))?;
        Ok(Some(Arc::new(ExternalApi {
            server,
            issuer: issuer.trim_end_matches('/').to_owned(),
            service_token: secrecy::SecretString::from(service_token.to_owned()),
            http,
            introspection_endpoint: OnceCell::new(),
            active: Cache::builder()
                .max_capacity(INTROSPECT_CACHE_ENTRIES)
                .time_to_live(settings.introspect_ttl)
                .build(),
            on_inactive: std::sync::OnceLock::new(),
            touched: Cache::builder()
                .max_capacity(INTROSPECT_CACHE_ENTRIES)
                .time_to_live(TOUCH_EVERY)
                .build(),
        })))
    }

    /// Sets what happens on an inactive answer. Once: a second call is
    /// ignored.
    pub fn on_inactive(&self, hook: Arc<dyn OnInactive>) {
        if self.on_inactive.set(hook).is_err() {
            tracing::warn!("the external API's inactive-token hook was set twice");
        }
    }

    /// Refuses `token` unless Surge has answered it as active within the
    /// introspection TTL, asking again when it has not.
    pub async fn ensure_active(
        &self,
        token: &str,
        claims: &ResourceClaims,
    ) -> Result<(), Response> {
        if self.active.contains_key(&claims.jti) {
            return Ok(());
        }
        self.ensure_active_now(token, claims).await
    }

    /// Refuses `token` unless Surge answers it as active now. For the moments
    /// that must not act on a stale answer, such as creating a project or
    /// opening a session.
    pub async fn ensure_active_now(
        &self,
        token: &str,
        claims: &ResourceClaims,
    ) -> Result<(), Response> {
        let active = self.introspect(token).await.map_err(|error| {
            tracing::warn!(%error, "token introspection failed");
            unavailable()
        })?;
        if !active {
            self.active.invalidate(&claims.jti).await;
            // Awaited, not left running behind the answer: the app that is
            // told its token is dead must not then see its runs still going.
            // It holds no connection across the call above, and fails only
            // into logs; the next request with this token tries again.
            if let Some(hook) = self.on_inactive.get() {
                hook.inactive(claims).await;
            }
            return Err(self.unauthorized("the access token is no longer active"));
        }
        self.active.insert(claims.jti.clone(), ()).await;
        Ok(())
    }

    async fn introspect(&self, token: &str) -> Result<bool, BoxError> {
        use secrecy::ExposeSecret as _;

        #[derive(Deserialize)]
        struct Answer {
            active: bool,
        }

        let endpoint = self.introspection_endpoint().await?;
        let answer: Answer = self
            .http
            .post(endpoint)
            .bearer_auth(self.service_token.expose_secret())
            .form(&[("token", token)])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(answer.active)
    }

    async fn introspection_endpoint(&self) -> Result<&str, BoxError> {
        self.introspection_endpoint
            .get_or_try_init(|| async {
                let metadata: serde_json::Value = self
                    .http
                    .get(format!(
                        "{}/.well-known/oauth-authorization-server",
                        self.issuer
                    ))
                    .send()
                    .await?
                    .error_for_status()?
                    .json()
                    .await?;
                metadata
                    .get("introspection_endpoint")
                    .and_then(|value| value.as_str())
                    .map(str::to_owned)
                    .ok_or_else(|| {
                        BoxError::from(
                            "authorization server metadata has no introspection_endpoint",
                        )
                    })
            })
            .await
            .map(String::as_str)
    }

    /// A 403 for a token that lacks `scope`. The challenge names every scope the
    /// external API understands, not only the missing one, because a client that
    /// re-authorizes asks for exactly the set the challenge names.
    ///
    /// The challenge always carries RFC 6750's `insufficient_scope`, which is
    /// what OAuth clients act on. The body's `error` is `code`, so the API can
    /// name the refusal more precisely for the app's own handling.
    fn insufficient_scope(&self, scope: &str, code: &str) -> Response {
        let description = format!("this token does not carry the required scope: {scope}");
        let mut response = (
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": code,
                "error_description": description,
                "scope": ADVERTISED_SCOPES.join(" "),
            })),
        )
            .into_response();
        if let Ok(value) = self
            .server
            .challenge_with_scope(
                Some(("insufficient_scope", &description)),
                &ADVERTISED_SCOPES,
            )
            .parse()
        {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, value);
        }
        response
    }

    /// A 401 carrying the challenge that points at this resource's metadata.
    fn unauthorized(&self, description: &str) -> Response {
        let mut response = (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "invalid_token", "error_description": description })),
        )
            .into_response();
        if let Ok(value) = self
            .server
            .challenge_with_scope(Some(("invalid_token", description)), &[PROJECTS_USE])
            .parse()
        {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, value);
        }
        response
    }
}

fn unavailable() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({ "error": "temporarily_unavailable" })),
    )
        .into_response()
}

/// A route reached without the external router's layers in front of it. A
/// wiring mistake in Faber, not the caller's.
fn misconfigured() -> Response {
    tracing::error!("an external API extractor ran on a route outside the external router");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": "misconfigured_resource_server" })),
    )
        .into_response()
}

/// The routes under `/external/v1`. Every one of them is behind the guard.
pub fn v1_routes() -> Router<AppState> {
    v1().split_for_parts().0
}

/// The routes with what each one documents. The router and the OpenAPI
/// document are both made from this list, so neither can have a route the
/// other lacks.
// `#[deprecated]` on a handler is what marks its operation deprecated in the
// document. The route is still served.
#[allow(deprecated)]
pub fn v1() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(project))
        .routes(routes!(models))
        .routes(routes!(put_tools))
        .routes(routes!(open_session))
        .routes(routes!(send_message))
        .routes(routes!(archive_session))
        .routes(routes!(project_stream))
        .routes(routes!(session_events))
        .routes(routes!(session_stream))
        .routes(routes!(tool_result))
}

/// The session to open.
// The key travels here, never in a path, because it may hold `/`, `?`, `#`
// and spaces.
#[derive(Deserialize, ToSchema)]
struct OpenSession {
    /// Your own name for the session: 1 to 128 bytes of printable ASCII.
    /// Opening a key again returns the same session.
    key: String,
    /// A message to send once the session is open, which starts a run. Needs
    /// the `models:use` scope and `model`. It is sent on every call, so an app
    /// that may retry should send it to `…/messages` with a `dedupe_id`.
    #[serde(default)]
    message: Option<String>,
    /// A model alias from `GET /external/v1/models`. Required with `message`.
    #[serde(default)]
    model: Option<String>,
    /// One of the `efforts` listed for `model`. Omit it for the model's
    /// default.
    #[serde(default)]
    effort: Option<String>,
    /// Your MCP server, whose tools the session's runs get. It replaces the
    /// one given earlier for this session. Omit it to keep that one.
    #[serde(default)]
    #[schema(nullable = false)]
    mcp: Option<SuppliedMcp>,
}

/// Your MCP server for a session.
// No `Debug`: it holds the token.
#[derive(Deserialize, ToSchema)]
struct SuppliedMcp {
    /// A public `https` URL of a streamable HTTP MCP server, up to 2048 bytes.
    url: String,
    /// Sent to your server as `Authorization: Bearer <token>`. Up to 8 KiB of
    /// printable ASCII without spaces.
    token: String,
}

/// A message to send into a session.
#[derive(Deserialize, ToSchema)]
struct SendMessage {
    /// The text, up to 8 KiB.
    message: String,
    /// An id of your choosing, 1 to 128 bytes of printable ASCII. A message
    /// whose id the session has already recorded changes nothing.
    #[serde(default)]
    dedupe_id: Option<String>,
    #[serde(flatten)]
    model: model_choice::ModelChoice,
}

/// What a tool result carries: plain text, or a list of content blocks.
#[derive(Deserialize, ToSchema)]
#[serde(untagged)]
enum ResultContent {
    Text(String),
    Blocks(Vec<plugin::Content>),
}

/// Your result for a tool call, up to 64 KiB of text.
#[derive(Deserialize, ToSchema)]
struct ToolResultBody {
    content: ResultContent,
    /// Whether the result reports that the tool failed.
    #[serde(default)]
    is_error: bool,
}

/// The project your app manages for the user.
#[derive(Serialize, ToSchema)]
struct ProjectBody {
    /// The id to use in project paths.
    id: Uuid,
}

/// The user's models.
#[derive(Serialize, ToSchema)]
struct ModelList {
    models: Vec<model_choice::ExternalModel>,
}

/// The toolset now stored.
#[derive(Serialize, ToSchema)]
struct ReplacedTools {
    /// The version of the toolset.
    version: String,
    /// `false` when the toolset was already the same, so nothing changed.
    changed: bool,
}

/// An open session.
#[derive(Serialize, ToSchema)]
struct OpenedSession {
    /// The session id.
    #[schema(format = "uuid")]
    id: String,
    /// Whether this call created the session.
    created: bool,
}

/// An accepted message.
#[derive(Serialize, ToSchema)]
struct SentMessage {
    /// Whether the `dedupe_id` was already recorded, so nothing changed.
    duplicate: bool,
}

/// An accepted tool result.
#[derive(Serialize, ToSchema)]
struct TakenResult {
    /// `true` when the call had already ended, so the result was told to the
    /// session as a notice.
    late: bool,
}

fn model_required() -> AppError {
    AppError::Coded {
        status: StatusCode::UNPROCESSABLE_ENTITY,
        code: "model_required",
        message: "a message starts a run, which needs a `model` from GET /external/v1/models"
            .to_owned(),
        details: None,
    }
}

/// The integration binding of `project` for this caller: their live managed
/// project for this app, or a 404.
async fn caller_binding(
    state: &AppState,
    caller: &ExternalCaller,
    project: Uuid,
) -> Result<BindingKey, AppError> {
    let mut conn = state.db.get().await?;
    external_sessions::binding(
        &mut conn,
        caller.user.id,
        &caller.token.claims.client_id,
        project,
    )
    .await
}

/// The model a run is to use, checked against the user's models and
/// resolved with its credential, so a bad choice is refused before anything
/// is written.
async fn chosen(
    state: &AppState,
    caller: &ExternalCaller,
    choice: &model_choice::ModelChoice,
) -> Result<model_choice::Chosen, AppError> {
    let resolved = model_choice::resolve(state, caller.user.id, choice).await?;
    Ok(model_choice::Chosen {
        alias: resolved.alias,
        thinking: resolved.thinking,
    })
}

/// The run opening a session starts, if its body has a message: the message
/// and the model it names. A message starts a run, which spends the user's
/// models, so a token without `models:use` is refused before anything about
/// the body is; then a message without a model is.
fn first_run<'a>(
    token: &ExternalToken,
    body: &'a OpenSession,
) -> Result<Option<(&'a str, model_choice::ModelChoice)>, Response> {
    let Some(message) = &body.message else {
        return Ok(None);
    };
    token.require_models_use()?;
    let model = body
        .model
        .clone()
        .ok_or_else(|| model_required().into_response())?;
    Ok(Some((
        message.as_str(),
        model_choice::ModelChoice {
            model,
            effort: body.effort.clone(),
        },
    )))
}

/// Open a session
///
/// Returns the session that `key` names, creating it if there is none. With a
/// `message`, also sends it, which starts a run.
// The message is sent as `POST …/messages` would send it, without a dedupe
// id.
#[utoipa::path(
    post,
    path = "/projects/{id}/sessions",
    tag = "Sessions",
    params(
        ("id" = Uuid, Path, description = "The project id from `GET /external/v1/project`."),
    ),
    request_body = OpenSession,
    security(("accessToken" = ["projects:use"])),
    responses(
        (status = 200, description = "The session is open.", body = OpenedSession),
        (status = 403, description = "A `message` was given without the `models:use` scope (`models_scope_required`).", body = OAuthErrorBody),
        (status = 404, description = "The project is not your app’s.", body = ErrorBody),
        (status = 409, description = "`session_archived`: the session was archived before the message arrived.", body = ErrorBody),
        (status = 422, description = "`invalid_key`, `invalid_mcp`, `model_required`, `unknown_model`, `invalid_effort`, `empty_message` or `message_too_large`.", body = ErrorBody),
        (status = 429, description = "`session_limit` or `busy`.", body = ErrorBody),
    )
)]
async fn open_session(
    State(state): State<AppState>,
    caller: ExternalCaller,
    Path(project): Path<Uuid>,
    Json(body): Json<OpenSession>,
) -> Response {
    let result = async {
        let first = first_run(&caller.token, &body)?;
        if let Some(supplied) = &body.mcp {
            mcp_connections::check_supplied(
                &supplied.url,
                Some(&supplied.token),
                mcp_connections::egress(&state.config),
            )
            .map_err(|refused| {
                AppError::Coded {
                    status: StatusCode::UNPROCESSABLE_ENTITY,
                    code: "invalid_mcp",
                    message: refused.to_string(),
                    details: None,
                }
                .into_response()
            })?;
        }
        let binding = caller_binding(&state, &caller, project)
            .await
            .map_err(IntoResponse::into_response)?;
        let first = match first {
            None => None,
            Some((message, choice)) => {
                let model = chosen(&state, &caller, &choice)
                    .await
                    .map_err(IntoResponse::into_response)?;
                Some((message, model))
            }
        };
        // Opening a session is a moment a stale answer must not decide: a
        // user who just disconnected the app gets no new session for it.
        caller.token.ensure_active_now().await?;
        let sessions = &state.plugins.daemon_sessions;
        let opened = external_sessions::open(sessions, &binding, &body.key)
            .await
            .map_err(IntoResponse::into_response)?;
        let session: Uuid = opened.id.parse().map_err(|error| {
            AppError::internal("external.open_session.id", error).into_response()
        })?;
        // Written before the first message is sent, so its run has the tools.
        if let Some(supplied) = &body.mcp {
            let token = secrecy::SecretString::from(supplied.token.clone());
            let mut conn = state
                .db
                .get()
                .await
                .map_err(|error| AppError::from(error).into_response())?;
            mcp_connections::put_external(
                &mut conn,
                &state.master_key,
                session,
                &supplied.url,
                Some(&token),
            )
            .await
            .map_err(IntoResponse::into_response)?;
        }
        if let Some((message, model)) = first {
            external_sessions::send(sessions, &binding, session, message, None, &model)
                .await
                .map_err(IntoResponse::into_response)?;
        }
        Ok::<_, Response>(
            Json(OpenedSession {
                id: opened.id,
                created: opened.created,
            })
            .into_response(),
        )
    }
    .await;
    result.unwrap_or_else(|response| response)
}

/// Send a message
///
/// Records the message and starts a run on the model it names. Needs the
/// `models:use` scope. Use the same `dedupe_id` when you retry.
#[utoipa::path(
    post,
    path = "/projects/{id}/sessions/{sid}/messages",
    tag = "Sessions",
    params(
        ("id" = Uuid, Path, description = "The project id from `GET /external/v1/project`."),
        ("sid" = Uuid, Path, description = "The id of a session your app opened."),
    ),
    request_body = SendMessage,
    security(("accessToken" = ["projects:use", "models:use"])),
    responses(
        (status = 202, description = "The message is recorded.", body = SentMessage),
        (status = 403, description = "The token lacks the `models:use` scope (`models_scope_required`).", body = OAuthErrorBody),
        (status = 404, description = "The project or session is not one of your app’s.", body = ErrorBody),
        (status = 409, description = "`session_archived`: open the key again for a new session.", body = ErrorBody),
        (status = 422, description = "`unknown_model`, `invalid_effort`, `empty_message` or `message_too_large`.", body = ErrorBody),
        (status = 429, description = "`busy`: retry shortly with the same `dedupe_id`.", body = ErrorBody),
    )
)]
async fn send_message(
    _scope: ModelsUse,
    State(state): State<AppState>,
    caller: ExternalCaller,
    Path((project, session)): Path<(Uuid, Uuid)>,
    Json(body): Json<SendMessage>,
) -> Response {
    let result = async {
        let binding = caller_binding(&state, &caller, project).await?;
        let model = chosen(&state, &caller, &body.model).await?;
        let accepted = external_sessions::send(
            &state.plugins.daemon_sessions,
            &binding,
            session,
            &body.message,
            body.dedupe_id.as_deref(),
            &model,
        )
        .await?;
        Ok::<_, AppError>(accepted)
    }
    .await;
    match result {
        Ok(accepted) => (
            StatusCode::ACCEPTED,
            Json(SentMessage {
                duplicate: !accepted,
            }),
        )
            .into_response(),
        Err(error) => error.into_response(),
    }
}

/// Archive a session
///
/// Archiving an archived session also succeeds. Opening its key again creates
/// a new session.
#[utoipa::path(
    delete,
    path = "/projects/{id}/sessions/{sid}",
    tag = "Sessions",
    params(
        ("id" = Uuid, Path, description = "The project id from `GET /external/v1/project`."),
        ("sid" = Uuid, Path, description = "The id of a session your app opened."),
    ),
    security(("accessToken" = ["projects:use"])),
    responses(
        (status = 204, description = "The session is archived."),
        (status = 404, description = "The project or session is not one of your app’s.", body = ErrorBody),
    )
)]
async fn archive_session(
    State(state): State<AppState>,
    caller: ExternalCaller,
    Path((project, session)): Path<(Uuid, Uuid)>,
) -> Response {
    let result = async {
        let binding = caller_binding(&state, &caller, project).await?;
        external_sessions::archive(&state.plugins.daemon_sessions, &binding, session).await
    }
    .await;
    match result {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => error.into_response(),
    }
}

/// Answer a tool call
///
/// Serve your tools from an MCP server instead, and pass it as `mcp` when you
/// open a session.
///
/// Gives your result for a `tool_call` event. If the call has already ended,
/// the result is told to the session as a notice and `late` is `true`.
#[utoipa::path(
    post,
    path = "/projects/{id}/sessions/{sid}/tool-results/{call_id}",
    tag = "Tools",
    params(
        ("id" = Uuid, Path, description = "The project id from `GET /external/v1/project`."),
        ("sid" = Uuid, Path, description = "The `session_id` of the `tool_call` event, or the session your app opened above it."),
        ("call_id" = String, Path, description = "The `call_id` of the `tool_call` event."),
    ),
    request_body = ToolResultBody,
    security(("accessToken" = ["projects:use"])),
    responses(
        (status = 200, description = "The result is accepted.", body = TakenResult),
        (status = 404, description = "No such call in this session, or the project is not your app’s.", body = ErrorBody),
        (status = 409, description = "`already_answered`.", body = ErrorBody),
        (status = 413, description = "`result_too_large`.", body = ErrorBody),
    )
)]
#[deprecated]
async fn tool_result(
    State(state): State<AppState>,
    caller: ExternalCaller,
    Path((project, session, call_id)): Path<(Uuid, Uuid, String)>,
    Json(body): Json<ToolResultBody>,
) -> Response {
    let result = async {
        caller_binding(&state, &caller, project).await?;
        let content = match body.content {
            ResultContent::Text(text) => vec![plugin::Content::text(text)],
            ResultContent::Blocks(blocks) => blocks,
        };
        let posted = remote_tools::Posted {
            content,
            is_error: body.is_error,
        };
        state
            .plugins
            .integration
            .answer(project, session, &call_id, posted)
            .map_err(|error| match error {
                remote_tools::AnswerError::Unknown => AppError::NotFound,
                remote_tools::AnswerError::Answered => AppError::Coded {
                    status: StatusCode::CONFLICT,
                    code: "already_answered",
                    message: error.to_string(),
                    details: None,
                },
                remote_tools::AnswerError::TooLarge => AppError::Coded {
                    status: StatusCode::PAYLOAD_TOO_LARGE,
                    code: "result_too_large",
                    message: error.to_string(),
                    details: None,
                },
            })
    }
    .await;
    match result {
        Ok(taken) => Json(TakenResult {
            late: taken == remote_tools::Taken::Late,
        })
        .into_response(),
        Err(error) => error.into_response(),
    }
}

/// Stream a project's events
///
/// Server-sent events of every session in the project, subagents included. A
/// keep-alive is sent every 15 seconds. The stream ends before the access
/// token expires.
// While one is open the app counts as there to answer its tool calls.
#[utoipa::path(
    get,
    path = "/projects/{id}/stream",
    tag = "Events",
    params(
        ("id" = Uuid, Path, description = "The project id from `GET /external/v1/project`."),
    ),
    security(("accessToken" = ["projects:use"])),
    responses(
        (status = 200, description = "A server-sent event stream. The `data` of each event is one `Event` as JSON, and the SSE event name is its `type`.", content_type = "text/event-stream", body = external_events::Event),
        (status = 404, description = "The project is not your app’s.", body = ErrorBody),
    )
)]
async fn project_stream(
    State(state): State<AppState>,
    caller: ExternalCaller,
    Path(project): Path<Uuid>,
) -> Response {
    match caller_binding(&state, &caller, project).await {
        Ok(_) => open_stream(state, caller, project, external_stream::Scope::Project).await,
        Err(error) => error.into_response(),
    }
}

/// Stream a session's events
///
/// Server-sent events of one session your app opened and of the subagents
/// under it. A keep-alive is sent every 15 seconds. The stream ends before the
/// access token expires.
#[utoipa::path(
    get,
    path = "/projects/{id}/sessions/{sid}/stream",
    tag = "Events",
    params(
        ("id" = Uuid, Path, description = "The project id from `GET /external/v1/project`."),
        ("sid" = Uuid, Path, description = "The id of a session your app opened."),
    ),
    security(("accessToken" = ["projects:use"])),
    responses(
        (status = 200, description = "A server-sent event stream. The `data` of each event is one `Event` as JSON, and the SSE event name is its `type`.", content_type = "text/event-stream", body = external_events::Event),
        (status = 404, description = "The project or session is not one of your app’s.", body = ErrorBody),
    )
)]
async fn session_stream(
    State(state): State<AppState>,
    caller: ExternalCaller,
    Path((project, session)): Path<(Uuid, Uuid)>,
) -> Response {
    let checked = async {
        let binding = caller_binding(&state, &caller, project).await?;
        let mut conn = state.db.get().await?;
        external_sessions::opened(&mut conn, &binding, session).await
    }
    .await;
    match checked {
        Ok(()) => {
            open_stream(
                state,
                caller,
                project,
                external_stream::Scope::Session(session),
            )
            .await
        }
        Err(error) => error.into_response(),
    }
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct EventsQuery {
    /// The `cursor` of an earlier response. Omit it to read from the start.
    after: Option<String>,
    /// How many events to return at most: 100 by default, up to 500.
    limit: Option<i64>,
}

/// Read a session's stored events
///
/// One page of the events stored for a session and the subagents under it,
/// with the status of their runs. Archived sessions can be read too.
#[utoipa::path(
    get,
    path = "/projects/{id}/sessions/{sid}/events",
    tag = "Events",
    params(
        ("id" = Uuid, Path, description = "The project id from `GET /external/v1/project`."),
        ("sid" = Uuid, Path, description = "The id of a session your app opened."),
        EventsQuery,
    ),
    security(("accessToken" = ["projects:use"])),
    responses(
        (status = 200, description = "A page of events.", body = external_history::Page),
        (status = 404, description = "The project or session is not one of your app’s.", body = ErrorBody),
        (status = 422, description = "`invalid_cursor`: `after` is not a cursor this route returned.", body = ErrorBody),
    )
)]
async fn session_events(
    State(state): State<AppState>,
    caller: ExternalCaller,
    Path((project, session)): Path<(Uuid, Uuid)>,
    Query(query): Query<EventsQuery>,
) -> Response {
    let result = async {
        let binding = caller_binding(&state, &caller, project).await?;
        let mut conn = state.db.get().await?;
        external_sessions::opened(&mut conn, &binding, session).await?;
        external_history::read(
            &mut conn,
            project,
            session,
            query.after.as_deref(),
            clamp_limit(query.limit),
            now_epoch(),
        )
        .await
    }
    .await;
    match result {
        Ok(page) => Json(page).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn open_stream(
    state: AppState,
    caller: ExternalCaller,
    project: Uuid,
    scope: external_stream::Scope,
) -> Response {
    let liveness = StreamLiveness::new(&state, caller, project);
    let events = Arc::clone(&state.external_streams)
        .open(project, scope, liveness)
        .await;
    axum::response::sse::Sse::new(events)
        .keep_alive(axum::response::sse::KeepAlive::new().interval(external_stream::KEEP_ALIVE))
        .into_response()
}

/// How long before its token expires a stream ends. The token is never
/// introspected this close to its expiry: introspection would call an expired
/// token inactive, which reads as the user disconnecting the app and retires
/// its project, and Faber's clock and Surge's need not agree to the second.
const EXPIRY_MARGIN: Duration = Duration::from_secs(30);

/// Keeps an external stream open while its token stays active and unexpired
/// and its project stays live. The token is introspected again every
/// introspection TTL, as a request with it would be; the stream ends before
/// the token expires, and the app opens it again with a fresh one.
struct StreamLiveness {
    state: AppState,
    caller: ExternalCaller,
    project: Uuid,
    every: Duration,
    next: tokio::time::Instant,
}

impl StreamLiveness {
    fn new(state: &AppState, caller: ExternalCaller, project: Uuid) -> Self {
        let every = state.config.external.introspect_ttl;
        let mut liveness = StreamLiveness {
            state: state.clone(),
            caller,
            project,
            every,
            next: tokio::time::Instant::now(),
        };
        liveness.next = liveness.after(every);
        liveness
    }

    fn after(&self, every: Duration) -> tokio::time::Instant {
        (tokio::time::Instant::now() + every).min(self.caller.token.stream_deadline())
    }
}

#[async_trait::async_trait]
impl external_stream::Liveness for StreamLiveness {
    fn next_check(&self) -> tokio::time::Instant {
        self.next
    }

    async fn check(&mut self) -> Option<external_events::EndReason> {
        use external_events::EndReason;
        if let Some(reason) = self.caller.token.stream_check().await {
            return Some(reason);
        }
        let claims = &self.caller.token.claims;
        let live = async {
            let mut conn = self.state.db.get().await?;
            managed::live(&mut conn, self.caller.user.id, &claims.client_id).await
        }
        .await;
        match live {
            Ok(Some(found)) if found.id == self.project => {}
            Ok(_) => return Some(EndReason::ProjectRetired),
            // The database is asked again next time.
            Err(error) => tracing::warn!(%error, "an external stream's project was not checked"),
        }
        // A stream is the app using its project, as a request is.
        touch(&self.state, &self.caller.token, self.caller.user.id).await;
        self.next = self.after(self.every);
        None
    }
}

/// Get your app's project
///
/// Returns the project your app manages for the user, creating it on the first
/// call.
// The user never sees it.
#[utoipa::path(
    get,
    path = "/project",
    tag = "Projects",
    security(("accessToken" = ["projects:use"])),
    responses(
        (status = 200, description = "The project.", body = ProjectBody),
    )
)]
async fn project(State(state): State<AppState>, caller: ExternalCaller) -> Response {
    match managed_project(&state, &caller).await {
        Ok(found) => Json(ProjectBody { id: found.id }).into_response(),
        Err(response) => response,
    }
}

/// List models
///
/// The user's model aliases and the reasoning efforts each one accepts. Needs
/// the `models:use` scope.
// Never the provider, endpoint or credential behind an alias.
#[utoipa::path(
    get,
    path = "/models",
    tag = "Models",
    security(("accessToken" = ["projects:use", "models:use"])),
    responses(
        (status = 200, description = "The user’s models.", body = ModelList),
        (status = 403, description = "The token lacks the `models:use` scope (`models_scope_required`).", body = OAuthErrorBody),
    )
)]
async fn models(
    _scope: ModelsUse,
    State(state): State<AppState>,
    caller: ExternalCaller,
) -> Response {
    let result = async {
        let mut conn = state.db.get().await?;
        model_choice::list(&mut conn, caller.user.id).await
    }
    .await;
    match result {
        Ok(models) => Json(ModelList { models }).into_response(),
        Err(error) => error.into_response(),
    }
}

/// Replace your app's tools
///
/// Serve your tools from an MCP server instead, and pass it as `mcp` when you
/// open a session.
///
/// Replaces the whole toolset with the array in the body: up to 64 tools and
/// 64 KiB. A session uses the new tools from its next run.
#[utoipa::path(
    put,
    path = "/projects/{id}/tools",
    tag = "Tools",
    params(
        ("id" = Uuid, Path, description = "The project id from `GET /external/v1/project`."),
    ),
    request_body = Vec<integration::IntegrationTool>,
    security(("accessToken" = ["projects:use"])),
    responses(
        (status = 200, description = "The toolset is stored.", body = ReplacedTools),
        (status = 404, description = "The project is not your app’s.", body = ErrorBody),
        (status = 422, description = "`tools-invalid`: `errors` lists each problem.", body = ErrorBody),
    )
)]
#[deprecated]
async fn put_tools(
    State(state): State<AppState>,
    caller: ExternalCaller,
    Path(project): Path<Uuid>,
    Json(tools): Json<Vec<integration::IntegrationTool>>,
) -> Response {
    let client_id = caller.token.claims.client_id.as_str();
    let result = async {
        let mut conn = state.db.get().await?;
        integration::replace_tools(
            &mut conn,
            caller.user.id,
            client_id,
            project,
            &tools,
            state.config.external.tool_timeouts,
        )
        .await
    }
    .await;
    match result {
        Ok(replaced) => Json(ReplacedTools {
            version: replaced.version,
            changed: replaced.changed,
        })
        .into_response(),
        Err(error) => error.into_response(),
    }
}

async fn managed_project(
    state: &AppState,
    caller: &ExternalCaller,
) -> Result<managed::ManagedProject, Response> {
    let client_id = caller.token.claims.client_id.as_str();
    if client_id.trim().is_empty() {
        return Err(caller
            .token
            .api
            .unauthorized("the access token names no client"));
    }
    let connect = || async {
        state
            .db
            .get()
            .await
            .map_err(|error| crate::error::AppError::from(error).into_response())
    };
    if let Some(found) = managed::live(&mut *connect().await?, caller.user.id, client_id)
        .await
        .map_err(IntoResponse::into_response)?
    {
        return Ok(found);
    }
    // Making a project is the moment a stale answer matters most: a user who
    // just disconnected the app must not get a fresh project for it. No
    // connection is held while Surge answers.
    caller.token.ensure_active_now().await?;
    managed::get_or_create(&mut *connect().await?, caller.user.id, client_id)
        .await
        .map_err(IntoResponse::into_response)
}

/// `v1` mounted at `/external/v1` behind the token guard, which requires
/// `projects:use` on every route, plus the protected resource metadata at
/// `/.well-known/oauth-protected-resource/external`, which must answer
/// without a token because it is how an app finds where to get one.
pub fn router<S>(api: &Arc<ExternalApi>, v1: Router<S>, state: S) -> Router
where
    S: Clone + Send + Sync + 'static,
{
    let guarded = v1
        .layer(axum::middleware::from_fn_with_state(
            ScopeGuard::new(&api.server, Vec::<String>::new()),
            require_scope,
        ))
        .layer(Extension(Arc::clone(api)));
    Router::new()
        .nest("/external/v1", guarded)
        .with_state(state)
        .merge(metadata_router(api))
}

/// The RFC 9728 document, at the path the RFC derives from the resource URI.
/// It carries what Surge's generated one did, except that `scopes_supported`
/// lists every scope the API understands instead of only the floor.
fn metadata_router(api: &Arc<ExternalApi>) -> Router {
    let config = api.server.config();
    let document = json!({
        "resource": config.resource_uri.trim_end_matches('/'),
        "authorization_servers": [config.issuer.trim_end_matches('/')],
        "scopes_supported": ADVERTISED_SCOPES,
        "bearer_methods_supported": ["header"],
    });
    Router::new().route(
        &api.server.metadata_path(),
        get(move || async move { Json(document) }),
    )
}

/// A verified access token that introspection still answers as active.
pub struct ExternalToken {
    pub claims: ResourceClaims,
    /// The raw token, for introspecting it again.
    token: String,
    api: Arc<ExternalApi>,
}

impl ExternalToken {
    /// A 403 unless the token carries `scope`. The challenge says
    /// `insufficient_scope`; the body's `error` is `code`.
    pub fn require_scope(&self, scope: &str, code: &str) -> Result<(), Response> {
        if self.claims.has_scope(scope) {
            Ok(())
        } else {
            Err(self.api.insufficient_scope(scope, code))
        }
    }

    /// A 403 unless the token carries `models:use`, for anything that starts
    /// a run.
    pub fn require_models_use(&self) -> Result<(), Response> {
        self.require_scope(MODELS_USE, "models_scope_required")
    }

    /// Refuses the token unless introspection answered it as active within
    /// the TTL, asking again when it did not.
    pub async fn still_active(&self) -> Result<(), Response> {
        self.api.ensure_active(&self.token, &self.claims).await
    }

    /// Whether a stream opened with this token must end, as far as the
    /// token goes: it is about to expire, or introspection no longer answers
    /// it as active. An expiring token is never introspected, so the answer
    /// for one is never mistaken for the user disconnecting the app. Fails
    /// closed, as every request does: a token whose standing cannot be
    /// checked does not keep a stream open, and the app reconnects.
    pub async fn stream_check(&self) -> Option<external_events::EndReason> {
        use external_events::EndReason;
        if chrono::Utc::now().timestamp() >= self.claims.exp - EXPIRY_MARGIN.as_secs() as i64 {
            return Some(EndReason::TokenExpired);
        }
        match self.still_active().await {
            Ok(()) => None,
            Err(refused) if refused.status() == StatusCode::UNAUTHORIZED => {
                Some(EndReason::TokenInactive)
            }
            Err(_) => Some(EndReason::Unavailable),
        }
    }

    /// When a stream opened with this token must end for its expiry.
    fn stream_deadline(&self) -> tokio::time::Instant {
        let left = self.claims.exp - chrono::Utc::now().timestamp();
        let left = Duration::from_secs(left.max(0) as u64).saturating_sub(EXPIRY_MARGIN);
        tokio::time::Instant::now() + left
    }

    /// Introspects the token again, ignoring any cached answer.
    pub async fn ensure_active_now(&self) -> Result<(), Response> {
        self.api.ensure_active_now(&self.token, &self.claims).await
    }
}

impl<S: Send + Sync> FromRequestParts<S> for ExternalToken {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let AccessToken(claims) = AccessToken::from_request_parts(parts, state).await?;
        let Some(api) = parts.extensions.get::<Arc<ExternalApi>>().cloned() else {
            return Err(misconfigured());
        };
        // The guard admitted this request on this header, so it is there.
        let Some(token) = bearer(&parts.headers) else {
            return Err(misconfigured());
        };
        let token = token.to_owned();
        api.ensure_active(&token, &claims).await?;
        Ok(ExternalToken { claims, token, api })
    }
}

/// Requires `models:use`, for routes that start runs. A token without it gets
/// a 403 whose RFC 6750 challenge says `insufficient_scope` and names both
/// scopes, so the app can send the user back to consent with the full set.
/// The body's error code is `models_scope_required`, which is what the
/// integrator docs promise for a run refused for want of this scope. Take it before
/// [`ExternalCaller`] so the scope is refused before the user is looked up.
pub struct ModelsUse(#[allow(dead_code)] pub ExternalToken);

impl<S: Send + Sync> FromRequestParts<S> for ModelsUse {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let token = ExternalToken::from_request_parts(parts, state).await?;
        token.require_models_use()?;
        Ok(ModelsUse(token))
    }
}

/// The user an external request acts for, with the token it came with.
pub struct ExternalCaller {
    pub token: ExternalToken,
    pub user: User,
}

impl FromRequestParts<AppState> for ExternalCaller {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let token = ExternalToken::from_request_parts(parts, state).await?;
        let identity_id: Uuid = token.claims.sub.parse().map_err(|_| {
            token
                .api
                .unauthorized("the access token's subject is not an identity")
        })?;
        // The same lookup the UI's sessions use, so a user who never opened
        // Faber's UI is provisioned here exactly as on their first login.
        let user = SurgeIdentity { identity_id }
            .resolve_user(state)
            .await
            .map_err(IntoResponse::into_response)?;
        tracing::Span::current().record("user_id", tracing::field::display(user.id));
        touch(state, &token, user.id).await;
        Ok(ExternalCaller { token, user })
    }
}

/// Records that the app used its managed project for this user, so the idle
/// sweep leaves it be. Written at most once per [`TOUCH_EVERY`] per user and
/// app in this process, and the write itself skips a recent enough stamp, so
/// several processes add little. A failure only goes to the logs: the request
/// itself is fine.
async fn touch(state: &AppState, token: &ExternalToken, user: Uuid) {
    let key = (user, token.claims.client_id.clone());
    if token.api.touched.contains_key(&key) {
        return;
    }
    let touched = async {
        let mut conn = state.db.get().await?;
        managed::touch(&mut conn, user, &key.1, TOUCH_EVERY).await
    }
    .await;
    match touched {
        Ok(()) => token.api.touched.insert(key, ()).await,
        Err(error) => tracing::warn!(%error, "a managed project's last use was not recorded"),
    }
}

/// The credentials of an `Authorization: Bearer` header, the scheme matched
/// case-insensitively as the guard matches it.
fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    Some(token.trim()).filter(|token| !token.is_empty())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use axum::{body::Body, http::Request, routing::get};
    use jsonwebtoken::{Algorithm, EncodingKey, Header};
    use tower::ServiceExt as _;

    use super::*;

    /// A P-256 key made for these tests only, and the coordinates of its
    /// public half as the fake authorization server publishes them.
    const TEST_KEY: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg+bbc9bhsoJtAB9T3
mnWF3n2OBYcfZEI72lLYaD+A7DqhRANCAAQwy+Sg7W/W4hGKPdglCxHlpgrCxh0S
g1utuTipYWBty/q/A3aWu2kwYz2m16YzaEjJhtdjQvxo+KnSeG6aC2NA
-----END PRIVATE KEY-----
";
    const TEST_X: &str = "MMvkoO1v1uIRij3YJQsR5aYKwsYdEoNbrbk4qWFgbcs";
    const TEST_Y: &str = "-r8Ddpa7aTBjPabXpjNoSMmG12NC_Gj4qdJ4bpoLY0A";
    const KID: &str = "test-key";
    const RESOURCE: &str = "https://faber.example/external";
    const SERVICE_TOKEN: &str = "svc_test";

    /// A stand-in for Surge: metadata, JWKS, and an introspection endpoint
    /// whose answer the test controls and whose calls it counts.
    struct FakeSurge {
        issuer: String,
        introspections: Arc<AtomicUsize>,
        active: Arc<AtomicBool>,
    }

    async fn fake_surge() -> FakeSurge {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let issuer = format!("http://{}", listener.local_addr().unwrap());
        let introspections = Arc::new(AtomicUsize::new(0));
        let active = Arc::new(AtomicBool::new(true));
        let metadata = json!({
            "issuer": issuer,
            "jwks_uri": format!("{issuer}/oauth2/jwks.json"),
            "introspection_endpoint": format!("{issuer}/oauth2/introspect"),
        });
        let (count, answer) = (Arc::clone(&introspections), Arc::clone(&active));
        let app = Router::new()
            .route(
                "/.well-known/oauth-authorization-server",
                get(move || async move { Json(metadata) }),
            )
            .route(
                "/oauth2/jwks.json",
                get(|| async {
                    Json(json!({ "keys": [{
                        "kty": "EC", "crv": "P-256", "alg": "ES256", "use": "sig",
                        "kid": KID, "x": TEST_X, "y": TEST_Y,
                    }] }))
                }),
            )
            .route(
                "/oauth2/introspect",
                axum::routing::post(move |headers: HeaderMap, body: String| async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    let authorized = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|value| value.to_str().ok())
                        == Some(&format!("Bearer {SERVICE_TOKEN}"));
                    assert!(authorized, "introspection must send the service token");
                    assert!(body.starts_with("token="), "{body}");
                    Json(json!({ "active": answer.load(Ordering::SeqCst) }))
                }),
            );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        FakeSurge {
            issuer,
            introspections,
            active,
        }
    }

    fn api(issuer: &str) -> Arc<ExternalApi> {
        ExternalApi::from_settings(
            &ExternalSettings {
                issuer: Some(issuer.to_owned()),
                resource_uri: Some(RESOURCE.to_owned()),
                introspect_ttl: Duration::from_secs(60),
                jwks_cache_ttl: Duration::from_secs(60),
                idle_retire: Duration::from_secs(60),
                retired_keep: Duration::from_secs(60),
                tool_timeouts: Default::default(),
            },
            Some(SERVICE_TOKEN),
        )
        .unwrap()
        .unwrap()
    }

    /// The external router with one route that echoes what the extractor saw.
    fn app(api: &Arc<ExternalApi>) -> Router {
        let v1 = Router::new()
            .route(
                "/probe",
                get(|token: ExternalToken| async move {
                    Json(json!({ "sub": token.claims.sub, "client_id": token.claims.client_id }))
                }),
            )
            .route("/run", get(|_: ModelsUse| async { "started" }));
        router(api, v1, ())
    }

    fn mint(issuer: &str, aud: &str, scope: &str, jti: &str) -> String {
        mint_expiring(
            issuer,
            aud,
            scope,
            jti,
            chrono::Utc::now().timestamp() + 600,
        )
    }

    fn mint_expiring(issuer: &str, aud: &str, scope: &str, jti: &str, exp: i64) -> String {
        let now = chrono::Utc::now().timestamp();
        let mut header = Header::new(Algorithm::ES256);
        header.typ = Some("at+jwt".to_owned());
        header.kid = Some(KID.to_owned());
        let claims = json!({
            "iss": issuer, "sub": "00000000-0000-0000-0000-000000000001", "aud": aud,
            "client_id": "app_client", "scope": scope, "sid": "s", "jti": jti,
            "iat": now, "exp": exp,
        });
        let key = {
            use base64::Engine as _;
            let body: String = TEST_KEY
                .lines()
                .filter(|line| !line.starts_with("-----"))
                .collect();
            let der = base64::engine::general_purpose::STANDARD
                .decode(body)
                .unwrap();
            EncodingKey::from_ec_der(&der)
        };
        jsonwebtoken::encode(&header, &claims, &key).unwrap()
    }

    async fn call(app: &Router, uri: &str, headers: &[(header::HeaderName, String)]) -> Response {
        let mut request = Request::get(uri);
        for (name, value) in headers {
            request = request.header(name, value);
        }
        app.clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    fn bearer_header(token: &str) -> (header::HeaderName, String) {
        (header::AUTHORIZATION, format!("Bearer {token}"))
    }

    fn challenge(response: &Response) -> String {
        response
            .headers()
            .get(header::WWW_AUTHENTICATE)
            .expect("a challenge")
            .to_str()
            .unwrap()
            .to_owned()
    }

    const METADATA_URL: &str =
        "https://faber.example/.well-known/oauth-protected-resource/external";

    #[tokio::test]
    async fn a_request_without_a_bearer_token_is_challenged_toward_the_metadata() {
        let surge = fake_surge().await;
        let app = app(&api(&surge.issuer));

        let response = call(&app, "/external/v1/probe", &[]).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let challenge = challenge(&response);
        assert!(
            challenge.contains(&format!("resource_metadata=\"{METADATA_URL}\"")),
            "{challenge}"
        );
        assert!(challenge.contains("scope=\"projects:use\""), "{challenge}");
    }

    /// A browser session is not an app's authority, whether it comes as the
    /// cookie or as the opaque session token `/api/*` accepts as a bearer.
    #[tokio::test]
    async fn a_surge_session_gets_no_access() {
        let surge = fake_surge().await;
        let app = app(&api(&surge.issuer));

        let cookie = (header::COOKIE, "surge_session=sess_abc".to_owned());
        let response = call(&app, "/external/v1/probe", &[cookie]).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let response = call(&app, "/external/v1/probe", &[bearer_header("sess_abc")]).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(challenge(&response).contains("invalid_token"));
        assert_eq!(surge.introspections.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn the_metadata_is_served_without_a_token() {
        let surge = fake_surge().await;
        let app = app(&api(&surge.issuer));

        let response = call(&app, "/.well-known/oauth-protected-resource/external", &[]).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let metadata: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(metadata["resource"], RESOURCE);
        assert_eq!(metadata["authorization_servers"], json!([surge.issuer]));
        assert_eq!(
            metadata["scopes_supported"],
            json!(["projects:use", "models:use"])
        );
        assert_eq!(metadata["bearer_methods_supported"], json!(["header"]));
    }

    #[tokio::test]
    async fn a_run_route_wants_models_use_and_says_so() {
        let surge = fake_surge().await;
        let app = app(&api(&surge.issuer));

        let narrow = mint(&surge.issuer, RESOURCE, "projects:use", "m1");
        let response = call(&app, "/external/v1/run", &[bearer_header(&narrow)]).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let challenge = challenge(&response);
        assert!(challenge.starts_with("Bearer "), "{challenge}");
        assert!(
            challenge.contains("error=\"insufficient_scope\""),
            "{challenge}"
        );
        assert!(
            challenge.contains("scope=\"projects:use models:use\""),
            "{challenge}"
        );
        assert!(
            challenge.contains(&format!("resource_metadata=\"{METADATA_URL}\"")),
            "{challenge}"
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"], "models_scope_required");
        assert_eq!(body["scope"], "projects:use models:use");

        let wide = mint(&surge.issuer, RESOURCE, "projects:use models:use", "m2");
        let response = call(&app, "/external/v1/run", &[bearer_header(&wide)]).await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    async fn body_of(response: Response) -> serde_json::Value {
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    /// Opening a session starts a run only with a message, and only then
    /// needs `models:use` and a model.
    #[tokio::test]
    async fn opening_with_a_message_wants_models_use_and_a_model() {
        let surge = fake_surge().await;
        let api = api(&surge.issuer);
        let token = |scope: &str, jti: &str| {
            let raw = mint(&surge.issuer, RESOURCE, scope, jti);
            let api = Arc::clone(&api);
            async move {
                let claims = api.server.verify(&raw).await.unwrap();
                ExternalToken {
                    claims,
                    token: raw,
                    api,
                }
            }
        };
        let narrow = token("projects:use", "o1").await;
        let wide = token("projects:use models:use", "o2").await;
        let body =
            |value: serde_json::Value| -> OpenSession { serde_json::from_value(value).unwrap() };

        let bare = body(json!({ "key": "chat/1" }));
        assert!(first_run(&narrow, &bare).unwrap().is_none());

        let unnamed = body(json!({ "key": "chat/1", "message": "hi" }));
        let refused = first_run(&narrow, &unnamed).unwrap_err();
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        assert!(challenge(&refused).contains("error=\"insufficient_scope\""));
        assert_eq!(body_of(refused).await["error"], "models_scope_required");

        let refused = first_run(&wide, &unnamed).unwrap_err();
        assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body_of(refused).await["code"], "model_required");

        let named =
            body(json!({ "key": "chat/1", "message": "hi", "model": "fast", "effort": "high" }));
        let refused = first_run(&narrow, &named).unwrap_err();
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        let (message, choice) = first_run(&wide, &named).unwrap().unwrap();
        assert_eq!(message, "hi");
        assert_eq!(
            choice,
            model_choice::ModelChoice {
                model: "fast".into(),
                effort: Some("high".into())
            }
        );
    }

    /// A stream's token check: an expiring token ends the stream without
    /// being introspected, so its answer cannot retire the project; an
    /// inactive one ends it as inactive, and one Surge cannot be asked about
    /// ends it too.
    #[tokio::test]
    async fn a_stream_ends_before_its_token_expires_and_when_it_turns_inactive() {
        let surge = fake_surge().await;
        let api = api(&surge.issuer);
        let told = Arc::new(Told::default());
        api.on_inactive(told.clone());
        let token = |jti: &str, exp: i64| {
            let raw = mint_expiring(&surge.issuer, RESOURCE, "projects:use", jti, exp);
            let api = Arc::clone(&api);
            async move {
                let claims = api.server.verify(&raw).await.unwrap();
                ExternalToken {
                    claims,
                    token: raw,
                    api,
                }
            }
        };
        let now = chrono::Utc::now().timestamp();

        let fresh = token("s1", now + 600).await;
        assert_eq!(fresh.stream_check().await, None);
        assert!(fresh.stream_deadline() > tokio::time::Instant::now() + Duration::from_secs(500));
        let calls = surge.introspections.load(Ordering::SeqCst);

        surge.active.store(false, Ordering::SeqCst);
        let expiring = token("s2", now + 10).await;
        assert!(expiring.stream_deadline() <= tokio::time::Instant::now());
        assert_eq!(
            expiring.stream_check().await,
            Some(external_events::EndReason::TokenExpired)
        );
        assert_eq!(surge.introspections.load(Ordering::SeqCst), calls);
        assert!(told.0.lock().unwrap().is_empty());

        let revoked = token("s3", now + 600).await;
        assert_eq!(
            revoked.stream_check().await,
            Some(external_events::EndReason::TokenInactive)
        );
        assert_eq!(told.0.lock().unwrap().len(), 1);

        let unreachable = ExternalToken {
            api: Arc::new(ExternalApi {
                introspection_endpoint: OnceCell::new_with(Some("http://127.0.0.1:9/".to_owned())),
                server: Arc::clone(&api.server),
                issuer: api.issuer.clone(),
                service_token: api.service_token.clone(),
                http: api.http.clone(),
                active: Cache::new(10),
                on_inactive: std::sync::OnceLock::new(),
                touched: Cache::new(10),
            }),
            ..token("s4", now + 600).await
        };
        assert_eq!(
            unreachable.stream_check().await,
            Some(external_events::EndReason::Unavailable)
        );
    }

    /// Axum refuses conflicting routes when they are added, so building the
    /// real router is the check that every route has a place.
    #[test]
    fn the_v1_routes_build() {
        let _ = v1_routes();
    }

    #[test]
    fn a_message_body_names_its_model_inline() {
        let parsed: SendMessage = serde_json::from_value(
            json!({ "message": "hi", "dedupe_id": "m1", "model": "fast", "effort": "low" }),
        )
        .unwrap();
        assert_eq!(parsed.message, "hi");
        assert_eq!(parsed.dedupe_id.as_deref(), Some("m1"));
        assert_eq!(parsed.model.model, "fast");
        assert_eq!(parsed.model.effort.as_deref(), Some("low"));
        // A message always starts a run, so it always names a model.
        assert!(serde_json::from_value::<SendMessage>(json!({ "message": "hi" })).is_err());
    }

    #[tokio::test]
    async fn an_active_token_with_projects_use_gets_in_and_its_answer_is_cached() {
        let surge = fake_surge().await;
        let app = app(&api(&surge.issuer));
        let token = mint(&surge.issuer, RESOURCE, "projects:use models:use", "j1");

        for _ in 0..3 {
            let response = call(&app, "/external/v1/probe", &[bearer_header(&token)]).await;
            assert_eq!(response.status(), StatusCode::OK);
        }
        assert_eq!(
            surge.introspections.load(Ordering::SeqCst),
            1,
            "an active answer is reused within the TTL"
        );
    }

    #[tokio::test]
    async fn a_token_introspection_calls_inactive_is_refused() {
        let surge = fake_surge().await;
        surge.active.store(false, Ordering::SeqCst);
        let app = app(&api(&surge.issuer));
        let token = mint(&surge.issuer, RESOURCE, "projects:use", "j2");

        for expected_calls in 1..=2 {
            let response = call(&app, "/external/v1/probe", &[bearer_header(&token)]).await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            assert!(challenge(&response).contains("invalid_token"));
            assert_eq!(
                surge.introspections.load(Ordering::SeqCst),
                expected_calls,
                "an inactive answer is never cached"
            );
        }
    }

    /// Remembers the (subject, client) of each inactive token it was told of.
    #[derive(Default)]
    struct Told(std::sync::Mutex<Vec<(String, String)>>);

    #[async_trait::async_trait]
    impl OnInactive for Told {
        async fn inactive(&self, claims: &ResourceClaims) {
            self.0
                .lock()
                .unwrap()
                .push((claims.sub.clone(), claims.client_id.clone()));
        }
    }

    /// An inactive answer, whether on a request's own check or on a forced
    /// one, tells the hook which user and app it was, and still answers 401.
    /// A failed introspection is not an inactive answer and tells it nothing.
    #[tokio::test]
    async fn an_inactive_answer_tells_the_hook_and_answers_401() {
        let surge = fake_surge().await;
        let api = api(&surge.issuer);
        let told = Arc::new(Told::default());
        api.on_inactive(told.clone());
        let app = app(&api);
        let expected = (
            "00000000-0000-0000-0000-000000000001".to_owned(),
            "app_client".to_owned(),
        );

        let token = mint(&surge.issuer, RESOURCE, "projects:use", "h1");
        let response = call(&app, "/external/v1/probe", &[bearer_header(&token)]).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(told.0.lock().unwrap().is_empty());

        surge.active.store(false, Ordering::SeqCst);
        let forced = mint(&surge.issuer, RESOURCE, "projects:use", "h2");
        let claims = api.server.verify(&forced).await.unwrap();
        let refused = api.ensure_active_now(&forced, &claims).await.unwrap_err();
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(*told.0.lock().unwrap(), std::slice::from_ref(&expected));

        let fresh = mint(&surge.issuer, RESOURCE, "projects:use", "h3");
        let response = call(&app, "/external/v1/probe", &[bearer_header(&fresh)]).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(*told.0.lock().unwrap(), [expected.clone(), expected]);

        let unreachable = ExternalApi {
            introspection_endpoint: OnceCell::new_with(Some("http://127.0.0.1:9/".to_owned())),
            server: Arc::clone(&api.server),
            issuer: api.issuer.clone(),
            service_token: api.service_token.clone(),
            http: api.http.clone(),
            active: Cache::new(10),
            on_inactive: std::sync::OnceLock::new(),
            touched: Cache::new(10),
        };
        unreachable.on_inactive(told.clone());
        let failed = unreachable
            .ensure_active(&fresh, &claims)
            .await
            .unwrap_err();
        assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(told.0.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn the_forced_check_ignores_a_cached_active_answer() {
        let surge = fake_surge().await;
        let api = api(&surge.issuer);
        let token = mint(&surge.issuer, RESOURCE, "projects:use", "j3");
        let claims = api.server.verify(&token).await.unwrap();

        api.ensure_active(&token, &claims).await.unwrap();
        surge.active.store(false, Ordering::SeqCst);
        api.ensure_active(&token, &claims).await.unwrap();
        assert_eq!(surge.introspections.load(Ordering::SeqCst), 1);

        let refused = api.ensure_active_now(&token, &claims).await.unwrap_err();
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
        let refused = api.ensure_active(&token, &claims).await.unwrap_err();
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_token_for_another_resource_or_without_projects_use_is_refused() {
        let surge = fake_surge().await;
        let app = app(&api(&surge.issuer));

        let elsewhere = mint(
            &surge.issuer,
            "https://other.example/mcp",
            "projects:use",
            "j4",
        );
        let response = call(&app, "/external/v1/probe", &[bearer_header(&elsewhere)]).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let versioned = mint(
            &surge.issuer,
            "https://faber.example/external/v1",
            "projects:use",
            "j5",
        );
        let response = call(&app, "/external/v1/probe", &[bearer_header(&versioned)]).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let narrow = mint(&surge.issuer, RESOURCE, "models:use", "j6");
        let response = call(&app, "/external/v1/probe", &[bearer_header(&narrow)]).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(challenge(&response).contains("insufficient_scope"));

        let foreign = mint(
            "https://auth.elsewhere.example",
            RESOURCE,
            "projects:use",
            "j7",
        );
        let response = call(&app, "/external/v1/probe", &[bearer_header(&foreign)]).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(surge.introspections.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn an_unreachable_introspection_endpoint_fails_closed() {
        let surge = fake_surge().await;
        let api = api(&surge.issuer);
        let token = mint(&surge.issuer, RESOURCE, "projects:use", "j8");
        let claims = api.server.verify(&token).await.unwrap();
        // Point the client at a port nothing listens on.
        let api = ExternalApi {
            introspection_endpoint: OnceCell::new_with(Some("http://127.0.0.1:9/".to_owned())),
            server: Arc::clone(&api.server),
            issuer: api.issuer.clone(),
            service_token: api.service_token.clone(),
            http: api.http.clone(),
            active: Cache::new(10),
            on_inactive: std::sync::OnceLock::new(),
            touched: Cache::new(10),
        };
        let refused = api.ensure_active(&token, &claims).await.unwrap_err();
        assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    /// Axum checks nesting when the router is built, and `/external/v1` is
    /// mounted before any route hangs off it.
    #[tokio::test]
    async fn an_empty_v1_router_mounts() {
        let surge = fake_surge().await;
        let app = router(&api(&surge.issuer), Router::new(), ());
        let response = call(&app, "/.well-known/oauth-protected-resource/external", &[]).await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[test]
    fn a_configured_external_api_needs_the_service_token() {
        let settings = ExternalSettings {
            issuer: Some("https://auth.example".to_owned()),
            resource_uri: Some(RESOURCE.to_owned()),
            introspect_ttl: Duration::from_secs(60),
            jwks_cache_ttl: Duration::from_secs(60),
            idle_retire: Duration::from_secs(60),
            retired_keep: Duration::from_secs(60),
            tool_timeouts: Default::default(),
        };
        assert!(ExternalApi::from_settings(&settings, None).is_err());
        assert!(ExternalApi::from_settings(&settings, Some(" ")).is_err());

        let unmounted = ExternalSettings {
            issuer: None,
            ..settings
        };
        assert!(
            ExternalApi::from_settings(&unmounted, None)
                .unwrap()
                .is_none()
        );
    }
}
