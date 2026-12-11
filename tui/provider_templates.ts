// Provider template catalog and pure helpers for the add-provider form.
// No OpenTUI imports here: everything is unit-testable under `bun test`.

export type ProviderProtocol = "openai-compat" | "anthropic" | "gemini"

export const PROTOCOLS: readonly ProviderProtocol[] = [
  "openai-compat",
  "anthropic",
  "gemini",
]

export type TemplateGroup = "popular" | "platforms" | "local"

export const TEMPLATE_GROUP_ORDER: readonly TemplateGroup[] = ["popular", "platforms", "local"]

export const TEMPLATE_GROUP_LABELS: Record<TemplateGroup, string> = {
  popular: "popular",
  platforms: "cloud platforms",
  local: "local servers",
}

export interface ProviderTemplate {
  id: string
  name: string
  group: TemplateGroup
  kind: ProviderProtocol
  baseUrl: string
  keyEnv?: string
  models?: string[]
  note?: string
}

export const TEMPLATES: ProviderTemplate[] = [
  // ── popular hosted APIs ────────────────────────────────────────────────
  {
    id: "openai",
    name: "OpenAI",
    group: "popular",
    kind: "openai-compat",
    baseUrl: "https://api.openai.com/v1",
    keyEnv: "OPENAI_API_KEY",
    models: ["gpt-4o-mini", "gpt-4o"],
  },
  {
    id: "anthropic",
    name: "Anthropic (Claude)",
    group: "popular",
    kind: "anthropic",
    baseUrl: "https://api.anthropic.com",
    keyEnv: "ANTHROPIC_API_KEY",
    models: ["claude-sonnet-4-5", "claude-haiku-4-5"],
  },
  {
    id: "gemini",
    name: "Google Gemini",
    group: "popular",
    kind: "gemini",
    baseUrl: "https://generativelanguage.googleapis.com/v1beta",
    keyEnv: "GEMINI_API_KEY",
  },
  {
    id: "openrouter",
    name: "OpenRouter",
    group: "popular",
    kind: "openai-compat",
    baseUrl: "https://openrouter.ai/api/v1",
    keyEnv: "OPENROUTER_API_KEY",
  },
  {
    id: "groq",
    name: "Groq",
    group: "popular",
    kind: "openai-compat",
    baseUrl: "https://api.groq.com/openai/v1",
    keyEnv: "GROQ_API_KEY",
  },
  {
    id: "deepseek",
    name: "DeepSeek",
    group: "popular",
    kind: "openai-compat",
    baseUrl: "https://api.deepseek.com/v1",
    keyEnv: "DEEPSEEK_API_KEY",
    models: ["deepseek-chat", "deepseek-reasoner"],
  },
  {
    id: "mistral",
    name: "Mistral",
    group: "popular",
    kind: "openai-compat",
    baseUrl: "https://api.mistral.ai/v1",
    keyEnv: "MISTRAL_API_KEY",
  },
  {
    id: "xai",
    name: "xAI (Grok)",
    group: "popular",
    kind: "openai-compat",
    baseUrl: "https://api.x.ai/v1",
    keyEnv: "XAI_API_KEY",
  },
  {
    id: "together",
    name: "Together AI",
    group: "popular",
    kind: "openai-compat",
    baseUrl: "https://api.together.xyz/v1",
    keyEnv: "TOGETHER_API_KEY",
  },
  {
    id: "fireworks",
    name: "Fireworks AI",
    group: "popular",
    kind: "openai-compat",
    baseUrl: "https://api.fireworks.ai/inference/v1",
    keyEnv: "FIREWORKS_API_KEY",
  },
  {
    id: "cerebras",
    name: "Cerebras",
    group: "popular",
    kind: "openai-compat",
    baseUrl: "https://api.cerebras.ai/v1",
    keyEnv: "CEREBRAS_API_KEY",
  },
  {
    id: "sambanova",
    name: "SambaNova",
    group: "popular",
    kind: "openai-compat",
    baseUrl: "https://api.sambanova.ai/v1",
    keyEnv: "SAMBANOVA_API_KEY",
  },
  {
    id: "perplexity",
    name: "Perplexity",
    group: "popular",
    kind: "openai-compat",
    baseUrl: "https://api.perplexity.ai",
    keyEnv: "PERPLEXITY_API_KEY",
  },
  {
    id: "cohere",
    name: "Cohere",
    group: "popular",
    kind: "openai-compat",
    baseUrl: "https://api.cohere.ai/compatibility/v1",
    keyEnv: "COHERE_API_KEY",
  },
  {
    id: "moonshot",
    name: "Moonshot (Kimi)",
    group: "popular",
    kind: "openai-compat",
    baseUrl: "https://api.moonshot.ai/v1",
    keyEnv: "MOONSHOT_API_KEY",
  },
  {
    id: "minimax",
    name: "MiniMax",
    group: "popular",
    kind: "openai-compat",
    baseUrl: "https://api.minimax.io/v1",
    keyEnv: "MINIMAX_API_KEY",
  },
  {
    id: "zai",
    name: "Z.ai (GLM)",
    group: "popular",
    kind: "openai-compat",
    baseUrl: "https://api.z.ai/api/paas/v4",
    keyEnv: "ZAI_API_KEY",
  },
  {
    id: "qwen",
    name: "Qwen (DashScope)",
    group: "popular",
    kind: "openai-compat",
    baseUrl: "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
    keyEnv: "DASHSCOPE_API_KEY",
  },
  {
    id: "nebius",
    name: "Nebius",
    group: "popular",
    kind: "openai-compat",
    baseUrl: "https://api.studio.nebius.ai/v1",
    keyEnv: "NEBIUS_API_KEY",
  },
  {
    id: "hyperbolic",
    name: "Hyperbolic",
    group: "popular",
    kind: "openai-compat",
    baseUrl: "https://api.hyperbolic.xyz/v1",
    keyEnv: "HYPERBOLIC_API_KEY",
  },
  {
    id: "chutes",
    name: "Chutes",
    group: "popular",
    kind: "openai-compat",
    baseUrl: "https://llm.chutes.ai/v1",
    keyEnv: "CHUTES_API_KEY",
  },

  // ── cloud platforms ────────────────────────────────────────────────────
  {
    id: "github-copilot",
    name: "GitHub Copilot",
    group: "platforms",
    kind: "openai-compat",
    baseUrl: "https://api.githubcopilot.com",
    keyEnv: "GITHUB_TOKEN",
    note: "needs a Copilot token, not a plain GitHub PAT",
  },
  {
    id: "azure-openai",
    name: "Azure OpenAI",
    group: "platforms",
    kind: "openai-compat",
    baseUrl: "https://YOUR-RESOURCE.openai.azure.com/openai/deployments/YOUR-DEPLOYMENT",
    keyEnv: "AZURE_OPENAI_API_KEY",
    note: "replace resource and deployment in the url",
  },
  {
    id: "bedrock",
    name: "Amazon Bedrock",
    group: "platforms",
    kind: "openai-compat",
    baseUrl: "https://bedrock-runtime.us-east-1.amazonaws.com",
    keyEnv: "AWS_ACCESS_KEY_ID",
    note: "sigv4 auth may need a proxy or extra config",
  },
  {
    id: "vertex",
    name: "Google Vertex AI",
    group: "platforms",
    kind: "openai-compat",
    baseUrl: "https://REGION-aiplatform.googleapis.com/v1beta1/projects/PROJECT/locations/REGION/endpoints/openapi",
    keyEnv: "GOOGLE_APPLICATION_CREDENTIALS",
    note: "fill region + project; uses application default credentials",
  },

  // ── local servers ──────────────────────────────────────────────────────
  {
    id: "ollama",
    name: "Ollama",
    group: "local",
    kind: "openai-compat",
    baseUrl: "http://localhost:11434/v1",
    note: "local · no key needed",
  },
  {
    id: "vllm",
    name: "vLLM",
    group: "local",
    kind: "openai-compat",
    baseUrl: "http://localhost:8000/v1",
    note: "local · no key needed",
  },
  {
    id: "lmstudio",
    name: "LM Studio",
    group: "local",
    kind: "openai-compat",
    baseUrl: "http://localhost:1234/v1",
    note: "local · no key needed",
  },
  {
    id: "llamacpp",
    name: "llama.cpp server",
    group: "local",
    kind: "openai-compat",
    baseUrl: "http://localhost:8080/v1",
    note: "local · no key needed",
  },
  {
    id: "localai",
    name: "LocalAI",
    group: "local",
    kind: "openai-compat",
    baseUrl: "http://localhost:8080/v1",
    note: "local · no key needed",
  },
  {
    id: "jan",
    name: "Jan",
    group: "local",
    kind: "openai-compat",
    baseUrl: "http://localhost:1337/v1",
    note: "local · no key needed",
  },
  {
    id: "custom",
    name: "Custom endpoint",
    group: "local",
    kind: "openai-compat",
    baseUrl: "",
    note: "any OpenAI-compatible / Anthropic / Gemini endpoint",
  },
]

