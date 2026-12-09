use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;
use jev_core::Error;
use jev_core::Result;
use jev_core::eval;
use jev_core::eval::EvalRecord;
use jev_core::providers::ProviderKind;
use jev_core::timing;

use super::Environment;

const HELP: &str = "jev-code eval [task] [--eval-out <dir>] [--search-width <n>] [--provider <name>] [--model <id>]
jev-code eval list
jev-code eval compare <a.json> <b.json>

Runs tasks in isolated workspaces, verifies the result, and writes .jev/eval/<timestamp>.json.
search-width defaults to 1; pass 2 to measure token cost and recovery with competing plans.
Compare two runs to see pass, request and duration deltas.\n";

#[derive(Parser)]
#[command(disable_help_flag = true, disable_version_flag = true)]
struct Args {
    #[arg(long, short = 'h')]
    help: bool,
    #[arg(long = "eval-out")]
    out: Option<PathBuf>,
    #[arg(long, value_parser = super::args::positive)]
    search_width: Option<u64>,
    #[arg(long, value_parser = super::args::parse_provider)]
    provider: Option<ProviderKind>,
    #[arg(long)]
    model: Option<String>,
    words: Vec<String>,
}

pub async fn run(argv: &[String], environment: &Environment) -> Result<u8> {
    let args = Args::try_parse_from(std::iter::once("eval").chain(argv.iter().map(String::as_str)))
        .map_err(|error| Error::failed(error.to_string()))?;
    if args.help {
        write!(std::io::stdout(), "{HELP}")?;
        return Ok(0);
    }

    let words: Vec<_> = args.words.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["list"] => {
            for task in eval::load_tasks(&eval::default_tasks_dir(), None, None).await? {
                writeln!(
                    std::io::stdout(),
                    "{}\t{}\t{}",
                    task.name,
                    task.stage,
                    task.prompt
                )?;
            }
            return Ok(0);
        }
        ["compare", a, b] => {
            let a: Vec<EvalRecord> = serde_json::from_str(&tokio::fs::read_to_string(a).await?)?;
            let b: Vec<EvalRecord> = serde_json::from_str(&tokio::fs::read_to_string(b).await?)?;
            write!(
                std::io::stdout(),
                "{}",
                eval::format_comparison(&eval::compare_records(&a, &b))
            )?;
            return Ok(0);
        }
        ["compare", ..] => return Err(Error::failed("Use eval compare <a.json> <b.json>.")),
        [] | [_] => {}
        _ => {
            return Err(Error::failed(
                "Use eval [task] or eval compare <a.json> <b.json>.",
            ));
        }
    }

    let width = args.search_width.unwrap_or(1);
    if width > 8 {
        return Err(Error::failed("--search-width must be 1-8."));
    }
    let (provider, _, _) = environment
        .provider_for(args.provider, args.model, false)
        .await?;
    writeln!(
        std::io::stderr(),
        "eval runs unattended: agent Bash executes on this host without confirmation."
    )?;
    let mut options =
        eval::RunEvalOptions::new(provider, args.out.unwrap_or(std::env::current_dir()?));
    options.only = args.words.into_iter().next();
    options.search_width = width as usize;
    options.on_record = Some(Arc::new(|record| {
        let _ = writeln!(
            std::io::stdout(),
            "{}\t{}\t{}\t{} turns\t{} requests\t{}\t{}",
            record.task,
            if record.check.ok { "pass" } else { "fail" },
            record.status.as_str(),
            record.turns,
            record.requests,
            timing::format_duration(record.duration_ms),
            record.check.reason
        );
    }));
    let records = eval::run_eval(options).await?;
    Ok(u8::from(!records.iter().all(|record| record.check.ok)))
}
