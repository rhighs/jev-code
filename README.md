<p align="center">
  <img src="assets/jev-code-logo.png" alt="jev-code" width="156">
</p>

<p align="center">
  <b>A Rust coding agent CLI and SDK built on TypeSafe AI's Jev decision model.</b><br>
  Your code supplies the choices, syntax rules, and effects; Jev selects one option at each step.
</p>

<p align="center">
  <a href="#install">Install</a> |
  <a href="#quickstart">Quickstart</a> |
  <a href="#decisions-in-the-shell">Decide</a> |
  <a href="#rust-sdk">Rust SDK</a> |
  <a href="docs/guide.md">CLI guide</a> |
  <a href="docs/sdk.md">SDK guide</a> |
  <a href="https://rhighs.github.io/jev-code/">Site</a>
  <br>
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-e23fb0.svg"></a>
</p>

Jev and `jev-code` are separate projects:

- **Jev** is TypeSafe AI's proprietary hosted decision-only model at `api.typesafe.ai/v1/systemone`. TypeSafe AI operates the service and requires an API key.
- **`jev-code`** ([github.com/rhighs/jev-code](https://github.com/rhighs/jev-code)) is our MIT-licensed Rust coding agent and library workspace (`jev-sdk` and `jev-core`). It turns coding and shell classification into chains of finite picks against Jev.

<p align="center">
  <img src="docs/media/session.gif" alt="Interactive jev-code session building hello.py as a syntax tree, asking for approval, and running it" width="920">
</p>

<p align="center">
  <sub>Recorded from a live interactive run on the Rust binary (<code>run e434ea67-d441-4488-b53f-f3af427b4d82</code>).</sub>
</p>

## Install

Install the native binary on macOS or Linux (arm64 and x64):

```bash
curl -fsSL https://raw.githubusercontent.com/rhighs/jev-code/main/install.sh | bash
export PATH="$HOME/.local/bin:$PATH"
```

Re-run the installer script to update. Python 3.9+ on `PATH` is required for Python syntax-tree generation. Live decisions require a [typesafe.ai](https://typesafe.ai) API key: `jev-code login` saves it to `~/.config/jev-code/config.json` (mode `600`), or set `TYPESAFE_API_KEY` in your environment or project `.env`.

To build from a source checkout:

```bash
cargo install --path crates/jev-code
```

To add the portable agent usage skill to your coding agent (instructions only; install the CLI and API key separately):

```bash
npx skills add rhighs/jev-code
```

To uninstall, remove `~/.local/bin/jev-code`, `~/.local/share/jev-code`, `~/.config/jev-code`, and any project `.jev/` directory.

## Agent setup prompt

Paste this into any coding agent with shell access:

```text
Install and verify jev-code on this machine:

1. Run `curl -fsSL https://raw.githubusercontent.com/rhighs/jev-code/main/install.sh | bash` and ensure `~/.local/bin` is on `PATH`.
2. Inspect `jev-code --help` and subcommand help. Ask me before configuring a paid TypeSafe API key via `jev-code login` or `TYPESAFE_API_KEY`.
3. Verify the installation with `jev-code --version` and `jev-code ast list`, then report the installed version and whether Python 3.9+ is available on `PATH`.
```

## Features

- Typed routing and formal trees in [`jev-sdk`](crates/jev-sdk): `DecisionSession`, `Router`, and bounded `Slot` expansion with shared request budgets, concurrency caps, and cancellation. See [docs/sdk.md](docs/sdk.md).
- Syntax-tree code generation in [`jev-core`](crates/jev-core): Python, Bash, JavaScript, TypeScript, C, Rust, Go, Lua, and Ruby are assembled production by production and validated before touching disk.
- Interactive terminal session and plain runner: scrolling transcript, live generation pane, 12 slash commands, single-key tool approvals, and `--print` / `--json` modes in one native binary.
- Shell decisions on stdin: `jev-code decide` classifies piped diffs, logs, or lines and returns exit codes for shell scripts without running tools or writing files.
- Local JSONL journals: every run writes `.jev/runs/<run-id>.jsonl` for `jev-code replay` and `jev-code --resume`. See [docs/guide.md](docs/guide.md).

## Quickstart

```bash
jev-code login
jev-code
jev-code --print "write hello.py and run it"
jev-code --resume last
jev-code replay <run-id>
```

Running `jev-code` in a terminal opens an interactive session with slash commands (`/help`, `/status`, `/files`, `/show`, `/trace`, `/permissions`, `/cancel`, `/exit`) and host shell shortcuts (`!<cmd>`). Shell commands prompt for confirmation by default (`y` allows once, `n` or `Esc` denies, `a` allows that tool for the session); pass `--yes` for unattended runs, `--confirm-writes` to approve file edits too, or `--json --print` for newline-delimited JSON events.

### Decisions in the shell

`jev-code decide` evaluates stdin with one Jev decision and exits with a shell-scriptable status.

<p align="center">
  <img src="docs/media/decide.gif" alt="jev-code decide classifying errors, filtering commit lines, and scoring notes" width="920">
</p>

```bash
echo 'ValueError: invalid input' | jev-code decide "Is this an error?" --choices yes,no
jev-code decide --true "this is a bug fix" --lines --threshold 0.6 < commits.txt
jev-code decide --score "explains why, including root cause" < note.md
```

`--choices` exits with the zero-based index of the chosen label, `--true` exits `0` at or above `--threshold` (default `0.5`) and `1` below it, `--score` and `--spec` exit `0`, and any failure (missing key, invalid arguments, oversized stdin without `--truncate`) exits `125`.

## Rust SDK

Add path dependencies on `crates/jev-sdk` (and `crates/jev-core` for the coding harness) from a checkout, and set `TYPESAFE_API_KEY` when constructing `TypeSafeClient`:

```rust
use std::sync::Arc;

use jev_sdk::{
    ClientConfig, DecisionSession, JsonObject, Route, Router, SessionOptions, TypeSafeClient,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let router = Router::new(
        [
            (
                "inspect".to_owned(),
                Route {
                    description: "Read state".to_owned(),
                    value: "read",
                },
            ),
            (
                "modify".to_owned(),
                Route {
                    description: "Change state".to_owned(),
                    value: "write",
                },
            ),
        ]
        .into_iter()
        .collect(),
    )?;
    let session = DecisionSession::new(
        Arc::new(TypeSafeClient::new(ClientConfig::default())?),
        SessionOptions::default(),
    );
    let state: JsonObject = [("request".to_owned(), "Show the current status".into())]
        .into_iter()
        .collect();
    let selected = router
        .select(&session, &state, "Choose the application route.")
        .await?;
    println!("{} {}", selected.key, selected.value);
    Ok(())
}
```

See [docs/sdk.md](docs/sdk.md) for waves, formal trees, custom tools, and custom AST adapters. Runnable examples: [quickstart](crates/jev-sdk/examples/quickstart.rs), [decisions](crates/jev-sdk/examples/decisions.rs), [router](crates/jev-sdk/examples/router.rs), [dependency tree](crates/jev-sdk/examples/dependency_tree.rs), and [harness](crates/jev-core/examples/harness.rs).

## Limits

- Jev has a 32k context window and selects from short candidate lists. Small tasks finish; larger tasks can exhaust request or turn budgets before passing validation.
- Runtime repair and alternative replay apply to Python only. Other languages report validation or shell errors back to the next turn.
- Eval on the Rust codebase has not run yet (result: not measured). An earlier 2026-09-18 run on the retired TypeScript codebase failed all three tasks; treat the recordings above as usage examples until a Rust eval runs.
- Pre-1.0 crate APIs, CLI flags, and journal fields can change between releases.
- JavaScript and TypeScript validate in-process via `oxc_parser`. Python (`python3` 3.9+), Bash (`bash -n`), C (`gcc` or `clang`), Rust (`rustc`), Go (`go vet`), Lua (`luac` or `lua`), and Ruby (`ruby -c`) require their validator on `PATH`.

## Data and privacy

- `jev-code` sends task text, run state, candidate lists, and relevant file excerpts to TypeSafe's hosted API (`https://api.typesafe.ai`, overridable via the process environment variable `TYPESAFE_BASE_URL`). Review TypeSafe's terms before using `jev-code` on private code.
- Each run writes a local journal to `.jev/runs/<run-id>.jsonl` containing tool arguments and command output. Pass `--no-journal` to disable persistence.
- `jev-code login` stores your API key in `~/.config/jev-code/config.json` at mode `600`. Spawned child processes strip `TYPESAFE_API_KEY` and `JEV_GENERATION_API_KEY` from their environment.
- Shell commands run directly on your host without an OS sandbox and ask for confirmation unless you pass `--yes`. Run inside a container or VM when you need shell isolation.
- The source contains no analytics or telemetry.
- No `SECURITY.md` or private vulnerability channel exists yet. Report non-sensitive bugs in [GitHub issues](https://github.com/rhighs/jev-code/issues).

## Name and license

The canonical repository is [github.com/rhighs/jev-code](https://github.com/rhighs/jev-code). Unrelated repositories and an unscoped npm package share the name `jev-code`; we do not publish to npm.

Full docs live in [docs/guide.md](docs/guide.md) and [docs/sdk.md](docs/sdk.md).

MIT licensed. See [LICENSE](LICENSE).
