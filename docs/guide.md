# Jev Code guide

`jev-code` is a Rust coding agent, syntax-tree code synthesizer, and decision gateway built on typed decision models. Tools, authorization, workspace policy, journals, and execution run locally in Rust. The decision model selects among supplied options rather than emitting free-form code text; verify generated code with compiler checks, tests, and observed output.

## Install and run

Prebuilt binaries support macOS and Linux (arm64 and x64) and require Bash. Python generation requires Python 3.9+ (`python3` on `PATH`). Source builds require the Rust toolchain pinned in `rust-toolchain.toml`.

```bash
curl -fsSL https://raw.githubusercontent.com/rhighs/jev-code/main/install.sh | bash
export PATH="$HOME/.local/bin:$PATH"
jev-code login
```

The installer verifies the release SHA-256 checksum. Re-run to update, or build from source with `cargo install --path crates/jev-code`. To uninstall, remove `~/.local/bin/jev-code`, `~/.local/share/jev-code`, `~/.config/jev-code`, and any project `.jev/` directory.

### Providers and credentials

`jev-code` supports five decision backends. TypeSafe AI (`typesafe`) is the default. Select a backend with `--provider <id>` and `--model <id>`, with `JEV_PROVIDER` and `JEV_MODEL`, or by setting `defaultProvider` in `~/.config/jev-code/config.json`. Run `jev-code providers` to inspect all backends and whether credentials are configured.

| Provider | Aliases | Default model | Default base URL | Credential env vars |
| --- | --- | --- | --- | --- |
| `typesafe` | `jev`, `systemone` | `jev-latest` | `https://api.typesafe.ai` | `TYPESAFE_API_KEY` |
| `openai` | `luna`, `gpt-6-luna` | `gpt-6-luna` | `https://api.openai.com` | `OPENAI_API_KEY` |
| `gemini` | `google`, `gemini-decision-1` | `gemini-decision-1` | `https://generativelanguage.googleapis.com` | `GEMINI_API_KEY` or `GOOGLE_API_KEY` |
| `cloudflare` | `cf`, `clef`, `workers-ai` | `@cf/cloudflare/clef` | `https://api.cloudflare.com` | `CLOUDFLARE_API_TOKEN`, `CLOUDFLARE_ACCOUNT_ID` |
| `openai-compat` | `compat`, `local`, `vllm`, `openrouter` | `gpt-6.2-sol` | `http://127.0.0.1:8000` | `OPENAI_COMPAT_BASE_URL` (optional `OPENAI_COMPAT_API_KEY`) |

Each provider also accepts per-provider model and base URL environment variables (`TYPESAFE_DEFAULT_MODEL`, `TYPESAFE_BASE_URL`, `OPENAI_MODEL`, `OPENAI_BASE_URL`, `GEMINI_MODEL`, `GEMINI_BASE_URL`, `CLOUDFLARE_MODEL`, `CLOUDFLARE_BASE_URL`, `OPENAI_COMPAT_MODEL`, `OPENAI_COMPAT_BASE_URL`).

