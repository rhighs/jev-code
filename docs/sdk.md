# Jev Rust SDK

`jev-code` is a Jev-only Rust workspace for bounded decisions. Applications define the alternatives and own every effect. Jev selects among those alternatives; it does not write source text, invent tree nodes, run tools, or manage permissions.

The `jev-sdk` crate provides three layers:

- `DecisionSession` validates typed Jev choices, probabilities, and scores while tracking shared limits, cancellation, deadlines, and usage.
- `Router` selects one application-defined route and returns its typed value without executing it.
- The tree API expands typed slots from finite productions, resolves independent children in parallel, and assembles nodes deterministically.

The `jev-core` crate provides the coding harness, tools, journals and language generation. The `jev-code` CLI is an application of these contracts, not a prerequisite for using the SDK.

## Install

Use the pinned Rust toolchain from a source checkout. These crates are not published to a registry; add path dependencies in your application's `Cargo.toml`:

```toml
[dependencies]
jev-sdk = { path = "/path/to/jev-code/crates/jev-sdk" }
jev-core = { path = "/path/to/jev-code/crates/jev-core" }
serde = { version = "1", features = ["derive"] }
serde_json = "1"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Only add `jev-core` if you need the coding harness. Install the CLI with `install.sh` or `cargo install --path crates/jev-code` from the checkout. Build and check the workspace with:

```bash
./script/check
cargo build --examples --locked
cargo test --workspace --locked
```

`./script/check` needs `ast-grep`, `shellcheck` and `cargo-deny` on `PATH`. It runs the comment ban, shellcheck, rustfmt, clippy, cargo-deny and workspace tests.

## Provide Jev decisions

`DecisionProvider` is the model boundary. The included `TypeSafeClient` connects to typesafe.ai; tests can inject `testing::ScriptedProvider` or implement the same trait. Set `TYPESAFE_API_KEY` before constructing the client. `TYPESAFE_BASE_URL` and `TYPESAFE_DEFAULT_MODEL` are optional; `.env` loading and saved CLI credentials belong to the CLI, not the SDK.

This example asks a choice, probability, score, several choices with shared criteria, and a wave with per-question criteria:

```rust
use std::sync::Arc;

use jev_sdk::{
    ClientConfig, Criteria, DecisionSession, JsonObject, RunLimits, RunResourceOptions,
    SessionOptions, TypeSafeClient, WaveQuestion,
};
use serde_json::json;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let session = DecisionSession::new(
        Arc::new(TypeSafeClient::new(ClientConfig::default())?),
        SessionOptions {
            resources: RunResourceOptions {
                limits: Some(RunLimits {
                    decisions: 32,
                    nodes: 128,
                }),
                concurrency: Some(2),
                timeout_ms: Some(30_000),
                ..RunResourceOptions::default()
            },
            ..SessionOptions::default()
        },
    );
    let state: JsonObject = [("ticket".to_owned(), json!("I was charged twice"))]
        .into_iter()
        .collect();
    let criteria: Criteria = [
        ("refund".to_owned(), "Money should be returned".to_owned()),
        ("investigate".to_owned(), "Needs more evidence".to_owned()),
    ]
    .into_iter()
    .collect();
    let choice = session
        .choose(&state, "Choose the next action", &criteria)
        .await?;
    println!("{} {}", choice.value, choice.probability);
    let probability = session
        .probability(&state, "This is a duplicate charge")
        .await?;
    println!("{}", probability.value);
    let score = session
        .score(
            &state,
            "How urgent is this ticket?",
            &[
                "low".to_owned(),
                "normal".to_owned(),
                "high".to_owned(),
                "urgent".to_owned(),
            ],
        )
        .await?;
    println!("{}", score.expected);
    let questions = [("next".to_owned(), "Choose the next action".to_owned())]
        .into_iter()
        .collect();
    let many = session.choose_many(&state, &questions, &criteria).await?;
    println!("{:?}", many.value);
    let wave = [(
        "next".to_owned(),
        WaveQuestion {
            instruction: "Choose the next action".to_owned(),
            criteria,
        },
    )]
    .into_iter()
    .collect();
    let answers = session.choose_wave(&state, &wave).await?;
    println!("{:?}", answers.value);
    Ok(())
}
```

Run it with `cargo run -p jev-sdk --example decisions`. It uses live Jev requests.

Decision state is a `JsonObject`. Responses are checked for the exact answer shape, valid labels, normalized distributions, finite usage counts, and the expected answer keys. Invalid or failed responses return `Error` with structured evidence.

`DecisionSession::fork(None)` shares limits, usage, deadline, cancellation, and concurrency with the parent session. Pass `Some(&signal)` to add a child cancellation signal without creating a fresh request budget or cancelling siblings. Decision observers default to a 5-second `event_timeout_ms` and are raced against session cancellation and deadlines.

## Batch independent questions

`DecisionSession::choose_wave()` answers several independent questions in one provider request. Each `WaveQuestion` carries its own instruction and criteria; no question's criteria may depend on a sibling answer. Ask dependent positions separately or after the wave. Every question must offer 2-255 labels; resolve single-label questions in host code.

One `choose_wave()` call is one request. `WaveDecision::value` maps each question key to a `WaveChoice` with the chosen label, confidence, its own probability, the full distribution, and ranked `alternatives` (up to four, highest probability first). Invalid or missing answers return an error. `choose_many()` uses one set of criteria for all questions instead.

The coding harness uses the same wave path for batched generation questions: it resolves single-label questions host-side (no request, no event), and every question that reaches Jev emits one `decision` event carrying a shared `wave` id and per-question `decisionId`. `NEAR_TIE_GAP` (0.1) and `is_near_tie(alternatives, chosen)` define `nearTie`: true when the top two probabilities are within the inclusive gap, or when the chosen label is not the probability argmax. `wave_failure_kind(error)` returns `WaveFailure::Bisect` for HTTP 422 or an invalid response, and `WaveFailure::Fatal` otherwise.

The harness creates a `RunContext` per run for decision paths, retained alternatives and unit caches. Direct generation callers can create one with `RunContext::new()`; Rust drops it when its owners go out of scope.

## Route typed values

A router contains two to 255 named routes. Route values are returned as data and never invoked by the router, so the application remains responsible for authorization and effects.

```rust
use jev_sdk::testing::{self, ScriptedProvider};
use jev_sdk::{DecisionSession, JsonObject, Route, Router, SessionOptions};
use serde_json::json;

