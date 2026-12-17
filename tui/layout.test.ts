import { expect, test } from "bun:test"
import { createTestRenderer } from "@opentui/core/testing"
import { buildUi } from "./index.ts"
import { renderUserMessage, session, stickChat, views } from "./state.ts"
import { displayWidth } from "./wrap.ts"

// Regression: the plan card appears beside the chat and narrows it. Rows
// wrapped for the old, wider viewport used to be truncated inside the new
// one, which looked like torn/elided lines. A frame must re-wrap them.
test("chat rows fit after the plan card narrows the chat column", async () => {
  const setup = await createTestRenderer({ width: 120, height: 56 })
  try {
    buildUi(setup.renderer)
    session.workspace = "/tmp"
    await setup.renderOnce()

    const prompt = `   - Декодер: \`Qwen/Qwen3-0.6B-Base\` в \`bfloat16\` с LoRA (\`r=16, lora_alpha=32, lora_dropout=0.05\` на attention и mlp проекции). ${"длинный текст ".repeat(20)}`
    renderUserMessage(prompt)
    stickChat()
    // First frame applies the new layout, the next one paints the re-wrap.
    await setup.renderOnce()
    await setup.renderOnce()

    const width = views.chatBox!.width
    for (const child of views.chatBox!.getChildren()) {
      const content = (child as { content?: { chunks?: { text: string }[] } }).content
      const text = content?.chunks
        ? content.chunks.map((chunk) => chunk.text).join("")
        : String(content ?? "")
      expect(displayWidth(text)).toBeLessThanOrEqual(width)
    }
  } finally {
    await setup.dispose()
  }
})
