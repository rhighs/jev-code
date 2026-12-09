# Jev Code CLI guide

`jev-code` is a Rust coding agent CLI built on `jev-sdk` and `jev-core`. It calls TypeSafe AI's hosted Jev decision model (`api.typesafe.ai/v1/systemone`) while keeping tools, authorization, workspace policy, journals, and execution in Rust. Each turn selects a tool, constructs its arguments from finite choices or syntax-tree productions, runs it, observes the output, and decides what to do next.

For direct Rust library usage without the CLI, see the [SDK guide](sdk.md).

Jev selects among supplied options; it does not emit free-form code text. Use compiler checks, test runs, and observed tool output to verify generated code.

## Run

Prebuilt binaries support macOS and Linux (arm64 and x64) and require Bash. Python syntax-tree generation requires Python 3.9+ (`python3` on `PATH`). Source builds require the Rust toolchain pinned in `rust-toolchain.toml`.

```bash
curl -fsSL https://raw.githubusercontent.com/rhighs/jev-code/main/install.sh | bash
export PATH="$HOME/.local/bin:$PATH"
jev-code login
```

The installer downloads a release binary from GitHub Releases and verifies its SHA-256 checksum. Re-run the installer to update, or build from a checkout with `cargo install --path crates/jev-code`. To uninstall, remove `~/.local/bin/jev-code`, `~/.local/share/jev-code`, `~/.config/jev-code`, and any project `.jev/` directory.

### Credentials and environment

