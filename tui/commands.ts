import { readdirSync } from "node:fs"
import { C, addLine, chatHistory, providers, renderNotice, resetChat, session, status, thinkingVisible, toolsMode, fg, t, ToolsMode, views } from "./state.ts"
import { quitTrine, send } from "./transport.ts"
import { openHotkeys, openModelsMenu, openOracleModelMenu, openPalette, openProvidersMenu, openQueueMenu, openFindMenu, openSettingsMenu } from "./menus.ts"
import { truncateLine } from "./viewport.ts"
import { redactSecrets } from "./redact.ts"

export interface CommandSpec {
  name: string
  args: string
  desc: string
  argValues?: string[] | (() => string[])
  run: (arg: string) => void
}

function lastCodeBlock(): string | null {
  let end = -1
  let start = -1
  for (let i = chatHistory.length - 1; i >= 0; i--) {
    if (!chatHistory[i].trimStart().startsWith("```")) continue
    if (end < 0) {
      end = i
      continue
    }
    start = i
    break
  }
  if (start < 0 || end <= start) return null
  return chatHistory.slice(start + 1, end).join("\n").trim()
}

function chatMarkdown(): string {
  const head = `# trine chat export\n\nprovider: ${providers.current} · mode: ${status.mode} · workspace: ${session.workspace}\n\n---\n\n`
  // Exports leave the process: never write credentials to disk verbatim.
  return redactSecrets(head + chatHistory.join(""))
}

