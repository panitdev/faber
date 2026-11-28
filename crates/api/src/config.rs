use std::env;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct Config {
    pub database_url: String,
    pub surge_url: String,
    /// Required for the remote provider; absent is only valid under the test provider,
    /// which talks to no server. `build_auth_provider` enforces that.
    pub surge_service_token: Option<String>,
    pub surge_cookie_domain: String,
    /// Origin serving the auth UI, used purely to build a CORS zone: under the
    /// remote provider it is the sole allowed origin for the credential-entry
    /// routes. It produces no redirect on this hop — upstream owns the handoff to
    /// the auth UI, and answers `GET /v1/login` with its own redirect. Faber's
    /// deployment does not exercise that zone either, since the auth UI posts
    /// credentials straight to surge-server rather than back through this proxy.
    pub surge_auth_ui_origin: String,
    /// Session lifetime advertised by the proxied perimeter. Matches upstream's.
    pub surge_session_ttl: Duration,
    pub api_port: u16,
    pub cors_origins: Vec<String>,
    /// Whether users may register hosts reached through the API process itself.
    /// Existing local hosts are left intact when this is disabled.
    pub allow_local_hosts: bool,
    /// `FABER_MCP_ALLOW_LOCAL`: whether MCP connections may use `http` and
    /// reach this machine or private networks. Off by default: an MCP URL
    /// comes from an app or a user, and Faber dials it from inside its own
    /// network. Only for a development setup with a local MCP server.
    pub mcp_allow_local: bool,
    /// This API's own externally reachable base URL — what a machine *out
    /// there* dials to get here. Nothing else in this struct answers that:
    /// `surge_url` points at the auth service, and `cors_origins` names
    /// browsers allowed to call in, neither of which is where an agent
    /// daemon on someone else's infrastructure should send its traffic.
    ///
    /// Only agent enrollment needs it, and only to hand a copy-pasteable
    /// install command to a machine faber cannot see. Unset is not an error
    /// at boot — every other route works without it — but it makes that one
    /// command unservable, which is why it is an `Option` rather than a
    /// default that would be silently wrong.
    pub public_url: Option<String>,
    /// Host suffix used by dormant live-preview URL construction. Production
    /// deployments set this to a separate registrable domain.
    pub preview_domain: String,
    /// `http` for local development; production preview domains use `https`.
    pub preview_scheme: String,
    pub preview_connect_timeout: Duration,
    pub preview_header_timeout: Duration,
    /// Where the agent daemon binaries served to enrolling hosts live, one
    /// file per architecture. The image bakes them in; a dev checkout has
    /// them wherever cargo put them.
    pub agent_binary_dir: PathBuf,
    /// One SearXNG instance to search through. Set it and every run gets the
    /// `search` tool; leave it unset and no run does.
    pub searxng_url: Option<String>,
    /// Parallel Search API key. Used when no named SearXNG instance is set.
    pub parallel_api_key: Option<String>,
    /// Search the public SearXNG network instead of one named instance.
    /// Ignored when `searxng_url` is set — an instance the operator named is
    /// a more specific answer than a pool discovered at boot.
    pub search_public_network: bool,
    /// Outbound proxy for search traffic, and for search traffic only. Passed
    /// explicitly because the search crate refuses to read `HTTPS_PROXY` from
    /// the process: this is a multi-user service, and nothing about one user's
    /// run may be decided by the host's ambient configuration.
    pub search_proxy: Option<String>,
    /// Where the model presets are fetched from at boot, before they are
    /// written to the database the browse routes read. Defaults to models.dev's
    /// `catalog.json`; a deployment can mirror it locally, and the mirror must
    /// keep that shape.
    /// A fetch failure is logged and the previously stored catalog is kept
    /// rather than taking the service down — see `crates/presets`.
    pub model_directory_url: String,
    /// What the scratch runtime runs on. Read here, once, and nowhere else:
    /// nothing about a user's sandbox may come from this process's ambient
    /// environment.
    pub scratch: ScratchSettings,
    /// What plugins may keep in their per-binding stores. Read here, once.
    pub plugin_storage: crate::plugins::daemon::storage::Limits,
    /// The ceilings on what one plugin binding may start. Read here, once.
    pub binding_ceilings: crate::plugins::daemon::sessions::Ceilings,
    /// The ceilings on every project's spawned agents. Read here, once.
    pub agent_limits: crate::agent_limits::Ceilings,
    /// Where `/external/v1` takes its OAuth access tokens from. Read here, once.
    pub external: ExternalSettings,
}

