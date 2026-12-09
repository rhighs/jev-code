use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;
use jev_core::DecisionProvider;
use jev_core::Error;
use jev_core::Result;
use jev_core::Signal;
use jev_core::decide::DecideRequest;
use jev_core::decide::DecideResponse;
use jev_core::decide::decide_structured;
use jev_core::harness::Harness;
use jev_core::harness::HarnessOptions;
use jev_core::harness::JournalDirectory;
use jev_core::providers::ProviderKind;
use jev_core::synth::SynthRequest;
use jev_core::synth::synthesize;
use jev_core::tools;
use jev_core::types::RunResult;
use jev_core::types::RunStatus;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;

use crate::Environment;
use crate::args::parse_provider;

pub const PROTOCOL_VERSION: &str = "2025-03-26";

const HELP: &str = "\
jev-code mcp [options]

Serve Model Context Protocol (JSON-RPC 2.0) over newline-delimited stdio.

Options:
  --provider <name>   Default decision provider (typesafe, openai, gemini, cloudflare, openai-compat)
  --model <id>        Default model identifier
  --workspace <dir>   Workspace directory for file writes and jev_run (env: JEV_WORKSPACE)
  --allow-run         Enable jev_run and write=true in jev_synth (env: JEV_ALLOW_RUN=1)
  --allow-outside     Allow file mutations outside workspace when --allow-run is set
  --yes               Auto-approve shell commands during jev_run
  --help, -h          Show help
";

#[derive(Debug, Parser)]
#[command(disable_help_flag = true, disable_version_flag = true)]
struct Args {
    #[arg(long, short = 'h')]
    help: bool,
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

#[derive(Clone)]
pub struct McpState {
    pub environment: Environment,
    pub default_provider: Option<ProviderKind>,
    pub default_model: Option<String>,
    pub workspace: Option<PathBuf>,
    pub allow_run: bool,
    pub allow_outside: bool,
    pub yes: bool,
}

impl McpState {
    pub fn default_provider_kind(&self) -> Result<ProviderKind> {
        match self.default_provider {
            Some(kind) => Ok(kind),
            None => self.environment.default_provider_kind(),
        }
    }

