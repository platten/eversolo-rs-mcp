//! Opt-in Streamable HTTP transport for the same tool registry stdio serves.
//!
//! Loopback only — remote clients reach it through SSH forwarding — and every
//! request must present the local bearer token before MCP handling starts.
//! Host and Origin are validated against an exact loopback allowlist pinned to
//! the bound port (a foreign port is foreign, even on loopback), and request
//! bodies are bounded, so a browser tab or a misdirected scan cannot reach the
//! devices through this listener.

use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::body::Body;
use axum::http::{Request, Response, StatusCode, header};
use bytes::{Bytes, BytesMut};
use http_body_util::{BodyExt, Full};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, ListToolsResult, PaginatedRequestParams, ServerConfig,
    Tool,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use rmcp::{ErrorData, RoleServer, ServerHandler};
use tower_service::Service;

use crate::tools;

/// Request bodies are bounded to the same size as device reads.
pub const MAX_REQUEST_BYTES: usize = 1024 * 1024;

/// Excess past the bound is drained, but only this far; beyond it the
/// connection simply closes (a pathological sender, not a client race).
const DRAIN_MAX_BYTES: usize = 8 * MAX_REQUEST_BYTES;

/// A shorter token is guessable enough to matter on a shared LAN.
pub const MIN_TOKEN_LEN: usize = 16;

pub const DEFAULT_PORT: u16 = 8420;

const TOKEN_ENV: &str = "EVERSOLO_HTTP_TOKEN";
const PORT_ENV: &str = "EVERSOLO_HTTP_PORT";

/// Listener settings, resolved from the environment before serving.
#[derive(Debug, Clone)]
pub struct Options {
    pub port: u16,
    pub token: String,
}

impl Options {
    /// Fail-closed: the token must be supplied locally; the port defaults to
    /// [`DEFAULT_PORT`] and may be `0` for an ephemeral port.
    pub fn from_env() -> Result<Self, String> {
        let token = std::env::var(TOKEN_ENV)
            .map_err(|_| format!("http: {TOKEN_ENV} must be set to a local secret"))?;
        if token.trim().chars().count() < MIN_TOKEN_LEN {
            return Err(format!(
                "http: {TOKEN_ENV} must hold at least {MIN_TOKEN_LEN} characters"
            ));
        }
        let port = match std::env::var(PORT_ENV) {
            Err(_) => DEFAULT_PORT,
            Ok(value) => value
                .parse()
                .map_err(|_| format!("http: {PORT_ENV} is not a valid port number: {value:?}"))?,
        };
        Ok(Self { port, token })
    }
}

/// Serve the tools over Streamable HTTP on `127.0.0.1:<port>`. The listener
/// prints its URL to stderr, then serves until the process is stopped.
pub async fn serve(tools: tools::EversoloTools, options: Options) -> Result<(), String> {
    // The transport builds a handler per session/request; share the registry
    // behind an Arc instead of cloning devices.
    let tools = Arc::new(tools);

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", options.port))
        .await
        .map_err(|e| format!("http: bind 127.0.0.1:{}: {e}", options.port))?;
    let addr = listener.local_addr().map_err(|e| format!("http: {e}"))?;

    // Pin the allowlists to the bound authority: exact loopback host and
    // port, no wildcards. A port-forwarded browser on another port is denied.
    let port = addr.port();
    let config = StreamableHttpServerConfig::default()
        .with_allowed_hosts([
            format!("localhost:{port}"),
            format!("127.0.0.1:{port}"),
            format!("[::1]:{port}"),
        ])
        .with_allowed_origins([
            format!("http://localhost:{port}"),
            format!("http://127.0.0.1:{port}"),
            format!("http://[::1]:{port}"),
        ])
        .with_max_request_body_bytes(MAX_REQUEST_BYTES);
    let gate = BearerGate {
        token: options.token.clone(),
        inner: StreamableHttpService::new(
            {
                let tools = Arc::clone(&tools);
                move || Ok(HttpTools(Arc::clone(&tools)))
            },
            Default::default(),
            config,
        ),
    };

    eprintln!("listening on http://{addr}/mcp");

    let router = axum::Router::new().route_service("/mcp", gate);
    axum::serve(listener, router)
        .await
        .map_err(|e| format!("http: {e}"))
}

