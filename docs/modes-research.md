# Режимы trine: исследование и путь к двум режимам

Цель: оставить пользователю два режима — **stateless** и **auto** — и понять,
чего каждому не хватает, прежде чем убирать `basic` и `hybrid` с поверхности.

Документ фиксирует состояние кода на коммите после `53c3d04` (плюс правки
этого прохода).

## 1. Что есть сейчас

| Режим | Движок | Модель контекста |
|---|---|---|
| `basic` | `src/modes/loop_basic.rs` | растущий транскрипт, как в классическом чате |
| `stateless` | `src/modes/stateless.rs` | каждый шаг — новый пакет, собранный `ContextAssembler` из ledger и наблюдений |
| `hybrid` | `src/modes/hybrid.rs` | тёплая эпоха: cached prefix + append-only tape + компакция |
| `auto` | `src/modes/hybrid.rs` с `auto = true` | то же, но модель обязана писать `<summary>`, а старые ходы сжимаются агрессивнее |

`auto` — не отдельный движок. Это `hybrid` + флаг `auto`: другой системный
суффикс, требование summary, сжатие свежих tool-блоков, порог эпохи по
умолчанию 50% вместо 80%.

## 2. Матрица возможностей

Легенда: ✅ есть, ⚠️ частично или иначе, ❌ нет.

| Возможность | basic | stateless | hybrid | auto |
|---|---|---|---|---|
| Нативные tool calls | ✅ | ✅ | ✅ | ✅ |
| Текстовый протокол (`<trine_action>`) | ❌ | ✅ | ❌ | ❌ |
| Completion gate (отбросить обрезанный хвост) | ✅ | ✅ | ✅ | ✅ |
| Ремонт аргументов tool-call | ✅ | ✅ | ✅ | ✅ |
| Sanitize пар tool-call/result | ✅ | n/a | ✅ | ✅ |
| Guard повторных tool-вызовов | ✅ | ❌ | ✅ | ✅ |
| Guard дегенеративных повторов текста | ✅ | ✅ | ✅ | ✅ |
| No-progress guard по одинаковым результатам | ❌ | ✅ | ❌ | ❌ |
| Продолжение после truncation/empty | ✅ | ✅ | ✅ | ✅ |
| Ограниченные retry провайдера | n/a (выход) | ✅ | ✅ (исправлено) | ✅ (исправлено) |
| Прунинг tool-результатов | ❌ | ✅ (слайсы) | ✅ (сообщения) | ✅ |
| Тиры контекста 30/25/20/15/10 | ❌ | ✅ | ❌ | ❌ |
| Адаптивный бюджет и лестница деградации | ❌ | ✅ | ✅ (порог эпохи) | ✅ |
| Профиль модели (окно, output, tools, cache, цена) | ❌ | ✅ | ✅ | ✅ |
| Компакция эпохи | ❌ | ❌ (пересборка) | ✅ | ✅ |
| Структурированный checkpoint (9 секций) | ❌ | ❌ | ✅ | ✅ |
| Safe cut-point с сохранением пар | ❌ | ❌ | ✅ | ✅ |
| Provider-native compaction | ❌ | ❌ | ✅ | ✅ |
| Prompt-cache pinning | ❌ | ❌ | ✅ | ✅ |
| Cache warmer по экономике | ❌ | ❌ | ✅ | ✅ |
| Калибровка overhead по usage | ❌ | ❌ | ✅ | ✅ |
| Pre-request trigger + circuit breaker | ❌ | ❌ | ✅ | ✅ |
| Handoff/replay бюджет прошлой сессии | ✅ (replay) | ❌ | ✅ | ✅ |
| Структурированный pipeline (plan → guided) | ❌ | ✅ | ❌ | ❌ |
| Verify gate с ограниченным ремонтом | ❌ | ✅ | ✅ (исправлено) | ✅ (исправлено) |
| Авто-эскалация к Oracle | ❌ | ✅ | ❌ | ❌ |
| Чтение памяти (prefetch/retrieval) | ❌ | ✅ | ❌ | ❌ |
| Запись summary эпохи в память | ❌ | ❌ | ✅ | ✅ |
| Обязательный `<summary>` | ❌ | ❌ | ❌ | ✅ |
| Rolling window 10 user-turn | ❌ | ❌ | ✅ | ✅ |
| Общая память между переключениями режима | ❌ | ✅ (`StatelessMemory`) | ⚠️ (только ledger) | ⚠️ (только ledger) |

## 3. stateless: сильные стороны и чего не хватает

### Сильное
- Самый полный «умный» контекст: тиры, дедуп, working set, перечитывание после
  правок, непрерывный retrieval.
- Единственный режим с текстовым протоколом для моделей без native tools.
- Единственный режим со структурированным pipeline и ограниченным verify-loop.
- Единственный режим с no-progress guard и авто-эскалацией к Oracle.
- Модель-зависимый бюджет и политика `free/guided/text`.

### Не хватает
1. **Нет дисциплины summary.** `<summary>` пишется в chronology только если
   модель сама его написала. У auto summary обязателен, и именно он делает
   контекст переносимым между моделями.
2. **Нет экономики prompt-cache.** Есть стабильный cache key, но нет warmer,
   калибровки и breaker. Pinning неприменим (пакет меняется каждый шаг), но
   warmer и метрики могли бы работать.
3. **Нет provider-native compaction / checkpoint / handoff.** Это осознанно:
   stateless пересобирает пакет, а не переигрывает историю. Но при переключении
   на auto state (working set, recent reads, recent prompts) не переносится.