    pub async fn resolve_provider(
        &self,
        provider: Option<&str>,
        model: Option<&str>,
    ) -> Result<(Arc<dyn DecisionProvider>, ProviderKind, String)> {
        let explicit_provider = match provider.map(str::trim).filter(|value| !value.is_empty()) {
            Some(raw) => Some(parse_provider(raw).map_err(Error::failed)?),
            None => None,
        };
        let effective_provider = explicit_provider.or(self.default_provider);
        let effective_model = model
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                if explicit_provider.is_none() || explicit_provider == self.default_provider {
                    self.default_model.clone()
                } else {
                    None
                }
            });
        self.environment
            .provider_for(effective_provider, effective_model, false)
            .await
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecideToolArgs {
    #[serde(flatten)]
    pub request: DecideRequest,
    pub provider: Option<String>,
    pub model: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SynthToolArgs {
    pub prompt: String,
    pub language: Option<String>,
    pub path: Option<String>,
    pub context: Option<String>,
    #[serde(default)]
    pub write: bool,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub max_requests: Option<u64>,
    pub max_steps: Option<usize>,
    pub timeout_ms: Option<u64>,
    pub concurrency: Option<usize>,
    pub search_width: Option<usize>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunRequest {
    pub prompt: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub max_turns: Option<u64>,
    pub max_requests: Option<u64>,
    pub timeout_ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunResponse {
    pub ok: bool,
    #[serde(flatten)]
    pub result: RunResult,
}

pub async fn run_decide_structured(
    request: DecideRequest,
    provider: Arc<dyn DecisionProvider>,
) -> Result<DecideResponse> {
    let handle = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || handle.block_on(decide_structured(request, provider)))
        .await
        .map_err(|error| Error::failed(format!("Decide task failed: {error}")))
}

pub async fn execute_run(state: &McpState, request: RunRequest) -> Result<RunResponse> {
    if !state.allow_run {
        return Err(Error::failed(
            "Agent runs are disabled; start with --allow-run or JEV_ALLOW_RUN=1.",
        ));
    }
    let workspace = state.workspace.clone().ok_or_else(|| {
        Error::failed("Workspace is not configured; pass --workspace or set JEV_WORKSPACE.")
    })?;
    let (provider, _, _) = state
        .resolve_provider(request.provider.as_deref(), request.model.as_deref())
        .await?;
    let mut options = HarnessOptions::new(workspace, provider);
    options.allow_outside_workspace = state.allow_outside;
    options.journal_directory = JournalDirectory::Disabled;
    if let Some(max_turns) = request.max_turns {
        options.max_turns = max_turns;
    }
    if let Some(max_requests) = request.max_requests {
        options.max_requests = max_requests;
    }
    if let Some(timeout_ms) = request.timeout_ms {
        options.max_run_ms = timeout_ms;
    }
    let yes = state.yes;
    options.authorize = Some(Arc::new(move |tool, _args, _signal| {
        Box::pin(async move { Ok(yes || tools::auto_approved(&tool, Some(false))) })
    }));
    let harness = Harness::new(options)?;
    let result = harness.run(&request.prompt, Some(&Signal::never())).await?;
    Ok(RunResponse {
        ok: result.status == RunStatus::Completed,
        result,
    })
}

fn ok_response(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn error_response(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        }
    })
}

pub fn parse_error_response(message: impl Into<String>) -> Value {
    error_response(Value::Null, -32_700, message)
}

fn tool_result(structured: Value, is_error: bool) -> Value {
    let text = serde_json::to_string(&structured).unwrap_or_else(|_| "{}".to_owned());
    json!({
        "content": [
            {
                "type": "text",
                "text": text,
            }
        ],
        "structuredContent": structured,
        "isError": is_error,
    })
}

fn tool_error(message: impl Into<String>) -> Value {
    tool_result(
        json!({
            "ok": false,
            "error": message.into(),
        }),
        true,
    )
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "jev_ast_list",
            "description": "List built-in syntax-tree synthesis languages, file extensions, and validators.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            },
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            }
        },
        {
            "name": "jev_providers_list",
            "description": "List supported decision providers, default models, credential environment variables, and configuration status.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            },
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            }
        },
        {
            "name": "jev_decide",
            "description": "Run a typed Jev decision (choices, boolean truth probability, four-level rubric score, or multi-question spec) over input text.",
            "inputSchema": {
                "type": "object",
                "required": ["input"],
                "properties": {
                    "input": { "type": "string" },
                    "question": { "type": "string" },
                    "choices": {
                        "type": "array",
                        "items": { "type": "string" }
                    },
                    "true": { "type": "string" },
                    "threshold": { "type": "number" },
                    "score": { "type": "string" },
                    "spec": {
                        "type": "array",
                        "items": { "type": "object" }
                    },
                    "lines": { "type": "boolean" },
                    "truncate": { "type": "boolean" },
                    "provider": { "type": "string" },
                    "model": { "type": "string" }
                }
            },
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": true
            }
        },
        {
            "name": "jev_synth",
            "description": "Synthesize compiler- or parser-verified AST code from a prompt and optional context.",
            "inputSchema": {
                "type": "object",
                "required": ["prompt"],
                "properties": {
                    "prompt": { "type": "string" },
                    "language": { "type": "string" },
                    "path": { "type": "string" },
                    "context": { "type": "string" },
                    "write": { "type": "boolean" },
                    "provider": { "type": "string" },
                    "model": { "type": "string" },
                    "maxRequests": { "type": "integer", "minimum": 1 },
                    "maxSteps": { "type": "integer", "minimum": 1 },
                    "timeoutMs": { "type": "integer", "minimum": 1 },
                    "concurrency": { "type": "integer", "minimum": 1, "maximum": 16 },
                    "searchWidth": { "type": "integer", "minimum": 1, "maximum": 8 }
                }
            },
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": true
            }
        },
        {
            "name": "jev_run",
            "description": "Run the Jev coding agent harness against the configured workspace (requires --allow-run).",
            "inputSchema": {
                "type": "object",
                "required": ["prompt"],
                "properties": {
                    "prompt": { "type": "string" },
                    "provider": { "type": "string" },
                    "model": { "type": "string" },
                    "maxTurns": { "type": "integer", "minimum": 1 },
                    "maxRequests": { "type": "integer", "minimum": 1 },
                    "timeoutMs": { "type": "integer", "minimum": 1 }
                }
            },
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": true,
                "idempotentHint": false,
                "openWorldHint": true
            }
        }
    ])
}