export const COMMANDS: CommandSpec[] = [
  {
    name: "/models",
    args: "",
    desc: "providers & models menu (discovery, add provider with url test)",
    run: () => openModelsMenu(),
  },
  {
    name: "/providers",
    args: "",
    desc: "manage providers: switch, edit url/key/models, add a new one",
    run: () => openProvidersMenu(),
  },
  {
    name: "/class",
    args: " [weak|medium|strong|frontier]",
    desc: "model capability class (drives window, output, cache and pricing)",
    argValues: ["weak", "medium", "strong", "frontier"],
    run: (arg) => send({ type: "prompt", text: `/class ${arg}`.trim() }),
  },
  {
    name: "/oracle-model",
    args: " [model]",
    desc: "pick the oracle model (menu; or pass an id), separate from the main model",
    run: (arg) => {
      if (arg.trim()) send({ type: "prompt", text: `/oracle-model ${arg.trim()}` })
      else openOracleModelMenu()
    },
  },
  {
    name: "/oracle",
    args: "",
    desc: "oracle status: backend and model",
    run: () => send({ type: "prompt", text: "/oracle" }),
  },
  {
    name: "/provider",
    args: " <name>",
    desc: "switch provider without the menu",
    argValues: () => providers.cache.map((provider) => provider.name),
    run: (arg) => {
      if (!arg) {
        addLine(t`${fg(C.red)("[error] usage: /provider <name>")}`)
        return
      }
      send({ type: "select_provider", name: arg })
    },
  },
  {
    name: "/mode",
    args: " <basic|stateless|hybrid|auto>",
    desc: "execution mode",
    argValues: ["basic", "stateless", "hybrid", "auto"],
    run: (arg) => send({ type: "prompt", text: `/mode ${arg}`.trim() }),
  },
  {
    name: "/structured",
    args: "",
    desc: "toggle structured plan/verify gate",
    run: () => send({ type: "prompt", text: "/structured" }),
  },
  {
    name: "/settings",
    args: "",
    desc: "engine, approvals, context and interface settings",
    run: () => openSettingsMenu(),
  },
  {
    name: "/sessions",
    args: "",
    desc: "recent session transcripts",
    run: () => send({ type: "list_sessions" }),
  },
  {
    name: "/reload",
    args: "",
    desc: "re-read config.toml providers",
    run: () => send({ type: "reload_config" }),
  },
  {
    name: "/queue",
    args: "",
    desc: "manage queued prompts (remove while busy)",
    run: () => openQueueMenu(),
  },
  {
    name: "/find",
    args: "",
    desc: "find in chat (ctrl+f) — jump to a line",
    run: () => openFindMenu(),
  },
  {
    name: "/plan",
    args: "",
    desc: "toggle plan mode (read-only turns, edits blocked)",
    run: () => send({ type: "prompt", text: "/plan" }),
  },
  {
    name: "/init",
    args: "",
    desc: "create/refresh AGENTS.md for this workspace (a full turn)",
    run: () => send({ type: "prompt", text: "/init" }),
  },
  {
    name: "/undo",
    args: "",
    desc: "git rollback to pre-turn checkpoint",
    run: () => send({ type: "prompt", text: "/undo" }),
  },
  {
    name: "/redo",
    args: "",
    desc: "re-apply the turn removed by /undo",
    run: () => send({ type: "prompt", text: "/redo" }),
  },
  {
    name: "/checkpoints",
    args: "",
    desc: "list recent git checkpoints (targets for /undo)",
    run: () => send({ type: "prompt", text: "/checkpoints" }),
  },
  {
    name: "/handoff",
    args: "",
    desc: "close the epoch: keep the state ledger, drop ephemeral noise",
    run: () => send({ type: "prompt", text: "/handoff" }),
  },
  {
    name: "/compact",
    args: "",
    desc: "alias of /handoff (also runs automatically in hybrid)",
    run: () => send({ type: "prompt", text: "/compact" }),
  },
  {
    name: "/context",
    args: "",
    desc: "context breakdown: profile, ledger, reads, steps, usage, cost",
    run: () => send({ type: "prompt", text: "/context" }),
  },
  {
    name: "/turbo",
    args: " [on|off]",
    desc: "toggle SAFE (ask) ↔ ⚡ TURBO (no ask); also shift+tab",
    argValues: ["on", "off"],
    run: (arg) => send({ type: "prompt", text: `/turbo ${arg}`.trim() }),
  },
  {
    name: "/epoch",
    args: " <n>",
    desc: "epoch reset threshold percent (hybrid 80 · auto 50)",
    argValues: ["50", "65", "80", "95"],
    run: (arg) => {
      if (!arg.trim()) {
        addLine(t`${fg(C.red)("[error] usage: /epoch 50|80")}`)
        return
      }
      send({ type: "prompt", text: `/epoch ${arg.trim()}` })
    },
  },
  {
    name: "/new",
    args: "",
    desc: "fresh session: clear chat and usage counters",
    run: () => {
      resetChat()
      send({ type: "prompt", text: "/clear" })
    },
  },
  {
    name: "/clear",
    args: "",
    desc: "clear chat and usage counters",
    run: () => {
      resetChat()
      send({ type: "prompt", text: "/clear" })
    },
  },
  {
    name: "/copy",
    args: " [code]",
    desc: "copy last reply (or `/copy code` — last code block) to the clipboard",
    argValues: ["code"],
    run: (arg) => {
      if (arg.trim() === "code") {
        const code = lastCodeBlock()
        if (!code) {
          addLine(t`${fg(C.dim)("[ui] no code block in the last reply")}`)
          return
        }
        send({ type: "copy_text", text: code })
        return
      }
      send({ type: "copy" })
    },
  },
  {
    name: "/stats",
    args: "",
    desc: "usage totals for this session",
    run: () => {
      addLine(
        t`${fg(C.muted)("usage:")} ${fg(C.violet)(`in=${status.totalIn}`)} ${fg(C.muted)("cached=")}${status.totalCached}${fg(C.muted)(" write=")}${status.totalCacheWrite}${fg(C.muted)(" out=")}${status.totalOut}`,
      )
    },
  },
  {
    name: "/mcp",
    args: "",
    desc: "MCP servers and their tools",
    run: () => {
      if (status.mcpServers.length === 0) {
        addLine(t`${fg(C.muted)("mcp:")} no MCP servers configured`)
        return
      }
      for (const server of status.mcpServers) {
        const state = server.error
          ? fg(C.red)(`${server.status}: ${server.error}`)
          : server.status === "ready"
            ? fg(C.green)(server.status)
            : fg(C.yellow)(server.status)
        addLine(
          t`${fg(C.violet)(server.name)} ${state}${fg(C.muted)(` · tools=${server.tools} resources=${server.resources} prompts=${server.prompts}`)}`,
        )
      }
    },
  },
  {
    name: "/export",
    args: "",
    desc: "save chat log to .trine/chat-export.md",
    run: async () => {
      if (!session.workspace) {
        addLine(t`${fg(C.red)("[error] workspace unknown yet")}`)
        return
      }
      const path = `${session.workspace}/.trine/chat-export.md`
      try {
        await Bun.write(path, chatMarkdown())
        addLine(t`${fg(C.green)(`[ui] chat exported → ${path}`)}`)
      } catch (error) {
        addLine(t`${fg(C.red)(`[error] export: ${error}`)}`)
      }
    },
  },
  {
    name: "/palette",
    args: "",
    desc: "command palette (ctrl+p), как spotlight у omp",
    run: () => openPalette(),
  },
  {
    name: "/tools",
    args: "",
    desc: "cycle tool lines: detailed -> concise -> hidden",
    run: () => {
      const order: ToolsMode[] = ["detailed", "concise", "hidden"]
      toolsMode.value = order[(order.indexOf(toolsMode.value) + 1) % order.length]
      renderNotice("info", `tool lines: ${toolsMode.value}`)
    },
  },
  {
    name: "/thinking",
    args: "",
    desc: "toggle thinking stream visibility",
    run: () => {
      thinkingVisible.value = !thinkingVisible.value
      renderNotice("info", `thinking stream: ${thinkingVisible.value ? "on" : "off"}`)
    },
  },
  {
    name: "/hotkeys",
    args: "",
    desc: "keyboard reference",
    run: () => openHotkeys(),
  },
  {
    name: "/help",
    args: "",
    desc: "command list",
    run: () => {
      addLine(t`${fg(C.muted)("commands:")}`)
      for (const command of COMMANDS) {
        addLine(t`${fg(C.violet)(command.name)}${fg(C.dim)(command.args)} ${fg(C.muted)(`· ${command.desc}`)}`)
      }
    },
  },
  {
    name: "/quit",
    args: "",
    desc: "leave trine",
    run: () => quitTrine(),
  },
]

