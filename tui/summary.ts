// Streaming filter for the model's <summary>…</summary> tags: the tags are
// removed from the visible answer and their content titles the process block.

const OPEN_TAGS = ["<summary>", "<trine_summary>"]
const CLOSE_TAGS: Record<string, string> = {
  "<summary>": "</summary>",
  "<trine_summary>": "</trine_summary>",
}

export interface SummaryFilter {
  /** Feed a text delta; returns the text that should be shown in the chat. */
  feed(input: string): string
  /** True while a summary is being collected across deltas. */
  readonly collecting: boolean
  reset(): void
}

/** Remove every `<summary>` block and any stray tag from static text. */
export function stripSummaryTags(text: string): string {
  return text
    .replace(/<summary>[\s\S]*?<\/summary>/gi, "")
    .replace(/<trine_summary>[\s\S]*?<\/trine_summary>/gi, "")
    .replace(/<\/?(?:summary|trine_summary)>/gi, "")
}

/** The last tagged summary in a finished reply, if any. */
export function extractSummary(text: string): string {
  const pattern = /<(summary|trine_summary)>([\s\S]*?)<\/\1>/gi
  let last = ""
  for (const match of text.matchAll(pattern)) {
    const value = (match[2] ?? "").replace(/\s+/g, " ").trim()
    if (value) last = value
  }
  return last
}

export function createSummaryFilter(onSummary: (text: string) => void): SummaryFilter {
  let buffer = ""
  let content = ""
  let inSummary = false
  let closeTag = "</summary>"

  const findOpen = (value: string): { index: number; tag: string } | null => {
    let best: { index: number; tag: string } | null = null
    for (const tag of OPEN_TAGS) {
      const index = value.indexOf(tag)
      if (index >= 0 && (!best || index < best.index)) best = { index, tag }
    }
    return best
  }

  const partialOpenSuffix = (value: string): string => {
    let longest = 0
    for (const tag of OPEN_TAGS) {
      for (let len = Math.min(tag.length - 1, value.length); len > 0; len--) {
        if (value.endsWith(tag.slice(0, len))) {
          longest = Math.max(longest, len)
          break
        }
      }
    }
    return value.slice(value.length - longest)
  }

  const partialCloseSuffix = (value: string): string => {
    for (let len = Math.min(closeTag.length - 1, value.length); len > 0; len--) {
      if (value.endsWith(closeTag.slice(0, len))) return value.slice(value.length - len)
    }
    return ""
  }

  const feed = (input: string): string => {
    buffer += input
    let out = ""
    while (buffer.length > 0) {
      if (!inSummary) {
        const found = findOpen(buffer)
        if (!found) {
          const keep = partialOpenSuffix(buffer)
          out += buffer.slice(0, buffer.length - keep.length)
          buffer = keep
          break
        }
        out += buffer.slice(0, found.index)
        // Drop the opening tag itself: only its content becomes the title.
        buffer = buffer.slice(found.index + found.tag.length)
        inSummary = true
        closeTag = CLOSE_TAGS[found.tag]
      } else {
        const closeIdx = buffer.indexOf(closeTag)
        if (closeIdx < 0) {
          const keep = partialCloseSuffix(buffer)
          content += buffer.slice(0, buffer.length - keep.length)
          buffer = keep
          break
        }
        content += buffer.slice(0, closeIdx)
        buffer = buffer.slice(closeIdx + closeTag.length)
        inSummary = false
        const finished = content
        content = ""
        onSummary(finished)
      }
    }
    return out
  }

  return {
    feed,
    get collecting() {
      return inSummary
    },
    reset() {
      buffer = ""
      content = ""
      inSummary = false
      closeTag = "</summary>"
    },
  }
}
