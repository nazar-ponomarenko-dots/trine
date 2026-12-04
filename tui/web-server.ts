// trine web: serve the real TUI in a browser, byte-for-byte.
//
// Each browser client gets its own PTY running `trine tui`; terminal output
// streams over a WebSocket and keystrokes stream back. Because the browser
// talks to the actual terminal frontend, the web copy can never drift from
// the TUI: same panes, same keybindings, same dialogs, same mouse support.

import { networkInterfaces } from "node:os"

const PORT = Number(process.env.TRINE_WEB_PORT ?? 8088)
// `lan`, `public` and `all` are aliases for 0.0.0.0 — convenient for sharing.
const RAW_BIND = process.env.TRINE_WEB_BIND ?? "127.0.0.1"
const BIND = ["lan", "public", "all"].includes(RAW_BIND) ? "0.0.0.0" : RAW_BIND
const IS_PUBLIC_ALIAS = RAW_BIND === "public"
const BIN = process.env.TRINE_WEB_BIN ?? "trine"
const WORKSPACE = process.env.TRINE_WEB_WORKSPACE ?? process.cwd()
const ROWS = Number(process.env.TRINE_WEB_ROWS ?? 34)
const COLS = Number(process.env.TRINE_WEB_COLS ?? 120)
const TUI_DIR = import.meta.dir

const tokenBytes = new Uint8Array(18)
crypto.getRandomValues(tokenBytes)
const TOKEN =
  process.env.TRINE_WEB_TOKEN ??
  Array.from(tokenBytes, (b) => b.toString(16).padStart(2, "0")).join("")

interface ActiveSession {
  proc: Bun.Subprocess<"pipe", "pipe", "pipe">
  ws: { send: (data: string | Uint8Array) => void; close: () => void }
}

let active: ActiveSession | null = null

function lanAddresses(): string[] {
  const out: string[] = []
  try {
    for (const list of Object.values(networkInterfaces())) {
      if (!list) continue
      for (const addr of list) {
        if (addr.family === "IPv4" && !addr.internal && !out.includes(addr.address)) out.push(addr.address)
      }
    }
  } catch {}
  return out
}

