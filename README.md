<p align="center">
  <img src="assets/jev-code-logo.png" alt="Jev Code" width="220">
</p>

# jev-code

A Rust SDK and coding agent built on [Jev](https://typesafe.ai). You define the options. Jev picks one. Your code runs the effects.

The SDK provides typed decisions, routers and bounded tree building. The CLI uses these to build code and shell commands as syntax trees, then validate and run them.

## SDK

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

Set `TYPESAFE_API_KEY` when using `TypeSafeClient` directly. The workspace provides the `jev-sdk` and `jev-core` library crates; it is not published to npm. See the [SDK guide](docs/sdk.md) for using them from source. Runnable examples: [router](crates/jev-sdk/examples/router.rs), [dependency tree](crates/jev-sdk/examples/dependency_tree.rs).

## Install the CLI

```bash
curl -fsSL https://raw.githubusercontent.com/rhighs/jev-code/main/install.sh | bash
export PATH="$HOME/.local/bin:$PATH"
jev-code login
jev-code
```

macOS and Linux. Installs a native binary, so no Rust toolchain, Node.js or package manager is needed. Run the installer again to update.

To build from a source checkout, install the pinned Rust toolchain and run:

```bash
cargo install --path crates/jev-code
./script/check
cargo build --examples --locked
cargo test --workspace --locked
```

`./script/check` runs the comment ban, shellcheck, rustfmt, clippy, cargo-deny and workspace tests. It needs `ast-grep`, `shellcheck` and `cargo-deny` on `PATH`.

A [typesafe.ai](https://typesafe.ai) API key is required to run model decisions. Your API key is saved in `~/.config/jev-code/config.json` with mode 600. `TYPESAFE_API_KEY` overrides it.

## Agent skill

Install the usage instructions for your coding agent:

```bash
npx skills add rhighs/jev-code
```

This installs the skill, not the CLI or an API key.

## Use it

```bash
jev-code "write a number guessing game in game.py"
jev-code --print "write hello.py and run it"
jev-code --resume last
```

A recorded run building and running `hello.py`:

<p align="center">
  <img src="docs/media/session.gif" alt="Jev Code building and running hello.py" width="920">
</p>

Shell commands run on your machine. At the approval prompt, `y` allows once, `n` denies, and `a` allows that tool for the session. `--yes` skips confirmation.

Task text, decision state and relevant file excerpts are sent to TypeSafe’s hosted API. Review what you share before using private code. Runs are saved locally in `.jev/runs/`. Use `jev-code replay <run-id>` to replay one, or `--json --print` for JSON-line events.

## Decisions in the shell

`decide` reads stdin and returns a choice, probability or score. It does not run tools or write files.

```bash
printf '%s\n' 'ValueError: invalid input' | jev-code decide "Is this an error?" --choices yes,no
jev-code decide --score "explains why, not only what" < README.md
tail -n 500 app.log | jev-code decide --true "this line reports a failure" --lines --threshold 0.7
```

Choices exit with the selected label's zero-based index. `--true` exits 0 at or above the threshold, 1 below it. Failures exit 125. Oversized input is rejected unless you pass `--truncate`, which judges only the beginning.

## Limits

Jev has a 32k context. Larger tasks can exhaust the request budget before passing validation. Repair and alternative replay are currently Python-only. The recorded demo is not a reliability benchmark; the [September 18 eval](docs/guide.md#eval-results) failed all three tasks; newer behavior has not been re-evaluated here.

Built-in adapters cover Python, Bash, JavaScript, TypeScript, C, Rust, Go, Lua and Ruby, with different grammar coverage. File generation requires the language's validator on `PATH`. Installed JavaScript AST adapters and `--tools` JavaScript modules are not supported; library callers can register adapters and tools in Rust.

See the [CLI guide](docs/guide.md) for commands, adapters, journals and recorded eval results, or run `jev-code --help`.

## Project status

Experimental. This repository has no license yet; public access does not grant an open-source license. It is not published to npm. Report non-sensitive bugs through [GitHub issues](https://github.com/rhighs/jev-code/issues).
