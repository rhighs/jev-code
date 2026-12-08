---
name: jev-code
description: Use the rhighs/jev-code Rust CLI and SDK for typed Jev decisions, routing, bounded syntax-tree code generation, and stdin classification. Load when installing, running, or integrating jev-code.
---

# jev-code

`jev-code` ([github.com/rhighs/jev-code](https://github.com/rhighs/jev-code)) is an MIT-licensed Rust coding agent CLI and SDK (`jev-sdk`, `jev-core`) built on TypeSafe AI's hosted Jev decision model (`api.typesafe.ai/v1/systemone`). Your code defines the choices and executes every side effect; Jev selects among finite options. This skill provides usage instructions; install the CLI and configure credentials separately.

## Install and auth

Install the native binary on macOS or Linux (arm64 and x64), or build from a source checkout:

```bash
curl -fsSL https://raw.githubusercontent.com/rhighs/jev-code/main/install.sh | bash
export PATH="$HOME/.local/bin:$PATH"
jev-code --version
jev-code ast list
```

From a source checkout, install with `cargo install --path crates/jev-code`.

Live decisions require a `typesafe.ai` API key. Run `jev-code login` to store it in `~/.config/jev-code/config.json` (mode `600`), or set `TYPESAFE_API_KEY`. A project `.env` auto-loads only `TYPESAFE_API_KEY`, `TYPESAFE_DEFAULT_MODEL`, and `NO_COLOR`; `TYPESAFE_BASE_URL` works as a process environment variable.

## CLI

```bash
jev-code --help
jev-code --print "write hello.py and run it"
jev-code --json --print "write hello.py and run it"
jev-code --resume last
jev-code replay <run-id>
```

Interactive runs open a terminal UI with slash commands (`/help`, `/status`, `/plan`, `/history`, `/files`, `/show`, `/trace`, `/clear`, `/cancel`, `/permissions`, `/paste`, `/exit`) and host shell commands (`!<cmd>`). Shell commands prompt for approval by default (`y` once, `n` or `Esc` deny, `a` tool for session). Every run journals to `.jev/runs/<run-id>.jsonl` unless `--no-journal` is passed.

Built-in adapters listed by `jev-code ast list` cover Python, JavaScript, TypeScript, C, Rust, Go, Lua, and Ruby, alongside Bash command trees. JavaScript and TypeScript validate in-process via `oxc_parser` with no external tool. Other languages require their validator on `PATH`: `python3` (3.9+), `bash -n`, `gcc` or `clang`, `rustc`, `go vet`, `luac` or `lua`, and `ruby -c`.

`jev-code decide` evaluates stdin without running tools or writing files:

```bash
echo 'ValueError: invalid input' | jev-code decide "Is this an error?" --choices yes,no
jev-code decide --true "this is a bug fix" --lines --threshold 0.6 < commits.txt
jev-code decide --score "explains root cause" < note.md
```

`--choices` exits with the zero-based label index (2 to 100 unique labels). `--true` exits `0` at or above `--threshold` (default `0.5`) and `1` below. `--score` and `--spec <file.json>` exit `0`. Any error (missing key, invalid arguments, oversized stdin without `--truncate`) exits `125`.

## Rust SDK

Add path dependencies on `crates/jev-sdk` and (optionally) `crates/jev-core` from a checkout. See [docs/sdk.md](https://github.com/rhighs/jev-code/blob/main/docs/sdk.md) for full examples.

- `jev-sdk`: `TypeSafeClient`, `DecisionSession` (`choose`, `probability`, `score`, `choose_many`, `choose_wave`, `fork`), `Router` / `Route<T>`, and formal trees (`Slot<T>`, `complete`, `branch`, `run_tree`).
- `jev-core`: `Harness`, `HarnessOptions`, built-in tools, JSONL journals, and AST adapters. Extend in Rust with `Harness::register_tool()`, `Harness::register_ast()`, and `AstRegistry::register()`.

Set `TYPESAFE_API_KEY` before constructing `TypeSafeClient`. Route values are data; validate and authorize actions in application code before running effects.

## Source checkout

Eval tasks live in `eval/<task>/task.json` and run from a source checkout:

```bash
cargo run -p jev-code -- eval list
cargo run -p jev-code -- eval guessing-game
cargo run -p jev-code -- eval compare .jev/eval/<before>.json .jev/eval/<after>.json
./script/check
cargo build --examples --locked
```

## Boundaries

### Always

- Use the canonical repository (`github.com/rhighs/jev-code`); check `jev-code --version` and `jev-code ast list` after install.
- Use `jev_sdk::testing::ScriptedProvider` or a deterministic `DecisionProvider` in tests before making live API calls.
- Handle exit code `125` separately from valid `--choices` indices and `--true` statuses when scripting `jev-code decide`.
- Set explicit limits, deadlines, and cancellation (`RunResourceOptions`) on SDK sessions.
- Verify generated code with compilers and tests; treat generated output as untrusted until checked.

### Ask first

- Configuring or spending a paid `typesafe.ai` API key (`jev-code login`, `TYPESAFE_API_KEY`, or live runs).
- Passing `--yes`, `--allow-outside`, or running `eval` (which implies `--yes` and executes generated programs on the host).
- Sending private source code or logs to TypeSafe AI's hosted API (`https://api.typesafe.ai`).

### Never

- Commit API keys or print them into code, logs, or shared transcripts.
- Treat a Jev decision as user permission to run shell commands or mutate files.
- Claim benchmark pass rates from demo recordings (Rust eval status is `result: not measured`).
