import {
  bg,
  BoxRenderable,
  RGBA,
  StyledText,
  TextRenderable,
  bold,
  CliRenderEvents,
  createCliRenderer,
  fg,
  italic,
  t,
  type CliRenderer,
  type TextChunk,
} from "@opentui/core"
import { hintText, truncateLine } from "./viewport.ts"
import { sanitizeControl, wrapChunks, type WrapChunk } from "./wrap.ts"
import { markdownChunks } from "./markdown.ts"
import { logoFor, WORDMARK, WORDMARK_WIDTH } from "./logo.ts"
import { extractSummary, stripSummaryTags } from "./summary.ts"
import { appendFileSync, readFileSync } from "node:fs"
import { formatPromptHistoryEntry, parsePromptHistory, shouldPersistPrompt } from "./history.ts"
import {
  branchLabel,
  parseCommits,
  parseTracking,
  sumNumstat,
  type GitCommit,
} from "./git_info.ts"

import { C, GUTTER, measureFor } from "./theme.ts"

export { C, GAP, GUTTER, READING_MEASURE } from "./theme.ts"

export { HINT, HINT_SEGMENTS, HINT_TAIL, hintText } from "./viewport.ts"

export const status = {
  mode: "basic",
  profile: "",
  turbo: false,
  handshaken: false,
  epochs: 0,
  busy: false,
  plan: false,
  busySince: 0,
  rate: 0,
  budgetLevel: 0,
  showStats: false,
  turnIn: 0,
  turnOut: 0,
  route: "",
  stepIn: 0,
  stepOut: 0,
  totalIn: 0,
  totalCached: 0,
  totalCacheWrite: 0,
  totalOut: 0,
  mcpServers: [] as { name: string; status: string; tools: number; resources: number; prompts: number; error?: string | null }[],
  queued: 0,
  queueItems: [] as string[],
}

export type ToolsMode = "detailed" | "concise" | "hidden"
export const toolsMode: { value: ToolsMode } = { value: "detailed" }

export const thinkingVisible: { value: boolean } = { value: true }

export interface DeltaSlot {
  buf: string
  line: LogicalLine | null
}

export const chat: { answer: DeltaSlot; thinking: DeltaSlot } = {
  answer: { buf: "", line: null },
  thinking: { buf: "", line: null },
}

export const chatHistory: string[] = []

export const userMessages: string[] = []

let promptHistoryLoaded = false

function promptHistoryPath(): string | null {
  return session.workspace ? `${session.workspace}/.trine/history.jsonl` : null
}

/// Load the persisted prompt history once the workspace is known. Older
/// entries go first so the menu (which reverses) still shows the newest on top.
export function loadPromptHistory(): void {
  if (promptHistoryLoaded) return
  const path = promptHistoryPath()
  if (!path) return
  promptHistoryLoaded = true
  let text = ""
  try {
    text = readFileSync(path, "utf8")
  } catch {
    return
  }
  const saved = parsePromptHistory(text)
  if (saved.length) userMessages.unshift(...saved)
}

function persistPrompt(text: string): void {
  const path = promptHistoryPath()
  if (!path || !shouldPersistPrompt(userMessages, text)) return
  try {
    appendFileSync(path, formatPromptHistoryEntry(text))
  } catch {
    // History is a convenience; a read-only workspace must not break a turn.
  }
}

export interface ProviderInfo {
  name: string
  kind: string
  model: string
  base_url: string
  models?: string[]
}

export const providers: {
  cache: ProviderInfo[]
  current: string
  models: Record<string, string[]>
} = { cache: [], current: "", models: {} }

export const session = {
  workspace: "",
}

export function saveDraft(): void {
  const text = inputText()
  if (!session.workspace || !text.trim()) return
  void Bun.write(`${session.workspace}/.trine/draft`, text).catch(() => {})
}

export async function restoreDraft(): Promise<void> {
  if (!session.workspace) return
  try {
    const text = await Bun.file(`${session.workspace}/.trine/draft`).text()
    if (text.trim() && views.input && !inputText()) {
      setInputText(text)
      renderNotice("info", "draft restored (clear with ctrl+c)")
    }
  } catch {
  }
}

export const INPUT_MIN_HEIGHT = 3
export const INPUT_MAX_HEIGHT = 8
/// Visible text rows before the input stops growing and starts scrolling.
export const INPUT_MAX_LINES = 5

export function inputText(): string {
  return views.input?.plainText ?? ""
}

export function setInputText(text: string): void {
  const input = views.input
  if (!input) return
  input.setText(text)
  try {
    input.gotoBufferEnd()
  } catch {
  }
  growInput()
}

/// Rows the text occupies once wrapped to `width` cells. OpenTUI's
/// `virtualLineCount` reports logical lines only, so wrapping is counted here
/// with the same wrapper the chat uses.
function wrappedRows(text: string, width: number): number {
  const cells = Math.max(1, Math.floor(width))
  let rows = 0
  for (const line of text.split("\n")) {
    rows += Math.max(1, wrapChunks([{ text: line }], cells).length)
  }
  return Math.max(1, rows)
}

export function growInput(): void {
  const input = views.input
  if (!input) return
  const width = input.width > 0 ? input.width : contentWidth()
  const rows = wrappedRows(inputText(), width)
  const height = Math.min(INPUT_MAX_LINES, rows)
  if (input.height !== height) input.height = height
  const hint = views.scrollHint
  if (!hint) return
  const hidden = Math.max(0, rows - height)
  if (hidden > 0) {
    hint.content = t`${fg(C.dim)(`↕ ${hidden} more line${hidden === 1 ? "" : "s"} · scroll with ↑/↓`)}`
    hint.height = 1
  } else {
    hint.content = ""
    hint.height = 0
  }
}

export const views: {
  renderer: CliRenderer | null
  chatBox: BoxRenderable | null

  brandText: TextRenderable | null

  metaText: TextRenderable | null

  statsText: TextRenderable | null
  emptyBox: BoxRenderable | null

  emptyLeft: TextRenderable | null

  emptyRight: BoxRenderable | null

  emptyLogo: TextRenderable | null

  emptyWord: TextRenderable | null
  cardBox: BoxRenderable | null
  cardText: TextRenderable | null
  noticeText: TextRenderable | null
  jumpHint: TextRenderable | null
  composerStatus: TextRenderable | null
  scrollHint: TextRenderable | null
  hint: TextRenderable | null
  ledgerText: TextRenderable | null
  ledgerBox: BoxRenderable | null
  accentBar: BoxRenderable | null
  input: import("@opentui/core").TextareaRenderable | null
} = {
  renderer: null,
  chatBox: null,
  brandText: null,
  metaText: null,
  statsText: null,
  emptyBox: null,
  emptyLeft: null,
  emptyRight: null,
  emptyLogo: null,
  emptyWord: null,
  cardBox: null,
  cardText: null,
  noticeText: null,
  jumpHint: null,
  composerStatus: null,
  scrollHint: null,
  hint: null,
  ledgerText: null,
  ledgerBox: null,
  accentBar: null,
  input: null,
}

const ledgerPanel = {
  text: "",
  interesting: false,
  override: null as boolean | null,
}

const LEDGER_PANEL_WIDTH = 42
const PANEL_LINE_CAP = 80
const PANEL_MAX_BODY = 16
const GIT_COMMITS_SHOWN = 3
const GIT_REFRESH_MS = 1500

export interface TodoItem {
  content: string
  status: string
}

export const todoState: { items: TodoItem[] } = { items: [] }

const TODO_RECHECK =
  "Before answering: re-check the goal and the current todo list — mark the items that are already done, keep the in-progress one honest, and add anything missing."

export function promptWithTodoCheckpoint(text: string): string {
  return todoState.items.length > 0 ? `${text}\n\n[checkpoint] ${TODO_RECHECK}` : text
}

/** Repository facts for the task card, refreshed on real events only. */
const gitPanel = {
  isRepo: false,
  branch: "",
  ahead: 0,
  behind: 0,
  dirty: 0,
  commits: [] as GitCommit[],
  // Lines the agent wrote, summed from edit/write tool diffs.
  aiAdded: 0,
  aiRemoved: 0,
  // Uncommitted working-tree diff, for context.
  treeAdded: 0,
  treeRemoved: 0,
}
let lastGitRefresh = 0

