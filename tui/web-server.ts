// trine web: serve the real TUI in a browser, byte-for-byte.
//
// Each browser client gets its own PTY running `trine tui`; terminal output
// streams over a WebSocket and keystrokes stream back. Because the browser
// talks to the actual terminal frontend, the web copy can never drift from
// the TUI: same panes, same keybindings, same dialogs, same mouse support.
//
// Sessions survive disconnects: the PTY keeps running when the client goes
// away (phone lock screen, tab switch, flaky Wi-Fi) and a reconnecting
// client is replayed a ring buffer of recent output. The browser reports
// its viewport size and the PTY is resized live (stty + SIGWINCH via a
// watcher process), so phones and desktops each get a fitting terminal.

import { mkdtempSync, rmSync, writeFileSync } from "node:fs"
import { networkInterfaces, tmpdir } from "node:os"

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

// Keep the PTY alive for this long after the last client disconnects, so a
// phone that locked its screen (or a flaky connection) can pick up where it
// left off instead of losing the running turn.
const IDLE_MS = 15 * 60 * 1000
// Recent-output ring buffer replayed to reconnecting clients.
const REPLAY_CAP = 512 * 1024
// Coalesce PTY output into one WebSocket frame per flush window: fewer,
// larger TCP segments and fewer xterm.write calls on the client.
const FLUSH_MS = 8

const tokenBytes = new Uint8Array(18)
crypto.getRandomValues(tokenBytes)
const TOKEN =
  process.env.TRINE_WEB_TOKEN ??
  Array.from(tokenBytes, (b) => b.toString(16).padStart(2, "0")).join("")

function clampSize(rows: unknown, cols: unknown): { rows: number; cols: number } {
  const r = Math.round(Number(rows) || ROWS)
  const c = Math.round(Number(cols) || COLS)
  return {
    rows: Math.min(80, Math.max(10, r)),
    cols: Math.min(300, Math.max(40, c)),
  }
}

interface Client {
  send(data: string | Uint8Array): number
  close(): void
}

interface Session {
  proc: Bun.Subprocess<"pipe", "pipe", "pipe">
  ctrlDir: string
  rows: number
  cols: number
  client: Client | null
  clientId: number
  reaper: ReturnType<typeof setTimeout> | null
  replay: Uint8Array[]
  replayBytes: number
  pending: Uint8Array[]
  pendingBytes: number
  flushTimer: ReturnType<typeof setTimeout> | null
}

let active: Session | null = null
let nextClientId = 1

interface UpgradeData {
  id: number
  url: string
}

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

function endSession(session: Session): void {
  if (session.reaper) clearTimeout(session.reaper)
  if (session.flushTimer) clearTimeout(session.flushTimer)
  rmSync(session.ctrlDir, { recursive: true, force: true })
  // setsid makes the child a process-group leader, so one signal takes down
  // script → the size watcher → trine tui → bun frontend together.
  try {
    process.kill(-session.proc.pid, "SIGKILL")
  } catch {
    try {
      session.proc.kill()
    } catch {}
  }
  if (active?.proc === session.proc) active = null
}

function pushReplay(session: Session, chunk: Uint8Array): void {
  session.replay.push(chunk)
  session.replayBytes += chunk.length
  while (session.replayBytes > REPLAY_CAP && session.replay.length > 1) {
    const dropped = session.replay.shift()
    session.replayBytes -= dropped?.length ?? 0
  }
}

function flushPending(session: Session): void {
  session.flushTimer = null
  if (!session.pending.length) return
  const merged =
    session.pending.length === 1
      ? session.pending[0]
      : (() => {
          const out = new Uint8Array(session.pendingBytes)
          let off = 0
          for (const chunk of session.pending) {
            out.set(chunk, off)
            off += chunk.length
          }
          return out
        })()
  session.pending = []
  session.pendingBytes = 0
  if (session.client) {
    try {
      session.client.send(merged)
    } catch {}
  }
}

