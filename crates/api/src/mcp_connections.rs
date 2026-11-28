//! MCP connections: remote MCP servers whose tools a session's runs get.
//!
//! A connection is a row of `mcp_connection`: a URL, an optional bearer
//! token (encrypted under the master key, bound to the row), a scope and an
//! origin. A `session` connection serves that session and the sessions its
//! agents spawn; a `project` connection serves every session of the
//! project. An app supplies its connection through the external API
//! (`origin = 'external'`).
//!
//! At run start [`HostTools::open`] opens every connection the session has,
//! asks each for its tools, and keeps that list for the whole run, as a
//! plugin snapshot is kept. The model sees each tool as `mcp__<name>`; no
//! plugin may take the id `mcp`, so those names are the host's alone.
//!
//! - **Unreachable server.** A connection that cannot be opened or listed
//!   offers the tools it listed last time, and every call of them answers
//!   that the tool cannot be used in this run, as a degraded binding's do.
//!   One that never listed offers nothing.
//! - **Name clashes.** Two connections offering the same tool name: the
//!   older connection keeps it and the newer one's is not offered. A name
//!   that cannot be sent to a model (characters, length) is not offered.
//! - **Interrupts.** Dropping a call cancels it at the server
//!   ([`mcp::Connection::call_tool`]), so an interrupted run stops its MCP
//!   calls rather than leaving them running.
//! - **Results.** Text, cut to [`mcp::RESULT_TEXT_MAX`] bytes. An image is
//!   named in the text, as tool results carry text only.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::Utc;
use diesel::sql_types::{Bytea, Nullable, Text, Uuid as SqlUuid};
use diesel::{ExpressionMethods, QueryDsl, SelectableHelper};
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use harness::mapping::ToolResult;
use plugin::manifest::{MAX_TOOL_NAME, SEPARATOR};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::crypto::{decrypt_bound, encrypt_bound};
use crate::db::DbPool;
use crate::error::{ApiResult, AppError};
use crate::schema::mcp_connection;
use crate::state::MasterKey;

/// The id the host's MCP tools are sent under: `mcp__<name>`. Reserved
/// against plugin ids in [`plugin::manifest::check_id`].
pub const PREFIX: &str = plugin::manifest::MCP_ID;


/// A connection as a run needs it. No `Debug`: it holds the sealed token.
#[derive(Clone, diesel::Queryable, diesel::Selectable)]
#[diesel(table_name = mcp_connection)]
#[diesel(check_for_backend(diesel::pg::Pg))]
struct Row {
    id: Uuid,
    url: String,
    token_ciphertext: Option<Vec<u8>>,
    token_nonce: Option<Vec<u8>>,
    tools: Option<Value>,
}

/// One tool as kept in the row between runs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Listed {
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    input_schema: Value,
}

impl From<mcp::Tool> for Listed {
    fn from(tool: mcp::Tool) -> Self {
        Listed {
            name: tool.name,
            description: tool.description,
            input_schema: tool.input_schema,
        }
    }
}

fn aad(id: Uuid) -> String {
    format!("mcp_connection:{id}:token")
}

/// Sets the connection an app supplies for `session`, replacing the one it
/// supplied before, if any. The token is sealed before it is written.
pub async fn put_external(
    conn: &mut AsyncPgConnection,
    master_key: &MasterKey,
    session: Uuid,
    url: &str,
    token: Option<&SecretString>,
) -> ApiResult<Uuid> {
    let id = Uuid::now_v7();
    let sealed = token
        .map(|token| {
            encrypt_bound(
                token.expose_secret().as_bytes(),
                master_key.as_bytes(),
                &aad(id),
            )
        })
        .transpose()
        .map_err(|error| {
            tracing::error!(%session, %error, "could not seal an MCP token");
            AppError::Internal
        })?;
    let (ciphertext, nonce) = sealed.unzip();
    // One statement, so two opens racing on one session leave one row
    // rather than a unique-index failure. The id is replaced too: the token
    // is sealed to it.
    diesel::sql_query(
        "INSERT INTO mcp_connection \
           (id, scope, session_id, origin, url, token_ciphertext, token_nonce) \
         VALUES ($1, 'session', $2, 'external', $3, $4, $5) \
         ON CONFLICT (session_id) WHERE origin = 'external' AND scope = 'session' \
         DO UPDATE SET id = EXCLUDED.id, url = EXCLUDED.url, \
           token_ciphertext = EXCLUDED.token_ciphertext, token_nonce = EXCLUDED.token_nonce, \
           tools = NULL, created_at = now(), updated_at = now()",
    )
    .bind::<SqlUuid, _>(id)
    .bind::<SqlUuid, _>(session)
    .bind::<Text, _>(url)
    .bind::<Nullable<Bytea>, _>(ciphertext)
    .bind::<Nullable<Bytea>, _>(nonce)
    .execute(conn)
    .await
    .map_err(|err| AppError::db(err, "mcp_connections.put_external"))?;
    Ok(id)
}

