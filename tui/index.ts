import {
  BoxRenderable,
  TextRenderable,
  TextareaRenderable,
  fg,
  t,
  createCliRenderer,
  decodePasteBytes,
  type CliRenderer,
  type KeyEvent,
  type MouseEvent as OpentuiMouseEvent,
  CliRenderEvents,
} from "@opentui/core"
import {
  C,
  GUTTER,
  INPUT_MAX_HEIGHT,
  INPUT_MIN_HEIGHT,
  addLine,
  growInput,
  inputText,
  isLatestUserLine,
  messageActionAt,
  pulseHeader,
  rebuildWindow,
  promptWithTodoCheckpoint,
  queuedTextAtScreenRow,
  removeQueuedLine,
  renderComposerStatus,
  renderHint,
  renderInitialLedger,
  renderNotice,
  renderQueuedMessage,
  renderStatus,
  renderTodoCard,
  removeTurnAndMark,
  renderUserMessage,
  renderWelcome,
  scrollChat,
  setBusy,
  setInputText,
  stickChat,
  textAtScreenRow,
  toggleLastTool,
  toggleStats,
  toggleToolAtScreenRow,
  session,
  status,
  toggleLedgerPanel,
  updateEmptyState,
  updateLedgerVisibility,
  views,
  type MessageAction,
} from "./state.ts"
import { normalizeKey } from "./keys.ts"
import { EMPTY_STREAK, nextClickStreak, wordAt } from "./click.ts"
import { expandPasteChips, makePasteChip, prunePasteChips } from "./paste.ts"
import { connect, quitTrine, resetTerminal, send } from "./transport.ts"
import { mkdirSync, writeFileSync, readFileSync, unlinkSync } from "node:fs"
import { dirname } from "node:path"
import { acceptSuggestion, firstSuggestion, renderSuggestionLines, runCommand } from "./commands.ts"
import {
  approvalKeyInput,
  approvalOpen,
  closeSettings,
  dismissMenu,
  menuContains,
  menuKeyInput,
  menuOpen,
  menuPaste,
  settingsContains,
  settingsKeyInput,
  settingsOpen,
  messageHistoryActive,
  messageKeyExtra,
  openMessageHistory,
  openPalette,
  openFindMenu,
  openQueueMenu,
  resizeOverlays,
} from "./menus.ts"
import { addFormKeyInput, addFormOpen, addFormPaste } from "./provider_form.ts"
import { promptKeyInput, promptOpen, promptPaste, resizePrompt } from "./text_prompt.ts"

let autoComplete: TextRenderable
let input: TextareaRenderable
let suggestionsShown = false
let lastCtrlC: number | null = null
// Pasted bodies behind the tokens shown in the composer, keyed by token.
const pasteChips = new Map<string, string>()
let pasteChipSeq = 0
// Esc arms a cancellation first; a second Esc inside the window stops the turn.
const ESC_CANCEL_WINDOW_MS = 5_000
let escArmed: { at: number; since: number } | null = null

