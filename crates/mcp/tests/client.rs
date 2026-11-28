//! A connection against a real rmcp server on loopback.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::Request;
use axum::middleware::{self, Next};
use mcp::{
    Anonymous, AnyUrl, Connection, Content, Egress, Error, Limits, Refused, RegisteredResources,
    StaticBearer,
};
use rmcp::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{MaybeSendFuture, RequestContext, RoleServer};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use secrecy::SecretString;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;

#[derive(Clone, Default)]
struct Seen {
    authorization: Arc<Mutex<Vec<Option<String>>>>,
    cancelled: Arc<Notify>,
    started: Arc<Notify>,
}

#[derive(Clone)]
struct Server {
    seen: Seen,
}

fn tool(name: &'static str) -> Tool {
    let schema = json!({"type": "object", "properties": {"text": {"type": "string"}}});
    let Value::Object(schema) = schema else {
        unreachable!()
    };
    Tool::new(name, format!("the {name} tool"), Arc::new(schema))
}

impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + MaybeSendFuture + '_ {
        std::future::ready(Ok(ListToolsResult::with_all_items(vec![
            tool("echo"),
            tool("slow"),
            tool("picture"),
            tool("fail"),
            tool("big"),
        ])))
    }

    fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CallToolResponse, ErrorData>> + MaybeSendFuture + '_ {
        let seen = self.seen.clone();
        async move {
            let text = request
                .arguments
                .as_ref()
                .and_then(|args| args.get("text"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let result = match request.name.as_ref() {
                "echo" => CallToolResult::success(vec![ContentBlock::text(text)]),
                "slow" => {
                    seen.started.notify_one();
                    tokio::select! {
                        _ = context.ct.cancelled() => seen.cancelled.notify_one(),
                        _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                    }
                    CallToolResult::success(vec![ContentBlock::text("finished")])
                }
                "picture" => CallToolResult::success(vec![
                    ContentBlock::text("a picture"),
                    ContentBlock::image("iVBORw0KGgo=", "image/png"),
                ]),
                "fail" => CallToolResult::error(vec![ContentBlock::text("it broke")]),
                "big" => CallToolResult::success(vec![ContentBlock::text("x".repeat(1000))]),
                _ => return Err(ErrorData::invalid_params("no such tool", None)),
            };
            Ok(result.into())
        }
    }
}

async fn serve(seen: Seen) -> String {
    let service: StreamableHttpService<Server, LocalSessionManager> = StreamableHttpService::new(
        {
            let seen = seen.clone();
            move || Ok(Server { seen: seen.clone() })
        },
        Default::default(),
        StreamableHttpServerConfig::default(),
    );
    let record = seen.authorization.clone();
    let router = axum::Router::new()
        .nest_service("/mcp", service)
        .layer(middleware::from_fn(move |request: Request, next: Next| {
            let record = record.clone();
            async move {
                let header = request
                    .headers()
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned);
                record.lock().unwrap().push(header);
                next.run(request).await
            }
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await });
    format!("http://{address}/mcp")
}

fn limits() -> Limits {
    Limits {
        result_text: 100,
        ..Limits::default()
    }
}

async fn open(url: &str) -> Connection {
    Connection::open(url, &Anonymous, &AnyUrl, Egress::allow_local(), limits())
        .await
        .unwrap()
}

#[tokio::test]
async fn lists_and_calls_tools() {
    let url = serve(Seen::default()).await;
    let connection = open(&url).await;

    let tools = connection.list_tools().await.unwrap();
    let names: Vec<_> = tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(names, ["echo", "slow", "picture", "fail", "big"]);
    assert_eq!(tools[0].description.as_deref(), Some("the echo tool"));
    assert_eq!(tools[0].input_schema["type"], "object");

    let mut args = Map::new();
    args.insert("text".into(), json!("hi there"));
    let echoed = connection.call_tool("echo", args, None).await.unwrap();
    assert_eq!(echoed.content, vec![Content::Text("hi there".into())]);
    assert!(!echoed.is_error);

    let picture = connection
        .call_tool("picture", Map::new(), None)
        .await
        .unwrap();
    assert!(
        matches!(&picture.content[1], Content::Image { mime_type, .. } if mime_type == "image/png")
    );
    assert_eq!(
        picture.text(),
        "a picture\n\n[image omitted: image/png, 8 B]"
    );

    let failed = connection
        .call_tool("fail", Map::new(), None)
        .await
        .unwrap();
    assert!(failed.is_error);
    assert_eq!(failed.text(), "it broke");

    let big = connection.call_tool("big", Map::new(), None).await.unwrap();
    assert!(big.truncated);
    assert!(big.text().starts_with(&"x".repeat(100)));

    let unknown = connection.call_tool("nope", Map::new(), None).await;
    assert!(matches!(unknown, Err(Error::Server(message)) if message.contains("no such tool")));

    connection.close().await;
}

