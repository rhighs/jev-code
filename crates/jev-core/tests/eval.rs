use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jev_core::eval::{self, CheckResult, Checker, EvalRecord, RunEvalOptions, RunPythonOptions};
use jev_core::replay;
use jev_core::types::{EventBody, RunStatus};
use jev_sdk::testing::{ScriptedProvider, choice_answer, noul_answer, response};
use jev_sdk::{ApiError, Error, Result};
use serde_json::{Value, json};

const GAME: &str = "import random\ntarget = random.randint(1, 100)\nwhile True:\n    guess = int(input('Guess: '))\n    if guess < target:\n        print('Too low')\n    elif guess > target:\n        print('Too high')\n    else:\n        print('Correct')\n        break\n";

async fn builtin(name: &str, workspace: &Path) -> Result<CheckResult> {
    let task = eval::load_task(&eval::default_tasks_dir().join(name), None).await?;
    (task.check)(workspace.to_path_buf()).await
}

fn assert_send<T: Send>(_: &T) {}

#[tokio::test]
async fn guessing_game_passes_correct_program_and_names_bad_feedback() -> Result<()> {
    let workspace = tempfile::tempdir()?;
    let path = workspace.path().join("main.py");
    tokio::fs::write(&path, GAME).await?;
    let result = builtin("guessing-game", workspace.path()).await?;
    assert!(result.ok, "{}", result.reason);
    tokio::fs::write(&path, "input()\nprint('warmer')\n").await?;
    let result = builtin("guessing-game", workspace.path()).await?;
    assert!(!result.ok);
    assert!(result.reason.contains("warmer"));
    Ok(())
}

#[tokio::test]
async fn guessing_game_rejects_early_exit_missing_main_and_correct_without_feedback() -> Result<()>
{
    let workspace = tempfile::tempdir()?;
    let result = builtin("guessing-game", workspace.path()).await?;
    assert_eq!(
        result,
        CheckResult {
            ok: false,
            reason: "no main.py".to_owned()
        }
    );
    let path = workspace.path().join("main.py");
    tokio::fs::write(&path, "input('Guess: ')\nprint('Too low')\n").await?;
    let result = builtin("guessing-game", workspace.path()).await?;
    assert!(!result.ok);
    assert!(result.reason.contains("exited"));
    tokio::fs::write(&path, "input()\nprint('Correct')\n").await?;
    let result = builtin("guessing-game", workspace.path()).await?;
    assert!(!result.ok);
    assert!(
        result
            .reason
            .contains("never produced too high/too low feedback")
    );
    Ok(())
}

#[tokio::test]
async fn file_io_requires_new_expected_numbers_and_printed_sum() -> Result<()> {
    let workspace = tempfile::tempdir()?;
    let path = workspace.path().join("main.py");
    assert_eq!(
        builtin("file-io-script", workspace.path()).await?.reason,
        "no main.py"
    );
    tokio::fs::write(&path, "def write_numbers(path):\n    with open(path, 'w') as f:\n        for i in range(1, 6):\n            f.write(str(i) + '\\n')\ndef read_sum(path):\n    return sum(int(line) for line in open(path))\nwrite_numbers('numbers.txt')\nprint(read_sum('numbers.txt'))\n").await?;
    let result = builtin("file-io-script", workspace.path()).await?;
    assert!(result.ok, "{}", result.reason);
    tokio::fs::write(&path, "print(15)\n").await?;
    let result = builtin("file-io-script", workspace.path()).await?;
    assert!(!result.ok);
    assert!(result.reason.contains("numbers.txt"));
    assert!(!workspace.path().join("numbers.txt").exists());
    tokio::fs::write(
        &path,
        "open('numbers.txt', 'w').write('1\\n2\\n')\nprint(3)\n",
    )
    .await?;
    assert!(!builtin("file-io-script", workspace.path()).await?.ok);
    tokio::fs::write(
        &path,
        "open('numbers.txt', 'w').write('1\\n2\\n3\\n4\\n5\\n')\nprint(14)\n",
    )
    .await?;
    let result = builtin("file-io-script", workspace.path()).await?;
    assert!(!result.ok);
    assert!(result.reason.contains("does not print 15"));
    tokio::fs::write(&path, "raise ValueError('bad input')\n").await?;
    let result = builtin("file-io-script", workspace.path()).await?;
    assert!(result.reason.contains("code 1") && result.reason.contains("bad input"));
    Ok(())
}

