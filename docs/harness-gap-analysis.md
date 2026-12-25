# Анализ пробелов trine относительно 7 референс-харнессов

Документ собран по детальному изучению `refs/`: **Colosseum** (C), **crush** (Go), **fx** (Zig), **oh-my-pi** (TS), **openclaude** (TS), **openclaw** (TS), **pi** (TS), и сравнению с текущим состоянием trine (Rust, ~28.5k LOC + tui ~9.3k LOC).

Цель — ответить на вопрос: **что добавить или чего не хватает в trine**. Порядок — по влиянию на качество агентского цикла, а не по объёму кода в референсах.

---

## 0. TL;DR — 15 самых важных пунктов

| # | Пробел | Есть у | Приоритет |
|---|---|---|---|
| 1 | **MCP-клиент** (stdio/HTTP, tools/resources/prompts, OAuth) | все 7 | P0 |
| 2 | **Skills** (SKILL.md, каталог в промпте + загрузка по требованию) | все 7 | P0 |
| 3 | **Hooks / lifecycle-события** (PreToolUse, PostToolUse, PreCompact, …) | 6 из 7 | P0 |
| 4 | **Плагины/расширения** (сторонние tools, команды, провайдеры) | все 7 | P0 |
| 5 | **Структурированная компакция** (валидируемый чекпойнт вместо свободного summary) | все 7 | P0 |
| 6 | **Слой прунинга tool-результатов** (до компакции, cache-aware) | 5 из 7 | P0 |
| 7 | **LSP** (диагностика в edit/write, definition/references/rename) | crush, omp, openclaude | P0 |
| 8 | **Дерево сессий** (fork/branch/resume/rewind + branch summary) | omp, openclaude, openclaw, pi | P0 |
| 9 | **Песочница исполнения** (Docker/SSH/remote runner) | fx, openclaude, openclaw | P0 |
| 10 | **Embeddability** (ACP / RPC / SDK / HTTP-сервер) | 5 из 7 | P1 |
| 11 | **PTY-терминал и фоновые задачи** как инструменты | 5 из 7 | P1 |
| 12 | **Web search/fetch** + vision (изображения) | 6 из 7 | P1 |
| 13 | **Дисциплина prompt-cache** (breakpoints, метрики, warmer) | все 7 | P1 |
| 14 | **Структурированный ask-user** (multi-question, не только yes/no) | 5 из 7 | P1 |
| 15 | **Code mode / tool search** (deferred-каталог инструментов) | 5 из 7 | P1 |

---

## 1. Методика и охват

Каждый референс разобран по единой схеме: точка входа и архитектура, затем инвентарь по областям (контекст/компакция, инструменты, провайдеры, права/песочница, MCP, субагенты, skills/plugins/hooks, сессии/память, UI, конфиг, бенчмарки), затем список пробелов с указанием `file:line`.

Что важно понимать про сами референсы:

- **fx** и **openclaw** — самые инженерно зрелые (fx: ~90 TLA+-спек, фаззинг, бюджеты производительности, PGSO; openclaw: контракт context-engine, durable-субагенты, sandbox-бэкенды, память с провенансом).
- **openclaude** и **oh-my-pi** — самые глубокие по *компакции и контексту* (многослойные редукторы, provider-native компакция, дерево сессий).
- **crush** и **Colosseum** — самые полезные по *практическим механикам* (cut-point планирование, ledger, 3-фазный handover, KV-кэш эпохи, фоновые задачи).
- **pi** — самый чистый по *расширяемости и слоям* (extension events, codemode, пакеты), но сознательно без субагентов и прав.

trine сегодня: CLI + TUI(OpenTUI) + web(PTY) + drive-мост; режимы basic/stateless/hybrid/auto; StateLedger + ContextAssembler с тирами и лестницей деградации; hashline-якоря; process-group bash; снапшоты + shadow-git; FTS5+tree-sitter; FallbackPool/ModelPool; bench-матрица с chaos.

---

## 2. Сводная матрица

Легенда: ✅ есть полноценно · ⚠️ частично/иначе · ❌ нет.

