<p align="center"><img src="docs/media/logo-mark.png" alt="jev-code" width="148"></p>

<p align="center">
  <b>jev-code</b><br>
  A Rust coding agent, AST synthesizer, and decision gateway.<br>
  Your code defines the options and runs the effects. A decision model picks one at each step.
</p>

<p align="center">
  <a href="#install">Install</a> | <a href="#quickstart">Quickstart</a> | <a href="#gateway-and-mcp">Gateway</a> | <a href="docs/guide.md">Guide</a>
</p>

<p align="center"><img src="docs/media/session.gif" alt="jev-code interactive session" width="920"></p>

## Features

- **Syntax-tree generation.** Builds code across Python, Bash, JS, TS, C, Rust, Go, Lua, and Ruby and checks it before writing to disk.
- **Multi-provider decision models.** Runs on [TypeSafe Jev](https://typesafe.ai) by default, plus OpenAI `gpt-6-luna`, Gemini `gemini-decision-1`, Cloudflare Clef, and OpenAI-compatible endpoints via `--provider`.
- **Agent-callable `synth`.** `jev-code synth` generates validated code non-interactively with JSON output for Claude Code, Codex, Plasma, Antigravity, or scripts.
- **HTTP and MCP gateway.** `jev-code serve` and `jev-code mcp` expose `/v1/*` REST endpoints and MCP tools over stdio or Streamable HTTP, packaged as a non-root Docker image.
- **Shell decisions and journals.** `jev-code decide` classifies piped diffs or logs with scriptable exit codes; runs log to `.jev/runs/` for `replay` and `--resume`.

## Install

macOS and Linux (arm64, x64):

```bash
curl -fsSL https://raw.githubusercontent.com/rhighs/jev-code/main/install.sh | bash
export PATH="$HOME/.local/bin:$PATH"
```

Re-run to update, or build from source with `cargo install --path crates/jev-code`. Configure a decision backend with `jev-code login` (`TYPESAFE_API_KEY`) or set `OPENAI_API_KEY`, `GEMINI_API_KEY`, `CLOUDFLARE_API_TOKEN` + `CLOUDFLARE_ACCOUNT_ID`, or `OPENAI_COMPAT_BASE_URL` with `--provider`.

Agent skill: [skills/jev-code/SKILL.md](skills/jev-code/SKILL.md)

## Quickstart

```bash
jev-code login
jev-code
jev-code --print "write hello.py and run it"
jev-code synth --lang ts --json "parse ISO-8601 timestamps"
jev-code --provider openai --model gpt-6-luna --print "write fizzbuzz.py"
jev-code replay <run-id>
```

Shell commands prompt for approval by default (`--yes` skips, `--confirm-writes` adds file edits). `jev-code synth` is read-only unless `--write` is passed with `--file`.

## Decisions in the shell

<p align="center"><img src="docs/media/decide.gif" alt="jev-code decide examples" width="920"></p>

```bash
echo 'ValueError: invalid input' | jev-code decide "Is this an error?" --choices yes,no
jev-code decide --true "this is a bug fix" --lines --threshold 0.6 < commits.txt
jev-code decide --score "explains why, including root cause" < note.md
```

`--choices` exits with the chosen index, `--true` exits `0` or `1` against `--threshold`, and errors exit `125`.

## Gateway and MCP

Run MCP over stdio for local agents, or self-host the REST and Streamable HTTP gateway with Docker (`ghcr.io/rhighs/jev-code:<version>`):

```bash
jev-code mcp
JEV_GATEWAY_TOKEN="$(openssl rand -hex 32)" TYPESAFE_API_KEY="your-key" docker compose up -d
curl -fsS -H "Authorization: Bearer $JEV_GATEWAY_TOKEN" http://127.0.0.1:8787/v1/providers
```

Full docs live in [docs/guide.md](docs/guide.md).

I also work on [Superaligned](https://github.com/superaligned-to/superaligned), one memory for Claude Code, Codex, Cursor and your other AI tools. It's open source and runs on your own machine.

MIT licensed. See [LICENSE](LICENSE).
