use std::io::Write;
use std::net::IpAddr;
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::DefaultBodyLimit;
use axum::extract::Request;
use axum::extract::State;
use axum::http::HeaderValue;
use axum::http::StatusCode;
use axum::http::header::AUTHORIZATION;
use axum::http::header::WWW_AUTHENTICATE;
use axum::middleware;
use axum::middleware::Next;
use axum::response::IntoResponse;
use axum::response::Json;
use axum::response::Response;
use axum::routing::get;
use axum::routing::post;
use clap::Parser;
use jev_core::Error;
use jev_core::Result;
use jev_core::Signal;
use jev_core::providers::ProviderKind;
use jev_core::synth::SynthRequest;
use jev_core::synth::synthesize;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::net::TcpStream;

use crate::Environment;
use crate::args::parse_provider;
use crate::mcp::DecideToolArgs;
use crate::mcp::McpState;
use crate::mcp::RunRequest;
use crate::mcp::SynthToolArgs;
use crate::mcp::execute_run;
use crate::mcp::handle_mcp_request;
use crate::mcp::parse_error_response;
use crate::mcp::resolve_workspace_option;
use crate::mcp::run_decide_structured;

const DEFAULT_HOST: &str = "127.0.0.1";
const DEFAULT_PORT: u16 = 8787;
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

const SERVE_HELP: &str = "\
jev-code serve [options]

Start the Jev Code HTTP REST and Streamable HTTP MCP gateway.

