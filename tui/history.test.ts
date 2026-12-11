import { expect, test } from "bun:test"
import {
  PROMPT_HISTORY_LIMIT,
  formatPromptHistoryEntry,
  parsePromptHistory,
  shouldPersistPrompt,
} from "./history.ts"

test("parses JSONL, skips broken lines and caps the tail", () => {
  const text = [
    formatPromptHistoryEntry("first", 1),
    "not json\n",
    formatPromptHistoryEntry("second", 2),
    '{"ts":3}',
  ].join("")
  expect(parsePromptHistory(text)).toEqual(["first", "second"])

  const many = Array.from({ length: PROMPT_HISTORY_LIMIT + 5 }, (_, i) =>
    formatPromptHistoryEntry(`p${i}`, i),
  ).join("")
  const parsed = parsePromptHistory(many)
  expect(parsed).toHaveLength(PROMPT_HISTORY_LIMIT)
  expect(parsed[0]).toBe("p5")
  expect(parsed[parsed.length - 1]).toBe(`p${PROMPT_HISTORY_LIMIT + 4}`)
})

test("dedups only the immediately previous prompt", () => {
  expect(shouldPersistPrompt([], "hello")).toBe(true)
  expect(shouldPersistPrompt(["hello"], "hello")).toBe(false)
  expect(shouldPersistPrompt(["hello", "other"], "hello")).toBe(true)
  expect(shouldPersistPrompt([], "   ")).toBe(false)
})
