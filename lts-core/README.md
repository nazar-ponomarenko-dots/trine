# lts-core

Frozen pure-Rust backend for trine. No C, no FFI, no `colo-core`.

Selected with the `lts` feature:

```sh
cargo build --no-default-features --features lts,memory
```

`lts` and `colo-core` are mutually exclusive (`compile_error!` otherwise);
the default build uses `colo-core`.

## Contract

lts-core mirrors the subset of the C core that trine calls:

| lts-core | C counterpart |
|---|---|
| `fs` | `colo-core/src/trine-fs.c` |
| `hashline` | `colo-core/src/trine-hashline.c` |
| `snapshot` | `colo-core/src/trine-snapshot.c` |
| `exec` | `colo-core/src/trine-exec.c` |
| `transcript` | `colo-core/src/trine-transcript.c` |
| `mcp` | `colo-core/src/trine-mcp.c` + `mcp.c` |

## Maintenance policy

This line is **frozen**: it receives security and correctness fixes only, no
new features and no structural changes. The live line (`colo-core`) keeps
importing Colosseum updates. If a fix is needed here, keep it minimal and add
a regression test.

## Known differences

- No embedded models.dev catalog: `catalog_context_window` returns 0 and the
  provider window is used.
- `strip_ansi` removes full CSI sequences (parameters + intermediates +
  final byte), matching the C extension.