export function buildUi(renderer: CliRenderer): void {
  renderer.setBackgroundColor(C.bg)
  renderer.root.flexDirection = "column"

  const headerRow = new BoxRenderable(renderer, {
    flexDirection: "row",
    height: 1,
    flexShrink: 0,
    marginBottom: 0,
    paddingLeft: GUTTER,
    paddingRight: GUTTER,
    backgroundColor: C.bg,
  })
  const brandText = new TextRenderable(renderer, {
    height: 1,
    content: t``,
    wrapMode: "none",
    truncate: true,
  })
  const headerSpacer = new TextRenderable(renderer, {
    flexGrow: 1,
    flexShrink: 1,
    height: 1,
    content: t``,
    wrapMode: "none",
  })
  const metaText = new TextRenderable(renderer, {
    height: 1,
    content: t``,
    wrapMode: "none",
    truncate: true,
  })
  metaText.onMouseDown = () => toggleStats()
  headerRow.add(brandText)
  headerRow.add(headerSpacer)
  headerRow.add(metaText)

  const statsText = new TextRenderable(renderer, {
    height: 1,
    marginBottom: 1,
    paddingLeft: GUTTER,
    content: t``,
    wrapMode: "none",
    truncate: true,
  })

  const chatBox = new BoxRenderable(renderer, {
    flexGrow: 1,
    flexShrink: 1,
    minHeight: 0,
    flexDirection: "column",
    backgroundColor: C.bg,
    paddingLeft: GUTTER,
    overflow: "hidden",
  })
  chatBox.onMouse = (event) => {
    if (overlayOpen()) {
      // A click outside a menu dismisses it, like clicking a backdrop.
      if (event.type === "down" && event.button === 0) {
        if (menuOpen() && !menuContains(event.x, event.y)) {
          dismissMenu()
          event.stopPropagation()
        } else if (settingsOpen() && !settingsContains(event.x, event.y)) {
          closeSettings()
          event.stopPropagation()
        }
      }
      return
    }
    if (wheelScroll(event)) {
      event.stopPropagation()
      return
    }
    if (event.type === "up") {
      setTimeout(() => autoCopySelection(), 0)
    }
    if (event.type === "down" && event.button === 0) {
      const hit = messageActionAt(event.x, event.y)
      if (hit) {
        resetClickStreak()
        runMessageAction(hit.action, hit.prompt, hit.lineIndex)
        return
      }
      // A queued prompt line is a control: click removes that item, or opens
      // the queue manager when it is too old to be in the visible snapshot.
      const queued = queuedTextAtScreenRow(event.y)
      if (queued) {
        resetClickStreak()
        const index = status.queueItems.indexOf(queued)
        if (index >= 0) {
          send({ type: "queue_remove", index })
          removeQueuedLine(queued)
        } else {
          openQueueMenu()
        }
        return
      }
      // Double click copies the word, triple click the whole logical line.
      const streak = clickStreak(event.x, event.y)
      if (streak >= 2) {
        const row = textAtScreenRow(event.x, event.y)
        if (row?.selectable) {
          const text = streak >= 3 ? row.lineText : wordAt(row.text, row.column)
          copyText(text, streak >= 3 ? "line" : "word")
          return
        }
      }
      toggleToolAtScreenRow(event.y)
    }
  }
  // The wheel scrolls the chat from anywhere while no overlay is open.
  renderer.root.onMouseScroll = (event) => {
    if (overlayOpen()) return
    wheelScroll(event)
  }

  const emptyBox = new BoxRenderable(renderer, {
    position: "absolute",
    left: 0,
    top: 0,
    width: "100%",
    height: "100%",
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "center",
    paddingLeft: GUTTER,
    paddingRight: GUTTER,
    backgroundColor: C.bg,
    zIndex: 5,
    visible: false,
    overflow: "hidden",
  })
  const emptyLeft = new TextRenderable(renderer, {
    content: t``,
    width: "auto",
    height: 7,
    wrapMode: "none",
    flexShrink: 0,
  })
  const emptyRight = new BoxRenderable(renderer, {
    flexDirection: "column",
    alignItems: "center",
    width: "auto",
    height: "auto",
    flexShrink: 0,
    backgroundColor: C.bg,
  })
  const emptyLogo = new TextRenderable(renderer, {
    content: t``,
    width: "auto",
    height: 0,
    wrapMode: "none",
    flexShrink: 0,
  })
  const emptyWord = new TextRenderable(renderer, {
    content: t``,
    width: "auto",
    height: 0,
    wrapMode: "none",
    flexShrink: 0,
  })
  emptyRight.add(emptyLogo)
  emptyRight.add(emptyWord)
  emptyBox.add(emptyLeft)
  emptyBox.add(emptyRight)
  chatBox.add(emptyBox)

  const cardBox = new BoxRenderable(renderer, {
    width: 0,
    height: 6,
    visible: false,
    flexShrink: 0,
    minHeight: 0,
    marginTop: 1,
    marginRight: 2,
    marginLeft: 1,
    backgroundColor: C.panel,
    border: true,
    borderStyle: "rounded",
    borderColor: C.border,
    title: " Plan ",
    titleColor: C.violetSoft,
    titleAlignment: "left",
    flexDirection: "column",
    paddingLeft: 1,
    paddingRight: 1,
    overflow: "hidden",
  })
  const cardText = new TextRenderable(renderer, {
    content: "",
    width: "100%",
    height: "100%",
    wrapMode: "none",
    truncate: true,
  })
  cardBox.add(cardText)

  autoComplete = new TextRenderable(renderer, {
    height: 0,
    paddingLeft: GUTTER,
    wrapMode: "none",
    truncate: true,
  })
  const noticeText = new TextRenderable(renderer, { height: 1, paddingLeft: GUTTER, content: "" })
  const jumpHint = new TextRenderable(renderer, { height: 1, paddingLeft: 2 })
  const composerStatus = new TextRenderable(renderer, { height: 1, paddingLeft: 2 })

  const inputFrame = new BoxRenderable(renderer, {
    flexGrow: 1,
    flexShrink: 1,
    minHeight: INPUT_MIN_HEIGHT,
    maxHeight: INPUT_MAX_HEIGHT,
    flexDirection: "column",
    paddingLeft: GUTTER,
    paddingRight: GUTTER,
    paddingTop: 1,
    paddingBottom: 1,
    backgroundColor: C.view,
  })
  input = new TextareaRenderable(renderer, {
    width: "100%",
    height: 1,
    minHeight: 1,
    flexGrow: 0,
    flexShrink: 0,
    wrapMode: "word",
    backgroundColor: C.view,
    textColor: C.text,
    cursorColor: C.violet,
    placeholder: "› Message or /command",
    placeholderColor: C.dim,
    keyBindings: [
      { name: "return", action: "submit" },
      { name: "kpenter", action: "submit" },
      { name: "return", meta: true, action: "newline" },
      { name: "return", shift: true, action: "newline" },
      { name: "j", ctrl: true, action: "newline" },
    ],
  })
  const scrollHint = new TextRenderable(renderer, { height: 0, content: "" })
  inputFrame.add(input)
  inputFrame.add(scrollHint)

  const accentBar = new BoxRenderable(renderer, {
    width: 1,
    flexShrink: 0,
    backgroundColor: C.violet,
  })
  const composerRow = new BoxRenderable(renderer, {
    flexDirection: "row",
    flexShrink: 0,
    minHeight: 0,
    marginTop: 1,
    backgroundColor: C.bg,
  })
  composerRow.add(accentBar)
  composerRow.add(inputFrame)

  const hint = new TextRenderable(renderer, {
    content: t``,
    height: 1,
    marginTop: 1,
    paddingLeft: GUTTER,
    wrapMode: "none",
    truncate: true,
  })

  const mainRow = new BoxRenderable(renderer, {
    flexDirection: "row",
    flexGrow: 1,
    flexShrink: 1,
    minHeight: 0,
    backgroundColor: C.bg,
  })
  mainRow.add(chatBox)
  mainRow.add(cardBox)

  renderer.root.add(headerRow)
  renderer.root.add(statsText)
  renderer.root.add(mainRow)
  renderer.root.add(autoComplete)
  renderer.root.add(noticeText)
  renderer.root.add(jumpHint)
  renderer.root.add(composerStatus)
  renderer.root.add(composerRow)
  renderer.root.add(hint)

  const ledgerText = new TextRenderable(renderer, { content: "", width: "auto" })

  views.renderer = renderer
  views.chatBox = chatBox
  views.brandText = brandText
  views.metaText = metaText
  views.statsText = statsText
  views.emptyBox = emptyBox
  views.emptyLeft = emptyLeft
  views.emptyRight = emptyRight
  views.emptyLogo = emptyLogo
  views.emptyWord = emptyWord
  views.cardBox = cardBox
  views.cardText = cardText
  views.noticeText = noticeText
  views.jumpHint = jumpHint
  views.composerStatus = composerStatus
  views.hint = hint
  views.ledgerText = ledgerText
  views.ledgerBox = cardBox
  views.accentBar = accentBar
  views.input = input
  views.scrollHint = scrollHint
  // Selection + copy on every persistent surface, not just chat messages.
  wireCopyOnMouseUp(brandText)
  wireCopyOnMouseUp(headerSpacer)
  wireCopyOnMouseUp(metaText)
  wireCopyOnMouseUp(statsText)
  wireCopyOnMouseUp(cardBox)
  wireCopyOnMouseUp(noticeText)
  wireCopyOnMouseUp(composerStatus)
  wireCopyOnMouseUp(hint)
  // The scroll-lock hint and notices are controls, not just text.
  jumpHint.onMouseDown = () => {
    if (!overlayOpen()) stickChat()
  }
  noticeText.onMouseDown = () => {
    noticeText.content = t``
  }
  let lastShownSec = -1
  let lastSize = { w: renderer.width, h: renderer.height }
  renderer.onAnimationTick(15, () => {
    if (renderer.width !== lastSize.w || renderer.height !== lastSize.h) {
      lastSize = { w: renderer.width, h: renderer.height }
      renderHint()
      resizeOverlays()
      growInput()
      rebuildWindow()
    }
    rebuildWindow()
    updateEmptyState()
    pulseHeader()
    if (status.busy && status.busySince) {
      const sec = Math.floor((Date.now() - status.busySince) / 1000)
      if (sec !== lastShownSec) {
        lastShownSec = sec
        renderComposerStatus()
      }
    } else if (lastShownSec !== -1) {
      lastShownSec = -1
      renderComposerStatus()
    }
  })
  renderStatus()
  renderHint()
  renderInitialLedger()
  renderWelcome()
  renderTodoCard()
  updateEmptyState()
  renderComposerStatus()

  renderer.on(CliRenderEvents.RESIZE, () => {
    updateLedgerVisibility()
    renderTodoCard()
    rebuildWindow()
    updateEmptyState()
    growInput()
    renderHint()
    resizeOverlays()
    resizePrompt()
  })
}