| Возможность | trine | Colo | crush | fx | omp | oclaude | oclaw | pi |
|---|---|---|---|---|---|---|---|---|
| MCP-клиент | ❌ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| MCP-сервер | ❌ | ❌ | ❌ | ❌ | ❌ | ✅ | ✅ | ❌ |
| Hooks / lifecycle | ❌ | ⚠️ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| Skills (SKILL.md) | ❌ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| Плагины / пакеты | ❌ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| LSP | ❌ | ❌ | ✅ | ❌ | ✅ | ✅ | ❌ | ❌ |
| Sandbox (ОС/remote) | ❌ | ⚠️ | ❌ | ⚠️ | ⚠️ | ✅ | ✅ | ⚠️ |
| Дерево сессий | ❌ | ❌ | ❌ | ✅ | ✅ | ✅ | ✅ | ✅ |
| Resume / fork | ⚠️ | ❌ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| Структурная компакция | ⚠️ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| Прунинг tool-результатов | ❌ | ⚠️ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| Prompt-cache дисциплина | ⚠️ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| PTY-терминал | ❌ | ❌ | ✅ | ✅ | ⚠️ | ✅ | ✅ | ❌ |
| Фоновые задачи | ❌ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ❌ |
| Web search/fetch | ❌ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ❌ |
| Vision (изображения) | ❌ | ✅ | ✅ | ⚠️ | ✅ | ✅ | ✅ | ⚠️ |
| ask-user (структурный) | ❌ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ⚠️ |
| Code mode / tool search | ❌ | ❌ | ❌ | ✅ | ⚠️ | ✅ | ✅ | ✅ |
| Субагенты (глубина) | ⚠️ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ❌ |
| ACP / RPC / SDK | ⚠️ | ❌ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| Loop detection | ⚠️ | ⚠️ | ✅ | ❌ | ❌ | ✅ | ✅ | ❌ |
| Eval / QA | ⚠️ | ⚠️ | ❌ | ✅ | ✅ | ⚠️ | ✅ | ✅ |
| Память (индекс) | ✅ | ❌ | ⚠️ | ❌ | ✅ | ✅ | ✅ | ⚠️ |
| Repo map (PageRank) | ❌ | ❌ | ❌ | ❌ | ❌ | ✅ | ❌ | ❌ |
| Cost tracking | ✅ | ❌ | ✅ | ❌ | ✅ | ✅ | ✅ | ✅ |
| Hashline-якоря | ✅ | ❌ | ❌ | ❌ | ✅ | ❌ | ⚠️ | ❌ |
| Plan mode | ✅ | ❌ | ✅ | ❌ | ✅ | ✅ | ❌ | ❌ |
| Todo | ✅ | ✅ | ✅ | ❌ | ✅ | ✅ | ⚠️ | ❌ |

---

## 3. P0 — целые отсутствующие подсистемы

### 3.1 MCP-клиент

**Есть у всех семи.** Это самый крупный разрыв: у trine закрытый набор из 9 инструментов, внешние tool-серверы подключить нельзя.

Что реализуют референсы:
- Транспорты: stdio, HTTP/Streamable HTTP, SSE (legacy), WebSocket у openclaude.
- Протокол: `initialize`/`initialized` (с терпимостью к stateless-серверам), tools/resources/prompts, пагинация, notifications о смене списка, elicitation, subscriptions, MRTR (fx), tasks (openclaude).
- OAuth: discovery, dynamic client registration, refresh, device code (fx, crush, omp, openclaude, openclaw, pi).
- Конфиг: user/workspace scope, reconciliation запущенных серверов с конфигом, generation-счётчики против stale-подключений (crush), lazy stdio start (openclaw).
- Бюджеты: лимиты схем инструментов и описаний серверов (fx `context_limits`), лимит размера вывода (pi `output-limit.ts`).
- UI: `/mcp` в TUI, CLI `mcp add/remove/login` (crush, pi, openclaw).

Куда в trine:
- Новый модуль `src/mcp/` (client, transport, protocol, auth, registry) по образцу `src/providers/`: трейт `McpClient`, состояние `idle/connecting/ready/backoff/failed`, как в `fx src/mcp/core/engine.zig:21-25`.
- Интеграция с `src/tools/dispatcher.rs`: динамические определения инструментов `mcp__<server>__<tool>` (схема pi `src/naming.ts`), допуск/права через тот же `call()`.
- Конфиг: `[mcp.servers.*]` в `src/core/config.rs` (транспорт, command/url, env, scopes, allow/deny tools).
- TUI: `/mcp` в `tui/menus.ts` + события в `tui/transport.ts`.
- Безопасность: подтверждение доверия к проекту перед запуском серверов из `.trine/` (см. 5.5).

Оценка: крупная фича, 3–4 недели на минимально полный stdio+HTTP клиент с OAuth.

### 3.2 Skills

**Есть у всех семи**, и все делают одно и то же: в промпт идёт только компактный каталог (name + description + path), полный текст читается по требованию.

- Стандарт: `SKILL.md` с YAML-frontmatter (Agent Skills). Корни: `.trine/skills`, `~/.trine/skills`, `.agents/skills`, `~/.agents/skills` (+ plugin-provided).
- Прецедент источников: workspace > global > addon > built-in (Colosseum `src/tools.c:3358`, `docs/skills.md`).
- Валидация, дедуп коллизий, gitignore-aware обход (pi `core/skills.ts:420`).
- Принудительный вызов `/skill:name` (pi), workshop с историей и undo (openclaw).

Куда в trine:
- `src/skills/` (discovery, parse frontmatter, catalog).
- Инъекция каталога в `src/modes/instructions.rs::build_turn_prompt_with` — рядом с `todo::render_prompt_block`.
- Инструмент `skill` (read full instructions on demand) в `src/tools/dispatcher.rs`.
- В TUI — автодополнение `/skill:`.

