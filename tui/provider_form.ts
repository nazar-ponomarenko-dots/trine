// Add-provider flow: a template picker, then a form with protocol / url /
// model / key / name. Everything is keyboard-first and paste-friendly.

import { BoxRenderable, TextRenderable, bg, bold, fg, t, type StyledText } from "@opentui/core"
import { C, providers, setInputText, views } from "./state.ts"
import { send } from "./transport.ts"
import { openModelsMenu } from "./menus.ts"
import {
  clampOverlaySize,
  computeViewport,
  endSelection,
  homeSelection,
  moveSelection,
  pageSelection,
  scrollIndicator,
  truncateLine,
} from "./viewport.ts"
import {
  PROTOCOLS,
  TEMPLATES,
  TEMPLATE_GROUP_LABELS,
  charLength,
  classifyPaste,
  cleanPaste,
  hostFromUrl,
  maskValue,
  normalizeKeyPaste,
  normalizeUrl,
  parseModels,
  sanitizeName,
  spliceText,
  windowedValue,
  wordStart,
  type ProviderTemplate,
} from "./provider_templates.ts"

export type FormKey = {
  name: string
  sequence?: string
  ctrl?: boolean
  meta?: boolean
  alt?: boolean
  shift?: boolean
}

type TextField = "url" | "model" | "key" | "name"
type FormField = "kind" | TextField

const FIELD_ORDER: FormField[] = ["kind", "url", "model", "key", "name"]

interface FieldState {
  value: string
  cursor: number
}

interface PickerState {
  open: boolean
  filter: string
  index: number
  offset: number
}

interface AddForm {
  root: BoxRenderable
  headerLine: TextRenderable
  body: BoxRenderable
  statusLine: TextRenderable
  hintLine: TextRenderable
  screen: "template" | "form"
  templateId: string
  kindIdx: number
  fields: Record<TextField, FieldState>
  field: FormField
  revealKey: boolean
  testing: boolean
  testOk: boolean
  testDetail: string
  testedUrl: string
  models: string[]
  picker: PickerState
  notice: string
  innerWidth: number
  listRows: number
  templateFilter: string
  templateIndex: number
  templateOffset: number
}

let addForm: AddForm | null = null

function termSize(): { width: number; height: number } {
  const renderer = views.renderer
  return { width: Math.max(1, renderer?.width ?? 80), height: Math.max(1, renderer?.height ?? 24) }
}

function fieldState(value: string): FieldState {
  return { value, cursor: charLength(value) }
}

export function addFormOpen(): boolean {
  return addForm !== null
}

function closeAddForm(returnToModels: boolean): void {
  const form = addForm
  if (!form) return
  views.renderer!.root.remove(form.root)
  addForm = null
  if (returnToModels) openModelsMenu()
  else views.input?.focus()
}

function applyFormLayout(form: AddForm): void {
  const { width, height } = termSize()
  const size = clampOverlaySize({
    termWidth: width,
    termHeight: height,
    desiredWidth: 78,
    desiredHeight: 20,
    chromeRows: 3,
  })
  form.root.width = size.boxWidth
  form.root.height = size.boxHeight
  form.root.left = Math.max(0, Math.floor((width - size.boxWidth) / 2))
  form.root.top = Math.max(0, Math.floor((height - size.boxHeight) / 2))
  form.innerWidth = Math.max(16, size.boxWidth - 2)
  form.listRows = Math.max(3, size.boxHeight - 3)
}

