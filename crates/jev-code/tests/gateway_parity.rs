use std::io::BufRead;
use std::io::BufReader;
use std::io::Write;
use std::path::Path;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::response::Json;
use axum::routing::post;
use serde_json::Map;
use serde_json::Value;
use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::net::TcpStream;

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Default)]
struct MockServerState {
    models: Mutex<Vec<String>>,
    compat_hits: Mutex<u64>,
}

async fn mock_openai_compat(
    State(state): State<Arc<MockServerState>>,
    Json(body): Json<Value>,
) -> Json<Value> {
    if let Ok(mut hits) = state.compat_hits.lock() {
        *hits += 1;
    }
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("compat-mock")
        .to_owned();
    let content = json!({ "verdict": 0.77 }).to_string();
    Json(json!({
        "model": model,
        "choices": [
            {
                "message": {
                    "content": content,
                }
            }
        ],
        "usage": {
            "prompt_tokens": 9,
            "completion_tokens": 3,
        }
    }))
}

async fn mock_systemone(
    State(state): State<Arc<MockServerState>>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("jev-mock")
        .to_owned();
    if let Ok(mut guard) = state.models.lock() {
        guard.push(model.clone());
    }
    let decision_state = body.get("state").cloned().unwrap_or(Value::Null);
    let questions = body
        .get("questions")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut answers = Map::new();
    for (name, question) in questions {
        let kind = question
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("choice");
        let answer = match kind {
            "noul" => {
                let input = decision_state
                    .get("input")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let prob = if input.contains("false") { 0.15 } else { 0.85 };
                json!({
                    "type": "noul",
                    "noul": prob,
                })
            }
            "score" => {
                let levels = question
                    .get("criteria")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut legend = Map::new();
                for (index, label) in levels.iter().enumerate() {
                    legend.insert(index.to_string(), label.clone());
                }
                json!({
                    "type": "score",
                    "score": 2.5,
                    "confidence": 0.5,
                    "probabilities": {
                        "0": 0.0,
                        "1": 0.0,
                        "2": 0.5,
                        "3": 0.5,
                    },
                    "legend": legend,
                })
            }
            _ => {
                let criteria = question
                    .get("criteria")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let choice = pick_choice(&decision_state, &criteria);
                let mut probabilities = Map::new();
                let others = criteria.len().saturating_sub(1);
                let chosen_prob = if others == 0 { 1.0 } else { 0.92 };
                let other_prob = if others == 0 {
                    0.0
                } else {
                    (1.0 - chosen_prob) / (others as f64)
                };
                for key in criteria.keys() {
                    let prob = if *key == choice {
                        chosen_prob
                    } else {
                        other_prob
                    };
                    probabilities.insert(key.clone(), json!(prob));
                }
                json!({
                    "type": "choice",
                    "choice": choice,
                    "confidence": chosen_prob,
                    "probabilities": probabilities,
                })
            }
        };
        answers.insert(name, answer);
    }
    Json(json!({
        "model": model,
        "answers": answers,
        "usage": {
            "input_tokens": 12,
            "output_tokens": 4,
        }
    }))
}

fn pick_choice(state: &Value, criteria: &Map<String, Value>) -> String {
    if state.get("completionCheck").is_some() && criteria.contains_key("complete") {
        return "complete".to_owned();
    }
    if let Some(slot) = state
        .get("generation")
        .and_then(|gen_state| gen_state.get("slot"))
        .and_then(Value::as_str)
    {
        match slot {
            "module_body" => {
                if criteria.contains_key("finish") {
                    return "finish".to_owned();
                }
                if criteria.contains_key("print") {
                    return "print".to_owned();
                }
            }
            "printed" if criteria.contains_key("string") => {
                return "string".to_owned();
            }
            "string" => {
                let quoted = json!("hello").to_string();
                if let Some((key, _)) = criteria.iter().find(|(key, value)| {
                    key.as_str() == "hello"
                        || value.as_str() == Some("hello")
                        || value.as_str() == Some(quoted.as_str())
                }) {
                    return key.clone();
                }
            }
            _ => {}
        }
    }
    if criteria.contains_key("finish") && criteria.contains_key("read_file") {
        return "finish".to_owned();
    }
    if criteria.contains_key("bug") {
        return "bug".to_owned();
    }
    criteria.keys().next().cloned().unwrap_or_default()
}

