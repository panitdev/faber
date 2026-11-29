use axum::{
    body::Body,
    extract::{ConnectInfo, State},
    http::{Request, header::HOST},
    middleware::{self, Next},
    response::Response,
};
use base64::Engine as _;
use diesel::Connection;
use diesel_migrations::{EmbeddedMigrations, MigrationHarness, embed_migrations};
use std::sync::Arc;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::trace::TraceLayer;
use tracing_subscriber::{EnvFilter, layer::SubscriberExt, util::SubscriberInitExt};

mod access;
mod agent;
mod agent_limits;
mod agent_status;
mod auth;
mod blobs;
mod children;
mod compact;
mod config;
mod crypto;
mod db;
mod definitions;
mod environments;
mod error;
mod external;
mod external_events;
mod external_history;
mod external_openapi;
mod external_sessions;
mod external_stream;
mod inbox;
mod integration;
mod managed;
mod mcp_connections;
mod model_choice;
mod models;
mod plugins;
#[allow(dead_code)]
mod presentation;
mod remote_tools;
mod resolve;
mod retire;
mod routes;
mod run;
mod said;
mod schema;
mod ssh_pool;
mod state;
mod subagents;
mod timing;
mod websearch;

use state::{AppState, MasterKey};

pub const MIGRATIONS: EmbeddedMigrations = embed_migrations!("migrations");

/// How long the preset fetch may run in total. The client's own timeouts only
/// catch a transfer that stops, not one that trickles.
const PRESET_FETCH_BUDGET: std::time::Duration = std::time::Duration::from_secs(180);

/// How long startup recovery may hold the port closed. It deletes tenantd's
/// orphans one at a time, and a frozen sandbox can make a single delete take
/// as long as tenantd allows. Cleanup is not worth an outage: on expiry we log
/// and serve, and the next boot sweeps what is left.
const RECOVERY_BUDGET: std::time::Duration = std::time::Duration::from_secs(30);

/// The span every line logged during a request sits in. At INFO so that error
/// lines keep this context under a production filter. The path only: query
/// strings can carry tokens. Authentication fills in `user_id`.
fn request_span(request: &axum::http::Request<axum::body::Body>) -> tracing::Span {
    tracing::info_span!(
        "request",
        request_id = %uuid::Uuid::now_v7(),
        method = %request.method(),
        path = %request.uri().path(),
        user_id = tracing::field::Empty,
    )
}