#[tokio::test]
async fn multi_file_requires_local_import_and_runnable_greeting_entry() -> Result<()> {
    let workspace = tempfile::tempdir()?;
    let path = workspace.path().join("main.py");
    tokio::fs::write(&path, "print('Hello, World!')\n").await?;
    assert!(
        builtin("multi-file-package", workspace.path())
            .await?
            .reason
            .contains("two")
    );
    tokio::fs::write(workspace.path().join("unused.py"), "x = 1\n").await?;
    assert!(
        builtin("multi-file-package", workspace.path())
            .await?
            .reason
            .contains("does not import a local module")
    );
    tokio::fs::remove_file(workspace.path().join("unused.py")).await?;
    tokio::fs::create_dir(workspace.path().join("greet")).await?;
    tokio::fs::write(workspace.path().join("greet/__init__.py"), "").await?;
    tokio::fs::write(
        workspace.path().join("greet/text.py"),
        "def greeting(name):\n    return 'Hello, ' + name + '!'\n",
    )
    .await?;
    tokio::fs::write(
        &path,
        "from greet.text import greeting\nprint(greeting('World'))\n",
    )
    .await?;
    let result = builtin("multi-file-package", workspace.path()).await?;
    assert!(result.ok, "{}", result.reason);
    tokio::fs::write(&path, "from greet.text import greeting\nprint('wrong')\n").await?;
    assert!(
        builtin("multi-file-package", workspace.path())
            .await?
            .reason
            .contains("lacks Hello, World!")
    );
    tokio::fs::remove_file(path).await?;
    assert_eq!(
        builtin("multi-file-package", workspace.path())
            .await?
            .reason,
        "no main.py"
    );
    Ok(())
}

#[tokio::test]
async fn python_helper_handles_stdin_stderr_eof_lines_and_broken_pipes() -> Result<()> {
    let workspace = tempfile::tempdir()?;
    let mut options = RunPythonOptions::new(5000);
    options.stdin = Some("hello\n".to_owned());
    let result = eval::run_python(
        workspace.path(),
        &[
            "-c",
            "import sys; print(input()); print('error', file=sys.stderr)",
        ],
        options,
    )
    .await?;
    assert_eq!(result.code, Some(0));
    assert_eq!(result.stdout, "hello\n");
    assert_eq!(result.stderr, "error\n");
    let lines = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&lines);
    let mut options = RunPythonOptions::new(5000);
    options.on_start = Some(Box::new(|| Ok(Some("late input\n".repeat(100_000)))));
    options.on_line = Some(Box::new(move |line| {
        observed
            .lock()
            .map_err(|error| Error::failed(error.to_string()))?
            .push(line.to_owned());
        Ok(None)
    }));
    assert_send(&options);
    let args = [
        "-c",
        "import sys; sys.stdout.buffer.write('one\\r\\ntwo é'.encode())",
    ];
    let run = eval::run_python(workspace.path(), &args, options);
    assert_send(&run);
    let result = run.await?;
    assert_send(&result);
    assert_eq!(result.code, Some(0));
    assert_eq!(
        *lines
            .lock()
            .map_err(|error| Error::failed(error.to_string()))?,
        ["one", "two é"]
    );
    Ok(())
}

#[tokio::test]
async fn python_helper_times_out_and_kills_descendants_holding_output_pipes() -> Result<()> {
    let workspace = tempfile::tempdir()?;
    let started = Instant::now();
    let result = tokio::time::timeout(Duration::from_secs(15), eval::run_python(workspace.path(), &["-c", "import subprocess, sys, time; subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)']); print('started'); time.sleep(30)"], RunPythonOptions::new(3000))).await.map_err(|error| Error::failed(error.to_string()))??;
    assert!(result.timed_out);
    assert_eq!(result.code, None);
    assert!(result.stdout.contains("started"));
    assert!(started.elapsed() < Duration::from_secs(15));
    let result = eval::run_python(
        &workspace.path().join("missing"),
        &["main.py"],
        RunPythonOptions::new(1000),
    )
    .await?;
    assert_eq!(result.code, None);
    assert!(!result.stderr.is_empty());
    Ok(())
}