export function runCommand(text: string): boolean {
  if (!text.startsWith("/")) return false
  const [name, ...rest] = text.split(/\s+/)
  const arg = rest.join(" ")
  const command = COMMANDS.find((c) => c.name === name)
  if (command) {
    void command.run(arg)
    return true
  }
  addLine(t`${fg(C.red)(`[error] unknown command ${name} — try /help`)}`)
  send({ type: "prompt", text })
  return true
}

let workspaceFiles: string[] = []

const SKIP_DIRS = new Set([".git", ".trine", "node_modules", "target", "dist", ".next", "coverage"])

export function refreshWorkspaceFiles(): void {
  const root = session.workspace
  if (!root) return
  const files: string[] = []
  const walk = (dir: string, depth: number): void => {
    if (depth > 4 || files.length >= 500) return
    let entries: import("node:fs").Dirent[]
    try {
      entries = readdirSync(dir, { withFileTypes: true })
    } catch {
      return
    }
    for (const entry of entries) {
      if (files.length >= 500) return
      const rel = `${dir}/${entry.name}`.slice(root.length + 1)
      if (entry.isDirectory()) {
        if (!SKIP_DIRS.has(entry.name) && !entry.name.startsWith(".")) walk(`${dir}/${entry.name}`, depth + 1)
      } else {
        files.push(rel)
      }
    }
  }
  walk(root, 0)
  workspaceFiles = files
}

export interface Suggestion {
  kind: "command" | "arg" | "file"
  value: string
  text: string
  label: string
}

let lastSuggestions: Suggestion[] = []

export function firstSuggestion(): Suggestion | null {
  return lastSuggestions[0] ?? null
}