// Wrapper run inside the PTY: sets the initial size, then a background
// watcher applies later resizes from the control file. Each applied size is
// wiggled (±1 col, then back) so the TUI always gets a final SIGWINCH-driven
// full repaint at the exact target size — this is what keeps the screen
// consistent after reconnects and resizes. The watcher shares the session's
// controlling terminal; TTOU is ignored so a background stty still works.
function sessionCommand(session: Session): string {
  const sizeFile = shellQuote(`${session.ctrlDir}/size`)
  const watcher =
    `(trap '' TTOU; while :; do ` +
    `if [ -s ${sizeFile} ]; then ` +
    `RC=$(cat ${sizeFile}); rm -f ${sizeFile}; ` +
    `R=\${RC%,*}; C=\${RC#*,}; ` +
    `if [ "$C" -gt 41 ]; then C1=$((C-1)); else C1=$((C+1)); fi; ` +
    `stty rows "$R" cols "$C1" 2>/dev/null; sleep 0.05; stty rows "$R" cols "$C" 2>/dev/null; ` +
    `fi; sleep 0.2; done) &`
  return (
    `stty rows ${session.rows} cols ${session.cols}; ` +
    `${watcher} exec ${shellQuote(BIN)} tui --workspace ${shellQuote(WORKSPACE)}`
  )
}

function spawnSession(rows: number, cols: number): Session {
  const ctrlDir = mkdtempSync(`${tmpdir()}/trine-web-`)
  const session: Session = {
    proc: null as unknown as Session["proc"],
    ctrlDir,
    rows,
    cols,
    client: null,
    clientId: 0,
    reaper: null,
    replay: [],
    replayBytes: 0,
    pending: [],
    pendingBytes: 0,
    flushTimer: null,
  }
  session.proc = Bun.spawn(["setsid", "script", "-qfc", sessionCommand(session), "/dev/null"], {
    env: { ...process.env, TERM: "xterm-256color", TRINE_TUI_DIR: TUI_DIR },
    stdin: "pipe",
    stdout: "pipe",
    stderr: "pipe",
  })
  void (async () => {
    try {
      for await (const chunk of session.proc.stdout as ReadableStream<Uint8Array>) {
        pushReplay(session, chunk)
        session.pending.push(chunk)
        session.pendingBytes += chunk.length
        if (!session.flushTimer) session.flushTimer = setTimeout(() => flushPending(session), FLUSH_MS)
      }
    } catch {}
  })()
  void (async () => {
    try {
      for await (const chunk of session.proc.stderr as ReadableStream<Uint8Array>) {
        pushReplay(session, chunk)
        session.pending.push(chunk)
        session.pendingBytes += chunk.length
        if (!session.flushTimer) session.flushTimer = setTimeout(() => flushPending(session), FLUSH_MS)
      }
    } catch {}
  })()
  void session.proc.exited.then((code) => {
    flushPending(session)
    const client = session.client
    endSession(session)
    if (client) {
      try {
        client.send(
          new TextEncoder().encode(
            `\r\n\x1b[33m[trine web] session ended (exit ${code ?? "?"}) — reload for a new one\x1b[0m\r\n`,
          ),
        )
        client.close()
      } catch {}
    }
    console.log(`[trine web] TUI process exited (code ${code ?? "?"})`)
  })
  return session
}

function detachClient(session: Session): void {
  session.client = null
  session.clientId = 0
  // Keep the PTY running for a while so the client can reconnect; only the
  // idle reaper (or a last-client-wins takeover below) stops it earlier.
  if (session.reaper) clearTimeout(session.reaper)
  session.reaper = setTimeout(() => {
    if (active === session && !session.client) {
      console.log("[trine web] session idle — stopped")
      endSession(session)
    }
  }, IDLE_MS)
}

function attachClient(session: Session, client: Client, id: number): void {
  if (session.reaper) {
    clearTimeout(session.reaper)
    session.reaper = null
  }
  session.client = client
  session.clientId = id
  if (session.replayBytes > 0) {
    const replay = new Uint8Array(session.replayBytes)
    let off = 0
    for (const chunk of session.replay) {
      replay.set(chunk, off)
      off += chunk.length
    }
    client.send(replay)
  }
}

function parseSizeRequest(raw: string): { rows: number; cols: number } | null {
  try {
    const parsed = JSON.parse(raw) as { resize?: [number, number] }
    if (Array.isArray(parsed.resize) && parsed.resize.length === 2) {
      return clampSize(parsed.resize[0], parsed.resize[1])
    }
  } catch {}
  return null
}

function requestSize(session: Session, rows: number, cols: number, force = false): void {
  const size = clampSize(rows, cols)
  if (!force && size.rows === session.rows && size.cols === session.cols) return
  session.rows = size.rows
  session.cols = size.cols
  try {
    writeFileSync(`${session.ctrlDir}/size`, `${size.rows},${size.cols}`)
  } catch {}
}