#[test]
fn checker_spawned_programs_never_see_api_keys() -> Result<()> {
    let output = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", "python_env_probe", "--nocapture"])
        .env("JEV_EVAL_ENV_PROBE", "1")
        .env("TYPESAFE_API_KEY", "secret-for-test")
        .env("JEV_GENERATION_API_KEY", "secret-for-test")
        .output()?;
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[tokio::test]
async fn python_env_probe() -> Result<()> {
    if std::env::var("JEV_EVAL_ENV_PROBE").as_deref() != Ok("1") {
        return Ok(());
    }
    let workspace = tempfile::tempdir()?;
    let result = eval::run_python(workspace.path(), &["-c", "import os; print(os.environ.get('TYPESAFE_API_KEY', 'absent')); print(os.environ.get('JEV_GENERATION_API_KEY', 'absent'))"], RunPythonOptions::new(5000)).await?;
    assert_eq!(result.stdout, "absent\nabsent\n");
    Ok(())
}

fn pass_checker() -> Checker {
    Arc::new(|_| {
        Box::pin(async {
            Ok(CheckResult {
                ok: true,
                reason: String::new(),
            })
        })
    })
}

#[tokio::test]
async fn loader_validates_required_text_and_safe_positive_integer_limits() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("task.json");
    for (raw, expected) in [
        (json!({"stage":"test"}), "prompt"),
        (json!({"prompt":"  ","stage":"test"}), "prompt"),
        (json!({"prompt":"x","stage":""}), "stage"),
        (
            json!({"prompt":"x","stage":"test","limits":{"maxTurns":0}}),
            "maxTurns",
        ),
        (
            json!({"prompt":"x","stage":"test","limits":{"maxRequests":1.5}}),
            "maxRequests",
        ),
        (
            json!({"prompt":"x","stage":"test","limits":{"maxRunMs":-1}}),
            "maxRunMs",
        ),
        (
            json!({"prompt":"x","stage":"test","limits":{"maxGenerationSteps":9_007_199_254_740_992_u64}}),
            "maxGenerationSteps",
        ),
        (
            json!({"prompt":"x","stage":"test","limits":{"typo":1}}),
            "unknown limit typo",
        ),
        (
            json!({"prompt":"x","stage":"test","limits":[]}),
            "limits must be an object",
        ),
    ] {
        tokio::fs::write(&path, serde_json::to_string(&raw)?).await?;
        let result = eval::load_task(root.path(), Some(pass_checker())).await;
        assert!(
            result
                .err()
                .is_some_and(|error| error.to_string().contains(expected)),
            "{expected}"
        );
    }
    tokio::fs::write(&path, r#"{"prompt":"x","stage":"test","limits":{"maxTurns":1.0,"maxRequests":2,"maxGenerationSteps":3,"maxRunMs":4}}"#).await?;
    let task = eval::load_task(root.path(), Some(pass_checker())).await?;
    assert_send(&task);
    assert_eq!(task.limits.max_turns, Some(1));
    assert_eq!(task.limits.max_requests, Some(2));
    assert_eq!(task.limits.max_generation_steps, Some(3));
    assert_eq!(task.limits.max_run_ms, Some(4));
    let missing = eval::load_task(root.path(), None)
        .await
        .err()
        .ok_or_else(|| Error::failed("unknown checker accepted"))?
        .to_string();
    assert!(missing.contains("No built-in checker") && missing.contains("Checker callback"));
    assert!(
        missing.contains(
            &root
                .path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .to_string()
        )
    );
    let tasks = eval::load_tasks(&eval::default_tasks_dir(), None, None).await?;
    assert_eq!(
        tasks
            .iter()
            .map(|task| task.name.as_str())
            .collect::<Vec<_>>(),
        ["file-io-script", "guessing-game", "multi-file-package"]
    );
    assert_eq!(
        eval::load_tasks(&eval::default_tasks_dir(), Some("guessing-game"), None)
            .await?
            .len(),
        1
    );
    Ok(())
}

fn provider(steps: Vec<(&'static str, &'static str)>) -> Arc<ScriptedProvider> {
    ScriptedProvider::responder(Box::new(move |state, questions| {
        let turn = state["task"]["turn"].as_u64().unwrap_or(1);
        let step = steps
            .get(usize::try_from(turn.saturating_sub(1)).unwrap_or(usize::MAX))
            .copied()
            .unwrap_or(("finish", ""));
        let questions = questions
            .as_object()
            .ok_or_else(|| ApiError::Connection("Missing questions".to_owned()))?;
        let mut answers = serde_json::Map::new();
        for (key, question) in questions {
            if question["type"] == "noul" {
                answers.insert(key.clone(), noul_answer(1.0));
                continue;
            }
            let criteria = question["criteria"]
                .as_object()
                .ok_or_else(|| ApiError::Connection("Missing criteria".to_owned()))?;
            let phase = state["generation"]["phase"].as_str().unwrap_or("");
            let mut selected = step.0.to_owned();
            if state["completionCheck"] == true {
                selected = "complete".to_owned();
            }
            if phase.starts_with("plan") {
                selected = "free".to_owned();
            }
            if phase == "tokens" {
                let field = state["generation"]["field"].as_str().unwrap_or("");
                let target = match field {
                    "path" => "hi.txt",
                    "content" => step.1,
                    "plan" => "Try again.",
                    _ => "",
                };
                let draft = state["generation"]["draft"].as_str().unwrap_or("");
                let remainder = target
                    .strip_prefix(draft)
                    .ok_or_else(|| ApiError::Connection(format!("Unexpected draft {draft}")))?;
                selected = if remainder.is_empty() {
                    "END".to_owned()
                } else {
                    criteria
                        .iter()
                        .filter(|(key, _)| key.starts_with("token_"))
                        .filter_map(|(key, value)| {
                            serde_json::from_str::<String>(value.as_str()?)
                                .ok()
                                .map(|value| (key, value))
                        })
                        .filter(|(_, value)| remainder.starts_with(value))
                        .max_by_key(|(_, value)| value.len())
                        .map(|(key, _)| key.clone())
                        .ok_or_else(|| {
                            ApiError::Connection(format!("Missing token for {remainder}"))
                        })?
                };
            }
            if !criteria.contains_key(&selected) {
                return Err(ApiError::Connection(format!(
                    "Unavailable {selected}: {state}"
                )));
            }
            let probabilities: Vec<_> = criteria
                .keys()
                .map(|key| (key.as_str(), f64::from(key == &selected)))
                .collect();
            answers.insert(key.clone(), choice_answer(&selected, &probabilities));
        }
        Ok(response(Value::Object(answers)))
    }))
}

async fn task_dir(root: &Path, max_turns: u64) -> Result<PathBuf> {
    let path = root.join("trivial");
    tokio::fs::create_dir_all(&path).await?;
    tokio::fs::write(path.join("task.json"), serde_json::to_string(&json!({"prompt":"Write \"hi\" into hi.txt.","stage":"test","limits":{"maxTurns":max_turns}}))?).await?;
    Ok(path)
}

fn hi_checker() -> Checker {
    Arc::new(|workspace| {
        Box::pin(async move {
            let text = tokio::fs::read_to_string(workspace.join("hi.txt")).await?;
            Ok(CheckResult {
                ok: text == "hi",
                reason: "hi.txt content".to_owned(),
            })
        })
    })
}

#[tokio::test]
async fn runner_persists_all_record_fields_and_journal_and_cleans_private_workspace() -> Result<()>
{
    let tasks = tempfile::tempdir()?;
    let out = tempfile::tempdir()?;
    task_dir(tasks.path(), 5).await?;
    let mut opts = RunEvalOptions::new(
        provider(vec![("write_file", "hi"), ("finish", "")]),
        out.path(),
    );
    opts.tasks_dir = tasks.path().to_path_buf();
    opts.checker = Some(hi_checker());
    let workspaces = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&workspaces);
    opts.on_event = Some(Arc::new(move |event| {
        let result = if let EventBody::Start(start) = event.body {
            observed
                .lock()
                .map_err(|error| Error::failed(error.to_string()))
                .map(|mut paths| paths.push(PathBuf::from(start.workspace)))
        } else {
            Ok(())
        };
        Box::pin(async move { result })
    }));
    let callbacks = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&callbacks);
    opts.on_record = Some(Arc::new(move |_| {
        observed.fetch_add(1, Ordering::SeqCst);
    }));
    assert_send(&opts);
    let run = eval::run_eval(opts);
    assert_send(&run);
    let records = run.await?;
    assert_send(&records);
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.task, "trivial");
    assert_eq!(record.stage, "test");
    assert_eq!(record.status, RunStatus::Completed, "{}", record.summary);
    assert_eq!(
        record.check,
        CheckResult {
            ok: true,
            reason: "hi.txt content".to_owned()
        }
    );
    assert_eq!(record.search_width, 1);
    assert!(record.turns >= 2 && record.requests > 0 && record.input_tokens > 0);
    assert_eq!(record.run_id.len(), 36);
    assert!(record.run_id.chars().enumerate().all(|(index, ch)| {
        if [8, 13, 18, 23].contains(&index) {
            ch == '-'
        } else {
            ch.is_ascii_hexdigit()
        }
    }));
    assert!(
        record
            .commit
            .as_ref()
            .is_none_or(|sha| sha.len() == 40 && sha.chars().all(|c| c.is_ascii_hexdigit()))
    );
    let dir = out.path().join(".jev/eval");
    let mut entries = tokio::fs::read_dir(&dir).await?;
    let mut saved = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        if entry
            .path()
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            saved.push(entry.path());
        }
    }
    assert_eq!(saved.len(), 1);
    let saved_records: Vec<EvalRecord> =
        serde_json::from_str(&tokio::fs::read_to_string(&saved[0]).await?)?;
    assert_eq!(saved_records, records);
    let value = serde_json::to_value(record)?;
    for key in [
        "task",
        "stage",
        "status",
        "summary",
        "check",
        "turns",
        "requests",
        "inputTokens",
        "durationMs",
        "runId",
        "commit",
        "startedAt",
        "searchWidth",
    ] {
        assert!(value.get(key).is_some(), "{key}");
    }
    assert_eq!(std::fs::metadata(dir)?.permissions().mode() & 0o777, 0o700);
    assert_eq!(
        std::fs::metadata(&saved[0])?.permissions().mode() & 0o777,
        0o600
    );
    let journal = replay::find_journal(out.path(), &record.run_id)
        .await?
        .ok_or_else(|| Error::failed("eval journal missing"))?;
    let events = replay::read_journal(&journal).await?;
    assert!(matches!(events.first().unwrap().body, EventBody::Start(_)));
    assert!(matches!(events.last().unwrap().body, EventBody::End(_)));
    assert_eq!(callbacks.load(Ordering::SeqCst), 1);
    assert!(
        workspaces
            .lock()
            .map_err(|error| Error::failed(error.to_string()))?
            .iter()
            .all(|path| !path.exists())
    );
    Ok(())
}