Оценка: 3–5 дней. Высокий ROI: дешёвый способ наращивать возможности без роста промпта.

### 3.3 Hooks / lifecycle-события

**Есть у 6 из 7** (у Colosseum — через event-handler в паках).

- fx: 26 событий (`src/hooks/event.zig:6-31`), умеют deny/ask/rewrite input/output/add context.
- crush: 12 событий, parallel + timeouts + dedup, протокол совместим с Claude Code (`internal/hooks/events.go:6`).
- openclaude: 4 вида хуков — `command`, `prompt` (LLM-судья), `http`, `agent` (`src/schemas/hooks.ts:40-155`).
- openclaw: типизированные plugin-hooks (`before_tool_call`, `after_compaction`, …).
- pi: хуки = события расширений.

Куда в trine:
- `src/hooks/` с движком и matcher'ами; точки вызова — там же, где сейчас эмитятся события: `src/core/events.rs` (`AgentEvent` уже содержит почти нужный набор), `src/tools/dispatcher.rs::call`, `src/modes/*.rs`.
- Хуки должны выполняться **до** проверки прав (как `hookedTool` в crush `internal/agent/hooked_tool.go:54`), уметь `allow/deny/halt`, переписывать аргументы и результат.
- Конфиг `[[hooks]]` с `event`, `matcher`, `command`, `timeout`.

Оценка: 1–2 недели. Даёт пользователям политику и инъекцию контекста без форка.

### 3.4 Плагины / расширения

**Есть у всех семи**, формы разные: INI+LuaJIT паки (Colosseum), bash-плагины с lock-файлом (crush), «mods» с манифестом и MCP-серверами (fx), TypeScript-модули с полным lifecycle (omp, pi), пакеты с маркетплейсом (openclaude, openclaw).

Общая идея: плагин может регистрировать инструменты, команды, провайдеров, MCP-серверы, skills, UI-компоненты и подписываться на события.

Куда в trine: в Rust безопаснее всего —
- Внешние плагины как **процессы** (JSON-RPC по stdio), а не динамические библиотеки: переиспользовать транспортный слой из 3.1.
- Внутренний трейт `Extension` вокруг `ToolRegistry`, `Config`, `EventSink` — для встроенных и для внешних.
- Манифест `plugin.toml` + lock с хэшами (схема crush `internal/plugins`).

Оценка: 3–4 недели; можно отложить, если сначала сделать MCP (MCP покрывает 80% кейсов «добавить инструмент»).

### 3.5 LSP

**Есть у crush, omp, openclaude.** У trine есть tree-sitter-индекс, но нет языкового сервера — модель не видит ошибок типов после правки.

- Автодискавери серверов по типу файла/маркерам корня, ленивый старт (crush `internal/lsp/manager.go:39`).
- Диагностика подмешивается в результат `read/edit/write` (crush `view.go:266`; omp `workspace/willRenameFiles`).
- Инструменты: `definition`, `references`, `rename`, `replace_symbol`, `symbols`, `call_hierarchy`, `diagnostics`, `restart`.

Куда в trine:
- `src/lsp/` (клиент JSON-RPC, менеджер серверов, кэш документов).
- Хук в `src/tools/fs.rs::edit`/`write`: после записи — запросить диагностику и добавить в `ToolOutcome.content`.
- Новые tools в `src/tools/dispatcher.rs`.
- Источник конфигурации — `[lsp.servers.*]`.

Оценка: 2–3 недели. Самый большой множитель корректности правок после hashline.

### 3.6 Дерево сессий (fork/branch/resume/rewind)

**Есть у omp, openclaude, openclaw, pi.** У trine `src/core/transcript.rs` — плоский JSONL + реплей, а `/undo`/`/redo` — про состояние файлов, не про диалог.

- Append-only JSONL-дерево: каждая запись `id`/`parentId`, leaf-указатель = активная ветка (pi `core/session-manager.ts:999`, omp `docs/session.md`).
- Проекция: `buildContextEntries` применяет последнюю компакцию и `context_edit`-записи (pi `session-manager.ts:476,546`).
- Fork/clone/branch + branch summary при уходе с ветки (omp `branch-summarization.ts`, pi `branchWithSummary`).
- Crash-safety: версия схемы, CRC-кадры, reserve/cutback, fsync (fx `session_manager/schema.zig:4-31`, `log.zig:397-484`); writer-fence против stale-записи (openclaw `expectedWriterRunId`).
- Resume/fork/rewind + per-message file-history (openclaude `fileHistory.ts:219`).

Куда в trine:
- Расширить `src/core/transcript.rs` до дерева (поле `parent_id`, leaf, миграция старых файлов).
- `src/drive.rs`: `list_sessions`/`resume` уже есть — добавить `fork`, `branch`, `tree`.
- Связать `/rewind` с file-history: снапшоты trine уже пошаговые, нужен индекс «сообщение → шаг».