async fn call_tool(state: &McpState, id: Value, params: Option<&Value>) -> Value {
    let Some(params) = params.and_then(Value::as_object) else {
        return error_response(id, -32_602, "tools/call requires a params object.");
    };
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return error_response(id, -32_602, "tools/call requires a string `name`.");
    };
    let raw_arguments = match params.get("arguments") {
        None | Some(Value::Null) => Value::Object(serde_json::Map::new()),
        Some(value) if value.is_object() => value.clone(),
        Some(_) => {
            return error_response(id, -32_602, "tools/call `arguments` must be an object.");
        }
    };

    match name {
        "jev_ast_list" => {
            let payload = match serde_json::to_value(crate::ast_list_response()) {
                Ok(value) => value,
                Err(error) => return ok_response(id, tool_error(error.to_string())),
            };
            ok_response(id, tool_result(payload, false))
        }
        "jev_providers_list" => {
            let result = match state.environment.providers_response(state.default_provider) {
                Ok(response) => match serde_json::to_value(response) {
                    Ok(value) => tool_result(value, false),
                    Err(error) => tool_error(error.to_string()),
                },
                Err(error) => tool_error(error.to_string()),
            };
            ok_response(id, result)
        }
        "jev_decide" => {
            let args: DecideToolArgs = match serde_json::from_value(raw_arguments) {
                Ok(args) => args,
                Err(error) => {
                    return error_response(
                        id,
                        -32_602,
                        format!("Invalid arguments for jev_decide: {error}"),
                    );
                }
            };
            let provider = match state
                .resolve_provider(args.provider.as_deref(), args.model.as_deref())
                .await
            {
                Ok((provider, _, _)) => provider,
                Err(error) => return ok_response(id, tool_error(error.to_string())),
            };
            let response = match run_decide_structured(args.request, provider).await {
                Ok(response) => response,
                Err(error) => return ok_response(id, tool_error(error.to_string())),
            };
            let is_error = !response.ok;
            let payload = match serde_json::to_value(response) {
                Ok(value) => value,
                Err(error) => return ok_response(id, tool_error(error.to_string())),
            };
            ok_response(id, tool_result(payload, is_error))
        }
        "jev_synth" => {
            let args: SynthToolArgs = match serde_json::from_value(raw_arguments) {
                Ok(args) => args,
                Err(error) => {
                    return error_response(
                        id,
                        -32_602,
                        format!("Invalid arguments for jev_synth: {error}"),
                    );
                }
            };
            if args.write && !state.allow_run {
                return ok_response(
                    id,
                    tool_error(
                        "File writes are disabled; start with --allow-run or JEV_ALLOW_RUN=1.",
                    ),
                );
            }
            let provider = match state
                .resolve_provider(args.provider.as_deref(), args.model.as_deref())
                .await
            {
                Ok((provider, _, _)) => provider,
                Err(error) => return ok_response(id, tool_error(error.to_string())),
            };
            let request = SynthRequest {
                prompt: args.prompt,
                language: args.language,
                path: args.path,
                context: args.context,
                workspace: state.workspace.clone(),
                write: args.write,
                allow_outside_workspace: state.allow_outside,
                max_requests: args.max_requests,
                max_steps: args.max_steps,
                timeout_ms: args.timeout_ms,
                concurrency: args.concurrency,
                search_width: args.search_width,
            };
            let result = match synthesize(request, provider, Signal::never()).await {
                Ok(response) => match serde_json::to_value(response) {
                    Ok(value) => tool_result(value, false),
                    Err(error) => tool_error(error.to_string()),
                },
                Err(error) => tool_error(error.to_string()),
            };
            ok_response(id, result)
        }
        "jev_run" => {
            let args: RunRequest = match serde_json::from_value(raw_arguments) {
                Ok(args) => args,
                Err(error) => {
                    return error_response(
                        id,
                        -32_602,
                        format!("Invalid arguments for jev_run: {error}"),
                    );
                }
            };
            let result = match execute_run(state, args).await {
                Ok(response) => {
                    let is_error = !response.ok;
                    match serde_json::to_value(response) {
                        Ok(value) => tool_result(value, is_error),
                        Err(error) => tool_error(error.to_string()),
                    }
                }
                Err(error) => tool_error(error.to_string()),
            };
            ok_response(id, result)
        }
        other => error_response(id, -32_602, format!("Unknown tool: {other}")),
    }
}

pub async fn handle_mcp_request(state: &McpState, value: Value) -> Option<Value> {
    let Some(object) = value.as_object() else {
        return Some(error_response(
            Value::Null,
            -32_600,
            "JSON-RPC request must be an object.",
        ));
    };
    let id = object.get("id").cloned();
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Some(error_response(
            id.unwrap_or(Value::Null),
            -32_600,
            "Invalid jsonrpc version; expected \"2.0\".",
        ));
    }
    let Some(method) = object.get("method").and_then(Value::as_str) else {
        return Some(error_response(
            id.unwrap_or(Value::Null),
            -32_600,
            "JSON-RPC request is missing a string `method`.",
        ));
    };
    if method == "notifications/initialized"
        || (id.is_none() && method.starts_with("notifications/"))
    {
        return None;
    }
    let response_id = match id {
        Some(id) => id,
        None => return None,
    };
    match method {
        "initialize" => Some(ok_response(
            response_id,
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": "jev-code",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
        )),
        "ping" => Some(ok_response(response_id, json!({}))),
        "tools/list" => Some(ok_response(
            response_id,
            json!({
                "tools": tool_definitions(),
            }),
        )),
        "tools/call" => Some(call_tool(state, response_id, object.get("params")).await),
        other => Some(error_response(
            response_id,
            -32_601,
            format!("Method not found: {other}"),
        )),
    }
}

