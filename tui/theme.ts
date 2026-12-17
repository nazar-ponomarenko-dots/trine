// Design tokens for the TUI. One restrained palette, one spacing scale and
// one reading measure keep every surface on the same grid.
//
// Swiss rules applied here:
// - colour carries meaning, not decoration: a single violet accent + semantic
//   green/red/yellow, everything else neutral;
// - every neutral used for body text clears WCAG AA (4.5:1) on the background;
// - content is set to a readable measure instead of the full terminal width.

export const C = {
  bg: "#0d1117",
  view: "#12151c",
  panel: "#161b23",
  border: "#242a35",
  text: "#e6e8ef",
  muted: "#8b949e",
  // 4.12:1 was below AA on both surfaces; this is the darkest neutral that
  // still passes (5.07 on bg, 4.90 on view).
  dim: "#7d8590",
  violet: "#8a7bf0",
  violetSoft: "#a79bf8",
  green: "#3fb950",
  red: "#ff7b72",
  yellow: "#e3b341",
} as const

/** Left gutter shared by header, chat, composer and hints (cells). */
export const GUTTER = 2
/** Vertical rhythm between major bands (rows). */
export const GAP = 1
/** Maximum line length for prose and code in the chat, in cells. */
export const READING_MEASURE = 100

/** Clamp an available cell width to the reading measure, never below 8. */
export function measureFor(available: number): number {
  const cells = Math.floor(Number.isFinite(available) ? available : 8)
  return Math.max(8, Math.min(cells, READING_MEASURE))
}