async fn start_mock_provider()
-> Result<(String, Arc<MockServerState>, tokio::task::JoinHandle<()>), Box<dyn std::error::Error>> {
    let state = Arc::new(MockServerState::default());
    let router = Router::new()
        .route("/v1/systemone", post(mock_systemone))
        .route("/v1/chat/completions", post(mock_openai_compat))
        .with_state(Arc::clone(&state));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    Ok((format!("http://{addr}"), state, handle))
}

fn isolated_bin(root: &Path, mock_url: Option<&str>) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_jev-code"));
    command
        .current_dir(root)
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env_remove("JEV_PROVIDER")
        .env_remove("JEV_MODEL")
        .env_remove("JEV_GATEWAY_TOKEN")
        .env_remove("JEV_ALLOW_RUN")
        .env_remove("JEV_WORKSPACE")
        .env_remove("JEV_LISTEN_ADDRESS")
        .env_remove("JEV_LISTEN_PORT")
        .env_remove("OPENAI_API_KEY")
        .env_remove("GEMINI_API_KEY")
        .env_remove("GOOGLE_API_KEY")
        .env_remove("CLOUDFLARE_API_TOKEN")
        .env_remove("CLOUDFLARE_ACCOUNT_ID")
        .env_remove("OPENAI_COMPAT_API_KEY")
        .env_remove("OPENAI_COMPAT_BASE_URL")
        .env_remove("TYPESAFE_API_KEY")
        .env_remove("TYPESAFE_BASE_URL")
        .env_remove("TYPESAFE_DEFAULT_MODEL");
    if let Some(url) = mock_url {
        command
            .env("TYPESAFE_API_KEY", "test-typesafe-key")
            .env("TYPESAFE_BASE_URL", url)
            .env("TYPESAFE_DEFAULT_MODEL", "jev-parity-model")
            .env("OPENAI_COMPAT_BASE_URL", url);
    }
    command
}

fn spawn_gateway(
    root: &Path,
    mock_url: Option<&str>,
    extra_args: &[&str],
) -> Result<(String, ChildGuard), Box<dyn std::error::Error>> {
    let mut command = isolated_bin(root, mock_url);
    command
        .args(["serve", "--host", "127.0.0.1", "--port", "0"])
        .args(extra_args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let stderr = child.stderr.take().ok_or("missing gateway stderr")?;
    let mut reader = BufReader::new(stderr);
    let mut line = String::new();
    let bytes = reader.read_line(&mut line)?;
    if bytes == 0 {
        let _ = child.kill();
        return Err("gateway exited before printing listen address".into());
    }
    let addr = line
        .trim()
        .strip_prefix("jev-code gateway listening on http://")
        .ok_or_else(|| format!("unexpected gateway banner: {line:?}"))?
        .to_owned();
    Ok((addr, ChildGuard(child)))
}

fn decode_chunked(raw: &str) -> Result<String, Box<dyn std::error::Error>> {
    let mut rest = raw;
    let mut out = String::new();
    loop {
        let (size_line, after_size) = rest.split_once("\r\n").ok_or("malformed chunked body")?;
        let size = usize::from_str_radix(size_line.trim(), 16)?;
        if size == 0 {
            break;
        }
        if after_size.len() < size + 2 {
            return Err("truncated chunked body".into());
        }
        out.push_str(&after_size[..size]);
        rest = &after_size[size + 2..];
    }
    Ok(out)
}

async fn http_request(
    addr: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&Value>,
) -> Result<(u16, String, Value), Box<dyn std::error::Error>> {
    let payload = match body {
        Some(value) => serde_json::to_string(value)?,
        None => String::new(),
    };
    let mut stream =
        tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(addr)).await??;
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: {}\r\n",
        payload.len()
    );
    if body.is_some() {
        req.push_str("Content-Type: application/json\r\n");
    }
    if let Some(token) = token {
        req.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(&payload);
    stream.write_all(req.as_bytes()).await?;
    stream.flush().await?;
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut raw)).await??;
    let text = String::from_utf8(raw)?;
    let (head, raw_body) = text
        .split_once("\r\n\r\n")
        .ok_or("missing HTTP header terminator")?;
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .ok_or("missing HTTP status code")?
        .parse::<u16>()?;
    let is_chunked = head.lines().any(|line| {
        line.to_ascii_lowercase().starts_with("transfer-encoding:")
            && line.to_ascii_lowercase().contains("chunked")
    });
    let body_text = if is_chunked {
        decode_chunked(raw_body)?
    } else {
        raw_body.to_owned()
    };
    let parsed = if body_text.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&body_text)?
    };
    Ok((status, body_text, parsed))
}

