import { expect, test } from "bun:test"
import { C, GAP, GUTTER, READING_MEASURE, measureFor } from "./theme.ts"

function luminance(hex: string): number {
  const value = hex.replace("#", "")
  const channels = [0, 2, 4].map((at) => parseInt(value.slice(at, at + 2), 16) / 255)
  const [r, g, b] = channels.map((c) => (c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4))
  return 0.2126 * r + 0.7152 * g + 0.0722 * b
}

function contrast(a: string, b: string): number {
  const [hi, lo] = [luminance(a), luminance(b)].sort((x, y) => y - x)
  return (hi + 0.05) / (lo + 0.05)
}

test("every colour is a full hex value", () => {
  for (const [name, value] of Object.entries(C)) {
    expect(value, name).toMatch(/^#[0-9a-f]{6}$/)
  }
})

test("text colours clear WCAG AA on both surfaces", () => {
  for (const surface of [C.bg, C.view]) {
    for (const name of ["text", "muted", "dim", "violet", "violetSoft", "green", "red", "yellow"] as const) {
      expect(contrast(C[name], surface), `${name} on ${surface}`).toBeGreaterThanOrEqual(4.5)
    }
  }
})

test("the palette has no duplicated roles", () => {
  const values = Object.values(C)
  expect(new Set(values).size).toBe(values.length)
})

test("spacing and measure stay in a sane range", () => {
  expect(GUTTER).toBe(2)
  expect(GAP).toBe(1)
  expect(READING_MEASURE).toBeGreaterThanOrEqual(60)
  expect(READING_MEASURE).toBeLessThanOrEqual(120)
})

test("measureFor caps wide terminals and floors tiny ones", () => {
  expect(measureFor(200)).toBe(READING_MEASURE)
  expect(measureFor(READING_MEASURE)).toBe(READING_MEASURE)
  expect(measureFor(80)).toBe(80)
  expect(measureFor(3)).toBe(8)
  expect(measureFor(Number.NaN)).toBe(8)
})
