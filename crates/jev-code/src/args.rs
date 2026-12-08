use std::ffi::OsString;
use std::path::PathBuf;

use clap::Parser;

pub const HELP: &str = include_str!("help.txt");

pub const VERSION: &str = concat!("jev-code ", env!("CARGO_PKG_VERSION"));

#[derive(Debug, Default, Parser)]
#[command(disable_help_flag = true, disable_version_flag = true)]
pub struct Args {
    #[arg(long, short = 'h')]
    pub help: bool,
    #[arg(long, short = 'v')]
    pub version: bool,
    #[arg(long)]
    pub workspace: Option<PathBuf>,
    #[arg(long)]
    pub yes: bool,
    #[arg(long, short = 'p')]
    pub print: bool,
    #[arg(long)]
    pub interactive: bool,
    #[arg(long)]
    pub confirm_writes: bool,
    #[arg(long)]
    pub no_journal: bool,
    #[arg(long)]
    pub prompt_file: Option<PathBuf>,
    #[arg(long, value_parser = positive)]
    pub max_turns: Option<u64>,
    #[arg(long, value_parser = positive)]
    pub max_requests: Option<u64>,
    #[arg(long, value_parser = positive)]
    pub max_steps: Option<u64>,
    #[arg(long, value_parser = positive)]
    pub grid_batch_size: Option<u64>,
    #[arg(long, value_parser = positive)]
    pub timeout_ms: Option<u64>,
    #[arg(long)]
    pub asts: Vec<String>,
    #[arg(long)]
    pub trust_asts: bool,
    #[arg(long)]
    pub tools: Option<PathBuf>,
    #[arg(long)]
    pub experimental_grid: bool,
    #[arg(long, value_parser = positive)]
    pub concurrency: Option<u64>,
    #[arg(long, value_parser = positive)]
    pub search_width: Option<u64>,
    #[arg(long)]
    pub allow_outside: bool,
    #[arg(long)]
    pub json: bool,
    #[arg(long)]
    pub eval_out: Option<PathBuf>,
    #[arg(long)]
    pub resume: Option<String>,
    pub words: Vec<String>,
}

pub fn positive(text: &str) -> Result<u64, String> {
    if !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()) {
        return text
            .parse::<u64>()
            .ok()
            .filter(|value| (1..=2_147_483_647).contains(value))
            .ok_or_else(|| "must be a positive integer <= 2147483647.".to_owned());
    }

    Err("must be a positive integer.".to_owned())
}

impl Args {
    pub fn parse_from(
        args: impl IntoIterator<Item = impl Into<OsString> + Clone>,
    ) -> Result<Self, String> {
        let args = Self::try_parse_from(args).map_err(|error| error.to_string())?;
        if !args.help && !args.version && args.words.first().is_some_and(|word| word == "provider")
        {
            return Err("Unknown command: provider.".to_owned());
        }

        Ok(args)
    }

    pub fn validate_modes(&self, tty: bool) -> Result<(), String> {
        if self.resume.is_some() {
            for (invalid, message) in [
                (
                    !self.words.is_empty(),
                    "Use --resume <run-id|last> without a positional task.",
                ),
                (
                    self.prompt_file.is_some(),
                    "Use --resume <run-id|last> without --prompt-file.",
                ),
                (
                    self.interactive,
                    "--resume cannot be combined with --interactive.",
                ),
                (
                    self.no_journal,
                    "--resume requires journaling; remove --no-journal.",
                ),
            ] {
                if invalid {
                    return Err(message.to_owned());
                }
            }
        }

        for (invalid, message) in [
            (
                self.prompt_file.is_some() && !self.words.is_empty(),
                "Use a positional task or --prompt-file, not both.",
            ),
            (
                self.interactive && self.print,
                "Choose --interactive or --print, not both.",
            ),
            (
                self.interactive && self.prompt_file.as_deref() == Some(std::path::Path::new("-")),
                "Interactive mode needs a terminal; stdin is already used for the prompt.",
            ),
            (
                self.interactive && !tty,
                "--interactive requires a terminal.",
            ),
        ] {
            if invalid {
                return Err(message.to_owned());
            }
        }

        Ok(())
    }

    pub fn interactive(&self, tty: bool) -> bool {
        self.resume.is_none()
            && (self.interactive
                || (tty && !self.print && self.prompt_file.is_none() && !self.json))
    }
}

#[cfg(test)]
mod tests {
    use super::Args;

    #[test]
    fn flags_aliases_and_repeated_values() -> Result<(), String> {
        let args = Args::parse_from([
            "jev-code",
            "--workspace",
            "/tmp/work",
            "--yes",
            "-p",
            "--asts",
            "a",
            "--asts",
            "b",
            "--max-requests",
            "200",
            "--max-steps",
            "32",
            "--timeout-ms",
            "1000",
            "write",
            "hello",
        ])?;
        assert_eq!(
            args.workspace.as_deref(),
            Some(std::path::Path::new("/tmp/work"))
        );
        assert!(args.yes && args.print);
        assert_eq!(args.asts, ["a", "b"]);
        assert_eq!(args.max_requests, Some(200));
        assert_eq!(args.max_steps, Some(32));
        assert_eq!(args.timeout_ms, Some(1000));
        assert_eq!(args.words.join(" "), "write hello");
        Ok(())
    }

    #[test]
    fn rejects_invalid_limits_and_removed_flags() {
        for value in ["0", "-1", "1.5", "2147483648", "NaN", "2e2", " 1"] {
            assert!(Args::parse_from(["jev-code", "--max-turns", value]).is_err());
        }
        assert!(Args::parse_from(["jev-code", "--max-proposals", "1"]).is_err());
    }

    #[test]
    fn defaults_and_conflicting_modes() -> Result<(), String> {
        let args = Args::parse_from(["jev-code"])?;
        assert!(args.interactive(true));
        assert!(!args.interactive(false));
        assert_eq!(args.max_turns, None);
        for argv in [
            vec!["jev-code", "--interactive", "--print"],
            vec!["jev-code", "--interactive", "--prompt-file", "-"],
            vec!["jev-code", "--prompt-file", "task", "other task"],
            vec!["jev-code", "--resume", "last", "task"],
            vec!["jev-code", "--resume", "last", "--no-journal"],
            vec!["jev-code", "--resume", "last", "--interactive"],
        ] {
            assert!(Args::parse_from(argv)?.validate_modes(true).is_err());
        }
        assert!(
            Args::parse_from(["jev-code", "--interactive"])?
                .validate_modes(false)
                .is_err()
        );
        Ok(())
    }
}
