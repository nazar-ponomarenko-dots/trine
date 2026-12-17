import {
  BoxRenderable,
  TextRenderable,
  bg,
  bold,
  fg,
  t,
  C,
  providers,
  userMessages,
  views,
  renderNotice,
  chatLinesForFind,
  jumpToLine,
  setInputText,
  status,
  thinkingVisible,
  toolsMode,
} from "./state.ts"
import { COMMANDS } from "./commands.ts"
import { openAddProviderForm, resizeProviderForm } from "./provider_form.ts"
import { padDisplay } from "./wrap.ts"
import { openTextPrompt } from "./text_prompt.ts"
import { parseModels } from "./provider_templates.ts"
import { send } from "./transport.ts"
import { runCommand } from "./commands.ts"
import {
  clampOverlaySize,
  commandPreview,
  computeViewport,
  endSelection,
  homeSelection,
  moveSelection,
  pageSelection,
  scrollIndicator,
  truncateLine,
} from "./viewport.ts"

export interface MenuItem {
  name: string
  description: string
  run: () => void
  header?: boolean
}

interface Menu {
  root: BoxRenderable
  titleLine: TextRenderable
  filterLine: TextRenderable
  list: BoxRenderable
  footerLine: TextRenderable
  items: MenuItem[]
  highlight: number
  offset: number
  filter: string
  title: string
  hint: string
  desiredWidth: number
  desiredHeight: number
  innerWidth: number
  visibleRows: number
  sticky?: boolean
}

export let menu: Menu | null = null

const MENU_CHROME_ROWS = 3

function termSize(): { width: number; height: number } {
  const renderer = views.renderer
  return { width: Math.max(1, renderer?.width ?? 80), height: Math.max(1, renderer?.height ?? 24) }
}

function closeMenu(): void {
  if (!menu) return
  views.renderer!.root.remove(menu.root)
  menu = null
  views.input?.focus()
}

function applyMenuLayout(target: Menu): void {
  const { width, height } = termSize()
  const size = clampOverlaySize({
    termWidth: width,
    termHeight: height,
    desiredWidth: target.desiredWidth,
    desiredHeight: target.desiredHeight,
    chromeRows: MENU_CHROME_ROWS,
  })
  target.root.width = size.boxWidth
  target.root.height = size.boxHeight
  target.root.left = Math.max(0, Math.floor((width - size.boxWidth) / 2))
  target.root.top = Math.max(0, Math.floor((height - size.boxHeight) / 2))
  target.visibleRows = size.visibleRows
  target.innerWidth = Math.max(10, size.boxWidth - 2)
}

function openMenu(
  title: string,
  hint: string,
  options: { width?: number; height?: number } = {},
): Menu {
  closeMenu()
  const renderer = views.renderer!
  const root = new BoxRenderable(renderer, {
    position: "absolute",
    left: 0,
    top: 0,
    width: 1,
    height: 1,
    backgroundColor: C.view,
    zIndex: 90,
    flexDirection: "column",
    paddingLeft: 1,
    paddingRight: 1,
    overflow: "hidden",
    minHeight: 0,
  })
  const titleLine = new TextRenderable(renderer, {
    height: 1,
    content: "",
    wrapMode: "none",
    truncate: true,
  })
  const filterLine = new TextRenderable(renderer, {
    height: 1,
    content: "",
    wrapMode: "none",
    truncate: true,
  })
  const list = new BoxRenderable(renderer, {
    flexGrow: 1,
    flexShrink: 1,
    minHeight: 0,
    backgroundColor: C.view,
    flexDirection: "column",
    overflow: "hidden",
  })
  const footerLine = new TextRenderable(renderer, {
    height: 1,
    content: "",
    wrapMode: "none",
    truncate: true,
  })
  root.add(titleLine)
  root.add(filterLine)
  root.add(list)
  root.add(footerLine)
  renderer.root.add(root)
  views.input?.blur()
  setInputText("")
  menu = {
    root,
    titleLine,
    filterLine,
    list,
    footerLine,
    items: [],
    highlight: 0,
    offset: 0,
    filter: "",
    title,
    hint,
    desiredWidth: options.width ?? 76,
    desiredHeight: options.height ?? 20,
    innerWidth: 70,
    visibleRows: 10,
  }
  renderMenu()
  return menu
}

