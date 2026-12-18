# trine

Compact Rust AI coding harness with a CLI, an optional Bun/OpenTUI frontend, and deterministic context engineering that keeps small local models usable and scales to large-context APIs.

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
| **Core** | `core/` (crate `trine-core`) | exact file IO, path resolution, process execution, MCP client, transcript/replay, snapshots, hashline hashing | CLI, TUI, prompts, agent modes, provider policy |
| **Shell** | `src/` (binary/library `trine`) | CLI, drive, modes (`basic/stateless/hybrid/auto`), tools/dispatcher, hooks, skills, provider adapters, memory | its own duplicate of a core primitive |

The shell calls the core through `trine_core::…`. If a primitive is needed by
both, it belongs in `core/`, not copied into the shell.

---

## Features

### Execution modes (`src/modes/`)

Two modes are offered in the CLI and TUI: **`stateless`** and **`auto`**. Both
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
`--oracle-model`, or `/oracle-model <name>` at runtime in the TUI; the choice is
remembered). The `ask_oracle` brief takes a goal, the exact error, constraints,
what was already tried, and code attached inline (`relevant_code`), by workspace
path (`files`) or as the current diff (`include_diff`). The system prompt tells
the agent when to escalate and what to put in the brief.

### Benchmark runner (`src/bench/`)

Runs a `tasks × modes × models` matrix in isolated sandboxes and collects the five core metrics (`pass_rate`, wall clock, split token usage, cost, loop efficiency). Supports chaos injection, deterministic temperature, and Markdown/JSON/CSV reports persisted to `bench_runs`.

### UI (`tui/`, `src/drive.rs`)

- **Classic CLI** (`trine cli`): a plain line-oriented terminal UI with no full-screen alternate buffer and no mouse handling. It prints the version banner, streams assistant text, shows one line per tool call, asks approvals on stdin, and hides all thinking; `<summary>` blocks are shown by default (`--no-summary` or `/summary off` hides them). It runs the same drive engine as the TUI, so modes, sessions and tools behave identically.
- **OpenTUI frontend** (`tui/`, Bun + `@opentui/core`): streaming text, thinking and tool activity folded into collapsible process blocks (the block title is the model's `<summary>`, or `working…`; click or press enter to expand), live `StateLedger` inspector, usage bar, tool approval modals, model/provider menus, slash commands (`/models`, `/providers`, `/class`, `/mode`, `/structured`, `/oracle`, `/oracle-model`, `/settings`, `/sessions`, `/undo`, `/redo`, `/compact`, `/new`, `/clear`, `/export`, `/help`). `/providers` (and picking a provider in `/models`) opens a provider menu: switch, edit base url / key / default model / model list. The add-provider form offers templates for the common providers and accepts pasted keys and urls (`ctrl+shift+v`). When a model is picked (and on every reopen) the TUI offers its class — weak / medium / strong / frontier — which fills window, output, cache and pricing when no explicit `[models.profiles]` entry matches. The TUI is the full-screen UI (`trine tui`, requires Bun and `tui/node_modules`); `trine cli` is the line-oriented alternative.
- **Headless bridge** (`trine drive`): JSON-lines over stdio or local TCP for external frontends.

---

## Project layout

```text
trine/
├── core/              # core engine (crate `trine-core`): fs, exec, MCP,
│                      # transcript, snapshot, hashline; no CLI, no UI, no modes
├── src/               # shell: CLI, TUI bridge, drive, modes, tools, hooks, skills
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
├── tui/               # Bun + @opentui/core frontend
├── tests/             # integration tests (offline mock SSE server)
└── scripts/           # install script
```

---

## Requirements

- Rust **1.95+** (edition 2024)
- Optional: **Bun** for the OpenTUI frontend
- Optional: a C toolchain (bundled SQLite via `rusqlite` in the default `memory` feature)

---

## Build

```bash
# Default build (includes `memory`: SQLite FTS5 + tree-sitter)
cargo build --release

# Lean build without C dependencies (no-op memory stub)
cargo build --no-default-features

# Install the OpenTUI frontend dependencies
cd tui && bun install
```

Install system-wide (Arch-oriented helper script):

```bash
./scripts/install.sh
```

Or build and install locally, so `trine` just works as a command (installs to
`~/.local/bin`, updates PATH in your shell rc, re-runnable after pulling):

```bash
./trine.sh                 # PREFIX=/usr ./trine.sh for another location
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

# Interactive TUI
cargo run -- tui

# Web TUI: serve the same terminal UI over HTTP for remote machines
cargo run -- web --bind lan --port 8088   # whole LAN: prints shareable URLs
cargo run -- web --bind 0.0.0.0           # same, explicit

# Headless JSON bridge
cargo run -- drive

# Benchmark matrix
cargo run -- bench run --tasks builtin --modes basic,stateless,hybrid@50 --models ollama/qwen2.5-coder
cargo run -- bench report
```

`trine run` exit codes: `0` — task solved; `2` — `VerifyGate` exhausted its repair budget; `1` — other errors.

### Web UI (`trine web`)

`trine web` runs the same TUI in a browser — the server spawns a real `trine tui` in a PTY per client and streams it to xterm.js, so the web view is pixel-identical to the terminal and cannot drift from it.

```bash
trine web                            # 127.0.0.1:8088, random token in the printed URL
trine web --bind lan                 # accept the whole network; prints http://<ip>:port/?token=... for every interface
trine web --bind public              # same as lan, with an extra warning banner
trine web --bind 0.0.0.0 --port 9000 # explicit interface
trine web --token mysecret           # fixed token instead of a random one
trine web --workspace /path/to/ws --rows 40 --cols 160
```

- The URL must carry the token (`/?token=...`); requests without it get `401`. `/health` is open for probes.
- Sessions survive disconnects: locking a phone or losing Wi-Fi keeps the PTY running for up to 15 minutes; reconnecting replays recent output, and the browser auto-reconnects. A newly attached client takes over from the previous one (last client wins).
- The terminal fits the client screen (phones included): the browser reports its size, the PTY is resized live, and the layout re-fits when the on-screen keyboard opens. On phones a key bar adds Esc, Tab, arrows, Home/End, PgUp/PgDn, `^C` and a sticky Ctrl modifier.
- After every reconnect or resize the TUI is forced into a full repaint (SIGWINCH wiggle), so the screen cannot drift out of sync with the agent's view.
- Monospace font stack (ui-monospace → JetBrains Mono → Fira Code → system monospace) with WebGL rendering when available.
- xterm.js and its addons are loaded from a CDN, so the client browser needs internet access.
- Security: anyone with the token can run agent commands on the host. `127.0.0.1` (default) is local-only; `--bind lan`/`public`/`0.0.0.0` expose the port to the network — keep the token secret and put a TLS reverse proxy in front for anything beyond the LAN.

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
