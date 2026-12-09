# Jev Code guide

`jev-code` is a Rust coding agent built on TypeSafe AI's hosted Jev decision model (`api.typesafe.ai/v1/systemone`). Tools, authorization, workspace policy, journals, and execution run locally in Rust. Jev selects among supplied options rather than emitting free-form code text; verify generated code with compiler checks, tests, and observed output.

## Install and run

Prebuilt binaries support macOS and Linux (arm64 and x64) and require Bash. Python generation requires Python 3.9+ (`python3` on `PATH`). Source builds require the Rust toolchain pinned in `rust-toolchain.toml`.

```bash
curl -fsSL https://raw.githubusercontent.com/rhighs/jev-code/main/install.sh | bash
export PATH="$HOME/.local/bin:$PATH"
jev-code login
```

The installer verifies the release SHA-256 checksum. Re-run to update, or build from source with `cargo install --path crates/jev-code`. To uninstall, remove `~/.local/bin/jev-code`, `~/.local/share/jev-code`, `~/.config/jev-code`, and any project `.jev/` directory.

### Credentials and environment

Your first interactive run prompts for a [typesafe.ai](https://typesafe.ai) API key and saves it to `~/.config/jev-code/config.json` with mode `600` (honoring `JEV_CODE_CONFIG_DIR` and `XDG_CONFIG_HOME`); `jev-code login` updates it and `jev-code logout` removes it. Non-interactive commands (`--print`, `decide`, `eval`) fail when no key is set. A project `.env` auto-loads only `TYPESAFE_API_KEY`, `TYPESAFE_DEFAULT_MODEL`, and `NO_COLOR`; process environment variables also support `TYPESAFE_BASE_URL` (default `https://api.typesafe.ai`, ignored in `.env`) and override the saved config file.

### Invocation and permissions

```bash
jev-code
jev-code --inline
jev-code --workspace /path/to/project "Create a Python CLI and test it"
jev-code --print --yes --workspace /path/to/project --prompt-file task.md
```

Running `jev-code` in a terminal starts a fullscreen interactive session; `--inline` renders in normal terminal scrollback instead. A positional task runs immediately and keeps the session open. Passing `--print` (`-p`), `--json`, `--prompt-file`, or piped stdin selects one-shot mode unless `--interactive` is set (`--interactive` requires a TTY on stdin and stderr and cannot be combined with `--print`, `--prompt-file -`, or `--resume`).

Shell commands prompt for confirmation by default; pass `--confirm-writes` to confirm file edits too, or `--yes` for unattended execution. Declined calls never run and return their denial to Jev, and reading tasks from stdin requires `--prompt-file -`. File tools resolve symlinks and reject paths outside `--workspace` unless `--allow-outside` is set. Bash commands execute directly on your host with no OS sandbox (stripping `TYPESAFE_API_KEY` and `JEV_GENERATION_API_KEY`); use a container or VM for shell isolation.

## Interactive session

The terminal UI renders on stderr (keeping stdout clean) in fullscreen mode by default, or in terminal scrollback with `--inline`. Scroll fullscreen transcripts with `PageUp`, `PageDown`, `Home`, and `End`, and press `Ctrl-O` to expand or collapse truncated outputs and diffs. Typing while Jev runs queues an update applied at the next turn boundary, and `retry` or `try again` re-runs the previous objective. Conversation state and up to 20 history entries stay in memory for the current process only.

Typing `/` opens slash-command completion (`Up`/`Down`, `Tab` or `Enter`, `Esc`).

| Command | Behavior |
| --- | --- |
| `/help` | Show session commands. |
| `/status` | Show workspace, model, permission mode, standing grants, phase, elapsed time, turn, decisions, and last run. |
| `/plan` | Show the latest recorded plan. |
| `/history` | Show recent tasks, statuses, and durations (up to 20 entries). |
| `/files` | List files written or edited during this session. |
| `/show <path>` | Display a workspace file with line numbers (clipped at 64 KB or 300 lines) with no model request. |
| `/trace [n]` | List the last `n` decisions (default 10, max 20) with winning choice and runner-up probabilities. |
| `/clear` | Reset conversation, history, plan, last run, and standing `a` grants; keep files and journals. Refused while running. |
| `/cancel` | Cancel active work without exiting. |
| `/permissions ask` / `/permissions auto` | Switch confirmation mode. Switching to `ask` clears standing `a` grants. |
| `/paste` | Start multiline task input; `/end` submits and `/abort` discards (32,000 UTF-16 char cap). Shift+Enter, Alt+Enter, Ctrl-J, or trailing `\` + Enter insert newlines. |
| `/exit` | Cancel active work and quit. |
| `!<command>` | Run a host Bash command immediately and share its output with Jev on the next task. |

During tool confirmation, choose with `Up`/`Down`, `1`-`3`, and `Enter` (`Esc` denies). When the input is empty, single-key hotkeys apply: `y` allows once, `n` or `Esc` denies, and `a` allows that tool for the rest of the session. A 300 ms guard ignores accidental keypresses right after a prompt appears. `Ctrl-C` cancels active work, clears drafts or `/paste` when idle, or exits with code `130` at an empty idle prompt; `Ctrl-D` exits at an empty prompt. Only one run or host `!` command executes at a time.

`NO_COLOR` switches to monochrome. `TERM=dumb` selects monochrome and ASCII glyphs (`TERM=linux`, `vt*`, and non-UTF-8 locales also select ASCII glyphs). Override with `JEV_COLOR` (`truecolor`, `256`, `16`, `mono`), `JEV_GLYPHS` (`blocks`, `ascii`), or `JEV_THEME` (`light`, `dark`). Non-TTY streams use the plain `--print` renderer with no cursor movement.

## Tools and generation

Built-in tools cover `list_files` (no symlink traversal or build/dependency dirs), `read_file` (bounded byte ranges), `write_file` (atomic UTF-8 write preserving permissions), `write_files` (staged multi-file Python package plus `main.py` with rollback), `edit_file` (single exact replacement), `bash` (bounded output and exit status), `set_plan`, `finish` (task-scoped completion check), and `blocked`.

Run `jev-code ast list` to list built-in syntax-tree adapters:

| Language | Extensions | Validator |
| --- | --- | --- |
| Python | `.py` | `python3` (3.9+) compile and `ast.unparse()` |
| Bash | shell commands | `bash -n` |
| JavaScript | `.js, .mjs, .cjs, .jsx` | In-process `oxc_parser` |
| TypeScript | `.ts, .tsx, .mts, .cts` | In-process `oxc_parser` |
| C | `.c` | `gcc -fsyntax-only` or `clang` |
| Rust | `.rs` | `rustc --emit=metadata` |
| Go | `.go` | `go vet` in a temp module |
| Lua | `.lua` | `luac -p` or `lua -e` |
| Ruby | `.rb` | `ruby -c` |

Python decomposes a file into up to 6 helper functions plus a main block, generates helper bodies concurrently (up to `--concurrency`), and formats validated ASTs with `ast.unparse()`. Multi-file Python packages (`write_files`) support 1 to 3 modules, auto-insert cross-module imports, and reject names that shadow installed modules. Current Python grammar covers functions (up to 3 positional parameters), assignments, calls, control flow, common stdlib imports, lists, indexing, and bounded strings; classes, exceptions, comprehensions, decorators, and keyword arguments are unsupported.

Statically typed adapters (C, Rust, Go) enforce inferred types and default returns. Bash commands build from command trees capped at 96 productions and check syntax with `bash -n`. Missing external validators fail the write before touching disk and name the missing binary. Paths and general text compose bounded tokens without falling back to character grids; `--experimental-grid` opts unsupported fields into a parallel character-grid decoder (`--grid-batch-size`, default 8, max 128) while keeping built-in AST languages on AST generation.

### Budgets, guards, and repair

Run `jev-code --help` for all flags. Defaults cap runs at 50 turns (`--max-turns`), 512 Jev requests (`--max-requests`), 256 AST/grid steps per field (`--max-steps`, 96 for Bash), 5 minutes wall-clock (`--timeout-ms 300000`), concurrency 4 (`--concurrency`, max 16), and search width 1 (`--search-width`, max 8 candidate bodies per Python helper unit, scored on a 4-level rubric). Bash commands default to a 30-second timeout (max 10 minutes).

Over-budget requests compact history and context; three consecutive over-budget action decisions end as `limited`. Loop guards block repeated identical reads, force a shell run after two consecutive writes to the same paths, and stop after three rejected `finish` checks without a write. When a shell command fails after a Python write, `jev-code` traces the failing line back to the generating decision, replays near-tie runner-up alternatives or regenerates the unit (up to two repair cycles per target), and re-runs the command; non-Python runtime failures return their output to the next turn without automatic repair. Exit codes: `completed` (`0`), `cancelled` (`130`), and `blocked`, `limited`, or `error` (`1`).

## Journals, replay, and resume

Every run writes `.jev/runs/<run-id>.jsonl` with owner-only permissions unless `--no-journal` is passed. `--print` streams progress to stderr and prints the `[status]` summary to stdout at the end. `--json` emits newline-delimited JSON events (`schema: 1`) with timings, `decisionId`, `wave`, `nearTie`, top options, and identity fields.

```bash
jev-code replay <run-id>
jev-code replay .jev/runs/<run-id>.jsonl --speed 2 --plain
jev-code --resume last
```

`replay` opens a `.jev/runs/` or `.jev/eval/journals/<task>/` run id or direct `.jsonl` path in read-only TUI mode (allowing `/trace [n]` and `/exit`), or plain output with `--plain` / non-TTY. `--speed <x>` paces events by `elapsedMs` deltas (capped at 2 s per gap). Resumed journals replay only their own events.

`--resume <run-id|last>` continues an incomplete (`blocked`, `limited`, `cancelled`, or `error`) journal matching the canonical `--workspace` path. It cannot be combined with a positional task, `--prompt-file`, `--interactive`, or `--no-journal`, nor used on eval journals. Resume truncates at the last complete `turn_end`, refuses unmatched shell `tool_start` records, writes a new journal linking the prior run, carries over turn and request usage, and resets wall-clock, step budgets, and in-memory state.

## Decide

`jev-code decide` evaluates stdin with Jev and exits with a scriptable status. It runs no tools, writes no files, and never starts the TUI. Oversized stdin exits `125` unless `--truncate` is passed.

| Flag | Behavior |
| --- | --- |
| `"<question>" --choices a,b,c` | Pick from 2 to 100 unique labels. Prints `label confidence`; exits with zero-based index. |
| `--true "<statement>" [--threshold 0.5]` | Print probability for stdin. Exits `0` at or above `--threshold` (`0` to `1`), `1` below. |
| `--score "<criteria>"` | Print expected score and label over a 4-level rubric. Exits `0`. |
| `--lines` | With `--true` or `--score`: evaluate each non-blank line separately, ranked best first (`value <tab> line`). |
| `--spec <file.json>` | Run a JSON array of questions (`{ question, choices }`, `{ true, threshold? }`, or `{ score }`) over stdin; prints one JSON line per answer. |
| `--json` | Emit JSON `decision` events. |
| `--truncate` | Truncate oversized stdin to fit the request budget and evaluate the head. |

Any error prints the reason on stderr and exits `125`. `--lines` sends one request per non-blank line; `--spec` sends one request per entry.

```bash
git diff --cached | jev-code decide "Is this change safe to commit?" --choices yes,no && git commit -m "wip"
cat error.log | jev-code decide --true "this log shows a crash" --threshold 0.7 && ./page-oncall.sh
printf 'line one\nline two\nline three\n' | jev-code decide --score "relevance to the task" --lines
```

## Eval

Eval runs Python tasks (`guessing-game`, `file-io-script`, `multi-file-package`) under `eval/<task>/task.json` from a source checkout:

```bash
cargo run -p jev-code -- eval list
cargo run -p jev-code -- eval guessing-game
cargo run -p jev-code -- eval compare .jev/eval/<before>.json .jev/eval/<after>.json
```

Each task runs in a fresh temporary workspace judged by a deterministic built-in checker. Journals save under `.jev/eval/journals/<task>/` and summary records under `.jev/eval/<timestamp>.json` (override with `--eval-out`). `eval list` and `eval compare` need no API key. `eval` implies `--yes` and runs generated code on your host (with `TYPESAFE_API_KEY` stripped); use a container or VM for isolation. No Rust eval baseline has been published yet.

## Verify

Run `./script/check` from a source checkout to execute comment checks, shell lint, formatting, clippy, dependency checks, and offline integration tests covering file operations, diffs, loop guards, budgets, permissions, TUI rendering, replay, resume, language validation, and `decide` modes without calling live Jev.
