---
name: jev-code
description: Use the rhighs/jev-code Rust SDK and CLI for typed Jev decisions, routing, constrained code generation, and stdin classification. Use when integrating this package or running its CLI.
---

# jev-code

Jev selects from application-defined options. Your application owns authorization and effects. This skill provides instructions only; it does not install the CLI or supply credentials.

## Start from the right project

- Use [rhighs/jev-code](https://github.com/rhighs/jev-code), not an unrelated npm package with the same name. The package is not published to npm.
- Follow the [README](https://github.com/rhighs/jev-code/blob/main/README.md) for CLI installation. Follow the [SDK guide](https://github.com/rhighs/jev-code/blob/main/docs/sdk.md) for Rust crate dependencies and source builds. The installer provides a native binary; no Node.js, Bun or Rust toolchain is needed to run it. To build from a checkout, use `cargo install --path crates/jev-code`.
- Use `jev-code login` for CLI credentials or `TYPESAFE_API_KEY` for direct SDK use. Never put keys into code, logs or committed files.

## SDK

Use the `jev-sdk` crate for `DecisionSession`, `Router`, and bounded tree expansion with `Slot`, `complete`, `branch` and `run_tree`. Use `jev-core` for `Harness`, tools and language generation. The TypeScript `DecisionProgram` engine is not ported. Set `TYPESAFE_API_KEY` before constructing `TypeSafeClient`.

Route values are data. Validate the selected action and authorize it before running effects. Set limits, deadlines and cancellation for model-backed work. Test logic with a deterministic `DecisionProvider`; do not make paid API calls without authorization.

## CLI

```bash
jev-code --help
jev-code --print "write hello.py and run it"
jev-code --resume last
```

Shell commands execute on the local machine. Keep confirmation enabled unless the user explicitly authorizes unattended execution. Never treat model approval as permission from the user. Task state and file excerpts can leave the machine for TypeSafe’s API; use synthetic inputs for examples.

`decide` reads stdin and does not execute tools. `--choices` exits with the selected label’s zero-based index; `--true` exits 0 at or above the threshold and 1 below it. Failures exit 125. `--truncate` evaluates only the head of oversized input. Handle failure separately from a valid choice.

See the [CLI guide](https://github.com/rhighs/jev-code/blob/main/docs/guide.md) for options, adapters and journals. Confirm language validators are installed before code generation. Only bundled CLI adapters are supported; installed JavaScript AST modules and `--tools` JavaScript modules are rejected. Library callers can use Rust `AstRegistry::register()` and `Harness::register_tool()` instead. Treat generated code as untrusted until checked. This is experimental software; do not claim reliability from the demo or assume all languages have equal coverage.

## Source checkout

Eval needs the repository's `eval/` tasks and runs from a source checkout:

```bash
cargo run -p jev-code -- eval
cargo run -p jev-code -- eval guessing-game
./script/check
cargo build --examples --locked
```

Library callers use the Rust crates `jev-sdk` (decisions, routers and trees) and `jev-core` (the coding harness). See `docs/sdk.md` for path dependencies and Rust examples. The TypeScript SDK is no longer supported.