function gitOutput(args: string[]): string | null {
  if (!session.workspace) return null
  try {
    const result = Bun.spawnSync(["git", "-C", session.workspace, ...args], {
      stdout: "pipe",
      stderr: "pipe",
    })
    if (!result.success) return null
    return result.stdout.toString()
  } catch {
    return null
  }
}

/** Refresh branch, history and line counts. Throttled unless forced. */
export function refreshGitPanel(force = false): void {
  if (!session.workspace) return
  const now = Date.now()
  if (!force && now - lastGitRefresh < GIT_REFRESH_MS) return
  lastGitRefresh = now
  gitPanel.isRepo = gitOutput(["rev-parse", "--is-inside-work-tree"])?.trim() === "true"
  if (!gitPanel.isRepo) {
    gitPanel.branch = ""
    gitPanel.ahead = 0
    gitPanel.behind = 0
    gitPanel.dirty = 0
    gitPanel.commits = []
    gitPanel.treeAdded = 0
    gitPanel.treeRemoved = 0
    return
  }
  const rawBranch = gitOutput(["rev-parse", "--abbrev-ref", "HEAD"])
  const detachedHash =
    rawBranch?.trim() === "HEAD" ? gitOutput(["rev-parse", "--short", "HEAD"]) : null
  gitPanel.branch = branchLabel(rawBranch, detachedHash)
  const tracking = parseTracking(
    gitOutput(["rev-list", "--left-right", "--count", "@{upstream}...HEAD"]),
  )
  gitPanel.ahead = tracking.ahead
  gitPanel.behind = tracking.behind
  gitPanel.dirty = (gitOutput(["status", "--porcelain"]) ?? "")
    .split("\n")
    .filter((line) => line.trim()).length
  gitPanel.commits = parseCommits(
    gitOutput(["log", "--format=%h%x1f%s", "-n", String(GIT_COMMITS_SHOWN)]),
    GIT_COMMITS_SHOWN,
  )
  const tree = sumNumstat(gitOutput(["diff", "--numstat", "HEAD"]))
  gitPanel.treeAdded = tree.added
  gitPanel.treeRemoved = tree.removed
}

function ledgerPlanItems(text: string): string[] {
  const lines = text.split("\n")
  const start = lines.findIndex((line) => line.trim() === "PLAN:")
  if (start < 0) return []
  const out: string[] = []
  for (let i = start + 1; i < lines.length; i++) {
    const line = lines[i]
    const trimmed = line.trim()
    if (!trimmed) continue
    if (/^[A-Z][A-Z ()/-]+:/.test(trimmed)) break
    if (line.startsWith("  ")) out.push(trimmed)
  }
  return out
}

/** The task the agent is working on, so a plan is always shown when one exists. */
function fallbackTask(): string {
  const fromLedger = ledgerPanel.text
    .split("\n")
    .find((line) => line.startsWith("TASK: "))
    ?.slice("TASK: ".length)
    .trim()
  if (fromLedger) return fromLedger
  // Fall back to the latest visible prompt, so /clear really empties the card.
  for (let index = lines.length - 1; index >= 0; index--) {
    if (!lines[index].userPrompt) continue
    const text = lines[index].text.replace(/^›\s*/, "").trim()
    if (text) return text.split("\n")[0]
  }
  return ""
}

function planRow(
  mark: string,
  text: string,
  color: string,
  width: number,
): { text: string; color: string } {
  return { text: `${mark} ${truncateLine(text, Math.max(4, width - 2))}`, color }
}

/** Todo list first, then the model's ledger plan, then the task itself. */
function planRows(width: number): { text: string; color: string }[] {
  if (todoState.items.length) {
    return todoState.items.slice(0, 8).map((item) => {
      const active = item.status === "in_progress"
      const done = item.status === "completed"
      const mark = done ? "☑" : active ? "[~]" : item.status === "cancelled" ? "·" : "☐"
      return planRow(mark, item.content, done ? C.dim : active ? C.violetSoft : C.muted, width)
    })
  }
  const fromLedger = ledgerPlanItems(ledgerPanel.text)
  if (fromLedger.length) {
    return fromLedger.slice(0, 8).map((entry) => {
      const parsed = /^\[( |x|>)\]\s*(?:\d+\.\s*)?(.*)$/.exec(entry)
      if (!parsed) return planRow("☐", entry, C.muted, width)
      const [, marker, body] = parsed
      const mark = marker === "x" ? "☑" : marker === ">" ? "[~]" : "☐"
      const color = marker === "x" ? C.dim : marker === ">" ? C.violetSoft : C.muted
      return planRow(mark, body, color, width)
    })
  }
  const task = fallbackTask()
  return task
    ? [planRow("[~]", `task: ${task}`, C.violetSoft, width)]
    : [{ text: "no active plan", color: C.dim }]
}

function cardContent(maxRows: number): { content: StyledText; rows: number } {
  const width = LEDGER_PANEL_WIDTH - 4
  const rows: { text: string; color: string }[] = []
  const total = todoState.items.length
  if (total > 0) {
    const done = todoState.items.filter((item) => item.status === "completed").length
    const barWidth = 12
    const filled = Math.round((done / total) * barWidth)
    rows.push({
      text: `[${"█".repeat(filled)}${"░".repeat(barWidth - filled)}] ${done}/${total}`,
      color: C.violetSoft,
    })
  }
  rows.push(...planRows(width))
  if (gitPanel.isRepo) {
    rows.push({ text: "", color: C.dim })
    const tracking =
      gitPanel.ahead || gitPanel.behind ? `  ↑${gitPanel.ahead} ↓${gitPanel.behind}` : ""
    rows.push({
      text: truncateLine(`GIT  ${gitPanel.branch}${tracking}`, width),
      color: C.violet,
    })
    if (gitPanel.aiAdded || gitPanel.aiRemoved) {
      rows.push({ text: `ai   +${gitPanel.aiAdded} −${gitPanel.aiRemoved}`, color: C.green })
    }
    rows.push({
      text: truncateLine(
        `tree +${gitPanel.treeAdded} −${gitPanel.treeRemoved} · ${gitPanel.dirty} dirty`,
        width,
      ),
      color: C.muted,
    })
    for (const commit of gitPanel.commits) {
      rows.push({ text: truncateLine(`${commit.hash} ${commit.subject}`, width), color: C.dim })
    }
  }
  const kept = rows.slice(0, Math.max(1, maxRows))
  const out: TextChunk[] = kept.map((row) => ({
    text: row.text + "\n",
    fg: RGBA.fromHex(row.color),
    __isChunk: true,
  }))
  return { content: new StyledText(out), rows: kept.length }
}

export function renderTodoCard(): number {
  const box = views.cardBox
  const text = views.cardText
  if (!box || !text) return 0
  const title = todoState.items.length
    ? ` Todo  ${todoState.items.filter((i) => i.status === "completed").length}/${todoState.items.length} `
    : " Plan "
  // A short terminal still needs the chat: never let the card eat the screen.
  const maxBody = Math.max(4, Math.min(PANEL_MAX_BODY, (views.renderer?.height ?? 24) - 12))
  const { content, rows } = cardContent(maxBody)
  text.content = content
  box.title = title
  box.height = Math.max(1, rows) + 3
  updateLedgerVisibility()
  return box.height
}

function sectionHasEntries(text: string, header: string): boolean {
  const lines = text.split("\n")
  const start = lines.findIndex((line) => line.trim() === header)
  if (start < 0) return false
  for (let i = start + 1; i < lines.length; i++) {
    const trimmed = lines[i].trim()
    if (!trimmed) continue
    if (/^[A-Z][A-Z ()/-]+:/.test(trimmed)) return false
    if (lines[i].startsWith("  ")) return true
  }
  return false
}

function isInterestingLedger(text: string): boolean {
  return (
    sectionHasEntries(text, "PLAN:") ||
    sectionHasEntries(text, "TOUCHED FILES:") ||
    sectionHasEntries(text, "FAILED ATTEMPTS (DO NOT REPEAT):")
  )
}

function clampPanelLines(text: string): string {
  let inFailed = false
  return text
    .split("\n")
    .map((line) => {
      const trimmed = line.trim()
      if (trimmed === "FAILED ATTEMPTS (DO NOT REPEAT):") {
        inFailed = true
        return line
      }
      if (trimmed && !line.startsWith("  ") && /^[A-Z]/.test(trimmed)) inFailed = false
      if (inFailed && line.length > PANEL_LINE_CAP) {
        return line.slice(0, PANEL_LINE_CAP - 1) + "…"
      }
      return line
    })
    .join("\n")
}

