mod args;
mod eval;
mod gateway;
mod mcp;
mod replay;
mod session;
mod synth;

use std::io::IsTerminal;
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

use clap::Parser;
use indexmap::IndexMap;
use jev_core::AbortController;
use jev_core::DecisionProvider;
use jev_core::Error;
use jev_core::Result;
use jev_core::config;
use jev_core::env;
use jev_core::harness::HarnessOptions;
use jev_core::harness::JournalDirectory;
use jev_core::print::PrintOptions;
use jev_core::providers::ProviderKind;
use jev_core::providers::ProviderSummary;
use jev_core::providers::build_provider;
use jev_core::providers::list_provider_summaries;
use jev_core::providers::resolve_provider_spec;
use jev_core::synth::LanguageInfo;
use jev_core::types::RunStatus;
use jev_tui::terminal::ScreenMode;
use jev_tui::theme::Theme;
use serde::Serialize;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncReadExt;
use tokio::io::BufReader;

const KEY_PROMPT: &str =
    "Paste your typesafe.ai API key (saved to ~/.config/jev-code/config.json): ";

const DECIDE_HELP: &str = "\
jev-code decide \"<question>\" --choices a,b [--provider <name>] [--model <id>] [--json] [--truncate]
jev-code decide --true \"<statement>\" [--threshold <0..1>] [--lines] [--provider <name>] [--model <id>] [--json] [--truncate]
jev-code decide --score \"<criteria>\" [--lines] [--provider <name>] [--model <id>] [--json] [--truncate]
jev-code decide --spec <file.json> [--provider <name>] [--model <id>] [--json] [--truncate]

Decide on stdin using typed Jev decisions. Failures exit 125.
  --choices <a,b,...>  Choose one label; prints \"label confidence\" and exits with the label index
  --true <statement>   Print probability; exits 0 at or above --threshold (default: 0.5)
  --score <criteria>   Print expected score over a four-level rubric
  --spec <file.json>   Run a JSON array of questions; prints one JSON line each
  --threshold <0..1>   Cutoff for --true (default: 0.5)
  --lines              With --true or --score: decide per stdin line, ranked best first
  --truncate           Decide on the UTF-8 head when stdin exceeds the request limit
  --provider <name>    Decision provider (typesafe, openai, gemini, cloudflare, openai-compat)
  --model <id>         Model identifier override
  --json               Print each answer as a decision event
  --help, -h           Show help
";

const LOGIN_HELP: &str = "\
jev-code login [--provider <name>]

Prompt for an API key and save it to ~/.config/jev-code/config.json.
";

const LOGOUT_HELP: &str = "\
jev-code logout [--provider <name>]

Remove a saved API key from ~/.config/jev-code/config.json.
";

const PROVIDERS_HELP: &str = "\
jev-code providers [--json]

List supported decision providers, default models, credential env vars, and configuration status.
";

#[derive(Debug, Parser)]
#[command(disable_help_flag = true, disable_version_flag = true)]
struct ProviderAuthArgs {
    #[arg(long, short = 'h')]
    help: bool,
    #[arg(long, value_parser = args::parse_provider)]
    provider: Option<ProviderKind>,
}

