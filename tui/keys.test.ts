import { describe, expect, test } from "bun:test"
import { keyCharToLatin, normalizeKey } from "./keys.ts"

const ctrl = (name: string, extra: Record<string, unknown> = {}) =>
  normalizeKey({ name, ctrl: true, ...extra })

describe("normalizeKey: русская раскладка + ctrl", () => {
  test("ctrl+з -> ctrl+p (палитра)", () => {
    expect(ctrl("з").name).toBe("p")
  })
  test("ctrl+и -> ctrl+b (панель)", () => {
    expect(ctrl("и").name).toBe("b")
  })
  test("ctrl+а -> ctrl+f (поиск)", () => {
    expect(ctrl("а").name).toBe("f")
  })
  test("ctrl+п -> ctrl+g (редактор)", () => {
    expect(ctrl("п").name).toBe("g")
  })
  test("ctrl+с -> ctrl+c (отмена)", () => {
    expect(ctrl("с").name).toBe("c")
  })
  test("верхний регистр: ctrl+З -> ctrl+p", () => {
    expect(ctrl("З").name).toBe("p")
  })
  test("украинские клавиши: ctrl+і -> s, ctrl+ї -> ]", () => {
    expect(ctrl("і").name).toBe("s")
    expect(ctrl("ї").name).toBe("]")
  })
  test("ctrl+ж -> ';' и ctrl+ю -> '.'", () => {
    expect(ctrl("ж").name).toBe(";")
    expect(ctrl("ю").name).toBe(".")
  })
})

describe("normalizeKey: Kitty protocol", () => {
  test("baseCode важнее кириллического name", () => {
    expect(ctrl("з", { baseCode: 112 }).name).toBe("p")
  })
  test("code=KeyP -> p", () => {
    expect(ctrl("з", { code: "KeyP" }).name).toBe("p")
  })
  test("code=BracketLeft -> [", () => {
    expect(ctrl("х", { code: "BracketLeft" }).name).toBe("[")
  })
})

describe("normalizeKey: не ломает остальное", () => {
  test("без модификаторов кириллица не переписывается", () => {
    expect(normalizeKey({ name: "з" }).name).toBe("з")
  })
  test("обычный ctrl+c остаётся ctrl+c", () => {
    expect(ctrl("c").name).toBe("c")
  })
  test("навигационные клавиши не трогаются", () => {
    expect(normalizeKey({ name: "escape", ctrl: true }).name).toBe("escape")
    expect(normalizeKey({ name: "tab", shift: true }).name).toBe("tab")
    expect(normalizeKey({ name: "pageup" }).name).toBe("pageup")
  })
  test("alt+up не трогается", () => {
    expect(normalizeKey({ name: "up", alt: true }).name).toBe("up")
  })
  test("keyCharToLatin не мапит служебные имена", () => {
    expect(keyCharToLatin("enter")).toBeNull()
    expect(keyCharToLatin("p")).toBe("p")
  })
})
