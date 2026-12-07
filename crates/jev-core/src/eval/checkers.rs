use std::path::Path;
use std::sync::{Arc, Mutex};

use jev_sdk::{Error, Result};
use serde_json::Value;

use crate::pattern::Pattern;

use super::{CheckResult, Checker, RunPythonOptions, RunPythonResult, run_python};

const CHECK_TIMEOUT_MS: u64 = 30_000;
static LOCAL_IMPORT: Pattern = Pattern::new(r"(?m)^\s*(?:from|import)\s+([A-Za-z_][\w]*)");

fn check(ok: bool, reason: impl Into<String>) -> CheckResult {
    CheckResult {
        ok,
        reason: reason.into(),
    }
}

fn exit_reason(result: &RunPythonResult) -> String {
    let code = result
        .code
        .map_or_else(|| "null".to_owned(), |code| code.to_string());
    format!(
        "main.py exited with code {code}: {}",
        result.stderr.trim().lines().last().unwrap_or("")
    )
}

pub(super) fn built_in(name: &str, raw: &Value) -> Result<Option<Checker>> {
    let checker: Checker = match name {
        "file-io-script" => {
            Arc::new(|workspace| Box::pin(async move { file_io(&workspace).await }))
        }
        "multi-file-package" => {
            Arc::new(|workspace| Box::pin(async move { multi_file(&workspace).await }))
        }
        "guessing-game" => {
            let lo = raw["range"]["min"].as_i64();
            let hi = raw["range"]["max"].as_i64();
            let (lo, hi) = lo
                .zip(hi)
                .filter(|(lo, hi)| {
                    lo <= hi
                        && lo.unsigned_abs() <= 9_007_199_254_740_991
                        && hi.unsigned_abs() <= 9_007_199_254_740_991
                })
                .ok_or_else(|| {
                    Error::failed("guessing-game task.json needs an integer range with min <= max.")
                })?;
            Arc::new(move |workspace| {
                Box::pin(async move { guessing_game(&workspace, lo, hi).await })
            })
        }
        _ => return Ok(None),
    };
    Ok(Some(checker))
}

async fn file_io(workspace: &Path) -> Result<CheckResult> {
    if !tokio::fs::try_exists(workspace.join("main.py")).await? {
        return Ok(check(false, "no main.py"));
    }
    match tokio::fs::remove_file(workspace.join("numbers.txt")).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let mut options = RunPythonOptions::new(CHECK_TIMEOUT_MS);
    options.stdin = Some(String::new());
    let result = run_python(workspace, &["main.py"], options).await?;
    if result.code != Some(0) {
        return Ok(check(false, exit_reason(&result)));
    }
    let Ok(content) = tokio::fs::read_to_string(workspace.join("numbers.txt")).await else {
        return Ok(check(false, "numbers.txt was not written"));
    };
    let lines: Vec<_> = content.trim().lines().map(str::trim).collect();
    if lines.join(",") != "1,2,3,4,5" {
        return Ok(check(
            false,
            format!(
                "numbers.txt holds {}, expected 1..5",
                serde_json::to_string(&lines)?
            ),
        ));
    }
    if !result.stdout.trim().lines().any(|line| line.trim() == "15") {
        return Ok(check(
            false,
            format!(
                "stdout {} does not print 15",
                serde_json::to_string(result.stdout.trim())?
            ),
        ));
    }
    Ok(check(true, "wrote numbers.txt and printed 15"))
}

async fn python_files(workspace: &Path) -> Result<usize> {
    let mut dirs = vec![workspace.to_path_buf()];
    let mut count = 0;
    while let Some(dir) = dirs.pop() {
        let mut entries = tokio::fs::read_dir(dir).await?;
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') || matches!(name.as_ref(), "__pycache__" | "node_modules") {
                continue;
            }
            if entry.file_type().await?.is_dir() {
                dirs.push(entry.path());
            } else if name.ends_with(".py") {
                count += 1;
            }
        }
    }
    Ok(count)
}