/// The external API's settings. `/external/*` is mounted only when both the
/// issuer and the resource URI are set, so a deployment that has not
/// registered Faber's resource in Surge serves no external routes at all.
#[derive(Clone, Debug)]
pub struct ExternalSettings {
    /// `FABER_OAUTH_ISSUER`: Surge's issuer. A token's `iss` must equal it,
    /// and the signing keys and introspection endpoint are discovered from its
    /// authorization server metadata.
    pub issuer: Option<String>,
    /// `FABER_EXTERNAL_RESOURCE_URI`: Faber's resource as registered in Surge,
    /// `https://<faber>/external`. Tokens carry it as `aud`. It names no API
    /// version, so a later `v2` does not make every user reconnect.
    pub resource_uri: Option<String>,
    /// `FABER_INTROSPECT_TTL_SECS`: how long an `active` introspection answer
    /// is trusted before the token is introspected again.
    pub introspect_ttl: Duration,
    /// `FABER_OAUTH_JWKS_CACHE_SECS`: how long Surge's signing keys are cached.
    pub jwks_cache_ttl: Duration,
    /// `FABER_IDLE_RETIRE_SECS`: how long a managed project may go without a
    /// request before it is retired, for an app that stopped calling.
    pub idle_retire: Duration,
    /// `FABER_RETIRED_KEEP_SECS`: how long a retired managed project is kept
    /// before it is deleted.
    pub retired_keep: Duration,
    /// `FABER_TOOL_TIMEOUT_DEFAULT_SECS` and `FABER_TOOL_TIMEOUT_MAX_SECS`:
    /// how long a call of an app's tool waits for the app when the tool names
    /// no timeout, and the longest a tool may name.
    pub tool_timeouts: crate::integration::ToolTimeouts,
}

/// Thirty days, the default for both how long a managed project may go idle
/// and how long a retired one is kept.
const THIRTY_DAYS_SECS: u64 = 30 * 24 * 60 * 60;

impl ExternalSettings {
    pub fn from_env() -> Self {
        ExternalSettings::from_vars(|name| env::var(name).ok())
            .unwrap_or_else(|message| panic!("{message}"))
    }

    /// The settings from whatever `var` answers for each variable name.
    pub fn from_vars(var: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let set = |name: &str| {
            var(name)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        };
        let resource_uri = set("FABER_EXTERNAL_RESOURCE_URI");
        if let Some(uri) = &resource_uri {
            check_external_resource_uri(uri)?;
        }
        Ok(ExternalSettings {
            issuer: set("FABER_OAUTH_ISSUER"),
            resource_uri,
            introspect_ttl: Duration::from_secs(parse_var(
                "FABER_INTROSPECT_TTL_SECS",
                var("FABER_INTROSPECT_TTL_SECS"),
                60,
            )?),
            jwks_cache_ttl: Duration::from_secs(parse_var(
                "FABER_OAUTH_JWKS_CACHE_SECS",
                var("FABER_OAUTH_JWKS_CACHE_SECS"),
                300,
            )?),
            idle_retire: Duration::from_secs(parse_var(
                "FABER_IDLE_RETIRE_SECS",
                var("FABER_IDLE_RETIRE_SECS"),
                THIRTY_DAYS_SECS,
            )?),
            retired_keep: Duration::from_secs(parse_var(
                "FABER_RETIRED_KEEP_SECS",
                var("FABER_RETIRED_KEEP_SECS"),
                THIRTY_DAYS_SECS,
            )?),
            tool_timeouts: tool_timeouts(&var)?,
        })
    }
}