pub fn resolve_workspace_option(
    cli_workspace: Option<&Path>,
    environment: &Environment,
    cwd: &Path,
) -> Result<Option<PathBuf>> {
    let configured = cli_workspace.map(Path::to_path_buf).or_else(|| {
        environment
            .get("JEV_WORKSPACE")
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    });
    match configured {
        Some(path) => Ok(Some(std::fs::canonicalize(cwd.join(path))?)),
        None => Ok(None),
    }
}

pub async fn run_stdio(argv: &[String], cwd: &Path, environment: &Environment) -> Result<u8> {
    let args = Args::try_parse_from(std::iter::once("mcp").chain(argv.iter().map(String::as_str)))
        .map_err(|error| Error::failed(error.to_string()))?;
    if args.help {
        write!(std::io::stdout(), "{HELP}")?;
        return Ok(0);
    }
    let workspace = resolve_workspace_option(args.workspace.as_deref(), environment, cwd)?;
    let state = McpState {
        environment: environment.clone(),
        default_provider: args.provider,
        default_model: args.model,
        workspace,
        allow_run: args.allow_run || environment.env_bool("JEV_ALLOW_RUN"),
        allow_outside: args.allow_outside,
        yes: args.yes,
    };
    let _ = state.default_provider_kind()?;

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut stdout = tokio::io::stdout();
    loop {
        let line = tokio::select! {
            next = lines.next_line() => next?,
            stopped = tokio::signal::ctrl_c() => {
                stopped?;
                return Ok(0);
            }
        };
        let Some(line) = line else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(value) => handle_mcp_request(&state, value).await,
            Err(error) => Some(parse_error_response(format!("Parse error: {error}"))),
        };
        if let Some(reply) = reply {
            let encoded = serde_json::to_string(&reply)?;
            stdout.write_all(encoded.as_bytes()).await?;
            stdout.write_all(b"\n").await?;
            stdout.flush().await?;
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use indexmap::IndexMap;
    use serde_json::json;

    use super::McpState;
    use super::PROTOCOL_VERSION;
    use super::handle_mcp_request;
    use crate::Environment;

    fn test_state(allow_run: bool) -> McpState {
        McpState {
            environment: Environment {
                values: IndexMap::new(),
                tty: false,
            },
            default_provider: None,
            default_model: None,
            workspace: None,
            allow_run,
            allow_outside: false,
            yes: false,
        }
    }

    #[tokio::test]
    async fn handles_lifecycle_tools_list_and_errors() -> Result<(), Box<dyn std::error::Error>> {
        let state = test_state(false);
        let init = handle_mcp_request(
            &state,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {}
            }),
        )
        .await
        .ok_or("missing initialize reply")?;
        assert_eq!(init["result"]["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(init["result"]["serverInfo"]["name"], "jev-code");

        let notif = handle_mcp_request(
            &state,
            json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            }),
        )
        .await;
        assert!(notif.is_none());

        let ping = handle_mcp_request(
            &state,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "ping"
            }),
        )
        .await
        .ok_or("missing ping reply")?;
        assert_eq!(ping["result"], json!({}));

        let tools = handle_mcp_request(
            &state,
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/list"
            }),
        )
        .await
        .ok_or("missing tools/list reply")?;
        let names: Vec<&str> = tools["result"]["tools"]
            .as_array()
            .ok_or("tools array")?
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                "jev_ast_list",
                "jev_providers_list",
                "jev_decide",
                "jev_synth",
                "jev_run"
            ]
        );

        let missing = handle_mcp_request(
            &state,
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "unknown/method"
            }),
        )
        .await
        .ok_or("missing error reply")?;
        assert_eq!(missing["error"]["code"], -32_601);

        let denied_run = handle_mcp_request(
            &state,
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "jev_run",
                    "arguments": { "prompt": "do something" }
                }
            }),
        )
        .await
        .ok_or("missing jev_run reply")?;
        assert_eq!(denied_run["result"]["isError"], true);

        let denied_write = handle_mcp_request(
            &state,
            json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {
                    "name": "jev_synth",
                    "arguments": {
                        "prompt": "Print hello",
                        "language": "ts",
                        "path": "hello.ts",
                        "write": true
                    }
                }
            }),
        )
        .await
        .ok_or("missing jev_synth reply")?;
        assert_eq!(denied_write["result"]["isError"], true);
        Ok(())
    }
}