export function setLedgerText(text: string): void {
  ledgerPanel.text = clampPanelLines(text)
  ledgerPanel.interesting = isInterestingLedger(ledgerPanel.text)
  if (views.ledgerText) views.ledgerText.content = ledgerPanel.text
  refreshGitPanel()
  renderTodoCard()
}

export function toggleLedgerPanel(): void {
  const current = ledgerPanel.override ?? ledgerPanel.interesting
  ledgerPanel.override = !current
  renderNotice("info", `task card: ${!current ? "shown" : "hidden"} (ctrl+b)`)
  updateLedgerVisibility()
}

let rewrapPending = false

export function updateLedgerVisibility(): void {
  const box = views.cardBox
  const renderer = views.renderer
  if (!box || !renderer) return
  const hasBody =
    todoState.items.length > 0 ||
    ledgerPlanItems(ledgerPanel.text).length > 0 ||
    fallbackTask().length > 0
  const show =
    renderer.width >= 96 &&
    (ledgerPanel.override ?? (ledgerPanel.interesting || hasBody))
  const width = show ? LEDGER_PANEL_WIDTH : 0
  if (box.visible !== show || box.width !== width) {
    box.visible = show
    box.width = width
    rebuildWindow()
    // The chat column only learns its new width on the next layout pass.
    // Re-wrap after that frame, otherwise rows built for the wide viewport
    // are truncated inside the narrower one (torn, elided lines).
    if (!rewrapPending) {
      rewrapPending = true
      renderer.once(CliRenderEvents.FRAME, () => {
        rewrapPending = false
        rebuildWindow()
      })
    }
  }
}

const EMPTY_ROW_WIDTH = 74
const EMPTY_HINTS_WIDTH = 32

function wordmarkFor(width: number): string[] {
  if (width >= WORDMARK_WIDTH) return WORDMARK
  if (width >= 9) return ["t r i n e"]
  if (width >= 5) return ["trine"]
  return []
}

function emptyArea(): { width: number; height: number } {
  const chat = views.chatBox
  const renderer = views.renderer
  const width = chat && chat.width > 0 ? chat.width : (renderer?.width ?? 80)
  const height = chat && chat.height > 0 ? chat.height : Math.max(1, (renderer?.height ?? 24) - 6)
  return { width: Math.max(1, width - 6), height: Math.max(1, height) }
}

function renderEmptyState(): void {
  const box = views.emptyBox
  const hints = views.emptyLeft
  const right = views.emptyRight
  const logoView = views.emptyLogo
  const word = views.emptyWord
  const area = emptyArea()

  const row = area.width >= EMPTY_ROW_WIDTH
  if (box) box.flexDirection = row ? "row" : "column"
  if (right) {
    right.marginLeft = row ? 8 : 0
    right.marginTop = row ? 0 : 1
  }

  const rightSpace = row ? Math.max(9, area.width - EMPTY_HINTS_WIDTH - 8) : area.width
  const logo = logoFor(rightSpace, area.height)
  if (logoView) {
    if (logo) {
      logoView.content = t`${fg(C.violet)(logo.lines.join("\n"))}`
      logoView.height = logo.height
      logoView.visible = true
    } else {
      logoView.content = t``
      logoView.height = 0
      logoView.visible = false
    }
  }

  if (word) {
    const lines = wordmarkFor(rightSpace)
    word.content = t`${fg(C.violetSoft)(lines.join("\n"))}`
    word.height = lines.length
    word.visible = lines.length > 0
    word.marginTop = logo ? 1 : 0
  }

  if (hints) {
    hints.content = t`${fg(C.violetSoft)("Welcome, Your Honor.")}

${fg(C.violet)("/mode")}${fg(C.dim)("     Switch engine mode")}
${fg(C.violet)("/models")}${fg(C.dim)("   Pick model or provider")}
${fg(C.violet)("/turbo")}${fg(C.dim)("    Toggle instant execution")}

${fg(C.dim)("type a message to begin")}`
  }
}

let emptyLayout = { width: -1, height: -1 }
export function updateEmptyState(): void {
  const box = views.emptyBox
  if (!box || box.isDestroyed) return
  const empty = lines.length === 0
  if (box.visible !== empty) box.visible = empty
  if (!empty) return
  const area = emptyArea()
  if (area.width !== emptyLayout.width || area.height !== emptyLayout.height) {
    emptyLayout = area
    renderEmptyState()
  }
}

export const chatScroll = { follow: true, atBottom: true }

const BOTTOM_SLACK = 3

export interface ToolMeta {
  name: string
  body: string
  detail: string[]
  failed: boolean
  done: boolean
}

/** A collapsed group of process output (thinking + tool calls) for one step. */
export interface BlockMeta {
  title: string
  expanded: boolean
  done: boolean
  failed: boolean
  /** Tool calls folded into the block (thinking lines are not counted). */
  tools: number
}

export type MessageAction = "edit" | "copy" | "retry" | "undo" | "revert_all"

interface ActionButton {
  action: MessageAction
  start: number
  end: number
}

interface ActionRow {
  prompt: string
  buttons: ActionButton[]
}

interface LogicalLine {
  chunks: WrapChunk[]
  text: string
  histIdx: number
  index: number
  tool?: ToolMeta
  expanded?: boolean
  actionRow?: ActionRow
  /** This line is a block header. */
  block?: BlockMeta
  /** This line belongs to a block and is hidden while it is collapsed. */
  blockChild?: BlockMeta
  /** User turn this line belongs to (0 = before the first prompt). */
  turn?: number
  /** This line is the visible prompt of a turn (kept when the turn collapses). */
  userPrompt?: boolean
  /** This line is a "queued ›" prompt, clickable to remove it from the queue. */
  queued?: string
}

interface ChatRow {
  el: TextRenderable
  text: string
  line?: LogicalLine
  /** False for control rows (block/tool headers): clicks toggle, not select. */
  selectable: boolean
}

const lines: LogicalLine[] = []
const lineRows: ChatRow[][] = []
/** Block that is still collecting thinking/tool output, if any. */
let openBlock: LogicalLine | null = null
let flatRows: ChatRow[] | null = null
let mounted: ChatRow[] = []
let wrapWidth = 0
let answerStartIdx = -1
let rowsFromBottom = 0

/** How many user turns stay verbatim in the visible chat. */
export const VISIBLE_HISTORY_TURNS = 10
let turnSeq = 0
let currentTurn = 0
let pendingSummary = ""
let currentTurnAnswer = ""
const turnSummaries = new Map<number, string>()
const collapsedTurns = new Set<number>()

const allRows = (): ChatRow[] => (flatRows ??= lineRows.flat())

function invalidateRows(): void {
  flatRows = null
}

const CHAT_LEFT_PAD = GUTTER

function contentWidth(): number {
  const box = views.chatBox
  const width = box && box.width > 0 ? box.width : (views.renderer?.width ?? 80) - CHAT_LEFT_PAD
  // Cap the measure: full-width prose on a wide terminal is hard to read.
  return measureFor(Math.floor(width) - CHAT_LEFT_PAD)
}

function viewportRows(): number {
  return Math.max(1, Math.floor(views.chatBox?.height ?? 0))
}

function maxFromBottom(): number {
  return Math.max(0, allRows().length - viewportRows())
}

function toStyled(chunks: readonly WrapChunk[]): StyledText {
  const color = (value: unknown): unknown =>
    typeof value === "string" ? RGBA.fromHex(value) : value
  return new StyledText(
    chunks.map((chunk) => {
      const out: TextChunk = { text: chunk.text, __isChunk: true }
      if (chunk.fg !== undefined) out.fg = color(chunk.fg) as TextChunk["fg"]
      if (chunk.bg !== undefined) out.bg = color(chunk.bg) as TextChunk["bg"]
      if (chunk.attributes !== undefined) out.attributes = chunk.attributes as number
      if (chunk.link !== undefined) out.link = chunk.link as TextChunk["link"]
      return out
    }),
  )
}

function wrapAt(): number {
  return wrapWidth > 0 ? wrapWidth : contentWidth()
}