#[tokio::test]
async fn runner_rejects_unknown_task_and_lists_available_tasks() -> Result<()> {
    let tasks = tempfile::tempdir()?;
    task_dir(tasks.path(), 1).await?;
    let mut opts = RunEvalOptions::new(ScriptedProvider::new(vec![]), tasks.path());
    opts.tasks_dir = tasks.path().to_path_buf();
    opts.only = Some("nope".to_owned());
    let error = eval::run_eval(opts)
        .await
        .err()
        .ok_or_else(|| Error::failed("unknown task accepted"))?
        .to_string();
    assert!(error.contains("nope") && error.contains("trivial"));
    Ok(())
}

#[tokio::test]
async fn runner_passes_checker_as_verifier_and_repairs_after_one_failed_check() -> Result<()> {
    let tasks = tempfile::tempdir()?;
    let out = tempfile::tempdir()?;
    task_dir(tasks.path(), 6).await?;
    let mut opts = RunEvalOptions::new(
        provider(vec![
            ("write_file", "nope"),
            ("finish", ""),
            ("write_file", "hi"),
            ("finish", ""),
        ]),
        out.path(),
    );
    opts.tasks_dir = tasks.path().to_path_buf();
    opts.checker = Some(hi_checker());
    let records = eval::run_eval(opts).await?;
    let record = &records[0];
    assert_eq!(record.status, RunStatus::Completed, "{}", record.summary);
    assert_eq!(
        record.check,
        CheckResult {
            ok: true,
            reason: "hi.txt content".to_owned()
        }
    );
    assert!(record.turns >= 4);
    let path = replay::find_journal(out.path(), &record.run_id)
        .await?
        .ok_or_else(|| Error::failed("journal missing"))?;
    let events = replay::read_journal(&path).await?;
    assert!(events.iter().any(|event| matches!(&event.body, EventBody::Input(data) if data.instruction.contains("Verification failed: hi.txt content"))));
    Ok(())
}

