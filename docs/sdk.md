# Jev Rust SDK

`jev-sdk` and `jev-core` are our MIT-licensed Rust crates for building bounded decision flows against TypeSafe AI's hosted Jev model (`api.typesafe.ai/v1/systemone`). Your application supplies the candidate options, validates results, and executes every side effect; Jev selects among the options you provide.

`jev-sdk` provides:

- `DecisionSession`: validates typed choices, probabilities, scores, and batched waves while enforcing shared limits, concurrency, deadlines, and cancellation.
- `Router`: selects one application-defined `Route<T>` and returns its typed value as data.
- Formal trees (`Slot<T>`, `complete()`, `branch()`, `run_tree()`): expand typed slots from finite productions, resolve independent children concurrently, and assemble validated values deterministically.

`jev-core` adds `Harness`, built-in file and shell tools, JSONL journals, replay and resume, and syntax-tree language generation. Both crates work directly in Rust without the `jev-code` CLI.

## Install

These crates are not published to crates.io yet. Add path dependencies from a source checkout in your `Cargo.toml`:

```toml
[dependencies]
jev-sdk = { path = "/path/to/jev-code/crates/jev-sdk" }
jev-core = { path = "/path/to/jev-code/crates/jev-core" }
serde = { version = "1", features = ["derive"] }
serde_json = "1"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Omit `jev-core` if you need only decisions, routing, or formal trees. To build the examples and run the workspace test suite from a checkout:

```bash
cargo build --examples --locked
cargo test --workspace --locked
```

## Provide Jev decisions

`DecisionProvider` is the model boundary. `TypeSafeClient` calls TypeSafe AI's API; tests can inject `testing::ScriptedProvider` or implement `DecisionProvider`. Export `TYPESAFE_API_KEY` before constructing `TypeSafeClient`. `TYPESAFE_BASE_URL` and `TYPESAFE_DEFAULT_MODEL` are optional process environment variables (`.env` loading and saved credential files belong to the CLI).

This example runs a choice, probability, score, shared-criteria multi-choice, and per-question wave:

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

Run it against live Jev with `cargo run -p jev-sdk --example decisions`.

Decision state is a `JsonObject`. Every response is checked for answer shape, valid labels, normalized probability distributions, finite usage counts, and expected keys. Invalid responses return `Error` with structured `Evidence`.

`DecisionSession::fork(None)` creates a child session sharing limits, usage, deadline, cancellation, and concurrency with its parent. Pass `Some(&signal)` to attach a child cancellation signal without resetting request budgets or cancelling sibling forks. Async observers default to a 5-second `event_timeout_ms` and race against session cancellation and deadlines.

## Batch independent questions

`DecisionSession::choose_wave()` submits several independent questions in a single provider request. Each `WaveQuestion` carries its own instruction and 2 to 255 criteria labels; no question's criteria may depend on a sibling answer. Resolve single-label choices in host code, and ask dependent positions in a follow-up request.

One `choose_wave()` call counts as one request. `WaveDecision::value` maps each question key to a `WaveChoice` holding the chosen label, confidence, chosen probability, full distribution, and up to four ranked `alternatives` (highest probability first). Missing or invalid answers fail the call. `choose_many()` sends multiple questions sharing one `Criteria` map.

`NEAR_TIE_GAP` (`0.1`) and `is_near_tie(alternatives, chosen)` mark a decision as a near tie when the top two probabilities are within `0.1` (inclusive) or when the chosen label differs from the probability argmax. `wave_failure_kind(error)` returns `WaveFailure::Bisect` for HTTP 422 or invalid responses so callers can split a failing wave, and `WaveFailure::Fatal` for other errors.

In `jev-core`, `RunContext::new()` holds per-run decision paths, retained alternatives, and unit caches; the harness creates one automatically per run.

## Route typed values

`Router::new()` accepts 2 to 255 named `Route<T>` values. `Router::select()` returns the chosen `RouteSelection<T>` as data without invoking side effects, keeping authorization and execution in your application.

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

Run this deterministic example without an API key via `cargo run -p jev-sdk --example router`. For a live `TypeSafeClient` version, see [quickstart.rs](../crates/jev-sdk/examples/quickstart.rs).

## Build validated formal trees

A formal tree grammar is built from named `Slot<T>` values and finite productions:

- `complete()` builds a leaf value for a slot.
- `branch()` expands named child slots lazily after Jev picks that production, then assembles their values deterministically.
- Filter productions in Rust when creating each slot, and return an error from a build or assemble callback to reject invalid outputs.

When a slot offers one production, the runtime resolves it without a Jev request. When two or more productions are present, Jev chooses among their ids and descriptions. Independent branch children expand concurrently and pass to assembly in declaration order. `run_tree(root, &session, options)` returns `TreeOutcome::Completed(value)`, `TreeOutcome::Invalid(reason)`, or `TreeOutcome::Failed(error)`.

Empty or duplicate slot and production ids are rejected when admitted. `TreeOptions::max_slots` defaults to `10_000`, while shared session resources enforce decision limits, node limits, concurrency, cancellation, and deadlines.

See [dependency_tree.rs](../crates/jev-sdk/examples/dependency_tree.rs) for recursive slots, lazy child expansion, deterministic assembly, and root validation (runs without an API key):

```bash
cargo run -p jev-sdk --example dependency_tree
```

`jev-core` uses this tree API in `generate_bash_ast` for shell command plans, programs, recursive arguments, pipes, conditionals, and redirects.

## Limits, cancellation, and events

`SessionOptions::resources` accepts `RunResourceOptions`: `signal`, `timeout_ms`, `concurrency`, and `RunLimits { decisions, nodes }`. Create a cancellation handle with `AbortController::signal()` and trigger it with `abort("reason")`. Inspect counters and token usage at any point via `DecisionSession::resources().snapshot()`.

Cancellation returns `Error::Cancelled`; exhausted budgets and deadlines return `Error::Exhausted` with structured `Evidence`. Inside `run_tree()`, both wrap in `TreeOutcome::Failed`. `DecisionSession::observe()` attaches an async observer delivered with backpressure; an observer failure or timeout fails that decision.

## Coding harness

`jev-core` exposes `Harness`, `HarnessOptions`, built-in tools, and built-in AST adapters. Your host retains responsibility for tool registration, authorization (`HarnessOptions::authorize`), verification (`HarnessOptions::verify`), and workspace boundaries.

This example registers a custom read-only tool and prints JSONL harness events:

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

Run it from a checkout with `cargo run -p jev-core --example harness`. It inspects the current directory using live Jev requests and the built-in tools; pass an explicit workspace path to `HarnessOptions::new()` and configure `authorize` before running untrusted tasks.

Register custom Rust tools with `Harness::register_tool()` and custom `AstAdapter` implementations with `Harness::register_ast()` (or `AstRegistry::register()` for direct registry use) between runs. Custom tools receive a `ToolContext` and must honor its cancellation signal and workspace path resolver.

See the [CLI guide](guide.md) for interactive sessions, slash commands, journals, `decide`, and eval.