export function renderMenu(): void {
  const target = menu
  if (!target) return
  applyMenuLayout(target)
  const inner = target.innerWidth
  const hintRoom = Math.min(target.hint.length, Math.floor(inner * 0.5))
  const title = truncateLine(target.title, Math.max(6, inner - hintRoom - 2))
  const showHint = inner - title.length - 3 >= 8
  target.titleLine.content = showHint
    ? t`${fg(C.violet)(bold(title))} ${fg(C.dim)(truncateLine(target.hint, inner - title.length - 3))}`
    : t`${fg(C.violet)(bold(truncateLine(target.title, inner)))}`
  target.filterLine.content = t`${fg(C.dim)("filter: ")}${fg(C.text)(truncateLine(target.filter, Math.max(4, inner - 12)))}${fg(C.violet)("▌")}`

  const needle = target.filter.trim().toLowerCase()
  const visible = target.items.filter(
    (item) =>
      !needle ||
      item.name.toLowerCase().includes(needle) ||
      item.description.toLowerCase().includes(needle),
  )

  const view = computeViewport(visible.length, target.highlight, target.visibleRows, target.offset)
  target.highlight = view.selected
  target.offset = view.offset

  for (const child of target.list.getChildren()) target.list.remove(child)
  for (let index = view.offset; index < view.offset + view.visibleRows && index < visible.length; index++) {
    const item = visible[index]
    const selected = index === view.selected
    const content = item.header
      ? t`${fg(C.violet)(bold(truncateLine(item.name, inner)))}`
      : selected
        ?
          t`${fg(C.bg)(bg(C.violet)(bold(` ${truncateLine(`${item.name} · ${item.description}`, Math.max(4, inner - 2))} `)))}`
        : (() => {
            const nameWidth = Math.max(8, Math.floor(inner * 0.55))
            // A fixed name column keeps every description on one vertical
            // line, the way a Swiss grid aligns a caption column.
            const name = padDisplay(truncateLine(item.name, nameWidth), nameWidth)
            const desc = truncateLine(item.description, Math.max(4, inner - nameWidth - 3))
            return t`${fg(C.text)(name)} ${fg(C.muted)(`· ${desc}`)}`
          })()
    const row = new TextRenderable(views.renderer!, {
      content,
      height: 1,
      wrapMode: "none",
      truncate: true,
    })
    // Menu rows are controls: a click must not start a text selection.
    row.selectable = false
    if (!item.header) {
      const itemIndex = index
      row.onMouseDown = () => {
        const current = menu
        if (!current || current.items[itemIndex] !== item) return
        current.highlight = itemIndex
        const close = !current.sticky
        if (close) closeMenu()
        item.run()
        if (menu && !close) renderMenu()
      }
      // Hover follows the pointer, so mouse users see what a click will pick.
      row.onMouseMove = () => {
        const current = menu
        if (!current || current.highlight === itemIndex) return
        current.highlight = itemIndex
        renderMenu()
      }
      row.onMouseOver = () => views.renderer?.setMousePointer("pointer")
      row.onMouseOut = () => views.renderer?.setMousePointer("default")
    }
    target.list.add(row)
  }

  const indicator = scrollIndicator(view.selected, view.total, view.offset, view.visibleRows)
  const hidden = visible.length === 0 && needle ? "no matches" : ""
  target.footerLine.content = t`${fg(C.dim)(indicator)}${hidden ? fg(C.yellow)(` · ${hidden}`) : ""}`
  target.items = visible
  // The wheel moves the highlight, so it works over every row and blank area.
  target.root.onMouseScroll = (event) => {
    if (event.type !== "scroll" || !event.scroll?.direction) return
    const direction = event.scroll.direction
    if (direction !== "up" && direction !== "down") return
    const step = Math.max(1, Math.min(3, target.visibleRows))
    target.highlight = moveSelection(
      target.highlight,
      target.items.length,
      direction === "up" ? -step : step,
    )
    renderMenu()
    event.stopPropagation()
  }
}

export function menuOpen(): boolean {
  return menu !== null
}

/** Close the active menu (click outside acts as a backdrop). */
export function dismissMenu(): void {
  closeMenu()
}

/** Whether a screen coordinate falls inside the menu box. */
export function menuContains(x: number, y: number): boolean {
  const target = menu
  if (!target) return false
  const { x: rootX, y: rootY, width, height } = target.root
  return x >= rootX && x < rootX + width && y >= rootY && y < rootY + height
}

export function menuKeyInput(key: {
  name: string
  sequence?: string
  ctrl?: boolean
  meta?: boolean
}): void {
  const target = menu
  if (!target) return
  const total = target.items.length
  if (key.name === "escape") {
    closeMenu()
    return
  }
  if (key.name === "up") {
    target.highlight = moveSelection(target.highlight, total, -1)
  } else if (key.name === "down") {
    target.highlight = moveSelection(target.highlight, total, 1)
  } else if (key.name === "pageup") {
    target.highlight = pageSelection(target.highlight, total, target.visibleRows, -1)
  } else if (key.name === "pagedown") {
    target.highlight = pageSelection(target.highlight, total, target.visibleRows, 1)
  } else if (key.name === "home") {
    target.highlight = homeSelection(total)
  } else if (key.name === "end") {
    target.highlight = endSelection(total)
  } else if (key.name === "return" || key.name === "enter") {
    const chosen = target.items[target.highlight]
    if (chosen) {
      const close = !target.sticky
      if (close) closeMenu()
      chosen.run()
      if (menu && !close) renderMenu()
      return
    }
  } else if (key.name === "backspace") {
    target.filter = target.filter.slice(0, -1)
    target.highlight = 0
    target.offset = 0
  } else if (
    key.sequence &&
    key.sequence.length === 1 &&
    key.sequence >= " " &&
    !key.ctrl &&
    !key.meta
  ) {
    target.filter += key.sequence
    target.highlight = 0
    target.offset = 0
  }
  renderMenu()
}

/** Paste into the open menu's filter (bracketed paste is intercepted globally). */
export function menuPaste(text: string): void {
  if (!menu) return
  const flat = text.replace(/\s+/g, " ").trim()
  if (!flat) return
  menu.filter += flat
  menu.highlight = 0
  menu.offset = 0
  renderMenu()
}

export function openModelsMenu(): void {
  const m = openMenu("providers & models", "· enter select · add custom · esc close", {
    width: 80,
    height: 22,
  })
  void m
  fillModelsMenu()
  send({ type: "providers_list" })
  for (const provider of providers.cache) {
    send({ type: "discover_models", name: provider.name })
  }
}