#[derive(Debug, Parser)]
#[command(disable_help_flag = true, disable_version_flag = true)]
struct ProvidersArgs {
    #[arg(long, short = 'h')]
    help: bool,
    #[arg(long)]
    json: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProvidersResponse {
    pub default: &'static str,
    pub providers: Vec<ProviderSummary>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AstListResponse {
    pub languages: Vec<LanguageInfo>,
}

pub(crate) fn ast_list_response() -> AstListResponse {
    AstListResponse {
        languages: jev_core::synth::list_languages(),
    }
}

fn wants_decide_help(argv: &[String]) -> bool {
    let mut words = argv.iter();
    while let Some(word) = words.next() {
        if word == "--" {
            break;
        }
        if word == "--help" || word == "-h" {
            return true;
        }
        if matches!(
            word.as_str(),
            "--choices"
                | "--true"
                | "--score"
                | "--spec"
                | "--threshold"
                | "--provider"
                | "--model"
        ) {
            let _ = words.next();
        }
    }
    false
}

fn extract_decide_provider_args(
    argv: &[String],
) -> Result<(Option<ProviderKind>, Option<String>, Vec<String>)> {
    let mut provider = None;
    let mut model = None;
    let mut rest = Vec::with_capacity(argv.len());
    let mut words = argv.iter();
    while let Some(word) = words.next() {
        if word == "--" {
            rest.push(word.clone());
            rest.extend(words.cloned());
            break;
        }
        if word == "--provider" {
            let value = words
                .next()
                .filter(|next| !next.starts_with("--"))
                .ok_or_else(|| Error::failed("--provider needs a value."))?;
            provider = Some(args::parse_provider(value).map_err(Error::failed)?);
            continue;
        }
        if let Some(value) = word.strip_prefix("--provider=") {
            provider = Some(args::parse_provider(value).map_err(Error::failed)?);
            continue;
        }
        if word == "--model" {
            let value = words
                .next()
                .filter(|next| !next.starts_with("--"))
                .ok_or_else(|| Error::failed("--model needs a value."))?;
            model = Some(value.clone());
            continue;
        }
        if let Some(value) = word.strip_prefix("--model=") {
            model = Some(value.to_owned());
            continue;
        }
        rest.push(word.clone());
    }
    Ok((provider, model, rest))
}

fn provider_key_prompt(kind: ProviderKind) -> String {
    if kind == ProviderKind::TypeSafe {
        KEY_PROMPT.to_owned()
    } else {
        format!(
            "Paste your {} API key (saved to ~/.config/jev-code/config.json): ",
            kind.as_str()
        )
    }
}

fn save_provider_key(saved: &mut config::Config, kind: ProviderKind, key: String) {
    if kind == ProviderKind::TypeSafe {
        saved.api_key = Some(key);
    } else {
        saved
            .providers
            .entry(kind.as_str().to_owned())
            .or_default()
            .api_key = Some(key);
    }
}

#[derive(Clone)]
pub(crate) struct Environment {
    pub(crate) values: IndexMap<String, String>,
    pub(crate) tty: bool,
}

impl Environment {
    pub(crate) fn load(cwd: &Path) -> Result<Self> {
        let mut values: IndexMap<_, _> = std::env::vars().collect();
        for (key, value) in env::load_project_env(cwd)? {
            values.insert(key, value);
        }
        Ok(Self {
            values,
            tty: std::io::stdin().is_terminal() && std::io::stderr().is_terminal(),
        })
    }

    pub(crate) fn get(&self, key: &str) -> Option<String> {
        self.values.get(key).cloned()
    }

    pub(crate) fn env_bool(&self, key: &str) -> bool {
        self.values.get(key).is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            )
        })
    }

    pub(crate) fn default_provider_kind(&self) -> Result<ProviderKind> {
        let saved = config::read_config(&self.values)?;
        resolve_provider_spec(None, None, &self.values, &saved)
            .map(|spec| spec.kind)
            .map_err(|error| Error::failed(error.to_string()))
    }

    pub(crate) fn providers_response(
        &self,
        override_default: Option<ProviderKind>,
    ) -> Result<ProvidersResponse> {
        let saved = config::read_config(&self.values)?;
        let default = match override_default {
            Some(kind) => kind,
            None => {
                resolve_provider_spec(None, None, &self.values, &saved)
                    .map_err(|error| Error::failed(error.to_string()))?
                    .kind
            }
        };
        Ok(ProvidersResponse {
            default: default.as_str(),
            providers: list_provider_summaries(&self.values, &saved),
        })
    }

    pub(crate) async fn provider_for(
        &self,
        kind: Option<ProviderKind>,
        model: Option<String>,
        interactive: bool,
    ) -> Result<(Arc<dyn DecisionProvider>, ProviderKind, String)> {
        let mut saved = config::read_config(&self.values)?;
        let mut spec = resolve_provider_spec(kind, model, &self.values, &saved)
            .map_err(|error| Error::failed(error.to_string()))?;
        spec.timeout_ms = Some(30_000);
        if spec.api_key.is_none() && spec.kind != ProviderKind::OpenAiCompat {
            if interactive && self.tty {
                let prompt = provider_key_prompt(spec.kind);
                if let Some(key) =
                    config::prompt_secret(&prompt)?.filter(|value| !value.trim().is_empty())
                {
                    save_provider_key(&mut saved, spec.kind, key.clone());
                    config::write_config(&saved, &self.values)?;
                    spec.api_key = Some(key);
                }
            }
            if spec.api_key.is_none() {
                if spec.kind == ProviderKind::TypeSafe {
                    return Err(Error::failed(config::NO_KEY));
                }
                return Err(Error::failed(format!(
                    "No API key for provider {}. Run `jev-code login --provider {}`, or set {}.",
                    spec.kind.as_str(),
                    spec.kind.as_str(),
                    spec.kind.api_key_env(),
                )));
            }
        }
        let resolved_kind = spec.kind;
        let resolved_model = spec
            .model
            .clone()
            .unwrap_or_else(|| resolved_kind.default_model().to_owned());
        let provider = build_provider(spec).map_err(|error| Error::failed(error.to_string()))?;
        Ok((provider, resolved_kind, resolved_model))
    }
}

