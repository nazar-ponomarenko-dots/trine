# План развития trine на основе разбора референсов

Документ опирается на `docs/harness-gap-analysis.md` (детальное сравнение с Colosseum, crush, fx, oh-my-pi, openclaude, openclaw, pi) и фиксирует состояние после выполнения Спринта 1 (надёжность цикла).

## 0. Исходная точка

Уже реализовано в Спринте 1:
- repair аргументов tool-call и sanitize парности tool-call/result;
- completion gate + truncation salvage для native и schemaless text protocol;
- watchdog-таксономия `Idle` / `NoProgress` и сброс по реальному прогрессу модели;
- loop guards: повторные вызовы инструментов и дегенеративные повторы текста;
- детектор опечаток неизвестного инструмента;
- детерминированные fuzz-тесты SSE, text_protocol, hashline (и исправлены два найденных бага hashline).

## 1. Сводка по референсам: кто что даёт

### 1.1 Colosseum (C)
- **Суть:** плоский текстовый протокол `&cmd … &end`, компактный C-харнесс с ставкой на механику цикла.
- **Сильные идеи:** KV-кэш эпох с primer, 3-фазная компакция с валидируемым handover, read-registry с SHA и «unchanged since step N», COW-undo, path-policy через `openat`, роли субагентов с `owns=`, Lua-паки, фоновые задачи/`&wait`, `&digest` через дешёвую модель.
- **Слабости:** нет полноценного approval-гейта и индекса памяти.
- **Что брать trine:** структурированный handover, safe read-registry, path-policy, фоновые задачи и digest.

### 1.2 crush (Go)
- **Суть:** client/server с HTTP+SSE API/OpenAPI; практичный инженерный агент.
- **Сильные идеи:** измеряемый overhead контекста, safe-cut планирование, pruning со скелетами, durable ledger с цитатами, checkpoints preview/confirm/restore, AST-анализ bash, keyed grants, обратимая редакция секретов, 4-видовая таксономия таймаутов, PTY и background jobs, plugins с lock-файлом.
- **Что брать trine:** pruning/cut-point, keyed grants, AST-безопасность, PTY/фоновые процессы, похожую модель расширений.

### 1.3 fx (Zig)
- **Суть:** самый инженерно строгий референс: контракты, TLA+-спеки, фаззинг, бюджеты производительности.
- **Сильные идеи:** контракт compactor (окно/ledger/records), `toolbox` + BM25-ретрив, provider-native компакция, `read_tool_result` с range/query/search, 26 hooks, mods, ACP + libfx, remote sandbox runner, live steering «Fast Talker».
- **Что брать trine:** формальный контракт компакции, tool search/read_tool_result, hooks, единые «двери» для процессов и сети.

### 1.4 oh-my-pi (TS)
- **Суть:** максимально глубокий по компакции и контексту.
- **Сильные идеи:** shake, pruning с cache-lookback, provider-native компакция, snapcompact, дерево сессий с branch summary, LSP+DAP, eval-ядра Python/JS с tool re-entry, worktree-изоляция субагентов, IRC-mesh, внутренние URL, KDL-каталог моделей.
- **Что брать trine:** многослойные редукторы, дерево сессий, LSP, worktree-изоляцию, структурированные отчёты субагентов.

### 1.5 openclaude (TS, форк Claude Code)
- **Суть:** самый широкий набор продуктовых механик вокруг цикла.
- **Сильные идеи:** многослойные редукторы (budget → snip → microcompact → collapse → auto → reactive → partial) с circuit breaker, streaming tool executor, QueryGuard + interruption trace, 6 режимов прав + auto-классификатор + OS-sandbox, 4 вида hooks (command/prompt/http/agent), plugin marketplace, swarms/teams, repo map с PageRank, bash AST, credential pool, smart routing, gRPC/remote/VS Code.
- **Что брать trine:** слоистую компакцию с circuit breaker, streaming tool executor, режим auto с ревьюером, path/AST-политику, credential pool.