#[tokio::test]
async fn sends_the_bearer_token() {
    let seen = Seen::default();
    let url = serve(seen.clone()).await;
    let credential = StaticBearer::new(SecretString::from("s3cret"));
    let connection = Connection::open(&url, &credential, &AnyUrl, Egress::allow_local(), limits())
        .await
        .unwrap();
    connection.list_tools().await.unwrap();
    let headers = seen.authorization.lock().unwrap().clone();
    assert!(!headers.is_empty());
    assert!(
        headers
            .iter()
            .all(|header| header.as_deref() == Some("Bearer s3cret"))
    );
}

#[tokio::test]
async fn a_timed_out_call_is_cancelled_at_the_server() {
    let seen = Seen::default();
    let url = serve(seen.clone()).await;
    let connection = open(&url).await;
    let outcome = connection
        .call_tool("slow", Map::new(), Some(Duration::from_millis(300)))
        .await;
    assert!(matches!(outcome, Err(Error::Timeout(_))));
    tokio::time::timeout(Duration::from_secs(5), seen.cancelled.notified())
        .await
        .expect("the server saw the cancellation");
}

#[tokio::test]
async fn a_dropped_call_is_cancelled_at_the_server() {
    let seen = Seen::default();
    let url = serve(seen.clone()).await;
    let connection = Arc::new(open(&url).await);
    let call = tokio::spawn({
        let connection = Arc::clone(&connection);
        async move { connection.call_tool("slow", Map::new(), None).await }
    });
    seen.started.notified().await;
    call.abort();
    tokio::time::timeout(Duration::from_secs(5), seen.cancelled.notified())
        .await
        .expect("the server saw the cancellation");
}

#[tokio::test]
async fn strict_egress_refuses_loopback() {
    let url = serve(Seen::default()).await;
    let refused = Connection::open(&url, &Anonymous, &AnyUrl, Egress::strict(), limits()).await;
    assert!(matches!(refused, Err(Error::Refused(Refused::Scheme))));
    let https = url.replace("http://", "https://");
    let refused = Connection::open(&https, &Anonymous, &AnyUrl, Egress::strict(), limits()).await;
    assert!(matches!(refused, Err(Error::Refused(Refused::Address(_)))));
}

#[tokio::test]
async fn the_policy_runs_first() {
    let url = serve(Seen::default()).await;
    let policy = RegisteredResources::new(["https://tools.example.com/mcp"]);
    let refused =
        Connection::open(&url, &Anonymous, &policy, Egress::allow_local(), limits()).await;
    assert!(matches!(
        refused,
        Err(Error::Refused(Refused::NotRegistered))
    ));
    let policy = RegisteredResources::new([url.as_str()]);
    Connection::open(&url, &Anonymous, &policy, Egress::allow_local(), limits())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_redirect_is_not_followed() {
    // A server that answers everything with a redirect to the real one.
    let real = serve(Seen::default()).await;
    let router = axum::Router::new().fallback(move || {
        let real = real.clone();
        async move { axum::response::Redirect::temporary(&real) }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await });
    let opened = Connection::open(
        &format!("http://{address}/mcp"),
        &Anonymous,
        &AnyUrl,
        Egress::allow_local(),
        limits(),
    )
    .await;
    assert!(
        matches!(opened, Err(Error::Connect(_))),
        "{:?}",
        opened.err()
    );
}
