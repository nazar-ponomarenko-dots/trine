# Shared core: Colosseum ⇄ trine

Статус: черновик архитектуры. Цель — общая база, на которой стоят оба харнесса,
при сохранении их философий:

- **trine** («Триада») — минималистичный харнесс с полным функционалом для
  широкого спектра моделей; владеет режимом `stateless` (и `hybrid`/`auto`).
- **Colosseum** — мощный харнесс №1 со своим plain-text протоколом `&`.

Приоритет пользователя: сначала собрать ядро Colosseum в `colo-core` (C), затем
отделить харнессы и одновременно закрепить правильную архитектуру.

**Текущее состояние (2026-12-17):** общее ядро решено делать на C. Ветка
`мерж-trine+colo`, первый коммит `696379b`: `colo-core/` с исходниками
Colosseum (v1.6.10). trine подключает `colo-core` напрямую через
`colo-core-sys`; trine-специфичные функции ядра живут в `colo-core/src/trine-*.c`
(см. `colo-core/README.md`).

## Принципы

1. **Одно направление зависимостей**: `cli → {trine-core, colosseum-core} → agent-core`.
   `agent-core` не знает ни про `&`-протокол, ни про stateless-пакет, ни про промпты.
2. **Протокол-независимое ядро**: типы, события, сессии, учёт контекста, компакция,
   prompt-cache, провайдеры, MCP, skills, память. Всё, что определяет идентичность
   харнесса (петля агента, протокол, промпты, UI), живёт в своём крейте.
3. **Минимализм trine**: без новых внешних зависимостей; перенос C-кода не должен
   тянуть GLib/LuaJIT/libcurl/libcmark в Rust-ядро.
4. **Strangler-миграция**: старый C-фронтенд Colosseum продолжает работать через
   FFI/сайдкар, пока ядро переносится кусками; ничего не переписывается «в один день».
5. **Conformance прежде переноса**: для каждого перенесённого модуля сначала
   фиксируются фикстуры/тесты из `refs/Colosseum/tests/core.c`, потом порт.

## Граф крейтов

```text
crates/
  agent-core/        # общая база, без протокола и промптов
    types, events, session, context, checkpoint, prompt_cache, providers,
    mcp, skills, memory, ledger, pattern, hooks
  colosseum-core/    # философия Colosseum
    protocol (`&` v4.1/v8.0), packs/personas/profile, prompt composer,
    colosseum tools mapping, KV-cache epochs, handover compaction
  trine-core/        # философия trine
    stateless packet assembler, structured pipeline, hybrid/auto loops
  trine-cli/         # бинарь trine + drive bridge
  colosseum-cli/     # бинарь colo / colo-server
  colo-ffi/          # C ABI (staticlib + заголовок) для текущего C TUI/WebUI
```

Пока не поздно, весь перенос можно держать одним Cargo workspace в этом
репозитории; `refs/Colosseum` остаётся эталоном и источником conformance-тестов.

## Граница «общее / своё»

| Общее (`agent-core`) | Colosseum (`colosseum-core`) | trine (`trine-core`) |
|---|---|---|
| типы сообщений, событий, usage | `&`-протокол, completion gate | stateless-пакет, тиры |
| формат сессии/транскрипта | packs, personas, LuaJIT/INI | hybrid/auto epoch, чекпойнт |
| учёт токенов, бюджет | промпт-композер Colosseum | structured pipeline, verify gate |
| MCP-клиент, skills | `&skill_save` самоавторизация | skill-каталог и `skill` tool |
| SSE-адаптеры провайдеров | `&sub`-сворм, `&wait` | subagent tool |
| prompt-cache политика | WebUI, `&`-справка | drive JSON-события |
| память, snapshot, pattern | workspace policy `.colosseum/` | approvals/plan mode |

## Карта C → Rust (по `refs/Colosseum/src`)

| C | строк | куда |
|---|---:|---|
| `protocol.c` | 421 | `colosseum-core::protocol` — **первый слайс** |
| `workspace.c` | 492 | `agent-core` path-policy + `colosseum-core` |
| `snapshot.c` | 204 | `agent-core` (у trine уже есть snapshots) |
| `session.c` | 1 208 | `agent-core` (SQLite журнал) |
| `prompt.c` | 440 | `colosseum-core` |
| `profile.c` / `config.c` / `lua_pack.c` | 2 732 / 1 457 / 1 355 | `colosseum-core` (packs) |
| `tools.c` | 4 416 | `agent-core` traits + маппинг в каждом крейте |
| `llm.c` | 2 797 | `agent-core::providers` (у trine уже Rust-адаптеры) |
| `mcp.c` | 1 920 | `agent-core::mcp` (у trine уже Rust-MCP) |
| `agent.c` | 5 556 | петли: `colosseum-core` и `trine-core` отдельно |
| `gladius.c` | 2 544 | UI/OpenTUI-слой — остаётся C или `colo-ffi` |
| `server.c` | 6 390 | `colosseum-cli` / C-фронтенд |
| `models_db.c` | 5 011 | данные каталога моделей, `agent-core` |
| `main.c` | 1 904 | `colosseum-cli` |
| `updater.c` | 1 089 | `colosseum-cli` (не общее) |
| `themes.c` | 835 | UI, не общее |
| TUI `tui/*.c` | ~12 400 | остаётся C через `colo-ffi` |