export function openAddProviderForm(): void {
  if (addForm) closeAddForm(false)
  const renderer = views.renderer!
  const root = new BoxRenderable(renderer, {
    position: "absolute",
    left: 0,
    top: 0,
    width: 1,
    height: 1,
    backgroundColor: C.view,
    zIndex: 95,
    flexDirection: "column",
    paddingLeft: 1,
    paddingRight: 1,
    overflow: "hidden",
    minHeight: 0,
  })
  const headerLine = new TextRenderable(renderer, {
    content: "",
    height: 1,
    wrapMode: "none",
    truncate: true,
  })
  const body = new BoxRenderable(renderer, {
    flexGrow: 1,
    flexShrink: 1,
    minHeight: 0,
    flexDirection: "column",
    overflow: "hidden",
  })
  const statusLine = new TextRenderable(renderer, {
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
  root.add(headerLine)
  root.add(body)
  root.add(statusLine)
  root.add(hintLine)
  renderer.root.add(root)
  addForm = {
    root,
    headerLine,
    body,
    statusLine,
    hintLine,
    screen: "template",
    templateId: "custom",
    kindIdx: 0,
    fields: {
      url: fieldState(""),
      model: fieldState(""),
      key: fieldState(""),
      name: fieldState(""),
    },
    field: "url",
    revealKey: false,
    testing: false,
    testOk: false,
    testDetail: "",
    testedUrl: "",
    models: [],
    picker: { open: false, filter: "", index: 0, offset: 0 },
    notice: "",
    innerWidth: 70,
    listRows: 12,
    templateFilter: "",
    templateIndex: 0,
    templateOffset: 0,
  }
  // Wheel: scroll the template list, or the model picker when it is open.
  root.onMouseScroll = (event) => {
    const form = addForm
    if (!form || event.type !== "scroll" || !event.scroll?.direction) return
    const direction = event.scroll.direction
    if (direction !== "up" && direction !== "down") return
    const delta = direction === "up" ? -3 : 3
    if (form.screen === "template") {
      form.templateIndex = moveSelection(
        form.templateIndex,
        filteredTemplates(form).length,
        delta,
      )
    } else if (form.picker.open) {
      form.picker.index = moveSelection(form.picker.index, pickerMatches(form).length, delta)
    } else {
      return
    }
    renderAddForm()
    event.stopPropagation()
  }
  views.input?.blur()
  setInputText("")
  renderAddForm()
}

function bodyRow(form: AddForm, content: StyledText): TextRenderable {
  const row = new TextRenderable(views.renderer!, {
    content,
    height: 1,
    wrapMode: "none",
    truncate: true,
  })
  form.body.add(row)
  return row
}

function selectedRow(text: string, width: number): StyledText {
  return t`${fg(C.bg)(bg(C.violet)(bold(` ${truncateLine(text, Math.max(4, width - 2))} `)))}`
}

function filteredTemplates(form: AddForm): ProviderTemplate[] {
  const needle = form.templateFilter.trim().toLowerCase()
  if (!needle) return TEMPLATES
  return TEMPLATES.filter((tpl) =>
    [tpl.name, tpl.id, tpl.kind, tpl.baseUrl, tpl.note ?? ""]
      .join(" ")
      .toLowerCase()
      .includes(needle),
  )
}

export function renderAddForm(): void {
  const form = addForm
  if (!form) return
  applyFormLayout(form)
  for (const child of form.body.getChildren()) form.body.remove(child)
  if (form.screen === "template") renderTemplateScreen(form)
  else renderFormScreen(form)
}

function renderTemplateScreen(form: AddForm): void {
  form.headerLine.content = t`${fg(C.violet)(bold("add provider"))} ${fg(C.dim)("· pick a template · type to filter · enter open")}`
  const items = filteredTemplates(form)
  const listRows = Math.max(1, form.listRows - 1)
  const view = computeViewport(items.length, form.templateIndex, listRows, form.templateOffset)
  form.templateIndex = view.selected
  form.templateOffset = view.offset
  bodyRow(
    form,
    t`${fg(C.dim)("filter: ")}${fg(C.text)(truncateLine(form.templateFilter, Math.max(4, form.innerWidth - 12)))}${fg(C.violet)("▌")}`,
  )
  // One row per template: the group is an inline tag on the first item of a
  // group instead of a separate row, so the cursor can never land on an item
  // that the viewport did not render.
  let lastGroup: string | null = null
  for (let index = view.offset; index < view.offset + view.visibleRows && index < items.length; index++) {
    const tpl = items[index]
    const groupTag = tpl.group !== lastGroup ? `${TEMPLATE_GROUP_LABELS[tpl.group]} · ` : ""
    lastGroup = tpl.group
    const detail = tpl.note ?? `${tpl.kind} · ${tpl.baseUrl || "enter the url yourself"}`
    const line = `${groupTag}${tpl.name} · ${detail}`
    const row = bodyRow(
      form,
      index === view.selected
        ? selectedRow(line, form.innerWidth)
        : t`${fg(C.violet)(groupTag)}${fg(C.text)(truncateLine(tpl.name, Math.max(8, Math.floor(form.innerWidth * 0.4))))} ${fg(C.muted)(`· ${truncateLine(detail, Math.max(4, form.innerWidth - tpl.name.length - groupTag.length - 5))}`)}`,
    )
    row.selectable = false
    row.onMouseDown = () => {
      const current = addForm
      if (!current || current.screen !== "template") return
      const chosen = filteredTemplates(current)[index]
      if (!chosen) return
      current.templateIndex = index
      chooseTemplate(current, chosen)
      renderAddForm()
    }
  }
  if (!items.length) bodyRow(form, t`${fg(C.yellow)("no template matches the filter")}`)
  form.statusLine.content = t`${fg(C.dim)(scrollIndicator(view.selected, view.total, view.offset, view.visibleRows))}${fg(C.dim)(`  ${items.length} template(s)`)}`
  form.hintLine.content = t`${fg(C.dim)("↑↓ move · enter open · type to filter · esc close")}`
}

function placeholderFor(form: AddForm, field: TextField): string {
  const tpl = TEMPLATES.find((item) => item.id === form.templateId)
  switch (field) {
    case "url":
      return tpl?.baseUrl || "https://api.example.com/v1"
    case "model":
      return form.models.length ? `${form.models[0]} (enter to pick)` : "model id or comma list"
    case "key": {
      const env = form.fields.key.value || tpl?.keyEnv
      return env ? `paste key · or ENV name (${env})` : "paste key (optional for local servers)"
    }
    case "name":
      return "provider name (letters, digits, - _)"
  }
}

function fieldRow(form: AddForm, field: FormField): StyledText {
  const active = form.field === field
  const prefix = fg(active ? C.violet : C.dim)(active ? "❯ " : "  ")
  const label = fg(C.dim)(field.padEnd(5))
  if (field === "kind") {
    const kind = PROTOCOLS[form.kindIdx]
    const left = form.kindIdx > 0 ? fg(C.muted)("◄") : fg(C.dim)("◄")
    const right = form.kindIdx < PROTOCOLS.length - 1 ? fg(C.muted)("►") : fg(C.dim)("►")
    return t`${prefix}${label} ${left} ${fg(active ? C.text : C.muted)(kind)} ${right}${active ? fg(C.dim)("  ←→ only") : ""}`
  }
  const state = form.fields[field]
  const width = Math.max(8, form.innerWidth - 9)
  if (!state.value) {
    return t`${prefix}${label} ${fg(C.dim)(truncateLine(placeholderFor(form, field), width))}${active ? fg(C.violet)("▌") : ""}`
  }
  const masked = field === "key" && !form.revealKey
  const value = masked ? maskValue(state.value) : state.value
  const { text, cursorOffset } = windowedValue(value, state.cursor, width)
  const shown = active ? `${text.slice(0, cursorOffset)}▌${text.slice(cursorOffset)}` : text
  const tail =
    field === "key" && active
      ? fg(C.dim)(masked ? "  ctrl+r reveal" : "  ctrl+r hide")
      : ""
  return t`${prefix}${label} ${fg(active ? C.text : C.muted)(shown)}${tail}`
}

function pickerMatches(form: AddForm): string[] {
  const needle = form.picker.filter.trim().toLowerCase()
  const seen = new Set<string>()
  const out: string[] = []
  for (const model of form.models) {
    if (!model || seen.has(model)) continue
    if (needle && !model.toLowerCase().includes(needle)) continue
    seen.add(model)
    out.push(model)
  }
  return out
}

function renderFormScreen(form: AddForm): void {
  const tpl = TEMPLATES.find((item) => item.id === form.templateId)
  form.headerLine.content = t`${fg(C.violet)(bold(`add provider · ${tpl?.name ?? "custom"}`))}${tpl?.note ? fg(C.dim)(` · ${tpl.note}`) : ""}`
  for (const field of FIELD_ORDER) {
    const row = bodyRow(form, fieldRow(form, field))
    row.onMouseDown = () => {
      const current = addForm
      if (!current || current.screen !== "form") return
      current.field = field
      // A click on the protocol row cycles it; the arrows still go both ways.
      if (field === "kind") {
        current.kindIdx = (current.kindIdx + 1) % PROTOCOLS.length
        invalidateTest(current)
      }
      renderAddForm()
    }
  }

  let usedRows = FIELD_ORDER.length
  if (form.picker.open) {
    const matches = pickerMatches(form)
    const rows = Math.max(1, Math.min(8, form.listRows - usedRows - 1))
    const view = computeViewport(matches.length, form.picker.index, rows, form.picker.offset)
    form.picker.index = view.selected
    form.picker.offset = view.offset
    bodyRow(
      form,
      t`${fg(C.dim)("  model · ")}${fg(C.text)(truncateLine(form.picker.filter, Math.max(4, form.innerWidth - 20)))}${fg(C.violet)("▌")}${fg(C.dim)(`  ${matches.length} match(es)`)}`,
    )
    usedRows++
    for (let index = view.offset; index < view.offset + view.visibleRows && index < matches.length; index++) {
      const row = bodyRow(
        form,
        index === view.selected
          ? selectedRow(matches[index], form.innerWidth)
          : t`${fg(C.text)(truncateLine(matches[index], form.innerWidth - 2))}`,
      )
      row.selectable = false
      row.onMouseDown = () => {
        const current = addForm
        if (!current || !current.picker.open) return
        const choice = pickerMatches(current)[index]
        if (choice) setField(current, "model", choice)
        current.picker.open = false
        renderAddForm()
      }
      usedRows++
    }
    if (!matches.length) bodyRow(form, t`${fg(C.yellow)("no model matches the filter")}`)
  }

  if (form.testing) {
    form.statusLine.content = t`${fg(C.yellow)("· testing the address…")}`
  } else if (form.notice) {
    form.statusLine.content = t`${fg(C.yellow)(truncateLine(form.notice, form.innerWidth))}`
  } else if (form.testDetail) {
    const summary = form.testOk
      ? t`${fg(C.green)(`✓ ${truncateLine(form.testDetail, form.innerWidth - 24)}`)}${form.models.length ? fg(C.muted)(` · ${form.models.length} model(s)`) : ""}`
      : t`${fg(C.red)(`✗ ${truncateLine(form.testDetail, form.innerWidth - 4)}`)}`
    form.statusLine.content = summary
  } else {
    form.statusLine.content = t`${fg(C.dim)("· enter on the url tests it (the key is used when set)")}`
  }

  form.hintLine.content = form.picker.open
    ? t`${fg(C.dim)("↑↓ pick · enter select · type to filter · esc close")}`
    : t`${fg(C.dim)("↑↓ field · ←→ protocol/cursor · enter next/test/save · ctrl+shift+v paste · esc back")}`
}

function chooseTemplate(form: AddForm, tpl: ProviderTemplate): void {
  form.templateId = tpl.id
  form.kindIdx = Math.max(0, PROTOCOLS.indexOf(tpl.kind))
  form.fields.url = fieldState(tpl.baseUrl)
  form.fields.model = fieldState(tpl.models?.[0] ?? "")
  form.fields.key = fieldState(tpl.keyEnv ?? "")
  form.fields.name = fieldState(tpl.id === "custom" ? "" : tpl.id)
  form.models = tpl.models ? [...tpl.models] : []
  form.testOk = false
  form.testDetail = ""
  form.testing = false
  form.testedUrl = ""
  form.notice = ""
  form.picker = { open: false, filter: "", index: 0, offset: 0 }
  form.field = "url"
  form.screen = "form"
}

function printableText(key: FormKey): string | null {
  if (key.ctrl || key.meta || key.alt) return null
  const sequence = key.sequence ?? ""
  if (sequence && !/[\x00-\x1f\x7f]/.test(sequence)) return sequence
  if (key.name === "space") return " "
  return null
}

function handleTemplateKey(form: AddForm, key: FormKey): void {
  const items = filteredTemplates(form)
  const total = items.length
  if (key.name === "escape") {
    closeAddForm(true)
    return
  }
  if (key.name === "up") {
    form.templateIndex = moveSelection(form.templateIndex, total, -1)
  } else if (key.name === "down" || key.name === "tab") {
    form.templateIndex = moveSelection(form.templateIndex, total, 1)
  } else if (key.name === "pageup") {
    form.templateIndex = pageSelection(form.templateIndex, total, form.listRows, -1)
  } else if (key.name === "pagedown") {
    form.templateIndex = pageSelection(form.templateIndex, total, form.listRows, 1)
  } else if (key.name === "home") {
    form.templateIndex = homeSelection(total)
  } else if (key.name === "end") {
    form.templateIndex = endSelection(total)
  } else if (key.name === "return" || key.name === "enter") {
    const tpl = items[form.templateIndex]
    if (tpl) chooseTemplate(form, tpl)
  } else if (key.name === "backspace") {
    form.templateFilter = form.templateFilter.slice(0, -1)
    form.templateIndex = 0
    form.templateOffset = 0
  } else {
    const text = printableText(key)
    if (text) {
      form.templateFilter += text
      form.templateIndex = 0
      form.templateOffset = 0
    }
  }
}

function handlePickerKey(form: AddForm, key: FormKey): void {
  const matches = pickerMatches(form)
  if (key.name === "escape") {
    form.picker.open = false
    return
  }
  if (key.name === "up") {
    form.picker.index = moveSelection(form.picker.index, matches.length, -1)
  } else if (key.name === "down" || key.name === "tab") {
    form.picker.index = moveSelection(form.picker.index, matches.length, 1)
  } else if (key.name === "home") {
    form.picker.index = homeSelection(matches.length)
  } else if (key.name === "end") {
    form.picker.index = endSelection(matches.length)
  } else if (key.name === "return" || key.name === "enter") {
    const choice = matches[form.picker.index]
    if (choice) setField(form, "model", choice)
    form.picker.open = false
  } else if (key.name === "backspace") {
    form.picker.filter = form.picker.filter.slice(0, -1)
    form.picker.index = 0
    form.picker.offset = 0
  } else {
    const text = printableText(key)
    if (text) {
      form.picker.filter += text
      form.picker.index = 0
      form.picker.offset = 0
    }
  }
}

function setField(form: AddForm, field: TextField, value: string): void {
  form.fields[field] = fieldState(value)
}

function moveField(form: AddForm, delta: number): void {
  const index = FIELD_ORDER.indexOf(form.field)
  const next = Math.max(0, Math.min(FIELD_ORDER.length - 1, index + delta))
  form.field = FIELD_ORDER[next]
}

function invalidateTest(form: AddForm): void {
  if (!form.testOk && !form.testDetail) return
  form.testOk = false
  form.testDetail = "changed since the last test — press enter on the url to re-test"
}

function applySplice(
  form: AddForm,
  field: TextField,
  index: number,
  remove: number,
  insert: string,
): void {
  const state = form.fields[field]
  const next = spliceText(state.value, index, remove, insert)
  state.value = next.value
  state.cursor = next.cursor
  if (field === "url" || field === "key") invalidateTest(form)
}

function testUrl(form: AddForm): void {
  const kind = PROTOCOLS[form.kindIdx]
  const url = normalizeUrl(form.fields.url.value, kind)
  if (!url) {
    form.notice = "enter a base url first"
    form.testDetail = ""
    return
  }
  setField(form, "url", url)
  form.testing = true
  form.testOk = false
  form.testDetail = ""
  form.notice = ""
  form.models = []
  form.testedUrl = url
  const keyValue = form.fields.key.value.trim()
  const looksLikeEnv = /^[A-Z][A-Z0-9_]*$/.test(keyValue)
  send({
    type: "url_test",
    kind,
    base_url: url,
    ...(keyValue ? (looksLikeEnv ? { api_key_env: keyValue } : { api_key: keyValue }) : {}),
  })
}

function submitAddProvider(form: AddForm): void {
  form.notice = ""
  const kind = PROTOCOLS[form.kindIdx]
  const url = normalizeUrl(form.fields.url.value, kind)
  const name = sanitizeName(form.fields.name.value)
  const models = form.models.length ? [...form.models] : parseModels(form.fields.model.value)
  const fail = (message: string) => {
    form.notice = message
    renderAddForm()
  }
  if (!url) return fail("enter a base url")
  if (!name) return fail("enter a provider name (letters, digits, - _)")
  if (!models.length) return fail("enter or discover at least one model")
  if (!form.testOk || form.testedUrl !== url) {
    return fail("test the url first (enter on the url field)")
  }
  if (providers.cache.some((provider) => provider.name === name)) {
    return fail(`provider "${name}" already exists`)
  }
  const keyValue = form.fields.key.value.trim()
  const looksLikeEnv = /^[A-Z][A-Z0-9_]*$/.test(keyValue)
  providers.models[name] = [...models]
  send({
    type: "add_provider",
    name,
    base_url: url,
    kind,
    model: models[0],
    models,
    ...(keyValue ? (looksLikeEnv ? { api_key_env: keyValue } : { api_key: keyValue }) : {}),
  })
  closeAddForm(true)
}

export function addFormKeyInput(key: FormKey): void {
  const form = addForm
  if (!form) return
  if (form.screen === "template") {
    handleTemplateKey(form, key)
    renderAddForm()
    return
  }
  if (form.picker.open) {
    handlePickerKey(form, key)
    renderAddForm()
    return
  }
  if (key.ctrl && key.name === "v") {
    send({ type: "read_clipboard" })
    return
  }
  if (key.ctrl && key.name === "r") {
    form.revealKey = !form.revealKey
    renderAddForm()
    return
  }
  if (key.name === "escape") {
    form.notice = ""
    form.screen = "template"
    renderAddForm()
    return
  }
  if (key.name === "backtab" || (key.name === "tab" && key.shift)) {
    moveField(form, -1)
    renderAddForm()
    return
  }
  if (key.name === "up") {
    moveField(form, -1)
    renderAddForm()
    return
  }
  if (key.name === "down" || key.name === "tab") {
    moveField(form, 1)
    renderAddForm()
    return
  }

  if (form.field === "kind") {
    if (key.name === "left") {
      form.kindIdx = Math.max(0, form.kindIdx - 1)
      invalidateTest(form)
    } else if (key.name === "right") {
      form.kindIdx = Math.min(PROTOCOLS.length - 1, form.kindIdx + 1)
      invalidateTest(form)
    } else if (key.name === "return" || key.name === "enter") {
      moveField(form, 1)
    }
    renderAddForm()
    return
  }

  const field = form.field
  const state = form.fields[field]
  const length = charLength(state.value)

  if (key.name === "left") {
    state.cursor = Math.max(0, state.cursor - 1)
  } else if (key.name === "right") {
    state.cursor = Math.min(length, state.cursor + 1)
  } else if (key.name === "home" || (key.ctrl && key.name === "a")) {
    state.cursor = 0
  } else if (key.name === "end" || (key.ctrl && key.name === "e")) {
    state.cursor = length
  } else if (key.name === "backspace") {
    if (state.cursor > 0) applySplice(form, field, state.cursor - 1, 1, "")
  } else if (key.name === "delete") {
    applySplice(form, field, state.cursor, 1, "")
  } else if (key.ctrl && key.name === "u") {
    applySplice(form, field, 0, state.cursor, "")
  } else if (key.ctrl && key.name === "k") {
    applySplice(form, field, state.cursor, length - state.cursor, "")
  } else if (key.ctrl && key.name === "w") {
    const start = wordStart(state.value, state.cursor)
    applySplice(form, field, start, state.cursor - start, "")
  } else if (key.name === "return" || key.name === "enter") {
    if (field === "url") {
      testUrl(form)
    } else if (field === "model") {
      if (form.models.length) {
        form.picker = { open: true, filter: "", index: 0, offset: 0 }
      } else {
        moveField(form, 1)
      }
    } else if (field === "key") {
      // Re-test with the key when the last test could not list models.
      if (!form.testOk || form.models.length === 0) testUrl(form)
      else moveField(form, 1)
    } else if (field === "name") {
      submitAddProvider(form)
    } else {
      moveField(form, 1)
    }
  } else {
    const text = printableText(key)
    if (text) applySplice(form, field, state.cursor, 0, text)
  }
  renderAddForm()
}

export function onUrlTest(ok: boolean, detail: string, models: string[]): void {
  const form = addForm
  if (!form || form.screen !== "form") return
  form.testing = false
  form.testOk = ok
  form.testDetail = detail
  form.models = [...new Set(models.filter(Boolean))]
  if (ok) {
    if (!form.fields.model.value && form.models.length) setField(form, "model", form.models[0])
    if (!form.fields.name.value) setField(form, "name", sanitizeName(hostFromUrl(form.fields.url.value)))
    form.field = "model"
  } else {
    form.field = "url"
  }
  renderAddForm()
}

/** Text from a bracketed paste, a clipboard read, or a pasted key sequence. */
export function addFormPaste(raw: string): void {
  const form = addForm
  if (!form) return
  const text = cleanPaste(raw)
  if (!text.trim()) return
  if (form.screen === "template") {
    form.templateFilter += text.replace(/\s+/g, " ")
    form.templateIndex = 0
    form.templateOffset = 0
    renderAddForm()
    return
  }
  if (form.picker.open) {
    form.picker.filter += text.replace(/\s+/g, " ")
    form.picker.index = 0
    form.picker.offset = 0
    renderAddForm()
    return
  }

  let target: FormField = form.field
  const currentValue = form.field === "kind" ? "" : form.fields[form.field].value
  if (form.field === "kind" || !currentValue) {
    target = classifyPaste(text) ?? (form.field === "kind" ? "url" : form.field)
  }
  if (target === "kind") target = "url"

  let value = text
  if (target === "key") {
    value = normalizeKeyPaste(text)
  } else if (target === "url") {
    value = normalizeUrl(text, PROTOCOLS[form.kindIdx])
  } else if (target === "name") {
    value = sanitizeName(text)
  } else if (target === "model") {
    value = text
      .split(/\r?\n/)
      .map((line) => line.trim())
      .filter(Boolean)
      .join(",")
  }
  if (!value) return

  // A paste is a whole value (url, key, model id): replace the field instead
  // of appending to a prefilled default like OPENAI_API_KEY.
  form.field = target
  const field = target as TextField
  form.fields[field] = { value: "", cursor: 0 }
  applySplice(form, field, 0, 0, value)
  form.notice = ""
  renderAddForm()
}

export function onClipboardText(text: string): void {
  const form = addForm
  if (!form) return
  if (!text.trim()) {
    form.notice = "clipboard is empty (or no clipboard utility is installed)"
    renderAddForm()
    return
  }
  addFormPaste(text)
}

export function resizeProviderForm(): void {
  if (addForm) renderAddForm()
}
