use std::io::IsTerminal;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use clap::Parser;
use jev_core::AbortController;
use jev_core::Error;
use jev_core::Result;
use jev_core::providers::ProviderKind;
use jev_core::synth::SynthRequest;
use jev_core::synth::synthesize;

use crate::Environment;
use crate::args::parse_provider;
use crate::args::positive;

const HELP: &str = "\
jev-code synth [options] [\"prompt\" | -]

Synthesize syntax-tree verified code non-interactively. Writes nothing unless --write is set.

Options:
  --lang <lang>          Target language (python, javascript, typescript, bash, c, rust, go, lua, ruby)
  --file <path>          Target file path (used for language inference and --write)
  --write                Atomically write synthesized code to --file inside workspace
  --workspace <dir>      Workspace directory for --write (default: current directory)
  --allow-outside        Allow --write to address paths outside workspace
  --context <text>       Inline context passed to synthesis
  --context-file <path>  Read UTF-8 context from a file
  --provider <name>      Decision provider (typesafe, openai, gemini, cloudflare, openai-compat)
  --model <id>           Model identifier override
  --json                 Print structured SynthResponse JSON to stdout
  --max-requests <n>     Jev request budget (default: 256)
  --max-steps <n>        Maximum AST productions per field (default: 256)
  --timeout-ms <n>       Total synthesis timeout in milliseconds (default: 120000)
  --concurrency <n>      In-flight decision concurrency (default: 4, max: 16)
  --search-width <n>     Competing candidates per Python unit (default: 1, max: 8)
  --help, -h             Show help
";

#[derive(Debug, Parser)]
#[command(disable_help_flag = true, disable_version_flag = true)]
struct Args {
    #[arg(long, short = 'h')]
    help: bool,
    #[arg(long = "lang", alias = "language")]
    lang: Option<String>,
    #[arg(long = "file", alias = "path")]
    file: Option<String>,
    #[arg(long)]
    write: bool,
    #[arg(long)]
    workspace: Option<PathBuf>,
    #[arg(long)]
    allow_outside: bool,
    #[arg(long)]
    context: Option<String>,
    #[arg(long)]
    context_file: Option<PathBuf>,
    #[arg(long, value_parser = parse_provider)]
    provider: Option<ProviderKind>,
    #[arg(long)]
    model: Option<String>,
    #[arg(long)]
    json: bool,
    #[arg(long, value_parser = positive)]
    max_requests: Option<u64>,
    #[arg(long, value_parser = positive)]
    max_steps: Option<u64>,
    #[arg(long, value_parser = positive)]
    timeout_ms: Option<u64>,
    #[arg(long, value_parser = positive)]
    concurrency: Option<u64>,
    #[arg(long, value_parser = positive)]
    search_width: Option<u64>,
    words: Vec<String>,
}

async fn resolve_prompt(words: &[String]) -> Result<String> {
    if words.len() == 1 && words[0] == "-" {
        return crate::stdin_text(32_000, true).await;
    }
    if !words.is_empty() {
        return Ok(words.join(" "));
    }
    if !std::io::stdin().is_terminal() {
        return crate::stdin_text(32_000, true).await;
    }
    Ok(String::new())
}

async fn resolve_context(
    inline: Option<String>,
    context_file: Option<&Path>,
) -> Result<Option<String>> {
    let from_file = match context_file {
        Some(path) => Some(tokio::fs::read_to_string(path).await?),
        None => None,
    };
    let merged = match (inline, from_file) {
        (Some(left), Some(right)) => {
            let left = left.trim();
            let right = right.trim();
            match (left.is_empty(), right.is_empty()) {
                (true, true) => None,
                (false, true) => Some(left.to_owned()),
                (true, false) => Some(right.to_owned()),
                (false, false) => Some(format!("{left}\n\n{right}")),
            }
        }
        (Some(text), None) | (None, Some(text)) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        (None, None) => None,
    };
    Ok(merged)
}

pub async fn run(argv: &[String], cwd: &Path, environment: &Environment) -> Result<u8> {
    let args =
        Args::try_parse_from(std::iter::once("synth").chain(argv.iter().map(String::as_str)))
            .map_err(|error| Error::failed(error.to_string()))?;
    if args.help {
        write!(std::io::stdout(), "{HELP}")?;
        return Ok(0);
    }

    let prompt = resolve_prompt(&args.words).await?;
    if prompt.trim().is_empty() {
        return Err(Error::failed(
            "Supply a synthesis prompt, or pass - to read stdin.",
        ));
    }
    let context = resolve_context(args.context, args.context_file.as_deref()).await?;
    let workspace = cwd.join(args.workspace.as_deref().unwrap_or(Path::new(".")));
    let workspace = std::fs::canonicalize(workspace)?;

    let (provider, _, _) = environment
        .provider_for(args.provider, args.model, false)
        .await?;

    let request = SynthRequest {
        prompt,
        language: args.lang,
        path: args.file,
        context,
        workspace: Some(workspace),
        write: args.write,
        allow_outside_workspace: args.allow_outside,
        max_requests: args.max_requests,
        max_steps: args.max_steps.map(|value| value as usize),
        timeout_ms: args.timeout_ms,
        concurrency: args.concurrency.map(|value| value as usize),
        search_width: args.search_width.map(|value| value as usize),
    };

    let controller = AbortController::new();
    let signal = controller.signal();
    let work = synthesize(request, provider, signal);
    tokio::pin!(work);
    let outcome = tokio::select! {
        result = &mut work => result,
        stopped = tokio::signal::ctrl_c() => {
            stopped?;
            controller.abort("Cancelled by user.");
            work.await
        }
    };

    match outcome {
        Ok(response) => {
            let mut stdout = std::io::stdout().lock();
            if args.json {
                writeln!(stdout, "{}", serde_json::to_string_pretty(&response)?)?;
            } else {
                write!(stdout, "{}", response.code)?;
            }
            stdout.flush()?;
            Ok(0)
        }
        Err(Error::Cancelled { .. }) => Ok(130),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::Args;
    use jev_core::providers::ProviderKind;

    #[test]
    fn parses_synth_flags_and_positional_prompt() -> Result<(), String> {
        let parsed = Args::try_parse_from([
            "synth",
            "--lang",
            "ts",
            "--file",
            "src/hello.ts",
            "--write",
            "--context",
            "export function greet()",
            "--provider",
            "openai",
            "--model",
            "gpt-6-luna",
            "--json",
            "--max-requests",
            "64",
            "--max-steps",
            "32",
            "--timeout-ms",
            "5000",
            "--concurrency",
            "2",
            "--search-width",
            "2",
            "Print",
            "hello",
        ])
        .map_err(|error| error.to_string())?;
        assert_eq!(parsed.lang.as_deref(), Some("ts"));
        assert_eq!(parsed.file.as_deref(), Some("src/hello.ts"));
        assert!(parsed.write);
        assert!(parsed.json);
        assert_eq!(parsed.provider, Some(ProviderKind::OpenAi));
        assert_eq!(parsed.model.as_deref(), Some("gpt-6-luna"));
        assert_eq!(parsed.max_requests, Some(64));
        assert_eq!(parsed.max_steps, Some(32));
        assert_eq!(parsed.timeout_ms, Some(5000));
        assert_eq!(parsed.concurrency, Some(2));
        assert_eq!(parsed.search_width, Some(2));
        assert_eq!(parsed.words.join(" "), "Print hello");
        Ok(())
    }
}
