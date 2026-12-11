import { expect, test } from "bun:test"
import { keyCharToLatin, normalizeKey } from "./keys.ts"

// ЙЦУКЕН layout: a ctrl shortcut must mean the same thing in both layouts.
const CYRILLIC: Record<string, string> = {
  й: "q", ц: "w", у: "e", к: "r", е: "t", н: "y", г: "u", ш: "i", щ: "o", з: "p",
  ф: "a", ы: "s", і: "s", в: "d", а: "f", п: "g", р: "h", о: "j", л: "k", д: "l",
  я: "z", ч: "x", с: "c", м: "v", и: "b", т: "n", ь: "m",
  ъ: "]", х: "[", ж: ";", э: "'", б: ",", ю: ".", ї: "]", є: "'", ґ: "u",
}

for (const [cyrillic, latin] of Object.entries(CYRILLIC)) {
  test(`keyCharToLatin maps ${cyrillic} -> ${latin}`, () => {
    expect(keyCharToLatin(cyrillic)).toBe(latin)
  })
}

const PUNCTUATION = ["[", "]", "\\", ";", "'", ",", ".", "/", "`", "=", "-"]

for (const char of PUNCTUATION) {
  test(`keyCharToLatin keeps punctuation ${char}`, () => {
    expect(keyCharToLatin(char)).toBe(char)
  })
}

for (const char of ["a", "z", "0", "9"]) {
  test(`keyCharToLatin keeps ascii ${char}`, () => {
    expect(keyCharToLatin(char)).toBe(char)
  })
}

for (const char of ["", "é", "日", "🙂", "ab"]) {
  test(`keyCharToLatin rejects ${JSON.stringify(char)}`, () => {
    expect(keyCharToLatin(char)).toBeNull()
  })
}

test("uppercase Cyrillic maps through lowercase", () => {
  expect(keyCharToLatin("Ж")).toBe(";")
  expect(keyCharToLatin("Я")).toBe("z")
})

test("no modifier: the key is returned untouched", () => {
  const key = { name: "ж", sequence: "ж" }
  expect(normalizeKey(key)).toBe(key)
})

for (const modifier of ["ctrl", "meta", "alt", "option", "super"] as const) {
  test(`${modifier}+Cyrillic becomes the latin shortcut`, () => {
    expect(normalizeKey({ name: "ж", [modifier]: true }).name).toBe(";")
    expect(normalizeKey({ name: "я", [modifier]: true }).name).toBe("z")
  })
}

test("baseCode wins over code, sequence and name", () => {
  expect(
    normalizeKey({ name: "x", ctrl: true, baseCode: 0x444, code: "KeyZ", sequence: "z" }).name,
  ).toBe("a")
})

test("code fills in a physical key when name is generic", () => {
  expect(normalizeKey({ name: "a", ctrl: true, code: "KeyF" }).name).toBe("f")
  expect(normalizeKey({ name: "a", ctrl: true, code: "Digit7" }).name).toBe("7")
  expect(normalizeKey({ name: "a", ctrl: true, code: "BracketLeft" }).name).toBe("[")
  expect(normalizeKey({ name: "a", ctrl: true, code: "Slash" }).name).toBe("/")
})

test("a single-character sequence is used when no code exists", () => {
  expect(normalizeKey({ name: "a", ctrl: true, sequence: "ж" }).name).toBe(";")
})

test("already-latin shortcuts keep the same object", () => {
  const key = { name: "a", ctrl: true }
  expect(normalizeKey(key)).toBe(key)
})

test("multi-character names are left alone", () => {
  const key = { name: "escape", ctrl: true }
  expect(normalizeKey(key)).toBe(key)
  const arrow = { name: "up", alt: true }
  expect(normalizeKey(arrow)).toBe(arrow)
})

test("invalid baseCode is ignored", () => {
  expect(normalizeKey({ name: "a", ctrl: true, baseCode: 0 }).name).toBe("a")
  expect(normalizeKey({ name: "a", ctrl: true, baseCode: Number.NaN }).name).toBe("a")
})
