//! The integration binding: how a third-party app serves tools to its managed
//! project.
//!
//! A managed project has one binding of type `integration:<client_id>`
//! (see [`managed::integration_type`]). Its config is the app's toolset, a
//! JSON array of [`IntegrationTool`]. The app replaces the whole set with
//! `PUT /external/v1/projects/{id}/tools`; every check on it runs there, once,
//! so a stored toolset is always one that passed.
//!
//! Replacing the toolset bumps the binding's version. A running session keeps
//! the snapshot it started its run with, and the diff against it at the next
//! run start is what brings the new tools in, so a run never sees its tools
//! change underneath it.
//!
//! Calling the tools (the `tool_call` event and the result that answers it)
//! is [`crate::remote_tools`], the plugin every integration binding resolves
//! to.

use axum::http::StatusCode;
use diesel::OptionalExtension;
use diesel::sql_types::{Jsonb, Text, Uuid as SqlUuid};
use diesel_async::scoped_futures::ScopedFutureExt;
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use plugin::manifest::{ToolDefinition, check_tools};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::error::{ApiResult, AppError};
use crate::managed;

/// Tools one app may declare.
pub const TOOLSET_MAX_TOOLS: usize = 64;
/// Bytes of the toolset, serialized.
pub const TOOLSET_MAX_BYTES: usize = 64 * 1024;
/// Seconds a call may wait for the app's result when the tool names no
/// timeout of its own, unless the operator sets another.
pub const TOOL_TIMEOUT_DEFAULT: u64 = 60;
/// The longest timeout, in seconds, a tool may ask for, unless the operator
/// sets another.
pub const TOOL_TIMEOUT_MAX: u64 = 10 * 60;

/// How long calls of an app's tools may wait for the app, in seconds:
/// `default` for a tool that names no timeout, and at most `max`. The
/// operator's (`FABER_TOOL_TIMEOUT_DEFAULT_SECS`,
/// `FABER_TOOL_TIMEOUT_MAX_SECS`), or [`TOOL_TIMEOUT_DEFAULT`] and
/// [`TOOL_TIMEOUT_MAX`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolTimeouts {
    pub default: u64,
    pub max: u64,
}

impl Default for ToolTimeouts {
    fn default() -> Self {
        ToolTimeouts {
            default: TOOL_TIMEOUT_DEFAULT,
            max: TOOL_TIMEOUT_MAX,
        }
    }
}

/// What the model sees in front of an integration's tool names
/// (`integration__<name>`), which is what their length is checked against.
const NAME_PREFIX: &str = crate::remote_tools::ID;

/// One of your app's tools. **Deprecated:** use an MCP server.
// The same fields a plugin manifest declares, plus how long a call may wait
// for the app.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct IntegrationTool {
    /// A name unique in the toolset.
    pub name: String,
    /// What the tool does, as the model reads it.
    pub description: String,
    /// The JSON Schema object of the tool's input.
    #[schema(value_type = Object)]
    pub input_schema: Value,
    /// How many seconds a call waits for your result. By default 60, and at
    /// most 600, unless the Faber deployment sets other values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u64>,
}

impl IntegrationTool {
    /// How long a call of this tool waits. A stored timeout over a max the
    /// operator lowered since is held to the new max.
    pub fn timeout_secs(&self, timeouts: ToolTimeouts) -> u64 {
        self.timeout
            .unwrap_or(timeouts.default)
            .clamp(1, timeouts.max.max(1))
    }

    pub fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.clone(),
            description: self.description.clone(),
            input_schema: self.input_schema.clone(),
        }
    }
}

/// Names the model already has as tools of Faber's own, which an app's tool
/// may not shadow: the environment tools, web search, presenting, and the
/// agent tools.
fn builtin_names() -> Vec<String> {
    harness::Surface::definitions()
        .into_iter()
        .chain(harness::Web::definitions())
        .chain(crate::presentation::tool::PresentTool::definitions())
        .chain(crate::subagents::tools(""))
        .chain(crate::subagents::parent_tools())
        .map(|tool| tool.name)
        .collect()
}

