import { expect, test, describe } from "bun:test"
import { charWidth, chunksText, displayWidth, sanitizeControl, wrapChunks } from "./wrap.ts"

const rows = (text: string, width: number): string[] =>
  wrapChunks([{ text }], width).map(chunksText)

describe("charWidth", () => {
  const cases: [string, number, number][] = [
    ["nul", 0x00, 0],
    ["bell", 0x07, 0],
    ["esc", 0x1b, 0],
    ["del", 0x7f, 0],
    ["c1", 0x9f, 0],
    ["combining", 0x0301, 0],
    ["hebrew mark", 0x05b0, 0],
    ["zwj", 0x200d, 0],
    ["vs16", 0xfe0f, 0],
    ["ascii", 0x61, 1],
    ["cyrillic", 0x44f, 1],
    ["latin-1", 0xe9, 1],
    ["cjk", 0x65e5, 2],
    ["hangul", 0xd55c, 2],
    ["emoji", 0x1f642, 2],
    ["fullwidth", 0xff21, 2],
    ["jamo", 0x1100, 2],
  ]
  for (const [name, cp, width] of cases) {
    test(`${name} has width ${width}`, () => {
      expect(charWidth(cp)).toBe(width)
    })
  }
})

describe("displayWidth", () => {
  const cases: [string, string, number][] = [
    ["empty", "", 0],
    ["ascii", "abc", 3],
    ["cyrillic", "Привет", 6],
    ["tab", "\tab", 6],
    ["wide", "日本語", 6],
    ["combining", "e\u0301", 1],
    ["emoji", "🙂", 2],
    ["mixed", "a日\t🙂", 1 + 2 + 4 + 2],
  ]
  for (const [name, text, width] of cases) {
    test(`${name} -> ${width}`, () => {
      expect(displayWidth(text)).toBe(width)
    })
  }
})

describe("wrapChunks exact layouts", () => {
  const cases: [string, string, number, string[]][] = [
    ["exact fit", "abcde", 5, ["abcde"]],
    ["word boundary", "abc def", 5, ["abc", "def"]],
    ["inner spaces kept", "a  b", 10, ["a  b"]],
    ["leading spaces kept", "  ab", 10, ["  ab"]],
    ["trailing spaces trimmed", "ab   ", 10, ["ab"]],
    ["newlines", "a\nb\n", 10, ["a", "b", ""]],
    ["long word", "abcdefgh", 3, ["abc", "def", "gh"]],
    ["wide chars", "日本語", 4, ["日本", "語"]],
    ["wide exact", "日本", 4, ["日本"]],
    ["combining at limit", "e\u0301x", 1, ["e\u0301", "x"]],
    ["leading combining", "\u0301a", 10, ["\u0301a"]],
    ["tab expansion", "a\tb", 10, ["a    b"]],
    ["empty", "", 10, [""]],
    ["space run dropped at boundary", "abcd    ef", 6, ["abcdef"]],
    ["word longer than row", "aa bbbbbbbb", 4, ["aa", "bbbb", "bbbb"]],
    ["exact word then space", "aaaa b", 4, ["aaaa", "b"]],
    ["zero width ignored", "a\u200db", 10, ["a\u200db"]],
    ["multiple lines and styles", "one\ntwo", 3, ["one", "two"]],
  ]
  for (const [name, text, width, expected] of cases) {
    test(name, () => {
      expect(rows(text, width)).toEqual(expected)
    })
  }
})

describe("wrapChunks invariants", () => {
  const texts = [
    "the quick brown fox jumps over the lazy dog",
    "слово ".repeat(20),
    "https://example.com/" + "x".repeat(80),
    "日本語".repeat(15),
    "a\tb\tc\td",
    "line one\nline two\n\nline four",
    "e\u0301".repeat(30),
    "🙂🙂🙂🙂🙂🙂🙂🙂",
  ]
  for (const width of [4, 7, 13, 37]) {
    for (const [index, text] of texts.entries()) {
      test(`text ${index} at width ${width}: content preserved and rows fit`, () => {
        const out = rows(text, width)
        const nonSpace = (value: string) => value.replace(/\s/g, "")
        expect(nonSpace(out.join(""))).toBe(nonSpace(text))
        for (const row of out) {
          expect(displayWidth(row)).toBeLessThanOrEqual(width)
        }
      })
    }
  }
})

describe("sanitizeControl covers every control code", () => {
  for (let code = 0; code <= 0x1f; code++) {
    if (code === 9 || code === 10 || code === 13) continue
    test(`C0 0x${code.toString(16).padStart(2, "0")} becomes a visible mark`, () => {
      expect(sanitizeControl(`a${String.fromCharCode(code)}b`)).toBe("a�b")
    })
  }
  for (let code = 0x7f; code <= 0x9f; code++) {
    test(`C1 0x${code.toString(16)} becomes a visible mark`, () => {
      expect(sanitizeControl(`a${String.fromCharCode(code)}b`)).toBe("a�b")
    })
  }
})
