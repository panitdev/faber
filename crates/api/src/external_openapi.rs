//! The OpenAPI document of the external API.
//!
//! It is made from [`crate::external::v1`], and the doc comments on the
//! handlers and on the types they name are its public descriptions: write
//! those for integrators, and put notes for maintainers in `//` comments.
//!
//! The docs site renders the copy committed at `packages/docs/openapi/`. Its
//! build has no Rust toolchain, so a test here fails when that copy is stale.

use utoipa::ToSchema;

/// Why a request was refused.
// Documents what `AppError` writes; nothing constructs it.
#[allow(dead_code)]
#[derive(ToSchema)]
#[schema(as = Error)]
pub struct ErrorBody {
    /// A message for a person to read.
    error: String,
    /// A code to act on, present on the refusals that have one.
    #[schema(nullable = false)]
    code: Option<String>,
    /// Each problem found, for `tools-invalid`.
    #[schema(nullable = false)]
    errors: Option<Vec<ToolProblem>>,
}

/// A problem with a toolset.
#[allow(dead_code)]
#[derive(ToSchema)]
pub struct ToolProblem {
    /// Where the problem is, such as `tools[0].name`.
    field: String,
    message: String,
}

/// Why the access token was not accepted.
// Documents the bodies the token guard writes; nothing constructs it.
#[allow(dead_code)]
#[derive(ToSchema)]
#[schema(as = OAuthError)]
pub struct OAuthErrorBody {
    error: String,
    #[schema(nullable = false)]
    error_description: Option<String>,
    /// The scopes to request, space-separated.
    #[schema(nullable = false)]
    scope: Option<String>,
}

/// The document, as it is committed.
#[cfg(test)]
fn document() -> serde_json::Value {
    use serde_json::json;
    use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme};
    use utoipa::openapi::{Components, InfoBuilder, OpenApiBuilder, ServerBuilder};
    use utoipa_axum::router::OpenApiRouter;

    let token = SecurityScheme::Http(
        HttpBuilder::new()
            .scheme(HttpAuthScheme::Bearer)
            .bearer_format("JWT")
            .description(Some(
                "An OAuth access token for Faber. Every route needs the `projects:use` \
                 scope, and routes that use the user's models also need `models:use`.",
            ))
            .build(),
    );
    let mut components = Components::new();
    components.add_security_scheme("accessToken", token);
    let base = OpenApiBuilder::new()
        .info(
            InfoBuilder::new()
                .title("Faber external API")
                .version(crate::external_events::VERSION.to_string())
                .build(),
        )
        .servers(Some([ServerBuilder::new()
            .url("https://faber.panit.dev")
            .build()]))
        .components(Some(components))
        .build();
    let (_, api) = OpenApiRouter::<crate::state::AppState>::with_openapi(base)
        .nest("/external/v1", crate::external::v1())
        .split_for_parts();
    let mut document = serde_json::to_value(api).expect("the document serializes");

    // What the token guard and the server can answer on any route.
    let shared = [
        (
            "401",
            "The access token is missing, invalid or no longer active.",
            "OAuthError",
        ),
        ("503", "Faber cannot answer right now. Try again.", "Error"),
    ];
    // What axum answers, as plain text, when it cannot read a request before
    // the handler runs.
    let unread = |response: &mut serde_json::Value| {
        response["content"]["text/plain"] = json!({ "schema": { "type": "string" } });
    };
    let mut add_unread = |operation: &mut serde_json::Value| {
        let has_body = operation.get("requestBody").is_some();
        let has_parameters = operation.get("parameters").is_some();
        let responses = operation["responses"].as_object_mut().expect("responses");
        let mut refused = Vec::new();
        if has_body || has_parameters {
            refused.push(("400", "The path, query or JSON body could not be parsed."));
        }
        if has_body {
            refused.push(("415", "The `Content-Type` is not `application/json`."));
            refused.push(("422", "A body field is missing or has the wrong type."));
        }
        for (status, description) in refused {
            let response = responses.entry(status).or_insert_with(|| json!({}));
            match response["description"].as_str() {
                Some(coded) => {
                    response["description"] =
                        json!(format!("{coded} In plain text: {description}"));
                }
                None => response["description"] = json!(description),
            }
            unread(response);
        }
    };
    for path in document["paths"]
        .as_object_mut()
        .expect("paths")
        .values_mut()
    {
        for operation in path.as_object_mut().expect("a path item").values_mut() {
            add_unread(operation);
            let responses = operation["responses"].as_object_mut().expect("responses");
            for (status, description, schema) in shared {
                responses.entry(status).or_insert_with(|| {
                    json!({
                        "description": description,
                        "content": { "application/json": {
                            "schema": { "$ref": format!("#/components/schemas/{schema}") }
                        } }
                    })
                });
            }
            if !responses.contains_key("403") {
                responses.insert(
                    "403".to_owned(),
                    json!({
                        "description": "The token lacks the `projects:use` scope.",
                        "content": { "application/json": {
                            "schema": { "$ref": "#/components/schemas/OAuthError" }
                        } }
                    }),
                );
            }
        }
    }
    document
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMITTED: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../packages/docs/openapi/external.json"
    );

    /// `UPDATE_OPENAPI=1 cargo test -p api openapi` writes the document.
    #[test]
    fn the_committed_openapi_document_is_current() {
        let current = serde_json::to_string_pretty(&document()).expect("serializes") + "\n";
        if std::env::var_os("UPDATE_OPENAPI").is_some() {
            std::fs::write(COMMITTED, &current).expect("the document is written");
        }
        let committed = std::fs::read_to_string(COMMITTED).unwrap_or_default();
        assert!(
            committed == current,
            "packages/docs/openapi/external.json is stale; run \
             `UPDATE_OPENAPI=1 cargo test -p api openapi` and commit it"
        );
    }
}