export function fillModelsMenu(): void {
  if (!menu || menu.title !== "providers & models") return
  const items: MenuItem[] = []
  for (const provider of providers.cache) {
    items.push({
      name: `◆ ${provider.name}`,
      description: `${provider.kind} · ${provider.model} · ${provider.base_url}`,
      run: () => openProviderActions(provider.name, "models"),
    })
    const seen = new Set<string>()
    const models = [
      ...(providers.models[provider.name] ?? []),
      ...(provider.models ?? []),
    ]
    for (const model of models) {
      if (!model || seen.has(model)) continue
      seen.add(model)
      items.push({
        name: `  ↳ ${model}`,
        description: `model · switch ${provider.name} to this model`,
        run: () => send({ type: "select_model", provider: provider.name, model }),
      })
    }
  }
  items.push({
    name: "+ Add provider...",
    description: "templates for popular providers · paste key/url · url test discovers models",
    run: () => openAddProviderForm(),
  })
  menu.items = items
  renderMenu()
}

export function openProvidersMenu(): void {
  openMenu("providers", "· enter manage · esc close", { width: 80, height: 20 })
  fillProvidersMenu()
  send({ type: "providers_list" })
}

export function fillProvidersMenu(): void {
  if (!menu || menu.title !== "providers") return
  const items: MenuItem[] = providers.cache.map((provider) => ({
    name: `◆ ${provider.name}${provider.name === providers.current ? "  (active)" : ""}`,
    description: `${provider.kind} · ${provider.model} · ${provider.base_url}`,
    run: () => openProviderActions(provider.name, "providers"),
  }))
  items.push({
    name: "+ Add provider...",
    description: "templates · paste key/url · url test discovers models",
    run: () => openAddProviderForm(),
  })
  menu.items = items
  renderMenu()
}

let providerActionsFor: string | null = null
let providerActionsOrigin: "models" | "providers" = "models"

export function openProviderActions(
  name: string,
  origin: "models" | "providers" = "models",
): void {
  providerActionsFor = name
  providerActionsOrigin = origin
  openMenu(`provider · ${name}`, "· enter run · esc back", { width: 78, height: 18 })
  if (!menu) return
  menu.sticky = true
  fillProviderActions()
}

function fillProviderActions(): void {
  if (!menu || !providerActionsFor || !menu.title.startsWith("provider · ")) return
  const name = providerActionsFor
  const provider = providers.cache.find((item) => item.name === name)
  if (!provider) {
    menu.items = [{ name: "provider is gone", description: "press esc", run: () => {} }]
    renderMenu()
    return
  }
  const models = [...new Set([...(providers.models[name] ?? []), ...(provider.models ?? [])])]
  menu.items = [
    {
      name: "● use this provider",
      description:
        provider.name === providers.current
          ? "already active"
          : `switch to ${name} (${provider.model})`,
      run: () => send({ type: "select_provider", name }),
    },
    {
      name: "◆ edit base url",
      description: provider.base_url || "not set",
      run: () =>
        openTextPrompt({
          title: `base url · ${name}`,
          value: provider.base_url,
          placeholder: "https://api.example.com/v1",
          refocus: false,
          onSubmit: (value) => send({ type: "update_provider", name, base_url: value.trim() }),
        }),
    },
    {
      name: "◆ edit api key / env",
      description: "paste a key, or type an ENV variable name",
      run: () =>
        openTextPrompt({
          title: `api key · ${name}`,
          placeholder: "sk-... or OPENAI_API_KEY",
          refocus: false,
          onSubmit: (value) => {
            const key = value.trim()
            if (!key) return "keep"
            const env = /^[A-Z][A-Z0-9_]*$/.test(key)
            send({ type: "update_provider", name, ...(env ? { api_key_env: key } : { api_key: key }) })
          },
        }),
    },
    {
      name: "◆ edit default model",
      description: provider.model || "not set",
      run: () =>
        openTextPrompt({
          title: `default model · ${name}`,
          value: provider.model,
          refocus: false,
          onSubmit: (value) => {
            if (!value.trim()) return "keep"
            send({ type: "update_provider", name, model: value.trim() })
          },
        }),
    },
    {
      name: "◆ edit model list",
      description: models.length ? `${models.length} model(s)` : "none discovered",
      run: () =>
        openTextPrompt({
          title: `model list · ${name} (comma separated)`,
          value: models.join(", "),
          refocus: false,
          onSubmit: (value) => {
            const list = parseModels(value)
            if (!list.length) return "keep"
            send({ type: "update_provider", name, models: list })
          },
        }),
    },
    {
      name: "↺ back",
      description:
        providerActionsOrigin === "providers" ? "back to providers" : "back to providers & models",
      run: () => (providerActionsOrigin === "providers" ? openProvidersMenu() : openModelsMenu()),
    },
  ]
  renderMenu()
}

export function openOracleModelMenu(): void {
  openMenu("oracle model", "· enter select · esc close · same models as /models", {
    width: 80,
    height: 22,
  })
  fillOracleModelMenu()
  send({ type: "providers_list" })
  for (const provider of providers.cache) {
    send({ type: "discover_models", name: provider.name })
  }
}

export function fillOracleModelMenu(): void {
  if (!menu || menu.title !== "oracle model") return
  const seen = new Set<string>()
  const items: MenuItem[] = []
  for (const provider of providers.cache) {
    const models = [...(providers.models[provider.name] ?? []), ...(provider.models ?? [])]
    for (const model of models) {
      if (!model || seen.has(model)) continue
      seen.add(model)
      items.push({
        name: `  ↳ ${model}`,
        description: `${provider.name} · use as the oracle model`,
        run: () => send({ type: "set_oracle_model", provider: provider.name, model }),
      })
    }
  }
  items.push({
    name: "↺ provider default",
    description: "drop the override and use the model from config.toml",
    run: () => send({ type: "set_oracle_model", model: "" }),
  })
  menu.items = items
  renderMenu()
}