Оценка: 2–3 недели.

### 3.7 Песочница исполнения

**Полноценно у openclaude (`@anthropic-ai/sandbox-runtime`) и openclaw (Docker/Podman/SSH/OpenShell/Crabbox).** У fx — remote runner, у omp — worktree-изоляция, у Colosseum — path-policy + pinned dirfd.

- Режимы доступа к workspace, read-only монтирования, network mode, persistent exec, lifecycle контейнеров (openclaw `src/agents/sandbox/docker.ts:122`).
- Per-command решение «запускать в песочнице или локально» (openclaude `shouldUseSandbox.ts`).

Куда в trine: абстракция backend'а в `src/tools/exec.rs` (`Local` | `Docker` | `Ssh`), конфиг `[sandbox]`. Process-group механика уже правильная — меняется только место запуска.

Оценка: 2 недели на Docker-бэкенд, дальше по спросу.

---

## 4. P1 — глубина в том, что у trine уже есть

### 4.1 Контекст и компакция — главный разрыв по качеству

trine: epoch-компакция по порогу + лестница деградации. Референсы делают **несколько ортогональных редукторов**, каждый под свой режим отказа.

**(a) Прунинг tool-результатов до компакции.**
- crush `prune.go:98`: старый вывод → однострочный скелет (head/tail, указатель на spill-файл, первая строка ошибки), batch-продвижение `MinimumReclaim` для сохранения кэша.
- omp `pruning.ts:452,537`: superseded/useless elision с учётом prompt-cache lookback.
- openclaw `docs/concepts/session-pruning.md`: soft-trim (4k→1.5k+1.5k) под cache-TTL, затем hard-clear на ~50%, проекция персистится в транскрипт; на Anthropic API-key — server-side `clear_tool_uses`.
- fx `tool_result_limits.zig`: 64 KiB inline, 16 KiB для внешнего вывода, head/tail-маркеры; spill в `result_store.zig` + инструмент `read_tool_result` (range/query/search).

→ В trine: новый `src/core/prune.rs`, вызывать в `stateless.rs`/`hybrid.rs` перед сборкой пакета. Спил у trine уже есть в `exec.rs`, но только для bash — расширить на все tool-результаты.

**(b) Структурированный чекпойнт вместо свободного summary.**
- openclaw `docs/concepts/compaction.md:51-103`: фиксированные заголовки (Goal, Pending asks, In progress, Next, Done, Decisions, Constraints, Exact identifiers, Unverified), бюджет 6k токенов, rewrite при перерасходе, **in-place update** предыдущего чекпойнта с выбросом старейших Done, verbatim user-сообщения, пары tool-call/result не рвутся, `qualityDegraded` в UI.
- Colosseum `src/agent.c:3588`: 3 фазы — `§compact → &handover` с 7-секционной схемой и валидацией + один проход коррекции; отдельный stateless-суммаризатор с 4 проходами сжатия и chunked merge; механический фолбэк; пересборка эпохи из 9 секций A–I.
- pi `compaction.ts:509,542`: фиксированный markdown (Goal/Constraints/Progress/Decisions/Next Steps/Critical Context), **update-промпт** сливает новое в старый summary, split-turn получает второй prefix-summary.
- omp `docs/compaction.md`: summary / update-summary / split-turn prefix summary + provider-native.

→ В trine: переписать `hybrid.rs::compact_epoch` на валидируемый чекпойнт с фиксированной схемой и update-режимом; добавить `src/core/checkpoint.rs` со схемой и валидатором.

**(c) Cut-point алгоритм.**
- crush `compaction.go:273`: tail-бюджет как доля окна, предпочтение границам user-turn, **split turn по safe-cut** (где у каждого tool call есть результат), prefix sums O(n).
- pi `compaction.ts:448`: обратный проход с накоплением токенов, резка только на user/assistant/bash/summary, никогда на tool result.
- openclaw `compaction-cut-point.ts:29`: CJK-aware оценка, 2k токенов на изображение.

→ В trine: `hybrid.rs` сейчас режет по проценту окна; нужен явный cut-point с safe-boundary и сохранением пар.

**(d) Измеряемый overhead и provider-native компакция.**
- crush `compaction.go:110`: overhead = реальный prompt_tokens провайдера минус оценка сообщений, а не догадка.
- omp: Anthropic on-demand compaction, OpenAI `/responses/compact` V1 и V2 streaming, Bedrock shaping; воспроизведение подписанного payload.
- fx: provider-native compaction item.

→ В trine: `StepBudget::resolve` уже считает окно; добавить калибровку по фактическому usage (trine его получает) и ветку «провайдер умеет компактить сам».