function updateAutocomplete(value: string): void {
  const renderer = views.renderer
  const termWidth = Math.max(1, renderer?.width ?? 80)
  const termHeight = Math.max(1, renderer?.height ?? 24)
  const lines = renderSuggestionLines(value, Math.max(20, termWidth - 4))
  suggestionsShown = lines.length > 0
  if (!lines.length) {
    autoComplete.content = t``
    autoComplete.height = 0
    return
  }
  autoComplete.content = t`${fg(C.muted)(lines.join("\n"))}`
  const maxRows = Math.max(1, Math.min(8, termHeight - 10))
  autoComplete.height = Math.min(lines.length, maxRows)
}

function wireInput(): void {
  input.onContentChange = () => {
    // A chip edited away must not expand to its old body later.
    prunePasteChips(inputText(), pasteChips)
    growInput()
    updateAutocomplete(inputText())
  }
  input.onSubmit = () => submitInput()
}

function submitInput(): void {
  const raw = inputText()
  if (suggestionsShown) {
    const first = firstSuggestion()
    if (first) {
      if (first.kind === "command" && first.text === first.value) {
        if (runCommand(first.value)) {
          setInputText("")
          updateAutocomplete("")
          return
        }
      }
      setInputText(first.text)
      updateAutocomplete(first.text)
      return
    }
  }
  // The composer shows chip tokens; the model gets the full pasted bodies.
  const commandText = raw.trim()
  const text = expandPasteChips(raw, pasteChips).trim()
  pasteChips.clear()
  setInputText("")
  updateAutocomplete("")
  if (!commandText) return
  if (!runCommand(commandText)) {
    // Keep the chat readable: show the token, send the expanded prompt.
    if (status.busy) renderQueuedMessage(commandText)
    else renderUserMessage(commandText)
    stickChat()
    setBusy(true)
    send({ type: "prompt", text: promptWithTodoCheckpoint(text) })
  }
}