export function openClassMenu(provider: string, model: string, current?: string): void {
  openMenu("model class", `· ${model} · enter save · esc keep`, { width: 66, height: 12 })
  if (!menu) return
  const rows = [
    ["weak", "small / tiny / local: 16k window · 4k output · guided loop"],
    ["medium", "balanced: 128k window · 16k output · normal packing"],
    ["strong", "large: 200k window · 64k output · free-form loop"],
    ["frontier", "frontier: 1M window · 64k output · free-form loop"],
  ] as const
  menu.items = rows.map(([name, description]) => ({
    name: `${current === name ? "●" : "○"} ${name}`,
    description,
    run: () => send({ type: "set_model_class", provider, model, class: name }),
  }))
  renderMenu()
}

let messageMenuActive = false

export function openMessageHistory(): void {
  const msgs = [...userMessages].reverse()
  if (msgs.length === 0) {
    renderNotice("info", "no messages yet — send something first")
    return
  }
  openMenu("message history", "· enter edit & resend · c copy · esc close")
  menu!.items = msgs.map((text) => ({
    name: `❯ ${text}`,
    description: "enter — edit & resend · c — copy",
    run: () => {
      views.input?.focus()
      setInputText(text)
      renderNotice("info", "edit and press enter to resend")
    },
  }))
  messageMenuActive = true
  renderMenu()
}

export function messageHistoryActive(): boolean {
  return messageMenuActive && menu !== null && menu.title === "message history"
}

export function copyHighlightedMessage(): void {
  if (!menu || menu.title !== "message history") return
  const chosen = menu.items[menu.highlight]
  if (chosen) send({ type: "copy_text", text: chosen.name.replace(/^❯ /, "") })
}

export function messageKeyExtra(key: { name: string; sequence?: string }): boolean {
  if (!messageHistoryActive()) return false
  if (key.name === "c" && (!key.sequence || key.sequence === "c")) {
    copyHighlightedMessage()
    return true
  }
  if (key.name === "escape" || key.name === "return" || key.name === "enter") {
    messageMenuActive = false
  }
  return false
}

export function onModelsRefreshed(): void {
  if (!menu) return
  if (menu.title === "providers & models") fillModelsMenu()
  else if (menu.title === "providers") fillProvidersMenu()
  else if (menu.title === "oracle model") fillOracleModelMenu()
  else if (menu.title.startsWith("provider · ")) fillProviderActions()
}

function formatSessionDate(seconds: number): string {
  if (!seconds) return ""
  const date = new Date(seconds * 1000)
  if (Number.isNaN(date.getTime())) return ""
  const pad = (n: number) => String(n).padStart(2, "0")
  return `${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${pad(date.getHours())}:${pad(date.getMinutes())}`
}

export function onSessions(
  items: {
    name: string
    title?: string
    size: number
    age_sec: number
    mtime_sec?: number
    messages?: number
  }[],
): void {
  openMenu("sessions", "· enter resume · esc close")
  menu!.items = items.map((item) => {
    const when = formatSessionDate(item.mtime_sec ?? 0)
    const title = (item.title ?? "").trim()
    const label = title || (when ? `session ${when}` : item.name)
    const msgs = item.messages ? ` · ${item.messages} msg` : ""
    return {
      name: `⌗ ${label}`,
      description: `${when || item.name}${msgs} · ${(item.size / 1024).toFixed(1)} KB · ${formatAge(item.age_sec)} ago`,
      run: () => {
        send({ type: "resume", name: item.name })
        renderNotice("info", `resuming ${label}`)
      },
    }
  })
  renderMenu()
}

export function openQueueMenu(): void {
  if (!status.queueItems.length) {
    renderNotice("info", "queue is empty")
    return
  }
  openMenu("queued prompts", "· enter remove · esc close")
  const items = [...status.queueItems]
  menu!.items = items.map((text, index) => ({
    name: `▸ ${text}`,
    description: `#${index + 1} in queue`,
    run: () => {
      send({ type: "queue_remove", index })
      closeMenu()
      renderNotice("info", `removed from queue: ${text.slice(0, 40)}`)
    },
  }))
  menu!.items.push({
    name: "✗ clear all",
    description: "remove every queued prompt",
    run: () => {
      send({ type: "queue_remove", index: -1 })
      closeMenu()
      renderNotice("info", "queue cleared")
    },
  })
  renderMenu()
}

export function openFindMenu(): void {
  const lines = chatLinesForFind()
  if (!lines.length) {
    renderNotice("info", "chat is empty — nothing to find")
    return
  }
  openMenu("find in chat", "· filter + enter jumps to line · esc close")
  menu!.items = lines.map(({ text, index }) => ({
    name: text,
    description: "jump",
    run: () => {
      closeMenu()
      jumpToLine(index)
    },
  }))
  renderMenu()
}

function formatAge(seconds: number): string {
  if (seconds < 3600) return `${Math.max(1, Math.round(seconds / 60))}m`
  if (seconds < 86400) return `${Math.round(seconds / 3600)}h`
  return `${Math.round(seconds / 86400)}d`
}

export function openPalette(): void {
  const m = openMenu("palette · ctrl+p", "· enter run · esc close", { height: 22 })
  m.items = COMMANDS.map((command) => ({
    name: `${command.name}${command.args}`,
    description: command.desc,
    run: () => runCommand(command.name),
  }))
  renderMenu()
}

