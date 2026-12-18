import { C, addLine, addToolStart, addUsage, appendDelta, applyBlockSummary, chat, finalizeDeltas, finishTurn, loadPromptHistory, providers, renderComposerStatus, renderContextPanel, renderEpochCompacted, renderFileDiff, renderHistory, refreshGitPanel, removeQueuedLine, renderNotice, renderStatus, renderTodoCard, renderToolFinished, renderTodos, renderTurnFooter, renderUserMessage, restyleAnswerFences, restoreDraft, rolledBack, saveDraft, session, setBusy, setInputText, setLedgerText, setMcpServers, status, thinkingVisible, views } from "./state.ts"
import { fg, t } from "./state.ts"
import { onApproval, onModelsRefreshed, onSessions, openClassMenu } from "./menus.ts"
import { onClipboardText, onUrlTest } from "./provider_form.ts"
import { promptOpen, promptPaste } from "./text_prompt.ts"
import { refreshWorkspaceFiles } from "./commands.ts"
import { createSummaryFilter } from "./summary.ts"

export let socket: Awaited<ReturnType<typeof Bun.connect>> | null = null

const TERMINAL_RESET =
  "\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?1006l\x1b[?1015l\x1b[?2004l\x1b[?25h\x1b[?1049l"

export function resetTerminal(): void {
  try {
    process.stdout.write(TERMINAL_RESET)
  } catch {
  }
}

export function quitTrine(): void {
  saveDraft()
  send({ type: "quit" })
  try {
    const renderer = views.renderer as unknown as { destroy?: () => void } | null
    renderer?.destroy?.()
  } catch {
  }
  resetTerminal()
  process.exit(0)
}

export function send(value: Record<string, unknown>): void {
  socket?.write(JSON.stringify(value) + "\n")
}

// The summary is not chat text: it titles the current process block. The
// thinking stream gets its own filter so a summary split across thinking and
// answer cannot leak a stray tag or swallow the rest of the reply.
const summaryFilter = createSummaryFilter((text) => applyBlockSummary(text))
const thinkingSummaryFilter = createSummaryFilter((text) => applyBlockSummary(text))

type Handler = (event: Record<string, any>) => void