/// Every reason `tools` cannot be a toolset, as `{ field, message }` entries.
/// Empty when it can.
pub fn check(tools: &[IntegrationTool], timeouts: ToolTimeouts) -> Vec<Value> {
    check_against(tools, &builtin_names(), timeouts.max)
}

fn check_against(tools: &[IntegrationTool], builtin: &[String], max_timeout: u64) -> Vec<Value> {
    let problem = |field: String, message: String| json!({ "field": field, "message": message });
    let mut found = Vec::new();

    if tools.len() > TOOLSET_MAX_TOOLS {
        found.push(problem(
            "tools".into(),
            format!(
                "has {} tools; the limit is {TOOLSET_MAX_TOOLS}",
                tools.len()
            ),
        ));
    }
    match serde_json::to_vec(tools) {
        Ok(bytes) if bytes.len() > TOOLSET_MAX_BYTES => found.push(problem(
            "tools".into(),
            format!("is {} bytes; the limit is {TOOLSET_MAX_BYTES}", bytes.len()),
        )),
        Ok(_) => {}
        Err(error) => found.push(problem("tools".into(), error.to_string())),
    }

    // The rules a plugin manifest's tools obey, not a copy of them.
    let definitions: Vec<ToolDefinition> = tools.iter().map(IntegrationTool::definition).collect();
    for error in check_tools(NAME_PREFIX, &definitions) {
        found.push(problem(error.field, error.message));
    }

    for (index, tool) in tools.iter().enumerate() {
        if builtin.iter().any(|name| *name == tool.name) {
            found.push(problem(
                format!("tools[{index}].name"),
                format!("`{}` is the name of a tool Faber already has", tool.name),
            ));
        }
        if let Some(timeout) = tool.timeout
            && !(1..=max_timeout).contains(&timeout)
        {
            found.push(problem(
                format!("tools[{index}].timeout"),
                format!("is {timeout} seconds; it must be from 1 to {max_timeout}"),
            ));
        }
    }
    found
}

/// A 422 listing what is wrong with a toolset.
fn refusal(details: Vec<Value>) -> AppError {
    AppError::Coded {
        status: StatusCode::UNPROCESSABLE_ENTITY,
        code: "tools-invalid",
        message: "the toolset breaks the rules for tools".into(),
        details: Some(Value::Array(details)),
    }
}

/// The version after `version`: its patch number plus one.
fn bumped(version: &str) -> Option<String> {
    let mut parts = version.split('.');
    let (major, minor, patch) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let patch: u64 = patch.parse().ok()?;
    Some(format!("{major}.{minor}.{}", patch.checked_add(1)?))
}

/// What a replacement left the binding at.
#[derive(Debug, PartialEq, Eq)]
pub struct Replaced {
    pub version: String,
    /// False when the toolset was already exactly this, so nothing moved.
    pub changed: bool,
}

#[derive(diesel::QueryableByName)]
struct Stored {
    #[diesel(sql_type = Text)]
    version: String,
    #[diesel(sql_type = Jsonb)]
    config: Value,
}