Your first interactive run prompts for a [typesafe.ai](https://typesafe.ai) API key and saves it to `~/.config/jev-code/config.json` with mode `600` (honoring `JEV_CODE_CONFIG_DIR` and `XDG_CONFIG_HOME`). `jev-code login` updates the saved key and `jev-code logout` removes it. Non-interactive commands (`--print`, `decide`, `eval`) fail with instructions to run `jev-code login` when no key is set.

A project `.env` file in the working directory auto-loads only `TYPESAFE_API_KEY`, `TYPESAFE_DEFAULT_MODEL`, and `NO_COLOR`. Process environment variables also support `TYPESAFE_BASE_URL` (default `https://api.typesafe.ai`), which is ignored in `.env`. An API key from the environment or `.env` overrides the saved config file.

### Invocation modes

```bash
jev-code
jev-code --inline
jev-code --workspace /path/to/project
jev-code --workspace /path/to/project "Create a Python CLI and test it"
jev-code --print --yes --workspace /path/to/project --prompt-file task.md
jev-code --resume last --workspace /path/to/project
jev-code --interactive --workspace /path/to/project
jev-code --help
```

Launching `jev-code` in a terminal with no task starts an interactive session in fullscreen alternate-screen mode. Pass `--inline` to render in the terminal's normal scrollback instead. Passing a positional task runs it immediately and keeps the session open for follow-ups. Passing `--print` (`-p`), `--json`, `--prompt-file`, or piping stdin selects one-shot mode unless you also pass `--interactive`. `--interactive` requires a terminal on both stdin and stderr and cannot be combined with `--print`, `--prompt-file -`, or `--resume`.

### Permissions and workspace safety

Shell commands require confirmation by default. Pass `--confirm-writes` to confirm file mutations too, or `--yes` for unattended execution. Declined calls never run; their denial is returned to Jev as tool feedback. Tasks read from stdin require `--prompt-file -`; combine with `--yes` when Bash execution is needed.

Direct file tools resolve symlinks and reject paths outside `--workspace` unless you pass `--allow-outside`. Bash commands execute directly on your host with no OS sandbox, with the workspace as initial working directory. Spawned child processes strip `TYPESAFE_API_KEY` and `JEV_GENERATION_API_KEY`. Run inside a container or VM when you need shell isolation.

## Interactive session

The terminal UI (`jev-tui`) renders on stderr (keeping stdout clean) in fullscreen alternate-screen mode by default. Pass `--inline` to print completed blocks into your terminal's normal scrollback above an inline viewport.

On startup, the session shows an animated welcome banner with `jev code`, the active model, working directory, git branch, and permission mode. Below the transcript sits a rounded composer box for tasks, slash commands, and mid-run updates, followed by a footer status bar. Transient notices appear inlaid on the right side of the composer's bottom border.

While Jev works, a 1-row shimmering live working strip shows active progress (active slot, chosen production, confidence percentage, and request count, or `choosing...` before the first decision), accompanied by a live preview of the file being assembled (`__jev_pending__` at the active slot) or streamed shell output.

Completed entries render with `●` status dots and `⎿` output elbows:

- `write_file` displays up to 8 syntax-highlighted numbered lines, a remaining-line count, and a `/show <path>` hint.
- `edit_file` displays `+N -M` diff stats and a unified diff with intra-line diff highlights.
- `bash` displays `$ ` followed by the command, exit status, duration, request count, and up to 6 lines of output with a remaining-line count.
- `write_files` lists up to 8 written paths with a remaining-file count and registers every path in `/files`.

In fullscreen mode, scroll the transcript with `PageUp`, `PageDown`, `Home`, and `End`. Press `Ctrl-O` to expand or collapse truncated tool outputs and unified diffs.

The live working strip and `/trace` mark a pick as low confidence when the top probability leads the runner-up by strictly less than `0.1` or when Jev's confidence is below `0.5`. The JSONL `nearTie` field uses an inclusive check (`<= 0.1` gap, or chosen label differs from the probability argmax).

You can type while Jev runs; submitting text queues an update applied at the next turn boundary. Typing `retry` or `try again` re-runs the previous objective. Conversation state and up to 20 history entries stay in memory for the current process only.

### Slash commands

Typing `/` opens a floating slash command completion popup. Move with `Up`/`Down`, accept with `Tab` or `Enter`, and dismiss with `Esc`.

| Command | Behavior |
| --- | --- |
| `/help` | Show session commands. |
| `/status` | Show workspace, served model, permission mode and standing grants, active phase, elapsed time, turn, decision count, and last run. |
| `/plan` | Show the latest recorded plan. |
| `/history` | Show recent tasks, statuses, and durations (up to 20 entries). |
| `/files` | List files written or edited during this session. |
| `/show <path>` | Display a workspace file with line numbers (clipped at 64 KB or 300 lines) with no model request. |
| `/trace [n]` | List the last `n` decisions (default 10, max 20) with their winning choice and runner-up probabilities. |
| `/clear` | Reset conversation, history, plan, last run, and standing `a` grants; keep files and journals. Refused while a run is active. |
| `/cancel` | Cancel active work without exiting. |
| `/permissions ask` / `/permissions auto` | Switch confirmation mode for agent tool calls. Switching to `ask` clears standing `a` grants. |
| `/paste` | Start multiline task input; `/end` submits and `/abort` discards (32,000 UTF-16 character cap). Shift+Enter, Alt+Enter, Ctrl-J, or trailing `\` + Enter also insert newlines in the composer. |
| `/exit` | Cancel active work and quit. |
| `!<command>` | Run a host Bash command immediately and share its observed output with Jev on the next task. |

### Tool approvals and keys

When a tool waits for confirmation, the rounded composer box switches to an approval form alongside a preview (`write_file` clipped at 8 lines, multiline `bash` commands at 40 lines, unified diff hunks for `edit_file`, clipped horizontally to terminal width).

Select an option with `Up`/`Down`, press `1`-`3`, or confirm with `Enter` (`Esc` denies). When the composer is empty, single-key hotkeys also apply:

- `y` allows the call once.
- `n` or `Esc` denies the call.
- `a` allows that tool for the rest of the session.

A 300 ms guard after the approval prompt appears ignores accidental keypresses.

`Ctrl-C` cancels an active run, clears a draft or active `/paste` when idle, or exits with code `130` at an empty idle prompt. `Ctrl-D` exits at an empty prompt. Only one agent run or host `!` command executes at a time.

### Terminal fallback and themes

`NO_COLOR` switches the TUI to monochrome. `TERM=dumb` switches to monochrome and ASCII glyphs (`TERM=linux`, `vt*`, and non-UTF-8 locales also select ASCII glyphs). Override autodetection with `JEV_COLOR` (`truecolor`, `256`, `16`, `mono`), `JEV_GLYPHS` (`blocks`, `ascii`), or `JEV_THEME` (`light`, `dark`).

When stdin or stderr is not a TTY (a pipe, redirect, `--print`, `--json`, or `--prompt-file`), `jev-code` uses the plain `--print` renderer with no cursor movement.

## Tools and generation

Every built-in tool has an explicit schema and effect category:

| Tool | Behavior |
| --- | --- |
| `list_files` | List files in a directory without following symlinks or scanning dependency and build directories. |
| `read_file` | Read a bounded byte range and return total size and next offset. |
| `write_file` | Create or replace a UTF-8 file atomically, preserving existing file permissions. |
| `write_files` | Write a validated multi-file Python package plus `main.py` as one staged set, rolling back from backups if any rename fails. Rejects paths that resolve to the same file via symlinks. |
| `edit_file` | Replace one exact match in a file; fail with no write if zero or multiple matches exist. |
| `bash` | Execute a Bash command with bounded output capture and explicit exit status. |
| `set_plan` | Record or revise the active plan. |
| `finish` | End the run after passing a task-scoped Jev completion check. |
| `blocked` | Stop and report a missing prerequisite or needed user decision. |

### Python generation and search width

Python generation uses a dedicated syntax-tree builder (`crates/jev-core/src/python_builder.rs`, with `python_nodes.rs`, `python_units.rs`, and `python_generation.rs`):

```text
objective -> decomposition: 0 to 6 helper functions (name, arity, purpose, params)
          -> helper bodies generated concurrently with rendered source + peers + symbols
          -> Jev selects valid productions -> update AST -> repeat
          -> main block -> assemble -> validate + ast.unparse() -> source
```

Independent questions within a step (helper metadata, sibling call arguments, binary or comparison children) batch into a single wave request. A rejected wave (HTTP 422 or invalid response) bisects until the failing question runs singly. Questions with fewer than two labels resolve host-side with no API request.

Helper bodies generate concurrently up to `--concurrency` (default 4, max 16). Each decision sees the rendered source so far with `__jev_pending__` at the active slot, visible symbols, and scope rules (`return` inside functions, `break` and `continue` inside loops, defined function arities). An isolated `python3` worker (`python_ast.rs` and `python_worker.py`) builds Python `ast` nodes, compiles the tree without executing it, and formats it with `ast.unparse()`.

Multi-file Python projects use `write_files`. Jev selects a package name, 1 to 3 module names, and the target module for each helper unit. Cross-module calls receive inserted `from <pkg>.<module> import <name>` statements automatically, and the entry block emits under `if __name__ == "__main__":`. Static validation compiles every file, verifies imports via `importlib.util.find_spec`, and rejects package or module names that shadow installed modules.

The Python grammar covers assignments, expression statements, functions (up to 3 positional parameters), `return`, `if`/`else`, `for`/`while`, standard-library imports (`math`, `json`, `sys`, `os`, `pathlib`, `random`, `datetime`, `collections`, `re`, `itertools`, `time`), `pass`, `break`, and `continue`. Expressions cover constants, defined names, calls (up to 3 positional arguments), arithmetic, comparisons, lists, attributes, and indexing. Strings select from task-derived candidates or compose bounded tokens (at most 32 pieces). Classes, exceptions, comprehensions, decorators, and keyword arguments are outside the current grammar.

`--search-width <k>` (default 1, max 8) generates `k` candidate bodies per helper unit from independent forks under the shared request budget and concurrency cap. Static checks filter candidates for syntax, defined names, peer arity, and a `return` statement when the helper purpose implies a return value. Surviving candidates are scored on a 4-level rubric; the highest expected score wins, and valid runners-up are retained for runtime repair. If every candidate fails static checks, the unit regenerates once with the failure reasons in state; a second failure aborts the write without touching disk.

### Bash AST

Bash commands are built through `jev-sdk` tree slots (`crates/jev-core/src/bash_ast.rs`): programs, arguments, redirects (`>`, `>>`, `<`), pipelines (`|`), conditionals (`&&`, `||`), and sequences (`;`). Verification commands for observed files or backticked commands from the prompt can be picked in one request. Generated commands are checked with `bash -n` before running and capped at 96 productions.

### Built-in language adapters

Run `jev-code ast list` to list the built-in file adapters. Alongside Python and Bash, seven dialects share an imperative AST core (`crates/jev-core/src/lang/core.rs`) covering variables, functions, `if`/`else`, loops, lists, indexing, arithmetic, comparisons, and string joining:

| Language | Implementation | Core `typed` mode | Extensions | Validator |
| --- | --- | --- | --- | --- |
| Python | `python_builder.rs` | dedicated builder | `.py` | `python3` (3.9+) compile and `ast.unparse()` |
| Bash | `bash_ast.rs` | `jev-sdk` tree | shell commands | `bash -n` |
| JavaScript | `lang/javascript.rs` | `false` | `.js, .mjs, .cjs, .jsx` | In-process `oxc_parser` |
| TypeScript | `lang/javascript.rs` | `false` (emits optional annotations) | `.ts, .tsx, .mts, .cts` | In-process `oxc_parser` |
| C | `lang/c.rs` | `true` | `.c` | `gcc -fsyntax-only` or `clang` |
| Rust | `lang/rust.rs` | `true` | `.rs` | `rustc --emit=metadata` |
| Go | `lang/go.rs` | `true` | `.go` | `go vet` in a temp module |
| Lua | `lang/lua.rs` | `false` | `.lua` | `luac -p` or `lua -e` |
| Ruby | `lang/ruby.rs` | `false` | `.rb` | `ruby -c` |

In `typed: true` dialects (C, Rust, Go), the core restricts expressions to inferred types, emits default returns on fallthrough paths, keeps functions at top level, hides main-local variables from functions, blocks self-assignment and loop-variable reassignment, and prevents division by a zero literal. Missing external validators fail the write before touching disk and name the missing binary.

### Paths, general text, and experimental grid

Paths and working directories pick from task-derived candidates or compose bounded tokens (max 32 productions; 128 for general text). Failed AST or token generation aborts the tool call without falling back to a character grid.

Passing `--experimental-grid` opts into a parallel character-grid decoder for unsupported fields (`--grid-batch-size`, default 8, max 128; stops after at most 3 invalid rounds). Built-in AST adapters stay on AST generation even when `--experimental-grid` is set.

### Budgets, guards, and repair

| Flag | Default | Scope |
| --- | --- | --- |
| `--max-turns` | `50` | Action turns per run |
| `--max-requests` | `512` | Jev requests per run |
| `--max-steps` | `256` | AST productions or grid cells per field (`96` for Bash) |
| `--timeout-ms` | `300000` | Total wall-clock run limit (5 minutes) |
| `--concurrency` | `4` | In-flight requests shared across units and grids (max `16`) |
| `--search-width` | `1` | Candidates per Python helper unit (max `8`) |

Python blocks cap at 16 statements and 8 nesting levels. Bash commands default to a 30-second timeout (max 10 minutes), bounded by the run deadline.

Every decision request is size-checked before sending. Over-budget payloads compact history, recent output, and source context; three consecutive over-budget action decisions end the run as `limited`. Single decisions that return `max_tokens_exceeded` compact and retry once.

Loop guards prevent stuck cycles:

- Two identical unchanged reads temporarily remove that read action on the next turn.
- Two consecutive whole-file writes (`write_file` or `write_files`) to the same paths without a shell run in between leave only shell tools available on the next turn (or remove write tools if no shell tool is registered).
- Three rejected `finish` checks without an implementation write stop the run as `limited`.

When a shell command fails after a Python write, the harness traces the failing line back to the Python decision that produced it. Near-tie leaves replay runner-up alternatives in place; otherwise the affected unit regenerates (up to two repair cycles per write target) and the command re-runs. Within one run, rewriting the same path and task reuses validated helper units except units connected to a committed repair. Non-Python runtime failures return their error output to the next turn without automatic repair.

Run statuses are `completed` (exit `0`), `cancelled` (exit `130`), and `blocked`, `limited`, or `error` (exit `1`).

## Journals, replay, and resume

### Journals and structured output

Every run writes `.jev/runs/<run-id>.jsonl` with owner-only permissions containing decisions, model names, tool arguments, tool outcomes, timings, usage, and final status. Journals can contain source code and command output; pass `--no-journal` to disable writing them.

`--print` streams step lines and completed cards to stderr and writes the `[status]` summary to stdout once at the end, keeping pipes like `jev-code --print ... | tail -1` clean.

`--json` emits newline-delimited JSON events to stdout (`schema: 1` on `start`; `elapsedMs` on every event; `durationMs`, `elapsedMs`, and `requests` on `turn_end`; `startedAt`, `endedAt`, and `durationMs` on `end`). Decision events carry `decisionId`, `wave`, `nearTie`, `options` (winner plus up to three runners-up), and identity fields (`field`, `phase`, `slot`, `unit`, `candidate`, and `line` for `decide --lines`). In Rust, `RunResult` exposes `started_at`, `ended_at`, `duration_ms`, and `turn_timings`.

### Replay

```bash
jev-code replay <run-id>
jev-code replay .jev/runs/<run-id>.jsonl --speed 2
jev-code replay <run-id> --plain
```

`replay` accepts either a `<run-id>` (searched in `.jev/runs/` first, then `.jev/eval/journals/<task>/`) or a direct `.jsonl` file path.

In a terminal without `--plain`, replay opens the interactive TUI in read-only mode. The composer stays active for `/trace [n]` and `/exit` (`Ctrl-C` and `Ctrl-D` also exit); other prompts print a read-only reminder. `--plain` or non-TTY streams use the plain `--print` renderer.

Playback is instant by default. `--speed <x>` paces events by `elapsedMs` deltas divided by `x`, capping any single gap at 2 seconds. Schema versions newer than `1` are rejected; older schema-0 journals replay best-effort with a warning. Replaying a resumed journal shows only that journal's events without merging earlier runs.

### Resume

```bash
jev-code --resume last
jev-code --resume <run-id> --workspace /path/to/project
```

`--resume <run-id|last>` continues a `blocked`, `limited`, `cancelled`, or `error` run from its `.jev/runs/` journal. It cannot be combined with a positional task, `--prompt-file`, `--interactive`, or `--no-journal`.

Resume checks that the journal is incomplete, is not an eval journal (temporary workspace), and matches the canonical path of `--workspace`. It truncates at the last complete `turn_end`, tolerates one torn final line, refuses if a shell tool has an unmatched `tool_start`, and records unmatched read or write starts as unknown without replaying any journaled tool effect. Mid-run `input` events from the earlier journal are not re-applied on resume.

The resumed run writes a new journal whose `start` event includes `resume: {from, turns, requests}`, carries over prior turn and request usage, restarts wall-clock and generation-step budgets, and resets in-memory unit caches and conversation state.

## Decide

`jev-code decide` evaluates stdin with Jev and exits with a status your shell script can branch on. It runs no tools, writes no files, and never starts the TUI. Oversized stdin fails with exit `125` unless you pass `--truncate`, which evaluates the head and prints `input truncated to N bytes` on stderr.

Pick one mode:

| Flag | Behavior |
| --- | --- |
| `"<question>" --choices a,b,c` | Choose one of 2 to 100 unique comma-separated labels. Prints `label confidence`; exits with the zero-based label index. |
| `--true "<statement>" [--threshold 0.5]` | Print the probability that the statement holds for stdin. Exits `0` at or above `--threshold` (`0` to `1`, default `0.5`), `1` below. |
| `--score "<criteria>"` | Print the expected score and label over a 4-level rubric (`does not satisfy` to `fully satisfies`). Exits `0`. |
| `--lines` | With `--true` or `--score`: evaluate each non-blank stdin line separately and print ranked best first as `value <tab> line`. With `--true --threshold`, print only lines meeting the threshold. |
| `--spec <file.json>` | Run a JSON array of questions (`{ question, choices }`, `{ true, threshold? }`, or `{ score }`) over stdin; print one JSON line per answer. Exits `0`. |
| `--json` | Emit each answer as a JSON `decision` event (with a synthetic `runId`, and `data.line` when using `--lines`). |
| `--truncate` | Truncate oversized stdin to fit the request budget and evaluate the head. |

Any error (missing key, invalid arguments, oversized stdin without `--truncate`, fewer than 2 or more than 100 choices, provider error) prints the reason on stderr and exits `125`. `--lines` sends one Jev request per non-blank line; `--spec` sends one request per array entry.

```bash
git diff --cached | jev-code decide "Is this change safe to commit?" --choices yes,no && git commit -m "wip"
cat error.log | jev-code decide --true "this log shows a crash" --threshold 0.7 && ./page-oncall.sh
printf 'line one\nline two\nline three\n' | jev-code decide --score "relevance to the task" --lines
cat notes.md | jev-code decide --spec review.json
echo "some text" | jev-code decide "Is this spam?" --choices yes,no --json
```

## Extend in Rust

The CLI runs with built-in adapters (`jev-code ast list`). To add custom languages or custom tools, integrate `jev-core` in Rust:

- Register custom `AstAdapter` implementations with `AstRegistry::register()` or `Harness::register_ast()` between runs. Duplicate ids, extensions, or language names are rejected.
- Register custom `Tool` implementations with `Harness::register_tool()` between runs, providing fields, `ToolEffect`, and an async handler that honors `ToolContext` cancellation and path resolution.
- Supply a custom `DecisionProvider` for deterministic tests, an `authorize` callback for host permissions, a `verify` hook for post-finish checks, or `HarnessOptions::completion_threshold` for a probability completion gate.

See the [SDK guide](sdk.md#coding-harness) and [crates/jev-core/examples/harness.rs](../crates/jev-core/examples/harness.rs).

## Eval

Eval runs a fixed set of Python tasks (`guessing-game`, `file-io-script`, `multi-file-package`) defined under `eval/<task>/task.json` from a source checkout:

```bash
cargo run -p jev-code -- eval list
cargo run -p jev-code -- eval
cargo run -p jev-code -- eval guessing-game
cargo run -p jev-code -- eval --eval-out /path/to/records
cargo run -p jev-code -- eval compare .jev/eval/<before>.json .jev/eval/<after>.json
```

Each task runs in a fresh temporary workspace judged by a deterministic Rust checker built into `jev-core`. Task journals save under `.jev/eval/journals/<task>/` and summary records save to `.jev/eval/<timestamp>.json` (honoring `--eval-out` and `--search-width`). `eval list` and `eval compare` need no API key.

`eval` implies `--yes`: agent Bash commands and generated programs execute on your host without confirmation (with `TYPESAFE_API_KEY` stripped). Run inside a container or VM for isolation.

No Rust eval baseline has been published yet.

## Verify

From a source checkout, run the full check script or build and test with Cargo:

```bash
./script/check
cargo test --workspace --locked
cargo build --examples --locked
```

Integration tests verify file operations, diffs, loop guards, budgets, permissions, TUI rendering, replay, resume, language validation, and `decide` modes without calling live Jev.