function page(): Response {
  const html = `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>trine web</title>
<meta name="viewport" content="width=device-width, initial-scale=1, maximum-scale=1, user-scalable=no, viewport-fit=cover, interactive-widget=resizes-content">
<link rel="stylesheet" href="https://cdn.jsdelivr.net/npm/@xterm/xterm@5.5.0/css/xterm.min.css">
<style>
  /* A real monospace face instead of whatever ui-monospace resolves to.
     Latin + Cyrillic subsets, 400/700, swapped in without blocking paint. */
  @font-face { font-family: "JetBrains Mono"; font-style: normal; font-weight: 400; font-display: swap;
    src: url("https://cdn.jsdelivr.net/npm/@fontsource/jetbrains-mono@5.3.1/files/jetbrains-mono-latin-400-normal.woff2") format("woff2");
    unicode-range: U+0000-00FF, U+0131, U+0152-0153, U+02BB-02BC, U+02C6, U+02DA, U+02DC, U+0304, U+0308, U+0329, U+2000-206F, U+20AC, U+2122, U+2191, U+2193, U+2212, U+2215, U+FEFF, U+FFFD; }
  @font-face { font-family: "JetBrains Mono"; font-style: normal; font-weight: 400; font-display: swap;
    src: url("https://cdn.jsdelivr.net/npm/@fontsource/jetbrains-mono@5.3.1/files/jetbrains-mono-cyrillic-400-normal.woff2") format("woff2");
    unicode-range: U+0301, U+0400-045F, U+0490-0491, U+04B0-04B1, U+2116; }
  @font-face { font-family: "JetBrains Mono"; font-style: normal; font-weight: 700; font-display: swap;
    src: url("https://cdn.jsdelivr.net/npm/@fontsource/jetbrains-mono@5.3.1/files/jetbrains-mono-latin-700-normal.woff2") format("woff2");
    unicode-range: U+0000-00FF, U+0131, U+0152-0153, U+02BB-02BC, U+02C6, U+02DA, U+02DC, U+0304, U+0308, U+0329, U+2000-206F, U+20AC, U+2122, U+2191, U+2193, U+2212, U+2215, U+FEFF, U+FFFD; }
  @font-face { font-family: "JetBrains Mono"; font-style: normal; font-weight: 700; font-display: swap;
    src: url("https://cdn.jsdelivr.net/npm/@fontsource/jetbrains-mono@5.3.1/files/jetbrains-mono-cyrillic-700-normal.woff2") format("woff2");
    unicode-range: U+0301, U+0400-045F, U+0490-0491, U+04B0-04B1, U+2116; }
  html, body { margin: 0; height: 100%; background: #0d1117; overflow: hidden; touch-action: manipulation; }
  #term { position: absolute; inset: 0; padding: 2px; box-sizing: border-box; }
  #bar { position: fixed; left: 0; right: 0; bottom: 0; display: none; background: #161b23;
         padding: 6px 4px calc(6px + env(safe-area-inset-bottom)); }
  #bar button { flex: 1; margin: 0 2px; border: none; border-radius: 6px; background: #21262d;
                color: #e6e8ef; font: 14px "JetBrains Mono", ui-monospace, monospace; min-height: 38px; padding: 0; }
  #bar button.armed { background: #1f6feb; color: #fff; }
  #status { position: absolute; top: 4px; right: 8px; color: #8b949e; font: 12px "JetBrains Mono", ui-monospace, monospace; display: none; z-index: 10; }
  #fallback { color: #8b949e; font: 14px "JetBrains Mono", ui-monospace, monospace; padding: 24px; display: none; }
</style>
</head>
<body>
<div id="term"></div>
<div id="bar"></div>
<div id="status"></div>
<div id="fallback">trine web needs internet access to load xterm.js from CDN, or serve it locally.</div>
<script src="https://cdn.jsdelivr.net/npm/@xterm/xterm@5.5.0/lib/xterm.min.js"></script>
<script src="https://cdn.jsdelivr.net/npm/@xterm/addon-fit@0.10.0/lib/addon-fit.min.js"></script>
<script src="https://cdn.jsdelivr.net/npm/@xterm/addon-webgl@0.18.0/lib/addon-webgl.min.js"></script>
<script>
(function () {
  if (!window.Terminal || !window.FitAddon) {
    document.getElementById("term").style.display = "none";
    document.getElementById("status").style.display = "none";
    document.getElementById("fallback").style.display = "block";
    return;
  }
  var isPhone = Math.min(screen.width || 9999, window.innerWidth) < 640;
  var bar = document.getElementById("bar");
  if (isPhone) {
    bar.style.display = "flex";
    document.getElementById("term").style.bottom = "calc(56px + env(safe-area-inset-bottom))";
  }
  var term = new Terminal({
    rows: 24, cols: 80,
    fontSize: isPhone ? 12 : 14,
    lineHeight: 1.2,
    fontWeight: "400",
    fontWeightBold: "700",
    fontFamily: '"JetBrains Mono", ui-monospace, "SF Mono", "Cascadia Mono", "Fira Code", Menlo, Consolas, "DejaVu Sans Mono", monospace',
    theme: { background: "#0d1117", foreground: "#e6e8ef" },
    cursorBlink: true,
    scrollback: 5000,
  });
  var fit = new FitAddon.FitAddon();
  term.loadAddon(fit);
  term.open(document.getElementById("term"));
  try {
    var webgl = new WebglAddon.WebglAddon();
    // Phones lose the WebGL context on tab switch; without this the screen
    // freezes garbled until a manual reload. Disposing makes xterm fall
    // back to the canvas renderer and keep painting.
    webgl.onContextLoss(function () {
      try { webgl.dispose(); } catch (e) {}
    });
    term.loadAddon(webgl);
  } catch (e) {}

  var status = document.getElementById("status");
  function showStatus(text) { status.textContent = text; status.style.display = text ? "block" : "none"; }

  var socket = null;
  var wanted = { rows: 0, cols: 0 };
  var retries = 0;
  var reconnectTimer = null;

  function sendRaw(data) {
    if (socket && socket.readyState === WebSocket.OPEN) socket.send(data);
  }

  // Mobile key bar: touch keyboards have no arrows, Esc, Tab or Ctrl.
  // pointerdown + preventDefault keeps the soft keyboard open.
  var ctrlArmed = false;
  var ctrlBtn = null;
  [
    ["esc", "\\x1b"], ["tab", "\\t"],
    ["\\u2191", "\\x1b[A"], ["\\u2193", "\\x1b[B"], ["\\u2190", "\\x1b[D"], ["\\u2192", "\\x1b[C"],
    ["home", "\\x1b[H"], ["end", "\\x1b[F"],
    ["pgup", "\\x1b[5~"], ["pgdn", "\\x1b[6~"],
    ["^C", "\\x03"], ["ctrl", null],
  ].forEach(function (b) {
    var el = document.createElement("button");
    el.textContent = b[0];
    el.addEventListener("pointerdown", function (e) {
      e.preventDefault();
      if (b[1] === null) {
        ctrlArmed = !ctrlArmed;
        el.classList.toggle("armed", ctrlArmed);
        return;
      }
      sendRaw(b[1]);
    });
    bar.appendChild(el);
    if (b[0] === "ctrl") ctrlBtn = el;
  });

  function fitNow() {
    try { fit.fit(); } catch (e) { return; }
    var s = { rows: term.rows, cols: term.cols };
    if (s.rows === wanted.rows && s.cols === wanted.cols) return;
    wanted = s;
    if (socket && socket.readyState === WebSocket.OPEN) {
      socket.send(JSON.stringify({ resize: [s.rows, s.cols] }));
    }
  }
  var fitTimer = null;
  function scheduleFit() {
    if (fitTimer) return;
    fitTimer = setTimeout(function () { fitTimer = null; fitNow(); }, 250);
  }

  function connect() {
    showStatus(retries ? "reconnecting…" : "connecting…");
    var proto = location.protocol === "https:" ? "wss://" : "ws://";
    var query = location.search;
    if (!/[?&]rows=/.test(query)) {
      query += (query.indexOf("?") === -1 ? "?" : "&") + "rows=" + wanted.rows + "&cols=" + wanted.cols;
    }
    socket = new WebSocket(proto + location.host + "/ws" + query);
    socket.binaryType = "arraybuffer";
    var decoder = new TextDecoder("utf-8");
    socket.onopen = function () {
      retries = 0;
      showStatus("");
      // Rebuild terminal state, then the server replays recent output and
      // wiggles the PTY size so the TUI repaints the full screen.
      term.reset();
      fitNow();
      term.focus();
    };
    socket.onmessage = function (event) {
      var text = typeof event.data === "string"
        ? event.data
        : decoder.decode(new Uint8Array(event.data), { stream: true });
      term.write(text);
    };
    socket.onclose = function () {
      showStatus("reconnecting…");
      if (reconnectTimer) return;
      var delay = Math.min(5000, 500 * Math.pow(2, retries));
      retries += 1;
      reconnectTimer = setTimeout(function () { reconnectTimer = null; connect(); }, delay);
    };
  }

  window.addEventListener("resize", scheduleFit);
  if (window.visualViewport) window.visualViewport.addEventListener("resize", scheduleFit);
  document.getElementById("term").addEventListener("touchend", function () { term.focus(); });

  term.onData(function (data) {
    if (ctrlArmed && data.length === 1) {
      var code = data.toUpperCase().charCodeAt(0);
      if (code >= 64 && code <= 95) {
        sendRaw(String.fromCharCode(code & 31));
        ctrlArmed = false;
        if (ctrlBtn) ctrlBtn.classList.remove("armed");
        return;
      }
    }
    sendRaw(data);
  });

  fitNow();
  connect();
})();
</script>
</body>
</html>`
  return new Response(html, { headers: { "content-type": "text/html; charset=utf-8" } })
}