**(e) Механические редукторы без LLM.**
- omp `shake.ts:974`: progressive shake — relevance-scored регионы, dead-weight elision → структурная компакция → полная элизия → collapse обменов, с защищённым недавним окном.
- openclaude: snip (модель помечает спаны), context-collapse (проекция с risk-score), microcompact через cache-editing без инвалидации префикса.
- fx: BM25-ранжирование того, что оставить.

→ В trine: хотя бы «shake» как дешёвый первый шаг перед дорогой суммаризацией. Это главный урок: **дешёвые обратимые редукции перед дорогой**.

**(f) Триггеры.**
- openclaw: 4 триггера — pre-request на min(85%, окно−reserve), `/compact`, overflow (compact once, retry once), первый запрос после истечения кэша.
- openclaude: auto-compact с circuit breaker (3 подряд неудачи → 5 мин cooldown, half-open), reactive compact на реальный 413, partial compact.
- omp: idle maintenance за 5 с до истечения cache TTL.

→ В trine: `is_context_overflow` уже есть; добавить pre-request оценку и circuit breaker.

### 4.2 Prompt-cache дисциплина

У trine есть тёплый префикс эпохи — правильная основа, но нет активного управления.

- crush: cache-control на system и последних сообщениях + **cache warmer** в фоне во время долгих tool-прогонов (`agent.go:2224`, `cache_warmer.go`).
- pi: `CacheWarmer` переотправляет запрос с cap=1 токен перед истечением TTL, **только если экономика положительна** (`continuationProbability * missCost - warmCost`), режимы off/streaming/idle.
- openclaude: явные breakpoints (`addCacheBreakpoints` `claude.ts:3657`) + метрики и детекция обрыва кэша (`cacheStatsTracker`, `promptCacheBreakDetection`).
- openclaw: **pinning** tool-схем и system-промпта на всю серию; при изменении набора — отказ в вызове вместо инвалидации префикса, и это закреплено тестом `agent-tools.prefix-stability.test.ts`.
- Colosseum: стабильный `prompt_cache_key` + калибровочный primer на старте эпохи.
- fx: provider-native compaction сохраняет префикс.

→ В trine: `src/providers/anthropic.rs` уже ставит `cache_control`; добавить (1) pinning набора tools в пределах эпохи, (2) метрики cache read/write в `Usage` и TUI, (3) warmer с экономическим порогом.

### 4.3 Инструменты: что добавить

| Инструмент | Есть у | Куда в trine |
|---|---|---|
| **PTY-терминал** (интерактивные сессии, REPL, полноэкранные программы) | crush `terminal.go:116`, fx `shell.zig:49`, omp, openclaude | `src/tools/exec.rs` + новый `terminal` tool |
| **Фоновые задачи** (`job_list/output/kill`) + promotion по таймауту | Colosseum `&bg/&bglog/&bgkill`, crush, fx, omp, openclaude | реестр задач в `exec.rs` |
| **`&wait` / таймеры** | Colosseum `do_wait`, fx `monitor` | в цикл режимов |
| **web_search / web_fetch** с SSRF-guard | 6 из 7 | `src/tools/web.rs` |
| **vision** (изображения в сообщении модели) | Colosseum `&look`, crush, omp, openclaude, openclaw | `ContentBlock::Image` в `core/types.rs` + провайдеры |
| **`&patch` (unified diff), `mv`, `rm` в trash** | Colosseum `tools.c:1131,1624,1668` | `src/tools/fs.rs` |
| **структурный ask-user** (2–5 опций, multi-select) | Colosseum `&ask`, crush `question.go:16`, fx, omp, openclaude | расширить `ApprovalRequired` в `core/events.rs` |
| **`digest`** — спросить дешёвую модель о большом логе | Colosseum `tools.c:3033` | поверх `oracle`/subagent |
| **toolbox / tool_search** (deferred-каталог, BM25) | fx `capability_retrieval.zig`, pi `tool-search`, openclaude `ToolSearchTool`, openclaw | новый meta-tool + ранжирование |
| **codemode** (JS-песочница, где единственная возможность — вызов tools) | pi `codemode/vm.ts`, openclaude `REPLTool`, openclaw | отдельная фича, QuickJS/Rhai |
| **multiedit** (атомарные мультиправки) | crush `multiedit.go:55` | расширить `EditOp` |

### 4.4 Субагенты

trine уже умеет `mode` и `model` на ребёнка — это больше, чем у многих. Чего нет:

- **Фон/асинхронность**: `agent_dispatch/send/stop/status` (crush `agent_dispatch.go:33`), `sessions_spawn/yield` с durable-реестром (openclaw `subagent-yield-handoff.md`), named persistent children с mailbox (fx `subagent/tool_host.zig`).
- **Изоляция через worktree** с patch-back (omp `isolation-runner.ts`, openclaude worktree tools).
- **Роли и владение**: `explore`/`work`/`review` с read-only, `owns=globs` и проверкой пересечения (Colosseum `agent.c:2029`), лимиты ≤5 живых / ≤4 запущенных.
- **Ревью-цикл** с plateau-детекцией (Colosseum ≤3 раунда, better/same/worse).
- **Структурированный отчёт** по схеме (omp `structured-subagent.ts`), а не свободный текст.
- **Cost roll-up** и per-child effort (crush, fx).
- **Меж-агентная почта** (omp IRC mesh, openclaude SendMessage/teams).