export function openHotkeys(): void {
  const m = openMenu("hotkeys", "· filter to search · esc close", { height: 24 })
  const groups: [string, [string, string][]][] = [
    [
      "navigation",
      [
        ["up", "message history (empty input)"],
        ["pgup/pgdn", "scroll chat / overlay by page"],
        ["ctrl+u/ctrl+d", "half-page scroll (empty input)"],
        ["end", "jump to latest output"],
        ["ctrl+f", "find in chat — filter + jump"],
        ["alt+up", "pull last queued prompt to input"],
      ],
    ],
    [
      "editing",
      [
        ["enter", "send message"],
        ["alt+enter / ctrl+j", "newline in message"],
        ["ctrl+a / ctrl+e", "start / end of line"],
        ["alt+left / alt+right", "move by word"],
        ["ctrl+w", "delete word backwards"],
        ["ctrl+k", "delete to end of line"],
        ["ctrl+u (with text)", "delete to start of line"],
      ],
    ],
    [
      "other",
      [
        ["ctrl+p", "command palette (all slash commands)"],
        ["ctrl+r", "search prompt history"],
        ["ctrl+g", "external editor ($VISUAL/$EDITOR)"],
        ["ctrl+t", "cycle tool lines (detailed/concise/hidden)"],
        ["ctrl+o", "show/hide the thinking stream inside blocks"],
        ["enter (empty)", "expand/collapse the last block or tool"],
        ["click ▸ / ▾", "expand a block, tool or diff"],
        ["double click", "copy the word under the pointer"],
        ["triple click", "copy the whole line"],
        ["click queued ›", "remove that prompt from the queue"],
        ["click ↓ hint", "jump to the latest output"],
        ["click notice", "dismiss it"],
        ["wheel", "scroll the chat and every overlay"],
        ["tab", "accept suggestion · cycle mode"],
        ["shift+tab", "safe (ask) ↔ ⚡ turbo (no ask)"],
        ["esc twice", "cancel current turn (second press within 5s)"],
        ["ctrl+c", "cancel turn; twice — quit"],
        ["ctrl+q", "quit trine"],
        ["ctrl+y", "copy last reply to clipboard"],
        ["ctrl+shift+c", "copy selected text (drag to select)"],
      ],
    ],
  ]
  const items: MenuItem[] = []
  for (const [title, lines] of groups) {
    items.push({ name: title.toUpperCase(), description: "", header: true, run: () => {} })
    for (const [key, action] of lines) {
      items.push({ name: key.padEnd(22), description: action, run: () => {} })
    }
    items.push({ name: "", description: "", header: true, run: () => {} })
  }
  m.items = items
  renderMenu()
}

const EPOCH_PRESETS = [50, 65, 80, 95]

function currentEpochPercent(): number {
  const match = /\((\d+)%\)/.exec(status.profile || "")
  if (match) return Number(match[1])
  return status.mode === "auto" ? 50 : 80
}

function settingsEngineItems(): MenuItem[] {
  const dot = (on: boolean) => (on ? "●" : "○")
  const items: MenuItem[] = []
  for (const value of ["basic", "stateless", "hybrid", "auto"] as const) {
    const desc =
      value === "basic"
        ? "baseline loop (reference mode)"
        : value === "stateless"
          ? "one-shot steps, structured pipeline"
          : value === "hybrid"
            ? "warm transcript + epochs + compaction"
            : "self-summarizing hybrid · delegates to subagents"
    items.push({
      name: `${dot(status.mode === value)} mode: ${value}`,
      description: desc,
      run: () => {
        status.mode = value
        send({ type: "prompt", text: `/mode ${value}` })
        refreshSettings()
      },
    })
  }
  items.push({
    name: "◆ structured gate",
    description: "stateless plan/verify gate · auto by model, enter toggles",
    run: () => send({ type: "prompt", text: "/structured" }),
  })
  items.push({
    name: `${dot(status.plan)} plan mode`,
    description: "read-only turns: present a plan, edit/write blocked",
    run: () => {
      status.plan = !status.plan
      send({ type: "prompt", text: "/plan" })
      refreshSettings()
    },
  })
  return items
}

function settingsContextItems(): MenuItem[] {
  const epoch = currentEpochPercent()
  const nextEpoch = EPOCH_PRESETS[(EPOCH_PRESETS.indexOf(epoch) + 1) % EPOCH_PRESETS.length]
  return [
    {
      name: `◆ epoch threshold: ${epoch}%`,
      description: `reset the warm epoch earlier · enter → ${nextEpoch}%`,
      run: () => {
        const label = status.profile || "hybrid"
        status.profile = /\(\d+%\)/.test(label)
          ? label.replace(/\(\d+%\)/, `(${nextEpoch}%)`)
          : `hybrid (${nextEpoch}%)`
        send({ type: "prompt", text: `/epoch ${nextEpoch}` })
        refreshSettings()
      },
    },
    {
      name: "◆ compact context now",
      description: "handoff: keep the state ledger, drop ephemeral noise",
      run: () => send({ type: "prompt", text: "/handoff" }),
    },
  ]
}

function settingsApprovalsItems(): MenuItem[] {
  return [
    {
      name: `${status.turbo ? "⚡" : "●"} approvals: ${status.turbo ? "turbo" : "safe"}`,
      description: "safe asks before bash/write/edit · turbo never asks (shift+tab)",
      run: () => {
        status.turbo = !status.turbo
        send({ type: "turbo" })
        refreshSettings()
      },
    },
  ]
}

