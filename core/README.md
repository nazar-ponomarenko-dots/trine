# core

Pure-Rust core engine for trine (crate `trine-core`). No C, no FFI.

The shell (`src/`, crate `trine`) depends on it:

```toml
[dependencies.trine-core]
path = "core"
```

Build and test it on its own:

```sh
cargo test --manifest-path core/Cargo.toml
```

## Contract

The core owns the primitives the shell calls:

| Module | Used for |
|---|---|
| `fs` | exact file IO and workspace path resolution |
| `hashline` | `LINE#HASH` anchors |
| `snapshot` | per-step rollback/undo |
| `exec` | process-group execution with timeouts and spill |
| `transcript` | JSONL session log and replay |
| `mcp` | stdio and Streamable HTTP MCP client |

## Maintenance policy

Keep the core small and primitive: no product policy, no prompts, no UI. A
new primitive needs a test here; shell behaviour stays in the shell. The core
is expected to change rarely and carefully, not to grow a second harness.

## Known differences

- No embedded models.dev catalog: the provider context window is used.
- `strip_ansi` removes full CSI sequences (parameters + intermediates +
  final byte).
