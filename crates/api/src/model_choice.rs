//! Which of the user's models an external app's run uses.
//!
//! The app picks: it lists the user's model aliases with `GET
//! /external/v1/models`, and names one, with an optional thinking effort,
//! whenever it starts a run. There is no implicit default, so an alias the
//! user does not have is refused before anything starts. That includes every
//! alias for a user with no models at all, with no special case for them.
//!
//! An app sees aliases and the thinking efforts each one takes, never the
//! provider, endpoint, wire or credential behind an alias: those are the
//! user's own setup, and the app only spends them.

use axum::http::StatusCode;
use diesel::{ExpressionMethods, OptionalExtension, QueryDsl, SelectableHelper};
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    error::{ApiResult, AppError},
    models::{
        model_config::ModelConfig,
        model_preset::load_visible,
        thinking::{EFFORT_ORDER, ThinkingCapability, ThinkingSelection},
    },
    schema::models,
};

/// The model a request names for the run it starts. Meant to be embedded in
/// the bodies of the routes that start runs.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ModelChoice {
    /// One of the user's model aliases, as `GET /external/v1/models` lists
    /// them.
    pub model: String,
    /// One of the values the listing gives for this alias. Absent leaves the
    /// model's own default. Kept as text rather than parsed by serde, so that
    /// a bad value is refused with `invalid_effort` rather than as a body that
    /// does not parse.
    #[serde(default)]
    pub effort: Option<String>,
}

/// One of the user's models, as an app sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExternalModel {
    pub alias: String,
    /// The values `effort` may take for this alias: `off`, `on` (reason at
    /// the provider's own effort), then the levels the model offers, lowest
    /// first. Empty for a model with no thinking control, which takes no
    /// `effort` at all.
    pub efforts: Vec<&'static str>,
    /// The level a run gets when `effort` is absent, when the model names one.
    pub default_effort: Option<&'static str>,
}

/// A choice that holds: the alias as stored, and the thinking selection the
/// run carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chosen {
    pub alias: String,
    pub thinking: Option<ThinkingSelection>,
}

/// What the run launcher needs for a choice.
pub struct ResolvedChoice {
    /// The alias as stored, for remembering on the session.
    pub alias: String,
    /// The external API only checks that this resolves, so that a model whose
    /// credential is gone is refused before anything is written; its runs
    /// start later, from the session's inbox, and resolve the alias again.
    #[allow(dead_code)]
    pub resolved: crate::resolve::ResolvedModel,
    pub thinking: Option<ThinkingSelection>,
}

/// The values `effort` may take on a model with this thinking control.
fn accepted(capability: &ThinkingCapability) -> Vec<ThinkingSelection> {
    if !capability.supported {
        return Vec::new();
    }
    let mut accepted = vec![ThinkingSelection::Off, ThinkingSelection::On];
    accepted.extend(
        EFFORT_ORDER
            .into_iter()
            .filter(|effort| capability.offers(*effort))
            .map(ThinkingSelection::Effort),
    );
    accepted
}

fn describe(model: &ModelConfig, preset: Option<&presets::Preset>) -> ExternalModel {
    let capability = model.effective_thinking(preset);
    ExternalModel {
        alias: model.alias.clone(),
        efforts: accepted(&capability)
            .into_iter()
            .map(ThinkingSelection::as_str)
            .collect(),
        default_effort: capability
            .supported
            .then_some(capability.default_effort)
            .flatten()
            .map(|effort| ThinkingSelection::Effort(effort).as_str()),
    }
}

/// Every model `user` has, oldest first.
pub async fn list(conn: &mut AsyncPgConnection, user: Uuid) -> ApiResult<Vec<ExternalModel>> {
    let rows: Vec<ModelConfig> = models::table
        .filter(models::user_id.eq(user))
        .order_by(models::created_at.asc())
        .select(ModelConfig::as_select())
        .load(conn)
        .await
        .map_err(|err| AppError::db(err, "model_choice.list"))?;
    let preset_ids: Vec<Uuid> = rows.iter().filter_map(|model| model.preset_id).collect();
    let presets = load_visible(conn, &preset_ids, user)
        .await
        .map_err(|err| AppError::db(err, "model_choice.list_presets"))?;
    Ok(rows
        .iter()
        .map(|model| {
            let preset = model
                .preset_id
                .and_then(|id| presets.get(&id))
                .map(|(_, preset)| preset);
            describe(model, preset)
        })
        .collect())
}

fn unknown_model(alias: &str) -> AppError {
    AppError::Coded {
        status: StatusCode::UNPROCESSABLE_ENTITY,
        code: "unknown_model",
        message: format!("this user has no model `{alias}`"),
        details: None,
    }
}

fn invalid_effort(message: String) -> AppError {
    AppError::Coded {
        status: StatusCode::UNPROCESSABLE_ENTITY,
        code: "invalid_effort",
        message,
        details: None,
    }
}