fn tool_timeouts(
    var: &impl Fn(&str) -> Option<String>,
) -> Result<crate::integration::ToolTimeouts, String> {
    let timeouts = crate::integration::ToolTimeouts {
        default: parse_var(
            "FABER_TOOL_TIMEOUT_DEFAULT_SECS",
            var("FABER_TOOL_TIMEOUT_DEFAULT_SECS"),
            crate::integration::TOOL_TIMEOUT_DEFAULT,
        )?,
        max: parse_var(
            "FABER_TOOL_TIMEOUT_MAX_SECS",
            var("FABER_TOOL_TIMEOUT_MAX_SECS"),
            crate::integration::TOOL_TIMEOUT_MAX,
        )?,
    };
    if timeouts.default == 0 || timeouts.default > timeouts.max {
        return Err(format!(
            "FABER_TOOL_TIMEOUT_DEFAULT_SECS must be from 1 to FABER_TOOL_TIMEOUT_MAX_SECS ({}), not {}",
            timeouts.max, timeouts.default
        ));
    }
    Ok(timeouts)
}

/// The resource URI's path is where its metadata lives
/// (`/.well-known/oauth-protected-resource` plus the path), and the routes
/// are served under it. Anything but `/external` would publish metadata, and
/// promise routes, at paths this server does not serve.
fn check_external_resource_uri(uri: &str) -> Result<(), String> {
    let parsed = url::Url::parse(uri)
        .map_err(|error| format!("FABER_EXTERNAL_RESOURCE_URI cannot be `{uri}`: {error}"))?;
    if parsed.path().trim_end_matches('/') != "/external" {
        return Err(format!(
            "FABER_EXTERNAL_RESOURCE_URI must name this server's `/external` path, not `{uri}`"
        ));
    }
    Ok(())
}

/// The operator's scratch settings. Scratch is unavailable unless both
/// `tenantd` and `image` are set.
#[derive(Clone, Debug, Default)]
pub struct ScratchSettings {
    /// tenantd's API: `FABER_TENANTD_SOCKET`, its Unix socket on this host,
    /// or `FABER_TENANTD_ENDPOINT` with `FABER_TENANTD_TLS_CA`, `_CERT` and
    /// `_KEY` (and optionally `_SERVER_NAME`), its mTLS listener. Unset,
    /// there is no scratch.
    pub tenantd: Option<scratch::Endpoint>,
    /// `FABER_SCRATCH_IMAGE`: the scratch image as a registry reference.
    pub image: Option<String>,
    /// `FABER_SCRATCH_PROFILE`: the tenantd profile scratch sandboxes run
    /// under, when not `scratch`.
    pub profile: Option<String>,
    /// `FABER_SCRATCH_QUOTA_BYTES`: what one user's scratches may hold in
    /// total, across all their sessions and projects. Unset is tenantd's
    /// default for the user's tenant.
    pub quota_bytes: Option<u64>,
    /// Why these settings cannot be used as given. Scratch is then off, and
    /// the log says why, rather than running with a limit the operator did
    /// not mean or taking the server down at boot.
    pub invalid: Option<String>,
}

impl ScratchSettings {
    pub fn from_env() -> Self {
        ScratchSettings::from_vars(|name| env::var(name).ok())
    }

    /// The settings from whatever `var` answers for each variable name.
    pub fn from_vars(var: impl Fn(&str) -> Option<String>) -> Self {
        let set = |name: &str| var(name).filter(|value| !value.trim().is_empty());
        let (quota_bytes, mut invalid) = match set("FABER_SCRATCH_QUOTA_BYTES") {
            None => (None, None),
            Some(value) => match value.trim().parse() {
                Ok(bytes) => (Some(bytes), None),
                Err(_) => (
                    None,
                    Some(format!(
                        "FABER_SCRATCH_QUOTA_BYTES must be a whole number of bytes, not `{}`",
                        value.trim()
                    )),
                ),
            },
        };
        let tenantd = match scratch::Endpoint::from_vars("FABER_TENANTD_", &var) {
            Ok(endpoint) => endpoint,
            Err(reason) => {
                invalid.get_or_insert(reason);
                None
            }
        };
        ScratchSettings {
            tenantd,
            image: set("FABER_SCRATCH_IMAGE").map(|image| image.trim().to_owned()),
            profile: set("FABER_SCRATCH_PROFILE").map(|profile| profile.trim().to_owned()),
            quota_bytes,
            invalid,
        }
    }
}