#[tokio::test]
async fn runner_records_limited_after_checker_fails_one_continuation() -> Result<()> {
    let tasks = tempfile::tempdir()?;
    let out = tempfile::tempdir()?;
    task_dir(tasks.path(), 8).await?;
    let mut opts = RunEvalOptions::new(
        provider(vec![
            ("write_file", "nope"),
            ("finish", ""),
            ("set_plan", ""),
            ("finish", ""),
        ]),
        out.path(),
    );
    opts.tasks_dir = tasks.path().to_path_buf();
    opts.checker = Some(Arc::new(|_| {
        Box::pin(async {
            Ok(CheckResult {
                ok: false,
                reason: "always failing".to_owned(),
            })
        })
    }));
    let records = eval::run_eval(opts).await?;
    assert_eq!(
        records[0].status,
        RunStatus::Limited,
        "{}",
        records[0].summary
    );
    assert!(!records[0].check.ok);
    assert!(
        records[0]
            .check
            .reason
            .contains("Verification failed after one continuation: always failing")
    );
    Ok(())
}

fn record(task: &str, ok: bool, requests: u64, duration_ms: u64) -> EvalRecord {
    EvalRecord {
        task: task.to_owned(),
        stage: "x".to_owned(),
        status: RunStatus::Completed,
        summary: String::new(),
        check: CheckResult {
            ok,
            reason: String::new(),
        },
        turns: 1,
        requests,
        input_tokens: 1,
        duration_ms,
        run_id: "r".to_owned(),
        commit: None,
        started_at: "s".to_owned(),
        search_width: 1,
    }
}

