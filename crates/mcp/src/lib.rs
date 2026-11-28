//! Faber's MCP client.
//!
//! A [`Connection`] is one open session with a remote MCP server over
//! streamable HTTP. It lists the server's tools and calls them; nothing
//! else of MCP (resources, prompts, sampling) is used. Opening one takes
//! the URL, a [`Credential`] for it, and the [`UrlPolicy`] of whoever
//! supplied the URL; every connection also passes the [`Egress`] guard.
//!
//! - **Timeouts.** Opening, listing and each call are bounded by
//!   [`Limits`]. A call that runs out of time is cancelled at the server.
//! - **Cancellation.** Dropping a call's future cancels it: the server is
//!   sent `notifications/cancelled` for the request. An interrupted run
//!   drops its calls, and that is the whole of the interrupt.
//! - **Results.** Text, images and the rest map to [`Content`]. A result's
//!   text is cut to [`Limits::result_text`] bytes, and a response body over
//!   [`Limits::response_body`] is refused before it is decoded.
//! - **Nothing ambient.** No proxy variables, no system roots, no
//!   redirects: the HTTP client is built here for this one connection.

mod content;
mod egress;
mod policy;

use std::sync::Arc;
use std::time::Duration;

use rmcp::model::{CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation};
use rmcp::service::{RunningService, ServiceError};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{RoleClient, ServiceExt};
use secrecy::ExposeSecret;
use serde_json::{Map, Value};
use url::Url;

pub use content::{Content, Outcome};
pub use egress::{Egress, is_public};
pub use policy::{
    Anonymous, AnyUrl, Credential, CredentialError, RegisteredResources, StaticBearer, UrlPolicy,
};

/// Bytes of text one result keeps by default.
pub const RESULT_TEXT_MAX: usize = 64 * 1024;

/// How long things may take, and how much a server may send.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Opening the connection: resolving, TLS, `initialize`.
    pub connect: Duration,
    /// One `tools/list`, all its pages together.
    pub list: Duration,
    /// One `tools/call`, unless the call names its own.
    pub call: Duration,
    /// Text one result keeps; the rest is cut.
    pub result_text: usize,
    /// The largest response body read at all.
    pub response_body: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            connect: Duration::from_secs(15),
            list: Duration::from_secs(30),
            call: Duration::from_secs(60),
            result_text: RESULT_TEXT_MAX,
            response_body: 16 * 1024 * 1024,
        }
    }
}

/// Why a URL is not one to connect to.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    #[error("the URL is not a registered resource")]
    NotRegistered,
    #[error("the URL must use https")]
    Scheme,
    #[error("the URL must not carry credentials")]
    Credentials,
    #[error("the URL has no host")]
    NoHost,
    #[error("the host could not be resolved: {0}")]
    Resolve(String),
    #[error("the host resolves to {0}, which is not a public address")]
    Address(std::net::IpAddr),
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Refused(#[from] Refused),
    #[error("the credential failed: {0}")]
    Credential(#[from] CredentialError),
    #[error("timed out after {0:?}")]
    Timeout(Duration),
    #[error("could not connect: {0}")]
    Connect(String),
    /// The server answered with a JSON-RPC error (an unknown tool, bad
    /// arguments) or broke the protocol.
    #[error("the server refused the request: {0}")]
    Server(String),
    /// The connection is gone.
    #[error("the connection closed: {0}")]
    Closed(String),
}

impl From<ServiceError> for Error {
    fn from(error: ServiceError) -> Self {
        match error {
            ServiceError::McpError(error) => Error::Server(error.message.into_owned()),
            ServiceError::Timeout { timeout } => Error::Timeout(timeout),
            ServiceError::TransportClosed => Error::Closed("transport closed".into()),
            other => Error::Closed(other.to_string()),
        }
    }
}

/// A tool a server offers.
#[derive(Clone, Debug, PartialEq)]
pub struct Tool {
    pub name: String,
    pub description: Option<String>,
    /// A JSON Schema object.
    pub input_schema: Value,
}

/// One open session with a server. Cheap to share behind an `Arc`; calls
/// may run concurrently.
pub struct Connection {
    service: RunningService<RoleClient, ClientConfig>,
    limits: Limits,
}

impl Connection {
    /// Opens a connection: checks the URL against `policy` and `egress`,
    /// resolves and pins its host, and runs MCP's `initialize`.
    pub async fn open(
        url: &str,
        credential: &dyn Credential,
        policy: &dyn UrlPolicy,
        egress: Egress,
        limits: Limits,
    ) -> Result<Connection, Error> {
        let url = Url::parse(url).map_err(|error| Error::Connect(error.to_string()))?;
        policy.admit(&url)?;
        let opened = async {
            let pinned = egress.resolve(&url).await?;
            let http = http_client(pinned, egress, limits)?;
            let mut config = StreamableHttpClientTransportConfig::with_uri(url.as_str())
                .max_json_response_size(limits.response_body)
                .max_sse_event_size(limits.response_body);
            if let Some(token) = credential.bearer().await? {
                config = config.auth_header(token.expose_secret().to_owned());
            }
            let transport = StreamableHttpClientTransport::with_client(http, config);
            let info = ClientConfig::new(
                ClientCapabilities::default(),
                Implementation::new("faber", env!("CARGO_PKG_VERSION")),
            );
            info.serve(transport)
                .await
                .map_err(|error| Error::Connect(error.to_string()))
        };
        let service = tokio::time::timeout(limits.connect, opened)
            .await
            .map_err(|_| Error::Timeout(limits.connect))??;
        Ok(Connection { service, limits })
    }

    /// The server's tools, every page of them.
    pub async fn list_tools(&self) -> Result<Vec<Tool>, Error> {
        let tools = tokio::time::timeout(self.limits.list, self.service.list_all_tools())
            .await
            .map_err(|_| Error::Timeout(self.limits.list))??;
        Ok(tools
            .into_iter()
            .map(|tool| Tool {
                name: tool.name.into_owned(),
                description: tool.description.map(|text| text.into_owned()),
                input_schema: Value::Object((*tool.input_schema).clone()),
            })
            .collect())
    }

    /// Calls a tool, waiting at most `timeout` (the connection's default
    /// when `None`). Dropping the future cancels the call at the server.
    pub async fn call_tool(
        &self,
        name: &str,
        arguments: Map<String, Value>,
        timeout: Option<Duration>,
    ) -> Result<Outcome, Error> {
        let timeout = timeout.unwrap_or(self.limits.call);
        let params = CallToolRequestParams::new(name.to_owned()).with_arguments(arguments);
        // A timeout drops the request's future, which is what sends the
        // server its cancellation.
        let result = tokio::time::timeout(timeout, self.service.call_tool(params))
            .await
            .map_err(|_| Error::Timeout(timeout))??;
        Ok(content::outcome(result, self.limits.result_text))
    }

    /// Ends the session, telling the server.
    pub async fn close(mut self) {
        let _ = self.service.close().await;
    }
}

fn http_client(
    pinned: egress::Pinned,
    egress: Egress,
    limits: Limits,
) -> Result<reqwest::Client, Error> {
    reqwest::Client::builder()
        .tls_backend_preconfigured(tls())
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .https_only(egress == Egress::strict())
        .dns_resolver(Arc::new(pinned))
        .connect_timeout(limits.connect)
        .build()
        .map_err(|error| Error::Connect(error.to_string()))
}

/// webpki's roots and the `ring` provider, nothing read from the system.
fn tls() -> rustls::ClientConfig {
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("ring supports the default protocol versions")
        .with_root_certificates(roots)
        .with_no_client_auth()
}
