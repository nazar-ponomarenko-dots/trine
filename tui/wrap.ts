export interface WrapChunk {
  text: string
  fg?: unknown
  bg?: unknown
  attributes?: number
  link?: unknown
  [key: string]: unknown
}

const TAB_WIDTH = 4

export function charWidth(cp: number): number {
  if (cp === 0) return 0
  if (cp < 32 || (cp >= 0x7f && cp < 0xa0)) return 0
  if (
    (cp >= 0x0300 && cp <= 0x036f) ||
    (cp >= 0x0483 && cp <= 0x0489) ||
    (cp >= 0x0591 && cp <= 0x05bd) ||
    (cp >= 0x0610 && cp <= 0x061a) ||
    (cp >= 0x064b && cp <= 0x065f) ||
    (cp >= 0x0e31 && cp <= 0x0e3a) ||
    (cp >= 0x1ab0 && cp <= 0x1aff) ||
    (cp >= 0x1dc0 && cp <= 0x1dff) ||
    (cp >= 0x20d0 && cp <= 0x20ff) ||
    (cp >= 0xfe00 && cp <= 0xfe0f) ||
    (cp >= 0xfe20 && cp <= 0xfe2f) ||
    cp === 0x200b ||
    cp === 0x200c ||
    cp === 0x200d ||
    cp === 0x2060 ||
    cp === 0xfeff ||
    (cp >= 0xe0100 && cp <= 0xe01ef)
  ) {
    return 0
  }
  if (
    (cp >= 0x1100 && cp <= 0x115f) ||
    cp === 0x2329 ||
    cp === 0x232a ||
    (cp >= 0x2e80 && cp <= 0x303e) ||
    (cp >= 0x3041 && cp <= 0x33ff) ||
    (cp >= 0x3400 && cp <= 0x4dbf) ||
    (cp >= 0x4e00 && cp <= 0x9fff) ||
    (cp >= 0xa000 && cp <= 0xa4cf) ||
    (cp >= 0xa960 && cp <= 0xa97f) ||
    (cp >= 0xac00 && cp <= 0xd7a3) ||
    (cp >= 0xf900 && cp <= 0xfaff) ||
    (cp >= 0xfe10 && cp <= 0xfe19) ||
    (cp >= 0xfe30 && cp <= 0xfe6f) ||
    (cp >= 0xff00 && cp <= 0xff60) ||
    (cp >= 0xffe0 && cp <= 0xffe6) ||
    (cp >= 0x1f000 && cp <= 0x1f1ff) ||
    (cp >= 0x1f200 && cp <= 0x1f2ff) ||
    (cp >= 0x1f300 && cp <= 0x1f64f) ||
    (cp >= 0x1f680 && cp <= 0x1f6ff) ||
    (cp >= 0x1f900 && cp <= 0x1f9ff) ||
    (cp >= 0x1fa70 && cp <= 0x1faff) ||
    (cp >= 0x20000 && cp <= 0x3fffd)
  ) {
    return 2
  }
  return 1
}

export function displayWidth(text: string): number {
  let width = 0
  for (const ch of text) {
    if (ch === "\t") width += TAB_WIDTH
    else width += charWidth(ch.codePointAt(0) ?? 0)
  }
  return width
}

/**
 * Draw terminal controls as text instead of letting them act on the terminal.
 * A carriage return would overwrite the line from column 0 and an ESC would
 * start an escape sequence, both of which visibly tear the screen apart.
 * `\n` and `\t` are layout, not control, and are kept.
 */
export function sanitizeControl(text: string): string {
  if (!/[\u0000-\u0008\u000b-\u001f\u007f-\u009f]/.test(text)) return text
  let out = ""
  for (let index = 0; index < text.length; index++) {
    const char = text[index]
    if (char === "\n" || char === "\t") {
      out += char
      continue
    }
    if (char === "\r") {
      // CRLF is just a Windows line ending; a lone CR is an overwrite.
      if (text[index + 1] !== "\n") out += "�"
      continue
    }
    const code = text.charCodeAt(index)
    if (code < 0x20 || (code >= 0x7f && code <= 0x9f)) {
      out += "�"
      continue
    }
    out += char
  }
  return out
}

