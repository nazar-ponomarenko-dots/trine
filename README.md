# trine

Compact Rust AI coding harness with a line-oriented CLI and deterministic context engineering that keeps small local models usable and scales to large-context APIs.

`trine` moves as much deterministic work as possible out of the LLM context and into native Rust (0 tokens): AST indexing, search, content-addressed editing, process-group execution, verification gates, and compact state tracking. The model only receives the minimum context it needs, which keeps small and mid-size models usable and makes unstable, rate-limited APIs survivable.

> **Status: not stable.** `trine` is under active development. The CLI, config
> keys, tool schemas, event protocol and on-disk formats change without notice;
> pin a commit if you need reproducible behaviour.
>
> **Direction.** Stability first. The runtime is pure Rust: a small core
> engine in `core/` and the shell in `src/`. The experimental C core from
> Colosseum was removed. New work is maintenance and correctness, not a
> moving target.
>
> **Provenance.** `trine` is written entirely by a neural network (an AI coding
> agent). It is inspired by **Colosseum**, **fx**, **crush**, **oh-my-pi**
> (`omp`), **pi**, **openclaude** and **openclaw**, with the TUI/UX lineage from
> **opencode**.

---

## Architecture: core vs shell

| Layer | Location | Owns | Must not contain |
|---|---|---|---|
| **Core** | `core/` (crate `trine-core`) | exact file IO, path resolution, process execution, MCP client, transcript/replay, snapshots, hashline hashing | CLI, prompts, agent modes, provider policy |
| **Shell** | `src/` (binary/library `trine`) | CLI, drive, modes (`basic/stateless/hybrid/auto`), tools/dispatcher, hooks, skills, provider adapters, memory | its own duplicate of a core primitive |

The shell calls the core through `trine_core::…`. If a primitive is needed by
both, it belongs in `core/`, not copied into the shell.

---

## Features

### Execution modes (`src/modes/`)

Two modes are offered in the CLI: **`stateless`** and **`auto`**. Both
share the same core, tools, and provider pool.

- **`stateless`** — every step is a clean single-user-message chat, backed by a compact `StateLedger` and a deterministic `ContextAssembler`. Includes step rollback and mid-stream provider failover.
  - **Adaptive budget** — the peak packet budget comes from the model profile (window − max output − tool schemas); after a context-overflow error it degrades stepwise (100 → 75 → 50 → 25%) until the model accepts the packet. Local runtimes (Ollama) get small windows automatically; every model can be tuned per name via `[models.profiles]`.
  - **Tiered packing + dedup** — slices are packed into capped tiers (pinned / diagnostics / recent / retrieval / notes) with range-merge dedup, a working set of touched files, and automatic re-reads after edits. Dynamic limits (reads, observations, diff and error tails) scale with the budget.
  - **Continuous retrieval** — every step refreshes retrieval notes from episodic memory using the current plan, the last error, and the touched files.
  - **ContextStats** — each step emits a token breakdown by tier; `/context` shows the resolved model profile, last-packet budget/usage, and cost; the bench runner records ctx avg/peak and degraded steps.
  - `--structured` — adds a deterministic `Prefetch → Plan → Guided steps → VerifyGate` pipeline. Rust runs `--verify-cmd` itself and drives a bounded repair loop.
  - `--schemaless` — drops native tool schemas and accepts `<trine_action tool="...">` text blocks for proxies and weak models (also engaged automatically for models without tool support).
- **`auto`** — self-summarizing warm-epoch mode: every reply should end with a `<summary>` block (what was done, what worked or failed, what is next), the epoch threshold defaults to 50%, and the prompt pushes the model to delegate bulky work to `subagent`. The newest ten user turns stay exact; older turns are replaced by the summary they already wrote, both in the model context and in the visible chat. The result is a small, provider-agnostic context that survives model switches.
  - **Profile-aware epochs** — the epoch threshold, `max_tokens`, and `num_ctx` follow the resolved model profile; a context overflow compacts immediately and steps the epoch threshold down a ladder (100 → 75 → 50 → …), recovering after a few successful steps.
  - **Structured checkpoint** — compaction writes the nine-section checkpoint when the dialogue is pair-valid, and falls back to a free-form summary otherwise.
  - **Safe cut-point** — history is split only on user/assistant boundaries that keep tool-call/result pairs together.
  - **Tape trimming** — stale tool results on the epoch tape are line-trimmed (head/tail kept, middle dropped) once the tape crosses ~70% of the epoch budget; recent results and error outputs always survive.
  - **Window-scaled replay** — the replayed history budget from previous sessions scales with the active model window (~1/16, clamped to 2k–32k chars). The state ledger is always rendered as the stable prefix of the compaction message for provider prompt caching.
  - **Prompt-cache discipline** — the system prompt and tool schemas are pinned per epoch, the cache key is stable, the warmer only runs when it pays off, and the estimator is calibrated against the provider's real usage.