export function atToken(value: string): { token: string; start: number } | null {
  const idx = value.lastIndexOf("@")
  if (idx < 0) return null
  const before = idx === 0 ? " " : value[idx - 1]
  const token = value.slice(idx)
  if ((before !== " " && before !== "\n") || token.includes(" ")) return null
  return { token, start: idx }
}

function matchScore(query: string, target: string): number | null {
  if (!query) return 1
  const q = query.toLowerCase()
  const t = target.toLowerCase()
  if (t === q) return 1000 - t.length
  if (t.startsWith(q)) return 900 - t.length
  const base = t.slice(t.lastIndexOf("/") + 1)
  if (base === q) return 880 - t.length
  if (base.startsWith(q)) return 800 - t.length
  const boundary = "/-_ ."
  for (let i = 1; i < t.length; i++) {
    if (boundary.includes(t[i - 1]) && t.startsWith(q, i)) return 700 - i
  }
  let from = 0
  let gaps = 0
  for (const char of q) {
    const found = t.indexOf(char, from)
    if (found < 0) return null
    gaps += found - from
    from = found + 1
  }
  return Math.max(1, 400 - gaps * 8 - t.length * 0.1)
}

function byScore<T>(query: string, items: T[], key: (item: T) => string): T[] {
  return items
    .map((item) => ({ item, score: matchScore(query, key(item)) }))
    .filter((entry): entry is { item: T; score: number } => entry.score !== null)
    .sort((a, b) => b.score - a.score)
    .map((entry) => entry.item)
}

function commandSuggestions(value: string): Suggestion[] {
  if (!value.startsWith("/") || /\s/.test(value)) return []
  const matches = byScore(value, COMMANDS, (command) => command.name)
  if (matches.length === 1 && matches[0].name === value) return []
  return matches.slice(0, 8).map((command) => ({
    kind: "command" as const,
    value: command.name,
    text: command.args ? `${command.name} ` : command.name,
    label: `${command.name}${command.args} · ${command.desc}`,
  }))
}

function argSuggestions(value: string): Suggestion[] {
  const parts = /^\/(\S+)\s+(.*)$/.exec(value)
  if (!parts) return []
  const command = COMMANDS.find((spec) => spec.name === `/${parts[1]}`)
  if (!command?.argValues) return []
  const typed = parts[2]
  if (/\s/.test(typed.trim())) return []
  const values = typeof command.argValues === "function" ? command.argValues() : command.argValues
  const matches = byScore(typed, values, (item) => item)
  if (matches.length === 1 && matches[0] === typed) return []
  return matches.slice(0, 8).map((item) => ({
    kind: "arg" as const,
    value: item,
    text: `${command.name} ${item}`,
    label: `${command.name} ${item} · ${command.desc}`,
  }))
}

function fileSuggestions(value: string): Suggestion[] {
  const at = atToken(value)
  if (!at) return []
  const query = at.token.slice(1)
  const prefix = value.slice(0, at.start)
  const scored = workspaceFiles
    .map((file) => ({ file, score: matchScore(query, file) }))
    .filter((entry): entry is { file: string; score: number } => entry.score !== null)
    .sort((a, b) => b.score - a.score || a.file.length - b.file.length)
    .slice(0, 8)
  return scored.map(({ file }) => ({
    kind: "file" as const,
    value: file,
    text: `${prefix}@${file} `,
    label: `@${file} · file`,
  }))
}

function suggestionsForInput(value: string): Suggestion[] {
  if (value.startsWith("/")) {
    return [...commandSuggestions(value), ...argSuggestions(value)]
  }
  return fileSuggestions(value)
}

export function acceptSuggestion(current: string): string | null {
  return suggestionsForInput(current)[0]?.text ?? null
}

export function renderSuggestionLines(value: string, innerWidth: number): string[] {
  const suggestions = suggestionsForInput(value)
  lastSuggestions = suggestions
  return suggestions.map((suggestion) => truncateLine(suggestion.label, innerWidth))
}

export function inputView(): import("@opentui/core").TextareaRenderable | null {
  return views.input
}