→ В trine: расширить `src/modes/subagent.rs` (реестр детей, фоновый запуск, `owns`, роли, схема отчёта) + `src/drive.rs` для событий детей.

### 4.5 Провайдеры

trine: 3 семейства + пулы. Чего не хватает:

- **Repair/нормализация tool-call**: `packages/tool-call-repair/` (openclaw), streaming JSON parser (pi `streaming-json.ts:109`), harmony/DSML-утечки (omp), promotion текста в tool-call (openclaw).
- **Парность tool-call/result**: синтез отсутствующих результатов, классификация парности (openclaw `tool-result-pairing.ts:147`). У trine после отмены/компакции это реальный риск 400.
- **Watchdog-таксономия**: отдельно «idle между чанками» и «нет прогресса модели», keepalive не считается прогрессом (openclaw `llm-idle-timeout.ts:153`; crush 4 вида таймаутов `request_guard.go:13`).
- **Параметрическая лестница**: на 400/422 сбрасывать неподдерживаемые параметры по одному и запоминать per-model (Colosseum `llm.c:2158`).
- **Credential pool / rotation** (openclaude `credentialPool.ts:17`) и OAuth-провайдеры (crush, pi, openclaw).
- **Smart routing** по сложности хода (openclaude `smartRouting/index.ts:40`), virtual models с состоянием на ветке (pi `virtual-models.ts:84`).
- **Constrained/grammar sampling** (pi `constrained-sampling.ts:132`).
- **Каталог моделей как данные**: KDL-правила с отказом при неоднозначности (omp `catalog/src/compat/rules/`), дескрипторы интеграций (openclaude `integrations/descriptors.ts`).

→ В trine: (1) repair + pairing — обязательно и дёшево; (2) watchdog-таксономия в `providers/openai.rs`/`anthropic.rs`; (3) параметрическая лестница в `pool.rs`; (4) каталог — расширить `core/model_profiles.rs` до декларативного формата.

### 4.6 Права и аппрувы

trine: safe/turbo + plan mode. Референсы глубже:

- Режимы: `deny/allowlist/ask/auto/full` (openclaw), 6 внешних + auto (openclaude), `ask/auto/full-access` (fx), `always-ask/write/yolo` (omp), normal/yolo/sysadmin (crush).
- **Keyed grants**: грант привязан к инструменту+действию+пути, для bash — к программе (crush `permission.go:314`), к реальному пути и хэшу содержимого (openclaw `exec-approval-binding.ts`).
- **AST-анализ команд**: read-only классификация с per-command flag-политикой, чтобы `ls $(rm -rf /)` не считалось `ls` (crush `safe.go:93`, openclaude `bashSecurity.ts` 2.9k строк, `readOnlyValidation.ts`).
- **Auto-режим как модель-ревьюер**: rationale + цитируемое evidence, отказ без доказательств (fx `auto_classifier.zig`, openclaude `yoloClassifier.ts:60`).
- **Path-policy**: защита `.git`, `.env`, `.trine/` через pinned dirfd (`openat`) (Colosseum `workspace.c:154,227`).
- **Audit-ledger**: метаданные решений без промптов и аргументов (openclaw `audit-event-store.ts:241`).

→ В trine: (1) keyed grants + AST-анализ в `src/tools/exec.rs`; (2) path-policy в `fs.rs::resolve_workspace_path` (сейчас только escape-проверка); (3) режим `auto` с ревьюером поверх `oracle`; (4) audit-журнал в `.trine/`.

### 4.7 Память

trine лидирует по индексу (FTS5 + tree-sitter), но отстаёт по **курированию**:

- **Провенанс и доверие**: origin-классы в колонках, карантин недоверенного (openclaw `memory-architecture.md:75-115`).
- **Консолидация («dreaming»)**: кандидаты → модель → атомарная замена файла с optimistic concurrency (openclaw `dreaming-consolidation.ts:385`).
- **Гибридный retrieval**: merge lexical+vector, temporal decay (half-life 30 дней), MMR, project boost (openclaw `hybrid.ts:75,278`).
- **Инструменты памяти**: `retain/recall/reflect/memory_edit/learn` (omp).
- **Авто-извлечение фактов** + фоновая сессионная память форк-субагентом (openclaude).
- **Векторный индекс** (openclaude `memdir/vectorIndex.ts`).

→ В trine: добавить в `src/memory/mod.rs` провенанс/доверие, decay+MMR в ранжирование, инструменты `recall`/`retain`, и фоновую консолидацию.

---

## 5. P2 — инженерное качество и надёжность

