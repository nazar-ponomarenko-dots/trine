import { sanitizeControl } from "./wrap.ts"

export const HINT_SEGMENTS = [
  "/ commands",
  "Tab mode",
  "Ctrl+P palette",
  "Click ▸ to inspect activity",
  "Shift+Tab Turbo",
] as const

export const HINT_TAIL = "esc cancel · /help"

export const HINT = ` ${HINT_SEGMENTS.join(" · ")} · ${HINT_TAIL}`

export function hintText(width: number): string {
  const limit = Math.max(12, Math.trunc(width) || 12)
  const tail = ` · ${HINT_TAIL}`
  if (tail.length + 1 > limit) return truncateEnd(HINT_TAIL, limit)
  const kept: string[] = []
  for (const segment of HINT_SEGMENTS) {
    if (` ${[...kept, segment].join(" · ")}${tail}`.length > limit) break
    kept.push(segment)
  }
  if (kept.length === 0) return ` ${HINT_TAIL}`
  return ` ${kept.join(" · ")}${tail}`
}

export interface Viewport {

  selected: number

  offset: number
  total: number
  visibleRows: number
}

export const OVERLAY_MIN_WIDTH = 24
export const OVERLAY_MIN_HEIGHT = 6
export const OVERLAY_MARGIN = 4

export function clampSelection(selected: number, total: number): number {
  const n = Math.max(0, Math.trunc(total) || 0)
  if (n === 0) return 0
  if (!Number.isFinite(selected)) return 0
  return Math.min(Math.max(0, Math.trunc(selected)), n - 1)
}

export function computeViewport(
  total: number,
  selectedIndex: number,
  visibleRows: number,
  prevOffset: number,
): Viewport {
  const n = Math.max(0, Math.trunc(total) || 0)
  const rows = Math.max(1, Math.trunc(visibleRows) || 1)
  const selected = clampSelection(selectedIndex, n)
  let offset = Number.isFinite(prevOffset) ? Math.max(0, Math.trunc(prevOffset)) : 0
  if (n > 0) {
    if (selected < offset) {
      offset = selected
    } else if (selected >= offset + rows) {
      offset = selected - rows + 1
    }
  } else {
    offset = 0
  }
  offset = Math.min(Math.max(0, offset), Math.max(0, n - rows))
  return { selected, offset, total: n, visibleRows: rows }
}

export function moveSelection(selected: number, total: number, delta: number): number {
  return clampSelection(selected + delta, total)
}

export function pageSelection(selected: number, total: number, rows: number, direction: 1 | -1): number {
  return clampSelection(selected + direction * Math.max(1, Math.trunc(rows) || 1), total)
}

export function homeSelection(total: number): number {
  return clampSelection(0, total)
}

export function endSelection(total: number): number {
  return clampSelection(Math.max(0, Math.trunc(total) || 0) - 1, total)
}

export interface OverlaySize {
  boxWidth: number
  boxHeight: number
  visibleRows: number
}

export function clampOverlaySize(options: {
  termWidth: number
  termHeight: number
  desiredWidth: number
  desiredHeight: number
  chromeRows: number
  margin?: number
}): OverlaySize {
  const margin = options.margin ?? OVERLAY_MARGIN
  const termWidth = Math.max(1, Math.trunc(options.termWidth) || 1)
  const termHeight = Math.max(1, Math.trunc(options.termHeight) || 1)
  const boxWidth = Math.max(
    Math.min(OVERLAY_MIN_WIDTH, termWidth),
    Math.min(Math.trunc(options.desiredWidth) || OVERLAY_MIN_WIDTH, termWidth - margin),
  )
  const boxHeight = Math.max(
    Math.min(OVERLAY_MIN_HEIGHT, termHeight),
    Math.min(Math.trunc(options.desiredHeight) || OVERLAY_MIN_HEIGHT, termHeight - margin),
  )
  const visibleRows = Math.max(1, boxHeight - Math.max(0, Math.trunc(options.chromeRows) || 0))
  return { boxWidth, boxHeight, visibleRows }
}

export function truncateEnd(text: string, max: number): string {
  const limit = Math.max(0, Math.trunc(max) || 0)
  if (limit === 0) return ""
  const chars = Array.from(text)
  if (chars.length <= limit) return text
  if (limit <= 1) return "…"
  return `${chars.slice(0, limit - 1).join("")}…`
}

export function truncateMiddle(text: string, max: number): string {
  const limit = Math.max(0, Math.trunc(max) || 0)
  if (limit === 0) return ""
  const chars = Array.from(text)
  if (chars.length <= limit) return text
  if (limit <= 3) return chars.slice(0, limit).join("")
  const tail = Math.max(1, Math.floor((limit - 1) / 2))
  const head = Math.max(1, limit - 1 - tail)
  return `${chars.slice(0, head).join("")}…${chars.slice(chars.length - tail).join("")}`
}

function looksLikePath(text: string): boolean {
  if (text.startsWith("@") || text.includes("\\")) return true
  return /[^\s/]\/[^\s]/.test(text)
}

export function truncateLine(text: string, max: number): string {
  // Titles and paths come from the model or the filesystem: never let a
  // control character reach a single-line renderable.
  const flat = sanitizeControl(text).replace(/[\r\n\t]+/g, " ")
  if (looksLikePath(flat)) return truncateMiddle(flat, max)
  return truncateEnd(flat, max)
}

export function scrollIndicator(selected: number, total: number, offset: number, visibleRows: number): string {
  const n = Math.max(0, Math.trunc(total) || 0)
  const rows = Math.max(1, Math.trunc(visibleRows) || 1)
  const current = n === 0 ? 0 : Math.min(clampSelection(selected, n) + 1, n)
  const parts = [`[${current}/${n}]`]
  const off = Math.max(0, Math.trunc(offset) || 0)
  if (off > 0) parts.push(`↑ ${off}`)
  const below = Math.max(0, n - (off + rows))
  if (below > 0) parts.push(`↓ ${below}`)
  return parts.join(" · ")
}

export function wrapPreview(
  text: string,
  width: number,
  maxLines: number,
): { lines: string[]; hidden: number } {
  const w = Math.max(1, Math.trunc(width) || 1)
  const limit = Math.max(1, Math.trunc(maxLines) || 1)
  const chars = Array.from(text.replace(/\s+/g, " ").trim())
  const lines: string[] = []
  let index = 0
  while (index < chars.length && lines.length < limit) {
    lines.push(chars.slice(index, index + w).join(""))
    index += w
  }
  return { lines, hidden: Math.max(0, chars.length - index) }
}

export function commandPreview(command: string, width: number, maxLines = 2): string[] {
  const w = Math.max(1, Math.trunc(width) || 1)
  const { lines, hidden } = wrapPreview(command, w, maxLines)
  const body = [...lines]
  if (hidden > 0) {
    const note = ` … (+${hidden} chars)`
    const keep = Math.max(0, w - note.length)
    if (body.length === 0) {
      body.push(note.trim())
    } else {
      body[body.length - 1] = `${body[body.length - 1].slice(0, keep)}${note}`
    }
  }
  return body
}