Your first interactive run prompts for a [typesafe.ai](https://typesafe.ai) API key and saves it to `~/.config/jev-code/config.json` with mode `600` (honoring `JEV_CODE_CONFIG_DIR` and `XDG_CONFIG_HOME`). `jev-code login` updates the saved key and `jev-code logout` removes it. `config.json` also accepts a `providers` object keyed by provider id (`apiKey`, `baseUrl`, `model`, `accountId`) and a `defaultProvider` string.

Non-interactive commands (`--print`, `synth`, `decide`, `eval`) fail when the selected provider has no credentials. A project `.env` auto-loads only `TYPESAFE_API_KEY`, `TYPESAFE_DEFAULT_MODEL`, `NO_COLOR`, `JEV_PROVIDER`, `JEV_MODEL`, `OPENAI_API_KEY`, `GEMINI_API_KEY`, `GOOGLE_API_KEY`, `CLOUDFLARE_API_TOKEN`, `CLOUDFLARE_ACCOUNT_ID`, and `OPENAI_COMPAT_API_KEY`. Process environment variables override `config.json`, and custom `*_BASE_URL` overrides are ignored in `.env`.

### Invocation and permissions

```bash
jev-code
jev-code --inline
jev-code --provider openai --model gpt-6-luna --workspace /path/to/project "Create a Python CLI and test it"
jev-code --print --yes --workspace /path/to/project --prompt-file task.md
```

Running `jev-code` in a terminal starts a fullscreen interactive session; `--inline` renders in normal terminal scrollback instead. A positional task runs immediately and keeps the session open. Passing `--print` (`-p`), `--json`, `--prompt-file`, or piped stdin selects one-shot mode unless `--interactive` is set (`--interactive` requires a TTY on stdin and stderr and cannot be combined with `--print`, `--prompt-file -`, or `--resume`).

Shell commands prompt for confirmation by default; pass `--confirm-writes` to confirm file edits too, or `--yes` for unattended execution. Declined calls never run and return their denial to the model, and reading tasks from stdin requires `--prompt-file -`. File tools resolve symlinks and reject paths outside `--workspace` unless `--allow-outside` is set. Bash commands execute directly on your host with no OS sandbox, stripping provider credential environment variables (`TYPESAFE_API_KEY`, `JEV_GENERATION_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY`, `GOOGLE_API_KEY`, `CLOUDFLARE_API_TOKEN`, `OPENAI_COMPAT_API_KEY`); use a container or VM for shell isolation.

## Interactive session

The terminal UI renders on stderr (keeping stdout clean) in fullscreen mode by default, or in terminal scrollback with `--inline`. Scroll fullscreen transcripts with `PageUp`, `PageDown`, `Home`, and `End`, and press `Ctrl-O` to expand or collapse truncated outputs and diffs. Typing while a run is active queues an update applied at the next turn boundary, and `retry` or `try again` re-runs the previous objective. Conversation state and up to 20 history entries stay in memory for the current process only.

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
| `!<command>` | Run a host Bash command immediately and share its output on the next task. |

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

Run `jev-code --help` for all flags. Defaults cap runs at 50 turns (`--max-turns`), 512 decision requests (`--max-requests`), 256 AST/grid steps per field (`--max-steps`, 96 for Bash), 5 minutes wall-clock (`--timeout-ms 300000`), concurrency 4 (`--concurrency`, max 16), and search width 1 (`--search-width`, max 8 candidate bodies per Python helper unit, scored on a 4-level rubric). Bash commands default to a 30-second timeout (max 10 minutes).

Over-budget requests compact history and context; three consecutive over-budget action decisions end as `limited`. Loop guards block repeated identical reads, force a shell run after two consecutive writes to the same paths, and stop after three rejected `finish` checks without a write. When a shell command fails after a Python write, `jev-code` traces the failing line back to the generating decision, replays near-tie runner-up alternatives or regenerates the unit (up to two repair cycles per target), and re-runs the command; non-Python runtime failures return their output to the next turn without automatic repair. Exit codes: `completed` (`0`), `cancelled` (`130`), and `blocked`, `limited`, or `error` (`1`).

## Agent synthesis (`synth`)

`jev-code synth` runs single-artifact AST synthesis non-interactively with no TUI so calling LLM agents (Claude Code, Codex, Plasma, Antigravity) or build scripts can request compiler-verified code and inspect the result before writing.

```bash
jev-code synth --lang ts --json "return true when an email string contains @"
jev-code synth --file src/report.py --context "def summarize(rows: list[str]) -> int" --json "count non-empty rows"
jev-code synth --provider gemini --file scripts/check.sh --write "exit 1 if README.md is missing"
```

| Flag | Behavior |
| --- | --- |
| `--lang <id>` | Target adapter (`python`, `javascript`, `typescript`, `bash`, `c`, `rust`, `go`, `lua`, `ruby` and common aliases). Inferred from `--file` or prompt when omitted. |
| `--file <path>` | Target path inside `--workspace`. Required when `--write` is passed. |
| `--context <text>` | Extra types, signatures, or surrounding context included in the synthesis state. |
| `--context-file <path>` | Read UTF-8 context from a file (combined with `--context` if both are set). |
| `--write` | Atomically write validated code to `--file` inside `--workspace`. Disabled by default. |
| `--json` | Emit one JSON object: `{ ok, language, validator, path?, written, code, requests, decisions, elapsedMs }`. |
| `--provider`, `--model` | Override the configured decision provider and model. |

`synth` defaults to 256 max requests, 256 max steps, 120,000 ms timeout, concurrency 4, and search width 1, and honors `--workspace` and `--allow-outside` when `--write` is set. Without `--json`, it prints the validated code to stdout.

## HTTP and MCP gateway

`jev-code` exposes the same core decision, synthesis, and adapter registry over two server surfaces:

- `jev-code mcp`: MCP JSON-RPC 2.0 server over stdio for local agent hosts.
- `jev-code serve`: HTTP REST and Streamable HTTP MCP gateway (axum).
- `jev-code probe`: readiness probe against the local gateway (exits `0` when `/readyz` returns `200`).

```bash
jev-code mcp
JEV_GATEWAY_TOKEN="$(openssl rand -hex 32)" jev-code serve
jev-code probe
```

### Gateway configuration

| Environment variable | Default | Purpose |
| --- | --- | --- |
| `JEV_LISTEN_ADDRESS` | `127.0.0.1` (`0.0.0.0` in Docker) | Bind address for `jev-code serve`. |
| `JEV_LISTEN_PORT` | `8787` | Listen port for `jev-code serve` and target port for `jev-code probe`. |
| `JEV_WORKSPACE` | Current directory (`/workspace` in Docker) | Workspace root for writes and optional agent runs. |
| `JEV_GATEWAY_TOKEN` | Unset | When set, requires `Authorization: Bearer <token>` on `/v1/*` and `/mcp` (constant-time check; rejects missing or invalid tokens with `401`). |
| `JEV_ALLOW_RUN` | Disabled | Set to `1` (or pass `--allow-run`) to enable `POST /v1/run`, `jev_run`, and `write: true` in `jev_synth`. |

### HTTP endpoints

| Method and path | Auth | Purpose |
| --- | --- | --- |
| `GET /healthz` | None | Liveness probe. |
| `GET /readyz` | None | Readiness probe used by `jev-code probe`. |
| `GET /v1/ast` | Bearer | List built-in AST adapters, extensions, and validators. |
| `GET /v1/providers` | Bearer | List providers, default models, credential env vars, and configured status. |
| `POST /v1/decide` | Bearer | Run choice, boolean (`true`), rubric (`score`), or `spec` decisions. Accepts optional `provider` and `model`. |
| `POST /v1/synth` | Bearer | Run compiler-verified AST synthesis. Accepts optional `provider` and `model`. |
| `POST /v1/run` | Bearer | Run the full agent loop inside `JEV_WORKSPACE` (only when `JEV_ALLOW_RUN` is enabled). |
| `POST /mcp` | Bearer | Streamable HTTP MCP JSON-RPC 2.0 endpoint. |

### MCP tools

Both `jev-code mcp` (stdio) and `POST /mcp` (Streamable HTTP) expose:

- `jev_decide`: evaluate choices, boolean truth, rubric score, or multi-question spec over supplied input.
- `jev_synth`: synthesize compiler-verified AST code across all nine adapters (read-only unless `write: true` is passed with `--allow-run` or `JEV_ALLOW_RUN=1` and a configured workspace).
- `jev_ast_list`: list built-in AST adapters and validators.
- `jev_providers_list`: list decision providers and configured status.
- `jev_run`: run an agent task in the configured workspace when `--allow-run` or `JEV_ALLOW_RUN=1` is set.

## Self-hosting with Docker

Published multi-arch images (`linux/amd64`, `linux/arm64`) are pushed to `ghcr.io/rhighs/jev-code:<version>` on `v*` release tags. The container runs as non-root `65532:65532` on Alpine 3.21 with `ca-certificates`, `python3`, `bash`, and in-process `oxc_parser` (so Python, JavaScript, TypeScript, and Bash validate out of the box), and defines a `HEALTHCHECK` using `/usr/local/bin/jev-code probe`.

Run locally with `compose.yml`:

```bash
export JEV_GATEWAY_TOKEN="$(openssl rand -hex 32)"
export TYPESAFE_API_KEY="your-key"
docker compose up -d --build
curl -fsS -H "Authorization: Bearer $JEV_GATEWAY_TOKEN" http://127.0.0.1:8787/v1/providers
```

`compose.yml` binds loopback `127.0.0.1:${JEV_PORT:-8787}:8787`, mounts a writable named volume at `/workspace`, sets `read_only: true`, mounts `/tmp` as `tmpfs`, drops all Linux capabilities (`cap_drop: [ALL]`), and enables `no-new-privileges:true`. Pass `JEV_PROVIDER`, `JEV_MODEL`, `JEV_ALLOW_RUN`, and provider API keys (`TYPESAFE_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY`, `CLOUDFLARE_API_TOKEN`, `CLOUDFLARE_ACCOUNT_ID`, `OPENAI_COMPAT_API_KEY`, `OPENAI_COMPAT_BASE_URL`) through your environment. Verify a local container build end to end with `bash script/image-smoke.sh`.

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

`jev-code decide` evaluates stdin with the selected decision provider and exits with a scriptable status. It runs no tools, writes no files, and never starts the TUI. Oversized stdin exits `125` unless `--truncate` is passed.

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

Each task runs in a fresh temporary workspace judged by a deterministic built-in checker. Journals save under `.jev/eval/journals/<task>/` and summary records under `.jev/eval/<timestamp>.json` (override with `--eval-out`). `eval list` and `eval compare` need no API key. `eval` implies `--yes` and runs generated code on your host (with provider credential env vars stripped); use a container or VM for isolation. No Rust eval baseline has been published yet.

## Verify

Run `./script/check` from a source checkout to execute comment checks, shell lint, formatting, clippy, dependency checks, and offline integration tests covering file operations, diffs, loop guards, budgets, permissions, TUI rendering, replay, resume, language validation, multi-provider routing, `synth`, `decide`, HTTP gateway, and MCP parity without calling live APIs.