/// The egress guard MCP connections are held to in this deployment.
pub fn egress(config: &crate::config::Config) -> mcp::Egress {
    if config.mcp_allow_local {
        mcp::Egress::allow_local()
    } else {
        mcp::Egress::strict()
    }
}

/// Bytes of URL a connection may have, as the table holds it to.
pub const URL_MAX: usize = 2048;
/// Bytes of token a connection may have.
pub const TOKEN_MAX: usize = 8 * 1024;

/// Why a supplied connection was refused. Its text goes back to whoever
/// supplied it, and never carries the token.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Unsupplied {
    #[error("`url` is not a URL")]
    BadUrl,
    #[error("`url` is over {URL_MAX} bytes")]
    LongUrl,
    #[error("`url` is refused: {0}")]
    Refused(mcp::Refused),
    #[error("`token` must be 1 to {TOKEN_MAX} bytes of printable ASCII without spaces")]
    BadToken,
}

/// Checks a connection someone supplies before it is written: the URL as
/// the egress guard will hold it to at every run (whatever needs no
/// network), and a token that can go in an `Authorization` header. Nothing
/// is resolved here; the guard resolves when a run opens the connection.
pub fn check_supplied(
    url: &str,
    token: Option<&str>,
    egress: mcp::Egress,
) -> Result<(), Unsupplied> {
    if url.len() > URL_MAX {
        return Err(Unsupplied::LongUrl);
    }
    let parsed = url::Url::parse(url).map_err(|_| Unsupplied::BadUrl)?;
    egress.check_url(&parsed).map_err(Unsupplied::Refused)?;
    if let Some(token) = token {
        let printable = token.bytes().all(|byte| byte.is_ascii_graphic());
        if token.is_empty() || token.len() > TOKEN_MAX || !printable {
            return Err(Unsupplied::BadToken);
        }
    }
    Ok(())
}

/// The connections a run of `session` gets: its own, `parent`'s, and its
/// project's, oldest first.
async fn load(
    conn: &mut AsyncPgConnection,
    session: Uuid,
    parent: Option<Uuid>,
    project: Option<Uuid>,
) -> ApiResult<Vec<Row>> {
    let sessions: Vec<Uuid> = std::iter::once(session).chain(parent).collect();
    let mut query = mcp_connection::table
        .filter(mcp_connection::session_id.eq_any(sessions))
        .into_boxed();
    if let Some(project) = project {
        query = query.or_filter(mcp_connection::project_id.eq(project));
    }
    query
        .order((mcp_connection::created_at.asc(), mcp_connection::id.asc()))
        .select(Row::as_select())
        .load(conn)
        .await
        .map_err(|err| AppError::db(err, "mcp_connections.load"))
}

/// The session whose session-scoped connections a run of `session` shares:
/// the agent that spawned it, unless the agent's plugins were narrowed for
/// it without naming [`PREFIX`], as a spawned session's plugin bindings are
/// narrowed.
pub fn shared_parent(session: &crate::models::session::Session) -> Option<Uuid> {
    let allowed = session
        .agent_plugins
        .as_deref()
        .is_none_or(|plugins| plugins.iter().any(|plugin| plugin == PREFIX));
    session.parent_session_id.filter(|_| allowed)
}

/// How a run reaches its connections.
#[derive(Clone)]
pub struct Opener {
    pub db: DbPool,
    pub master_key: Arc<MasterKey>,
    pub egress: mcp::Egress,
    pub limits: mcp::Limits,
}

enum Route {
    Live {
        connection: Arc<mcp::Connection>,
        tool: String,
    },
    /// The server could not be reached when the run started.
    Unavailable,
}

