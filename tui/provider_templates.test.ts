import { describe, expect, test } from "bun:test"
import {
  classifyPaste,
  normalizeKeyPaste,
  normalizeUrl,
  parseModels,
  sanitizeName,
  spliceText,
  windowedValue,
  wordStart,
} from "./provider_templates.ts"

describe("normalizeUrl", () => {
  test("adds https and /v1 for a bare openai-compatible host", () => {
    expect(normalizeUrl("api.openai.com")).toBe("https://api.openai.com/v1")
  })
  test("keeps an existing version segment", () => {
    expect(normalizeUrl("https://openrouter.ai/api/v1/")).toBe("https://openrouter.ai/api/v1")
  })
  test("strips a chat/completions suffix", () => {
    expect(normalizeUrl("https://api.deepseek.com/v1/chat/completions")).toBe(
      "https://api.deepseek.com/v1",
    )
  })
  test("does not touch anthropic or gemini", () => {
    expect(normalizeUrl("https://api.anthropic.com", "anthropic")).toBe("https://api.anthropic.com")
    expect(normalizeUrl("https://generativelanguage.googleapis.com/v1beta", "gemini")).toBe(
      "https://generativelanguage.googleapis.com/v1beta",
    )
  })
  test("keeps azure deployment paths", () => {
    expect(
      normalizeUrl("https://res.openai.azure.com/openai/deployments/dep"),
    ).toBe("https://res.openai.azure.com/openai/deployments/dep")
  })
  test("perplexity has no /v1", () => {
    expect(normalizeUrl("https://api.perplexity.ai")).toBe("https://api.perplexity.ai")
  })
  test("local server gets /v1", () => {
    expect(normalizeUrl("http://localhost:11434")).toBe("http://localhost:11434/v1")
  })
})

describe("sanitizeName", () => {
  test("lowercases and turns dots into dashes (dotted TOML keys would nest)", () => {
    expect(sanitizeName("API.OpenAI.com")).toBe("api-openai-com")
  })
  test("keeps dashes and underscores, trims edge dashes", () => {
    expect(sanitizeName(" -my_provider- ")).toBe("my_provider")
  })
})

describe("parseModels", () => {
  test("splits on commas and spaces and dedupes", () => {
    expect(parseModels("a, b  a\nc")).toEqual(["a", "b", "c"])
  })
})

describe("spliceText", () => {
  test("inserts at the cursor", () => {
    expect(spliceText("ac", 1, 0, "b")).toEqual({ value: "abc", cursor: 2 })
  })
  test("removes at the cursor (backspace passes cursor - 1)", () => {
    expect(spliceText("abc", 1, 1, "")).toEqual({ value: "ac", cursor: 1 })
    expect(spliceText("abc", 2, 1, "")).toEqual({ value: "ab", cursor: 2 })
  })
  test("counts code points, not UTF-16 units", () => {
    expect(spliceText("🙂x", 1, 0, "!")).toEqual({ value: "🙂!x", cursor: 2 })
  })
})

describe("windowedValue", () => {
  test("keeps short values intact", () => {
    expect(windowedValue("abc", 1, 10)).toEqual({ text: "abc", cursorOffset: 1 })
  })
  test("keeps the cursor inside the window for long values", () => {
    const value = "x".repeat(100) + "TAIL"
    const window = windowedValue(value, value.length, 20)
    expect(window.text.length).toBe(19)
    expect(window.cursorOffset).toBeGreaterThanOrEqual(0)
    expect(window.cursorOffset).toBeLessThanOrEqual(window.text.length)
  })
})

describe("classifyPaste", () => {
  test("url", () => {
    expect(classifyPaste("https://api.groq.com/openai/v1")).toBe("url")
    expect(classifyPaste("api.openai.com/v1")).toBe("url")
  })
  test("key", () => {
    expect(classifyPaste("sk-1234567890")).toBe("key")
    expect(classifyPaste("OPENAI_API_KEY")).toBe("key")
  })
  test("model with a slash", () => {
    expect(classifyPaste("meta-llama/llama-3.1-70b")).toBe("model")
  })
  test("plain words are not classified", () => {
    expect(classifyPaste("my provider")).toBeNull()
  })
})

describe("normalizeKeyPaste", () => {
  test("drops Bearer, quotes and whitespace", () => {
    expect(normalizeKeyPaste('  Bearer "sk-abc 123"\n')).toBe("sk-abc123")
  })
})

describe("wordStart", () => {
  test("finds the start of the word before the cursor", () => {
    expect(wordStart("hello world", 11)).toBe(6)
    expect(wordStart("hello world  ", 13)).toBe(6)
  })
})
