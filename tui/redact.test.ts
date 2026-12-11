import { expect, test } from "bun:test"
import { redactSecrets } from "./redact.ts"

test("redacts assignments, bearer tokens and known prefixes", () => {
  const text = [
    'api_key = "sk-abcdef1234567890"',
    "Authorization: Bearer abc.def-123",
    "password: hunter2",
    "xoxb-1234567890-abcdef",
  ].join("\n")
  const redacted = redactSecrets(text)
  expect(redacted).not.toContain("sk-abcdef1234567890")
  expect(redacted).not.toContain("abc.def-123")
  expect(redacted).not.toContain("hunter2")
  expect(redacted).not.toContain("xoxb-1234567890")
  expect(redacted).toContain("[redacted]")
})

test("leaves ordinary prose alone", () => {
  const text = "the token budget is 4096 and password rotation is documented"
  expect(redactSecrets(text)).toBe(text)
})