4. **Нет ToolRepeatGuard.** Его заменяет no-progress guard, но повтор с чуть
   другими аргументами и тем же результатом он не поймает.
5. **Verify gate только при `--structured`.** Без structured есть мягкий nudge,
   но нет запуска проверки харнессом.

## 4. auto: сильные стороны и чего не хватает

### Сильное
- Дешёвый долгий диалог: тёплая эпоха, стабильный префикс, компакция,
  checkpoint, cut-point, provider-native compaction.
- Лучшая переносимость между моделями: summary + rolling window.
- Дисциплина prompt-cache: pinning, warmer, калибровка, trigger, breaker.
- Наследует всю epoch-механику hybrid: handoff, replay, trimming, drop thinking.

### Не хватает
1. **Нет текстового протокола.** `supports_native_tools == false` и
   `--schemaless` в auto просто игнорируются. Для слабых/локальных моделей это
   блокер: auto задуман как режим для них, но требует native tools.
2. **Нет structured pipeline.** `--structured` в auto молча ничего не делает:
   plan/guided шаги и verify-loop есть только у stateless.
3. **Нет авто-эскалации к Oracle.** `ask_oracle` как инструмент доступен, но
   после повторного провала verify автоматической эскалации нет.
4. **Нет чтения памяти.** Память только пишется (summary эпохи), retrieval в
   контекст не попадает.
5. **Нет no-progress guard.** Есть repeat guard, но не сравнение подписей
   шагов.
6. **Нет общей памяти с stateless.** `StatelessMemory` и `shared_ledger` живут
   раздельно; переключение режима теряет working set и recent reads.
7. **Summary требуется не везде.** Nudge срабатывает только после шага с
   tool calls; финальный текстовый ответ без summary проходит молча.
8. **`auto_compress_history` вызывается и в обычном hybrid.** Это размывает
   разницу между режимами: rolling window работает у обоих, а обязательный
   summary — только у auto.

## 5. Критичные дефекты, найденные и исправленные

1. **Бесконечные retry провайдера в hybrid/auto.** После не-overflow ошибки цикл
   делал `continue` без счётчика попыток. При `max_steps = UNLIMITED` (значение
   по умолчанию) постоянный сбой провайдера крутил бесконечный цикл запросов.
   Теперь после 5 подряд ошибок ход завершается ошибкой.
2. **Неограниченный ремонт verify gate в hybrid/auto.** Каждый провал
   verify запускал новую эпоху до исчерпания шагов. Теперь не более 3 ремонтов,
   затем `RunOutcome::VerifyFailed`, как в stateless.

Оба исправления покрыты регрессионными тестами:
`persistent_provider_failure_stops_instead_of_looping`,
`failed_verify_is_repaired_only_a_bounded_number_of_times`.

## 6. Тестирование

Существующие наборы:

- `cargo test`: unit + интеграционные mock-SSE;
- `cargo test --no-default-features`: без памяти;
- `cargo test --manifest-path core/Cargo.toml`: ядро;
- `cd tui && bun test`: фронтенд.

Покрытие режимов интеграционными тестами:

| Режим | Интеграционные сценарии |
|---|---|
| basic | read/edit loop; approval для write |
| stateless | e2e одного user-сообщения на шаг; schemaless + rollback; structured plan + verify repair; auto oracle + verify exit code |
| hybrid | epoch compaction с выбрасыванием thinking; failover с чистой эпохой |
| auto | **добавлен**: missing-summary nudge + завершение; плюс unit-тесты rolling window |

Чего всё ещё нет в тестах:
- auto с компакцией эпохи и handoff;
- auto с overflow-лестницей и breaker;
- auto с субагентом;
- переключение stateless → auto в одной сессии;
- auto без native tools (текстовый протокол) — потому что функциональности нет.

## 7. Что нужно, чтобы оставить два режима

### P0
1. Скрыть `basic` и `hybrid` с пользовательской поверхности (`--mode`, меню TUI,
   `/mode`, drive), оставив их внутренними движками для bench/subagent/auto.
2. Довести auto до пригодности на моделях без native tools: либо текстовый
   протокол в hybrid-петле, либо явный автоматический перевод такого хода в
   stateless-профиль `text` с уведомлением.
3. Не игнорировать `--structured`/`--schemaless` молча: либо реализовать, либо
   честно сообщить, что флаг применяется только к stateless.

### P1
4. Перенести summary-дисциплину в stateless (мягко) или сделать её общим
   слоем для обоих режимов.
5. Добавить auto чтение памяти и авто-эскалацию к Oracle.
6. Общая state-модель при переключении режимов: один ledger/working set.
7. No-progress guard в auto.

### P2
8. Prompt-cache метрики и warmer в stateless.
9. ToolRepeatGuard в stateless.
10. Уточнить нейминг: `auto` (режим) против `auto policy` у stateless.
11. Решить судьбу `auto_compress_history` в обычном hybrid.

## 8. Итог

`stateless` уже самодостаточен как «точный, структурированный, инструменты и
verify». `auto` сильнее в долгом диалоге и кэше, но сейчас это hybrid с
summary, а не полноценный второй режим: ему не хватает текстового fallback,
structured-опций, памяти и общей state-модели. После двух критичных
исправлений (retry и verify cap) auto перестал быть опасным на постоянных
ошибках; следующим шагом должен быть текстовый протокол и единая поверхность
из двух режимов.
