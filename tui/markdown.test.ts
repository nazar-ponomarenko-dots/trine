import { describe, expect, test } from "bun:test"
import { markdownChunks, type MdPalette } from "./markdown.ts"

const P: MdPalette = {
  text: "#text",
  dim: "#dim",
  muted: "#muted",
  violet: "#violet",
  violetSoft: "#violetSoft",
  green: "#green",
  yellow: "#yellow",
  red: "#red",
}

const text = (line: string): string => markdownChunks(line, P).map((c) => c.text).join("")

describe("markdownChunks", () => {
  test("keeps plain text with base colour", () => {
    const chunks = markdownChunks("just words", P)
    expect(text("just words")).toBe("just words")
    expect(chunks[0].fg).toBe(P.text)
  })

  test("heading keeps the hashes and bolds the title", () => {
    const chunks = markdownChunks("## Result", P)
    expect(text("## Result")).toBe("## Result")
    expect(chunks.at(-1)?.attributes).toBe(1)
    expect(chunks.at(-1)?.fg).toBe(P.violetSoft)
  })

  test("bullets are replaced by a violet dot", () => {
    expect(text("- first")).toBe("• first")
    expect(text("  * second")).toBe("  • second")
  })

  test("task list marks done items", () => {
    expect(text("- [ ] open")).toBe("☐ open")
    expect(text("- [x] done")).toBe("☑ done")
  })

  test("numbered list keeps the number", () => {
    const chunks = markdownChunks("1. step", P)
    expect(text("1. step")).toBe("1. step")
    expect(chunks[0].fg).toBe(P.violet)
  })

  test("inline code, bold, italic and strike are styled", () => {
    const chunks = markdownChunks("use `cargo test` and **bold** ~~old~~ *soft*", P)
    expect(chunks.map((c) => c.text).join("")).toBe("use cargo test and bold old soft")
    expect(chunks.some((c) => c.text === "cargo test" && Number(c.attributes) === 2)).toBe(true)
    expect(chunks.some((c) => c.text === "bold" && Number(c.attributes) === 1)).toBe(true)
    expect(chunks.some((c) => c.text === "old" && Number(c.attributes) === 128)).toBe(true)
    expect(chunks.some((c) => c.text === "soft" && Number(c.attributes) === 4)).toBe(true)
  })

  test("links keep the label and carry the url", () => {
    const chunks = markdownChunks("see [docs](https://x.dev)", P)
    expect(chunks.map((c) => c.text).join("")).toBe("see docs")
    expect(chunks.find((c) => c.text === "docs")?.link).toEqual({ url: "https://x.dev" })
  })

  test("quotes get an accent bar", () => {
    expect(text("> note")).toBe("▎ note")
  })

  test("horizontal rules stay raw and dim", () => {
    const chunks = markdownChunks("---", P)
    expect(text("---")).toBe("---")
    expect(chunks[0].fg).toBe(P.dim)
  })

  test("tables keep pipes and whitespace", () => {
    expect(text("| a | b |")).toBe("| a | b |")
    expect(text("|---|---|")).toBe("|---|---|")
  })

  test("unterminated emphasis is left alone", () => {
    expect(text("a **partial")).toBe("a **partial")
  })
})