/// Replaces the toolset of the binding `client_id` has in `project`, which
/// must be that app's own live managed project for `owner`; any other project,
/// whoever's it is, is [`AppError::NotFound`]. The check of the tools, the
/// read of the binding and the write happen in one transaction, with the
/// binding row locked so two replacements cannot both bump from one version.
/// A toolset equal to the stored one changes nothing, so an app that
/// declares its tools at every start does not break its sessions' prompt
/// caches.
pub async fn replace_tools(
    conn: &mut AsyncPgConnection,
    owner: Uuid,
    client_id: &str,
    project: Uuid,
    tools: &[IntegrationTool],
    timeouts: ToolTimeouts,
) -> ApiResult<Replaced> {
    let live = managed::live(conn, owner, client_id).await?;
    if live.is_none_or(|found| found.id != project) {
        return Err(AppError::NotFound);
    }
    let problems = check(tools, timeouts);
    if !problems.is_empty() {
        return Err(refusal(problems));
    }
    let config = serde_json::to_value(tools)
        .map_err(|error| AppError::internal("integration.replace.encode", error))?;
    let plugin_type = managed::integration_type(client_id);

    conn.transaction::<_, AppError, _>(|conn| {
        async move {
            let stored: Stored = diesel::sql_query(
                "SELECT version, config FROM project_binding \
                 WHERE project_id = $1 AND plugin_type = $2 FOR UPDATE",
            )
            .bind::<SqlUuid, _>(project)
            .bind::<Text, _>(&plugin_type)
            .get_result(conn)
            .await
            .optional()
            .map_err(|err| AppError::db(err, "integration.replace.read"))?
            .ok_or(AppError::NotFound)?;
            if stored.config == config {
                return Ok(Replaced {
                    version: stored.version,
                    changed: false,
                });
            }
            let version = bumped(&stored.version).ok_or_else(|| {
                AppError::internal(
                    "integration.replace.version",
                    format!("`{}` is not a version to bump", stored.version),
                )
            })?;
            diesel::sql_query(
                "UPDATE project_binding SET version = $3, config = $4 \
                 WHERE project_id = $1 AND plugin_type = $2",
            )
            .bind::<SqlUuid, _>(project)
            .bind::<Text, _>(&plugin_type)
            .bind::<Text, _>(&version)
            .bind::<Jsonb, _>(&config)
            .execute(conn)
            .await
            .map_err(|err| AppError::db(err, "integration.replace.write"))?;
            Ok(Replaced {
                version,
                changed: true,
            })
        }
        .scope_boxed()
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::managed::tests::{forget, pool, user};

    /// The checks with the timeouts an operator who set none has.
    fn check(tools: &[IntegrationTool]) -> Vec<Value> {
        super::check(tools, ToolTimeouts::default())
    }

    fn tool(name: &str) -> IntegrationTool {
        IntegrationTool {
            name: name.to_owned(),
            description: format!("does {name}"),
            input_schema: json!({ "type": "object" }),
            timeout: None,
        }
    }

    fn fields(problems: &[Value]) -> Vec<String> {
        problems
            .iter()
            .map(|problem| problem["field"].as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn a_plain_toolset_passes_and_an_empty_one_too() {
        assert!(check(&[tool("lookup"), tool("create-note")]).is_empty());
        assert!(check(&[]).is_empty());
    }

    #[test]
    fn the_manifest_rules_apply() {
        let mut bad_schema = tool("c");
        bad_schema.input_schema = json!("nope");
        let problems = check(&[
            tool("a"),
            tool("a"),
            tool("_b"),
            tool("has space"),
            bad_schema,
        ]);
        let fields = fields(&problems);
        assert!(fields.contains(&"tools[1].name".to_owned()), "{fields:?}");
        assert!(fields.contains(&"tools[2].name".to_owned()), "{fields:?}");
        assert!(fields.contains(&"tools[3].name".to_owned()), "{fields:?}");
        assert!(
            fields.contains(&"tools[4].input_schema".to_owned()),
            "{fields:?}"
        );
        assert!(!check(&[tool(&"x".repeat(60))]).is_empty());
    }

    #[test]
    fn timeouts_are_capped() {
        let mut ok = tool("a");
        ok.timeout = Some(TOOL_TIMEOUT_MAX);
        assert!(check(&[ok.clone()]).is_empty());
        assert_eq!(ok.timeout_secs(ToolTimeouts::default()), TOOL_TIMEOUT_MAX);
        assert_eq!(
            tool("a").timeout_secs(ToolTimeouts::default()),
            TOOL_TIMEOUT_DEFAULT
        );
        // An operator's lower max holds a stored timeout to it.
        let lower = ToolTimeouts {
            default: 5,
            max: 30,
        };
        assert_eq!(ok.timeout_secs(lower), 30);
        assert_eq!(tool("a").timeout_secs(lower), 5);
        assert!(!super::check(&[ok.clone()], lower).is_empty());

        let mut long = tool("a");
        long.timeout = Some(TOOL_TIMEOUT_MAX + 1);
        let mut zero = tool("b");
        zero.timeout = Some(0);
        assert_eq!(
            fields(&check(&[long, zero])),
            ["tools[0].timeout", "tools[1].timeout"]
        );
    }

    #[test]
    fn the_count_and_size_limits_hold() {
        let many: Vec<_> = (0..=TOOLSET_MAX_TOOLS)
            .map(|index| tool(&format!("t{index}")))
            .collect();
        assert_eq!(fields(&check(&many)), ["tools"]);
        assert!(check(&many[..TOOLSET_MAX_TOOLS]).is_empty());

        let mut heavy = tool("heavy");
        heavy.description = "x".repeat(TOOLSET_MAX_BYTES);
        assert_eq!(fields(&check(&[heavy])), ["tools"]);
    }

    #[test]
    fn a_built_in_tool_name_is_refused() {
        let builtin = builtin_names();
        for name in [
            "exec",
            "search",
            "present",
            "bound_environments",
            "agent__spawn",
        ] {
            assert!(builtin.iter().any(|b| b == name), "{name} is not built in");
            assert_eq!(
                fields(&check(&[tool("fine"), tool(name)])),
                ["tools[1].name"],
                "{name}"
            );
        }
    }

    #[test]
    fn unknown_fields_and_bad_timeouts_do_not_parse() {
        assert!(
            serde_json::from_value::<IntegrationTool>(
                json!({ "name": "a", "description": "", "input_schema": {}, "extra": 1 })
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<IntegrationTool>(
                json!({ "name": "a", "description": "", "input_schema": {}, "timeout": -1 })
            )
            .is_err()
        );
    }

    #[test]
    fn versions_bump_their_patch() {
        assert_eq!(bumped("1.0.0").as_deref(), Some("1.0.1"));
        assert_eq!(bumped("1.2.9").as_deref(), Some("1.2.10"));
        assert_eq!(bumped("1.0"), None);
        assert_eq!(bumped("1.0.0-pre"), None);
    }

    async fn version_and_config(conn: &mut AsyncPgConnection, project: Uuid) -> (String, Value) {
        let stored: Stored =
            diesel::sql_query("SELECT version, config FROM project_binding WHERE project_id = $1")
                .bind::<SqlUuid, _>(project)
                .get_result(conn)
                .await
                .unwrap();
        (stored.version, stored.config)
    }

    #[tokio::test]
    #[ignore = "needs the database: set DATABASE_URL"]
    async fn replacing_the_toolset_bumps_the_version_once_per_change() {
        let pool = pool().await;
        let mut conn = pool.get().await.unwrap();
        let owner = user(&mut conn).await;
        let client = format!("app-{}", Uuid::now_v7());
        let project = managed::get_or_create(&mut conn, owner, &client)
            .await
            .unwrap();

        assert_eq!(
            version_and_config(&mut conn, project.id).await,
            ("1.0.0".to_owned(), json!([]))
        );

        let mut slow = tool("lookup");
        slow.timeout = Some(120);
        let first = replace_tools(
            &mut conn,
            owner,
            &client,
            project.id,
            &[slow.clone()],
            ToolTimeouts::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            first,
            Replaced {
                version: "1.0.1".into(),
                changed: true
            }
        );
        let (version, config) = version_and_config(&mut conn, project.id).await;
        assert_eq!(version, "1.0.1");
        assert_eq!(
            serde_json::from_value::<Vec<IntegrationTool>>(config).unwrap(),
            [slow.clone()]
        );

        // The same toolset again moves nothing.
        let same = replace_tools(
            &mut conn,
            owner,
            &client,
            project.id,
            &[slow],
            ToolTimeouts::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            same,
            Replaced {
                version: "1.0.1".into(),
                changed: false
            }
        );

        // A different one replaces, not merges.
        let next = replace_tools(
            &mut conn,
            owner,
            &client,
            project.id,
            &[tool("other")],
            ToolTimeouts::default(),
        )
        .await
        .unwrap();
        assert_eq!(next.version, "1.0.2");
        let (_, config) = version_and_config(&mut conn, project.id).await;
        assert_eq!(config.as_array().unwrap().len(), 1);
        assert_eq!(config[0]["name"], "other");

        forget(&mut conn, &[owner]).await;
    }

    #[tokio::test]
    #[ignore = "needs the database: set DATABASE_URL"]
    async fn a_refused_toolset_leaves_the_binding_alone() {
        let pool = pool().await;
        let mut conn = pool.get().await.unwrap();
        let owner = user(&mut conn).await;
        let client = format!("app-{}", Uuid::now_v7());
        let project = managed::get_or_create(&mut conn, owner, &client)
            .await
            .unwrap();

        let error = replace_tools(
            &mut conn,
            owner,
            &client,
            project.id,
            &[tool("exec")],
            ToolTimeouts::default(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&error, AppError::Coded { status, code: "tools-invalid", .. } if *status == StatusCode::UNPROCESSABLE_ENTITY),
            "{error:?}"
        );
        assert_eq!(
            version_and_config(&mut conn, project.id).await,
            ("1.0.0".to_owned(), json!([]))
        );
        forget(&mut conn, &[owner]).await;
    }

    #[tokio::test]
    #[ignore = "needs the database: set DATABASE_URL"]
    async fn only_the_apps_own_live_project_answers() {
        let pool = pool().await;
        let mut conn = pool.get().await.unwrap();
        let (alice, bob) = (user(&mut conn).await, user(&mut conn).await);
        let client = format!("app-{}", Uuid::now_v7());
        let other_client = format!("app-{}", Uuid::now_v7());
        let alices = managed::get_or_create(&mut conn, alice, &client)
            .await
            .unwrap();
        let bobs = managed::get_or_create(&mut conn, bob, &client)
            .await
            .unwrap();
        let alices_other = managed::get_or_create(&mut conn, alice, &other_client)
            .await
            .unwrap();

        // Another user's project, the same app's other user, another app's
        // project, and a project that does not exist.
        for (owner, client, project) in [
            (alice, &client, bobs.id),
            (bob, &client, alices.id),
            (alice, &client, alices_other.id),
            (alice, &other_client, alices.id),
            (alice, &client, Uuid::now_v7()),
        ] {
            let error = replace_tools(
                &mut conn,
                owner,
                client,
                project,
                &[tool("a")],
                ToolTimeouts::default(),
            )
            .await
            .unwrap_err();
            assert!(matches!(error, AppError::NotFound), "{error:?}");
        }
        for project in [alices.id, bobs.id, alices_other.id] {
            assert_eq!(
                version_and_config(&mut conn, project).await,
                ("1.0.0".to_owned(), json!([]))
            );
        }

        // A retired project is no one's to change either.
        diesel::sql_query("UPDATE project SET retired_at = now() WHERE id = $1")
            .bind::<SqlUuid, _>(alices.id)
            .execute(&mut conn)
            .await
            .unwrap();
        let error = replace_tools(
            &mut conn,
            alice,
            &client,
            alices.id,
            &[tool("a")],
            ToolTimeouts::default(),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, AppError::NotFound), "{error:?}");

        forget(&mut conn, &[alice, bob]).await;
    }
}
