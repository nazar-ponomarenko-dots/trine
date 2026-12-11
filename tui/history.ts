// Prompt history is a small append-only JSONL file in the workspace, so the
// up/ctrl+r history survives restarts instead of living only in memory.

export const PROMPT_HISTORY_LIMIT = 200

export interface PromptHistoryEntry {
  ts: number
  text: string
}

export function parsePromptHistory(text: string): string[] {
  const out: string[] = []
  for (const line of text.split("\n")) {
    if (!line.trim()) continue
    try {
      const entry = JSON.parse(line) as Partial<PromptHistoryEntry>
      if (typeof entry.text === "string" && entry.text.trim()) out.push(entry.text)
    } catch {
      // A half-written line from a crash is skipped, not fatal.
    }
  }
  return out.length > PROMPT_HISTORY_LIMIT ? out.slice(-PROMPT_HISTORY_LIMIT) : out
}

/** Avoid writing the same prompt twice in a row (retry/edit re-renders it). */
export function shouldPersistPrompt(history: string[], text: string): boolean {
  if (!text.trim()) return false
  return history.length === 0 || history[history.length - 1] !== text
}

export function formatPromptHistoryEntry(text: string, now = Date.now()): string {
  return JSON.stringify({ ts: now, text } satisfies PromptHistoryEntry) + "\n"
}