struct McpStdioClient {
    child: ChildGuard,
    stdin: std::process::ChildStdin,
    stdout: BufReader<std::process::ChildStdout>,
}

impl McpStdioClient {
    fn spawn(
        root: &Path,
        mock_url: &str,
        extra_args: &[&str],
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let mut command = isolated_bin(root, Some(mock_url));
        command
            .arg("mcp")
            .args(extra_args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn()?;
        let stdin = child.stdin.take().ok_or("missing mcp stdin")?;
        let stdout = BufReader::new(child.stdout.take().ok_or("missing mcp stdout")?);
        Ok(Self {
            child: ChildGuard(child),
            stdin,
            stdout,
        })
    }

    fn notify(&mut self, payload: &Value) -> Result<(), Box<dyn std::error::Error>> {
        let line = serde_json::to_string(payload)?;
        writeln!(self.stdin, "{line}")?;
        self.stdin.flush()?;
        Ok(())
    }

    fn call(&mut self, payload: &Value) -> Result<Value, Box<dyn std::error::Error>> {
        self.notify(payload)?;
        let mut line = String::new();
        let read = self.stdout.read_line(&mut line)?;
        if read == 0 {
            let _ = self.child.0.try_wait();
            return Err("mcp stdio closed unexpectedly".into());
        }
        Ok(serde_json::from_str(line.trim())?)
    }
}

fn extract_decision_signature(event: &Value) -> Result<Value, Box<dyn std::error::Error>> {
    let data = event.get("data").ok_or("missing decision event data")?;
    Ok(json!({
        "choice": data.get("choice"),
        "confidence": data.get("confidence"),
        "probability": data.get("probability"),
        "model": data.get("model"),
        "options": data.get("options"),
        "field": data.get("field"),
    }))
}

fn extract_synth_signature(response: &Value) -> Value {
    json!({
        "ok": response.get("ok"),
        "language": response.get("language"),
        "validator": response.get("validator"),
        "path": response.get("path"),
        "written": response.get("written"),
        "code": response.get("code"),
        "requests": response.get("requests"),
        "decisions": response.get("decisions"),
    })
}

fn run_cli_with_stdin(
    root: &Path,
    mock_url: &str,
    args: &[&str],
    stdin_data: &str,
) -> Result<(i32, String, String), Box<dyn std::error::Error>> {
    let mut child = isolated_bin(root, Some(mock_url))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing child stdin")?
        .write_all(stdin_data.as_bytes())?;
    let output = child.wait_with_output()?;
    Ok((
        output.status.code().unwrap_or(-1),
        String::from_utf8(output.stdout)?,
        String::from_utf8(output.stderr)?,
    ))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_health_probe_auth_and_allow_run_guards() -> Result<(), Box<dyn std::error::Error>>
{
    let root = tempfile::tempdir()?;
    let (addr, _gateway) = spawn_gateway(root.path(), None, &["--token", "parity-secret"])?;

    let (health_status, _, health_body) =
        http_request(&addr, "GET", "/healthz", None, None).await?;
    assert_eq!(health_status, 200);
    assert_eq!(health_body["ok"], true);
    assert_eq!(health_body["version"], env!("CARGO_PKG_VERSION"));

    let (ready_status, _, ready_body) = http_request(&addr, "GET", "/readyz", None, None).await?;
    assert_eq!(ready_status, 200);
    assert_eq!(ready_body["ok"], true);
    assert_eq!(ready_body["defaultProvider"], "typesafe");
    assert_eq!(
        ready_body["providers"]
            .as_array()
            .ok_or("readyz providers")?
            .len(),
        5
    );
    assert_eq!(
        ready_body["languages"]
            .as_array()
            .ok_or("readyz languages")?
            .len(),
        9
    );

    let probe_ok = isolated_bin(root.path(), None)
        .args(["probe", "--url", &format!("http://{addr}/readyz")])
        .output()?;
    assert!(
        probe_ok.status.success(),
        "{}",
        String::from_utf8_lossy(&probe_ok.stderr)
    );

    let probe_unauth = isolated_bin(root.path(), None)
        .args(["probe", "--url", &format!("http://{addr}/v1/ast")])
        .output()?;
    assert_eq!(probe_unauth.status.code(), Some(1));
    assert!(String::from_utf8(probe_unauth.stderr)?.contains("401"));

    let probe_closed = isolated_bin(root.path(), None)
        .args(["probe", "--url", "http://127.0.0.1:1/readyz"])
        .output()?;
    assert_eq!(probe_closed.status.code(), Some(1));

    for (method, path, body) in [
        ("GET", "/v1/ast", None),
        ("GET", "/v1/providers", None),
        (
            "POST",
            "/v1/decide",
            Some(json!({ "input": "x", "true": "y" })),
        ),
        (
            "POST",
            "/v1/synth",
            Some(json!({ "prompt": "Print hello", "language": "ts" })),
        ),
        ("POST", "/v1/run", Some(json!({ "prompt": "hi" }))),
        (
            "POST",
            "/mcp",
            Some(json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" })),
        ),
    ] {
        let (missing, _, _) = http_request(&addr, method, path, None, body.as_ref()).await?;
        assert_eq!(
            missing, 401,
            "expected 401 without token for {method} {path}"
        );
        let (wrong, _, _) =
            http_request(&addr, method, path, Some("wrong-secret"), body.as_ref()).await?;
        assert_eq!(
            wrong, 401,
            "expected 401 with wrong token for {method} {path}"
        );
    }

    let (ok_ast, _, _) = http_request(&addr, "GET", "/v1/ast", Some("parity-secret"), None).await?;
    assert_eq!(ok_ast, 200);

    let (denied_run, _, run_body) = http_request(
        &addr,
        "POST",
        "/v1/run",
        Some("parity-secret"),
        Some(&json!({ "prompt": "do work" })),
    )
    .await?;
    assert_eq!(denied_run, 403);
    assert_eq!(run_body["ok"], false);

    let (denied_write, _, write_body) = http_request(
        &addr,
        "POST",
        "/v1/synth",
        Some("parity-secret"),
        Some(&json!({
            "prompt": "Print \"hello\"",
            "language": "ts",
            "path": "hello.ts",
            "write": true,
        })),
    )
    .await?;
    assert_eq!(denied_write, 403);
    assert_eq!(write_body["ok"], false);

    let (notif_status, notif_raw, _) = http_request(
        &addr,
        "POST",
        "/mcp",
        Some("parity-secret"),
        Some(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
        })),
    )
    .await?;
    assert_eq!(notif_status, 202);
    assert!(notif_raw.is_empty());

    let (mcp_denied_run, _, mcp_run_body) = http_request(
        &addr,
        "POST",
        "/mcp",
        Some("parity-secret"),
        Some(&json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "jev_run",
                "arguments": { "prompt": "hi" }
            }
        })),
    )
    .await?;
    assert_eq!(mcp_denied_run, 200);
    assert_eq!(mcp_run_body["result"]["isError"], true);

    let (mcp_denied_write, _, mcp_write_body) = http_request(
        &addr,
        "POST",
        "/mcp",
        Some("parity-secret"),
        Some(&json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "jev_synth",
                "arguments": {
                    "prompt": "Print \"hello\"",
                    "language": "ts",
                    "path": "hello.ts",
                    "write": true
                }
            }
        })),
    )
    .await?;
    assert_eq!(mcp_denied_write, 200);
    assert_eq!(mcp_write_body["result"]["isError"], true);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn surface_parity_across_cli_http_mcp_http_and_mcp_stdio()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let (mock_url, mock_state, mock_handle) = start_mock_provider().await?;
    let (addr, _gateway) = spawn_gateway(root.path(), Some(&mock_url), &["--token", "parity-tok"])?;
    let mut stdio_mcp = McpStdioClient::spawn(root.path(), &mock_url, &[])?;

    let init = stdio_mcp.call(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": "2025-03-26" }
    }))?;
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(init["result"]["serverInfo"]["name"], "jev-code");
    stdio_mcp.notify(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    }))?;
    let ping = stdio_mcp.call(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "ping"
    }))?;
    assert_eq!(ping["result"], json!({}));

    let (http_init_status, _, http_init) = http_request(
        &addr,
        "POST",
        "/mcp",
        Some("parity-tok"),
        Some(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2025-03-26" }
        })),
    )
    .await?;
    assert_eq!(http_init_status, 200);
    assert_eq!(http_init["result"], init["result"]);

    let cli_ast_out = isolated_bin(root.path(), Some(&mock_url))
        .args(["ast", "list", "--json"])
        .output()?;
    assert!(cli_ast_out.status.success());
    let cli_ast: Value = serde_json::from_slice(&cli_ast_out.stdout)?;
    let (http_ast_status, _, http_ast) =
        http_request(&addr, "GET", "/v1/ast", Some("parity-tok"), None).await?;
    assert_eq!(http_ast_status, 200);
    let (_, _, mcp_http_ast) = http_request(
        &addr,
        "POST",
        "/mcp",
        Some("parity-tok"),
        Some(&json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": { "name": "jev_ast_list", "arguments": {} }
        })),
    )
    .await?;
    let mcp_stdio_ast = stdio_mcp.call(&json!({
        "jsonrpc": "2.0",
        "id": 11,
        "method": "tools/call",
        "params": { "name": "jev_ast_list", "arguments": {} }
    }))?;
    assert_eq!(cli_ast, http_ast);
    assert_eq!(cli_ast, mcp_http_ast["result"]["structuredContent"]);
    assert_eq!(cli_ast, mcp_stdio_ast["result"]["structuredContent"]);

    let cli_providers_plain = isolated_bin(root.path(), Some(&mock_url))
        .arg("providers")
        .output()?;
    assert!(cli_providers_plain.status.success());
    let providers_text = String::from_utf8(cli_providers_plain.stdout)?;
    for id in [
        "typesafe",
        "openai",
        "gemini",
        "cloudflare",
        "openai-compat",
    ] {
        assert!(
            providers_text.contains(id),
            "missing {id} in {providers_text}"
        );
    }
    let cli_providers_out = isolated_bin(root.path(), Some(&mock_url))
        .args(["providers", "--json"])
        .output()?;
    assert!(cli_providers_out.status.success());
    let cli_providers: Value = serde_json::from_slice(&cli_providers_out.stdout)?;
    let (http_prov_status, _, http_providers) =
        http_request(&addr, "GET", "/v1/providers", Some("parity-tok"), None).await?;
    assert_eq!(http_prov_status, 200);
    let (_, _, mcp_http_providers) = http_request(
        &addr,
        "POST",
        "/mcp",
        Some("parity-tok"),
        Some(&json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": { "name": "jev_providers_list", "arguments": {} }
        })),
    )
    .await?;
    let mcp_stdio_providers = stdio_mcp.call(&json!({
        "jsonrpc": "2.0",
        "id": 12,
        "method": "tools/call",
        "params": { "name": "jev_providers_list", "arguments": {} }
    }))?;
    assert_eq!(cli_providers, http_providers);
    assert_eq!(
        cli_providers,
        mcp_http_providers["result"]["structuredContent"]
    );
    assert_eq!(
        cli_providers,
        mcp_stdio_providers["result"]["structuredContent"]
    );
    assert_eq!(cli_providers["default"], "typesafe");
    assert_eq!(cli_providers["providers"][0]["configured"], true);

    let (cli_choice_code, cli_choice_stdout, cli_choice_stderr) = run_cli_with_stdin(
        root.path(),
        &mock_url,
        &[
            "decide",
            "Classify issue",
            "--choices",
            "feature,bug",
            "--json",
        ],
        "null pointer crash",
    )?;
    assert_eq!(cli_choice_code, 1, "{cli_choice_stderr}");
    let cli_choice_event: Value = serde_json::from_str(cli_choice_stdout.trim())?;
    let choice_payload = json!({
        "input": "null pointer crash",
        "question": "Classify issue",
        "choices": ["feature", "bug"],
    });
    let (http_choice_status, _, http_choice) = http_request(
        &addr,
        "POST",
        "/v1/decide",
        Some("parity-tok"),
        Some(&choice_payload),
    )
    .await?;
    assert_eq!(http_choice_status, 200);
    let (_, _, mcp_http_choice) = http_request(
        &addr,
        "POST",
        "/mcp",
        Some("parity-tok"),
        Some(&json!({
            "jsonrpc": "2.0",
            "id": 21,
            "method": "tools/call",
            "params": { "name": "jev_decide", "arguments": choice_payload }
        })),
    )
    .await?;
    let mcp_stdio_choice = stdio_mcp.call(&json!({
        "jsonrpc": "2.0",
        "id": 21,
        "method": "tools/call",
        "params": { "name": "jev_decide", "arguments": choice_payload }
    }))?;
    let expected_choice_sig = extract_decision_signature(&cli_choice_event)?;
    assert_eq!(http_choice["exitCode"], 1);
    assert_eq!(
        extract_decision_signature(&http_choice["results"][0])?,
        expected_choice_sig
    );
    assert_eq!(
        mcp_http_choice["result"]["structuredContent"]["exitCode"],
        1
    );
    assert_eq!(
        extract_decision_signature(&mcp_http_choice["result"]["structuredContent"]["results"][0])?,
        expected_choice_sig
    );
    assert_eq!(
        mcp_stdio_choice["result"]["structuredContent"]["exitCode"],
        1
    );
    assert_eq!(
        extract_decision_signature(&mcp_stdio_choice["result"]["structuredContent"]["results"][0])?,
        expected_choice_sig
    );

    let (cli_true_code, cli_true_stdout, cli_true_stderr) = run_cli_with_stdin(
        root.path(),
        &mock_url,
        &[
            "decide",
            "--true",
            "contains error",
            "--threshold",
            "0.5",
            "--json",
        ],
        "fatal error occurred",
    )?;
    assert_eq!(cli_true_code, 0, "{cli_true_stderr}");
    let cli_true_event: Value = serde_json::from_str(cli_true_stdout.trim())?;
    let true_payload = json!({
        "input": "fatal error occurred",
        "true": "contains error",
        "threshold": 0.5,
    });
    let (http_true_status, _, http_true) = http_request(
        &addr,
        "POST",
        "/v1/decide",
        Some("parity-tok"),
        Some(&true_payload),
    )
    .await?;
    assert_eq!(http_true_status, 200);
    let (_, _, mcp_http_true) = http_request(
        &addr,
        "POST",
        "/mcp",
        Some("parity-tok"),
        Some(&json!({
            "jsonrpc": "2.0",
            "id": 22,
            "method": "tools/call",
            "params": { "name": "jev_decide", "arguments": true_payload }
        })),
    )
    .await?;
    let mcp_stdio_true = stdio_mcp.call(&json!({
        "jsonrpc": "2.0",
        "id": 22,
        "method": "tools/call",
        "params": { "name": "jev_decide", "arguments": true_payload }
    }))?;
    let expected_true_sig = extract_decision_signature(&cli_true_event)?;
    assert_eq!(http_true["exitCode"], 0);
    assert_eq!(
        extract_decision_signature(&http_true["results"][0])?,
        expected_true_sig
    );
    assert_eq!(
        extract_decision_signature(&mcp_http_true["result"]["structuredContent"]["results"][0])?,
        expected_true_sig
    );
    assert_eq!(
        extract_decision_signature(&mcp_stdio_true["result"]["structuredContent"]["results"][0])?,
        expected_true_sig
    );

    let (cli_score_code, cli_score_stdout, cli_score_stderr) = run_cli_with_stdin(
        root.path(),
        &mock_url,
        &["decide", "--score", "clarity", "--json"],
        "fn add(a: i32, b: i32) -> i32 { a + b }",
    )?;
    assert_eq!(cli_score_code, 0, "{cli_score_stderr}");
    let cli_score_event: Value = serde_json::from_str(cli_score_stdout.trim())?;
    let score_payload = json!({
        "input": "fn add(a: i32, b: i32) -> i32 { a + b }",
        "score": "clarity",
    });
    let (http_score_status, _, http_score) = http_request(
        &addr,
        "POST",
        "/v1/decide",
        Some("parity-tok"),
        Some(&score_payload),
    )
    .await?;
    assert_eq!(http_score_status, 200);
    let (_, _, mcp_http_score) = http_request(
        &addr,
        "POST",
        "/mcp",
        Some("parity-tok"),
        Some(&json!({
            "jsonrpc": "2.0",
            "id": 23,
            "method": "tools/call",
            "params": { "name": "jev_decide", "arguments": score_payload }
        })),
    )
    .await?;
    let mcp_stdio_score = stdio_mcp.call(&json!({
        "jsonrpc": "2.0",
        "id": 23,
        "method": "tools/call",
        "params": { "name": "jev_decide", "arguments": score_payload }
    }))?;
    let expected_score_sig = extract_decision_signature(&cli_score_event)?;
    assert_eq!(
        extract_decision_signature(&http_score["results"][0])?,
        expected_score_sig
    );
    assert_eq!(
        extract_decision_signature(&mcp_http_score["result"]["structuredContent"]["results"][0])?,
        expected_score_sig
    );
    assert_eq!(
        extract_decision_signature(&mcp_stdio_score["result"]["structuredContent"]["results"][0])?,
        expected_score_sig
    );

    let synth_dir = tempfile::tempdir()?;
    let cli_synth_plain = isolated_bin(synth_dir.path(), Some(&mock_url))
        .args([
            "synth",
            "--lang",
            "ts",
            "--context",
            "export function greet(): void",
            "Print \"hello\"",
        ])
        .output()?;
    assert!(
        cli_synth_plain.status.success(),
        "{}",
        String::from_utf8_lossy(&cli_synth_plain.stderr)
    );
    assert_eq!(
        String::from_utf8(cli_synth_plain.stdout)?,
        "console.log(\"hello\");\n"
    );
    assert_eq!(std::fs::read_dir(synth_dir.path())?.count(), 0);

    let cli_synth_json_out = isolated_bin(synth_dir.path(), Some(&mock_url))
        .args([
            "synth",
            "--lang",
            "ts",
            "--context",
            "export function greet(): void",
            "--json",
            "Print \"hello\"",
        ])
        .output()?;
    assert!(cli_synth_json_out.status.success());
    let cli_synth_json: Value = serde_json::from_slice(&cli_synth_json_out.stdout)?;
    let synth_payload = json!({
        "prompt": "Print \"hello\"",
        "language": "ts",
        "context": "export function greet(): void",
    });
    let (http_synth_status, _, http_synth) = http_request(
        &addr,
        "POST",
        "/v1/synth",
        Some("parity-tok"),
        Some(&synth_payload),
    )
    .await?;
    assert_eq!(http_synth_status, 200);
    let (_, _, mcp_http_synth) = http_request(
        &addr,
        "POST",
        "/mcp",
        Some("parity-tok"),
        Some(&json!({
            "jsonrpc": "2.0",
            "id": 31,
            "method": "tools/call",
            "params": { "name": "jev_synth", "arguments": synth_payload }
        })),
    )
    .await?;
    let mcp_stdio_synth = stdio_mcp.call(&json!({
        "jsonrpc": "2.0",
        "id": 31,
        "method": "tools/call",
        "params": { "name": "jev_synth", "arguments": synth_payload }
    }))?;
    let expected_synth = extract_synth_signature(&cli_synth_json);
    assert_eq!(expected_synth["ok"], true);
    assert_eq!(expected_synth["language"], "typescript");
    assert_eq!(expected_synth["validator"], "oxc_parser");
    assert_eq!(expected_synth["written"], false);
    assert_eq!(expected_synth["code"], "console.log(\"hello\");\n");
    assert_eq!(extract_synth_signature(&http_synth), expected_synth);
    assert_eq!(
        extract_synth_signature(&mcp_http_synth["result"]["structuredContent"]),
        expected_synth
    );
    assert_eq!(
        extract_synth_signature(&mcp_stdio_synth["result"]["structuredContent"]),
        expected_synth
    );

    let (write_code, write_stdout, write_stderr) = run_cli_with_stdin(
        synth_dir.path(),
        &mock_url,
        &[
            "synth",
            "--lang",
            "ts",
            "--file",
            "out/hello.ts",
            "--write",
            "--workspace",
            &synth_dir.path().to_string_lossy(),
            "-",
        ],
        "Print \"hello\"",
    )?;
    assert_eq!(write_code, 0, "{write_stderr}");
    assert_eq!(write_stdout, "console.log(\"hello\");\n");
    assert_eq!(
        std::fs::read_to_string(synth_dir.path().join("out/hello.ts"))?,
        "console.log(\"hello\");\n"
    );

    let (override_status, _, override_body) = http_request(
        &addr,
        "POST",
        "/v1/decide",
        Some("parity-tok"),
        Some(&json!({
            "input": "hello",
            "true": "greeting",
            "model": "jev-override-http",
        })),
    )
    .await?;
    assert_eq!(override_status, 200);
    assert_eq!(
        override_body["results"][0]["data"]["model"],
        "jev-override-http"
    );

    let (cli_override_code, cli_override_stdout, _) = run_cli_with_stdin(
        root.path(),
        &mock_url,
        &[
            "decide",
            "--model",
            "jev-override-cli",
            "--true",
            "greeting",
            "--json",
        ],
        "hello",
    )?;
    assert_eq!(cli_override_code, 0);
    let cli_override_event: Value = serde_json::from_str(cli_override_stdout.trim())?;
    assert_eq!(cli_override_event["data"]["model"], "jev-override-cli");

    let seen_models = mock_state
        .models
        .lock()
        .map_err(|error| error.to_string())?
        .clone();
    assert!(seen_models.iter().any(|model| model == "jev-override-http"));
    assert!(seen_models.iter().any(|model| model == "jev-override-cli"));

    let (compat_http_status, _, compat_http_body) = http_request(
        &addr,
        "POST",
        "/v1/decide",
        Some("parity-tok"),
        Some(&json!({
            "input": "hello",
            "true": "greeting",
            "provider": "openai-compat",
            "model": "compat-test-model",
        })),
    )
    .await?;
    assert_eq!(compat_http_status, 200);
    assert_eq!(
        compat_http_body["results"][0]["data"]["model"],
        "compat-test-model"
    );
    assert_eq!(compat_http_body["results"][0]["data"]["probability"], 0.77);

    let (compat_cli_code, compat_cli_stdout, compat_cli_stderr) = run_cli_with_stdin(
        root.path(),
        &mock_url,
        &[
            "decide",
            "--provider",
            "openai-compat",
            "--model",
            "compat-cli-model",
            "--true",
            "greeting",
            "--json",
        ],
        "hello",
    )?;
    assert_eq!(compat_cli_code, 0, "{compat_cli_stderr}");
    let compat_cli_event: Value = serde_json::from_str(compat_cli_stdout.trim())?;
    assert_eq!(compat_cli_event["data"]["model"], "compat-cli-model");
    assert_eq!(compat_cli_event["data"]["probability"], 0.77);

    let compat_hits = *mock_state
        .compat_hits
        .lock()
        .map_err(|error| error.to_string())?;
    assert_eq!(compat_hits, 2);

    mock_handle.abort();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn allow_run_enables_synth_write_and_run_in_configured_workspace()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let workspace = root.path().join("ws");
    std::fs::create_dir_all(&workspace)?;
    let (mock_url, _, mock_handle) = start_mock_provider().await?;
    let ws_arg = workspace.to_string_lossy().into_owned();
    let (addr, _gateway) = spawn_gateway(
        root.path(),
        Some(&mock_url),
        &["--allow-run", "--workspace", &ws_arg],
    )?;

    let (synth_status, _, synth_body) = http_request(
        &addr,
        "POST",
        "/v1/synth",
        None,
        Some(&json!({
            "prompt": "Print \"hello\"",
            "language": "ts",
            "path": "generated/hello.ts",
            "write": true,
        })),
    )
    .await?;
    assert_eq!(synth_status, 200);
    assert_eq!(synth_body["written"], true);
    assert_eq!(
        std::fs::read_to_string(workspace.join("generated/hello.ts"))?,
        "console.log(\"hello\");\n"
    );

    let (run_status, _, run_body) = http_request(
        &addr,
        "POST",
        "/v1/run",
        None,
        Some(&json!({
            "prompt": "finish the task",
            "maxTurns": 4,
            "maxRequests": 16,
        })),
    )
    .await?;
    assert_eq!(run_status, 200);
    assert_eq!(run_body["ok"], true);
    assert_eq!(run_body["status"], "completed");

    let (mcp_run_status, _, mcp_run_body) = http_request(
        &addr,
        "POST",
        "/mcp",
        None,
        Some(&json!({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "tools/call",
            "params": {
                "name": "jev_run",
                "arguments": {
                    "prompt": "finish the task",
                    "maxTurns": 4,
                    "maxRequests": 16,
                }
            }
        })),
    )
    .await?;
    assert_eq!(mcp_run_status, 200);
    assert_eq!(mcp_run_body["result"]["isError"], false);
    assert_eq!(mcp_run_body["result"]["structuredContent"]["ok"], true);
    assert_eq!(
        mcp_run_body["result"]["structuredContent"]["status"],
        "completed"
    );

    mock_handle.abort();
    Ok(())
}