/** Character length in code points (matches how the form cursor counts). */
export function charLength(value: string): number {
  return [...value].length
}

/** Replace `remove` code points at `index` with `insert`; returns the new cursor. */
export function spliceText(
  value: string,
  index: number,
  remove: number,
  insert: string,
): { value: string; cursor: number } {
  const chars = [...value]
  const at = Math.max(0, Math.min(index, chars.length))
  const cut = Math.max(0, Math.min(remove, chars.length - at))
  const inserted = [...insert]
  const next = [...chars.slice(0, at), ...inserted, ...chars.slice(at + cut)]
  return { value: next.join(""), cursor: at + inserted.length }
}

/** Start of the word before the cursor (ctrl+w). */
export function wordStart(value: string, cursor: number): number {
  const chars = [...value]
  let index = Math.max(0, Math.min(cursor, chars.length))
  while (index > 0 && /\s/.test(chars[index - 1])) index--
  while (index > 0 && !/\s/.test(chars[index - 1])) index--
  return index
}

/** One bullet per code point so the masked width matches the real value. */
export function maskValue(value: string): string {
  return "•".repeat(charLength(value))
}

/**
 * Window a value around the cursor so long keys/urls stay editable inside a
 * fixed-width line. Returns the visible slice and the cursor position in it.
 */