#[test]
fn comparison_prints_sorted_rows_deltas_missing_tasks_and_last_duplicate() {
    let rows = eval::compare_records(
        &[record("b", true, 20, 5000), record("a", false, 100, 30_000)],
        &[record("a", true, 80, 20_000), record("b", true, 25, 6000)],
    );
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0].deltas,
        Some(eval::Deltas {
            requests: -20,
            duration_ms: -10_000
        })
    );
    let text = eval::format_comparison(&rows);
    let lines: Vec<_> = text.lines().collect();
    assert_eq!(lines.len(), 4);
    assert_eq!(
        lines[2],
        "| a | fail \u{2192} pass | 100 \u{2192} 80 (-20) | 30.0 s \u{2192} 20.0 s (-10.0 s) | completed \u{2192} completed |"
    );
    assert!(lines[3].contains("| b | pass \u{2192} pass | 20 \u{2192} 25 (+5) |"));
    assert!(text.ends_with('\n'));
    let rows = eval::compare_records(
        &[
            record("a", false, 100, 30_000),
            record("a", true, 70, 10_000),
        ],
        &[record("a", true, 80, 20_000), record("c", true, 10, 1000)],
    );
    assert_eq!(rows[0].a.as_ref().map(|record| record.requests), Some(70));
    assert_eq!(rows[1].a, None);
    assert_eq!(rows[1].deltas, None);
    assert!(eval::format_comparison(&rows).contains("| c | absent \u{2192} pass | absent \u{2192} 10 | absent \u{2192} 1.0 s | absent \u{2192} completed |"));
    let rows = eval::compare_records(&[record("left", false, 1, 0)], &[]);
    assert_eq!(rows[0].b, None);
    assert!(rows[0].deltas.is_none());
}

#[tokio::test]
async fn missing_task_directory_explains_source_checkout_requirement() -> Result<()> {
    let root = tempfile::tempdir()?;
    let error = eval::load_tasks(&root.path().join("missing"), None, None)
        .await
        .err()
        .ok_or_else(|| Error::failed("missing tasks accepted"))?
        .to_string();
    assert!(error.contains("source checkout"));
    assert!(error.contains("cargo run -p jev-code -- eval"));
    Ok(())
}
