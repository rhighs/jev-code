# Changelog

All notable changes to jev-code. Generated from conventional commits with `git-cliff -o CHANGELOG.md`.

## [0.6.1] - 2026-12-09

### Features

- **site:** Redesign with dithered WebGL shaders, real GIF demos, and responsive mobile nav

### Build and CI

- **release:** Bootstrap buildx container driver and move release scripts to python3 and bun

### Chores

- **core:** Drop node/npm/npx refs, use bun and gpt-6.2-sol, refresh session gif
- **release:** Prepare 0.6.1
## [0.6.0] - 2026-12-09

### Features

- **core:** Add multi-provider decision backends, synth, and structured decide
- **cli:** Add agent synth CLI, HTTP gateway, MCP server, and parity tests
- **docker:** Add non-root gateway image, compose stack, smoke test, and GHCR workflow
- **site:** Redesign website in Horizon-Omarchy style with full provider and gateway showcase

### Documentation

- Document multi-provider backends, agent synth CLI, and Docker MCP gateway
- **release:** Update changelog for 0.6.0

### Chores

- **release:** Prepare 0.6.0
## [0.5.2] - 2026-12-09

### Features

- **site:** Redesign website from jev-code DesignKit board

### Refactors

- Remove jev-sdk and router, prune dead code and redundant tests
- **tui:** Remove plasma orb from TUI, site, and session recording

### Documentation

- **release:** Update changelog for 0.5.2

### Tests

- **cli:** Update PTY test assertion for orb-free jev-code banner

### Chores

- Prune dead scripts, assets, SDK docs, and site bloat
- **release:** Adopt Superaligned SemVer release tooling and roadmap plan
- **release:** Prepare 0.5.2
## [0.5.1] - 2026-12-09

### Fixes

- **tui:** Use level-triggered crossterm polling and release 0.5.1
## [0.5.0] - 2026-12-09

### Features

- **tui:** Redesign TUI to match latest Plasma and bump to 0.5.0

### Documentation

- Simplify README and sync CLI guide and site
## [0.4.0] - 2026-12-08

### Features

- Add interactive Jev coding CLI with constrained AST generation
- Send rendered source with a pending marker to Jev and trim decision context to the request budget
- Add live eval ladder with deterministic task checkers
- Decompose Python programs into units generated concurrently with shared request cap
- Keep eval run journals under the eval output directory
- Generate multi-module Python projects with static validation and atomic write\_files
- Add unit-level candidate search with static pruning and Jev score ranking
- Add eval compare mode and document the generation pipeline
- Force a run after a rewrite pair, shrink structured-text requests, and let eval set the search width
- Add a pure transcript reducer over harness events with decision identity and a bounded alternatives table
- Add the decide pipe utility for one Jev choice, boolean, or score over stdin
- Render transcript cards in plain text for --print and stop reprinting sources in non-TTY runs
- Add an Ink session with a static transcript, a live generation pane, a decision strip, and a prompt
- Approve tools with a single keypress and switch the interactive CLI to the Ink session
- Replay any saved journal through the transcript model, live or plain
- Ask for the API key on first run and keep it in ~/.config/jev-code
- Open the full session for --demo, record a live run for the README, and add the pipe cookbook
- Add a language-neutral AST core with bundled JavaScript and TypeScript dialects
- Carry string joins as their own operator and route .rb/.lua/.go files to their runners
- Bundle C, Rust, Go, Lua and Ruby dialects and fuzz every dialect against its toolchain
- Offer compile-and-run plans for C and Rust files and document the bundled languages
- Define the provider and proposal contracts for the hybrid propose action
- Add the provider catalog and credential store
- Add the propose tool with deterministic candidate validation
- Add the generation wire client with truncation, timeout, and credential scrubbing
- Wire the propose tool into the harness, test driver, and transcript
- Add PKCE OAuth login, refresh, and key exchange for generation providers
- Add the provider setup wizard, provider commands, and propose registration
- Make provider use interactive by default and reject JSON-wrapped candidates
- Map coding tasks into meaningful Jev decisions
- Recover stalled tasks with mapped actions and scoped rewrites
- Add Jev decision and tree SDK
- **context:** Add run-scoped generation context and decision paths (U14, U1)
- **repair:** Add unit-level retries with reasons and narrowing (U2)
- **reuse:** Reuse validated units within a run (U3)
- **repair:** Attribute runtime failures, replay leaves, continue on checker failures (U4)
- **symbols:** Add module-aware Python symbol table and typed narrowing (U5)
- **budget:** Cap and compact the uncapped decision paths (U6)
- **resume:** Recover single decisions and resume runs from journals (U7)
- **batch:** Batch independent questions with per-question criteria (U8)
- **strings:** Enrich custom candidates and prefer longest pieces (U9)
- **repair:** Gate forced replay on near-ties and journal JS/TS retries (U10)
- **worker:** Multiplex Python bridge operations over one child per run (U11)
- **site:** Add landing page and GitHub Pages deploy
- Ship jev-code as a Bun standalone binary and drop Node
- **sdk:** Port TypeSafe client, typed decisions, router and tree runtime to Rust
- **core:** Add run context, decision facade, event types and workspace helpers
- **core:** Port decision context fitting and compaction profiles
- **core:** Port scored grid, text plan, structured text and run summary
- **tui:** Add theme with glyph tiers, text layout and inline terminal session
- **tui:** Add transcript model, markdown, syntax highlighting and item rendering
- **tui:** Add multiline composer with history and slash command completion
- **tui:** Add approval overlay and channel-driven app loop
- **core:** Port objective vocabulary and string piece candidates
- **core:** Port python node builders, symbol tables and candidate search
- **jev-core:** Port the persistent python worker
- **jev-core:** Port python unit decomposition, assembly and failure attribution
- **jev-core:** Port python ast bridge calls, manifests, previews and vocabulary
- **core:** Port the Python AST builder
- **core:** Port standalone decide modes and tests
- **core:** Port shared language AST builder
- **core:** Port config and shared terminal helpers
- **core:** Port Python generation and decision replay repair
- **core:** Share transcript reducer and port plain rendering
- **core:** Port C Go and JavaScript dialects and validators
- **core:** Port file tools and atomic project writes
- **core:** Port Lua Ruby and Rust dialects and language tests
- **core:** Port Bash execution and complete tools parity
- **core:** Port Bash AST generation to the SDK tree runtime
- **core:** Port generation dispatch and adapter routing
- **core:** Support bundled AST adapter configuration
- **core:** Port harness decision and tool loop
- **core:** Add harness runtime repair and budget handling
- **cli:** Add Rust command line parsing and help smoke tests
- **core:** Port non-interactive print runs
- **core:** Port replay and resume with legacy journal support
- **cli:** Connect interactive sessions and one-shot runs to Rust harness
- **cli:** Wire journal replay and safe resume modes
- **core:** Port eval runs and native task checkers
- **cli:** Wire eval commands and interactive JSON events
- **site:** Align landing page with accessibility, motion, and copy guidelines