/// A run's MCP tools: what the model is offered, and where each call goes.
#[derive(Default)]
pub struct HostTools {
    pub tools: Vec<llm::ToolDef>,
    routes: HashMap<String, Route>,
}

impl HostTools {
    /// Opens `session`'s connections and lists their tools. A connection
    /// that fails is logged and degraded; only the database failing fails
    /// the run. `parent` is the session whose connections a spawned session
    /// shares (see [`shared_parent`]).
    pub async fn open(
        opener: &Opener,
        run: Uuid,
        session: Uuid,
        parent: Option<Uuid>,
        project: Option<Uuid>,
    ) -> ApiResult<HostTools> {
        let rows = {
            let mut conn = opener.db.get().await?;
            load(&mut conn, session, parent, project).await?
        };
        if rows.is_empty() {
            return Ok(HostTools::default());
        }
        let opened = futures::future::join_all(rows.iter().map(|row| connect(opener, row))).await;

        let mut host = HostTools::default();
        for (row, opened) in rows.iter().zip(opened) {
            let (listed, connection) = match opened {
                Ok((connection, tools)) => {
                    let listed: Vec<Listed> = tools.into_iter().map(Listed::from).collect();
                    remember(opener, row, &listed).await;
                    (listed, Some(Arc::new(connection)))
                }
                Err(error) => {
                    tracing::warn!(
                        %run,
                        %session,
                        connection = %row.id,
                        %error,
                        "an MCP connection could not be opened; its tools are unavailable this run"
                    );
                    let last = row
                        .tools
                        .clone()
                        .and_then(|tools| serde_json::from_value(tools).ok())
                        .unwrap_or_default();
                    (last, None)
                }
            };
            host.add(run, row.id, listed, connection);
        }
        Ok(host)
    }