function makeRow(chunks: readonly WrapChunk[], line?: LogicalLine, selectable = true): ChatRow {
  const text = chunks.map((chunk) => chunk.text).join("")
  const el = new TextRenderable(views.renderer!, {
    content: toStyled(chunks),
    width: "100%",
    height: 1,
    flexShrink: 0,
    wrapMode: "none",
    truncate: true,
  })
  // Control rows (block/tool headers) toggle on click; starting a text
  // selection there would swallow the click and copy junk on mouse-up.
  el.selectable = selectable
  return { el, text, line, selectable }
}

/** Header, queued and tool-header rows are controls; detail and message rows stay selectable. */
function rowSelectable(line: LogicalLine | undefined, rowIndex: number): boolean {
  if (!line) return true
  if (line.block) return false
  if (line.queued) return false
  if (line.tool && rowIndex === 0) return false
  return true
}

function lineRowChunks(line: LogicalLine): WrapChunk[][] {
  if (line.blockChild && !line.blockChild.expanded) return []
  const rows = wrapChunks(line.chunks, wrapAt())
  if (line.tool && (line.expanded || line.blockChild?.expanded)) {
    const base = line.tool.failed ? C.red : C.dim
    const detail = line.tool.detail.slice(0, 12)
    for (const entry of detail) {
      const color = entry.startsWith("+")
        ? C.green
        : entry.startsWith("-")
          ? C.red
          : entry.startsWith("@@")
            ? C.dim
            : base
      rows.push(...wrapChunks([{ text: `    ${entry}`, fg: color }], wrapAt()))
    }
    if (line.tool.detail.length > detail.length) {
      rows.push(...wrapChunks([{ text: `    … ${line.tool.detail.length - detail.length} more lines`, fg: C.dim }], wrapAt()))
    }
  }
  return rows
}

function buildRows(line: LogicalLine): ChatRow[] {
  return lineRowChunks(line).map((chunks, index) => makeRow(chunks, line, rowSelectable(line, index)))
}

function chunksOf(styled: { chunks?: TextChunk[] }): WrapChunk[] {
  const src = styled.chunks ?? []
  const out: WrapChunk[] = []
  for (const chunk of src) {
    // Keep terminal controls out of both the screen and chatHistory/export.
    const text = chunk && typeof chunk.text === "string" ? sanitizeControl(chunk.text) : ""
    if (!chunk || text.length === 0) continue
    out.push({
      text,
      fg: chunk.fg,
      bg: chunk.bg,
      attributes: chunk.attributes,
      link: chunk.link,
    })
  }
  return out
}

function appendLine(styled: { chunks?: TextChunk[] }): LogicalLine {
  const chunks = chunksOf(styled)
  const text = chunks.map((chunk) => chunk.text).join("")
  const line: LogicalLine = {
    chunks,
    text,
    histIdx: chatHistory.length,
    index: lines.length,
    turn: currentTurn,
  }
  chatHistory.push(text)
  lines.push(line)
  lineRows.push(buildRows(line))
  invalidateRows()
  return line
}

function setLineAt(index: number, styled: { chunks?: TextChunk[] }): void {
  const line = lines[index]
  if (!line) return
  line.chunks = chunksOf(styled)
  line.text = line.chunks.map((chunk) => chunk.text).join("")
  chatHistory[line.histIdx] = line.text
  refreshLineRows(index)
}

function refreshLineRows(index: number): void {
  const line = lines[index]
  if (!line) return
  const previous = lineRows[index] ?? []
  const nextChunks = lineRowChunks(line)
  const next: ChatRow[] = []
  for (let i = 0; i < nextChunks.length; i++) {
    const text = nextChunks[i].map((chunk) => chunk.text).join("")
    const old = previous[i]
    if (old && old.text === text) {
      old.line = line
      next.push(old)
    } else if (old) {
      old.el.content = toStyled(nextChunks[i])
      old.text = text
      old.line = line
      next.push(old)
    } else {
      next.push(makeRow(nextChunks[i], line, rowSelectable(line, i)))
    }
  }
  lineRows[index] = next
  invalidateRows()
}

function dropLineAt(index: number): void {
  const [line] = lines.splice(index, 1)
  lineRows.splice(index, 1)
  for (let i = index; i < lines.length; i++) lines[i].index = i
  // Keep chatHistory aligned even when a middle line is dropped: later
  // lines address it by histIdx, so a stale slot would garble exports/find.
  if (line) {
    chatHistory.splice(line.histIdx, 1)
    for (const later of lines) {
      if (later.histIdx > line.histIdx) later.histIdx -= 1
    }
  }
  if (line?.blockChild && line.tool) {
    line.blockChild.tools = Math.max(0, line.blockChild.tools - 1)
    const header = lines.find((entry) => entry.block === line.blockChild)
    if (header) refreshBlockLine(header)
  }
  invalidateRows()
}

function syncScrollState(): void {
  chatScroll.atBottom = rowsFromBottom <= BOTTOM_SLACK
  chatScroll.follow = chatScroll.atBottom
  updateJumpHint()
}

export function rebuildWindow(): void {
  const box = views.chatBox
  if (!box || box.isDestroyed || !(box.height > 0)) return
  if (wrapWidth !== contentWidth()) {
    wrapWidth = contentWidth()
    for (let i = 0; i < lines.length; i++) lineRows[i] = buildRows(lines[i])
    invalidateRows()
  }
  const total = allRows()
  const rows = viewportRows()
  rowsFromBottom = Math.max(0, Math.min(rowsFromBottom, Math.max(0, total.length - rows)))
  const start = Math.max(0, total.length - rowsFromBottom - rows)
  syncChildren(box, total.slice(start, start + rows))
  syncScrollState()
}

function syncChildren(box: BoxRenderable, desired: ChatRow[]): void {
  const wanted = new Set(desired)
  const current: ChatRow[] = []
  const removed: ChatRow[] = []
  for (const row of mounted) {
    if (wanted.has(row)) current.push(row)
    else {
      removed.push(row)
      try {
        box.remove(row.el)
      } catch {
      }
    }
  }
  const placed = new Set(current)
  let cursor = 0
  for (const row of desired) {
    if (cursor < current.length && current[cursor] === row) {
      cursor++
      continue
    }
    if (placed.has(row)) {
      const at = current.indexOf(row)
      if (at >= 0) {
        if (at < cursor) cursor--
        current.splice(at, 1)
      }
      try {
        box.remove(row.el)
      } catch {
      }
    }
    try {
      box.add(row.el, cursor)
    } catch {
    }
    current.splice(cursor, 0, row)
    placed.add(row)
    cursor++
  }
  mounted = desired
  const live = new Set(allRows().map((row) => row.el))
  for (const row of removed) {
    if (live.has(row.el)) continue
    try {
      row.el.destroy()
    } catch {
    }
  }
}

export function renderNotice(level: string, text: string): void {
  const noticeText = views.noticeText
  if (!noticeText) return
  const styled =
    level === "error"
      ? t`${fg(C.red)(` ⚠ ${text}`)}`
      : t`${fg(C.dim)(` · ${text}`)}`
  noticeText.content = styled
}

let jumpVisible = false

function updateJumpHint(): void {
  const hint = views.jumpHint
  if (!hint || hint.isDestroyed) return
  const show = !chatScroll.atBottom
  if (show === jumpVisible) return
  jumpVisible = show
  hint.content = show
    ? t`${fg(C.dim)("  ↓ new output · ")}${fg(C.violet)("click")}${fg(C.dim)(" or ")}${fg(C.violet)("end")}`
    : ""
}

export function scrollChat(deltaLines: number): void {
  rowsFromBottom = Math.max(0, Math.min(rowsFromBottom - deltaLines, maxFromBottom()))
  syncScrollState()
  rebuildWindow()
}

export function stickChat(): void {
  rowsFromBottom = 0
  syncScrollState()
  rebuildWindow()
}

export function addLine(line: ReturnType<typeof t>): void {
  const added = appendLine(line)
  if (chatScroll.follow) rowsFromBottom = 0
  else rowsFromBottom += lineRows[added.index].length
  rebuildWindow()
  renderComposerStatus()
  updateEmptyState()
}

let answerFence = false

const isFenceLine = (text: string): boolean => text.trimStart().startsWith("```")

function answerLineChunks(text: string, inFence: boolean): WrapChunk[] {
  if (isFenceLine(text)) return [{ text, fg: C.dim }]
  if (inFence) return [{ text, fg: C.green }]
  return markdownChunks(text, C)
}

