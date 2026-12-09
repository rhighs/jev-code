<p align="center"><img src="assets/jev-code-logo.png" alt="jev-code" width="148"></p>

<p align="center">
  <b>jev-code</b><br>
  A Rust coding agent and SDK built on <a href="https://typesafe.ai">Jev</a>.<br>
  Your code defines the options and runs the effects. Jev picks one at each step.
</p>

<p align="center">
  <a href="#install">Install</a> | <a href="#quickstart">Quickstart</a> | <a href="docs/guide.md">CLI guide</a> | <a href="docs/sdk.md">SDK guide</a> | <a href="https://rhighs.github.io/jev-code/">Site</a><br>
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-e23fb0.svg"></a>
</p>

<p align="center"><img src="docs/media/session.gif" alt="jev-code interactive session" width="920"></p>

## Features

- **Syntax-tree generation.** Builds code across Python, Bash, JS, TS, C, Rust, Go, Lua, and Ruby and checks it before writing to disk.
- **Terminal UI and plain runner.** Fullscreen or `--inline` TUI with live generation preview, single-key approvals, and `--print` / `--json` output.
- **Shell decisions.** `jev-code decide` classifies piped diffs, logs, or lines with scriptable exit codes and no side effects.
- **Rust SDK.** Typed decisions, routers, and bounded tree expansion in `jev-sdk` and `jev-core`.
- **Local journals.** Runs log to `.jev/runs/` for `replay` and `--resume`.

## Install

macOS and Linux (arm64, x64):

```bash
curl -fsSL https://raw.githubusercontent.com/rhighs/jev-code/main/install.sh | bash
export PATH="$HOME/.local/bin:$PATH"
```

Re-run to update, or build from source with `cargo install --path crates/jev-code`. Requires a [typesafe.ai](https://typesafe.ai) API key (`jev-code login` or `TYPESAFE_API_KEY`).

Agent skill: `npx skills add rhighs/jev-code`

## Quickstart

```bash
jev-code login
jev-code
jev-code --print "write hello.py and run it"
jev-code --resume last
jev-code replay <run-id>
```

Shell commands prompt for approval by default (`--yes` skips, `--confirm-writes` adds file edits). Prompts and relevant file excerpts go to TypeSafe's hosted API (`api.typesafe.ai`), and runs journal locally under `.jev/runs/`.

## Decisions in the shell

<p align="center"><img src="docs/media/decide.gif" alt="jev-code decide examples" width="920"></p>

```bash
echo 'ValueError: invalid input' | jev-code decide "Is this an error?" --choices yes,no
jev-code decide --true "this is a bug fix" --lines --threshold 0.6 < commits.txt
jev-code decide --score "explains why, including root cause" < note.md
```

`--choices` exits with the chosen index, `--true` exits `0` or `1` against `--threshold`, and errors exit `125`.

## Rust SDK

Add `crates/jev-sdk` (and `crates/jev-core` for the coding harness) as path dependencies and set `TYPESAFE_API_KEY`.

```rust
use std::sync::Arc;
use jev_sdk::{ClientConfig, DecisionSession, JsonObject, Route, Router, SessionOptions, TypeSafeClient};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let routes = [
        ("inspect".to_owned(), Route { description: "Read state".into(), value: "read" }),
        ("modify".to_owned(), Route { description: "Change state".into(), value: "write" }),
    ].into_iter().collect();
    let router = Router::new(routes)?;
    let client = Arc::new(TypeSafeClient::new(ClientConfig::default())?);
    let session = DecisionSession::new(client, SessionOptions::default());
    let state: JsonObject = [("request".to_owned(), "Show status".into())].into_iter().collect();
    let picked = router.select(&session, &state, "Choose a route.").await?;
    println!("{} {}", picked.key, picked.value);
    Ok(())
}
```

See [docs/sdk.md](docs/sdk.md) and the examples under [crates/jev-sdk/examples/](crates/jev-sdk/examples/) and [crates/jev-core/examples/](crates/jev-core/examples/).

## Limits

Jev has a 32k context window, runtime repair is Python-only, and non-JS/TS languages require their compiler or interpreter on `PATH`.

Full docs live in [docs/guide.md](docs/guide.md) and [docs/sdk.md](docs/sdk.md).

MIT licensed. See [LICENSE](LICENSE).
