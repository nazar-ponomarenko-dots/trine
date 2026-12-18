import { describe, expect, test } from "bun:test"
import { createSummaryFilter, extractSummary, stripSummaryTags } from "./summary.ts"

describe("summary filter", () => {
  test("strips the tags and keeps surrounding text", () => {
    const titles: string[] = []
    const filter = createSummaryFilter((text) => titles.push(text))
    expect(filter.feed("before <summary>Fixed the parser</summary> after")).toBe("before  after")
    expect(titles).toEqual(["Fixed the parser"])
  })

  test("never leaks the opening tag when the summary is split across deltas", () => {
    const titles: string[] = []
    const filter = createSummaryFilter((text) => titles.push(text))
    let out = ""
    for (const part of ["<summ", "ary>Ti", "tle</sum", "mary> done"]) out += filter.feed(part)
    expect(out).toBe(" done")
    expect(titles).toEqual(["Title"])
  })

  test("supports trine_summary", () => {
    const titles: string[] = []
    const filter = createSummaryFilter((text) => titles.push(text))
    expect(filter.feed("<trine_summary>Did work</trine_summary>ok")).toBe("ok")
    expect(titles).toEqual(["Did work"])
  })

  test("collecting is true between tags", () => {
    const filter = createSummaryFilter(() => {})
    filter.feed("<summary>half")
    expect(filter.collecting).toBe(true)
    filter.feed(" done</summary>")
    expect(filter.collecting).toBe(false)
  })

  test("reset drops a half-collected summary", () => {
    const titles: string[] = []
    const filter = createSummaryFilter((text) => titles.push(text))
    filter.feed("<summary>half")
    filter.reset()
    expect(filter.feed("plain")).toBe("plain")
    expect(titles).toEqual([])
  })

  test("a stray close tag is dropped", () => {
    const filter = createSummaryFilter(() => {})
    expect(filter.feed("answer </summary>")).toBe("answer ")
  })

  test("a stray close tag split across deltas never leaks", () => {
    const filter = createSummaryFilter(() => {})
    let out = ""
    for (const part of ["answer </sum", "mary> ok"]) out += filter.feed(part)
    expect(out).toBe("answer  ok")
  })

  test("a mismatched close tag still ends the summary", () => {
    const titles: string[] = []
    const filter = createSummaryFilter((text) => titles.push(text))
    expect(filter.feed("<summary>did it</trine_summary>ok")).toBe("ok")
    expect(titles).toEqual(["did it"])
  })

  test("flush returns an unclosed summary body instead of losing it", () => {
    const filter = createSummaryFilter(() => {})
    expect(filter.feed("<summary>half")).toBe("")
    expect(filter.flush()).toBe("half")
    expect(filter.collecting).toBe(false)
  })

  test("a bare partial open tag is held, not shown", () => {
    const filter = createSummaryFilter(() => {})
    expect(filter.feed("<summ")).toBe("")
    expect(filter.feed("ary>X</summary>")).toBe("")
  })
})

describe("summary helpers", () => {
  test("stripSummaryTags removes blocks and stray tags", () => {
    expect(stripSummaryTags("before <summary>did it</summary> after")).toBe("before  after")
    expect(stripSummaryTags("<trine_summary>ran tests</trine_summary>ok")).toBe("ok")
    expect(stripSummaryTags("plain")).toBe("plain")
    expect(stripSummaryTags("left </summary> right")).toBe("left  right")
  })

  test("extractSummary returns the last tagged block", () => {
    expect(extractSummary("<summary>old</summary> text <summary>new</summary>")).toBe("new")
    expect(extractSummary("no tag")).toBe("")
  })
})