function settingsInterfaceItems(): MenuItem[] {
  return [
    {
      name: `${thinkingVisible.value ? "●" : "○"} thinking stream`,
      description: "show the model's reasoning deltas in the chat",
      run: () => {
        thinkingVisible.value = !thinkingVisible.value
        refreshSettings()
      },
    },
    {
      name: `◆ tool activity: ${toolsMode.value}`,
      description: "detail of tool lines · cycle detailed → concise → hidden",
      run: () => {
        const order: (typeof toolsMode.value)[] = ["detailed", "concise", "hidden"]
        toolsMode.value = order[(order.indexOf(toolsMode.value) + 1) % order.length]
        refreshSettings()
      },
    },
  ]
}

function settingsModelsItems(): MenuItem[] {
  return [
    {
      name: "◆ providers & models…",
      description: "switch provider/model, discovery, add custom provider",
      run: () => {
        closeSettings()
        openModelsMenu()
      },
    },
    {
      name: "◆ reload config.toml",
      description: "re-read .trine/config.toml without restarting",
      run: () => {
        send({ type: "reload_config" })
        renderNotice("info", "reloading config.toml…")
        closeSettings()
      },
    },
  ]
}

const SETTINGS_TABS: { label: string; items: () => MenuItem[] }[] = [
  { label: "engine", items: settingsEngineItems },
  { label: "context", items: settingsContextItems },
  { label: "approvals", items: settingsApprovalsItems },
  { label: "interface", items: settingsInterfaceItems },
  { label: "models", items: settingsModelsItems },
]

const SETTINGS_TABS_WIDTH = 15

interface SettingsPane {
  root: BoxRenderable
  tabsBox: BoxRenderable
  itemsBox: BoxRenderable
  footerLine: TextRenderable
  tab: number
  highlight: number
  offset: number
  innerWidth: number
  visibleRows: number
}

let settings: SettingsPane | null = null

export function settingsOpen(): boolean {
  return settings !== null
}

export function openSettingsMenu(): void {
  if (settings) {
    refreshSettings()
    return
  }
  const renderer = views.renderer!
  const root = new BoxRenderable(renderer, {
    position: "absolute",
    left: 0,
    top: 0,
    width: 1,
    height: 1,
    backgroundColor: C.view,
    zIndex: 90,
    flexDirection: "column",
    paddingLeft: 1,
    paddingRight: 1,
    overflow: "hidden",
    minHeight: 0,
  })
  const titleLine = new TextRenderable(renderer, {
    content: t`${fg(C.violet)(bold("settings"))} ${fg(C.dim)("· ←→ tabs · ↑↓ item · enter applies · esc close")}`,
    height: 1,
    wrapMode: "none",
    truncate: true,
  })
  root.add(titleLine)
  const bodyRow = new BoxRenderable(renderer, {
    flexDirection: "row",
    flexGrow: 1,
    minHeight: 0,
    overflow: "hidden",
  })
  const tabsBox = new BoxRenderable(renderer, {
    width: SETTINGS_TABS_WIDTH,
    flexDirection: "column",
    flexShrink: 0,
    overflow: "hidden",
  })
  const itemsBox = new BoxRenderable(renderer, {
    flexDirection: "column",
    flexGrow: 1,
    minHeight: 0,
    overflow: "hidden",
  })
  bodyRow.add(tabsBox)
  bodyRow.add(itemsBox)
  root.add(bodyRow)
  const footerLine = new TextRenderable(renderer, {
    content: "",
    height: 1,
    wrapMode: "none",
    truncate: true,
  })
  root.add(footerLine)
  renderer.root.add(root)
  settings = {
    root,
    tabsBox,
    itemsBox,
    footerLine,
    tab: 0,
    highlight: 0,
    offset: 0,
    innerWidth: 80,
    visibleRows: 12,
  }
  root.onMouseScroll = (event) => {
    const pane = settings
    if (!pane || event.type !== "scroll" || !event.scroll?.direction) return
    const direction = event.scroll.direction
    if (direction !== "up" && direction !== "down") return
    const total = SETTINGS_TABS[pane.tab].items().length
    const step = Math.max(1, Math.min(3, pane.visibleRows))
    pane.highlight = moveSelection(pane.highlight, total, direction === "up" ? -step : step)
    renderSettings()
    event.stopPropagation()
  }
  views.input?.blur()
  applySettingsLayout()
  renderSettings()
}

function applySettingsLayout(): void {
  if (!settings) return
  const { width, height } = termSize()
  const size = clampOverlaySize({
    termWidth: width,
    termHeight: height,
    desiredWidth: 84,
    desiredHeight: 22,
    chromeRows: 6,
  })
  settings.root.width = size.boxWidth
  settings.root.height = size.boxHeight
  settings.root.left = Math.max(0, Math.floor((width - size.boxWidth) / 2))
  settings.root.top = Math.max(0, Math.floor((height - size.boxHeight) / 2))
  settings.innerWidth = Math.max(20, size.boxWidth - 2 - SETTINGS_TABS_WIDTH - 2)
  // title + footer + paddings eat a few rows; keep at least 4 item rows.
  settings.visibleRows = Math.max(4, size.boxHeight - 6)
}