### 5.1 Надёжность протокола
- **Completion gate и truncation salvage**: на `finish=length` отбросить незавершённый последний блок и назвать его (Colosseum `protocol.c:340-363`).
- **Детектор опечаток** в командах (Levenshtein, Colosseum `protocol.c:42`).
- **Семантика зависимостей батча**: провал мутации прерывает последующие мутации, но не независимые чтения (Colosseum `agent.h:204`).
- **`streaming tool executor`**: запуск read-only инструментов по мере прихода tool_use, буферизация в порядке прихода, sibling-abort (openclaude `StreamingToolExecutor.ts:53`).
- **`QueryGuard`**: idle timeout, bounded leases, hard max, трассировка прерываний (openclaude `QueryGuard.ts:48`).

### 5.2 Loop detection
У trine есть `progress_digest` в stateless. Добавить:
- tool-repeat guard: note на 3, stop на 20, исключения для «повторяемых» инструментов (openclaw `tool-repeat-guard.ts:8`).
- assistant repetition guard: доминирующие повторяющиеся строки / sliding window (openclaw `repetition-guard.ts:5`).
- SHA-256 сигнатуры взаимодействий (crush `loop_detection.go:19`).

### 5.3 Eval / QA
- **fx**: ~90 TLA+-спек с planted defects, 166 E2E через tmux, десятки fuzz-таргетов с корпусами, бюджеты производительности в CI, PGSO.
- **pi**: `packages/evals` — Docker-изолированные парные «руки», docs-lift методология.
- **openclaw**: YAML-пак сценариев с coverage-ID и maturity-scorecard.
- **omp**: metaharness (Harbor, TS-edit, SnapCompact, Scope) + dashboard.
- **Colosseum**: 5 C-задач с независимыми hidden-грэйдерами.

→ В trine: к bench-матрице добавить (1) изоляцию (Docker/песочница), (2) парные прогоны (with/without feature), (3) fuzz-таргеты на парсеры (SSE, hashline, text_protocol, protocol), (4) golden-тесты на компакцию.

### 5.4 Процессы
- cgroups, OOM-score, kill-tree, persistent exec (openclaw `src/process/`).
- Единая «дверь» для процессов и сети (fx `process_group.zig`, `net_proxy.zig`).
- У trine `exec.rs` уже сильный (setsid, /proc-скан, SIGTERM→SIGKILL) — дельта небольшая: cgroup-лимиты и фоновый lifecycle.

### 5.5 Конфиг и доверие
- **Allowlist для проектного конфига**: репозиторий не может менять права и провайдера (fx `config_runtime.zig:3193`).
- **Project trust**: сохранённое иерархическое решение, гейтящее настройки, MCP, расширения, skills (pi `trust-manager.ts:217`).
- **Doctor-миграции** вместо legacy-читателей (openclaw).
- **Hot reload** конфига (crush, openclaw).
- **Секреты**: обратимая редакция с HMAC-плейсхолдерами и восстановлением; запрет правок, раскрывающих секрет (crush `redact.go:248`). У trine `secrets.rs` — только one-way.

---

## 6. Где trine уже впереди — не регрессировать

Это тоже результат сравнения, и это важно: не всё надо копировать.

| Актив trine | Почему лучше |
|---|---|
| **Hashline `LINE#HASH` + content-addressed edit (strict/lite)** | Точное обнаружение устаревших правок; у большинства референсов `old_string/new_string` или fuzzy-Levenshtein (openclaw `edit-diff.ts`), у Colosseum — SHA-реестр без якорей. |
| **StateLedger + ContextAssembler с тирами и деградацией** | Более механизировано, чем auto-summarize у crush/pi; ближе всего fx/openclaw, но у них нет тиров 30/25/20/15/10. |
| **Structured pipeline + verify gate + oracle-эскалация** | Уникальная связка «план → шаги → верификация → ремонт → эскалация». |
| **Пошаговые снапшоты + shadow-git чекпойнты** | Сильнее file-history у openclaude и COW-undo у Colosseum. |
| **FTS5 + tree-sitter память** | У fx/openclaw/pi память беднее по индексу (у openclaw — курирование, у trine — поиск). |
| **Bench-матрица с chaos injection** | Нет ни у crush, ни у openclaude, ни у Colosseum. |
| **Rust-ядро** | Производительность и отсутствие Node-зависимости на hot path. |
| **Schemaless text protocol** | Явная стратегия совместимости; у остальных — native + repair. |
| **Web UI как настоящий TUI в PTY** | Пиксель-в-пиксель с терминалом; у pi/openclaw — отдельные приложения, у crush/fx — API. |

---

## 7. Дорожная карта

Порядок выбран так, чтобы каждый спринт давал самостоятельную ценность и опирался на предыдущий.