export function appendDelta(
  slot: DeltaSlot,
  text: string,
  color: string,
  kind: "answer" | "thinking",
): void {
  const before = allRows().length
  // A new block of one kind ends the open block of the other kind: otherwise
  // later deltas keep patching a line that now sits above intervening output
  // and the text appears to jump to the bottom only on the next newline.
  if (!slot.line) {
    if (kind === "answer") {
      chat.thinking = { buf: "", line: null }
      // A text-only reply still needs a status block: that is where the
      // model's <summary> is shown instead of "working…".
      ensureBlock()
      currentTurnAnswer += text
    } else {
      chat.answer = { buf: "", line: null }
    }
  } else if (kind === "answer") {
    currentTurnAnswer += text
  }
  const startsBlock = slot.buf === ""
  slot.buf += text
  const parts = slot.buf.split("\n")
  const tail = parts.pop() ?? ""
  let first = startsBlock
  const styled = (s: string, completed: boolean) => {
    if (kind === "answer") {
      const styledText = toStyled(answerLineChunks(s, answerFence))
      if (completed && isFenceLine(s)) answerFence = !answerFence
      return styledText
    }
    const body = !s ? s : first ? `  ● ${s}` : `  ${s}`
    first = false
    return t`${italic(fg(color)(body))}`
  }
  if (kind === "answer" && !slot.line) {
    answerStartIdx = lines.length
    answerFence = false
  }
  const push = (content: ReturnType<typeof styled>): LogicalLine => {
    // The block header must sit above its first child line.
    if (kind === "thinking") ensureBlock()
    const line = appendLine(content)
    if (kind === "thinking") attachToBlock(line)
    return line
  }
  if (parts.length === 0) {
    if (slot.line) setLineAt(slot.line.index, styled(tail, false))
    else slot.line = push(styled(tail, false))
  } else {
    if (slot.line) dropLineAt(slot.line.index)
    for (const completed of parts) push(styled(completed, true))
    slot.line = push(styled(tail, false))
  }
  // Visible answer text ends the process block of this step.
  if (kind === "answer") closeBlock()
  slot.buf = tail
  if (chatScroll.follow) rowsFromBottom = 0
  else rowsFromBottom += Math.max(0, allRows().length - before)
  rebuildWindow()
  renderComposerStatus()
}

export function finalizeDeltas(): void {
  closeBlock()
  chat.answer = { buf: "", line: null }
  chat.thinking = { buf: "", line: null }
  answerStartIdx = -1
  answerFence = false
}

export function restyleAnswerFences(): void {
  if (answerStartIdx < 0) return
  let inFence = false
  for (let i = answerStartIdx; i < lines.length; i++) {
    const text = lines[i].text
    setLineAt(i, toStyled(answerLineChunks(text, inFence)))
    if (isFenceLine(text)) inFence = !inFence
  }
  answerStartIdx = -1
  answerFence = false
  rebuildWindow()
}

export function renderTurnFooter(): void {
  const secs = status.busySince ? (Date.now() - status.busySince) / 1000 : 0
  const tout = Math.max(0, status.totalOut - status.turnOut)
  // A sane streaming rate for a local/remote model is well under this bound;
  // anything above means the counters desynced — hide it instead of lying.
  const rate = secs > 0.3 ? Math.round(tout / secs) : 0
  status.rate = rate > 0 && rate < 100_000 ? rate : 0
  renderHeader()
}

export function chatLinesForFind(): { text: string; index: number }[] {
  const out: { text: string; index: number }[] = []
  const from = Math.max(0, lines.length - 200)
  for (let i = from; i < lines.length; i++) {
    const line = lines[i]
    // Hidden block children are not on screen; jumping to them would not work.
    if (line.blockChild && !line.blockChild.expanded) continue
    const text = line.text.trim()
    if (text) out.push({ text, index: i })
  }
  return out
}

export function jumpToLine(index: number): void {
  let upTo = 0
  for (let i = 0; i < index && i < lineRows.length; i++) upTo += lineRows[i].length
  rowsFromBottom = Math.max(0, Math.min(allRows().length - upTo - viewportRows(), maxFromBottom()))
  syncScrollState()
  rebuildWindow()
}

let pulseFrame = 0

function statusDot(): { dot: string; color: string } {
  if (!status.busy) return { dot: "●", color: C.green }
  return { dot: ["◉", "●", "◌"][pulseFrame % 3], color: C.violetSoft }
}

let pulseShown = -1
export function pulseHeader(): void {
  if (!status.busy) return
  const frame = Math.floor(Date.now() / 400)
  if (frame === pulseShown) return
  pulseShown = frame
  pulseFrame = frame
  renderHeader()
}

function fmtTokens(value: number): string {
  if (value < 1000) return String(value)
  if (value < 1_000_000) {
    const k = value / 1000
    return `${k < 10 ? k.toFixed(1).replace(/\.0$/, "") : Math.round(k)}k`
  }
  const m = value / 1_000_000
  return `${m < 10 ? m.toFixed(1).replace(/\.0$/, "") : Math.round(m)}M`
}

function epochPercentLabel(): string {
  const match = /\((\d+)%\)/.exec(status.profile || "")
  if (match) return `${match[1]}%`
  return status.mode === "auto" ? "50%" : "80%"
}

function statelessProfileLabel(): string {
  const match = /\(([^)]+)\)/.exec(status.profile || "")
  return match ? match[1] : "auto"
}

export function renderHeader(): void {
  const brand = views.brandText
  const meta = views.metaText
  if (brand) {
    const dot = statusDot()
    brand.content = t`${fg(dot.color)(dot.dot)}${fg(C.text)(bold(" trine"))}`
  }
  if (meta) {
    const model = status.route
    // Before the engine's first `session` event the mode/turbo values are
    // defaults, not facts — render placeholders instead of a wrong claim.
    const engine = status.handshaken ? status.mode : "…"
    const safety = !status.handshaken
      ? ""
      : status.turbo ? "⚡ turbo" : "safe"
    const rate = status.rate > 0 ? ` · ${status.rate} tok/s` : ""
    meta.content =
      t`${model ? fg(C.muted)(model) : ""}${model ? fg(C.dim)(" · ") : ""}${fg(C.violetSoft)(engine)}${safety ? fg(C.dim)(" · ") : ""}${safety ? fg(status.turbo ? C.yellow : C.green)(safety) : ""}${rate ? fg(C.dim)(rate) : ""}`
  }
  const stats = views.statsText
  if (stats) {
    stats.height = 1
    const detail = !status.handshaken
      ? "…"
      : status.mode === "hybrid" || status.mode === "auto"
        ? `epoch ${status.epochs} · ${epochPercentLabel()}`
        : status.mode === "stateless"
          ? statelessProfileLabel()
          : "loop"
    const queued = status.queued > 0 ? ` · queued ${status.queued}` : ""
    const plan = status.plan ? " · plan" : ""
    // Budget degradation ladder (src/core/context.rs BUDGET_DEGRADE_PERCENT):
    // level 0 = full budget; level 1+ means the model overflowed its context.
    const budget =
      status.budgetLevel > 0
        ? ` · budget ${[100, 75, 50, 38, 25][Math.min(status.budgetLevel, 4)]}%`
        : ""
    const turnIn = Math.max(0, status.totalIn - status.turnIn)
    const turnOut = Math.max(0, status.totalOut - status.turnOut)
    const extra = status.showStats ? ` · turn +${fmtTokens(turnIn)}/+${fmtTokens(turnOut)}` : ""
    stats.content = t`${fg(C.violet)(detail)}${budget ? fg(C.yellow)(budget) : ""}${fg(C.dim)(" · ")}${fg(C.muted)(`step +${fmtTokens(status.stepIn)}/+${fmtTokens(status.stepOut)}`)}${fg(C.dim)(" · ")}${fg(C.muted)(`total ${fmtTokens(status.totalIn)}/${fmtTokens(status.totalOut)}`)}${fg(C.dim)(" · ")}${fg(C.muted)(`cached ${fmtTokens(status.totalCached)} · write ${fmtTokens(status.totalCacheWrite)}`)}${queued ? fg(C.yellow)(queued) : ""}${plan ? fg(C.violet)(plan) : ""}${extra ? fg(C.dim)(extra) : ""}`
  }
}

export function toggleStats(): void {
  status.showStats = !status.showStats
  renderHeader()
  renderNotice("info", status.showStats ? "system details shown (ctrl+shift+t)" : "system details hidden")
}

export function renderStatus(): void {
  renderHeader()
}

let turnStartIdx = 0