function renderSettings(): void {
  if (!settings) return
  const pane = settings
  const items = SETTINGS_TABS[pane.tab].items()

  for (const child of pane.tabsBox.getChildren()) pane.tabsBox.remove(child)
  for (let index = 0; index < SETTINGS_TABS.length; index++) {
    const tab = SETTINGS_TABS[index]
    const active = index === pane.tab
    const count = tab.items().length
    const label = ` ${tab.label.padEnd(SETTINGS_TABS_WIDTH - 3)} `
    const line = new TextRenderable(views.renderer!, {
      content: active
        ? t`${fg(C.bg)(bg(C.violet)(bold(label)))}`
        : t`${fg(C.muted)(label)}${fg(C.dim)(String(count))}`,
      height: 1,
      wrapMode: "none",
      truncate: true,
    })
    line.selectable = false
    const tabIndex = index
    line.onMouseDown = () => {
      if (settings && settings.tab !== tabIndex) {
        settings.tab = tabIndex
        settings.highlight = 0
        settings.offset = 0
        renderSettings()
      }
    }
    pane.tabsBox.add(line)
  }

  const view = computeViewport(items.length, pane.highlight, pane.visibleRows, pane.offset)
  pane.highlight = view.selected
  pane.offset = view.offset

  for (const child of pane.itemsBox.getChildren()) pane.itemsBox.remove(child)
  for (let index = view.offset; index < view.offset + view.visibleRows && index < items.length; index++) {
    const item = items[index]
    const selected = index === view.selected
    const content = selected
      ? t`${fg(C.bg)(bg(C.violet)(bold(` ${truncateLine(`${item.name} · ${item.description}`, Math.max(4, pane.innerWidth - 2))} `)))}`
      : (() => {
          const nameWidth = Math.max(8, Math.floor(pane.innerWidth * 0.55))
          const name = padDisplay(truncateLine(item.name, nameWidth), nameWidth)
          const desc = truncateLine(item.description, Math.max(4, pane.innerWidth - nameWidth - 3))
          return t`${fg(C.text)(name)} ${fg(C.muted)(`· ${desc}`)}`
        })()
    const itemRow = new TextRenderable(views.renderer!, {
      content,
      height: 1,
      wrapMode: "none",
      truncate: true,
    })
    itemRow.selectable = false
    const itemIndex = index
    itemRow.onMouseDown = () => {
      const paneNow = settings
      if (!paneNow) return
      paneNow.highlight = itemIndex
      const chosen = SETTINGS_TABS[paneNow.tab].items()[itemIndex]
      if (!chosen) return
      chosen.run()
      if (settings) renderSettings()
    }
    pane.itemsBox.add(itemRow)
  }

  const indicator = scrollIndicator(view.selected, view.total, view.offset, view.visibleRows)
  pane.footerLine.content = t`${fg(C.dim)(indicator)}${fg(C.dim)(`  ${SETTINGS_TABS[pane.tab].label} · ${items.length} item(s)`)}`
}

function refreshSettings(): void {
  if (!settings) return
  renderSettings()
}

/** Whether a screen coordinate falls inside the settings pane. */
export function settingsContains(x: number, y: number): boolean {
  if (!settings) return false
  const { x: rootX, y: rootY, width, height } = settings.root
  return x >= rootX && x < rootX + width && y >= rootY && y < rootY + height
}

export function closeSettings(): void {
  if (!settings) return
  views.renderer!.root.remove(settings.root)
  settings = null
  views.input?.focus()
}

export function settingsKeyInput(key: {
  name: string
  sequence?: string
  ctrl?: boolean
  meta?: boolean
}): void {
  const pane = settings
  if (!pane) return
  const total = SETTINGS_TABS[pane.tab].items().length
  if (key.name === "escape") {
    closeSettings()
    return
  }
  if (key.name === "left") {
    pane.tab = (pane.tab + SETTINGS_TABS.length - 1) % SETTINGS_TABS.length
    pane.highlight = 0
    pane.offset = 0
  } else if (key.name === "right" || key.name === "tab") {
    pane.tab = (pane.tab + 1) % SETTINGS_TABS.length
    pane.highlight = 0
    pane.offset = 0
  } else if (key.name === "up") {
    pane.highlight = moveSelection(pane.highlight, total, -1)
  } else if (key.name === "down") {
    pane.highlight = moveSelection(pane.highlight, total, 1)
  } else if (key.name === "home") {
    pane.highlight = homeSelection(total)
  } else if (key.name === "end") {
    pane.highlight = endSelection(total)
  } else if (key.name === "return" || key.name === "enter") {
    const items = SETTINGS_TABS[pane.tab].items()
    const chosen = items[pane.highlight]
    if (chosen) {
      chosen.run()
      if (settings) renderSettings()
      return
    }
  } else if (
    key.sequence &&
    key.sequence.length === 1 &&
    key.sequence >= "a" &&
    key.sequence <= "z" &&
    !key.ctrl &&
    !key.meta
  ) {
    // Jump to the first tab whose label starts with the typed letter.
    const index = SETTINGS_TABS.findIndex((tab) => tab.label.startsWith(key.sequence!))
    if (index >= 0) {
      pane.tab = index
      pane.highlight = 0
      pane.offset = 0
    }
  }
  renderSettings()
}

interface Approval {
  root: BoxRenderable
  id: string
  highlight: number
  commandLine: TextRenderable
  detailLine: TextRenderable
  buttons: TextRenderable[]
  command: string
  detail: string
  innerWidth: number
}

let approval: Approval | null = null

const APPROVAL_CHROME_ROWS = 5
const APPROVAL_DETAIL_ROWS = 8

export function approvalOpen(): boolean {
  return approval !== null
}

function applyApprovalLayout(target: Approval): void {
  const { width, height } = termSize()
  const detailRows = target.detailLine.visible ? APPROVAL_DETAIL_ROWS : 0
  const size = clampOverlaySize({
    termWidth: width,
    termHeight: height,
    desiredWidth: 78,
    desiredHeight: 9 + detailRows,
    chromeRows: APPROVAL_CHROME_ROWS,
  })
  target.root.width = size.boxWidth
  target.root.height = size.boxHeight
  target.root.left = Math.max(0, Math.floor((width - size.boxWidth) / 2))
  target.root.top = Math.max(0, Math.floor((height - size.boxHeight) / 2))
  target.innerWidth = Math.max(12, size.boxWidth - 2)
}

