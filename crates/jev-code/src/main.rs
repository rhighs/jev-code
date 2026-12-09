mod args;
mod eval;
mod replay;
mod session;

use indexmap::IndexMap;
use std::io::IsTerminal;
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

use jev_core::ast_adapters;
use jev_core::config;
use jev_core::env;
use jev_core::harness::HarnessOptions;
use jev_core::harness::JournalDirectory;
use jev_core::print::PrintOptions;
use jev_core::types::RunStatus;
use jev_sdk::AbortController;
use jev_sdk::ClientConfig;
use jev_sdk::DecisionProvider;
use jev_sdk::Error;
use jev_sdk::Result;
use jev_sdk::TypeSafeClient;
use jev_tui::terminal::ScreenMode;
use jev_tui::theme::Theme;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncReadExt;
use tokio::io::BufReader;

const KEY_PROMPT: &str =
    "Paste your typesafe.ai API key (saved to ~/.config/jev-code/config.json): ";

const DECIDE_HELP: &str = "\
jev-code decide \"<question>\" --choices a,b [--json] [--truncate]
jev-code decide --true \"<statement>\" [--threshold <0..1>] [--lines] [--json] [--truncate]
jev-code decide --score \"<criteria>\" [--lines] [--json] [--truncate]
jev-code decide --spec <file.json> [--json] [--truncate]

Decide on stdin using typed Jev decisions. Failures exit 125.
  --choices <a,b,...>  Choose one label; prints \"label confidence\" and exits with the label index
  --true <statement>   Print probability; exits 0 at or above --threshold (default: 0.5)
  --score <criteria>   Print expected score over a four-level rubric
  --spec <file.json>   Run a JSON array of questions; prints one JSON line each
  --threshold <0..1>   Cutoff for --true (default: 0.5)
  --lines              With --true or --score: decide per stdin line, ranked best first
  --truncate           Decide on the UTF-8 head when stdin exceeds the request limit
  --json               Print each answer as a decision event
  --help, -h           Show help
";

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
            "--choices" | "--true" | "--score" | "--spec" | "--threshold"
        ) {
            let _ = words.next();
        }
    }
    false
}

struct Environment {
    values: IndexMap<String, String>,
    tty: bool,
}

impl Environment {
    fn load(cwd: &Path) -> Result<Self> {
        let mut values: IndexMap<_, _> = std::env::vars().collect();
        for (key, value) in env::load_project_env(cwd)? {
            values.insert(key, value);
        }
        Ok(Self {
            values,
            tty: std::io::stdin().is_terminal() && std::io::stderr().is_terminal(),
        })
    }

    fn get(&self, key: &str) -> Option<String> {
        self.values.get(key).cloned()
    }

    async fn provider(&self, interactive: bool) -> Result<Arc<dyn DecisionProvider>> {
        let key = config::resolve_api_key(
            || async move {
                if interactive {
                    config::prompt_secret(KEY_PROMPT)
                } else {
                    Ok(None)
                }
            },
            &self.values,
        )
        .await?
        .ok_or_else(|| Error::failed(config::NO_KEY))?;
        let client = TypeSafeClient::new(ClientConfig {
            api_key: Some(key),
            base_url: Some(
                self.get("TYPESAFE_BASE_URL")
                    .filter(|url| !url.trim().is_empty())
                    .unwrap_or_else(|| jev_sdk::client::DEFAULT_BASE_URL.to_owned()),
            ),
            default_model: self.get("TYPESAFE_DEFAULT_MODEL"),
            timeout_ms: Some(30_000),
            ..ClientConfig::default()
        })
        .map_err(|error| Error::failed(error.to_string()))?;
        Ok(Arc::new(client))
    }
}

async fn stdin_text(limit: usize, reject_long: bool) -> Result<String> {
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

fn login(environment: &Environment) -> Result<u8> {
    let key = config::prompt_secret(KEY_PROMPT)?
        .ok_or_else(|| Error::failed("login needs a terminal and a non-empty key."))?;
    let mut saved = config::read_config(&environment.values)?;
    saved.api_key = Some(key);
    let path = config::write_config(&saved, &environment.values)?;
    writeln!(std::io::stdout(), "Saved API key to {}", path.display())?;
    Ok(0)
}

fn logout(environment: &Environment) -> Result<u8> {
    let mut saved = config::read_config(&environment.values)?;
    saved.api_key = None;
    let path = config::write_config(&saved, &environment.values)?;
    writeln!(
        std::io::stdout(),
        "Removed the API key from {}",
        path.display()
    )?;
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
            for adapter in ast_adapters::AstRegistry::default().list() {
                writeln!(
                    std::io::stdout(),
                    "{}\t{}\tbuilt-in",
                    adapter.id,
                    adapter.extensions.join(", "),
                )?;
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
            Arc::new(|_, _, signal: jev_sdk::Signal| {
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
        Some("login") => return login(&environment),
        Some("logout") => return logout(&environment),
        Some("provider") => return Err(Error::failed("Unknown command: provider.")),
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
            let provider = match environment.provider(false).await {
                Ok(provider) => provider,
                Err(error) => {
                    writeln!(std::io::stderr(), "decide: {error}")?;
                    return Ok(125);
                }
            };
            let input = stdin_text(jev_core::grid::MAX_GRID_REQUEST_BYTES * 4, false).await?;
            let result = jev_core::decide::run_decide(&argv[2..], &input, provider).await;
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
    let provider = environment.provider(environment.tty).await?;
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
            environment
                .get("TYPESAFE_DEFAULT_MODEL")
                .unwrap_or_else(|| "jev-latest".to_owned()),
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