export function setBusy(busy: boolean): void {
  status.busy = busy
  if (busy) {
    turnStartIdx = lines.length
    status.busySince = Date.now()
    status.turnIn = status.totalIn
    status.turnOut = status.totalOut
    // Don't let the previous turn's rate bleed into this turn's header.
    status.rate = 0
  } else {
    status.busySince = 0
  }
  renderStatus()
  renderComposerStatus()
  updateEmptyState()
}

export function renderComposerStatus(): void {
  const line = views.composerStatus
  if (!line) return
  // The header already carries model, mode and plan: repeat none of it here.
  // Only the state, the elapsed time and how to stop belong in this row.
  const queue = status.queued > 0 ? ` · ${status.queued} queued` : ""
  const elapsed = status.busy && status.busySince
    ? ` ${Math.max(0, Math.round((Date.now() - status.busySince) / 1000))}s`
    : ""
  line.content = status.busy
    ? t`${fg(C.yellow)(`✎ writing${elapsed}`)}${fg(C.muted)(" · esc twice to stop")}${fg(C.dim)(queue)}`
    : t`${fg(C.green)("✓ ready")}${fg(C.dim)(queue)}`
}

export function rolledBack(hash?: string): void {
  const from = Math.min(turnStartIdx, lines.length)
  if (from < lines.length) {
    lines.splice(from)
    lineRows.splice(from)
    invalidateRows()
  }
  openBlock = null
  answerStartIdx = -1
  finalizeDeltas()
  status.busy = false
  if (hash) {
    addLine(t`${fg(C.yellow)(`↩ stopped — rolled back to ${hash}`)}`)
    addLine(t`${fg(C.dim)("  changes made during the cancelled turn were discarded (git checkpoint)")}`)
  }
  rebuildWindow()
  renderStatus()
  renderComposerStatus()
}

function toolHeaderChunks(line: LogicalLine): WrapChunk[] {
  const tool = line.tool
  if (!tool) return line.chunks
  const indent = line.blockChild ? "  " : ""
  const arrow = line.expanded ? "▾ " : "▸ "
  const mark = tool.failed ? "✗ " : ""
  const arrowColor = tool.failed ? C.red : tool.done ? C.green : C.violetSoft
  return [
    { text: indent + arrow + mark, fg: arrowColor },
    { text: tool.body, fg: tool.failed ? C.red : tool.done ? C.text : C.dim },
  ]
}

function refreshToolLine(line: LogicalLine): void {
  line.chunks = toolHeaderChunks(line)
  line.text = line.chunks.map((chunk) => chunk.text).join("")
  chatHistory[line.histIdx] = line.text
  refreshLineRows(line.index)
}

function blockHeaderChunks(line: LogicalLine): WrapChunk[] {
  const block = line.block
  if (!block) return line.chunks
  const arrow = block.expanded ? "▾ " : "▸ "
  const mark = block.failed ? "✗ " : ""
  const count =
    block.tools > 0 ? ` · ${block.tools} action${block.tools === 1 ? "" : "s"}` : ""
  return [
    {
      text: arrow + mark,
      fg: block.failed ? C.red : block.done ? C.green : C.violetSoft,
    },
    {
      text: block.title + count,
      fg: block.failed ? C.red : block.done ? C.text : C.dim,
    },
  ]
}

function refreshBlockLine(line: LogicalLine): void {
  line.chunks = blockHeaderChunks(line)
  line.text = line.chunks.map((chunk) => chunk.text).join("")
  chatHistory[line.histIdx] = line.text
  refreshLineRows(line.index)
}

/** Current block, created on the first thinking/tool line of a step. */
function ensureBlock(): LogicalLine {
  if (openBlock && lines[openBlock.index] === openBlock) return openBlock
  const line = appendLine(t``)
  line.block = { title: "working…", expanded: false, done: false, failed: false, tools: 0 }
  refreshBlockLine(line)
  openBlock = line
  return line
}

function attachToBlock(line: LogicalLine): void {
  const block = openBlock
  if (!block || !block.block) return
  line.blockChild = block.block
  if (line.tool) block.block.tools += 1
  refreshBlockLine(block)
  // The line was appended with visible rows; hide it if the block is closed.
  refreshLineRows(line.index)
}

function closeBlock(): void {
  const block = openBlock
  openBlock = null
  if (!block || !block.block) return
  block.block.done = true
  refreshBlockLine(block)
}

function refreshBlockChildren(block: LogicalLine): void {
  const meta = block.block
  if (!meta) return
  for (const line of lines) {
    if (line.blockChild === meta) refreshLineRows(line.index)
  }
}

export function toggleBlockAt(line: LogicalLine): void {
  const block = line.block
  if (!block) return
  block.expanded = !block.expanded
  refreshBlockLine(line)
  refreshBlockChildren(line)
  keepLineVisible(line.index)
  rebuildWindow()
}

/** The model's `<summary>` text becomes the current block title. */
export function applyBlockSummary(text: string): void {
  const title = text.replace(/\s+/g, " ").trim()
  if (!title) return
  pendingSummary = title
  if (currentTurn > 0) turnSummaries.set(currentTurn, title)
  const block =
    (openBlock && lines[openBlock.index] === openBlock ? openBlock : null) ??
    [...lines].reverse().find((line) => line.block && line.turn === currentTurn)
  if (!block || !block.block) return
  block.block.title = title
  refreshBlockLine(block)
  rebuildWindow()
}

function makeSummaryLine(turn: number, summary: string): LogicalLine {
  const chunks: WrapChunk[] = [
    { text: "  ↳ ", fg: C.violetSoft },
    { text: summary, fg: C.dim },
  ]
  return {
    chunks,
    text: chunks.map((chunk) => chunk.text).join(""),
    histIdx: 0,
    index: 0,
    turn,
  }
}

/** Append a collapsed-turn summary as a normal chat line. */
function appendSummaryLine(turn: number, summary: string): void {
  const line = appendLine(t``)
  const chunks: WrapChunk[] = [
    { text: "  ↳ ", fg: C.violetSoft },
    { text: summary, fg: C.dim },
  ]
  line.turn = turn
  line.chunks = chunks
  line.text = chunks.map((chunk) => chunk.text).join("")
  chatHistory[line.histIdx] = line.text
  refreshLineRows(line.index)
}

/** Rebuild the chat arrays after a middle splice, reusing unchanged rows. */
function rebuildChatLines(nextLines: LogicalLine[]): void {
  const reused = new Map<LogicalLine, ChatRow[]>()
  for (let i = 0; i < lines.length; i++) reused.set(lines[i], lineRows[i] ?? [])
  lines.length = 0
  lineRows.length = 0
  chatHistory.length = 0
  for (const line of nextLines) {
    line.index = lines.length
    line.histIdx = chatHistory.length
    chatHistory.push(line.text)
    lines.push(line)
    const rows = reused.get(line)
    if (rows && rows.length > 0) {
      for (const row of rows) row.line = line
      lineRows.push(rows)
    } else {
      lineRows.push(buildRows(line))
    }
  }
  invalidateRows()
}

/** Collapse one old turn to its user prompt + summary line. */
function collapseTurn(turn: number, summary: string): boolean {
  const keep: LogicalLine[] = []
  let insertAt = -1
  for (const line of lines) {
    if (line.turn !== turn) {
      keep.push(line)
      continue
    }
    if (line.userPrompt) {
      keep.push(line)
      insertAt = keep.length
    }
    // Everything else in the turn (answer text, thinking, tools, action row)
    // is replaced by the summary.
  }
  if (insertAt < 0) return false
  keep.splice(insertAt, 0, makeSummaryLine(turn, summary))
  rebuildChatLines(keep)
  return true
}

/**
 * Keep the newest {@link VISIBLE_HISTORY_TURNS} turns exact; every older turn
 * is replaced by the `<summary>` the model wrote at the time.
 */
function compactVisibleHistory(): void {
  if (turnSeq <= VISIBLE_HISTORY_TURNS) return
  const oldest = turnSeq - VISIBLE_HISTORY_TURNS
  let changed = false
  for (let turn = 1; turn <= oldest; turn++) {
    if (collapsedTurns.has(turn)) continue
    const summary = turnSummaries.get(turn)
    if (!summary) continue
    if (collapseTurn(turn, summary)) {
      collapsedTurns.add(turn)
      changed = true
    }
  }
  if (changed) {
    if (chatScroll.follow) rowsFromBottom = 0
    rebuildWindow()
    renderComposerStatus()
  }
}

