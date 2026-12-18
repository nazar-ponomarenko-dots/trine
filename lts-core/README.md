# lts-core

Frozen pure-Rust backend for trine. No C, no FFI.

It is the only runtime backend:

```sh
cargo build                 # default (memory feature)
cargo build --no-default-features
```

## Contract

lts-core mirrors the subset of the C core that trine calls:

| Module | Used for |
|---|---|
| `fs` | exact file IO and workspace path resolution |
| `hashline` | `LINE#HASH` anchors |
| `snapshot` | per-step rollback/undo |
| `exec` | process-group execution with timeouts and spill |
| `transcript` | JSONL session log and replay |
| `mcp` | stdio and Streamable HTTP MCP client |

## Maintenance policy

This line is **frozen**: it receives security and correctness fixes only, no
new features and no structural changes. If a fix is needed, keep it minimal
and add a regression test.

## Known differences

- No embedded models.dev catalog: the provider context window is used.
- `strip_ansi` removes full CSI sequences (parameters + intermediates +
  final byte).
