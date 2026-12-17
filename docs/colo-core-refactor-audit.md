# colo-core: refactor audit

Scope: `colo-core/src` (C) and the Rust modules that call it. Method: measure
top-level function length and count `switch` / `else if` chains per file, then
classify each hotspot as *imported* (never edited) or *ours* (refactored).

## Policy

- Imported Colosseum files are byte-for-byte upstream. A monolith there is an
  upstream problem: fix it in Colosseum, or wrap it behind a narrow ABI.
  Editing it in trine would fork the core.
- trine-specific behaviour goes into `trine-*.c` / `trine-*.rs`, split by
  responsibility, with the contract in `include/`.
- A file with one huge dispatch function is split into one handler per
  concern, not into more files of the same monolith.

## Imported Colosseum hotspots (do not fork)

Longest functions and dispatch chains in the imported sources:

| File · function | lines | issue | disposition |
|---|---:|---|---|
| `agent.c::run_loop` | 522 | the whole turn loop in one function | upstream split; trine only reaches it through `trine_agent_*` |
| `agent.c::agent_compact` | 373 | compaction phases inline | upstream split |
| `agent.c::subagent_thread_fn` | 278 | subagent lifecycle | upstream split |
| `gladius.c::gladius_ensure_ready` | 238 | session/auth/rollover mixed | upstream split |
| `lua_pack.c::lua_pack_load_file` | 197 | INI/Lua parsing mixed | upstream split |
| `llm.c::llm_fetch_models` | 181 | HTTP + JSON + catalog merge | upstream split |
| `profile.c::profile_load_pack_file` | 155 | pack parser | upstream split |
| `profile.c::profile_load_file` | 143 | profile file parser | upstream split |
| `profile.c::profile_set_mode` | 139 | persona resolution | upstream split |
| `llm.c::handle_sse_json` | 100 | provider SSE switch | upstream split |
| `tools.c` | 4416 | 47 `else if` tool dispatch | upstream table-driven handlers |
| `agent.c` | 5556 | 58 `else if` | upstream |
| `profile.c` | 2732 | 48 `else if` | upstream |

Rule: never patch these in `colo-core/src`. If a fix is required, send it to
Colosseum and re-import the file.

## Our code: what was refactored

| Before | After |
|---|---|
| `trine-llm.c` 774 lines: shared SSE plumbing + OpenAI + Anthropic in one file | `trine-llm.c` 519 (shared + OpenAI) and `trine-llm-anthropic.c` 253, contract in `trine-llm-internal.h` |
| `trine_exec_run` 304 lines: spawn + poll + kill + drain + spill | 88 lines of orchestration; `spawn_process`, `pump_streams`, `terminate_process`, `drain_pipe`, `compose_full_log`, `spill_if_needed` |
| `ToolRegistry::call` carried the 50-line `tool_search` branch | `ToolRegistry::search_tools` |

Current longest functions in our C (all single-responsibility):

| File · function | lines |
|---|---:|
| `trine-llm.c::dispatch_openai` | 159 |
| `trine-llm-anthropic.c::dispatch_anthropic` | 140 |
| `trine-transcript.c::trine_transcript_truncate_before_last_user` | 101 |
| `trine-fs.c::trine_resolve_workspace_path` | 96 |
| `trine-exec.c::trine_exec_run` | 88 |

Remaining candidates: `dispatch_openai` / `dispatch_anthropic` can grow one
helper per SSE field group; `trine_transcript_truncate_before_last_user` can
reuse a line-index helper. They are single-purpose parsers today, so the split
is deferred rather than forced.

## Rust

`cargo clippy --all-targets` is clean (0 warnings) after the dedent/char-match/
collapsible-if fixes. `ToolRegistry::call` still owns tool routing; the MCP,
skill and tool_search branches are now methods or one-line delegates.