impl Config {
    pub fn from_env() -> Self {
        Self {
            database_url: env::var("DATABASE_URL").expect("DATABASE_URL must be set"),
            surge_url: env::var("SURGE_URL").unwrap_or_else(|_| "http://localhost:3000".to_owned()),
            surge_service_token: env::var("SURGE_SERVICE_TOKEN").ok(),
            surge_cookie_domain: env::var("SURGE_COOKIE_DOMAIN")
                .unwrap_or_else(|_| ".panit.dev".to_owned()),
            surge_auth_ui_origin: env::var("SURGE_AUTH_UI_ORIGIN")
                .unwrap_or_else(|_| "http://localhost:3000".to_owned()),
            surge_session_ttl: Duration::from_secs(required_valid(
                "SURGE_SESSION_TTL_SECS",
                72 * 3600,
            )),
            api_port: required_valid("API_PORT", 3001),
            cors_origins: env::var("CORS_ORIGIN")
                .ok()
                .map(|value| {
                    value
                        .split(',')
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default(),
            allow_local_hosts: required_valid("FABER_ALLOW_LOCAL_HOSTS", true),
            mcp_allow_local: required_valid("FABER_MCP_ALLOW_LOCAL", false),
            public_url: env::var("FABER_PUBLIC_URL")
                .ok()
                .map(|value| value.trim().trim_end_matches('/').to_owned())
                .filter(|value| !value.is_empty()),
            preview_domain: env::var("FABER_PREVIEW_DOMAIN")
                .unwrap_or_else(|_| "localhost".to_owned())
                .trim()
                .trim_start_matches('.')
                .to_owned(),
            preview_scheme: env::var("FABER_PREVIEW_SCHEME").unwrap_or_else(|_| "http".to_owned()),
            preview_connect_timeout: Duration::from_secs(required_valid(
                "FABER_PREVIEW_CONNECT_TIMEOUT_SECS",
                10,
            )),
            preview_header_timeout: Duration::from_secs(required_valid(
                "FABER_PREVIEW_HEADER_TIMEOUT_SECS",
                30,
            )),
            // The image copies the binaries here; a dev checkout falls back
            // to cargo's release directory, so `cargo run` can serve an
            // installer script built from a local `cargo build --release -p
            // faber-agent` without any further setup.
            agent_binary_dir: env::var("FABER_AGENT_BINARY_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from("target/release")),
            searxng_url: env::var("SEARXNG_URL")
                .ok()
                .filter(|value| !value.trim().is_empty()),
            parallel_api_key: env::var("PARALLEL_API_KEY")
                .ok()
                .filter(|value| !value.trim().is_empty()),
            search_public_network: required_valid("SEARCH_PUBLIC_NETWORK", false),
            search_proxy: env::var("SEARCH_PROXY")
                .ok()
                .filter(|value| !value.trim().is_empty()),
            model_directory_url: env::var("FABER_MODEL_DIRECTORY_URL")
                .ok()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| presets::DEFAULT_URL.to_owned()),
            scratch: ScratchSettings::from_env(),
            plugin_storage: crate::plugins::daemon::storage::Limits::from_env(),
            binding_ceilings: crate::plugins::daemon::sessions::Ceilings::from_env(),
            agent_limits: crate::agent_limits::Ceilings::from_env(),
            external: ExternalSettings::from_env(),
        }
    }
}

/// `value` parsed, or `default` when it is unset or blank. A value that does
/// not parse is an error rather than the default: a typo must not quietly run
/// the service on settings nobody chose.
fn parse_var<T>(name: &str, value: Option<String>, default: T) -> Result<T, String>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    match value.as_deref().map(str::trim) {
        None | Some("") => Ok(default),
        Some(text) => text
            .parse()
            .map_err(|error| format!("{name} cannot be `{text}`: {error}")),
    }
}

/// The environment variable `name`, stopping startup if its value is invalid.
fn required_valid<T>(name: &str, default: T) -> T
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    parse_var(name, env::var(name).ok(), default).unwrap_or_else(|message| panic!("{message}"))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn an_unset_or_blank_variable_takes_its_default() {
        assert_eq!(parse_var("API_PORT", None, 3001_u16), Ok(3001));
        assert_eq!(parse_var("API_PORT", Some("  ".into()), 3001_u16), Ok(3001));
    }

