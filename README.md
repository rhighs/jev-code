<p align="center">
  <img src="assets/jev-code-logo.png" alt="jev-code" width="160">
</p>

<p align="center">
  <b>jev-code</b><br>
  A Rust SDK and coding agent built on <a href="https://typesafe.ai">Jev</a>.<br>
  You define the options. Jev picks one. Your code runs the effects.
</p>

<p align="center">
  <a href="https://github.com/rhighs/jev-code/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/rhighs/jev-code/actions/workflows/ci.yml/badge.svg"></a>
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-blue"></a>
  <a href="Cargo.toml"><img alt="MSRV 1.93" src="https://img.shields.io/badge/MSRV-1.93-orange"></a>
  <a href="https://rhighs.github.io/jev-code/"><img alt="Site" src="https://img.shields.io/badge/site-rhighs.github.io%2Fjev--code-e23fb0"></a>
</p>

<p align="center">
  <a href="#install">Install</a> |
  <a href="#use-it">Interactive TUI</a> |
  <a href="#decisions-in-the-shell">Decisions</a> |
  <a href="#rust-sdk">Rust SDK</a> |
  <a href="docs/guide.md">CLI guide</a> |
  <a href="docs/sdk.md">SDK guide</a>
</p>

<p align="center">
  <img src="docs/media/session.gif" alt="jev-code building hello.py as a syntax tree, asking for approval, and running it" width="920">
</p>

## Why jev-code

- **Typed decisions, not free-form text.** Your code defines the choices, budgets, and side effects; Jev picks among finite options.
- **Syntax trees, validated before write.** Python, Bash, JavaScript, TypeScript, C, Rust, Go, Lua, and Ruby are built production by production and syntax-checked before touching disk.
- **Native Rust TUI.** Scrolling transcript, live AST preview pane, decision strip, and untruncated `y` / `n` / `a` approval cards in one standalone binary.
- **Shell decisions on stdin.** Pipe diffs, logs, or commits into `jev-code decide` for exit-coded choices, probabilities, and scores.
- **Local journals, replay, and resume.** Every run writes a JSONL journal under `.jev/runs/` for `jev-code replay` and `--resume`.

## Install

Install the native binary on macOS or Linux (no Rust toolchain, Node.js, or package manager needed):

```bash
curl -fsSL https://raw.githubusercontent.com/rhighs/jev-code/main/install.sh | bash
export PATH="$HOME/.local/bin:$PATH"
jev-code login
jev-code
```

Run the installer again to update. A [typesafe.ai](https://typesafe.ai) API key is required for live decisions; `jev-code login` saves it to `~/.config/jev-code/config.json` (mode 600), and `TYPESAFE_API_KEY` overrides it.

To build from a source checkout with the pinned Rust toolchain:

```bash
cargo install --path crates/jev-code
```

To install the agent usage skill:

```bash
npx skills add rhighs/jev-code
```

This installs the skill only, not the CLI or an API key.

## Use it

```bash
jev-code
jev-code "write a number guessing game in game.py"
jev-code --print "write hello.py and run it"
jev-code --resume last
jev-code replay <run-id>
```

Running `jev-code` in a terminal opens the interactive session with slash commands (`/help`, `/status`, `/files`, `/show`, `/trace`, `/permissions`, `/cancel`, `/exit`) and direct host commands (`!<cmd>`).

Shell commands require approval by default: `y` allows once, `n` denies, and `a` allows that tool for the session. `--yes` skips confirmation. Use `--json --print` for newline-delimited JSON events.

Task text, decision state, and relevant file excerpts are sent to TypeSafe's hosted API. Review what you share before using private code.

## Decisions in the shell

`decide` reads stdin and returns a choice, probability, or score without running tools or writing files.

<p align="center">
  <img src="docs/media/decide.gif" alt="jev-code decide classifying errors, filtering commit lines, and scoring notes" width="920">
</p>

```bash
echo 'ValueError: invalid input' | jev-code decide "Is this an error?" --choices yes,no
jev-code decide --true "this is a bug fix" --lines --threshold 0.6 < commits.txt
jev-code decide --score "explains why, not only what" < note.md
```

`--choices` exits with the selected label's zero-based index. `--true` exits `0` at or above `--threshold` and `1` below it. Any failure exits `125`. Oversized input is rejected unless `--truncate` is passed.

## Rust SDK

The workspace is split into four crates:

- `jev-sdk`: HTTP client, `DecisionSession`, `Router`, and bounded `Slot` / `run_tree` expansion.
- `jev-core`: coding harness, tools, language generators, journals, replay, and eval checkers.
- `jev-tui`: terminal UI renderer and approval widgets.
- `jev-code`: CLI binary.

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

Set `TYPESAFE_API_KEY` when using `TypeSafeClient` directly. See the [SDK guide](docs/sdk.md) for path dependencies, waves, custom tools, and custom AST adapters. Runnable examples: [router](crates/jev-sdk/examples/router.rs), [dependency tree](crates/jev-sdk/examples/dependency_tree.rs), [harness](crates/jev-core/examples/harness.rs).

## Verify

```bash
./script/check
```

`./script/check` runs the comment ban, `shellcheck`, `rustfmt`, `clippy -D warnings`, `cargo-deny`, and workspace tests (requires `ast-grep`, `shellcheck`, and `cargo-deny` on `PATH`).

## Limits

Experimental software. Jev has a 32k context window, and larger tasks can exhaust the request budget before passing validation. Runtime repair and alternative replay are Python-only. The demo above is not a reliability benchmark; the [September 18 eval](docs/guide.md#eval-results) failed all three tasks and newer behavior has not been re-evaluated here.

Built-in adapters cover Python, Bash, JavaScript, TypeScript, C, Rust, Go, Lua, and Ruby with varying grammar coverage. JavaScript and TypeScript validate in-process via `oxc_parser`; other languages require their toolchain validator on `PATH`. Installed JavaScript AST adapters and `--tools` JavaScript modules are not supported in the CLI; Rust callers can register custom adapters and tools via `jev-core`.

See the [CLI guide](docs/guide.md) for full command, adapter, journal, and eval details, or run `jev-code --help`.

## License

MIT licensed. See [LICENSE](LICENSE). Report non-sensitive bugs through [GitHub issues](https://github.com/rhighs/jev-code/issues).