### Fixes

- End completion loops and clean up project presentation
- Keep numeric terminals to constants and stop token spelling after repeated pieces
- Cap block length, restrict pass to empty blocks, constant-only identifiers, builtin arity hints
- Block a third consecutive rewrite of the same path until the file is run or read
- Restore earlier files when a multi-file rename fails, guard write\_files rewrites, tighten eval checkers
- Render pending else-branch slots as statements so previews never reject the tree
- Record a field's own generation limit as a failed tool call instead of ending the run
- Describe the greeting by its parts in the multi-file eval prompt
- Keep lists out of list elements and call arguments, and offer task file names as strings
- Cap call nesting inside arguments at two levels and never re-offer a bash argument already present
- Show the whole command before approval, revoke grants on /permissions ask, and fail decide on truncated input
- Strip unterminated or trailed code fences and name the file type in the generator prompt
- Keep partial generation batches, scope the env key, harden OAuth fallbacks, and add scripted provider use
- Cap provider bodies, drop duplicate candidates, guard repeated rejected proposes, and add --json to provider list and models
- Unwrap JSON- and heredoc-wrapped candidates before validation
- Steer Jev to propose for program files and stop degenerate grammar loops
- Give text proposals file context, stop repeated failing calls, and plan read paths from the workspace
- Preserve prompt cursor tracking and isolate replay tests
- **review:** Apply autofix feedback
- **sdk:** Accept choice distributions rounded to two decimals
- **sdk:** Cap distribution drift so wide choice sets still reject degenerate answers
- **review:** Apply autofix feedback
- **review:** Apply autofix feedback (round 2)
- **core:** Remove redundant diagnostic closures
- **core:** Simplify Python replay path filtering
- **core:** Finish Python generation and repair parity
- **release:** Build native Rust binaries for macOS and Linux
- **core:** Ignore kill errors after the Bash child has exited
- **build:** Lock Rust app dependencies
- **tui:** Query the terminal on stderr and cache inline origin

### Refactors

- Share env sanitizing, AST builders, confidence checks, and search formatting
- Break import cycles and share dialect rendering, validation, and vocabulary code
- Remove dead code, fix runtime bugs, and prune redundant tests

### Documentation

- Remove the README heading above installation instructions
- Add the generation-power plan
- Record live eval ladder results across the generation-power builds
- Extend the eval results table through the forced-run and nesting fixes
- Add the harness UX plan
- Describe the Ink session, print output, decide, replay, and degradation rules
- Describe the propose tool, the provider layer, and the credential rules
- Replace terminal recording and remove demo mode
- Re-record the session demo on the AST builder
- Simplify README wording; drop an unused local
- **plan:** Add repair-first performance and resilience plan
- Document repair, batching, and resume; refresh the session recording (U12)
- **review:** Record residual review findings
- **review:** Note the eval resume-hint residual
- Simplify README and add agent skill
- Compare TypeScript TUI libraries with Rust Ratatui
- Update the SDK and CLI guides for Rust
- **cli:** Help text matches the Rust build's tool and adapter support
- Refresh README, recordings, site animation, and pin pages workflow
- Remove stale TypeScript docs and rewrite README, guides, and skill

### Tests

- Add slot-keyed scripted provider for concurrent generation tests
- Nest the long-program context test within the block cap
- Prove the propose flow end to end with a mock generation provider
- **review:** Pin additive SDK exports in the package contract
- **core:** Port full Python AST and unit generation fixtures
- **core:** Cover generation dispatch and AST adapters
- **core:** Cover harness parity and repair failure paths
- **core:** Enforce byte-exact legacy journal round trips
- **core:** Give the python timeout test room under load

### Build and CI

- Add Rust workspace skeleton, check script and CI

### Chores

- Retire replaced JavaScript examples
- Remove the TypeScript implementation
- **deps:** Update serde\_json past RUSTSEC-2025-0071
