#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

echo "==> cargo test"
cargo test

echo "==> cargo build --release"
cargo build --release

if command -v bun >/dev/null 2>&1; then
  echo "==> bun install (tui)"
  (cd "$ROOT/tui" && bun install)
else
  echo "==> bun not found; TUI frontend will be unavailable"
fi

PREFIX="${PREFIX:-/usr/local}"
LIBDIR="$PREFIX/lib/trine"
BINDIR="$PREFIX/bin"
TUIdir="$LIBDIR/tui"

echo "==> installing to $PREFIX"
sudo install -d "$LIBDIR" "$BINDIR" "$TUIdir"
sudo install -m 0755 "$ROOT/target/release/trine" "$LIBDIR/trine"
if [ -f "$ROOT/tui/index.ts" ]; then
  sudo rm -rf "$TUIdir"
  sudo install -d "$TUIdir"
  sudo cp -a "$ROOT/tui/." "$TUIdir/"
fi

sudo tee "$BINDIR/trine" >/dev/null <<WRAPPER
export TRINE_TUI_DIR="\${TRINE_TUI_DIR:-$TUIdir}"
exec "$LIBDIR/trine" "\$@"
WRAPPER
sudo chmod 0755 "$BINDIR/trine"

echo "==> done: $(command -v trine)"
"$BINDIR/trine" --version 2>/dev/null || true
