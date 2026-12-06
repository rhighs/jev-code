use std::ffi::OsString;
use std::path::PathBuf;

use clap::{ArgAction, Parser};

pub const HELP: &str = include_str!("help.txt");
pub const VERSION: &str = concat!("jev-code ", env!("CARGO_PKG_VERSION"));

#[derive(Debug, Default, Parser)]
#[command(disable_help_flag = true, disable_version_flag = true)]
pub struct Args {
    #[arg(long, short = 'h')]
    pub help: bool,
    #[arg(long, short = 'v')]
    pub version: bool,
    #[arg(long, short = 'w')]
    pub workspace: Option<PathBuf>,
    #[arg(long, short = 'm')]
    pub model: Option<String>,
    #[arg(long, short = 'y')]
    pub yes: bool,
    #[arg(long, short = 'p')]
    pub print: bool,
    #[arg(long)]
    pub no_journal: bool,
    #[arg(long)]
    pub journal_dir: Option<PathBuf>,
    #[arg(long)]
    pub prompt_file: Option<PathBuf>,
    #[arg(long, value_parser = positive)]
    pub max_turns: Option<u64>,
    #[arg(long, value_parser = positive)]
    pub max_requests: Option<u64>,
    #[arg(long, value_parser = positive)]
    pub max_generation_steps: Option<u64>,
    #[arg(long, value_parser = positive)]
    pub grid_batch_size: Option<u64>,
    #[arg(long, value_parser = positive)]
    pub max_run_ms: Option<u64>,
    #[arg(long)]
    pub ast_registry: Vec<PathBuf>,
    #[arg(long)]
    pub no_bundled_asts: bool,
    #[arg(long)]
    pub experimental_grid: bool,
    #[arg(long, value_parser = positive)]
    pub concurrency: Option<u64>,
    #[arg(long, value_parser = positive)]
    pub search_width: Option<u64>,
    #[arg(long, value_parser = probability)]
    pub completion_threshold: Option<f64>,
    #[arg(long)]
    pub allow_outside: bool,
    #[arg(long)]
    pub json: bool,
    #[arg(long)]
    pub full: bool,
    #[arg(long)]
    pub compact: bool,
    #[arg(long)]
    pub pace: Option<String>,
    #[arg(long, action = ArgAction::SetTrue, overrides_with = "no_color")]
    pub color: bool,
    #[arg(long, action = ArgAction::SetTrue, overrides_with = "color")]
    pub no_color: bool,
    #[arg(long)]
    pub from_turn: Option<String>,
    #[arg(long)]
    pub to_turn: Option<String>,
    #[arg(long)]
    pub stop_before: Option<String>,
    #[arg(long)]
    pub live: bool,
    #[arg(long)]
    pub alt_screen: bool,
    #[arg(long)]
    pub no_alt_screen: bool,
    #[arg(long)]
    pub fixture: Vec<String>,
    #[arg(long)]
    pub case: Vec<String>,
    #[arg(long, value_parser = positive)]
    pub runs: Option<u64>,
    #[arg(long)]
    pub out: Option<PathBuf>,
    #[arg(long)]
    pub no_verify: bool,
    #[arg(long)]
    pub baseline: Option<PathBuf>,
    pub words: Vec<String>,
}

fn positive(text: &str) -> Result<u64, String> {
    let value = text.trim().parse::<f64>().ok();
    value
        .filter(|value| {
            value.is_finite() && value.fract() == 0.0 && *value >= 1.0 && *value <= 2_147_483_647.0
        })
        .map(|value| value as u64)
        .ok_or_else(|| "must be a positive integer <= 2147483647.".to_owned())
}

fn probability(text: &str) -> Result<f64, String> {
    let value = if text.trim().is_empty() {
        Some(0.0)
    } else {
        text.trim().parse::<f64>().ok()
    };
    value
        .filter(|value| value.is_finite() && (0.0..=1.0).contains(value))
        .ok_or_else(|| "must be between 0 and 1.".to_owned())
}

impl Args {
    pub fn parse_from(
        args: impl IntoIterator<Item = impl Into<OsString> + Clone>,
    ) -> Result<Self, String> {
        let args = Self::try_parse_from(args).map_err(|error| error.to_string())?;
        if !args.help && !args.version && args.words.first().is_some_and(|word| word == "provider")
        {
            return Err(
                "Unknown command: provider. Use jev-code login or jev-code logout.".to_owned(),
            );
        }
        Ok(args)
    }
}

#[cfg(test)]
mod tests {
    use super::Args;

    #[test]
    fn flags_aliases_and_repeated_values() -> Result<(), String> {
        let args = Args::parse_from([
            "jev-code",
            "-w",
            "/tmp/work",
            "-m",
            "test",
            "-yp",
            "--ast-registry",
            "a",
            "--ast-registry",
            "b",
            "--max-requests",
            "2e2",
            "write",
            "hello",
        ])?;
        assert_eq!(
            args.workspace.as_deref(),
            Some(std::path::Path::new("/tmp/work"))
        );
        assert_eq!(args.model.as_deref(), Some("test"));
        assert!(args.yes && args.print);
        assert_eq!(args.ast_registry.len(), 2);
        assert_eq!(args.max_requests, Some(200));
        assert_eq!(args.words.join(" "), "write hello");
        Ok(())
    }

    #[test]
    fn rejects_invalid_limits_and_removed_flags() {
        for value in ["0", "-1", "1.5", "2147483648", "NaN"] {
            assert!(Args::parse_from(["jev-code", "--max-turns", value]).is_err());
        }
        for value in ["-0.1", "1.1", "NaN"] {
            assert!(Args::parse_from(["jev-code", "--completion-threshold", value]).is_err());
        }
        assert!(Args::parse_from(["jev-code", "--max-proposals", "1"]).is_err());
    }
}
