---
name: jev-code
description: Use the rhighs/jev-code Rust coding agent CLI, synth subcommand, and MCP/HTTP gateway for bounded syntax-tree code generation, multi-provider decision routing, interactive sessions, replay, and stdin classification. Load when installing, calling, or self-hosting jev-code.
---

# jev-code

`jev-code` ([github.com/rhighs/jev-code](https://github.com/rhighs/jev-code)) is an MIT-licensed Rust coding agent and AST synthesis tool built on typed decision models. Your code defines the options and executes every side effect; a decision model selects among finite choices at each step. This skill documents CLI, agent synthesis, and MCP/HTTP gateway usage. Install the binary and configure provider credentials separately.

## Install and providers

Install the native binary on macOS or Linux (arm64 and x64), or build from a source checkout:

```bash
curl -fsSL https://raw.githubusercontent.com/rhighs/jev-code/main/install.sh | bash
export PATH="$HOME/.local/bin:$PATH"
jev-code --version
jev-code ast list
jev-code providers
```

From a source checkout, install with `cargo install --path crates/jev-code`.

`jev-code` defaults to TypeSafe AI's Jev (`api.typesafe.ai`) and also supports OpenAI, Gemini, Cloudflare, and OpenAI-compatible decision backends via `--provider <id>` / `--model <id>` or `JEV_PROVIDER` / `JEV_MODEL`:

| Provider | Default model | Required environment variables |
| --- | --- | --- |
| `typesafe` | `jev-latest` | `TYPESAFE_API_KEY` (or `jev-code login`) |
| `openai` | `gpt-6-luna` | `OPENAI_API_KEY` |
| `gemini` | `gemini-decision-1` | `GEMINI_API_KEY` (or `GOOGLE_API_KEY`) |
| `cloudflare` | `@cf/cloudflare/clef` | `CLOUDFLARE_API_TOKEN`, `CLOUDFLARE_ACCOUNT_ID` |
| `openai-compat` | `gpt-4o-mini` | `OPENAI_COMPAT_BASE_URL` (optional `OPENAI_COMPAT_API_KEY`) |

`jev-code login` stores credentials in `~/.config/jev-code/config.json` (mode `600`). A project `.env` auto-loads only `TYPESAFE_API_KEY`, `TYPESAFE_DEFAULT_MODEL`, `NO_COLOR`, `JEV_PROVIDER`, `JEV_MODEL`, `OPENAI_API_KEY`, `GEMINI_API_KEY`, `GOOGLE_API_KEY`, `CLOUDFLARE_API_TOKEN`, `CLOUDFLARE_ACCOUNT_ID`, and `OPENAI_COMPAT_API_KEY`. Custom `*_BASE_URL` overrides work only as process environment variables.

## Synthesize code from an agent (`jev-code synth`)

Use `jev-code synth` from Claude Code, Codex, Plasma, Antigravity, or scripts to generate compiler-verified AST code non-interactively without starting a TUI:

```bash
jev-code synth --lang ts --json "parse ISO-8601 dates and reject invalid strings"
jev-code synth --file src/util.py --context "def slugify(text: str) -> str" --json "implement slugify"
jev-code synth --file src/util.py --context-file types.py --json "implement slugify"
jev-code synth --provider openai --model gpt-6-luna --file script.sh --write "print disk usage sorted by size"
```

By default, `jev-code synth` writes nothing to disk and returns the validated source code (or a single JSON object with `--json`: `{ ok, language, validator, path?, written, code, requests, decisions, elapsedMs }`). Pass `--write` with `--file <path>` to write atomically inside `--workspace`, or pass `-` (or pipe stdin) to read the prompt from stdin.

Built-in adapters listed by `jev-code ast list` cover Python, JavaScript, TypeScript, Bash, C, Rust, Go, Lua, and Ruby. JavaScript and TypeScript validate in-process via `oxc_parser` with no external tool. Other languages require their validator on `PATH`: `python3` (3.9+), `bash -n`, `gcc` or `clang`, `rustc`, `go vet`, `luac` or `lua`, and `ruby -c`.

## Decide over stdin (`jev-code decide`)

`jev-code decide` evaluates stdin without running tools or writing files:

```bash
echo 'ValueError: invalid input' | jev-code decide "Is this an error?" --choices yes,no
jev-code decide --true "this is a bug fix" --lines --threshold 0.6 < commits.txt
jev-code decide --score "explains root cause" < note.md
```

`--choices` exits with the zero-based label index (2 to 100 unique labels). `--true` exits `0` at or above `--threshold` (default `0.5`) and `1` below. `--score` and `--spec <file.json>` exit `0`. Any error (missing key, invalid arguments, oversized stdin without `--truncate`) exits `125`.

## MCP and HTTP gateway

Run `jev-code mcp` to expose the MCP JSON-RPC 2.0 server over stdio for local agent clients, or run `jev-code serve` (or the Docker image `ghcr.io/rhighs/jev-code:<version>`) for a hosted REST and Streamable HTTP MCP gateway:

```bash
jev-code mcp
JEV_GATEWAY_TOKEN=secret jev-code serve
jev-code probe
```

- MCP tools (both stdio `jev-code mcp` and `POST /mcp`): `jev_decide`, `jev_synth`, `jev_ast_list`, `jev_providers_list`, and `jev_run`. Both `jev_run` and `write: true` in `jev_synth` require `--allow-run` or `JEV_ALLOW_RUN=1`.
- HTTP endpoints on `jev-code serve` (default `127.0.0.1:8787`): unauthenticated `GET /healthz` and `GET /readyz`; Bearer-protected `GET /v1/ast`, `GET /v1/providers`, `POST /v1/decide`, `POST /v1/synth`, `POST /v1/run`, and `POST /mcp`.
- Requests to `/v1/*` and `/mcp` send `Authorization: Bearer <JEV_GATEWAY_TOKEN>` when a gateway token is configured and may pass per-request `provider` and `model` fields.

## Interactive sessions and replay

```bash
jev-code --help
jev-code --print "write hello.py and run it"
jev-code --json --print "write hello.py and run it"
jev-code --resume last
jev-code replay <run-id>
```

Interactive runs open a terminal UI with slash commands (`/help`, `/status`, `/plan`, `/history`, `/files`, `/show`, `/trace`, `/clear`, `/cancel`, `/permissions`, `/paste`, `/exit`) and host shell commands (`!<cmd>`). Shell commands prompt for approval by default (`y` once, `n` or `Esc` deny, `a` tool for session). Every run journals to `.jev/runs/<run-id>.jsonl` unless `--no-journal` is passed.

## Source checkout

Eval tasks live in `eval/<task>/task.json` and run from a source checkout:

```bash
cargo run -p jev-code -- eval list
cargo run -p jev-code -- eval guessing-game
cargo run -p jev-code -- eval compare .jev/eval/<before>.json .jev/eval/<after>.json
./script/check
```

## Boundaries

### Always

- Use the canonical repository (`github.com/rhighs/jev-code`); check `jev-code --version`, `jev-code ast list`, and `jev-code providers` after install.
- Prefer read-only `jev-code synth --json` or `jev_synth` first and inspect generated code before passing `--write`.
- Handle exit code `125` separately from valid `--choices` indices and `--true` statuses when scripting `jev-code decide`.
- Verify generated code with compilers and tests; treat generated output as untrusted until checked.

### Ask first

- Configuring or spending a paid provider API key (`TYPESAFE_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY`, `CLOUDFLARE_API_TOKEN`) or running live paid requests.
- Passing `--yes`, `--allow-outside`, `--write`, enabling `JEV_ALLOW_RUN`, or running `eval` (which implies `--yes` and executes generated programs on the host).
- Sending private source code or logs to an external decision provider API.

### Never

- Commit API keys or `JEV_GATEWAY_TOKEN` values, or print them into code, logs, or shared transcripts.
- Expose `jev-code serve` beyond loopback without `JEV_GATEWAY_TOKEN` and network-level TLS/access controls.
- Treat a model decision as user permission to run shell commands or mutate files.
- Claim benchmark pass rates from demo recordings (Rust eval status is `result: not measured`).