/** Called at the end of a turn: remember its summary and roll the window. */
export function finishTurn(): void {
  if (currentTurn > 0) {
    const fallback = currentTurnAnswer.replace(/\s+/g, " ").trim().slice(0, 160)
    const summary = pendingSummary || fallback
    if (summary) turnSummaries.set(currentTurn, summary)
  }
  compactVisibleHistory()
  pendingSummary = ""
  currentTurnAnswer = ""
  // A turn just ended: the repository (and the agent's line count) changed.
  refreshGitPanel(true)
  renderTodoCard()
}

export function addToolStart(evt: { name?: string; summary?: string }): void {
  if (toolsMode.value === "hidden") return
  // A tool call separates model messages: close the open text/thinking block
  // so the next one starts at the bottom instead of patching an old line.
  chat.answer = { buf: "", line: null }
  chat.thinking = { buf: "", line: null }
  const name = String(evt.name ?? "tool")
  const summary = String(evt.summary ?? "").trim()
  const body = summary ? `${name}: ${summary}` : name
  ensureBlock()
  const line = appendLine(t``)
  line.tool = { name, body, detail: [], failed: false, done: false }
  line.expanded = false
  attachToBlock(line)
  refreshToolLine(line)
  if (chatScroll.follow) rowsFromBottom = 0
  else rowsFromBottom += lineRows[line.index].length
  rebuildWindow()
}

function toolDetailLines(bodyLines: string[], rawDetail: string): string[] {
  const raw = rawDetail.trim()
  const lines = (raw ? raw.split("\n") : bodyLines.slice(1)).map((l) => l.replace(/\s+$/, ""))
  const filtered = lines.filter(Boolean)
  if (filtered[0] && bodyLines[0] && filtered[0] === bodyLines[0]) filtered.shift()
  return filtered.slice(0, 40)
}

export function renderToolFinished(evt: {
  name?: string
  is_error?: boolean
  preview?: string
  detail?: string
}): void {
  if (toolsMode.value === "hidden") return
  const name = String(evt.name ?? "")
  const failed = Boolean(evt.is_error)
  const preview = String(evt.preview ?? "").trim()
  if (!failed && name === "edit") return
  const before = allRows().length
  const target = [...lines].reverse().find((line) => line.tool && line.tool.name === name && !line.tool.done)
  if (!target || !target.tool) {
    ensureBlock()
    const line = appendLine(t``)
    const bodyLines = preview.split("\n").map((l) => l.replace(/\s+$/, ""))
    line.tool = {
      name,
      body: bodyLines[0] || name,
      // The engine sends the full output separately from the one-line
      // status, so expanding a successful block shows the real content.
      detail: toolDetailLines(bodyLines, String(evt.detail ?? "")),
      failed,
      done: true,
    }
    line.expanded = failed
    attachToBlock(line)
    refreshToolLine(line)
  } else {
    const tool = target.tool
    tool.done = true
    tool.failed = failed
    const bodyLines = preview.split("\n").map((l) => l.replace(/\s+$/, ""))
    tool.body = bodyLines[0] || tool.body
    tool.detail = toolDetailLines(bodyLines, String(evt.detail ?? ""))
    if (failed) target.expanded = true
    if (failed && target.blockChild) {
      target.blockChild.failed = true
      const header = lines.find((line) => line.block === target.blockChild)
      if (header) refreshBlockLine(header)
    }
    refreshToolLine(target)
  }
  if (chatScroll.follow) rowsFromBottom = 0
  else rowsFromBottom += Math.max(0, allRows().length - before)
  rebuildWindow()
}

/** Rows before the first row of this logical line. */
function rowsAbove(index: number): number {
  let rows = 0
  for (let i = 0; i < index && i < lineRows.length; i++) rows += lineRows[i].length
  return rows
}

/** Scroll only as much as needed to keep a line's first row on screen. */
function keepLineVisible(index: number): void {
  const total = allRows().length
  const viewport = viewportRows()
  const top = rowsAbove(index)
  const start = Math.max(0, total - rowsFromBottom - viewport)
  if (top < start) {
    rowsFromBottom = Math.max(0, total - top - viewport)
    syncScrollState()
  }
}

export function toggleToolAtScreenRow(screenY: number): boolean {
  const box = views.chatBox
  if (!box) return false
  const index = Math.floor(screenY - box.y)
  const row = mounted[index]
  const line = row?.line
  if (!line) return false
  if (line.block) {
    // A leftover selection would be auto-copied on mouse-up.
    views.renderer?.clearSelection()
    toggleBlockAt(line)
    return true
  }
  if (!line.tool) return false
  views.renderer?.clearSelection()
  line.expanded = !line.expanded
  refreshToolLine(line)
  keepLineVisible(line.index)
  rebuildWindow()
  return true
}

export function messageActionAt(
  screenX: number,
  screenY: number,
): { action: MessageAction; prompt: string; lineIndex: number } | null {
  const box = views.chatBox
  if (!box) return null
  const row = mounted[Math.floor(screenY - box.y)]
  const line = row?.line
  if (!line?.actionRow) return null
  const col = Math.floor(screenX - box.x) - CHAT_LEFT_PAD
  const hit = line.actionRow.buttons.find((button) => col >= button.start && col < button.end)
  return hit
    ? { action: hit.action, prompt: line.actionRow.prompt, lineIndex: line.index }
    : null
}

/** Text of the visible chat row under a screen coordinate, for multi-click
 * word/line copy. Control rows report `selectable: false`. */
export function textAtScreenRow(
  screenX: number,
  screenY: number,
): { text: string; lineText: string; column: number; selectable: boolean } | null {
  const box = views.chatBox
  if (!box) return null
  const row = mounted[Math.floor(screenY - box.y)]
  if (!row) return null
  return {
    text: row.text,
    lineText: row.line?.text ?? row.text,
    column: Math.max(0, Math.floor(screenX - box.x) - CHAT_LEFT_PAD),
    selectable: row.selectable,
  }
}

export function isLatestUserLine(lineIndex: number): boolean {
  for (let i = lines.length - 1; i >= 0; i--) {
    const line = lines[i]
    if (line.actionRow) return line.index === lineIndex
  }
  return false
}

const STRIKE = 128
export function removeTurnAndMark(lineIndex: number, prefix: string, removedText = ""): void {
  const from = Math.max(0, Math.min(lineIndex, lines.length))
  if (from < lines.length) {
    lines.splice(from)
    lineRows.splice(from)
    invalidateRows()
  }
  openBlock = null
  answerStartIdx = -1
  finalizeDeltas()
  status.busy = false
  const chunks: WrapChunk[] = [{ text: prefix, fg: C.yellow }]
  if (removedText) chunks.push({ text: removedText, fg: C.dim, attributes: STRIKE })
  const line = appendLine(t``)
  line.chunks = chunks
  line.text = chunks.map((chunk) => chunk.text).join("")
  chatHistory[line.histIdx] = line.text
  refreshLineRows(line.index)
  turnStartIdx = lines.length
  if (chatScroll.follow) rowsFromBottom = 0
  else rowsFromBottom += lineRows[line.index].length
  rebuildWindow()
  renderStatus()
  renderComposerStatus()
  updateEmptyState()
}

export function toggleLastTool(): boolean {
  const line = [...lines]
    .reverse()
    .find((entry) => entry.block || (entry.tool && entry.tool.done))
  if (!line) return false
  if (line.block) {
    toggleBlockAt(line)
    return true
  }
  line.expanded = !line.expanded
  refreshToolLine(line)
  rebuildWindow()
  return true
}

export function renderFileDiff(evt: { path: string; added: number; removed: number; patch: string }): void {
  // Count even when tool lines are hidden: this is the agent's own output.
  gitPanel.aiAdded += Math.max(0, evt.added)
  gitPanel.aiRemoved += Math.max(0, evt.removed)
  refreshGitPanel()
  if (toolsMode.value === "hidden") {
    renderTodoCard()
    return
  }
  const detail = evt.patch
    .split("\n")
    .filter((l) => !l.startsWith("---") && !l.startsWith("+++"))
    .slice(0, 24)
  ensureBlock()
  const line = appendLine(t``)
  line.tool = {
    name: "edit",
    body: `edit ${evt.path}  +${evt.added} −${evt.removed}`,
    detail,
    failed: false,
    done: true,
  }
  line.expanded = false
  attachToBlock(line)
  refreshToolLine(line)
  if (chatScroll.follow) rowsFromBottom = 0
  else rowsFromBottom += lineRows[line.index].length
  rebuildWindow()
  renderTodoCard()
}

