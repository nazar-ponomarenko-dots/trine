import { expect, test } from "bun:test"
import { EMPTY_STREAK, nextClickStreak, wordAt } from "./click.ts"

test("streak advances on nearby presses inside the window and wraps 3 -> 1", () => {
  let streak = nextClickStreak(EMPTY_STREAK, 10, 5, 1000)
  expect(streak.count).toBe(1)
  streak = nextClickStreak(streak, 11, 5, 1200)
  expect(streak.count).toBe(2)
  streak = nextClickStreak(streak, 10, 5, 1400)
  expect(streak.count).toBe(3)
  streak = nextClickStreak(streak, 10, 5, 1600)
  expect(streak.count).toBe(1)
})

test("a slow or distant press starts a new streak", () => {
  const first = nextClickStreak(EMPTY_STREAK, 10, 5, 1000)
  expect(nextClickStreak(first, 10, 5, 2000).count).toBe(1)
  expect(nextClickStreak(first, 40, 5, 1100).count).toBe(1)
  expect(nextClickStreak(first, 10, 9, 1100).count).toBe(1)
})

test("wordAt expands over letters, digits, underscores and dashes", () => {
  const text = "call api_key=sk-123 now, snake_case too"
  expect(wordAt(text, 6)).toBe("api_key")
  expect(wordAt(text, 14)).toBe("sk-123")
  expect(wordAt(text, 22)).toBe("now")
  expect(wordAt(text, 28)).toBe("snake_case")
})

test("wordAt falls back to the nearest word on separators", () => {
  const text = "  hello   world  "
  expect(wordAt(text, 0)).toBe("hello")
  expect(wordAt(text, 7)).toBe("world")
  expect(wordAt(text, 10)).toBe("world")
  expect(wordAt(text, text.length - 1)).toBe("world")
  expect(wordAt("   ", 1)).toBe("")
  expect(wordAt("", 0)).toBe("")
})