function renderApprovalCommand(target: Approval): void {
  const body = commandPreview(target.command, target.innerWidth, 2)
  target.commandLine.content = t`${fg(C.text)(body.join("\n"))}`
  // Diff/op preview arrives with the approval event; a single fg() wraps the
  // whole block — per-line styled chunks would stringify to [object Object].
  const detail = (target.detail ?? "").trim()
  if (detail) {
    const allLines = detail.split("\n")
    const shown = allLines.slice(0, APPROVAL_DETAIL_ROWS)
    if (allLines.length > APPROVAL_DETAIL_ROWS) {
      shown.push(`… (+${allLines.length - APPROVAL_DETAIL_ROWS} more lines)`)
    }
    target.detailLine.content = t`${fg(C.muted)(shown.join("\n"))}`
    target.detailLine.height = APPROVAL_DETAIL_ROWS
    target.detailLine.visible = true
  } else {
    target.detailLine.content = ""
    target.detailLine.height = 0
    target.detailLine.visible = false
  }
}

export function onApproval(id: string, command: string, detail = ""): void {
  if (approval) closeApproval()
  const renderer = views.renderer!
  const root = new BoxRenderable(renderer, {
    position: "absolute",
    left: 0,
    top: 0,
    width: 1,
    height: 1,
    backgroundColor: C.view,
    zIndex: 100,
    flexDirection: "column",
    paddingLeft: 1,
    paddingRight: 1,
    overflow: "hidden",
    minHeight: 0,
  })
  root.add(
    new TextRenderable(renderer, {
      content: t`${fg(C.yellow)(bold("approval required"))}`,
      height: 1,
      wrapMode: "none",
      truncate: true,
    }),
  )
  const commandLine = new TextRenderable(renderer, {
    content: "",
    height: 2,
    wrapMode: "none",
    truncate: true,
  })
  root.add(commandLine)
  const detailLine = new TextRenderable(renderer, {
    content: "",
    height: 0,
    visible: false,
    wrapMode: "none",
    truncate: true,
  })
  root.add(detailLine)
  const buttonsRow = new BoxRenderable(renderer, {
    flexDirection: "row",
    height: 1,
    minHeight: 0,
    flexShrink: 0,
  })
  const buttons: TextRenderable[] = []
  for (let index = 0; index < 3; index++) {
    const button = new TextRenderable(renderer, {
      content: "",
      height: 1,
      wrapMode: "none",
      truncate: true,
    })
    button.selectable = false
    button.onMouseDown = () => activateApproval(index)
    button.onMouseMove = () => {
      if (!approval || approval.highlight === index) return
      approval.highlight = index
      renderApprovalButtons()
    }
    button.onMouseOver = () => views.renderer?.setMousePointer("pointer")
    button.onMouseOut = () => views.renderer?.setMousePointer("default")
    buttons.push(button)
    buttonsRow.add(button)
  }
  root.add(buttonsRow)
  root.add(
    new TextRenderable(renderer, {
      content: t`${fg(C.dim)("always = skip this tool · /turbo or shift+tab = never ask")}`,
      height: 1,
      wrapMode: "none",
      truncate: true,
    }),
  )
  renderer.root.add(root)
  approval = { root, id, highlight: 0, commandLine, detailLine, buttons, command, detail, innerWidth: 70 }
  views.input?.blur()
  applyApprovalLayout(approval)
  renderApprovalCommand(approval)
  renderApprovalButtons()
}

const APPROVAL_BUTTONS = [
  [" Allow ", C.green],
  ["  Always ", C.yellow],
  ["  Deny ", C.red],
] as const

function renderApprovalButtons(): void {
  if (!approval) return
  const h = approval.highlight
  const chip = (active: boolean, color: string, label: string) =>
    active ? fg(C.bg)(bg(color)(bold(label))) : fg(color)(label)
  APPROVAL_BUTTONS.forEach(([label, color], index) => {
    approval!.buttons[index].content = t`${chip(h === index, color, label)}`
  })
}

function activateApproval(index: number): void {
  if (!approval) return
  approval.highlight = index
  send({ type: "approval", id: approval.id, allow: index !== 2, always: index === 1 })
  closeApproval()
}

function closeApproval(): void {
  if (!approval) return
  views.renderer!.root.remove(approval.root)
  approval = null
  views.input?.focus()
}

export function approvalKeyInput(key: { name: string; sequence?: string }): boolean {
  if (!approval) return false
  if (key.name === "left" || key.name === "up") {
    approval.highlight = Math.max(0, approval.highlight - 1)
    renderApprovalButtons()
  } else if (key.name === "right" || key.name === "down" || key.name === "tab") {
    approval.highlight = Math.min(2, approval.highlight + 1)
    renderApprovalButtons()
  } else if (key.name === "return" || key.name === "enter" || key.sequence === " ") {
    activateApproval(approval.highlight)
  } else if (key.name === "escape") {
    send({ type: "approval", id: approval.id, allow: false, always: false })
    closeApproval()
  }
  return true
}

export function resizeOverlays(): void {
  if (menu) renderMenu()
  resizeProviderForm()
  if (approval) {
    applyApprovalLayout(approval)
    renderApprovalCommand(approval)
    renderApprovalButtons()
  }
}

export function menuViewport(): { offset: number; visibleRows: number; total: number } | null {
  if (!menu) return null
  return { offset: menu.offset, visibleRows: menu.visibleRows, total: menu.items.length }
}
