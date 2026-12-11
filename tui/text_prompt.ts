// Small centered text prompt used to edit provider fields. Keyboard-first,
// cursor-aware, and paste-friendly (bracketed paste + ctrl+shift+v).

import { BoxRenderable, TextRenderable, bold, fg, t } from "@opentui/core"
import { C, views } from "./state.ts"
import { clampOverlaySize, truncateLine } from "./viewport.ts"
import { charLength, cleanPaste, spliceText, windowedValue, wordStart } from "./provider_templates.ts"

export type PromptKey = {
  name: string
  sequence?: string
  ctrl?: boolean
  meta?: boolean
  alt?: boolean
  shift?: boolean
}

export interface TextPromptOptions {
  title: string
  value?: string
  placeholder?: string
  hint?: string
  /** Focus the composer when the prompt closes (default true). */
  refocus?: boolean
  /** Return "keep" to leave the prompt open (e.g. validation failed). */
  onSubmit: (value: string) => void | "keep"
}

interface Prompt {
  root: BoxRenderable
  titleLine: TextRenderable
  inputLine: TextRenderable
  hintLine: TextRenderable
  title: string
  hint: string
  placeholder: string
  value: string
  cursor: number
  onSubmit: (value: string) => void | "keep"
  refocus: boolean
  innerWidth: number
}

let prompt: Prompt | null = null

export function promptOpen(): boolean {
  return prompt !== null
}

function termSize(): { width: number; height: number } {
  const renderer = views.renderer
  return { width: Math.max(1, renderer?.width ?? 80), height: Math.max(1, renderer?.height ?? 24) }
}

function applyPromptLayout(target: Prompt): void {
  const { width, height } = termSize()
  const size = clampOverlaySize({
    termWidth: width,
    termHeight: height,
    desiredWidth: 72,
    desiredHeight: 6,
    chromeRows: 3,
  })
  target.root.width = size.boxWidth
  target.root.height = size.boxHeight
  target.root.left = Math.max(0, Math.floor((width - size.boxWidth) / 2))
  target.root.top = Math.max(0, Math.floor((height - size.boxHeight) / 2))
  target.innerWidth = Math.max(12, size.boxWidth - 2)
}

export function openTextPrompt(options: TextPromptOptions): void {
  if (prompt) closePrompt(false)
  const renderer = views.renderer!
  const root = new BoxRenderable(renderer, {
    position: "absolute",
    left: 0,
    top: 0,
    width: 1,
    height: 1,
    backgroundColor: C.view,
    zIndex: 96,
    flexDirection: "column",
    paddingLeft: 1,
    paddingRight: 1,
    overflow: "hidden",
    minHeight: 0,
  })
  const titleLine = new TextRenderable(renderer, {
    content: "",
    height: 1,
    wrapMode: "none",
    truncate: true,
  })
  const inputLine = new TextRenderable(renderer, {
    content: "",
    height: 1,
    wrapMode: "none",
    truncate: true,
  })
  const hintLine = new TextRenderable(renderer, {
    content: "",
    height: 1,
    wrapMode: "none",
    truncate: true,
  })
  root.add(titleLine)
  root.add(inputLine)
  root.add(hintLine)
  renderer.root.add(root)
  prompt = {
    root,
    titleLine,
    inputLine,
    hintLine,
    title: options.title,
    hint: options.hint ?? "enter save · esc cancel · ctrl+shift+v paste",
    placeholder: options.placeholder ?? "",
    value: options.value ?? "",
    cursor: charLength(options.value ?? ""),
    onSubmit: options.onSubmit,
    refocus: options.refocus ?? true,
    innerWidth: 60,
  }
  renderPrompt()
}

function closePrompt(allowRefocus: boolean): void {
  if (!prompt) return
  const refocus = allowRefocus && prompt.refocus
  views.renderer!.root.remove(prompt.root)
  prompt = null
  if (refocus) views.input?.focus()
}

function renderPrompt(): void {
  const target = prompt
  if (!target) return
  applyPromptLayout(target)
  target.titleLine.content = t`${fg(C.violet)(bold(truncateLine(target.title, target.innerWidth)))}`
  const width = Math.max(8, target.innerWidth - 4)
  if (!target.value) {
    target.inputLine.content = t`${fg(C.dim)("❯ ")}${fg(C.violet)("▌")} ${fg(C.dim)(truncateLine(target.placeholder, width))}`
  } else {
    const { text, cursorOffset } = windowedValue(target.value, target.cursor, width)
    target.inputLine.content = t`${fg(C.dim)("❯ ")}${fg(C.text)(text.slice(0, cursorOffset))}${fg(C.violet)("▌")}${fg(C.text)(text.slice(cursorOffset))}`
  }
  target.hintLine.content = t`${fg(C.dim)(truncateLine(target.hint, target.innerWidth))}`
}

function applySplice(target: Prompt, index: number, remove: number, insert: string): void {
  const next = spliceText(target.value, index, remove, insert)
  target.value = next.value
  target.cursor = next.cursor
}

function printableText(key: PromptKey): string | null {
  if (key.ctrl || key.meta || key.alt) return null
  const sequence = key.sequence ?? ""
  if (sequence && !/[\x00-\x1f\x7f]/.test(sequence)) return sequence
  if (key.name === "space") return " "
  return null
}

export function promptKeyInput(key: PromptKey): void {
  const target = prompt
  if (!target) return
  const length = charLength(target.value)
  if (key.name === "escape") {
    closePrompt(true)
    return
  }
  if (key.name === "return" || key.name === "enter") {
    if (target.onSubmit(target.value) !== "keep") closePrompt(true)
    return
  }
  if (key.name === "left") {
    target.cursor = Math.max(0, target.cursor - 1)
  } else if (key.name === "right") {
    target.cursor = Math.min(length, target.cursor + 1)
  } else if (key.name === "home" || (key.ctrl && key.name === "a")) {
    target.cursor = 0
  } else if (key.name === "end" || (key.ctrl && key.name === "e")) {
    target.cursor = length
  } else if (key.name === "backspace") {
    if (target.cursor > 0) applySplice(target, target.cursor - 1, 1, "")
  } else if (key.name === "delete") {
    applySplice(target, target.cursor, 1, "")
  } else if (key.ctrl && key.name === "u") {
    applySplice(target, 0, target.cursor, "")
  } else if (key.ctrl && key.name === "k") {
    applySplice(target, target.cursor, length - target.cursor, "")
  } else if (key.ctrl && key.name === "w") {
    const start = wordStart(target.value, target.cursor)
    applySplice(target, start, target.cursor - start, "")
  } else {
    const text = printableText(key)
    if (text) applySplice(target, target.cursor, 0, text)
  }
  renderPrompt()
}

/** A paste is a whole value: replace the field instead of appending. */
export function promptPaste(raw: string): void {
  const target = prompt
  if (!target) return
  const text = cleanPaste(raw).trim()
  if (!text) return
  target.value = ""
  target.cursor = 0
  applySplice(target, 0, 0, text)
  renderPrompt()
}

export function resizePrompt(): void {
  if (prompt) renderPrompt()
}