/// ServerHandler wrapper: the registry is shared behind an Arc.
struct HttpTools(Arc<tools::EversoloTools>);

impl ServerHandler for HttpTools {
    fn get_info(&self) -> ServerConfig {
        self.0.get_info()
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.0.get_tool(name)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        self.0.call_tool(request, context).await
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        self.0.list_tools(request, context).await
    }
}

type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// Checks the bearer token on every request before the MCP transport sees it.
struct BearerGate {
    token: String,
    inner: StreamableHttpService<HttpTools, LocalSessionManager>,
}

impl Clone for BearerGate {
    fn clone(&self) -> Self {
        Self {
            token: self.token.clone(),
            inner: self.inner.clone(),
        }
    }
}

impl Service<Request<Body>> for BearerGate {
    type Response = Response<http_body_util::combinators::BoxBody<Bytes, Infallible>>;
    type Error = Infallible;
    type Future = BoxFuture<Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: Request<Body>) -> Self::Future {
        if !authorized(&self.token, &request) {
            return Box::pin(async move { Ok(unauthorized()) });
        }
        let mut inner = self.inner.clone();
        Box::pin(async move {
            let (parts, body) = request.into_parts();
            // Buffer under the bound before the MCP transport sees the body.
            // An oversized request is answered only after the excess has been
            // drained, so the client is never connection-reset mid-write;
            // rmcp's own streaming 413 stays as unreachable backstop.
            match read_capped(body).await {
                Ok(bytes) => {
                    let request = Request::from_parts(parts, Body::from(bytes.to_vec()));
                    inner.call(request).await
                }
                Err(()) => Ok(payload_too_large()),
            }
        })
    }
}

/// Reads the whole body under [`MAX_REQUEST_BYTES`]. On overflow the excess
/// is drained (bounded by [`DRAIN_MAX_BYTES`]) so the client finishes writing
/// before the 413 lands. A body error yields what arrived; the transport
/// classifies the truncation.
async fn read_capped(mut body: Body) -> Result<Bytes, ()> {
    let mut buffered = BytesMut::new();
    loop {
        let Some(frame) = body.frame().await else {
            return Ok(buffered.freeze());
        };
        let Ok(frame) = frame else {
            return Ok(buffered.freeze());
        };
        let Ok(data) = frame.into_data() else {
            continue;
        };
        buffered.extend_from_slice(&data);
        if buffered.len() > MAX_REQUEST_BYTES {
            let mut drained = 0;
            while drained < DRAIN_MAX_BYTES {
                match body.frame().await {
                    None => break,
                    Some(Ok(frame)) => match frame.into_data() {
                        Ok(data) => drained += data.len(),
                        Err(_) => break,
                    },
                    Some(Err(_)) => break,
                }
            }
            return Err(());
        }
    }
}

/// `Authorization: Bearer <token>`, compared without data-dependent
/// branching; only the length is revealed early, which is not secret.
fn authorized(token: &str, request: &Request<Body>) -> bool {
    let presented = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, token)| token);
    match presented {
        Some(presented) => constant_time_eq(token.as_bytes(), presented.as_bytes()),
        None => false,
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = u8::from(a.len() != b.len());
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

fn payload_too_large() -> Response<http_body_util::combinators::BoxBody<Bytes, Infallible>> {
    Response::builder()
        .status(StatusCode::PAYLOAD_TOO_LARGE)
        .header(header::CONTENT_TYPE, "application/json")
        .body(
            Full::new(Bytes::from(format!(
                "request body exceeds {MAX_REQUEST_BYTES} bytes"
            )))
            .boxed(),
        )
        .expect("static response is valid")
}

fn unauthorized() -> Response<http_body_util::combinators::BoxBody<Bytes, Infallible>> {
    Response::builder()
        .status(StatusCode::UNAUTHORIZED)
        .header(header::WWW_AUTHENTICATE, "Bearer")
        .header(header::CONTENT_TYPE, "application/json")
        .body(
            Full::new(Bytes::from_static(
                b"{\"error\":\"missing or invalid bearer token\"}",
            ))
            .boxed(),
        )
        .expect("static response is valid")
}
