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
| `include/*.h` | `src/*.h` | headers those files include directly |

The goal is one core that both harnesses can link, while each keeps its own
philosophy:

- **trine**: minimalist harness for a broad range of models, with its own
  `stateless` dialogue mode.
- **Colosseum**: full-power harness with its own `&` protocol and personas.

The C sources are the base. Ports or bindings in either product must conform
to this core, not the other way around.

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