export function renderTodos(items: { content: string; status: string }[]): void {
  todoState.items = items
  renderTodoCard()
}

export function setMcpServers(servers: { name: string; status: string; tools: number; resources: number; prompts: number; error?: string | null }[]): void {
  status.mcpServers = servers
}

export function addUsage(delta: { in: number; cached: number; cacheWrite?: number; out: number }): void {
  status.stepIn = delta.in
  status.stepOut = delta.out
  status.totalIn += delta.in
  status.totalCached += delta.cached
  status.totalCacheWrite += delta.cacheWrite ?? 0
  status.totalOut += delta.out
  renderStatus()
}

export function resetChat(): void {
  lines.length = 0
  lineRows.length = 0
  openBlock = null
  turnSeq = 0
  currentTurn = 0
  pendingSummary = ""
  currentTurnAnswer = ""
  turnSummaries.clear()
  collapsedTurns.clear()
  invalidateRows()
  answerStartIdx = -1
  rowsFromBottom = 0
  const box = views.chatBox
  if (box && !box.isDestroyed) {
    for (const child of box.getChildren()) {
      if (child === views.emptyBox) continue
      try {
        box.remove(child)
      } catch {
      }
      try {
        child.destroy()
      } catch {
      }
    }
  }
  mounted = []
  wrapWidth = contentWidth()
  chatHistory.length = 0
  finalizeDeltas()
  status.stepIn = status.stepOut = status.totalIn = status.totalCached = status.totalCacheWrite = status.totalOut = 0
  status.queued = 0
  status.queueItems = []
  todoState.items = []
  // A fresh chat starts a fresh line count; the branch/history stay cached.
  gitPanel.aiAdded = 0
  gitPanel.aiRemoved = 0
  refreshGitPanel(true)
  renderTodoCard()
  renderStatus()
  renderComposerStatus()
  updateEmptyState()
}

export function renderWelcome(): void {
  renderEmptyState()
  updateEmptyState()
}

export function renderHistory(
  name: string,
  items: { role?: string; content?: string; summary?: string }[],
): void {
  resetChat()
  interface Reply {
    text: string
    summary: string
  }
  interface Turn {
    user?: string
    replies: Reply[]
    errors: string[]
  }
  const turns: Turn[] = []
  let turn: Turn | null = null
  for (const item of items) {
    const role = String(item.role ?? "")
    const raw = String(item.content ?? "")
    if (role === "user") {
      turn = { user: raw, replies: [], errors: [] }
      turns.push(turn)
      continue
    }
    if (!turn) {
      turn = { replies: [], errors: [] }
      turns.push(turn)
    }
    if (role === "assistant") {
      const summary = String(item.summary ?? "").trim() || extractSummary(raw)
      turn.replies.push({ text: stripSummaryTags(raw), summary })
    } else if (role === "error" && raw.trim()) {
      turn.errors.push(raw)
    }
  }

  const summaryOf = (entry: Turn): string => {
    const tagged = [...entry.replies].reverse().find((reply) => reply.summary)?.summary
    if (tagged) return tagged
    const first = entry.replies.map((reply) => reply.text.trim()).find(Boolean)
    return first ? first.replace(/\s+/g, " ").slice(0, 160) : ""
  }

  const keepFrom = Math.max(0, turns.length - VISIBLE_HISTORY_TURNS)
  turns.forEach((entry, index) => {
    if (entry.user !== undefined) {
      turnSeq += 1
      currentTurn = turnSeq
      addLine(t`${fg(C.violet)(bold("› "))}${fg(C.text)(entry.user)}`)
      const promptLine = lines[lines.length - 1]
      if (promptLine) promptLine.userPrompt = true
      userMessages.push(entry.user)
    }
    const summary = summaryOf(entry)
    if (index < keepFrom) {
      // The turn is out of the visible window: its summary stands in place.
      if (summary) appendSummaryLine(currentTurn, summary)
      collapsedTurns.add(currentTurn)
    } else {
      for (const reply of entry.replies) {
        for (const raw of reply.text.split("\n")) {
          addLine(t`${fg(C.text)(raw.replace(/\r$/, ""))}`)
        }
      }
      for (const error of entry.errors) addLine(t`${fg(C.red)(`[error] ${error}`)}`)
    }
    if (summary) turnSummaries.set(currentTurn, summary)
  })
  currentTurn = turnSeq
  addLine(t`${fg(C.dim)(`· resumed ${name} ·`)}`)
  stickChat()
  renderTodoCard()
  updateEmptyState()
}

const MESSAGE_ACTIONS: { action: MessageAction; label: string }[] = [
  { action: "edit", label: "[edit]" },
  { action: "copy", label: "[copy]" },
  { action: "retry", label: "[retry]" },
  { action: "undo", label: "[undo]" },
  { action: "revert_all", label: "[revert all]" },
]

function appendMessageActions(prompt: string): void {
  const chunks: WrapChunk[] = [{ text: "  " }]
  const buttons: ActionButton[] = []
  let col = 2
  MESSAGE_ACTIONS.forEach((def, i) => {
    if (i > 0) {
      chunks.push({ text: "  ", fg: C.dim })
      col += 2
    }
    buttons.push({ action: def.action, start: col, end: col + def.label.length })
    chunks.push({ text: def.label, fg: C.violetSoft })
    col += def.label.length
  })
  const line = appendLine(t``)
  line.chunks = chunks
  line.text = chunks.map((chunk) => chunk.text).join("")
  chatHistory[line.histIdx] = line.text
  line.actionRow = { prompt, buttons }
  refreshLineRows(line.index)
  if (chatScroll.follow) rowsFromBottom = 0
  else rowsFromBottom += lineRows[line.index].length
  rebuildWindow()
}

export function renderUserMessage(text: string): void {
  closeBlock()
  turnSeq += 1
  currentTurn = turnSeq
  pendingSummary = ""
  currentTurnAnswer = ""
  addLine(t`${fg(C.violet)(bold("› "))}${fg(C.text)(text)}`)
  const promptLine = lines[lines.length - 1]
  if (promptLine) promptLine.userPrompt = true
  persistPrompt(text)
  userMessages.push(text)
  appendMessageActions(text)
  // A new task should show the plan card even before the model sends a ledger.
  renderTodoCard()
}

export function renderQueuedMessage(text: string): void {
  addLine(t`${fg(C.yellow)(bold("queued › "))}${fg(C.text)(text)}`)
  const line = lines[lines.length - 1]
  if (line) line.queued = text
  userMessages.push(text)
}

/** Text of the queued prompt on the row under a screen y, if any. */
export function queuedTextAtScreenRow(screenY: number): string | null {
  const box = views.chatBox
  if (!box) return null
  const row = mounted[Math.floor(screenY - box.y)]
  return row?.line?.queued ?? null
}

/** Drop the visual "queued ›" line once its prompt was removed or started. */
export function removeQueuedLine(text: string): boolean {
  for (let index = lines.length - 1; index >= 0; index--) {
    if (lines[index].queued !== text) continue
    dropLineAt(index)
    rebuildWindow()
    return true
  }
  return false
}

export function renderHint(): void {
  const hint = views.hint
  if (!hint || hint.isDestroyed) return
  hint.content = t`${fg(C.dim)(hintText(views.renderer?.width ?? 80))}`
}

export function renderContextPanel(lines: string[]): void {
  addLine(t`${fg(C.violet)(bold("◆ context"))}`)
  for (const line of lines) addLine(t`${fg(C.muted)(`  ${line}`)}`)
}

export function renderEpochCompacted(epoch: number, reason: string): void {
  status.epochs = epoch + 1
  addLine(t`${fg(C.yellow)(`↻ epoch ${epoch} compacted`)}${fg(C.dim)(` — ${reason}`)}`)
  renderStatus()
}

export function renderInitialLedger(): void {
  const ledgerText = views.ledgerText
  if (!ledgerText) return
  ledgerText.content = `GOAL\n${session.workspace || "—"}\n\nphase: idle\n\nTOUCHED\n—\n\nVERIFY\nnot run\n\nFAILED\n—`
}

export { bg, BoxRenderable, TextRenderable, bold, createCliRenderer, fg, italic, t }