export function windowedValue(
  value: string,
  cursor: number,
  width: number,
): { text: string; cursorOffset: number } {
  const chars = [...value]
  const limit = Math.max(1, Math.trunc(width) || 1)
  const at = Math.max(0, Math.min(cursor, chars.length))
  if (chars.length + 1 <= limit) {
    return { text: chars.join(""), cursorOffset: at }
  }
  let start = Math.max(0, at - Math.floor(limit / 2))
  start = Math.min(start, chars.length + 1 - limit)
  start = Math.max(0, start)
  const text = chars.slice(start, start + limit - 1).join("")
  return { text, cursorOffset: Math.max(0, Math.min(limit - 1, at - start)) }
}

/** Split a comma/space separated model list, de-duplicated in order. */
export function parseModels(raw: string): string[] {
  const seen = new Set<string>()
  const out: string[] = []
  for (const part of raw.split(/[\s,]+/)) {
    const value = part.trim()
    if (!value || seen.has(value)) continue
    seen.add(value)
    out.push(value)
  }
  return out
}

/**
 * Clean a pasted provider name: lowercase, dashes for anything unusual.
 * Dots are dropped because a dotted name would nest TOML tables.
 */
export function sanitizeName(raw: string): string {
  const cleaned = raw
    .trim()
    .toLowerCase()
    .replace(/[^a-z0-9_-]+/g, "-")
    .replace(/^-+|-+$/g, "")
    .slice(0, 40)
  return cleaned
}

/** Host of a url (tolerates a missing scheme), used for the default name. */
export function hostFromUrl(url: string): string {
  const withScheme = /^[a-z][a-z0-9+.-]*:\/\//i.test(url) ? url : `https://${url}`
  try {
    return new URL(withScheme).hostname
  } catch {
    return "provider"
  }
}

const KNOWN_NO_V1 = /(^|\.)(perplexity\.ai)$/i

/**
 * Normalize a base url: trim, add https://, drop a trailing slash and a
 * `/chat/completions` suffix, and add `/v1` for OpenAI-compatible endpoints
 * that have no version segment yet.
 */
export function normalizeUrl(raw: string, kind: ProviderProtocol = "openai-compat"): string {
  let url = (raw.trim().split(/\s+/)[0] ?? "").replace(/^["'`]+|["'`,]+$/g, "")
  if (!url) return ""
  if (!/^[a-z][a-z0-9+.-]*:\/\//i.test(url)) url = `https://${url}`
  url = url.replace(/\/+$/, "")
  url = url.replace(/\/(chat\/)?completions$/i, "")
  url = url.replace(/\/+$/, "")
  if (kind !== "openai-compat") return url
  const match = /^[a-z][a-z0-9+.-]*:\/\/([^/]+)(\/.*)?$/i.exec(url)
  const host = match?.[1] ?? ""
  const path = match?.[2] ?? ""
  const hasVersion = /\/(v\d+[a-z0-9]*|openai|compatible-mode|api\/paas|inference|deployments)(\/|$)/i.test(
    path,
  )
  if (!hasVersion && !KNOWN_NO_V1.test(host)) url += "/v1"
  return url
}

/** Strip ANSI escapes, CR and control chars from pasted text. */
export function cleanPaste(text: string): string {
  return text
    // eslint-disable-next-line no-control-regex
    .replace(/\x1b\[[0-9;?]*[ -/]*[@-~]/g, "")
    .replace(/\r\n?/g, "\n")
    // eslint-disable-next-line no-control-regex
    .replace(/[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]/g, "")
}

/** A pasted key: drop whitespace/quotes and a leading `Bearer `. */
export function normalizeKeyPaste(text: string): string {
  let value = cleanPaste(text).trim()
  value = value.replace(/^bearer\s+/i, "")
  value = value.replace(/^["'`]+|["'`]+$/g, "")
  value = value.replace(/\s+/g, "")
  return value
}

export type PasteTarget = "url" | "key" | "model"

/** Guess what a pasted blob is, so a paste into the protocol row lands right. */
export function classifyPaste(text: string): PasteTarget | null {
  const value = cleanPaste(text).trim()
  if (!value) return null
  if (/^https?:\/\//i.test(value)) return "url"
  if (/^[\w.-]+\.[a-z]{2,}(:\d+)?(\/|$)/i.test(value) && !value.includes(" ")) return "url"
  if (/^(sk-|sk_|gsk_|xai-|AIza|hf_|nvapi-|pplx-|csk-|ak-)/i.test(value)) return "key"
  if (/^[A-Z][A-Z0-9_]{2,}$/.test(value)) return "key"
  if (/^[\x21-\x7e]{40,}$/.test(value) && !value.includes("/")) return "key"
  if (/^[\w.:/-]+$/.test(value) && value.includes("/")) return "model"
  return null
}