#[tokio::main]
async fn main() {
    dotenvy::dotenv().ok();

    tracing_subscriber::registry()
        .with(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,api=debug,tower_http=debug".parse().unwrap()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    let config = config::Config::from_env();

    let master_key = {
        let raw = std::env::var("FABER_MASTER_KEY")
            .expect("FABER_MASTER_KEY must be set (32 random bytes, base64-encoded)");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(raw.trim())
            .expect("FABER_MASTER_KEY must be valid base64");
        let arr: [u8; 32] = decoded
            .try_into()
            .expect("FABER_MASTER_KEY must decode to exactly 32 bytes");
        Arc::new(MasterKey::new(arr))
    };

    {
        let mut sync_conn = diesel::PgConnection::establish(&config.database_url)
            .expect("failed to connect to Postgres for migrations");
        sync_conn
            .run_pending_migrations(MIGRATIONS)
            .expect("failed to run database migrations");
        tracing::info!("migrations applied");
    }

    let db = db::init_pool(&config.database_url).await;
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .expect("failed to build HTTP client");

    let auth = build_auth_provider(&config).await;

    // The browser-facing perimeter, mounted under `/api/surge` on faber's own origin. In
    // remote mode this reverse-proxies to surge-server, so the frontend only ever talks
    // to faber and never learns whether Surge is embedded or served.
    //
    // The embedded-only fields are ignored by `RemoteProvider` — upstream owns rate
    // limiting, registration policy, and the maintenance sweep.
    let browser_router = Arc::clone(&auth).browser_router(surge::router::BrowserRouterConfig {
        cookie_domain: config.surge_cookie_domain.clone(),
        session_ttl: config.surge_session_ttl,
        auth_ui_origin: config.surge_auth_ui_origin.clone(),
        // The frontend is served from its own origin, not the auth UI's, so it has
        // to be named here. Left empty, the session zone (`whoami`, `logout`,
        // factors) falls back to allowing `auth_ui_origin` alone — the frontend's
        // `whoami` then fails CORS, which the client cannot tell apart from an
        // unreachable perimeter, and every load resolves to signed-out.
        //
        // Reuses `cors_origins` because it answers the same question this zone
        // asks: which browser origins are this API's own frontends.
        session_cors_origins: config.cors_origins.clone(),
        browser_public_origin: None,
        rate_limiter: None,
        return_origins: None,
        registration: None,
        factor_policy: None,
        allow_inline: None,
        multi_account: false,
        maintenance_interval: None,
    });

    let search = websearch::build_engine(&config).await;

    tokio::spawn(refresh_model_presets(
        db.clone(),
        config.model_directory_url.clone(),
    ));

    let agents: Arc<agent::AgentRegistry> = Default::default();
    let inbox = Arc::new(inbox::Inbox::new(db.clone()));
    inbox.govern(agent_limits::ProjectRuns::new(
        db.clone(),
        config.agent_limits,
    ));
    let runs: run::RunRegistry = Default::default();
    let external_streams = external_stream::ExternalStreams::new(db.clone(), runs.clone());
    let plugins = Arc::new(plugins::Plugins::new(
        db.clone(),
        Arc::clone(&agents),
        &config.scratch,
        config.plugin_storage,
        config.binding_ceilings,
        Arc::clone(&inbox),
        search.clone(),
        Arc::clone(&external_streams),
        config.external.tool_timeouts,
    ));
    tracing::info!("recovering scratch and plugin state");
    match tokio::time::timeout(RECOVERY_BUDGET, plugins.recover()).await {
        Ok(()) => tracing::info!("recovery finished"),
        Err(_) => tracing::warn!(
            budget = ?RECOVERY_BUDGET,
            "recovery took too long; serving anyway, orphans may remain in tenantd"
        ),
    }
    plugins.spawn_reaper();

    let state = AppState {
        db,
        config: config.clone(),
        http,
        auth,
        master_key,
        search,
        runs,
        interrupts: Default::default(),
        agents,
        ssh: Default::default(),
        presentation_addresses: Default::default(),
        plugins,
        inbox,
        agent_stops: Default::default(),
        external_streams,
    };
    state.plugins.attach(state.clone());
    spawn_shutdown(std::sync::Arc::clone(&state.plugins));
    // Managed projects retire when their app goes idle and are deleted once
    // kept long enough, whether or not this process serves the external API.
    retire::spawn_sweep(state.clone());

    let cors_origins = config
        .cors_origins
        .iter()
        .map(|origin| origin.parse().expect("invalid CORS origin"))
        .collect::<Vec<_>>();
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::list(cors_origins))
        .allow_methods([
            axum::http::Method::GET,
            axum::http::Method::POST,
            axum::http::Method::PATCH,
            axum::http::Method::PUT,
            axum::http::Method::DELETE,
            axum::http::Method::OPTIONS,
        ])
        .allow_headers([
            axum::http::header::CONTENT_TYPE,
            axum::http::header::AUTHORIZATION,
            // Writes guarded by a project's `rev` send it here. Without it a
            // UI on another origin has every such write refused at preflight.
            axum::http::header::IF_MATCH,
        ])
        .allow_credentials(true);

    // `cors` covers faber's own routes only — the browser router brings its own policy,
    // scoped to the credential-entry and session-management zones.
    //
    // Nested rather than merged: the router's paths are absolute `/v1/...`, so merging
    // would hand Surge the whole `/v1` namespace at faber's root and make any future
    // faber route under it a boot-time panic. The prefix is local addressing only —
    // the proxy strips it before forwarding upstream — but the frontend's surge-client
    // `baseUrl` must match.
    // The external API is called by apps' servers, not by browsers, so it sits
    // outside `cors`: that layer lets the UI's origins send credentials, which
    // no `/external` route accepts.
    let external = match external::ExternalApi::from_settings(
        &config.external,
        config.surge_service_token.as_deref(),
    ) {
        Ok(Some(api)) => {
            // A token introspection calls inactive means the user
            // disconnected the app: its project is retired.
            api.on_inactive(Arc::new(retire::OnDisconnect::new(&state)));
            Some(external::router(&api, external::v1_routes(), state.clone()))
        }
        Ok(None) => {
            tracing::info!(
                "FABER_OAUTH_ISSUER or FABER_EXTERNAL_RESOURCE_URI is unset; serving no external API"
            );
            None
        }
        Err(error) => panic!("cannot serve the external API: {error}"),
    };

    let mut app = routes::router()
        .layer(cors)
        .with_state(state.clone())
        .nest("/api/surge", browser_router);
    if let Some(external) = external {
        app = app.merge(external);
    }
    let app = app
        // Preview hosts are a separate origin and must be resolved before the
        // API router considers their paths. The dispatcher only reads durable
        // presentation state; it deliberately has no lifecycle routes.
        .layer(middleware::from_fn_with_state(
            state.clone(),
            dispatch_preview_host,
        ))
        .layer(TraceLayer::new_for_http().make_span_with(request_span));

    let addr = format!("0.0.0.0:{}", config.api_port);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .expect("failed to bind");
    tracing::info!("listening on {addr}");
    // `into_make_service_with_connect_info` is what makes the peer address visible to
    // the proxy, which forwards it upstream so rate limits key on the end user.
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await
    .unwrap();
}