struct Queue {
    priority: u8,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let support = Router::new(
        [
            ("billing", "Invoices, refunds, and payment questions", 2),
            ("account", "Sign-in and account access problems", 1),
            ("product", "Questions about using the product", 3),
        ]
        .into_iter()
        .map(|(key, description, priority)| {
            (
                key.to_owned(),
                Route {
                    description: description.to_owned(),
                    value: Queue { priority },
                },
            )
        })
        .collect(),
    )?;
    let provider = ScriptedProvider::new(vec![testing::response(json!({
        "selection": testing::choice_answer("account", &[("billing", 0.0), ("account", 1.0), ("product", 0.0)])
    }))]);
    let session = DecisionSession::new(provider, SessionOptions::default());
    let state: JsonObject = [(
        "subject".to_owned(),
        json!("Locked out after changing phones"),
    )]
    .into_iter()
    .collect();
    let selected = support
        .select(
            &session,
            &state,
            "Choose the support queue that owns this request.",
        )
        .await?;
    println!("{}: priority {}", selected.key, selected.value.priority);
    Ok(())
}
```

This deterministic example runs without an API key: `cargo run -p jev-sdk --example router`.

## Compose decision programs

The TypeScript `DecisionProgram` and general-purpose `Program` engine are not part of the Rust SDK. Use ordinary Rust functions and futures for deterministic transforms and dependent work; use `Router` for selections and the tree API for bounded recursive expansion.

## Build validated formal trees

A tree grammar consists of named `Slot<T>` values with finite productions:

- `complete()` builds a value for that slot.
- `branch()` expands named child slots and deterministically assembles their values.
- The runtime calls a branch's child factory only after Jev selects it, so recursive grammars do not construct unselected subtrees.
- Filter productions in Rust when constructing a slot. Validate values in the build or assemble callback, returning an error for invalid values.

When one production is available, the runtime resolves it without a Jev request. When two or more remain, Jev chooses among their ids and descriptions. Independent branch children run concurrently, and assembly receives them in declaration order. `run_tree(root, &session, options)` returns `TreeOutcome::Completed(value)`, `Invalid(reason)`, or `Failed(error)`, never a partial tree.

Empty or duplicate slot and production ids are rejected as slots are admitted. `TreeOptions::max_slots` defaults to 10,000. Shared session resources bound decisions, nodes, concurrency, cancellation and deadlines. The TypeScript runtime's static preflight, depth options, validator hooks and retained program events are not Rust APIs.

See the [dependency tree example](../crates/jev-sdk/examples/dependency_tree.rs) for recursive slots, lazy child expansion, deterministic assembly, and a completed-root check:

```bash
cargo run -p jev-sdk --example dependency_tree
```

It runs without an API key. The coding application uses this API in `generate_bash_ast`: plan selection, program productions, recursive argument lists, connectors, redirects, and final Bash AST assembly are tree slots and branch assemblers. Candidate derivation, request-size checks, and progress rendering remain application helpers.

## Limits, cancellation, and events

`SessionOptions::resources` accepts `RunResourceOptions`: `signal`, `timeout_ms`, `concurrency`, and `RunLimits { decisions, nodes }`. The live decisions example shows a shared budget of 32 decisions and 128 nodes, two concurrent requests and a 30-second deadline. `AbortController::signal()` supplies a cancellation signal; call `abort("reason")` to cancel it. `DecisionSession::resources().snapshot()` reports counters and usage.

Cancellation returns `Error::Cancelled`; deadlines and consumed resource limits return `Error::Exhausted` with structured evidence. A failed tree wraps these in `TreeOutcome::Failed`. `DecisionSession::observe()` adds an async observer delivered with backpressure; failure or timeout fails that decision. The tree API does not expose the dropped program engine's event history or terminal observer metadata.

## Package contract

The supported library crates are `jev-sdk` and `jev-core`, with Rust modules and public re-exports. There is no npm package, ESM build, declaration file or JavaScript runtime contract. All examples under `crates/*/examples/` compile with `cargo build --examples --locked`.

## Coding harness

`jev-core` exposes `Harness`, built-in tools and AST helpers. Application hosts retain responsibility for tool registration, authorization, workspace policy and execution. This example registers a read-only tool and records harness events:

```rust
use std::sync::Arc;

use jev_core::harness::{Harness, HarnessOptions};
use jev_core::types::{Field, Fields, Tool, ToolEffect, ToolResult};
use jev_sdk::{ClientConfig, TypeSafeClient};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let provider = Arc::new(TypeSafeClient::new(ClientConfig::default())?);
    let mut options = HarnessOptions::new(".", provider);
    options.max_turns = 12;
    options.max_requests = 128;
    options.max_run_ms = 60_000;
    options.on_event = Some(Arc::new(|event| {
        Box::pin(async move {
            eprintln!("{}", serde_json::to_string(&event)?);
            Ok(())
        })
    }));
    let mut harness = Harness::new(options)?;
    let fields: Fields = [("text".to_owned(), Field::string("Text to record"))]
        .into_iter()
        .collect();
    harness.register_tool(Tool {
        name: "note".to_owned(),
        description: "Record a short note".to_owned(),
        fields,
        effect: ToolEffect::Read,
        handler: Arc::new(|args, _context| {
            Box::pin(async move { Ok(ToolResult::ok(args["text"].as_str().unwrap_or_default())) })
        }),
    })?;
    let result = harness
        .run("Inspect this repo and suggest a small cleanup.", None)
        .await?;
    println!("{:?} {}", result.status, result.summary);
    Ok(())
}
```

Run it with `cargo run -p jev-core --example harness` from the checkout; it inspects the current directory. Set `HarnessOptions::new()` to an explicit workspace to inspect another project. It uses live Jev requests and the built-in tools; set `authorize` for your host's permission policy before allowing untrusted tasks.

`Harness::register_tool()` and `Harness::register_ast()` accept Rust tools and adapters between runs; `AstRegistry::register()` supports direct registry users. Tools must honor `ToolContext` cancellation and workspace path resolution. Installed JavaScript AST adapter modules and `--tools` JavaScript modules are not supported. The CLI accepts only bundled adapters; `.jev/asts.json` entries using `builtin:<id>` are no-ops, and other entries are rejected.

See the [CLI and harness guide](guide.md) for interactive sessions, journals and commands. Eval runs from a source checkout with `cargo run -p jev-code -- eval`; the repo task checkers are Rust code built into `jev-core`.

## Migrating from TypeScript

The TypeScript library surface has been dropped. Replace package imports with Rust crate dependencies. Use `TypeSafeClient` instead of `JevProvider`, `Router::new()` with `Route<T>` values instead of `defineRouter` and `route`, and `Slot<T>` with `complete()`, `branch()` and `run_tree()` for trees. The general-purpose `DecisionProgram` engine is not ported. Authorization, tools and effects remain host responsibilities.