Options:
  --host <ip>         Bind IP address (default: 127.0.0.1, env: JEV_LISTEN_ADDRESS)
  --port <port>       Bind TCP port, or 0 for ephemeral (default: 8787, env: JEV_LISTEN_PORT)
  --token <secret>    Require Authorization: Bearer <secret> on /v1/* and /mcp (env: JEV_GATEWAY_TOKEN)
  --provider <name>   Default decision provider (typesafe, openai, gemini, cloudflare, openai-compat)
  --model <id>        Default model identifier
  --workspace <dir>   Workspace directory for /v1/run and write=true /v1/synth (env: JEV_WORKSPACE)
  --allow-run         Enable /v1/run, jev_run, and write=true synthesis (env: JEV_ALLOW_RUN=1)
  --allow-outside     Allow file mutations outside workspace when --allow-run is set
  --yes               Auto-approve shell commands during /v1/run and jev_run
  --help, -h          Show help
";

const PROBE_HELP: &str = "\
jev-code probe [--url <http://host:port/path>]

Check gateway readiness over HTTP/1.1 (default: http://127.0.0.1:${JEV_LISTEN_PORT:-8787}/readyz).
Exits 0 on HTTP 200, 1 otherwise.
";

#[derive(Debug, Parser)]
#[command(disable_help_flag = true, disable_version_flag = true)]
struct ServeArgs {
    #[arg(long, short = 'h')]
    help: bool,
    #[arg(long)]
    host: Option<String>,
    #[arg(long)]
    port: Option<u16>,
    #[arg(long)]
    token: Option<String>,
    #[arg(long, value_parser = parse_provider)]
    provider: Option<ProviderKind>,
    #[arg(long)]
    model: Option<String>,
    #[arg(long)]
    workspace: Option<PathBuf>,
    #[arg(long)]
    allow_run: bool,
    #[arg(long)]
    allow_outside: bool,
    #[arg(long)]
    yes: bool,
}

#[derive(Debug, Parser)]
#[command(disable_help_flag = true, disable_version_flag = true)]
struct ProbeArgs {
    #[arg(long, short = 'h')]
    help: bool,
    #[arg(long)]
    url: Option<String>,
}

#[derive(Clone)]
pub struct GatewayState {
    pub mcp: McpState,
    pub token: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HealthResponse {
    ok: bool,
    version: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReadyResponse {
    ok: bool,
    version: &'static str,
    default_provider: &'static str,
    providers: Vec<jev_core::providers::ProviderSummary>,
    languages: Vec<jev_core::synth::LanguageInfo>,
}

fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({
            "ok": false,
            "error": message.into(),
        })),
    )
        .into_response()
}

pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let max_len = left.len().max(right.len());
    let mut diff = left.len() ^ right.len();
    for index in 0..max_len {
        let a = left.get(index).copied().unwrap_or(0);
        let b = right.get(index).copied().unwrap_or(0);
        diff |= usize::from(a ^ b);
    }
    diff == 0
}

async fn require_auth(
    State(state): State<Arc<GatewayState>>,
    request: Request,
    next: Next,
) -> Response {
    let Some(expected) = state.token.as_deref() else {
        return next.run(request).await;
    };
    let provided = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once(' '))
        .and_then(|(scheme, token)| scheme.eq_ignore_ascii_case("bearer").then_some(token));
    if let Some(provided) = provided
        && constant_time_eq(provided.as_bytes(), expected.as_bytes())
    {
        return next.run(request).await;
    }
    let mut response = json_error(StatusCode::UNAUTHORIZED, "Unauthorized.");
    response
        .headers_mut()
        .insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    response
}

async fn healthz() -> Json<HealthResponse> {
    Json(HealthResponse {
        ok: true,
        version: env!("CARGO_PKG_VERSION"),
    })
}

async fn readyz(State(state): State<Arc<GatewayState>>) -> Response {
    let providers = match state
        .mcp
        .environment
        .providers_response(state.mcp.default_provider)
    {
        Ok(response) => response,
        Err(error) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    };
    (
        StatusCode::OK,
        Json(ReadyResponse {
            ok: true,
            version: env!("CARGO_PKG_VERSION"),
            default_provider: providers.default,
            providers: providers.providers,
            languages: jev_core::synth::list_languages(),
        }),
    )
        .into_response()
}

async fn ast_list() -> Json<crate::AstListResponse> {
    Json(crate::ast_list_response())
}

async fn providers_list(State(state): State<Arc<GatewayState>>) -> Response {
    match state
        .mcp
        .environment
        .providers_response(state.mcp.default_provider)
    {
        Ok(response) => (StatusCode::OK, Json(response)).into_response(),
        Err(error) => json_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

async fn decide_handler(
    State(state): State<Arc<GatewayState>>,
    Json(body): Json<DecideToolArgs>,
) -> Response {
    let provider = match state
        .mcp
        .resolve_provider(body.provider.as_deref(), body.model.as_deref())
        .await
    {
        Ok((provider, _, _)) => provider,
        Err(error) => return json_error(StatusCode::BAD_REQUEST, error.to_string()),
    };
    let response = match run_decide_structured(body.request, provider).await {
        Ok(response) => response,
        Err(error) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    };
    let status = if response.ok {
        StatusCode::OK
    } else {
        StatusCode::BAD_REQUEST
    };
    (status, Json(response)).into_response()
}

async fn synth_handler(
    State(state): State<Arc<GatewayState>>,
    Json(body): Json<SynthToolArgs>,
) -> Response {
    if body.write && !state.mcp.allow_run {
        return json_error(
            StatusCode::FORBIDDEN,
            "File writes are disabled; start with --allow-run or JEV_ALLOW_RUN=1.",
        );
    }
    let provider = match state
        .mcp
        .resolve_provider(body.provider.as_deref(), body.model.as_deref())
        .await
    {
        Ok((provider, _, _)) => provider,
        Err(error) => return json_error(StatusCode::BAD_REQUEST, error.to_string()),
    };
    let request = SynthRequest {
        prompt: body.prompt,
        language: body.language,
        path: body.path,
        context: body.context,
        workspace: state.mcp.workspace.clone(),
        write: body.write,
        allow_outside_workspace: state.mcp.allow_outside,
        max_requests: body.max_requests,
        max_steps: body.max_steps,
        timeout_ms: body.timeout_ms,
        concurrency: body.concurrency,
        search_width: body.search_width,
    };
    match synthesize(request, provider, Signal::never()).await {
        Ok(response) => (StatusCode::OK, Json(response)).into_response(),
        Err(error) => json_error(StatusCode::BAD_REQUEST, error.to_string()),
    }
}

async fn run_handler(
    State(state): State<Arc<GatewayState>>,
    Json(body): Json<RunRequest>,
) -> Response {
    if !state.mcp.allow_run {
        return json_error(
            StatusCode::FORBIDDEN,
            "Agent runs are disabled; start with --allow-run or JEV_ALLOW_RUN=1.",
        );
    }
    match execute_run(&state.mcp, body).await {
        Ok(response) => (StatusCode::OK, Json(response)).into_response(),
        Err(error) => json_error(StatusCode::BAD_REQUEST, error.to_string()),
    }
}

async fn mcp_handler(State(state): State<Arc<GatewayState>>, body: Bytes) -> Response {
    let value: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(parse_error_response(format!("Parse error: {error}"))),
            )
                .into_response();
        }
    };
    match handle_mcp_request(&state.mcp, value).await {
        Some(reply) => (StatusCode::OK, Json(reply)).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

pub fn build_router(state: Arc<GatewayState>) -> Router {
    let protected = Router::new()
        .route("/v1/ast", get(ast_list))
        .route("/v1/providers", get(providers_list))
        .route("/v1/decide", post(decide_handler))
        .route("/v1/synth", post(synth_handler))
        .route("/v1/run", post(run_handler))
        .route("/mcp", post(mcp_handler))
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            require_auth,
        ));
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .merge(protected)
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state)
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let ctrl_c = async {
            let _ = tokio::signal::ctrl_c().await;
        };
        let terminate = async {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(mut signal) => {
                    let _ = signal.recv().await;
                }
                Err(_) => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            () = ctrl_c => {}
            () = terminate => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn resolve_listen_port(cli_port: Option<u16>, environment: &Environment) -> Result<u16> {
    if let Some(port) = cli_port {
        return Ok(port);
    }
    match environment
        .get("JEV_LISTEN_PORT")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    {
        Some(raw) => raw
            .parse::<u16>()
            .map_err(|_| Error::failed(format!("Invalid JEV_LISTEN_PORT: \"{raw}\"."))),
        None => Ok(DEFAULT_PORT),
    }
}

fn resolve_listen_host(cli_host: Option<String>, environment: &Environment) -> Result<IpAddr> {
    let raw = cli_host
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .or_else(|| {
            environment
                .get("JEV_LISTEN_ADDRESS")
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_else(|| DEFAULT_HOST.to_owned());
    raw.parse::<IpAddr>()
        .map_err(|_| Error::failed(format!("Invalid listen address: \"{raw}\".")))
}

pub async fn serve(argv: &[String], cwd: &Path, environment: &Environment) -> Result<u8> {
    let args =
        ServeArgs::try_parse_from(std::iter::once("serve").chain(argv.iter().map(String::as_str)))
            .map_err(|error| Error::failed(error.to_string()))?;
    if args.help {
        write!(std::io::stdout(), "{SERVE_HELP}")?;
        return Ok(0);
    }
    let host = resolve_listen_host(args.host, environment)?;
    let port = resolve_listen_port(args.port, environment)?;
    let token = args
        .token
        .or_else(|| environment.get("JEV_GATEWAY_TOKEN"))
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let workspace = resolve_workspace_option(args.workspace.as_deref(), environment, cwd)?;
    let mcp = McpState {
        environment: environment.clone(),
        default_provider: args.provider,
        default_model: args.model,
        workspace,
        allow_run: args.allow_run || environment.env_bool("JEV_ALLOW_RUN"),
        allow_outside: args.allow_outside,
        yes: args.yes,
    };
    let _ = mcp.default_provider_kind()?;

    let address = SocketAddr::new(host, port);
    let listener = TcpListener::bind(address).await?;
    let bound = listener.local_addr()?;
    writeln!(
        std::io::stderr(),
        "jev-code gateway listening on http://{bound}"
    )?;
    std::io::stderr().flush()?;

    let router = build_router(Arc::new(GatewayState { mcp, token }));
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(0)
}

struct ParsedHttpUrl {
    host: String,
    port: u16,
    host_header: String,
    path: String,
}

fn parse_http_url(url: &str) -> Result<ParsedHttpUrl> {
    let rest = url
        .trim()
        .strip_prefix("http://")
        .ok_or_else(|| Error::failed(format!("probe URL must start with http://: \"{url}\"")))?;
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return Err(Error::failed(format!(
            "probe URL is missing host: \"{url}\""
        )));
    }
    let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
        let close = after_open
            .find(']')
            .ok_or_else(|| Error::failed(format!("Invalid IPv6 host in URL: \"{url}\"")))?;
        let host = &after_open[..close];
        let tail = &after_open[close + 1..];
        let port = if tail.is_empty() {
            80
        } else if let Some(raw_port) = tail.strip_prefix(':') {
            raw_port
                .parse::<u16>()
                .map_err(|_| Error::failed(format!("Invalid port in URL: \"{url}\"")))?
        } else {
            return Err(Error::failed(format!(
                "Invalid authority in URL: \"{url}\""
            )));
        };
        (host.to_owned(), port)
    } else if let Some((host, raw_port)) = authority.rsplit_once(':') {
        let port = raw_port
            .parse::<u16>()
            .map_err(|_| Error::failed(format!("Invalid port in URL: \"{url}\"")))?;
        (host.to_owned(), port)
    } else {
        (authority.to_owned(), 80)
    };
    if host.is_empty() {
        return Err(Error::failed(format!(
            "probe URL is missing host: \"{url}\""
        )));
    }
    Ok(ParsedHttpUrl {
        host,
        port,
        host_header: authority.to_owned(),
        path: path.to_owned(),
    })
}

async fn probe_url(url: &str) -> Result<()> {
    let parsed = parse_http_url(url)?;
    let request = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nUser-Agent: jev-code/{}\r\n\r\n",
        parsed.path,
        parsed.host_header,
        env!("CARGO_PKG_VERSION"),
    );
    let head = tokio::time::timeout(PROBE_TIMEOUT, async move {
        let mut stream = TcpStream::connect((parsed.host.as_str(), parsed.port)).await?;
        stream.write_all(request.as_bytes()).await?;
        stream.flush().await?;
        let mut buffer = [0u8; 1024];
        let read = stream.read(&mut buffer).await?;
        Ok::<String, std::io::Error>(String::from_utf8_lossy(&buffer[..read]).into_owned())
    })
    .await
    .map_err(|_| Error::failed(format!("probe timed out after 5s: {url}")))??;
    let first_line = head
        .lines()
        .next()
        .unwrap_or_default()
        .trim_end_matches('\r');
    let ok = first_line == "HTTP/1.1 200"
        || first_line.starts_with("HTTP/1.1 200 ")
        || first_line == "HTTP/1.0 200"
        || first_line.starts_with("HTTP/1.0 200 ");
    if ok {
        Ok(())
    } else {
        Err(Error::failed(format!(
            "probe failed for {url}: {}",
            if first_line.is_empty() {
                "empty response"
            } else {
                first_line
            }
        )))
    }
}

pub async fn probe(argv: &[String], environment: &Environment) -> Result<u8> {
    let args =
        ProbeArgs::try_parse_from(std::iter::once("probe").chain(argv.iter().map(String::as_str)))
            .map_err(|error| Error::failed(error.to_string()))?;
    if args.help {
        write!(std::io::stdout(), "{PROBE_HELP}")?;
        return Ok(0);
    }
    let url = match args.url {
        Some(url) => url,
        None => {
            let port = resolve_listen_port(None, environment)?;
            format!("http://127.0.0.1:{port}/readyz")
        }
    };
    match probe_url(&url).await {
        Ok(()) => Ok(0),
        Err(error) => {
            writeln!(std::io::stderr(), "probe: {error}")?;
            Ok(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use indexmap::IndexMap;
    use serde_json::Value;
    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;
    use tokio::net::TcpStream;

    use super::GatewayState;
    use super::build_router;
    use super::constant_time_eq;
    use super::probe_url;
    use crate::Environment;
    use crate::mcp::McpState;

    async fn http_call(
        addr: std::net::SocketAddr,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<&str>,
    ) -> Result<(u16, Value), Box<dyn std::error::Error>> {
        let mut stream = TcpStream::connect(addr).await?;
        let payload = body.unwrap_or("");
        let mut request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: {}\r\n",
            payload.len()
        );
        if body.is_some() {
            request.push_str("Content-Type: application/json\r\n");
        }
        if let Some(token) = token {
            request.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        request.push_str("\r\n");
        request.push_str(payload);
        stream.write_all(request.as_bytes()).await?;
        stream.flush().await?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await?;
        let text = String::from_utf8_lossy(&raw);
        let (head, body_text) = text.split_once("\r\n\r\n").ok_or("malformed HTTP reply")?;
        let status = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .ok_or("missing HTTP status")?
            .parse::<u16>()?;
        let parsed = if body_text.trim().is_empty() {
            Value::Null
        } else {
            serde_json::from_str(body_text)?
        };
        Ok((status, parsed))
    }

    #[test]
    fn constant_time_eq_compares_bytes_and_lengths() {
        assert!(constant_time_eq(b"secret-token", b"secret-token"));
        assert!(!constant_time_eq(b"secret-token", b"secret-tokeN"));
        assert!(!constant_time_eq(b"short", b"longer"));
        assert!(!constant_time_eq(b"", b"non-empty"));
        assert!(constant_time_eq(b"", b""));
    }

    #[tokio::test]
    async fn router_enforces_bearer_auth_and_allow_run_guards()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let mut values = IndexMap::new();
        values.insert(
            "JEV_CODE_CONFIG_DIR".to_owned(),
            dir.path().to_string_lossy().into_owned(),
        );
        let state = Arc::new(GatewayState {
            mcp: McpState {
                environment: Environment { values, tty: false },
                default_provider: None,
                default_model: None,
                workspace: None,
                allow_run: false,
                allow_outside: false,
                yes: false,
            },
            token: Some("top-secret".to_owned()),
        });
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, build_router(state)).await;
        });

        let (health_status, health_body) = http_call(addr, "GET", "/healthz", None, None).await?;
        assert_eq!(health_status, 200);
        assert_eq!(health_body["ok"], true);

        let (ready_status, ready_body) = http_call(addr, "GET", "/readyz", None, None).await?;
        assert_eq!(ready_status, 200);
        assert_eq!(ready_body["ok"], true);
        assert_eq!(ready_body["defaultProvider"], "typesafe");

        probe_url(&format!("http://{addr}/readyz")).await?;

        let (unauth_ast, _) = http_call(addr, "GET", "/v1/ast", None, None).await?;
        assert_eq!(unauth_ast, 401);
        let (wrong_ast, _) = http_call(addr, "GET", "/v1/ast", Some("wrong"), None).await?;
        assert_eq!(wrong_ast, 401);
        let (ok_ast, ast_body) =
            http_call(addr, "GET", "/v1/ast", Some("top-secret"), None).await?;
        assert_eq!(ok_ast, 200);
        assert_eq!(
            ast_body["languages"]
                .as_array()
                .ok_or("languages array")?
                .len(),
            9
        );

        let (denied_run, _) = http_call(
            addr,
            "POST",
            "/v1/run",
            Some("top-secret"),
            Some(r#"{"prompt":"hi"}"#),
        )
        .await?;
        assert_eq!(denied_run, 403);

        let (denied_write, _) = http_call(
            addr,
            "POST",
            "/v1/synth",
            Some("top-secret"),
            Some(r#"{"prompt":"Print hello","language":"ts","path":"a.ts","write":true}"#),
        )
        .await?;
        assert_eq!(denied_write, 403);

        let (notif_status, _) = http_call(
            addr,
            "POST",
            "/mcp",
            Some("top-secret"),
            Some(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#),
        )
        .await?;
        assert_eq!(notif_status, 202);

        server.abort();
        Ok(())
    }
}