**Спринт 1 — Надёжность цикла (2–3 недели)**
1. Парность tool-call/result + repair аргументов (4.5).
2. Watchdog-таксономия (idle vs progress).
3. Completion gate + truncation salvage + детектор опечаток (5.1).
4. Loop guards (5.2).
5. Тесты: fuzz на SSE/hashline/text_protocol.

**Спринт 2 — Контекст (3–4 недели)**
1. Прунинг tool-результатов + spill для всех инструментов (4.1a).
2. Структурированный чекпойнт с валидацией и update-режимом (4.1b).
3. Cut-point с safe-boundary и сохранением пар (4.1c).
4. Pre-request триггер + circuit breaker (4.1f).
5. Prompt-cache pinning + метрики + warmer (4.2).

**Спринт 3 — Расширяемость (4–6 недель)**
1. Skills (3.2) — быстрый выигрыш.
2. MCP-клиент stdio+HTTP (3.1).
3. Hooks (3.3).
4. Tool search / deferred-каталог (4.3).

**Спринт 4 — Корректность правок (2–3 недели)**
1. LSP-клиент + диагностика в edit/write (3.5).
2. Инструменты definition/references/rename/diagnostics.
3. Path-policy + AST-анализ bash + keyed grants (4.6).

**Спринт 5 — Сессии и агенты (3–4 недели)**
1. Дерево сессий + fork/branch/resume (3.6).
2. Субагенты: фон, реестр, роли, `owns`, схема отчёта (4.4).
3. Worktree-изоляция детей.

**Спринт 6 — Платформа (4+ недель)**
1. Sandbox-бэкенды (3.7).
2. ACP/RPC/SDK поверх `drive.rs` (3.6/4.5).
3. Плагины (3.4).
4. Память: провенанс, decay/MMR, консолидация (4.7).
5. Eval: изоляция, парные прогоны, fuzz (5.3).

---

## 8. Приложение: кратко по референсам

**Colosseum (C).** Плоский текстовый протокол `&cmd…&end` + `§`-ответы. Сильнейшие идеи: KV-кэш-эпохи с primer, 3-фазная компакция с валидируемым handover, read-registry с SHA и «unchanged since step N», COW-undo, path-policy через `openat`, роли субагентов с `owns=`, Lua-паки с watcher'ами, фоновые задачи и `&wait`, `&digest` через дешёвую модель. Слабое: нет approval-гейта, нет индекса памяти.

**crush (Go).** Client/server с HTTP+SSE API и OpenAPI. Сильнейшие идеи: измеряемый overhead окна, safe-cut планирование, pruning со скелетами, durable ledger с цитатами, preview/confirm/restore чекпойнтов, AST-безопасность bash, keyed grants, обратимая редакция секретов, 4-видовая таксономия таймаутов, background jobs, PTY-терминал, plugins с lock-файлом.

**fx (Zig).** Самый инженерно строгий. Контракт compactor с окном/ledger/records, `toolbox` + BM25-ретрив, provider-native компакция, `read_tool_result` с поиском по всем прошлым ходам, hooks на 26 событий, mods, ACP + libfx (Node/WASM), remote sandbox runner, live steering с отдельной «Fast Talker» моделью, TLA+/fuzz/бюджеты, единые «двери» для процессов и сети.

**oh-my-pi (TS).** Самый глубокий по компакции: shake, pruning с cache-lookback, provider-native (Anthropic/OpenAI/Bedrock), snapcompact (PNG-фреймы), дерево сессий с branch summary, LSP+DAP, eval-ядра Python/JS с tool re-entry, worktree-изоляция субагентов, IRC-mesh, внутренние URL (21 схема), KDL-каталог моделей, встроенный bash+coreutils.

**openclaude (TS).** Форк Claude Code. Многослойные редукторы (budget → snip → microcompact → collapse → auto → reactive → partial) с circuit breaker, streaming tool executor, QueryGuard + interruption trace, 6 режимов прав + auto-классификатор + OS-sandbox, 4 вида хуков, плагины с маркетплейсом, swarms/teams, repo map с PageRank, bash AST (2.9k строк), credential pool, smart routing, gRPC/remote/VS Code.

**openclaw (TS).** Платформа, не просто харнесс. Контракт context-engine (ingest/assemble/compact/maintain), структурированный чекпойнт с валидацией и `qualityDegraded`, отдельный слой pruning с cache-TTL и server-side context editing, pinned prefix как тестируемый инвариант, durable subagent registry с yield-handoff, sandbox-бэкенды, память с провенансом и dreaming, audit-ledger, QA-пак с coverage-ID.

**pi (TS).** Самый чистый по слоям и расширяемости. Extension events вместо отдельных hooks, пакеты `pi install`, codemode (QuickJS) + tool search, дерево сессий с проекцией и context_edit, итеративные summary с update-режимом и split-turn, cache warmer с экономикой, ~40 провайдеров с transform-слоем, RPC/SDK/apps, project trust, evals с Docker-парами. Сознательно без субагентов, прав и plan mode.