### 1.6 openclaw (TS)
- **Суть:** платформа, а не просто агент.
- **Сильные идеи:** контракт context-engine (ingest/assemble/compact/maintain), структурированный чекпойнт с валидацией и `qualityDegraded`, pruning с cache-TTL и server-side context editing, pinned prefix как тестируемый инвариант, durable subagent registry с yield-handoff, sandbox-бэкенды (Docker/Podman/SSH/…), память с провенансом и dreaming, audit-ledger, QA-пак с coverage-ID.
- **Что брать trine:** чекпойнт-схему, cache-aware pruning, pinning tool-схем, провенанс памяти, durable-реестр детей.

### 1.7 pi (TS)
- **Суть:** самый чистый по расширяемости и слоям; сознательно без субагентов, прав и plan mode.
- **Сильные идеи:** extension events вместо отдельных hooks, пакеты, codemode (QuickJS) + tool search, дерево сессий с проекцией и context_edit, итеративные summary с update-режимом и split-turn, cache warmer с экономическим порогом, ~40 провайдеров с transform-слоем, RPC/SDK/apps, project trust, Docker-пары для evals.
- **Что брать trine:** слой расширений, session tree, cache warmer с экономикой, provider transform-слой, project trust.

## 2. Чем trine отличается от референсов

### 2.1 Где trine сильнее или уникален
- **Hashline `LINE#HASH` strict/lite** — точное обнаружение устаревших правок; у большинства референсов `old_string/new_string` или fuzzy-подход.
- **StateLedger + ContextAssembler с тирами и лестницей деградации** — механизированная сборка контекста с бюджетной лестницей.
- **Structured pipeline + verify gate + oracle-эскалация** — связка «план → шаги → верификация → ремонт → эскалация».
- **Пошаговые снапшоты + shadow-git** — сильная обратимость файловых изменений.
- **FTS5 + tree-sitter память** — сильный локальный индекс.
- **Bench-матрица с chaos injection** — редкая для референсов вещь.
- **Rust-ядро и один бинарник** — скорость и отсутствие Node-зависимости на hot path.
- **Schemaless text protocol** — явная стратегия совместимости.
- **Web UI как настоящий TUI в PTY** — визуально точное зеркало терминала.

### 2.2 Где trine отстаёт
- Нет целых подсистем: **MCP, Skills, Hooks, плагины, LSP, дерево сессий, песочница**.
- Компакция беднее: нет pruning tool-результатов, структурного чекпойнта, cut-point алгоритма и provider-native компакции.
- Нет дисциплины prompt-cache: pinning, метрики, warmer.
- Инструментов меньше: нет PTY, фоновых задач, web search/fetch, vision, структурного ask-user, codemode/tool search.
- Права проще: нет keyed grants, AST-анализа bash, path-policy, auto-режима с ревьюером.
- Субагенты есть базово, но нет фонового реестра, ролей/`owns`, worktree-изоляции и structured отчёта.
- Память без провенанса, decay/MMR и консолидации.
- Конфиг без project trust, hot reload и обратимой редакции секретов.
- Нет embeddability-слоя (ACP/RPC/SDK), хотя `drive.rs` — хорошая основа.

## 3. План развития (после Спринта 1)

Порядок — по ROI и зависимостям: сначала качество контекста и расширяемость, затем корректность/безопасность, сессии/агенты и платформа. Каждый спринт должен быть самостоятельным и проверяемым.

### Спринт 2 — Контекст и prompt-cache (3–4 недели)
**Цель:** меньше токенов, выше точность длинных задач и меньше стоимости кэша.

1. **Слой pruning tool-результатов**
   - `src/core/prune.rs`: budget-aware прунинг старых ToolResult, head/tail скелеты, сохранение первой строки ошибки, spill-указатели; batch-политика `MinimumReclaim`.
   - Подключение в `stateless.rs` и `hybrid.rs` до сборки пакета/компакции.
   - Расширить spill-хранилище `exec.rs` на все tool-результаты.