/// Checks `choice` against `user`'s models: the alias must be one they have,
/// and the effort, when there is one, one that model takes.
///
/// An effort the model does not offer is refused rather than quietly moved to
/// the model's default, as a session's remembered selection is. A remembered
/// selection can outlive the model it was made against; this one is named on
/// the request, against a listing that said what the model takes.
pub async fn check(
    conn: &mut AsyncPgConnection,
    user: Uuid,
    choice: &ModelChoice,
) -> ApiResult<Chosen> {
    let alias = choice.model.trim();
    let effort = choice
        .effort
        .as_deref()
        .map(|value| ThinkingSelection::parse(value.trim()).map_err(invalid_effort))
        .transpose()?;

    let model: ModelConfig = models::table
        .filter(models::user_id.eq(user))
        .filter(models::alias.eq(alias))
        .select(ModelConfig::as_select())
        .first(conn)
        .await
        .optional()
        .map_err(|err| AppError::db(err, "model_choice.check"))?
        .ok_or_else(|| unknown_model(alias))?;

    if let Some(effort) = effort {
        let preset = match model.preset_id {
            Some(id) => load_visible(conn, &[id], user)
                .await
                .map_err(|err| AppError::db(err, "model_choice.check_preset"))?
                .remove(&id)
                .map(|(_, preset)| preset),
            None => None,
        };
        let accepted = accepted(&model.effective_thinking(preset.as_ref()));
        if !accepted.contains(&effort) {
            let offered: Vec<&str> = accepted
                .into_iter()
                .map(ThinkingSelection::as_str)
                .collect();
            return Err(invalid_effort(if offered.is_empty() {
                format!("model `{alias}` takes no thinking effort")
            } else {
                format!(
                    "model `{alias}` does not take effort `{}`; it takes {}",
                    effort.as_str(),
                    offered.join(", ")
                )
            }));
        }
    }

    Ok(Chosen {
        alias: model.alias,
        thinking: effort,
    })
}

/// [`check`], then the model resolved with its credential, ready for a run.
pub async fn resolve(
    state: &crate::state::AppState,
    user: Uuid,
    choice: &ModelChoice,
) -> ApiResult<ResolvedChoice> {
    let chosen = {
        let mut conn = state.db.get().await?;
        check(&mut conn, user, choice).await?
    };
    let resolved = crate::resolve::resolve_model(state, user, &chosen.alias).await?;
    Ok(ResolvedChoice {
        alias: chosen.alias,
        resolved,
        thinking: chosen.thinking,
    })
}

#[cfg(test)]
mod tests {
    use diesel::sql_types::{Jsonb, Text, Uuid as SqlUuid};
    use serde_json::{Value, json};

    use super::*;
    use crate::managed::tests::{forget, pool, user};

    async fn model(conn: &mut AsyncPgConnection, owner: Uuid, alias: &str, params: Value) {
        diesel::sql_query(
            "INSERT INTO models (id, user_id, alias, base_url, wire, wire_id, params) \
             VALUES ($1, $2, $3, 'https://secret-endpoint.invalid', 'openai', 'secret-wire-id', $4)",
        )
        .bind::<SqlUuid, _>(Uuid::now_v7())
        .bind::<SqlUuid, _>(owner)
        .bind::<Text, _>(alias)
        .bind::<Jsonb, _>(params)
        .execute(conn)
        .await
        .unwrap();
    }

    async fn cleanup(conn: &mut AsyncPgConnection, users: &[Uuid]) {
        for owner in users {
            diesel::sql_query("DELETE FROM models WHERE user_id = $1")
                .bind::<SqlUuid, _>(*owner)
                .execute(conn)
                .await
                .unwrap();
        }
        forget(conn, users).await;
    }

    fn thinking() -> Value {
        json!({ "thinking": { "supported": true, "efforts": ["low", "high"], "default_effort": "low" } })
    }

    fn choice(model: &str, effort: Option<&str>) -> ModelChoice {
        ModelChoice {
            model: model.to_owned(),
            effort: effort.map(str::to_owned),
        }
    }