/** Pad text to a display-cell width (wide chars count 2, not 1). */
export function padDisplay(text: string, width: number): string {
  const target = Math.max(0, Math.floor(width))
  const current = displayWidth(text)
  return current >= target ? text : text + " ".repeat(target - current)
}

interface Cell {
  ch: string
  w: number
  space: boolean
  style: WrapChunk
}

const isSpace = (ch: string): boolean => ch === " " || ch === "\u00a0"

function toLogicalLines(chunks: readonly WrapChunk[]): Cell[][] {
  const out: Cell[][] = []
  let row: Cell[] = []
  const push = (ch: string, w: number, space: boolean, style: WrapChunk): void => {
    row.push({ ch, w, space, style })
  }
  for (const chunk of chunks) {
    if (!chunk || typeof chunk.text !== "string") continue
    for (const ch of Array.from(sanitizeControl(chunk.text))) {
      if (ch === "\n") {
        out.push(row)
        row = []
        continue
      }
      if (ch === "\t") {
        for (let i = 0; i < TAB_WIDTH; i++) push(" ", 1, true, chunk)
        continue
      }
      const w = charWidth(ch.codePointAt(0) ?? 0)
      if (w === 0) {
        const prev = row[row.length - 1]
        if (prev) prev.ch += ch
        else push(ch, 0, false, chunk)
        continue
      }
      push(ch, w, isSpace(ch), chunk)
    }
  }
  out.push(row)
  return out
}

function cellsToChunks(cells: readonly Cell[]): WrapChunk[] {
  const out: WrapChunk[] = []
  let last: WrapChunk | null = null
  for (const cell of cells) {
    if (last && last.__style === cell.style) {
      last.text += cell.ch
      continue
    }
    const chunk: WrapChunk = { ...cell.style, text: cell.ch }
    Object.defineProperty(chunk, "__style", { value: cell.style, enumerable: false })
    out.push(chunk)
    last = chunk
  }
  return out
}

function wrapLine(cells: readonly Cell[], limit: number): WrapChunk[][] {
  const rows: WrapChunk[][] = []
  let row: Cell[] = []
  let rowWidth = 0
  const flush = (): void => {
    while (row.length && row[row.length - 1].space) row.pop()
    rows.push(cellsToChunks(row))
    row = []
    rowWidth = 0
  }
  let i = 0
  while (i < cells.length) {
    const space = cells[i].space
    let j = i
    let runWidth = 0
    while (j < cells.length && cells[j].space === space) {
      runWidth += cells[j].w
      j++
    }
    if (space) {
      if (rowWidth + runWidth <= limit) {
        for (let k = i; k < j; k++) row.push(cells[k])
        rowWidth += runWidth
      }
    } else if (rowWidth + runWidth <= limit) {
      for (let k = i; k < j; k++) row.push(cells[k])
      rowWidth += runWidth
    } else {
      if (rowWidth > 0) flush()
      if (runWidth <= limit) {
        for (let k = i; k < j; k++) row.push(cells[k])
        rowWidth += runWidth
      } else {
        for (let k = i; k < j; k++) {
          const cell = cells[k]
          if (rowWidth > 0 && rowWidth + cell.w > limit) flush()
          row.push(cell)
          rowWidth += cell.w
        }
      }
    }
    i = j
  }
  flush()
  return rows
}

export function wrapChunks(chunks: readonly WrapChunk[], width: number): WrapChunk[][] {
  const limit = Math.max(1, Math.floor(width) || 1)
  const out: WrapChunk[][] = []
  for (const line of toLogicalLines(chunks)) out.push(...wrapLine(line, limit))
  return out
}

export function chunksText(chunks: readonly WrapChunk[]): string {
  return chunks.map((c) => c.text).join("")
}