// Multi-click tracking mirrors a terminal's word/line selection: the count
// only advances when the next press lands on (almost) the same cell quickly.
let lastClick = EMPTY_STREAK

function clickStreak(x: number, y: number): number {
  lastClick = nextClickStreak(lastClick, x, y, Date.now())
  return lastClick.count
}

function resetClickStreak(): void {
  lastClick = EMPTY_STREAK
}

function copyText(text: string, what: string): void {
  if (!text.trim()) {
    renderNotice("info", `nothing to copy on this ${what}`)
    return
  }
  views.renderer?.clearSelection()
  if (!views.renderer?.copyToClipboardOSC52(text)) send({ type: "copy_text", text })
  renderNotice("info", `copied ${what} (${text.length} chars)`)
}

function copySelection(): void {
  const renderer = views.renderer
  const text = renderer?.getSelection()?.getSelectedText() ?? ""
  if (!text.trim()) {
    renderNotice("info", "nothing selected — drag over text, then ctrl+shift+c")
    return
  }
  if (renderer?.copyToClipboardOSC52(text)) {
    renderNotice("info", `copied ${text.length} chars from selection`)
    return
  }
  send({ type: "copy_text", text })
}

function autoCopySelection(): void {
  const renderer = views.renderer
  const text = renderer?.getSelection()?.getSelectedText() ?? ""
  if (!text.trim()) return
  if (renderer?.copyToClipboardOSC52(text)) {
    renderNotice("info", `copied ${text.length} chars from selection`)
    return
  }
  send({ type: "copy_text", text })
}

