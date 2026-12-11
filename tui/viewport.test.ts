import { describe, expect, test } from "bun:test"
import {
  HINT,
  clampOverlaySize,
  clampSelection,
  commandPreview,
  computeViewport,
  endSelection,
  hintText,
  homeSelection,
  moveSelection,
  pageSelection,
  scrollIndicator,
  truncateEnd,
  truncateLine,
  truncateMiddle,
  wrapPreview,
} from "./viewport.ts"

describe("computeViewport: скользящее окно", () => {
  test("курсор выходит вниз за окно → offset ровно на 1 шаг, курсор на последней строке", () => {
    expect(computeViewport(100, 10, 10, 0)).toEqual({
      selected: 10,
      offset: 1,
      total: 100,
      visibleRows: 10,
    })
    expect(computeViewport(100, 5, 10, 1).offset).toBe(1)
  })

  test("курсор двигается внутри окна → offset не меняется", () => {
    for (let selected = 3; selected < 13; selected++) {
      expect(computeViewport(100, selected, 10, 3).offset).toBe(3)
    }
  })

  test("курсор уходит вверх за окно → offset = selected", () => {
    expect(computeViewport(100, 2, 10, 7).offset).toBe(2)
  })

  test("прыжок в конец (End) → offset уходит к последним visibleRows", () => {
    const total = 693
    const rows = 10
    const end = endSelection(total)
    const view = computeViewport(total, end, rows, 0)
    expect(view.selected).toBe(total - 1)
    expect(view.offset).toBe(total - rows)
  })

  test("Home возвращает в начало и offset обнуляется", () => {
    const view = computeViewport(693, homeSelection(693), 10, 600)
    expect(view.selected).toBe(0)
    expect(view.offset).toBe(0)
  })

  test("offset зажат в [0, total - rows] даже при мусорном prevOffset", () => {
    expect(computeViewport(20, 19, 5, 999).offset).toBe(15)
    expect(computeViewport(20, 0, 5, -7).offset).toBe(0)
    expect(computeViewport(3, 2, 10, 0).offset).toBe(0)
  })

  test("курсор зажат в [0, total-1] и при пустом списке", () => {
    expect(computeViewport(5, 42, 3, 0).selected).toBe(4)
    expect(computeViewport(5, -9, 3, 0).selected).toBe(0)
    expect(computeViewport(0, 3, 3, 4).selected).toBe(0)
    expect(computeViewport(0, 3, 3, 4).offset).toBe(0)
  })

  test("visibleRows < 1 трактуется как 1", () => {
    expect(computeViewport(10, 4, 0, 0).visibleRows).toBe(1)
    expect(computeViewport(10, 4, -3, 0).offset).toBe(4)
  })

  test("pageSelection двигает ровно на высоту окна с зажимом", () => {
    expect(pageSelection(0, 693, 10, 1)).toBe(10)
    expect(pageSelection(10, 693, 10, -1)).toBe(0)
    expect(pageSelection(690, 693, 10, 1)).toBe(692)
    expect(moveSelection(692, 693, 1)).toBe(692)
    expect(clampSelection(9999, 4)).toBe(3)
  })

  test("фильтрация до меньшего числа строк зажимает курсор и окно", () => {
    const view = computeViewport(3, 500, 10, 480)
    expect(view.selected).toBe(2)
    expect(view.offset).toBe(0)
  })
})

describe("clampOverlaySize: габариты под экран", () => {
  test("маленький экран 60x18 → boxWidth <= 56, boxHeight <= 14, visibleRows >= 1", () => {
    const size = clampOverlaySize({
      termWidth: 60,
      termHeight: 18,
      desiredWidth: 76,
      desiredHeight: 24,
      chromeRows: 3,
    })
    expect(size.boxWidth).toBeLessThanOrEqual(56)
    expect(size.boxHeight).toBeLessThanOrEqual(14)
    expect(size.visibleRows).toBeGreaterThanOrEqual(1)
    expect(size.visibleRows).toBe(size.boxHeight - 3)
  })

  test("большой экран: желаемые габариты сохраняются", () => {
    const size = clampOverlaySize({
      termWidth: 200,
      termHeight: 50,
      desiredWidth: 76,
      desiredHeight: 20,
      chromeRows: 4,
    })
    expect(size.boxWidth).toBe(76)
    expect(size.boxHeight).toBe(20)
    expect(size.visibleRows).toBe(16)
  })

  test("крошечный экран не даёт visibleRows < 1 и не выходит за пределы", () => {
    const size = clampOverlaySize({
      termWidth: 20,
      termHeight: 8,
      desiredWidth: 76,
      desiredHeight: 24,
      chromeRows: 6,
    })
    expect(size.visibleRows).toBeGreaterThanOrEqual(1)
    expect(size.boxWidth).toBeLessThanOrEqual(20)
    expect(size.boxHeight).toBeLessThanOrEqual(8)
  })
})