/// On SIGTERM or Ctrl-C, gives plugin daemons their grace period to save
/// where they are, then exits as the signal would have. Nothing else has a
/// shutdown step: the server and its runs end with the process, as before.
fn spawn_shutdown(plugins: std::sync::Arc<plugins::Plugins>) {
    tokio::spawn(async move {
        let code = shutdown_signal().await;
        tracing::info!("shutting down: stopping plugin daemons");
        plugins.daemons.shutdown().await;
        std::process::exit(code);
    });
}

/// The exit status the signal that arrived would have caused.
async fn shutdown_signal() -> i32 {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM can be watched");
        tokio::select! {
            _ = term.recv() => 128 + 15,
            _ = tokio::signal::ctrl_c() => 128 + 2,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        128 + 2
    }
}

/// Fetches the model presets once and writes them to the database.
///
/// That table is what the browse routes read; the in-memory catalog is a
/// load-time value, dropped once stored. Model prices and releases move faster
/// than this binary, so the catalog is fetched rather than compiled in — see
/// `crates/presets`.
///
/// Runs beside the server rather than ahead of it: the download depends on a
/// third party's speed, and on a slow route it took minutes with the port
/// still closed. Every failure leaves the previously stored catalog in place,
/// so the only cost is that a brand-new database lists no presets until this
/// finishes.
async fn refresh_model_presets(db: db::DbPool, url: String) {
    let catalog = match tokio::time::timeout(PRESET_FETCH_BUDGET, presets::Catalog::fetch(&url))
        .await
    {
        Ok(Ok(catalog)) => catalog,
        Ok(Err(error)) => {
            tracing::warn!(%error, %url, "model presets unavailable; keeping the previously stored catalog");
            return;
        }
        Err(_) => {
            tracing::warn!(
                budget = ?PRESET_FETCH_BUDGET,
                %url,
                "fetching model presets took too long; keeping the previously stored catalog"
            );
            return;
        }
    };

    let mut conn = match db.get().await {
        Ok(conn) => conn,
        Err(error) => {
            tracing::warn!(%error, "no database connection for model presets; keeping the previously stored catalog");
            return;
        }
    };
    match models::model_preset::replace_all(&mut conn, &catalog).await {
        Ok(()) => tracing::info!(
            presets = catalog.len(),
            creator_models = catalog.models().len(),
            providers = catalog.providers().len(),
            "model presets loaded"
        ),
        Err(error) => tracing::warn!(
            %error,
            "failed to persist model presets; keeping the previously stored catalog"
        ),
    }
}

/// Sends wildcard preview hosts to the live-server proxy and leaves every
/// other host on the ordinary API router.
async fn dispatch_preview_host(
    State(state): State<AppState>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let preview_host = request
        .headers()
        .get(HOST)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|host| presentation::is_preview_host(host, &state.config.preview_domain));
    if !preview_host {
        return next.run(request).await;
    }

    let peer = request
        .extensions()
        .get::<ConnectInfo<std::net::SocketAddr>>()
        .map(|ConnectInfo(peer)| *peer);
    presentation::proxy::handle(state, peer, request).await
}

/// Builds the remote provider that talks to `surge-server`.
async fn remote_auth_provider(config: &config::Config) -> Arc<dyn surge::AuthProvider> {
    let service_token = config
        .surge_service_token
        .clone()
        .expect("SURGE_SERVICE_TOKEN must be set");

    surge::remote(surge::RemoteConfig {
        base_url: config.surge_url.parse().expect("invalid SURGE_URL"),
        service_token: secrecy::SecretString::from(service_token),
        cache_ttl: std::time::Duration::from_secs(30),
        cache_max_entries: 10_000,
        timeout: std::time::Duration::from_secs(3),
    })
    .await
    .expect("failed to build surge auth provider")
}

/// Selects the auth provider. `TestProvider` needs two locks turned: the
/// `test-provider` Cargo feature at build time and `SURGE_TEST_PROVIDER=true` at
/// run time. It authenticates *every* request as a fixed identity, so a
/// production binary must be built without the feature — the env var alone can
/// then do nothing.
#[cfg(feature = "test-provider")]
async fn build_auth_provider(config: &config::Config) -> Arc<dyn surge::AuthProvider> {
    if std::env::var("SURGE_TEST_PROVIDER").as_deref() == Ok("true") {
        let username =
            std::env::var("SURGE_TEST_USERNAME").unwrap_or_else(|_| "test-user".to_owned());
        let display_name =
            std::env::var("SURGE_TEST_DISPLAY_NAME").unwrap_or_else(|_| "Test User".to_owned());

        return surge::test(surge::TestConfig {
            username,
            display_name,
        })
        .expect("failed to build test auth provider");
    }

    remote_auth_provider(config).await
}

#[cfg(not(feature = "test-provider"))]
async fn build_auth_provider(config: &config::Config) -> Arc<dyn surge::AuthProvider> {
    remote_auth_provider(config).await
}