pub(crate) async fn stdin_text(limit: usize, reject_long: bool) -> Result<String> {
    let mut bytes = Vec::new();
    tokio::io::stdin()
        .take(limit as u64 * 4 + 1)
        .read_to_end(&mut bytes)
        .await?;
    let text = String::from_utf8_lossy(&bytes);
    if reject_long && text.encode_utf16().count() > limit {
        return Err(Error::failed(format!(
            "Stdin prompt exceeds {limit} characters."
        )));
    }
    Ok(text.into_owned())
}

fn login(argv: &[String], environment: &Environment) -> Result<u8> {
    let parsed = ProviderAuthArgs::try_parse_from(
        std::iter::once("login").chain(argv.iter().map(String::as_str)),
    )
    .map_err(|error| Error::failed(error.to_string()))?;
    if parsed.help {
        write!(std::io::stdout(), "{LOGIN_HELP}")?;
        return Ok(0);
    }
    let kind = parsed.provider.unwrap_or(ProviderKind::TypeSafe);
    let key = config::prompt_secret(&provider_key_prompt(kind))?
        .ok_or_else(|| Error::failed("login needs a terminal and a non-empty key."))?;
    let mut saved = config::read_config(&environment.values)?;
    save_provider_key(&mut saved, kind, key);
    let path = config::write_config(&saved, &environment.values)?;
    if kind == ProviderKind::TypeSafe {
        writeln!(std::io::stdout(), "Saved API key to {}", path.display())?;
    } else {
        writeln!(
            std::io::stdout(),
            "Saved {} API key to {}",
            kind.as_str(),
            path.display()
        )?;
    }
    Ok(0)
}

fn logout(argv: &[String], environment: &Environment) -> Result<u8> {
    let parsed = ProviderAuthArgs::try_parse_from(
        std::iter::once("logout").chain(argv.iter().map(String::as_str)),
    )
    .map_err(|error| Error::failed(error.to_string()))?;
    if parsed.help {
        write!(std::io::stdout(), "{LOGOUT_HELP}")?;
        return Ok(0);
    }
    let kind = parsed.provider.unwrap_or(ProviderKind::TypeSafe);
    let mut saved = config::read_config(&environment.values)?;
    if kind == ProviderKind::TypeSafe {
        saved.api_key = None;
        saved.providers.shift_remove("typesafe");
    } else {
        saved.providers.shift_remove(kind.as_str());
    }
    let path = config::write_config(&saved, &environment.values)?;
    if kind == ProviderKind::TypeSafe {
        writeln!(
            std::io::stdout(),
            "Removed the API key from {}",
            path.display()
        )?;
    } else {
        writeln!(
            std::io::stdout(),
            "Removed the {} API key from {}",
            kind.as_str(),
            path.display()
        )?;
    }
    Ok(0)
}

fn providers(argv: &[String], environment: &Environment) -> Result<u8> {
    let parsed = ProvidersArgs::try_parse_from(
        std::iter::once("providers").chain(argv.iter().map(String::as_str)),
    )
    .map_err(|error| Error::failed(error.to_string()))?;
    if parsed.help {
        write!(std::io::stdout(), "{PROVIDERS_HELP}")?;
        return Ok(0);
    }
    let response = environment.providers_response(None)?;
    if parsed.json {
        writeln!(
            std::io::stdout(),
            "{}",
            serde_json::to_string_pretty(&response)?
        )?;
    } else {
        for provider in response.providers {
            writeln!(
                std::io::stdout(),
                "{}\t{}\t{}\t{}",
                provider.id,
                provider.default_model,
                provider.api_key_env,
                if provider.configured {
                    "configured"
                } else {
                    "unconfigured"
                },
            )?;
        }
    }
    Ok(0)
}

