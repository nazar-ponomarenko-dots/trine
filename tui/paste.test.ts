import { expect, test } from "bun:test"
import {
  PASTE_CHIP_MIN_CHARS,
  expandPasteChips,
  makePasteChip,
  pasteLineCount,
  prunePasteChips,
} from "./paste.ts"

test("small pastes stay inline", () => {
  expect(makePasteChip("hello", 1)).toBeNull()
  expect(makePasteChip("a\nb\nc", 1)).toBeNull()
})

test("large pastes become a token carrying the full body", () => {
  const body = "x".repeat(PASTE_CHIP_MIN_CHARS + 10)
  const chip = makePasteChip(body, 7)
  expect(chip).not.toBeNull()
  expect(chip!.token).toBe("[Pasted ~1 lines #7]")
  expect(chip!.body).toBe(body)

  const manyLines = makePasteChip("a\nb\nc\nd", 2)
  expect(manyLines?.token).toBe("[Pasted ~4 lines #2]")
})

test("expansion replaces live tokens only", () => {
  const chips = new Map([
    ["[Pasted ~2 lines #1]", "one\ntwo"],
    ["[Pasted ~1 lines #2]", "gone"],
  ])
  const text = "before [Pasted ~2 lines #1] after"
  expect(expandPasteChips(text, chips)).toBe("before one\ntwo after")
})

test("pruning drops tokens edited out of the composer", () => {
  const chips = new Map([
    ["[Pasted ~2 lines #1]", "one\ntwo"],
    ["[Pasted ~1 lines #2]", "two"],
  ])
  prunePasteChips("keep [Pasted ~2 lines #1]", chips)
  expect([...chips.keys()]).toEqual(["[Pasted ~2 lines #1]"])
})

test("line count is the number of LF-separated lines", () => {
  expect(pasteLineCount("a")).toBe(1)
  expect(pasteLineCount("a\nb\n")).toBe(3)
})