function overlayOpen(): boolean {
  return approvalOpen() || promptOpen() || addFormOpen() || settingsOpen() || menuOpen()
}

/** Wheel up/down scrolls the chat; returns true when the event was consumed. */
function wheelScroll(event: OpentuiMouseEvent): boolean {
  if (event.type !== "scroll" || !event.scroll?.direction) return false
  const direction = event.scroll.direction
  if (direction !== "up" && direction !== "down") return false
  scrollChat(direction === "up" ? -3 : 3)
  return true
}

// Mouse-up over any surface copies whatever was drag-selected there, so
// selection is not limited to chat messages. Events go to the hit target
// only (no bubbling), hence this is wired onto each persistent surface.
function wireCopyOnMouseUp(target: { onMouse?: (event: OpentuiMouseEvent) => void }): void {
  target.onMouse = (event) => {
    if (event.type === "up") {
      setTimeout(() => autoCopySelection(), 0)
    }
  }
}

function brief(text: string, max = 48): string {
  const flat = text.split(/\s+/).join(" ").trim()
  return flat.length > max ? `${flat.slice(0, max - 1)}…` : flat
}

function runMessageAction(action: MessageAction, prompt: string, lineIndex: number): void {
  switch (action) {
    case "edit": {
      if (status.busy) {
        renderNotice("error", "a turn is running — esc to stop it, then edit")
        return
      }
      if (!isLatestUserLine(lineIndex)) {
        renderNotice("error", "edit is available for the latest message — use [revert all] to start over")
        return
      }
      removeTurnAndMark(lineIndex, "✎ editing — removed: ", `"${brief(prompt)}"`)
      send({ type: "rewind_last" })
      setInputText(prompt)
      updateAutocomplete(prompt)
      views.input?.focus()
      renderNotice("info", "previous turn rolled back — edit the text and send")
      return
    }
    case "copy":
      send({ type: "copy_text", text: prompt })
      return
    case "retry":
      if (status.busy) {
        renderNotice("error", "a turn is running — esc to stop it, then retry")
        return
      }
      if (!isLatestUserLine(lineIndex)) {
        renderNotice("error", "retry is available for the latest message")
        return
      }
      removeTurnAndMark(lineIndex, "↻ retrying — removed: ", `"${brief(prompt)}"`)
      send({ type: "rewind_last" })
      renderUserMessage(prompt)
      stickChat()
      setBusy(true)
      send({ type: "prompt", text: promptWithTodoCheckpoint(prompt) })
      return
    case "undo":
      send({ type: "prompt", text: "/undo" })
      renderNotice("info", "undoing last turn...")
      return
    case "revert_all":
      send({ type: "revert_all" })
      renderNotice("info", "reverting all session changes...")
      return
  }
}

