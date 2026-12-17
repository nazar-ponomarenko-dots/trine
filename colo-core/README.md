# colo-core

Shared C core for Colosseum and trine ("Триада").

The goal is one core both harnesses can link, while each keeps its own
philosophy:

- **trine**: minimalist harness for a broad range of models, with its own
  `stateless` dialogue mode.
- **Colosseum**: full-power harness with its own `&` protocol and personas.

The C sources are the base. Ports or bindings in either product must conform
to this core, not the other way around.

## Imported from Colosseum

Verbatim from `refs/Colosseum` (v1.6.10, commit `21dad67`), headers in
`include/`:

| File | Role |
|---|---|
| `src/protocol.c` | `&` plain-text protocol parser, completion gate, validator |
| `src/workspace.c` | confined workspace read/write, path policy |
| `src/snapshot.c` | copy-on-write undo/redo |
| `src/session.c` | SQLite session journal |
| `src/config.c` | XDG config persistence, provider registry |
| `src/profile.c` | protocol profiles, packs, personas |
| `src/prompt.c` | dynamic system-prompt composer |
| `src/llm.c` | OpenAI/Anthropic/Gemini SSE client |
| `src/mcp.c` | MCP client (stdio + Streamable HTTP) |
| `src/lua_pack.c` | LuaJIT pack/persona loader |
| `src/tools.c` | tool executor |
| `src/models_db.c` | embedded models.dev catalog |
| `src/agent.c` | agent loop, KV-cache epochs, compaction |
| `src/gladius.c` | Gladius backend client used by profile/llm |

## trine extensions (`trine-*.c`)

Functions critically needed by trine that do not belong to Colosseum's
original modules. They live as `src/trine-<name>.c` with a matching
`include/trine_<name>.h`, compiled into the same `colo_core` library:

| Extension | Why trine needs it |
|---|---|
| `trine-fs.c` | exact read/write bytes (no line-number rendering, no newline normalization) for hashline state and edits; workspace path resolution (`trine_resolve_workspace_path`) |
| `trine-hashline.c` | `LINE#HASH` anchor hash (xxh32, seed 0, two-char alphabet) shared by both harnesses |
| `trine-snapshot.c` | per-step file pre-images for atomic rollback/undo (exact bytes or "did not exist"), restoring only inside the workspace |
| `trine-exec.c` | isolated process group, idle/hard timeouts, tree kill, output capture and spill-to-artifact |
| `trine-transcript.c` | JSONL session log, entry parsing, last-user truncation and budgeted replay (json-glib) |
| `trine-mcp.c` | trine-facing MCP ABI over `mcp.c`: shared config sync, tool listing, calls |
| `trine-llm.c` | native tool-call streaming for OpenAI-compatible and Anthropic Messages APIs: text/reasoning/tool deltas, signatures, usage, idle and no-progress watchdogs, SSE event joining |
| `trine-agent.c` | the classic Colosseum agent loop as an embeddable ABI: owns Session/Config/Profile/ToolContext and forwards `AgentCallbacks` |

Rules for extensions: prefix the file `trine-`, keep it libc-only when
possible, expose a small C contract in `include/`, and never change the
behaviour of the imported Colosseum files to make an extension fit.

## Build

```sh
cmake -S . -B build -G Ninja
cmake --build build
```

Dependencies: GLib, SQLite, json-glib, libcurl, LuaJIT (plus OpenTUI only for
the product frontends). This produces `libcolo_core.a`; Rust consumers link it
through `colo-core-sys/` (the `colo-ffi` bridge). No product-specific prompt,
UI or agent loop belongs here.

## Rules

- `include/` is the contract; `src/` is the implementation.
- A change to behaviour is a change to the contract: bump the core version.
- Never edit an imported file silently: record the origin and the delta.
- Product code (packs, prompts, TUI, WebUI, drive) stays in the products.
