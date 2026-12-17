# colo-core

Shared C core for Colosseum and trine ("Триада").

This repository slice imports the first Colosseum modules verbatim from
`refs/Colosseum` (v1.6.10, commit `21dad67`):

| File | Origin | Role |
|---|---|---|
| `src/protocol.c` | `src/protocol.c` | `&` plain-text protocol parser, completion gate, validator |
| `src/workspace.c` | `src/workspace.c` | confined workspace read/write, path policy |
| `src/snapshot.c` | `src/snapshot.c` | copy-on-write undo/redo |
| `src/session.c` | `src/session.c` | SQLite session journal |
| `src/config.c` | `src/config.c` | XDG config persistence, provider registry |
| `src/prompt.c` | `src/prompt.c` | dynamic system-prompt composer |
| `include/*.h` | `src/*.h` | headers those files include directly |

The goal is one core that both harnesses can link, while each keeps its own
philosophy:

- **trine**: minimalist harness for a broad range of models, with its own
  `stateless` dialogue mode.
- **Colosseum**: full-power harness with its own `&` protocol and personas.

The C sources are the base. Ports or bindings in either product must conform
to this core, not the other way around.

## trine extensions (`trine-*.c`)

Some functions are critically needed by trine but do not belong to Colosseum's
original modules: exact-byte file IO and the hashline anchor hash. They live
here as `src/trine-<name>.c` with matching `include/trine_<name>.h`, compiled
into the same `colo_core` library:

| Extension | Why trine needs it |
|---|---|
| `trine-fs.c` | exact read/write bytes (no line-number rendering, no newline normalization) for hashline state and edits; workspace path resolution (`trine_resolve_workspace_path`) |
| `trine-hashline.c` | `LINE#HASH` anchor hash (xxh32, seed 0, two-char alphabet) shared by both harnesses |
| `trine-snapshot.c` | per-step file pre-images for atomic rollback/undo (exact bytes or "did not exist"), restoring only inside the workspace |
| `trine-exec.c` | isolated process group, idle/hard timeouts, tree kill, output capture and spill-to-artifact |
| `trine-transcript.c` | JSONL session log, entry parsing, last-user truncation and budgeted replay (json-glib) |

Rules for extensions: prefix the file `trine-`, keep it libc-only when
possible, expose a small C contract in `include/`, and never change the
behaviour of the imported Colosseum files to make an extension fit.

## Build

```sh
cmake -S . -B build -G Ninja
cmake --build build
```

This produces the static library `libcolo_core.a` from the four imported
translation units. Some units reference symbols that still live in Colosseum
(`profile_*`, tool execution); a static library tolerates them, and the next
imports/ABI layer will close the set. No product-specific prompt, UI or agent
loop belongs here.

## Rules

- `include/` is the contract; `src/` is the implementation.
- A change to behaviour is a change to the contract: bump the core version.
- Never edit an imported file silently: record the origin and the delta.
- Product code (packs, prompts, TUI, WebUI, drive) stays in the products.