async fn multi_file(workspace: &Path) -> Result<CheckResult> {
    let count = python_files(workspace).await?;
    if count < 2 {
        return Ok(check(
            false,
            format!("expected two or more .py files, found {count}"),
        ));
    }
    let entry = workspace.join("main.py");
    if !tokio::fs::try_exists(&entry).await? {
        return Ok(check(false, "no main.py"));
    }
    let source = tokio::fs::read_to_string(entry).await?;
    let mut local = false;
    for name in LOCAL_IMPORT.first_group(&source) {
        if tokio::fs::try_exists(workspace.join(format!("{name}.py"))).await?
            || tokio::fs::try_exists(workspace.join(name).join("__init__.py")).await?
        {
            local = true;
            break;
        }
    }
    if !local {
        return Ok(check(
            false,
            "main.py does not import a local module or package",
        ));
    }
    let mut options = RunPythonOptions::new(CHECK_TIMEOUT_MS);
    options.stdin = Some(String::new());
    let result = run_python(workspace, &["main.py"], options).await?;
    if result.code != Some(0) {
        return Ok(check(false, exit_reason(&result)));
    }
    if !result.stdout.contains("Hello, World!") {
        return Ok(check(
            false,
            format!(
                "stdout {} lacks Hello, World!",
                serde_json::to_string(result.stdout.trim())?
            ),
        ));
    }
    Ok(check(
        true,
        format!("{count} python files; main.py imports a local module and printed the greeting"),
    ))
}

struct Game {
    lo: i64,
    hi: i64,
    guess: i64,
    guesses: u64,
    feedback: u64,
    max_guesses: u64,
    correct: bool,
    bad: Option<String>,
}

impl Game {
    fn reply(&mut self, line: &str) -> Option<String> {
        if self.correct || self.bad.is_some() {
            return None;
        }
        let text = line.to_lowercase();
        if text.contains("correct") || text.contains("got it") {
            self.correct = true;
            return None;
        }
        if text.contains("too high") || text.contains("lower") {
            self.hi = self.guess - 1;
        } else if text.contains("too low") || text.contains("higher") {
            self.lo = self.guess + 1;
        } else {
            if !text.trim().is_empty() {
                self.bad = Some(format!("unrecognized line: {}", line.trim()));
            }
            return None;
        }
        self.feedback += 1;
        if self.lo > self.hi || self.guesses >= self.max_guesses {
            self.bad = Some(format!("no correct answer after {} guesses", self.guesses));
            return None;
        }
        self.guess = self.lo + (self.hi - self.lo) / 2;
        self.guesses += 1;
        Some(format!("{}\n", self.guess))
    }
}

async fn play(workspace: &Path, lo: i64, hi: i64) -> Result<(CheckResult, u64)> {
    let guess = lo + (hi - lo) / 2;
    let span = u64::try_from(hi - lo + 1).map_err(|error| Error::failed(error.to_string()))?;
    let game = Arc::new(Mutex::new(Game {
        lo,
        hi,
        guess,
        guesses: 1,
        feedback: 0,
        max_guesses: u64::from(u64::BITS - (span - 1).leading_zeros()) + 3,
        correct: false,
        bad: None,
    }));
    let feedback = Arc::clone(&game);
    let mut options = RunPythonOptions::new(CHECK_TIMEOUT_MS);
    options.on_start = Some(Box::new(move || Ok(Some(format!("{guess}\n")))));
    options.on_line = Some(Box::new(move |line| {
        Ok(feedback
            .lock()
            .map_err(|error| Error::failed(error.to_string()))?
            .reply(line))
    }));
    let result = run_python(workspace, &["main.py"], options).await?;
    let game = game
        .lock()
        .map_err(|error| Error::failed(error.to_string()))?;
    let checked = if game.correct && result.code == Some(0) {
        check(true, format!("correct after {} guesses", game.guesses))
    } else if let Some(bad) = &game.bad {
        check(false, bad.clone())
    } else if result.timed_out {
        check(false, "timed out waiting for feedback")
    } else {
        let code = result
            .code
            .map_or_else(|| "null".to_owned(), |code| code.to_string());
        let stderr = result.stderr.trim();
        check(
            false,
            format!(
                "program exited with code {code} before the correct guess{}",
                if stderr.is_empty() {
                    String::new()
                } else {
                    format!(": {}", stderr.lines().last().unwrap_or(""))
                }
            ),
        )
    };
    Ok((checked, game.feedback))
}

async fn guessing_game(workspace: &Path, lo: i64, hi: i64) -> Result<CheckResult> {
    if !tokio::fs::try_exists(workspace.join("main.py")).await? {
        return Ok(check(false, "no main.py"));
    }
    for _ in 0..3 {
        let (result, feedback) = play(workspace, lo, hi).await?;
        if !result.ok || feedback > 0 {
            return Ok(result);
        }
    }
    Ok(check(
        false,
        "program never produced too high/too low feedback",
    ))
}
