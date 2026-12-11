// Pure helpers for terminal-style multi-click selection and word picking.

export interface ClickStreak {
  count: number
  at: number
  x: number
  y: number
}

export const EMPTY_STREAK: ClickStreak = { count: 0, at: 0, x: -1, y: -1 }

export const CLICK_WINDOW_MS = 400

/**
 * Advance the click count: 1 → 2 → 3 → 1. A press only continues the streak
 * when it lands on (almost) the same cell within the double-click window.
 */
export function nextClickStreak(
  previous: ClickStreak,
  x: number,
  y: number,
  now: number,
  windowMs = CLICK_WINDOW_MS,
): ClickStreak {
  const repeated = now - previous.at < windowMs && y === previous.y && Math.abs(x - previous.x) <= 1
  return { count: repeated ? (previous.count % 3) + 1 : 1, at: now, x, y }
}

const isWordChar = (char: string): boolean => /[\p{L}\p{N}_-]/u.test(char)

/**
 * The word under a text column. On punctuation or padding it prefers the next
 * word, then the previous one, so a click always yields something useful.
 */
export function wordAt(text: string, column: number): string {
  if (!text) return ""
  let at = Math.min(column, text.length - 1)
  if (!isWordChar(text[at])) {
    let right = at
    while (right < text.length && !isWordChar(text[right])) right++
    if (right < text.length) {
      at = right
    } else {
      let left = at
      while (left >= 0 && !isWordChar(text[left])) left--
      if (left < 0) return ""
      at = left
    }
  }
  let start = at
  let end = at + 1
  while (start > 0 && isWordChar(text[start - 1])) start--
  while (end < text.length && isWordChar(text[end])) end++
  return text.slice(start, end)
}
