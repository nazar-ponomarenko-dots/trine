import type { WrapChunk } from "./wrap.ts"

export interface MdPalette {
  text: string
  dim: string
  muted: string
  violet: string
  violetSoft: string
  green: string
  yellow: string
  red: string
}

const A_BOLD = 1
const A_DIM = 2
const A_ITALIC = 4
const A_UNDERLINE = 8
const A_STRIKE = 128

function push(out: WrapChunk[], text: string, fg: string, attributes = 0): void {
  if (!text) return
  const chunk: WrapChunk = { text, fg }
  if (attributes) chunk.attributes = attributes
  out.push(chunk)
}

interface InlineRule {
  re: RegExp
  render: (match: RegExpExecArray, palette: MdPalette) => WrapChunk[]
}

const INLINE_RULES: InlineRule[] = [
  {
    re: /`([^`]+)`/y,
    render: (m, p) => [{ text: m[1], fg: p.violetSoft, attributes: A_DIM }],
  },
  {
    re: /\*\*([^*]+)\*\*/y,
    render: (m, p) => inline(m[1], p, p.text, A_BOLD),
  },
  {
    re: /~~([^~]+)~~/y,
    render: (m, p) => [{ text: m[1], fg: p.dim, attributes: A_STRIKE }],
  },
  {
    re: /\[([^\]]+)\]\(([^)\s]+)[^)]*\)/y,
    render: (m, p) => [
      { text: m[1], fg: p.violetSoft, attributes: A_UNDERLINE, link: { url: m[2] } },
    ],
  },
  {
    re: /\*([^*\s][^*]*)\*/y,
    render: (m, p) => inline(m[1], p, p.text, A_ITALIC),
  },
]

function inline(
  text: string,
  palette: MdPalette,
  baseColor: string,
  baseAttrs: number,
): WrapChunk[] {
  const out: WrapChunk[] = []
  let plain = ""
  let i = 0
  const flush = (): void => {
    push(out, plain, baseColor, baseAttrs)
    plain = ""
  }
  while (i < text.length) {
    let matched = false
    for (const rule of INLINE_RULES) {
      rule.re.lastIndex = i
      const match = rule.re.exec(text)
      if (!match || match.index !== i) continue
      flush()
      for (const chunk of rule.render(match, palette)) {
        push(
          out,
          chunk.text,
          String(chunk.fg ?? baseColor),
          (Number(chunk.attributes ?? 0) || baseAttrs),
        )
        const last = out[out.length - 1]
        if (last && chunk.link !== undefined) last.link = chunk.link
      }
      i += match[0].length
      matched = true
      break
    }
    if (matched) continue
    plain += text[i]
    i++
  }
  flush()
  return out
}

function tableRow(line: string, palette: MdPalette): WrapChunk[] {
  const out: WrapChunk[] = []
  const separator = /^[\s|:-]+$/.test(line)
  for (const part of line.split(/(\|)/)) {
    if (part === "|") push(out, part, palette.dim)
    else if (separator) push(out, part, palette.dim)
    else out.push(...inline(part, palette, palette.text, 0))
  }
  return out
}

export function markdownChunks(line: string, palette: MdPalette): WrapChunk[] {
  const out: WrapChunk[] = []
  if (/^\s*([-*_])\1{2,}\s*$/.test(line)) {
    push(out, line, palette.dim)
    return out
  }
  const heading = /^(\s*)(#{1,6})\s+(.*)$/.exec(line)
  if (heading) {
    push(out, `${heading[1]}${heading[2]} `, palette.dim)
    push(out, heading[3], palette.violetSoft, A_BOLD)
    return out
  }
  const quote = /^(\s*)>\s?(.*)$/.exec(line)
  if (quote) {
    push(out, `${quote[1]}▎ `, palette.violet)
    out.push(...inline(quote[2], palette, palette.muted, A_ITALIC))
    return out
  }
  const task = /^(\s*)[-*+]\s+\[( |x|X)\]\s+(.*)$/.exec(line)
  if (task) {
    const done = task[2].toLowerCase() === "x"
    push(out, `${task[1]}${done ? "☑ " : "☐ "}`, done ? palette.dim : palette.violet)
    out.push(...inline(task[3], palette, done ? palette.dim : palette.text, 0))
    return out
  }
  const bullet = /^(\s*)[-*+]\s+(.*)$/.exec(line)
  if (bullet) {
    push(out, `${bullet[1]}• `, palette.violet)
    out.push(...inline(bullet[2], palette, palette.text, 0))
    return out
  }
  const numbered = /^(\s*)(\d+[.)])\s+(.*)$/.exec(line)
  if (numbered) {
    push(out, `${numbered[1]}${numbered[2]} `, palette.violet)
    out.push(...inline(numbered[3], palette, palette.text, 0))
    return out
  }
  if (/^\s*\|/.test(line)) return tableRow(line, palette)
  return inline(line, palette, palette.text, 0)
}