    fn add(
        &mut self,
        run: Uuid,
        connection_id: Uuid,
        listed: Vec<Listed>,
        connection: Option<Arc<mcp::Connection>>,
    ) {
        let mut seen = HashSet::new();
        for tool in listed {
            let sent = format!("{PREFIX}{SEPARATOR}{}", tool.name);
            let refused = if !sendable(&tool.name, &sent) {
                Some("its name cannot be sent to a model")
            } else if !tool.input_schema.is_object() {
                Some("its input schema is not an object")
            } else if self.routes.contains_key(&sent) || !seen.insert(sent.clone()) {
                Some("an older connection of this session offers a tool of that name")
            } else {
                None
            };
            if let Some(reason) = refused {
                tracing::warn!(%run, connection = %connection_id, tool = %tool.name, reason, "an MCP tool is not offered");
                continue;
            }
            self.tools.push(llm::ToolDef {
                name: sent.clone(),
                description: tool.description.unwrap_or_default(),
                input_schema: tool.input_schema,
            });
            let route = match &connection {
                Some(connection) => Route::Live {
                    connection: Arc::clone(connection),
                    tool: tool.name,
                },
                None => Route::Unavailable,
            };
            self.routes.insert(sent, route);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.routes.is_empty()
    }

    /// Whether `name` is one of these tools.
    pub fn offers(&self, name: &str) -> bool {
        self.routes.contains_key(name)
    }

    /// Answers a call of one of the tools; see [`HostTools::offers`].
    pub async fn invoke(&self, name: &str, input: Value) -> ToolResult {
        let Some(route) = self.routes.get(name) else {
            return failed(format!("`{name}` is not a tool in this session."));
        };
        let (connection, tool) = match route {
            Route::Live { connection, tool } => (connection, tool),
            Route::Unavailable => {
                return failed(format!(
                    "`{name}` cannot be used in this run because its MCP server could not be \
                     reached when the run started. Your call did not cause this, so do not retry \
                     it in this run. Tell the user."
                ));
            }
        };
        let Value::Object(arguments) = input else {
            return failed(format!("`{name}` takes a JSON object as its input."));
        };
        match connection.call_tool(tool, arguments, None).await {
            Ok(outcome) => ToolResult {
                content: outcome.text(),
                is_error: outcome.is_error,
            },
            Err(mcp::Error::Server(message)) => {
                failed(format!("`{name}` refused the call: {message}"))
            }
            Err(mcp::Error::Timeout(after)) => failed(format!(
                "`{name}` did not answer within {} seconds, and the call was cancelled.",
                after.as_secs()
            )),
            Err(error) => {
                tracing::warn!(tool = %name, %error, "an MCP call failed");
                failed(format!(
                    "`{name}` could not be reached: the connection to its MCP server failed. \
                     Your call did not cause this."
                ))
            }
        }
    }
}

fn failed(content: String) -> ToolResult {
    ToolResult {
        content,
        is_error: true,
    }
}

/// What every model wire accepts in a tool name, as plugin tool names are
/// held to: ASCII letters, digits, `_` and `-`, not starting with `_`, and
/// the sent name within [`MAX_TOOL_NAME`].
fn sendable(name: &str, sent: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('_')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        && sent.len() <= MAX_TOOL_NAME
}

async fn connect(opener: &Opener, row: &Row) -> Result<(mcp::Connection, Vec<mcp::Tool>), String> {
    let credential: Box<dyn mcp::Credential> = match (&row.token_ciphertext, &row.token_nonce) {
        (Some(ciphertext), Some(nonce)) => {
            let token = decrypt_bound(
                ciphertext,
                nonce,
                opener.master_key.as_bytes(),
                &aad(row.id),
            )
            .map_err(|error| format!("the token could not be unsealed: {error}"))?;
            let token = String::from_utf8(token).map_err(|_| "the token is not text".to_owned())?;
            Box::new(mcp::StaticBearer::new(SecretString::from(token)))
        }
        _ => Box::new(mcp::Anonymous),
    };
    // The URL was held to its supplier's policy when it was written; every
    // connection is held to the egress guard each time it opens.
    let connection = mcp::Connection::open(
        &row.url,
        credential.as_ref(),
        &mcp::AnyUrl,
        opener.egress,
        opener.limits,
    )
    .await
    .map_err(|error| error.to_string())?;
    let tools = connection
        .list_tools()
        .await
        .map_err(|error| error.to_string())?;
    Ok((connection, tools))
}

/// Keeps what a server listed, for the next run that cannot reach it. A
/// failure here costs only that fallback, so it is logged, not raised.
async fn remember(opener: &Opener, row: &Row, listed: &[Listed]) {
    let value = match serde_json::to_value(listed) {
        Ok(value) => value,
        Err(error) => {
            return tracing::warn!(connection = %row.id, %error, "unserializable MCP tool list");
        }
    };
    if row.tools.as_ref() == Some(&value) {
        return;
    }
    let written = async {
        let mut conn = opener.db.get().await?;
        diesel::update(mcp_connection::table.find(row.id))
            .set((
                mcp_connection::tools.eq(Some(value)),
                mcp_connection::updated_at.eq(Utc::now()),
            ))
            .execute(&mut conn)
            .await
            .map_err(|err| AppError::db(err, "mcp_connections.remember"))?;
        Ok::<_, AppError>(())
    };
    if let Err(error) = written.await {
        tracing::warn!(connection = %row.id, %error, "could not keep an MCP tool list");
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn listed(name: &str) -> Listed {
        Listed {
            name: name.into(),
            description: Some(format!("does {name}")),
            input_schema: json!({"type": "object"}),
        }
    }

    #[test]
    fn supplied_connections_are_checked() {
        let strict = mcp::Egress::strict();
        assert_eq!(
            check_supplied("https://tools.example.com/mcp", Some("abc.DEF-1"), strict),
            Ok(())
        );
        assert_eq!(
            check_supplied("https://tools.example.com/mcp", None, strict),
            Ok(())
        );
        assert_eq!(
            check_supplied("not a url", Some("t"), strict),
            Err(Unsupplied::BadUrl)
        );
        assert_eq!(
            check_supplied(
                &format!("https://example.com/{}", "a".repeat(URL_MAX)),
                None,
                strict
            ),
            Err(Unsupplied::LongUrl)
        );
        assert_eq!(
            check_supplied("http://tools.example.com/mcp", None, strict),
            Err(Unsupplied::Refused(mcp::Refused::Scheme))
        );
        assert!(matches!(
            check_supplied("https://169.254.169.254/mcp", None, strict),
            Err(Unsupplied::Refused(mcp::Refused::Address(_)))
        ));
        for token in ["", "has space", "new\nline", "ünï"] {
            assert_eq!(
                check_supplied("https://tools.example.com/mcp", Some(token), strict),
                Err(Unsupplied::BadToken),
                "{token:?}"
            );
        }
        assert_eq!(
            check_supplied(
                "http://127.0.0.1:8080/mcp",
                Some("t"),
                mcp::Egress::allow_local()
            ),
            Ok(())
        );
    }

    #[test]
    fn names_are_prefixed_and_checked() {
        let mut host = HostTools::default();
        host.add(
            Uuid::nil(),
            Uuid::nil(),
            vec![
                listed("build"),
                listed("has.dot"),
                listed("_leading"),
                listed(&"x".repeat(60)),
                Listed {
                    input_schema: json!("nope"),
                    ..listed("bad_schema")
                },
                listed("build"),
            ],
            None,
        );
        let names: Vec<_> = host.tools.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(names, ["mcp__build"]);
        assert_eq!(host.tools[0].description, "does build");
    }

    #[test]
    fn the_older_connection_keeps_a_clashing_name() {
        let mut host = HostTools::default();
        host.add(Uuid::nil(), Uuid::nil(), vec![listed("build")], None);
        host.add(
            Uuid::nil(),
            Uuid::max(),
            vec![listed("build"), listed("paint")],
            None,
        );
        let names: Vec<_> = host.tools.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(names, ["mcp__build", "mcp__paint"]);
    }

    #[tokio::test]
    async fn an_unreachable_connection_answers_unavailable() {
        let mut host = HostTools::default();
        host.add(Uuid::nil(), Uuid::nil(), vec![listed("build")], None);
        assert!(host.offers("mcp__build"));
        let answer = host.invoke("mcp__build", json!({})).await;
        assert!(answer.is_error);
        assert!(answer.content.contains("could not be reached"));
        assert!(!host.offers("plugin__build"));
    }

    mod database {
        use std::sync::Arc;

        use axum::extract::Request;
        use axum::http::StatusCode;
        use axum::middleware::{self, Next};
        use axum::response::IntoResponse;
        use diesel_migrations::MigrationHarness;
        use rmcp::ServerHandler;
        use rmcp::model::{
            CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
            ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
        };
        use rmcp::service::{MaybeSendFuture, RequestContext, RoleServer};
        use rmcp::transport::streamable_http_server::{
            StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
        };
        use serde_json::json;

        use super::super::*;
        use crate::plugins::daemon::fixture::Fixture;

        #[derive(Clone)]
        struct Echo;

        impl ServerHandler for Echo {
            fn get_info(&self) -> ServerConfig {
                ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            }

            fn list_tools(
                &self,
                _request: Option<PaginatedRequestParams>,
                _context: RequestContext<RoleServer>,
            ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + MaybeSendFuture + '_
            {
                let Value::Object(schema) = json!({"type": "object"}) else {
                    unreachable!()
                };
                std::future::ready(Ok(ListToolsResult::with_all_items(vec![Tool::new(
                    "echo",
                    "echoes",
                    Arc::new(schema),
                )])))
            }

            fn call_tool(
                &self,
                request: CallToolRequestParams,
                _context: RequestContext<RoleServer>,
            ) -> impl Future<Output = Result<CallToolResponse, ErrorData>> + MaybeSendFuture + '_
            {
                let text = request
                    .arguments
                    .and_then(|args| args.get("text").cloned())
                    .and_then(|text| text.as_str().map(str::to_owned))
                    .unwrap_or_default();
                std::future::ready(Ok(
                    CallToolResult::success(vec![ContentBlock::text(text)]).into()
                ))
            }
        }

        /// An MCP server that wants `Bearer tok`.
        async fn serve() -> String {
            let service: StreamableHttpService<Echo, LocalSessionManager> =
                StreamableHttpService::new(
                    || Ok(Echo),
                    Default::default(),
                    StreamableHttpServerConfig::default(),
                );
            let router =
                axum::Router::new()
                    .nest_service("/mcp", service)
                    .layer(middleware::from_fn(
                        |request: Request, next: Next| async move {
                            let authorized = request
                                .headers()
                                .get("authorization")
                                .is_some_and(|value| value == "Bearer tok");
                            if authorized {
                                next.run(request).await
                            } else {
                                StatusCode::UNAUTHORIZED.into_response()
                            }
                        },
                    ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, router).await });
            format!("http://{address}/mcp")
        }

        fn migrate() {
            use diesel::Connection;
            let url = std::env::var("DATABASE_URL").expect("set DATABASE_URL (see .env)");
            diesel::PgConnection::establish(&url)
                .unwrap()
                .run_pending_migrations(crate::MIGRATIONS)
                .unwrap();
        }

        fn opener(pool: &DbPool) -> Opener {
            Opener {
                db: pool.clone(),
                master_key: Arc::new(MasterKey::new([7; 32])),
                egress: mcp::Egress::allow_local(),
                limits: mcp::Limits::default(),
            }
        }

        async fn host(opener: &Opener, session: Uuid, parent: Option<Uuid>) -> HostTools {
            HostTools::open(opener, Uuid::now_v7(), session, parent, None)
                .await
                .unwrap()
        }

        #[tokio::test]
        #[ignore = "needs the database: set DATABASE_URL"]
        async fn a_session_gets_its_connections_tools() {
            migrate();
            let fixture = Fixture::new(2).await;
            let (session, other) = (fixture.sessions[0], fixture.sessions[1]);
            let opener = opener(&fixture.pool);
            let url = serve().await;
            let token = SecretString::from("tok");
            let mut conn = fixture.pool.get().await.unwrap();
            // Replacing: only the second is kept.
            put_external(
                &mut conn,
                &opener.master_key,
                session,
                "http://127.0.0.1:9/mcp",
                None,
            )
            .await
            .unwrap();
            let id = put_external(&mut conn, &opener.master_key, session, &url, Some(&token))
                .await
                .unwrap();
            let rows = load(&mut conn, session, None, None).await.unwrap();
            assert_eq!(rows.len(), 1);

            // Two opens racing on another session leave one row.
            let racing = (0..4).map(|_| {
                let (pool, key) = (fixture.pool.clone(), Arc::clone(&opener.master_key));
                tokio::spawn(async move {
                    let mut conn = pool.get().await.unwrap();
                    put_external(&mut conn, &key, other, "https://a.example/mcp", None)
                        .await
                        .unwrap()
                })
            });
            for raced in futures::future::join_all(racing).await {
                raced.unwrap();
            }
            assert_eq!(load(&mut conn, other, None, None).await.unwrap().len(), 1);
            diesel::sql_query("DELETE FROM mcp_connection WHERE session_id = $1")
                .bind::<SqlUuid, _>(other)
                .execute(&mut conn)
                .await
                .unwrap();
            let sealed = rows[0].token_ciphertext.clone().unwrap();
            assert!(!sealed.windows(3).any(|window| window == b"tok"));

            let tools = host(&opener, session, None).await;
            let names: Vec<_> = tools.tools.iter().map(|tool| tool.name.as_str()).collect();
            assert_eq!(names, ["mcp__echo"]);
            let answer = tools.invoke("mcp__echo", json!({"text": "hello"})).await;
            assert_eq!((answer.content.as_str(), answer.is_error), ("hello", false));

            // Another session has none; a child of this one has its parent's.
            assert!(host(&opener, other, None).await.is_empty());
            assert!(
                host(&opener, other, Some(session))
                    .await
                    .offers("mcp__echo")
            );

            // The list was kept, so a run that cannot reach the server still
            // offers the tool, and says it is unavailable.
            diesel::sql_query("UPDATE mcp_connection SET url = $1 WHERE id = $2")
                .bind::<Text, _>("http://127.0.0.1:9/mcp")
                .bind::<SqlUuid, _>(id)
                .execute(&mut conn)
                .await
                .unwrap();
            let degraded = host(&opener, session, None).await;
            assert!(degraded.offers("mcp__echo"));
            let answer = degraded.invoke("mcp__echo", json!({"text": "hello"})).await;
            assert!(answer.is_error && answer.content.contains("could not be reached"));

            // A token under another key does not open.
            diesel::sql_query("UPDATE mcp_connection SET url = $1 WHERE id = $2")
                .bind::<Text, _>(url.as_str())
                .bind::<SqlUuid, _>(id)
                .execute(&mut conn)
                .await
                .unwrap();
            let wrong = Opener {
                master_key: Arc::new(MasterKey::new([8; 32])),
                ..opener.clone()
            };
            let answer = host(&wrong, session, None)
                .await
                .invoke("mcp__echo", json!({}))
                .await;
            assert!(answer.is_error);

            drop(conn);
            fixture.cleanup().await;
        }
    }
}