## Этапы

1. **Контракт + протокол** (первый слайс): `colosseum-core::protocol` с парсером,
   completion gate и валидатором; conformance-фикстуры из C-тестов.
2. **Чистое ядро без IO**: path-policy, snapshot, session schema, учёт токенов,
   план компакции.
3. **Движок с IO**: провайдеры, MCP, tools, config/profile/packs.
4. **Петли агента**: KV-cache epochs и handover-компакция в `colosseum-core`;
   stateless/hybrid остаются в `trine-core` и используют те же `agent-core`-типы.
5. **Фронтенды**: `colo` (C TUI/WebUI через FFI) и `trine` (TS TUI/drive).
6. **Разделение**: два крейта-продукта на общей базе, отдельные бинари и профили.

## Решение по внедрению (2026-12-18)

Что уже работает на colo-core:

- fs read/write и резолв путей, hashline-хеш, snapshots/undo, exec, transcript;
- **MCP целиком**: `mcp.c` владеет конфигом, транспортами (stdio + Streamable
  HTTP), инициализацией и вызовами; trine-обёртка `McpManager` сохраняет
  `mcp__server__tool`, deferred-каталог, allow/deny и статусы;
- **каталог моделей**: `models_db_context_window` даёт окно контекста для
  моделей, которых нет в ручном реестре trine.

Что осознанно остаётся в trine:

- **провайдеры**: OpenAI-совместимый и Anthropic-стрим идут через C
  (`trine_llm_openai_stream`, `trine_llm_anthropic_stream`: native tool calls,
  thinking + signature, usage, watchdog'и); старый Rust-SSE путь остаётся
  переключателем `TRINE_SSE_BACKEND=rust`. Gemini пока на Rust;
- **петля Colosseum** встроена как `trine_agent_*` (`trine-agent.c`) и
  прогоняется e2e-тестом;
- **петли режимов** (`agent.c` реализует `&`-петлю Colosseum, а не stateless
  packet / hybrid epoch / structured pipeline trine).

Это граница «общее ядро ↔ философия харнесса»: менять её можно только
расширив C-ядро нативными tool-call'ами.

## Прогресс

- [x] `colo-core/src/protocol.c` + `workspace.c` + `snapshot.c` + `session.c` —
  первые C-модули Colosseum перенесены в общее ядро (с заголовками).
- [x] `colo-core/src/trine-fs.c` — точное побайтовое чтение/запись для trine.
- [x] `colo-core/src/trine-hashline.c` — hashline-хеш `LINE#HASH` (xxh32).
- [x] `colo-core/src/trine-snapshot.c` — per-step pre-images для atomic
  rollback/undo; `trine_resolve_workspace_path` в `trine-fs.c`.
- [x] `colo-core/src/trine-exec.c` — изолированная группа процессов,
  idle/hard таймауты, tree kill, capture и spill; `trine_strip_ansi`.
- [x] `colo-core/src/trine-transcript.c` — JSONL-журнал (json-glib), парсинг
  записей, truncate перед последним user-turn, replay с бюджетом символов.
- [x] `colo-core-sys/` — FFI-мост; `FsTools`, `SnapshotStore`, `exec::run`,
  `TranscriptLogger` и `compute_line_hash` работают на C, адаптер удалён.
- [x] Все ранее сделанные компоненты trine переведены на colo-core.
- [x] Петля Colosseum (`agent.c`) встроена в trine через ABI
  `colo-core/src/trine-agent.c`; e2e-тест `tests/colo_agent.rs` прогоняет
  один ход против SSE-сервера.
- [ ] Anthropic/Gemini native dialects в `trine-llm.c`; перенос остальных
  продуктовых слоёв Colosseum (server/TUI/WebUI).

## Риски

- **Async/FFI**: tokio нельзя протаскивать через C ABI; на границе только
  синхронные вызовы и колбэки, IO остаётся у вызывающей стороны.
- **GLib-цикл и LuaJIT** в Colosseum: packs остаются на стороне C до этапа 3.
- **Сборка/упаковка**: CMake + Cargo, Windows-установщик, статическая линковка.
- **Объём**: 42k C в `src` + 12k TUI; полный перенос — месяцы, а не дни.