    fn code(error: &AppError) -> &'static str {
        match error {
            AppError::Coded { status, code, .. } => {
                assert_eq!(*status, StatusCode::UNPROCESSABLE_ENTITY);
                code
            }
            other => panic!("not a coded refusal: {other:?}"),
        }
    }

    #[test]
    fn the_effort_field_is_optional_text() {
        let parsed: ModelChoice = serde_json::from_value(json!({ "model": "fast" })).unwrap();
        assert_eq!(parsed, choice("fast", None));
        let parsed: ModelChoice =
            serde_json::from_value(json!({ "model": "fast", "effort": "nonsense" })).unwrap();
        assert_eq!(parsed.effort.as_deref(), Some("nonsense"));
    }

    #[test]
    fn a_model_without_a_thinking_control_takes_no_effort() {
        assert!(accepted(&ThinkingCapability::default()).is_empty());
        let capability = ThinkingCapability {
            supported: true,
            efforts: vec![llm::Effort::High, llm::Effort::Low],
            default_effort: None,
        };
        let names: Vec<&str> = accepted(&capability)
            .into_iter()
            .map(ThinkingSelection::as_str)
            .collect();
        assert_eq!(names, ["off", "on", "low", "high"]);
    }

    #[tokio::test]
    #[ignore = "needs the database: set DATABASE_URL"]
    async fn the_listing_has_only_the_users_own_aliases_and_nothing_secret() {
        let pool = pool().await;
        let mut conn = pool.get().await.unwrap();
        let (owner, other) = (user(&mut conn).await, user(&mut conn).await);
        model(&mut conn, owner, "fast", json!({})).await;
        model(&mut conn, owner, "deep", thinking()).await;
        model(&mut conn, other, "theirs", json!({})).await;

        let listed = list(&mut conn, owner).await.unwrap();
        let body = serde_json::to_value(&listed).unwrap();
        assert_eq!(
            body,
            json!([
                { "alias": "fast", "efforts": [], "default_effort": null },
                { "alias": "deep", "efforts": ["off", "on", "low", "high"], "default_effort": "low" },
            ])
        );
        for entry in body.as_array().unwrap() {
            let mut keys: Vec<&str> = entry
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            keys.sort_unstable();
            assert_eq!(keys, ["alias", "default_effort", "efforts"]);
        }
        let text = body.to_string();
        assert!(!text.contains("secret"), "{text}");
        assert!(!text.contains("theirs"), "{text}");

        let nobody = user(&mut conn).await;
        assert!(list(&mut conn, nobody).await.unwrap().is_empty());
        cleanup(&mut conn, &[owner, other, nobody]).await;
    }

    #[tokio::test]
    #[ignore = "needs the database: set DATABASE_URL"]
    async fn a_choice_of_an_alias_the_user_has_holds() {
        let pool = pool().await;
        let mut conn = pool.get().await.unwrap();
        let owner = user(&mut conn).await;
        model(&mut conn, owner, "fast", json!({})).await;
        model(&mut conn, owner, "deep", thinking()).await;

        let chosen = check(&mut conn, owner, &choice(" fast ", None))
            .await
            .unwrap();
        assert_eq!(
            chosen,
            Chosen {
                alias: "fast".into(),
                thinking: None
            }
        );
        for (effort, expected) in [
            ("high", ThinkingSelection::Effort(llm::Effort::High)),
            ("off", ThinkingSelection::Off),
            ("on", ThinkingSelection::On),
        ] {
            let chosen = check(&mut conn, owner, &choice("deep", Some(effort)))
                .await
                .unwrap();
            assert_eq!(chosen.thinking, Some(expected), "{effort}");
        }
        cleanup(&mut conn, &[owner]).await;
    }

    #[tokio::test]
    #[ignore = "needs the database: set DATABASE_URL"]
    async fn an_alias_the_user_does_not_have_is_an_unknown_model() {
        let pool = pool().await;
        let mut conn = pool.get().await.unwrap();
        let (owner, other) = (user(&mut conn).await, user(&mut conn).await);
        model(&mut conn, other, "theirs", json!({})).await;

        // A user with no models at all, asking for an alias another user has.
        let error = check(&mut conn, owner, &choice("theirs", None))
            .await
            .unwrap_err();
        assert_eq!(code(&error), "unknown_model");

        model(&mut conn, owner, "fast", json!({})).await;
        let error = check(&mut conn, owner, &choice("slow", None))
            .await
            .unwrap_err();
        assert_eq!(code(&error), "unknown_model");
        cleanup(&mut conn, &[owner, other]).await;
    }

    #[tokio::test]
    #[ignore = "needs the database: set DATABASE_URL"]
    async fn an_effort_the_model_does_not_take_is_refused() {
        let pool = pool().await;
        let mut conn = pool.get().await.unwrap();
        let owner = user(&mut conn).await;
        model(&mut conn, owner, "fast", json!({})).await;
        model(&mut conn, owner, "deep", thinking()).await;

        for (alias, effort) in [
            ("deep", "nonsense"),
            ("deep", "max"),
            ("fast", "off"),
            ("fast", "high"),
        ] {
            let error = check(&mut conn, owner, &choice(alias, Some(effort)))
                .await
                .unwrap_err();
            assert_eq!(code(&error), "invalid_effort", "{alias} {effort}");
        }
        // A malformed effort is refused before the alias is looked up.
        let error = check(&mut conn, owner, &choice("missing", Some("nonsense")))
            .await
            .unwrap_err();
        assert_eq!(code(&error), "invalid_effort");
        cleanup(&mut conn, &[owner]).await;
    }
}