function shellQuote(value: string): string {
  return `'${value.replace(/'/g, `'\\''`)}'`
}

function killSession(session: ActiveSession): void {
  // setsid makes the child a process-group leader, so one signal takes down
  // script → trine tui → bun frontend together.
  try {
    process.kill(-session.proc.pid, "SIGKILL")
  } catch {
    try {
      session.proc.kill()
    } catch {}
  }
}

function spawnSession(ws: ActiveSession["ws"]): ActiveSession {
  const command = `stty rows ${ROWS} cols ${COLS}; exec ${shellQuote(BIN)} tui --workspace ${shellQuote(WORKSPACE)}`
  const proc = Bun.spawn(["setsid", "script", "-qfc", command, "/dev/null"], {
    env: { ...process.env, TERM: "xterm-256color", TRINE_TUI_DIR: TUI_DIR },
    stdin: "pipe",
    stdout: "pipe",
    stderr: "pipe",
  })
  void (async () => {
    try {
      for await (const chunk of proc.stdout as ReadableStream<Uint8Array>) ws.send(chunk)
    } catch {}
  })()
  void (async () => {
    try {
      for await (const chunk of proc.stderr as ReadableStream<Uint8Array>) ws.send(chunk)
    } catch {}
  })()
  void proc.exited.then((code) => {
    try {
      ws.send(`\r\n\x1b[33m[trine web] session ended (exit ${code ?? "?"}) — reload for a new one\x1b[0m\r\n`)
      ws.close()
    } catch {}
    if (active?.proc === proc) active = null
  })
  return { proc, ws }
}

function page(): Response {
  const html = `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>trine web</title>
<meta name="viewport" content="width=device-width, initial-scale=1">
<link rel="stylesheet" href="https://cdn.jsdelivr.net/npm/@xterm/xterm@5.5.0/css/xterm.min.css">
<style>
  html, body { margin: 0; height: 100%; background: #0d1117; }
  #term { height: 100%; padding: 4px; box-sizing: border-box; }
  #fallback { color: #8b949e; font: 14px ui-monospace, monospace; padding: 24px; display: none; }
</style>
</head>
<body>
<div id="term"></div>
<div id="fallback">trine web needs internet access to load xterm.js from CDN, or serve it locally.</div>
<script src="https://cdn.jsdelivr.net/npm/@xterm/xterm@5.5.0/lib/xterm.min.js"></script>
<script>
(function () {
  if (!window.Terminal) {
    document.getElementById("term").style.display = "none";
    document.getElementById("fallback").style.display = "block";
    return;
  }
  const ROWS = ${ROWS}, COLS = ${COLS};
  const term = new Terminal({
    rows: ROWS, cols: COLS, fontSize: 14,
    fontFamily: 'ui-monospace, "JetBrains Mono", "Fira Code", "Cascadia Mono", Menlo, Consolas, "DejaVu Sans Mono", monospace',
    theme: { background: "#0d1117", foreground: "#e6edf3" },
    cursorBlink: true,
  });
  term.open(document.getElementById("term"));
  const proto = location.protocol === "https:" ? "wss://" : "ws://";
  const socket = new WebSocket(proto + location.host + "/ws" + location.search);
  socket.binaryType = "arraybuffer";
  const decoder = new TextDecoder("utf-8");
  socket.onmessage = (event) => {
    const text = typeof event.data === "string" ? event.data : decoder.decode(new Uint8Array(event.data), { stream: true });
    term.write(text);
  };
  socket.onopen = () => term.focus();
  socket.onclose = () => term.write("\\r\\n\\x1b[90m[trine web] disconnected — reload to reconnect\\x1b[0m\\r\\n");
  term.onData((data) => {
    if (socket.readyState === WebSocket.OPEN) socket.send(data);
  });
})();
</script>
</body>
</html>`
  return new Response(html, { headers: { "content-type": "text/html; charset=utf-8" } })
}

function authorized(url: URL): boolean {
  return url.searchParams.get("token") === TOKEN
}

const server = Bun.serve({
  port: PORT,
  hostname: BIND,
  routes: {
    "/health": () => new Response("ok"),
  },
  async fetch(request, server) {
    const url = new URL(request.url)
    if (url.pathname === "/health") return new Response("ok")
    if (!authorized(url)) {
      return new Response("trine web: forbidden — append ?token=<token> to the URL\n", {
        status: 401,
        headers: { "content-type": "text/plain; charset=utf-8" },
      })
    }
    if (url.pathname === "/ws") {
      if (request.headers.get("upgrade") !== "websocket") {
        return new Response("websocket required\n", { status: 400 })
      }
      const ok = server.upgrade(request)
      return ok
        ? undefined
        : new Response("upgrade failed\n", { status: 500 })
    }
    if (url.pathname === "/") return page()
    return new Response("not found\n", { status: 404 })
  },
  websocket: {
    open(ws) {
      // Last client wins: a fresh browser takes over the single session.
      if (active) {
        killSession(active)
        active = null
      }
      active = spawnSession({
        send: (data) => ws.send(data),
        close: () => ws.close(),
      })
      console.log(`[trine web] client connected — session started (workspace: ${WORKSPACE})`)
    },
    message(ws, message) {
      if (!active) return
      const data = typeof message === "string" ? new TextEncoder().encode(message) : message
      try {
        active.proc.stdin?.write(data)
      } catch {}
    },
    close() {
      if (active) {
        killSession(active)
        active = null
        console.log("[trine web] client left — session stopped")
      }
    },
  },
})

const lanIps = lanAddresses()
const lines = [
  `[trine web] listening on http://${BIND === "0.0.0.0" ? "127.0.0.1" : BIND}:${PORT}/?token=${TOKEN}`,
  `[trine web] workspace: ${WORKSPACE} · terminal ${COLS}x${ROWS}`,
]
if (BIND === "127.0.0.1") {
  lines.push(`[trine web] bound to loopback only — pass --bind lan (whole network) or --bind 0.0.0.0 to accept remote machines`)
} else {
  lines.push(`[trine web] this machine — http://127.0.0.1:${PORT}/?token=${TOKEN}`)
  for (const ip of lanIps) lines.push(`[trine web] LAN — http://${ip}:${PORT}/?token=${TOKEN}`)
  if (lanIps.length === 0) lines.push(`[trine web] (no external IPv4 addresses detected)`)
  if (IS_PUBLIC_ALIAS || BIND === "0.0.0.0") {
    lines.push(
      `[trine web] WARNING: exposed on 0.0.0.0 — anyone with the token can run agent commands on this machine.` +
        ` For the public internet put it behind a TLS reverse proxy.`,
    )
  }
}
console.log(lines.join("\n"))
