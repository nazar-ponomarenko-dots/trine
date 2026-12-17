import { describe, expect, test } from "bun:test"
import { chunksText, displayWidth, padDisplay, sanitizeControl, wrapChunks, type WrapChunk } from "./wrap.ts"

const rowsText = (chunks: readonly WrapChunk[], width: number): string[] =>
  wrapChunks(chunks, width).map(chunksText)

const plain = (text: string): WrapChunk[] => [{ text }]

describe("wrapChunks: перенос по словам", () => {
  test("перенос по границе слова", () => {
    expect(rowsText(plain("aaaaaaaaaa bb"), 10)).toEqual(["aaaaaaaaaa", "bb"])
  })

  test("невыгодные слова: счётчик строк не занижается (баг старого окна)", () => {
    expect(rowsText(plain("aaaaaaa aaaaaaa aaaaaaa aaaaaaa aaaaaaa"), 10)).toHaveLength(5)
  })

  test("длинное слово режется по ширине", () => {
    expect(rowsText(plain("abcdefghijklm"), 10)).toEqual(["abcdefghij", "klm"])
  })

  test("хвостовые пробелы срезаются, ведущие — нет", () => {
    expect(rowsText(plain("ab   "), 10)).toEqual(["ab"])
    expect(rowsText(plain("   ab"), 10)).toEqual(["   ab"])
  })

  test("пустая строка — одна пустая визуальная строка", () => {
    expect(rowsText(plain(""), 10)).toEqual([""])
    expect(wrapChunks([], 10)).toEqual([[]])
  })

  test("переводы строк добавляют визуальные строки", () => {
    expect(rowsText(plain("a\nb\n"), 10)).toEqual(["a", "b", ""])
  })

  test("таб раскрывается в 4 пробела", () => {
    expect(rowsText(plain("\tab"), 10)).toEqual(["    ab"])
    expect(displayWidth("\tab")).toBe(6)
  })

  test("широкие CJK-символы занимают 2 ячейки", () => {
    expect(displayWidth("日本語")).toBe(6)
    expect(rowsText(plain("日本語"), 4)).toEqual(["日本", "語"])
  })

  test("комбинирующий знак не занимает ячейку", () => {
    expect(rowsText(plain("e\u0301x"), 10)).toEqual(["e\u0301x"])
  })

  test("ни одна строка не шире лимита", () => {
    const text = "word ".repeat(50) + "https://example.com/" + "x".repeat(120)
    for (const line of rowsText(plain(text), 37)) {
      expect(displayWidth(line)).toBeLessThanOrEqual(37)
    }
  })

  test("стили сохраняются после переноса", () => {
    const chunks: WrapChunk[] = [
      { text: "you ▸ ", fg: "#00f" },
      { text: "long message here", fg: "#fff" },
    ]
    const rows = wrapChunks(chunks, 10)
    const flat = rows.flat()
    expect(flat.some((c) => c.fg === "#00f")).toBe(true)
    expect(flat.some((c) => c.fg === "#fff")).toBe(true)
    expect(rows.map(chunksText).join(" ").replace(/\s+/g, " ")).toBe("you ▸ long message here")
  })

  test("соседние куски одного стиля склеиваются в один чанк", () => {
    const rows = wrapChunks([{ text: "abc", fg: "#fff" }, { text: "def", fg: "#fff" }], 100)
    expect(chunksText(rows[0])).toBe("abcdef")
    expect(rows[0].every((c) => c.fg === "#fff")).toBe(true)
  })

  test("padDisplay выравнивает по ячейкам, а не по код-юнитам", () => {
    expect(padDisplay("ab", 5)).toBe("ab   ")
    expect(padDisplay("日本", 6)).toBe("日本  ")
    expect(padDisplay("abcdef", 3)).toBe("abcdef")
    expect(padDisplay("", 0)).toBe("")
  })

  test("ширина < 1 трактуется как 1", () => {
    const rows = rowsText(plain("ab"), 0)
    expect(rows).toEqual(["a", "b"])
  })
})

describe("sanitizeControl: терминальные управляющие символы", () => {
  test("CRLF остаётся переводом строки, одиночный CR рисуется как �", () => {
    expect(sanitizeControl("a\r\nb")).toBe("a\nb")
    expect(sanitizeControl("progress 10%\rprogress 20%")).toBe("progress 10%�progress 20%")
  })

  test("ESC и прочие C0/C1 не доходят до терминала", () => {
    expect(sanitizeControl("x\u001b[31mred")).toBe("x�[31mred")
    expect(sanitizeControl("bell\u0007")).toBe("bell�")
    expect(sanitizeControl("c1\u009b")).toBe("c1�")
  })

  test("табуляция и перевод строки сохраняются", () => {
    expect(sanitizeControl("a\tb\nc")).toBe("a\tb\nc")
  })

  test("обычный текст и юникод не меняются", () => {
    expect(sanitizeControl("Привет 🚀 日本語")).toBe("Привет 🚀 日本語")
  })

  test("строки чата очищаются при переносе", () => {
    expect(rowsText(plain("bad\rline"), 40)).toEqual(["bad�line"])
  })
})