describe("truncate: жёсткий клипинг", () => {
  test("truncateEnd не превышает лимит и ставит многоточие", () => {
    expect(truncateEnd("abcdef", 4)).toBe("abc…")
    expect(truncateEnd("abc", 4)).toBe("abc")
    expect(truncateEnd("abcdef", 0)).toBe("")
  })

  test("truncateMiddle сохраняет корень и хвост", () => {
    const out = truncateMiddle("src/very/deep/path/to/module/file_name.rs", 20)
    expect(Array.from(out).length).toBeLessThanOrEqual(20)
    expect(out.startsWith("src/")).toBe(true)
    expect(out.endsWith(".rs")).toBe(true)
  })

  test("truncateLine: команды с конца, пути по середине", () => {
    expect(truncateLine("/mode hybrid and something else long", 10)).toBe("/mode hyb…")
    const path = truncateLine("@src/components/Deep/Nested/Component.tsx", 18)
    expect(Array.from(path).length).toBeLessThanOrEqual(18)
    expect(path).toContain("…")
  })

  test("truncateLine: управляющие символы не проходят в однострочные виджеты", () => {
    expect(truncateLine("title\rwith\rcr", 40)).toBe("title�with�cr")
    expect(truncateLine("x\u001b[31mred", 40)).toBe("x�[31mred")
    expect(truncateLine("line\r\nbreak", 40)).toBe("line break")
  })

  test("кириллица и UTF-8: лимит по код-поинтам без порезки суррогатов", () => {
    const cyr = "привет-мир-как-дела-хорошо"
    for (const max of [1, 5, 9, 12]) {
      const out = truncateLine(cyr, max)
      expect(Array.from(out).length).toBeLessThanOrEqual(max)
      for (const ch of out) expect(ch.codePointAt(0)! <= 0x10ffff).toBe(true)
      expect(/[\uD800-\uDFFF]/.test(out.replace(/[\uD800-\uDBFF][\uDC00-\uDFFF]/g, ""))).toBe(false)
    }
    const emoji = "🙂🙂🙂🙂🙂🙂"
    const cut = truncateLine(emoji, 4)
    expect(Array.from(cut).length).toBeLessThanOrEqual(4)
    const lone = cut.replace(/[\uD800-\uDBFF][\uDC00-\uDFFF]/g, "")
    expect(/[\uD800-\uDFFF]/.test(lone)).toBe(false)
  })
})

describe("hintText: подсказка влезает и хвост виден всегда", () => {
  test("на широком экране — полная подсказка", () => {
    expect(hintText(200)).toBe(HINT)
  })

  test("на узком экране хвост esc cancel · /help сохраняется", () => {
    for (const width of [140, 100, 80, 60, 40]) {
      const out = hintText(width)
      expect(out.length).toBeLessThanOrEqual(width)
      expect(out).toContain("cancel")
      expect(out).toContain("/help")
    }
  })

  test("совсем узко — только хвост, не длиннее ширины", () => {
    const out = hintText(18)
    expect(out.length).toBeLessThanOrEqual(18)
    expect(out).toContain("/help")
  })
})

describe("scrollIndicator / wrapPreview", () => {
  test("счётчик показывает позицию и остатки в обе стороны", () => {
    expect(scrollIndicator(13, 693, 9, 10)).toBe("[14/693] · ↑ 9 · ↓ 674")
    expect(scrollIndicator(0, 693, 0, 10)).toBe("[1/693] · ↓ 683")
    expect(scrollIndicator(692, 693, 683, 10)).toBe("[693/693] · ↑ 683")
    expect(scrollIndicator(0, 0, 0, 10)).toBe("[0/0]")
  })

  test("commandPreview: короткая команда — без пометки", () => {
    expect(commandPreview("bash echo hi", 40, 2)).toEqual(["bash echo hi"])
  })

  test("commandPreview: пометка (+N chars) влезает в ширину модалки", () => {
    const long = `bash ${"echo really-long-argument ".repeat(30)}`
    const lines = commandPreview(long, 40, 2)
    expect(lines.length).toBe(2)
    expect(lines.join("\n")).toContain("(+")
    expect(lines.join("\n")).toContain("chars)")
    for (const line of lines) expect(line.length).toBeLessThanOrEqual(40)
  })

  test("wrapPreview режет на строки по ширине и считает скрытое", () => {
    const { lines, hidden } = wrapPreview("a".repeat(50), 20, 2)
    expect(lines.length).toBe(2)
    expect(lines.every((line) => line.length <= 20)).toBe(true)
    expect(hidden).toBe(10)
    const short = wrapPreview("echo hi", 40, 2)
    expect(short).toEqual({ lines: ["echo hi"], hidden: 0 })
  })
})
