export interface KeyLike {
  name: string
  sequence?: string
  ctrl?: boolean
  meta?: boolean
  alt?: boolean
  option?: boolean
  super?: boolean
  shift?: boolean
  code?: string
  baseCode?: number
}

const CYRILLIC_TO_LATIN: Record<string, string> = {
  й: "q", ц: "w", у: "e", к: "r", е: "t", н: "y", г: "u", ш: "i", щ: "o", з: "p",
  ф: "a", ы: "s", і: "s", в: "d", а: "f", п: "g", р: "h", о: "j", л: "k", д: "l",
  я: "z", ч: "x", с: "c", м: "v", и: "b", т: "n", ь: "m",
  ъ: "]", х: "[", ж: ";", э: "'", б: ",", ю: ".", ї: "]", є: "'", ґ: "u",
}

const CODE_TO_CHAR: Record<string, string> = {
  BracketLeft: "[", BracketRight: "]", Semicolon: ";", Quote: "'",
  Comma: ",", Period: ".", Slash: "/", Backslash: "\\", Minus: "-",
  Equal: "=", Backquote: "`",
}

const ASCII_PUNCT = /^[a-z0-9[\]\\;',./`=-]$/

function charFromCode(code: string | undefined): string | null {
  if (!code) return null
  const key = /^Key([A-Z])$/.exec(code)
  if (key) return key[1].toLowerCase()
  const digit = /^Digit([0-9])$/.exec(code)
  if (digit) return digit[1]
  return CODE_TO_CHAR[code] ?? null
}

function charFromBaseCode(baseCode: number | undefined): string | null {
  if (typeof baseCode !== "number" || !Number.isFinite(baseCode)) return null
  if (baseCode <= 0 || baseCode > 0x10ffff) return null
  try {
    return String.fromCodePoint(baseCode)
  } catch {
    return null
  }
}

function keyChar(key: KeyLike): string | null {
  const fromBase = charFromBaseCode(key.baseCode)
  if (fromBase) return fromBase
  const fromCode = charFromCode(key.code)
  if (fromCode) return fromCode
  if (key.sequence && [...key.sequence].length === 1) return key.sequence
  if ([...key.name].length === 1) return key.name
  return null
}

export function keyCharToLatin(char: string | null): string | null {
  if (!char) return null
  if ([...char].length !== 1) return null
  const lower = char.toLowerCase()
  const mapped = CYRILLIC_TO_LATIN[lower]
  if (mapped) return mapped
  return ASCII_PUNCT.test(lower) ? lower : null
}

export function normalizeKey<K extends KeyLike>(key: K): K {
  const modified = Boolean(key.ctrl || key.meta || key.alt || key.option || key.super)
  if (!modified) return key
  const latin = keyCharToLatin(keyChar(key))
  if (!latin || latin === key.name) return key
  return { ...key, name: latin }
}