    #[test]
    fn a_valid_variable_is_used_and_an_invalid_one_is_refused() {
        assert_eq!(
            parse_var("API_PORT", Some(" 8080 ".into()), 3001_u16),
            Ok(8080)
        );
        let refused = parse_var("API_PORT", Some("30o1".into()), 3001_u16).unwrap_err();
        assert!(
            refused.contains("API_PORT") && refused.contains("30o1"),
            "{refused}"
        );
        assert!(parse_var("SEARCH_PUBLIC_NETWORK", Some("yes".into()), false).is_err());
    }

    fn external(vars: &[(&str, &str)]) -> Result<ExternalSettings, String> {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        ExternalSettings::from_vars(|name| vars.get(name).cloned())
    }

    #[test]
    fn external_settings_default_to_unmounted_with_a_minute_of_introspection() {
        let read = external(&[("FABER_OAUTH_ISSUER", "  ")]).unwrap();
        assert_eq!(read.issuer, None);
        assert_eq!(read.resource_uri, None);
        assert_eq!(read.introspect_ttl, Duration::from_secs(60));

        let read = external(&[
            ("FABER_OAUTH_ISSUER", " https://auth.example "),
            (
                "FABER_EXTERNAL_RESOURCE_URI",
                "https://faber.example/external",
            ),
            ("FABER_INTROSPECT_TTL_SECS", "5"),
        ])
        .unwrap();
        assert_eq!(read.issuer.as_deref(), Some("https://auth.example"));
        assert_eq!(
            read.resource_uri.as_deref(),
            Some("https://faber.example/external")
        );
        assert_eq!(read.introspect_ttl, Duration::from_secs(5));
    }

    #[test]
    fn managed_projects_retire_after_thirty_idle_days_and_are_kept_thirty_more() {
        let month = Duration::from_secs(30 * 24 * 60 * 60);
        let read = external(&[]).unwrap();
        assert_eq!((read.idle_retire, read.retired_keep), (month, month));

        let read = external(&[
            ("FABER_IDLE_RETIRE_SECS", "3600"),
            ("FABER_RETIRED_KEEP_SECS", "60"),
        ])
        .unwrap();
        assert_eq!(read.idle_retire, Duration::from_secs(3600));
        assert_eq!(read.retired_keep, Duration::from_secs(60));
        assert!(external(&[("FABER_IDLE_RETIRE_SECS", "soon")]).is_err());
    }

    #[test]
    fn tool_timeouts_default_to_a_minute_capped_at_ten_and_can_be_set() {
        let read = external(&[]).unwrap();
        assert_eq!(
            read.tool_timeouts,
            crate::integration::ToolTimeouts::default()
        );
        assert_eq!(
            (read.tool_timeouts.default, read.tool_timeouts.max),
            (60, 600)
        );

        let read = external(&[
            ("FABER_TOOL_TIMEOUT_DEFAULT_SECS", "10"),
            ("FABER_TOOL_TIMEOUT_MAX_SECS", "20"),
        ])
        .unwrap();
        assert_eq!(
            (read.tool_timeouts.default, read.tool_timeouts.max),
            (10, 20)
        );
        assert!(external(&[("FABER_TOOL_TIMEOUT_DEFAULT_SECS", "0")]).is_err());
        assert!(external(&[("FABER_TOOL_TIMEOUT_MAX_SECS", "30")]).is_err());
    }

