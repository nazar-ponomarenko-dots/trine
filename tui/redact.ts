// Best-effort credential redaction for text that leaves the app (chat export).
// Mirrors src/core/secrets.rs so both sides stay recognizable.

const KEY_VALUE =
  /((?:api[_-]?key|client[_-]?secret|secret|password|access[_-]?token|auth[_-]?token)\s*[:=]\s*["']?)[^\s"',;]+/gi
const BEARER = /(bearer\s+)[A-Za-z0-9._~+/-]+=*/gi
const TOKEN_PREFIX = /\b(sk-|xox[abps]-|ghp_|github_pat_|AIza)[A-Za-z0-9._-]{8,}/g

export function redactSecrets(text: string): string {
  return text
    .replace(KEY_VALUE, "$1[redacted]")
    .replace(BEARER, "$1[redacted]")
    .replace(TOKEN_PREFIX, "$1[redacted]")
}