function wireKeys(renderer: CliRenderer): void {
  renderer.keyInput.on("keypress", (raw: KeyEvent) => {
    const key = normalizeKey(raw)
    try {
      handleKey(key)
    } catch (error) {
      try {
        addLine(t`${fg(C.red)(`[ui] key ${key.name} failed: ${error}`)}`)
      } catch {
      }
    }
  })
  // Bracketed paste: the provider form takes it, the composer keeps it.
  renderer.keyInput.on("paste", (event) => {
    const text = decodePasteBytes(event.bytes)
    if (promptOpen()) {
      event.preventDefault()
      promptPaste(text)
      return
    }
    if (addFormOpen()) {
      event.preventDefault()
      addFormPaste(text)
      return
    }
    if (menuOpen()) {
      event.preventDefault()
      menuPaste(text)
      return
    }
    if (overlayOpen()) return
    // A big dump collapses to one token; small pastes stay inline.
    const chip = makePasteChip(text, ++pasteChipSeq)
    if (!chip) return
    event.preventDefault()
    pasteChips.set(chip.token, chip.body)
    input.insertText(chip.token)
    growInput()
    updateAutocomplete(inputText())
  })
}

function handleKey(key: KeyEvent): void {
  if (key.ctrl && key.name === "q") {
    quitTrine()
  }
  if (key.ctrl && key.shift && key.name === "c") {
    copySelection()
    return
  }
  if (key.ctrl && key.name === "c") {
    const now = Date.now()
    if (lastCtrlC !== null && now - lastCtrlC < 700) {
      quitTrine()
    }
    lastCtrlC = now
    if (status.busy) {
      setBusy(false)
      send({ type: "cancel" })
    } else if (inputText()) {
      setInputText("")
      updateAutocomplete("")
      renderNotice("info", "input cleared — ctrl+c again to quit")
    } else {
      renderNotice("info", "ctrl+c again to quit")
    }
    return
  }

  if (approvalOpen()) {
    approvalKeyInput(key)
    return
  }
  if (promptOpen()) {
    if (key.ctrl && key.name === "v") {
      send({ type: "read_clipboard" })
      return
    }
    promptKeyInput(key)
    return
  }
  if (addFormOpen()) {
    addFormKeyInput(key)
    return
  }
  if (settingsOpen()) {
    settingsKeyInput(key)
    return
  }
  if (menuOpen()) {
    if (messageHistoryActive() && key.name === "c") {
      messageKeyExtra(key)
      return
    }
    menuKeyInput(key)
    return
  }

  if (!input.focused) input.focus()

  if (key.ctrl && key.name === "p") {
    openPalette()
    return
  }
  if (key.ctrl && key.name === "r") {
    openMessageHistory()
    return
  }
  if (key.ctrl && key.name === "f") {
    openFindMenu()
    return
  }
  if (key.ctrl && key.name === "g") {
    void openExternalEditor()
    return
  }
  if ((key.meta || key.option) && key.name === "up" && status.queued > 0) {
    send({ type: "queue_pop" })
    return
  }
  if (key.ctrl && key.shift && key.name === "t") {
    toggleStats()
    return
  }
  if (key.ctrl && key.name === "t") {
    runCommand("/tools")
    return
  }
  if (key.ctrl && key.name === "o") {
    runCommand("/thinking")
    return
  }
  if (key.ctrl && key.name === "b") {
    toggleLedgerPanel()
    return
  }

  if (
    (key.name === "return" || key.name === "enter") &&
    !inputText() &&
    !suggestionsShown &&
    toggleLastTool()
  ) {
    return
  }

  const page = Math.max(3, Math.floor((views.chatBox?.height ?? 24) - 1))
  const editing = inputText().length > 0
  if (key.name === "pageup" || (key.ctrl && key.name === "u" && !editing)) {
    scrollChat(-(key.ctrl ? Math.ceil(page / 2) : page))
    return
  }
  if (key.name === "pagedown" || (key.ctrl && key.name === "d" && !editing)) {
    scrollChat(key.ctrl ? Math.ceil(page > 1 ? Math.ceil(page / 2) : page) : page)
    return
  }
  if (key.name === "end" || (key.ctrl && key.name === "e" && !editing)) {
    stickChat()
    return
  }
  if (key.name === "up" && !inputText()) {
    openMessageHistory()
    return
  }
  if ((key.name === "tab" && key.shift) || key.name === "backtab" || key.name === "btab") {
    send({ type: "turbo" })
    return
  }
  if (key.ctrl && key.name === "y") {
    send({ type: "copy" })
  } else if (key.name === "escape") {
    if (suggestionsShown) {
      suggestionsShown = false
      autoComplete.content = t``
      autoComplete.height = 0
      return
    }
    if (status.busy) {
      const now = Date.now()
      const since = status.busySince
      if (escArmed && escArmed.since === since && now - escArmed.at < ESC_CANCEL_WINDOW_MS) {
        escArmed = null
        setBusy(false)
        send({ type: "cancel" })
        renderNotice("info", "turn cancelled")
      } else {
        escArmed = { at: now, since }
        renderNotice("info", "esc again within 5s to stop the turn")
      }
      return
    }
    escArmed = null
    if (inputText()) {
      setInputText("")
      updateAutocomplete("")
    }
  } else if (key.name === "tab") {
    const accepted = suggestionsShown ? acceptSuggestion(inputText()) : null
    if (accepted !== null) {
      setInputText(accepted)
      updateAutocomplete(accepted)
    } else {
      const order = ["basic", "stateless", "hybrid", "auto"]
      const next = order[(order.indexOf(status.mode) + 1) % order.length]
      send({ type: "prompt", text: `/mode ${next}` })
    }
  }
}