function authorized(url: URL): boolean {
  return url.searchParams.get("token") === TOKEN
}

let server: ReturnType<typeof Bun.serve>
try {
  server = Bun.serve({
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
      const data: UpgradeData = { id: nextClientId++, url: request.url }
      const upgrade = (server.upgrade as (req: Request, opts?: { data?: unknown }) => boolean).bind(server)
      const ok = upgrade(request, { data })
      return ok ? undefined : new Response("upgrade failed\n", { status: 500 })
    }
    if (url.pathname === "/") return page()
    return new Response("not found\n", { status: 404 })
  },
  websocket: {
    data: {} as UpgradeData,
    open(ws) {
      const data = ws.data
      const url = new URL(data.url)
      if (active && active.client && active.clientId !== data.id) {
        // Last client wins: a fresh browser takes over from the previous one.
        const stale = active.client
        active.client = null
        try {
          stale.close()
        } catch {}
      }
      if (active) {
        attachClient(active, ws, data.id)
        // Force a SIGWINCH wiggle so the TUI fully repaints over the replay.
        const url = new URL(data.url)
        const qRows = url.searchParams.get("rows")
        const qCols = url.searchParams.get("cols")
        if (qRows !== null && qCols !== null) {
          const size = clampSize(qRows, qCols)
          requestSize(active, size.rows, size.cols, true)
        } else {
          requestSize(active, active.rows, active.cols, true)
        }
        console.log("[trine web] client attached — session resumed")
        return
      }
      const size = clampSize(url.searchParams.get("rows"), url.searchParams.get("cols"))
      active = spawnSession(size.rows, size.cols)
      attachClient(active, ws, data.id)
      console.log(
        `[trine web] client connected — session started (workspace: ${WORKSPACE}, ${size.cols}x${size.rows})`,
      )
    },
    message(ws, message) {
      if (!active) return
      const data = ws.data
      if (active.clientId !== data.id) return // stale client from a previous connection
      if (typeof message === "string") {
        const size = parseSizeRequest(message)
        if (size) {
          requestSize(active, size.rows, size.cols)
          return
        }
        const payload = new TextEncoder().encode(message)
        try {
          active.proc.stdin?.write(payload)
        } catch {}
        return
      }
      try {
        active.proc.stdin?.write(message)
      } catch {}
    },
    close(ws) {
      if (!active) return
      const data = ws.data
      // Only the currently attached client's socket controls the session:
      // a reload's stale close event must not kill the fresh session.
      if (active.clientId === data.id) {
        detachClient(active)
        console.log("[trine web] client left — session kept warm for reconnect")
      }
    },
  },
})
} catch (error) {
  console.error(
    `[trine web] failed to start: port ${PORT} is already in use (or interface ${BIND} unavailable).\n` +
      `  Another trine web is probably still running — stop it, e.g.:\n` +
      `    pkill -f "trine web"\n` +
      `  or pick another port: trine web --port $((PORT + 1))`,
  )
  process.exit(1)
}

const lanIps = lanAddresses()
const lines = [
  `[trine web] listening on http://${BIND === "0.0.0.0" ? "127.0.0.1" : BIND}:${PORT}/?token=${TOKEN}`,
  `[trine web] workspace: ${WORKSPACE} · terminal fits the client screen (resize supported)`,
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
