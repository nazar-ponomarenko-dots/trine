import { C, addLine, addToolStart, addUsage, appendDelta, chat, finalizeDeltas, providers, renderComposerStatus, renderContextPanel, renderEpochCompacted, renderFileDiff, renderHistory, renderNotice, renderStatus, renderToolFinished, renderTodos, renderTurnFooter, renderUserMessage, restyleAnswerFences, restoreDraft, rolledBack, saveDraft, session, setBusy, setInputText, setLedgerText, status, thinkingVisible, views } from "./state.ts"
import { fg, t } from "./state.ts"
import { onApproval, onModelsRefreshed, onSessions, onUrlTest, openClassMenu } from "./menus.ts"
import { refreshWorkspaceFiles } from "./commands.ts"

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

let summaryBuffer = ""
let inSummary = false
let currentCloseTag = "</summary>"

const SUMMARY_OPEN_TAGS = ["<summary>", "<trine_summary>"]
const SUMMARY_CLOSE_TAGS: Record<string, string> = {
  "<summary>": "</summary>",
  "<trine_summary>": "</trine_summary>",
}

function findOpenTag(buffer: string): { index: number; tag: string } | null {
  let best: { index: number; tag: string } | null = null
  for (const tag of SUMMARY_OPEN_TAGS) {
    const index = buffer.indexOf(tag)
    if (index >= 0 && (!best || index < best.index)) best = { index, tag }
  }
  return best
}

function partialOpenSuffix(buffer: string): string {
  let longest = 0
  for (const tag of SUMMARY_OPEN_TAGS) {
    for (let len = Math.min(tag.length - 1, buffer.length); len > 0; len--) {
      if (buffer.endsWith(tag.slice(0, len))) {
        longest = Math.max(longest, len)
        break
      }
    }
  }
  return buffer.slice(buffer.length - longest)
}

function partialCloseSuffix(buffer: string): string {
  let longest = 0
  for (let len = Math.min(currentCloseTag.length - 1, buffer.length); len > 0; len--) {
    if (buffer.endsWith(currentCloseTag.slice(0, len))) {
      longest = len
      break
    }
  }
  return buffer.slice(buffer.length - longest)
}

function consumeSummaryDelta(input: string): string {
  summaryBuffer += input
  let out = ""
  while (summaryBuffer.length > 0) {
    if (!inSummary) {
      const found = findOpenTag(summaryBuffer)
      if (!found) {
        const keep = partialOpenSuffix(summaryBuffer)
        const emitLen = summaryBuffer.length - keep.length
        out += summaryBuffer.slice(0, emitLen)
        summaryBuffer = keep
        break
      }
      out += summaryBuffer.slice(0, found.index)
      summaryBuffer = summaryBuffer.slice(found.index)
      inSummary = true
      currentCloseTag = SUMMARY_CLOSE_TAGS[found.tag]
    } else {
      const closeIdx = summaryBuffer.indexOf(currentCloseTag)
      if (closeIdx < 0) {
        summaryBuffer = partialCloseSuffix(summaryBuffer)
        break
      }
      summaryBuffer = summaryBuffer.slice(closeIdx + currentCloseTag.length)
      inSummary = false
    }
  }
  return out
}

function resetSummaryFilter(): void {
  summaryBuffer = ""
  inSummary = false
  currentCloseTag = "</summary>"
}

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
    if (!chat.answer.buf && !chat.answer.line) resetSummaryFilter()
    const filtered = consumeSummaryDelta(String(event.text ?? ""))
    if (filtered) appendDelta(chat.answer, filtered, C.text, "answer")
  },
  thinking(event) {
    if (!thinkingVisible.value) return
    appendDelta(chat.thinking, String(event.text ?? ""), C.muted, "thinking")
  },
  tool_started(event) {
    addToolStart({ name: String(event.name ?? ""), summary: String(event.summary ?? "") })
  },
  tool_finished(event) {
    renderToolFinished(event)
  },
  url_test(event) {
    onUrlTest(Boolean(event.ok), String(event.detail ?? ""), (event.models ?? []).map(String))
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
    resetSummaryFilter()
    rolledBack(String(event.hash ?? "") || undefined)
  },
  reverted_all(event) {
    addLine(
      t`${fg(C.yellow)("↩ reverted all session changes")}${fg(C.dim)(event.hash ? ` → ${event.hash}` : "")}`,
    )
    renderNotice("info", "all changes reverted — type a new prompt to redo")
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
    addUsage({ in: Number(event.in ?? 0), cached: Number(event.cached ?? 0), out: Number(event.out ?? 0) })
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
    if (event.queued && text) renderUserMessage(text)
    setBusy(true)
  },
  turn_done() {
    resetSummaryFilter()
    restyleAnswerFences()
    renderTurnFooter()
    finalizeDeltas()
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