const handlers: Record<string, Handler> = {
  session(event) {
    status.mode = String(event.mode ?? status.mode)
    status.route = String(event.model ?? "")
    status.handshaken = true
    status.budgetLevel = 0
    renderStatus()
    renderComposerStatus()
  },
  profile(event) {
    status.profile = String(event.label ?? status.profile)
    if (event.mode) status.mode = String(event.mode)
    if (event.turbo !== undefined) status.turbo = Boolean(event.turbo)
    renderStatus()
    renderComposerStatus()
  },
  turbo(event) {
    status.turbo = Boolean(event.on)
    renderStatus()
    renderComposerStatus()
    renderNotice("info", status.turbo ? "⚡ TURBO — no approvals" : "SAFE — ask before mutations")
  },
  context(event) {
    const lines = (event.lines ?? []).map(String)
    renderContextPanel(lines)
  },
  context_stats(event) {
    status.budgetLevel = Number(event.budget_level ?? 0)
    renderStatus()
  },
  epoch_compacted(event) {
    renderEpochCompacted(Number(event.epoch ?? 0), String(event.reason ?? ""))
  },
  text(event) {
    // Never reset between deltas: a tag can be split across events, and the
    // filter holds the partial fragment until it can decide.
    const filtered = summaryFilter.feed(String(event.text ?? ""))
    if (filtered) appendDelta(chat.answer, filtered, C.text, "answer")
  },
  thinking(event) {
    if (!thinkingVisible.value) return
    const filtered = thinkingSummaryFilter.feed(String(event.text ?? ""))
    if (filtered) appendDelta(chat.thinking, filtered, C.muted, "thinking")
  },
  tool_started(event) {
    // A tool call ends the assistant message: an unclosed summary is still
    // the best title we have, so use it instead of swallowing the next text.
    const pending = summaryFilter.flush()
    if (pending) applyBlockSummary(pending)
    thinkingSummaryFilter.flush()
    addToolStart({ name: String(event.name ?? ""), summary: String(event.summary ?? "") })
  },
  tool_finished(event) {
    renderToolFinished(event)
  },
  url_test(event) {
    onUrlTest(Boolean(event.ok), String(event.detail ?? ""), (event.models ?? []).map(String))
  },
  clipboard(event) {
    const text = String(event.text ?? "")
    if (promptOpen()) promptPaste(text)
    else onClipboardText(text)
  },
  queued(event) {
    status.queued = Number(event.count ?? 0)
    status.queueItems = (event.items ?? []).map(String)
    renderStatus()
    renderComposerStatus()
  },
  dequeued(event) {
    status.queued = Number(event.count ?? 0)
    status.queueItems = (event.items ?? []).map(String)
    renderStatus()
    renderComposerStatus()
  },
  rolled_back(event) {
    summaryFilter.reset()
    thinkingSummaryFilter.reset()
    rolledBack(String(event.hash ?? "") || undefined)
  },
  reverted_all(event) {
    addLine(
      t`${fg(C.yellow)("↩ reverted all session changes")}${fg(C.dim)(event.hash ? ` → ${event.hash}` : "")}`,
    )
    renderNotice("info", "all changes reverted — /redo re-applies them")
  },
  rewound_last(event) {
    if (!event.hash && !Number(event.removed)) {
      renderNotice("error", "rewind failed — nothing to roll back")
    }
  },
  provider(event) {
    status.route = `${event.from} -> ${event.to}`
    renderStatus()
    addLine(t`${fg(C.yellow)(`[failover] ${event.from} -> ${event.to} (${event.reason})`)}`)
  },
  usage(event) {
    addUsage({ in: Number(event.in ?? 0), cached: Number(event.cached ?? 0), cacheWrite: Number(event.cache_write ?? 0), out: Number(event.out ?? 0) })
  },
  mcp_status(event) {
    setMcpServers(Array.isArray(event.servers) ? event.servers : [])
  },
  ledger(event) {
    setLedgerText(String(event.text ?? ""))
  },
  approval(event) {
    onApproval(String(event.id ?? ""), String(event.command ?? ""), String(event.detail ?? ""))
  },
  step_error(event) {
    addLine(t`${fg(C.red)(`[step error] ${event.message}`)}`)
  },
  turn_start(event) {
    // A queued prompt begins after the previous turn_done: the UI has to go
    // busy again and show it as a real user message.
    const text = String(event.prompt ?? "")
    if (event.queued && text) {
      // The queued line is replaced by the real user message.
      removeQueuedLine(text)
      renderUserMessage(text)
    }
    summaryFilter.reset()
    thinkingSummaryFilter.reset()
    setBusy(true)
  },
  turn_done() {
    // An unclosed <summary> would otherwise lose the text that followed it.
    const rest = summaryFilter.flush()
    if (rest) appendDelta(chat.answer, rest, C.text, "answer")
    summaryFilter.reset()
    thinkingSummaryFilter.reset()
    restyleAnswerFences()
    renderTurnFooter()
    finalizeDeltas()
    finishTurn()
    setBusy(false)
  },
  turn_result(event) {
    if (event.ok) return
    const reason = String(event.reason ?? "turn ended early")
    renderNotice("error", reason)
  },
notice(event) {
    const level = String(event.level ?? "info")
    const text = String(event.text ?? "")
    const running = /^running in (.+?) mode/.exec(text)
    if (running) {
      status.mode = running[1].trim()
      renderStatus()
      renderComposerStatus()
      return
    }
    renderNotice(level, text)
  },
  mode_changed(event) {
    status.mode = String(event.mode ?? status.mode)
    renderStatus()
    renderComposerStatus()
  },
  history(event) {
    renderHistory(String(event.name ?? "session"), (event.items ?? []) as { role?: string; content?: string }[])
  },
  file_changed(event) {
    renderFileDiff({
      path: String(event.path ?? ""),
      added: Number(event.added ?? 0),
      removed: Number(event.removed ?? 0),
      patch: String(event.patch ?? ""),
    })
  },
  todos(event) {
    renderTodos((event.items ?? []) as { content: string; status: string }[])
  },
  plan_changed(event) {
    status.plan = Boolean(event.on)
    renderStatus()
    renderComposerStatus()
    renderNotice(
      "info",
      status.plan ? "plan mode ON — edit/write blocked" : "plan mode OFF — build",
    )
  },
  sessions(event) {
    onSessions(event.items ?? [])
  },
  model_class_prompt(event) {
    openClassMenu(
      String(event.provider ?? ""),
      String(event.model ?? ""),
      event.current ? String(event.current) : undefined,
    )
  },
  welcome(event) {
    session.workspace = String(event.workspace ?? "")
    status.route = String(event.model ?? "")
    renderStatus()
    refreshWorkspaceFiles()
    loadPromptHistory()
    refreshGitPanel(true)
    renderTodoCard()
    void restoreDraft()
  },

  queue_popped(event) {
    const text = String(event.text ?? "")
    if (views.input && text) setInputText(text)
  },
  providers(event) {
    providers.cache.splice(
      0,
      providers.cache.length,
      ...((event.items ?? []) as {
        name: string
        kind: string
        model: string
        base_url: string
        models?: string[]
      }[]),
    )
    providers.current = String(event.current ?? "")
    for (const provider of providers.cache) {
      if (provider.models?.length) providers.models[provider.name] = [...provider.models]
    }
    if (event.model && providers.cache.some((p) => p.name === providers.current)) {
      status.route = String(event.model)
      renderStatus()
    }
    onModelsRefreshed()
  },
  provider_models(event) {
    providers.models[String(event.provider ?? "")] = (event.items ?? []).map(String)
    onModelsRefreshed()
  },
}

export function handleEvent(line: string): void {
  let event: Record<string, any>
  try {
    event = JSON.parse(line)
  } catch {
    return
  }
  const handler = handlers[String(event.type)]
  if (!handler) return
  try {
    handler(event)
  } catch (error) {
    try {
      addLine(t`${fg(C.red)(`[ui] handler ${event.type} failed: ${error}`)}`)
    } catch {
    }
  }
}

let lineBuf = ""

export async function connect(port: number): Promise<void> {
  socket = await Bun.connect({
    hostname: "127.0.0.1",
    port,
    socket: {
      data(_socket, chunk: Buffer | string) {
        lineBuf += typeof chunk === "string" ? chunk : new TextDecoder().decode(chunk)
        let index: number
        while ((index = lineBuf.indexOf("\n")) >= 0) {
          const line = lineBuf.slice(0, index)
          lineBuf = lineBuf.slice(index + 1)
          if (line.trim()) handleEvent(line)
        }
      },
      error(_socket, error: Error) {
        console.error("drive socket error:", error.message)
        process.exit(1)
      },
    },
  })
}