2. **Структурированный чекпойнт**
   - `src/core/checkpoint.rs`: фиксированная схема (Goal / Pending / In Progress / Next / Done / Decisions / Constraints / Identifiers / Unverified), валидатор, update-режим, защита пар tool-call/result.
   - Перевести `hybrid.rs::compact_epoch` на чекпойнт с фолбэком.
3. **Cut-point и триггеры**
   - Safe-cut по user-turn/assistant-границам, split-turn только на безопасной границе; никогда не рвать пару tool-call/result.
   - Pre-request триггер по бюджету + overflow-триггер + circuit breaker (3 неудачи → cooldown/half-open).
4. **Prompt-cache дисциплина**
   - Pinning набора tools и system-префикса в пределах эпохи.
   - Метрики cache-read/write в `Usage` и TUI.
   - Warmer по экономическому порогу (только если выгода > стоимости).
5. **Провайдерская компакция (после базового слоя)**
   - Калибровка overhead по фактическому usage.
   - Ветка provider-native компакции там, где провайдер умеет.
6. **Тесты и метрики**
   - Golden-тесты чекпойнта на длинной истории, fuzz на cut-point, бенч до/после по токенам, cache hit rate и числу шагов.

**Критерии готовности:** на длинных сессиях packet/usage падает без роста ошибок; pruning и компакция сохраняют валидную парность; cache hit rate измеряется; есть детерминированные тесты.

### Спринт 3 — Расширяемость (4–6 недель)
**Цель:** закрыть главный дефицит — отсутствие внешних возможностей без роста ядра.

1. **Skills (3–5 дней)**
   - `src/skills/`: discovery `SKILL.md` (workspace/global/plugin), YAML-frontmatter, каталог name+description.
   - Инъекция компактного каталога в `modes/instructions.rs`, инструмент `skill` для загрузки по требованию.
2. **MCP-клиент**
   - `src/mcp/`: stdio + HTTP/Streamable HTTP, `initialize`, tools/resources/prompts, пагинация, OAuth/refresh, статусы подключения и backoff.
   - Динамические инструменты `mcp__<server>__<tool>` в `tools/dispatcher.rs`, allow/deny на сервер/инструмент.
   - Конфиг `[mcp.servers.*]` в `core/config.rs`; TUI `/mcp`.
3. **Hooks**
   - `src/hooks/`: matcher'ы и фазы PreToolUse/PostToolUse/PreCompact/и др.; действия allow/deny/ask/rewrite/add-context.
   - Хуки вызываются до проверки прав; таймауты и дедупликация.
4. **Tool search / deferred-каталог**
   - Meta-tool поиска по инструментам (BM25 по описаниям), lazy-загрузка определений.

**Критерии готовности:** MCP-серверы подключаются без пересборки, Skills видны без раздувания промпта, hooks перехватывают вызовы и компакцию, tool search уменьшает размер system/tools.

### Спринт 4 — Права, безопасность и корректность правок (3–4 недели)
**Цель:** сделать автономную работу безопасной и точной.

1. **Права и политика**
   - Keyed grants (инструмент + действие + путь/программа).
   - Path-policy для `.git`, `.env`, `.trine/`, защищённые пути через стабильные компоненты пути.
   - AST-анализ bash для безопасной классификации read-only/мутаций (первый охват: простые команды, pipelines, redirects; сложные случаи — в approval).
   - Режим `auto` с моделью-ревьюером и цитируемыми доказательствами; audit-ledger без секретов.
2. **LSP**
   - `src/lsp/`: JSON-RPC клиент, ленивый запуск серверов по типу файла/корню, кэш документов.
   - Диагностика в результат `edit/write`; инструменты diagnostics/definition/references/rename/symbols.
3. **FS-инструменты**
   - `patch` (unified diff), `mv`, `rm` в trash, multiedit при необходимости.
4. **Тесты**
   - Таблицы опасных/безопасных bash-команд, path traversal, подтверждения грантов; LSP mock-сервер.

**Критерии готовности:** опасные команды не проходят как read-only; правки получают диагностику до финального ответа; права привязаны к конкретным действиям, а не только к режиму.