fn ast(args: &args::Args) -> Result<u8> {
    match args
        .words
        .iter()
        .skip(1)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["list"] => {
            if args.json {
                writeln!(
                    std::io::stdout(),
                    "{}",
                    serde_json::to_string_pretty(&ast_list_response())?
                )?;
            } else {
                for language in jev_core::synth::list_languages() {
                    writeln!(
                        std::io::stdout(),
                        "{}\t{}\tbuilt-in",
                        language.id,
                        language.extensions.join(", "),
                    )?;
                }
            }
        }
        _ => {
            return Err(Error::failed("Use ast list."));
        }
    }
    Ok(0)
}

async fn one_shot(
    options: HarnessOptions,
    args: &args::Args,
    prompt: String,
    tty: bool,
) -> Result<u8> {
    let controller = AbortController::new();
    let signal = controller.signal();
    let run = jev_core::print::print_run(PrintOptions {
        harness: options,
        prompt,
        stdout: Box::new(std::io::stdout()),
        stderr: Box::new(std::io::stderr()),
        stderr_is_tty: std::io::stderr().is_terminal(),
        yes: args.yes,
        confirm_writes: args.confirm_writes,
        json: args.json,
        signal: signal.clone(),
        confirm: tty.then(|| {
            Arc::new(|_, _, signal: jev_core::Signal| {
                Box::pin(async move {
                    let mut line = String::new();
                    let mut stdin = BufReader::new(tokio::io::stdin());
                    tokio::select! {
                        _ = signal.cancelled() => Ok(false),
                        result = stdin.read_line(&mut line) => {
                            result?;
                            Ok(matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes"))
                        }
                    }
                })
                    as std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool>> + Send>>
            }) as jev_core::harness::AuthorizeHook
        }),
    });
    tokio::pin!(run);
    let result = tokio::select! {
        result = &mut run => result?,
        stopped = tokio::signal::ctrl_c() => {
            stopped?;
            controller.abort("Cancelled by user.");
            run.await?
        }
    };
    Ok(match result.status {
        RunStatus::Completed => 0,
        RunStatus::Cancelled => 130,
        RunStatus::Error | RunStatus::Limited | RunStatus::Blocked => 1,
    })
}

async fn execute() -> Result<u8> {
    let cwd = std::env::current_dir()?;
    let environment = Environment::load(&cwd)?;
    let argv: Vec<_> = std::env::args().collect();
    match argv.get(1).map(String::as_str) {
        Some("login") => return login(&argv[2..], &environment),
        Some("logout") => return logout(&argv[2..], &environment),
        Some("provider") => return Err(Error::failed("Unknown command: provider.")),
        Some("providers") => return providers(&argv[2..], &environment),
        Some("synth") => return synth::run(&argv[2..], &cwd, &environment).await,
        Some("serve") => return gateway::serve(&argv[2..], &cwd, &environment).await,
        Some("probe") => return gateway::probe(&argv[2..], &environment).await,
        Some("mcp") => return mcp::run_stdio(&argv[2..], &cwd, &environment).await,
        Some("eval") => return eval::run(&argv[2..], &environment).await,
        Some("replay") => {
            return replay::run(
                &argv[2..],
                &cwd,
                environment.tty,
                Theme::detect(|key| environment.get(key)),
            )
            .await;
        }
        Some("decide") => {
            if wants_decide_help(&argv[2..]) {
                write!(std::io::stdout(), "{DECIDE_HELP}")?;
                return Ok(0);
            }
            let (provider_kind, model, decide_argv) = match extract_decide_provider_args(&argv[2..])
            {
                Ok(parsed) => parsed,
                Err(error) => {
                    writeln!(std::io::stderr(), "decide: {error}")?;
                    return Ok(125);
                }
            };
            let provider = match environment.provider_for(provider_kind, model, false).await {
                Ok((provider, _, _)) => provider,
                Err(error) => {
                    writeln!(std::io::stderr(), "decide: {error}")?;
                    return Ok(125);
                }
            };
            let input = stdin_text(jev_core::grid::MAX_GRID_REQUEST_BYTES * 4, false).await?;
            let result = jev_core::decide::run_decide(&decide_argv, &input, provider).await;
            write!(std::io::stdout(), "{}", result.stdout)?;
            write!(std::io::stderr(), "{}", result.stderr)?;
            return Ok(result.code as u8);
        }
        _ => {}
    }
    let args = args::Args::parse_from(argv).map_err(Error::failed)?;
    if args.help {
        write!(std::io::stdout(), "{}", args::HELP)?;
        return Ok(0);
    }
    if args.version {
        writeln!(std::io::stdout(), "{}", args::VERSION)?;
        return Ok(0);
    }
    let workspace = cwd.join(args.workspace.as_deref().unwrap_or(Path::new(".")));
    let workspace = std::fs::canonicalize(workspace)?;
    if args.words.first().is_some_and(|word| word == "ast") {
        return ast(&args);
    }
    args.validate_modes(environment.tty)
        .map_err(Error::failed)?;
    let interactive = args.interactive(environment.tty);
    let prompt = match args.prompt_file.as_deref() {
        Some(path) if path == Path::new("-") => stdin_text(32_000, true).await?,
        Some(path) => tokio::fs::read_to_string(path).await?,
        None => args.words.join(" "),
    };
    if prompt.is_empty() && !interactive && args.resume.is_none() {
        return Err(Error::failed(
            "Supply a coding task, or start without arguments in a terminal. Use --help for options.",
        ));
    }
    let (provider, _, model) = environment
        .provider_for(args.provider, args.model.clone(), environment.tty)
        .await?;
    let mut options = HarnessOptions::new(workspace, provider);
    options.experimental_grid = args.experimental_grid;
    options.allow_outside_workspace = args.allow_outside;
    options.max_turns = args.max_turns.unwrap_or(options.max_turns);
    options.max_requests = args.max_requests.unwrap_or(options.max_requests);
    options.max_generation_steps = args
        .max_steps
        .map_or(options.max_generation_steps, |value| value as usize);
    options.max_run_ms = args.timeout_ms.unwrap_or(options.max_run_ms);
    options.grid_batch_size = args
        .grid_batch_size
        .map_or(options.grid_batch_size, |value| value as usize);
    options.concurrency = args
        .concurrency
        .map_or(options.concurrency, |value| value as usize);
    options.search_width = args
        .search_width
        .map_or(options.search_width, |value| value as usize);
    if args.no_journal {
        options.journal_directory = JournalDirectory::Disabled;
    }
    if interactive && args.json {
        options.on_event = Some(Arc::new(|event| {
            Box::pin(async move {
                let mut stdout = std::io::stdout().lock();
                serde_json::to_writer(&mut stdout, &event)?;
                writeln!(stdout)?;
                stdout.flush()?;
                Ok(())
            })
        }));
    }
    if interactive {
        let mode = if args.inline {
            ScreenMode::Inline
        } else {
            ScreenMode::Fullscreen
        };
        session::run(
            options,
            model,
            prompt,
            args.yes,
            args.confirm_writes,
            Theme::detect(|key| environment.get(key)),
            mode,
        )
        .await
    } else {
        let prompt = if let Some(id) = &args.resume {
            let path = if id == "last" {
                jev_core::replay::find_latest_journal(&cwd).await?
            } else {
                jev_core::replay::find_journal(&cwd, id).await?
            }
            .ok_or_else(|| Error::failed(format!("Run journal not found: {id}")))?;
            let tools = jev_core::tools::built_in_tools();
            let plan = jev_core::replay::prepare_resume(jev_core::replay::ResumeOptions {
                journal_path: path,
                workspace: options.workspace.clone(),
                effect_of: Box::new(move |name| {
                    tools
                        .iter()
                        .find(|tool| tool.name == name)
                        .map(|tool| tool.effect)
                }),
            })
            .await?;
            for warning in &plan.warnings {
                writeln!(std::io::stderr(), "resume: {warning}")?;
            }
            options.resume = Some(plan.seed());
            plan.prompt
        } else {
            prompt
        };
        one_shot(options, &args, prompt, environment.tty).await
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    match execute().await {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("jev-code: {error}");
            ExitCode::FAILURE
        }
    }
}