Internal engines, not offered in the UI: **`basic`** is the append-only reference loop used by the benchmark baseline and tool debugging; **`hybrid`** is the engine behind `auto` (`auto` = `hybrid` + summary discipline). `--mode basic|hybrid` still works for advanced use and tests.

### Providers (`src/providers/`)

- Native streaming adapters for **`openai_compat`**, **`gemini`**, and **`anthropic`**.
- Incremental SSE parser (multi-line `data:`, `[DONE]`, split UTF-8).
- **`FallbackPool`** with health/cooldown/exhaustion state, request replay, and mid-stream hot-swap.
- Context budget profiles driven by provider rate limits: `tight-tpm` (2.5K), `balanced` (4.5K), `tight-rpm` (10K).

### Tools (`src/tools/`)

Minimal, strict, and universal:

| Tool | Purpose |
|---|---|
| `read` | Line ranges as `LINE#HASH:content`; outline-first for long files. |
| `edit` | Content-addressed hashline edits (`LINE#HASH`); lite anchors by default, strict with `--hashline-legacy`. |
| `write` | Create files; refuses to overwrite non-empty files without intent. |
| `glob` / `grep` | Fast searches honoring `.gitignore`. |
| `bash` | Isolated Unix process groups (`setsid()`), timeout tree-kill, spill-to-disk logs. |
| `todo` | Per-session task list. |
| `ask_oracle` | Optional escalation to an external bridge/relay. |
| `subagent` | Nested agent loop with its own context, mode (`basic`/`stateless`/`hybrid@x%`) and model (main model, oracle, or a model id); returns only its final report. |
| `skill` | Load a `SKILL.md` on demand; the prompt only carries the compact catalog. |
| `tool_search` | Find a deferred tool by description and reveal it for the next steps. |
| `mcp__<server>__<tool>` | Any tool exposed by a connected MCP server (stdio or Streamable HTTP). |

Plus per-step snapshots for atomic rollback (`/undo`, and `/redo` to re-apply a rolled-back turn).

### Extensibility (`src/mcp/`, `src/hooks/`, `src/skills/`)

- **MCP** (`src/mcp/`): stdio and Streamable HTTP servers, tools/resources/prompts, per-server status and allow/deny patterns. Configured under `[mcp.servers.*]`.
- **Hooks** (`src/hooks/`): lifecycle events with matchers, timeouts and a fail-open note; a hook can deny a call, rewrite arguments or add context.
- **Skills** (`src/skills/`): `SKILL.md` discovery from workspace and global roots; only name + description enter the prompt, the body is loaded through the `skill` tool.
- **Tool search** (`src/tools/tool_search.rs`): tools can be deferred and revealed by a BM25 query instead of being sent in every request.

### Hybrid memory (`src/memory/`, `default = ["memory"]`)

- **Structural index:** `tree-sitter-rust` plus a multi-language signature scanner, indexable via `sync_workspace` with incremental `mtime`/hash checks.
- **Episodic memory:** SQLite FTS5 with BM25 over notes, symbols, artifacts, and benchmark runs.
- Disabled via `--no-default-features` (a no-op stub with the same API).

### Oracle (`src/oracle/`)

Escalation for dead ends, via the `ask_oracle` tool and automatic escalation after repeated verification failures:

- **`bridge`** — single tool-less HTTP request (`anthropic` or `openai` format).
- **`relay`** — writes a Markdown brief to the data dir, best-effort clipboard/notification, and polls for a reply (`trine oracle reply <job_id>`).