### Спринт 5 — Сессии, память и субагенты (4–5 недель)
**Цель:** длинные задачи, ветвление и параллельная работа.

1. **Дерево сессий**
   - Расширить `core/transcript.rs` до append-only дерева (`id`/`parent_id`, leaf-указатель, миграция плоских JSONL).
   - Projection с компакцией и context-edit; команды fork/branch/resume/rewind; связь rewind со снапшотами по шагам.
2. **Субагенты**
   - Фоновый реестр детей, dispatch/status/stop/yield-handoff, worktree-изоляция с patch-back.
   - Роли explore/work/review, `owns=globs`, лимиты живых детей, structured-отчёт, cost roll-up.
3. **Память**
   - Провенанс/доверие записей, decay + MMR в ранжировании, консолидация (dreaming) с атомарной заменой.
   - Инструменты `recall/retain` и автоизвлечение фактов.
4. **Тесты**
   - Ветвление/возврат сессии, восстановление после обрыва, изоляция worktree, конкурентная консолидация памяти.

**Критерии готовности:** можно форкнуть/продолжить/переписать ветку без потери истории; субагенты работают в фоне и не засоряют контекст; память имеет источник и убывающую релевантность.

### Спринт 6 — Платформа и инструменты (4+ недель)
**Цель:** превратить trine в платформу, не потеряв Rust-ядро.

1. **Инструменты**
   - PTY-терминал и интерактивные сессии; фоновые задачи с list/output/kill и promotion по таймауту.
   - Web search/fetch с SSRF-guard; vision (изображения в ContentBlock и провайдерах); структурный ask-user (multi-question).
2. **Песочница**
   - Абстракция исполнителя в `exec.rs`: Local/Docker/Ssh; per-command выбор sandbox/local; лимиты и lifecycle контейнеров.
3. **Плагины**
   - Внешние плагины как процессы JSON-RPC по stdio с манифестом и lock-хэшами; внутренний трейт для встроенных/внешних расширений.
4. **Embeddability**
   - ACP/RPC/SDK поверх `drive.rs`; TUI/Web/IDE как клиенты ядра.
5. **Конфиг/доверие/секреты**
   - Project trust для настроек, MCP, skills, плагинов; allowlist проектного конфига; hot reload; обратимая редакция секретов.
   - Миграции doctor.
6. **Eval/QA**
   - Изолированные парные прогоны (with/without feature), Docker/mock-среда, golden/fuzz-корпуса для компакции/протокола, бюджеты производительности в CI.

**Критерии готовности:** внешние инструменты/плагины и песочница работают без изменения ядра; есть изолированные e2e/парные eval-прогоны; конфиг проекта не может молча расширить права.

## 4. Приоритеты и что не делать
- **Сначала расширяемость и контекст, потом платформа:** MCP/plugins/LSP требуют стабильного цикла и инструментов, но Skills и tool search можно внедрять раньше как быстрые wins.
- **Не тащить чужие слабости:** не отказываться от hashline, ledger/тиров, verify gate, снапшотов, FTS5+tree-sitter, bench-chaos и schemaless-протокола ради модных альтернатив.
- **Не добавлять тяжёлые зависимости без нужды:** fuzz и парные eval можно строить на детерминированных генераторах и существующих mock-серверах.
- **Каждый спринт закрывать тестами:** unit + интеграционные сценарии + fuzz там, где парсеры/протоколы.

## 5. Метрики успеха
- **Контекст:** медианный packet/usage и cache hit rate на длинных задачах; доля задач без overflow.
- **Цикл:** число шагов до решения, доля повторных вызовов, число watchdog/repair/pairing срабатываний.
- **Корректность:** доля правок с LSP-диагностикой до ответа, число откатов/регрессий, successful verify rate.
- **Безопасность:** 0 опасных команд, классифицированных как read-only; все approvals/audit воспроизводимы.
- **Расширяемость:** время подключения нового MCP-сервера/скилла/плагина без пересборки ядра.
- **Eval:** стабильность парных прогонов и отсутствие регрессий на golden/fuzz-корпусах.