    #[test]
    fn an_external_resource_uri_off_the_external_path_is_refused() {
        assert!(
            external(&[("FABER_EXTERNAL_RESOURCE_URI", "https://f.example/external/")]).is_ok()
        );
        for bad in [
            "https://f.example/external/v1",
            "https://f.example/",
            "https://f.example/mcp",
            "not a url",
        ] {
            assert!(
                external(&[("FABER_EXTERNAL_RESOURCE_URI", bad)]).is_err(),
                "{bad} was accepted"
            );
        }
        assert!(external(&[("FABER_INTROSPECT_TTL_SECS", "a minute")]).is_err());
    }

    fn settings(vars: &[(&str, &str)]) -> ScratchSettings {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        ScratchSettings::from_vars(|name| vars.get(name).cloned())
    }

    #[test]
    fn scratch_settings_come_from_their_variables_and_blank_is_unset() {
        let read = settings(&[
            ("FABER_SCRATCH_PROFILE", "  "),
            ("FABER_TENANTD_SOCKET", "/run/tenantd/api.sock"),
            (
                "FABER_SCRATCH_IMAGE",
                " registry.local/faber/scratch@sha256:abc ",
            ),
            ("FABER_SCRATCH_QUOTA_BYTES", " 1073741824 "),
        ]);
        assert_eq!(
            read.tenantd,
            Some(scratch::Endpoint::Socket("/run/tenantd/api.sock".into()))
        );
        assert_eq!(
            read.image.as_deref(),
            Some("registry.local/faber/scratch@sha256:abc")
        );
        assert_eq!(read.profile, None);
        assert_eq!(read.quota_bytes, Some(1 << 30));
        assert_eq!(read.invalid, None);

        let none = settings(&[]);
        assert!(none.tenantd.is_none() && none.quota_bytes.is_none() && none.invalid.is_none());
    }

    #[test]
    fn tenantd_over_mtls_needs_all_three_files() {
        let read = settings(&[
            ("FABER_TENANTD_ENDPOINT", "tenantd-1.internal:7443"),
            ("FABER_TENANTD_TLS_CA", "/tls/ca.pem"),
            ("FABER_TENANTD_TLS_CERT", "/tls/faber.pem"),
            ("FABER_TENANTD_TLS_KEY", "/tls/faber.key"),
        ]);
        assert_eq!(
            read.tenantd,
            Some(scratch::Endpoint::Tls(scratch::TlsEndpoint {
                address: "tenantd-1.internal:7443".into(),
                server_name: None,
                ca: "/tls/ca.pem".into(),
                cert: "/tls/faber.pem".into(),
                key: "/tls/faber.key".into(),
            }))
        );
        assert_eq!(read.invalid, None);

        let read = settings(&[
            ("FABER_TENANTD_ENDPOINT", "tenantd-1.internal:7443"),
            ("FABER_TENANTD_TLS_CA", "/tls/ca.pem"),
        ]);
        assert_eq!(read.tenantd, None);
        assert!(read.invalid.unwrap().contains("FABER_TENANTD_TLS_CERT"));

        let read = settings(&[
            ("FABER_TENANTD_SOCKET", "/run/tenantd/api.sock"),
            ("FABER_TENANTD_ENDPOINT", "tenantd-1.internal:7443"),
        ]);
        assert!(read.invalid.is_some());
    }

    #[test]
    fn a_malformed_quota_turns_scratch_off_instead_of_panicking() {
        let read = settings(&[("FABER_SCRATCH_QUOTA_BYTES", "10G")]);
        assert_eq!(read.quota_bytes, None);
        assert_eq!(
            read.invalid.as_deref(),
            Some("FABER_SCRATCH_QUOTA_BYTES must be a whole number of bytes, not `10G`")
        );
    }
}