async function openExternalEditor(): Promise<void> {
  const renderer = views.renderer
  if (!renderer || !views.input) return
  const editor = process.env.VISUAL || process.env.EDITOR
  if (!editor) {
    renderNotice("error", "no external editor — set $VISUAL or $EDITOR")
    return
  }
  const file = `${session.workspace || "/tmp"}/.trine/prompt-edit.md`
  try {
    mkdirSync(dirname(file), { recursive: true })
    writeFileSync(file, inputText())
  } catch (error) {
    renderNotice("error", `editor prep failed: ${error}`)
    return
  }
  await renderer.suspend()
  try {
    const result = Bun.spawnSync(["sh", "-c", `"${editor}" "$1"`, "editor", file], {
      stdin: "inherit",
      stdout: "inherit",
      stderr: "inherit",
    })
    if (result.exitCode !== 0) {
      renderNotice("error", `editor exited with ${result.exitCode}`)
    } else {
      setInputText(readFileSync(file, "utf8").trimEnd())
    }
  } catch (error) {
    renderNotice("error", `editor failed: ${error}`)
  } finally {
    try {
      unlinkSync(file)
    } catch {}
  }
  await renderer.resume()
  views.input?.focus()
}

async function main(): Promise<void> {
  const port = Number(process.env.TRINE_DRIVE_PORT ?? "")
  if (!Number.isFinite(port) || port <= 0) {
    console.error("TRINE_DRIVE_PORT is not set — run `trine tui`, not this file directly")
    process.exit(1)
  }

  process.on("exit", resetTerminal)
  for (const signal of ["SIGINT", "SIGTERM", "SIGHUP"] as const) {
    process.on(signal, quitTrine)
  }

  // Movement events drive hover highlighting in menus and dialogs.
  const renderer = await createCliRenderer({ exitOnCtrlC: false, enableMouseMovement: true })
  buildUi(renderer)
  wireInput()
  wireKeys(renderer)

  await connect(port)
  updateLedgerVisibility()
  input.focus()
  renderer.start()
}

if (import.meta.main) {
  main().catch((error) => {
    console.error("tui fatal:", error)
    process.exit(1)
  })
}
