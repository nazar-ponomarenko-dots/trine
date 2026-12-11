// Large bracketed pastes collapse into a short token in the composer and are
// expanded again on submit, so one dump of a log cannot flood the input.

export const PASTE_CHIP_MIN_CHARS = 1200
export const PASTE_CHIP_MIN_LINES = 4

export interface PasteChip {
  token: string
  body: string
}

export function pasteLineCount(text: string): number {
  return text.split("\n").length
}

/** A chip for a large paste, or null when the paste is small enough to inline. */
export function makePasteChip(text: string, id: number): PasteChip | null {
  const lines = pasteLineCount(text)
  if (text.length < PASTE_CHIP_MIN_CHARS && lines < PASTE_CHIP_MIN_LINES) return null
  return { token: `[Pasted ~${lines} lines #${id}]`, body: text }
}

/** Replace every chip token still present in the text with its full body. */
export function expandPasteChips(text: string, chips: ReadonlyMap<string, string>): string {
  let out = text
  for (const [token, body] of chips) out = out.split(token).join(body)
  return out
}

/** Drop chips whose token was edited away, so they cannot expand later. */
export function prunePasteChips(text: string, chips: Map<string, string>): void {
  for (const token of [...chips.keys()]) {
    if (!text.includes(token)) chips.delete(token)
  }
}