The oracle model is configured separately from the main model (`[oracle] model`,
`--oracle-model`, or `/oracle-model <name>` at runtime in the CLI; the choice is
remembered). The `ask_oracle` brief takes a goal, the exact error, constraints,
what was already tried, and code attached inline (`relevant_code`), by workspace
path (`files`) or as the current diff (`include_diff`). The system prompt tells
the agent when to escalate and what to put in the brief.

### Benchmark runner (`src/bench/`)

Runs a `tasks × modes × models` matrix in isolated sandboxes and collects the five core metrics (`pass_rate`, wall clock, split token usage, cost, loop efficiency). Supports chaos injection, deterministic temperature, and Markdown/JSON/CSV reports persisted to `bench_runs`.

### UI (`src/cli.rs`, `src/drive.rs`)

- **Classic CLI** (`trine cli`): an inline, scrollback-preserving terminal UI with no full-screen alternate buffer and no mouse handling. On a TTY it uses raw-mode input with a multiline composer: arrow-key editing, persistent prompt history (`.trine/history.jsonl`), Tab completion for slash commands and workspace paths, bracketed paste (control bytes sanitized), Enter to send and Alt+Enter/Ctrl+J for a newline, Ctrl+C to cancel a turn or clear the line (twice on an empty line exits), Ctrl+D to exit, Ctrl+L to clear, and a busy spinner with `esc cancel` hint. Tool calls render as compact `● tool` / `✓ tool` lines, approvals are single-key (`y`/`n`/`a`/`esc`), errors and warnings are colored (respecting `NO_COLOR`), all thinking and `<summary>` blocks are hidden by default (`/summary on` shows summaries). Piped stdin keeps the plain line-oriented fallback. Slash commands: `/models`, `/providers`, `/model`, `/provider`, `/provider-add`, `/provider-update`, `/reload`, `/mode`, `/structured`, `/epoch`, `/turbo`, `/plan`, `/class`, `/oracle`, `/oracle-model`, `/context`, `/stats`, `/handoff`, `/compact`, `/undo`, `/redo`, `/checkpoints`, `/init`, `/retry`, `/queue`, `/queue_remove`, `/queue_pop`, `/sessions`, `/resume`, `/summary`, `/copy`, `/export`, `/mcp`, `/new`, `/clear`, `/cancel`, `/help`, `/quit`.
- **Headless bridge** (`trine drive`): JSON-lines over stdio for external frontends.

---

## Project layout

```text
trine/
├── install.sh         # curl-able installer (release asset or source build)
├── core/              # core engine (crate `trine-core`): fs, exec, MCP,
│                      # transcript, snapshot, hashline; no CLI, no UI, no modes
├── src/               # shell: CLI, drive, modes, tools, hooks, skills
│   ├── main.rs        # CLI entry point
│   ├── lib.rs         # library API + module declarations
│   ├── core/          # shell-side shared primitives (types, ledger, config, events)
│   ├── providers/     # LlmProvider trait, SSE parsers, FallbackPool, ModelPool, text protocol
│   ├── tools/         # read, hashline edit, write, glob, grep, bash, todo, snapshots
│   ├── memory/        # tree-sitter AST index + SQLite FTS5 memory (feature: memory)
│   ├── modes/         # stateless, auto (basic and hybrid stay internal)
│   ├── oracle/        # bridge / relay escalation
│   ├── bench/         # benchmark runner, metrics, chaos, reports
│   └── drive.rs       # headless JSON bridge (core ⇄ UI)
├── tests/             # integration tests (offline mock SSE server)
└── scripts/           # install script
```

---

## Requirements

- Rust **1.95+** (edition 2024) when building from source
- Optional: a C toolchain (bundled SQLite via `rusqlite` in the default `memory` feature)

---

## Install

One-line installer (Linux/macOS, x86_64/aarch64):

```bash
curl -fsSL https://raw.githubusercontent.com/nazar-ponomarenko-dots/trine/main/install.sh | bash
```

The installer uses a prebuilt release asset `trine-<target>.tar.gz` when one is
published; otherwise it downloads the source archive and builds it with Cargo
(requires Rust 1.95+). It installs to `~/.local/bin` and updates PATH in your
shell rc (`TRINE_NO_RC=1` skips rc edits; `TRINE_PREFIX=/usr/local` or
`--prefix DIR` changes the location). Useful options:

```bash
# Pin a release tag, or force a source build from a branch/commit
curl -fsSL https://raw.githubusercontent.com/nazar-ponomarenko-dots/trine/main/install.sh | bash -s -- --version <tag>
TRINE_REF=main TRINE_FROM_SOURCE=1 curl -fsSL https://raw.githubusercontent.com/nazar-ponomarenko-dots/trine/main/install.sh | bash
# Lean build without C/SQLite (`memory`)
... | bash -s -- --no-default-features
```

From a checkout, the same installer builds local source; these helpers are kept
for convenience:

```bash
./install.sh               # local build + install to ~/.local/bin
./trine.sh                 # same as above (PREFIX=/usr ./trine.sh for another location)
./scripts/install.sh       # run tests + release build + install to /usr/local
```

### Version and updates

There are no semantic version numbers: `trine --version` prints the short git
commit the binary was built from (for example `trine 1a2b3c4`). Interactive
`trine cli` checks `main` once in the background after startup; when upstream
is newer it prints `update available: <commit> (current <commit>) — run: trine
update`. Set `TRINE_UPDATE_CHECK=0` to disable the check.

```bash
trine update               # download installer and reinstall latest main in place
```

---

## Build

```bash
# Default build (includes `memory`: SQLite FTS5 + tree-sitter)
cargo build --release

# Lean build without C dependencies (no-op memory stub)
cargo build --no-default-features
```

---

## Usage

```bash
# One task with the structured Stateless pipeline and verification
cargo run -- run --mode stateless --structured --verify-cmd "cargo test" "Fix the failing test"

# Auto warm-epoch mode, reset epochs at 50% of the window
cargo run -- run --mode auto --epoch-percent 50 "Refactor the parser"

# Stateless with explicit failover and a text-protocol fallback
cargo run -- run --mode stateless --schemaless --fallback google,zai "Add retries"

# Oracle escalation
cargo run -- run --mode stateless --oracle bridge --oracle-url http://127.0.0.1:8001/v1/messages "Debug the race"

# Interactive CLI
cargo run -- cli

# Headless JSON bridge
cargo run -- drive

# Benchmark matrix
cargo run -- bench run --tasks builtin --modes basic,stateless,hybrid@50 --models ollama/qwen2.5-coder
cargo run -- bench report
```

`trine run` exit codes: `0` — task solved; `2` — `VerifyGate` exhausted its repair budget; `1` — other errors.

---

## Configuration

Layered config is loaded from, in increasing priority:

- the data dir `config.toml` (`~/.trine/config.toml`, override with `TRINE_DATA_DIR` or `TRINE_HOME`)
- the workspace `.trine/config.toml`
- `~/.config/trine/config.toml`
- environment overrides (`TRINE_PROVIDER`, `TRINE_API_KEY`)

```toml
[providers.default]
kind = "openai_compat"
base_url = "https://api.openai.com/v1"
model = "gpt-4o-mini"
api_key_env = "OPENAI_API_KEY"
# Optional explicit model list (otherwise discovered).
# models = ["gpt-4o-mini", "gpt-4o"]

[[fallback]]
name = "google"
kind = "gemini"

[modes.hybrid]
epoch_compaction_percent = 50   # alias of epoch_percent
max_context_tokens = 128000

[modes.stateless]
max_packet_tokens = 4500       # alias: target_packet_tokens
reserve_output_tokens = 4096
max_step_retries = 4
auto_model_switch = true   # fail over between models listed in provider's `models`

[modes.stateless.structured]
max_verify_repairs = 3
verify_cmd = "cargo test"

# Per-model profiles: window, max output, tool/cache support, pricing.
# Matched by exact name or prefix against the model id.
[models.profiles."qwen2.5-coder:14b"]
context_window = 8192
max_output_tokens = 4096
supports_tools = true
supports_prompt_cache = false

[models.profiles."gpt-4o"]
input_per_1m = 2.50
cached_per_1m = 1.25
output_per_1m = 10.0

[oracle]
```

---

## Testing

```bash
cargo test                    # unit + integration tests (offline mock SSE)
cargo test --all-features     # enable memory
cargo clippy --all-targets --all-features -- -D warnings
```

---

## License

MIT — see [LICENSE](LICENSE).
