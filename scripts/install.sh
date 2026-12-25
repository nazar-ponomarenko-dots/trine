#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

echo "==> cargo test"
cargo test

echo "==> cargo build --release"
cargo build --release

PREFIX="${PREFIX:-/usr/local}"
LIBDIR="$PREFIX/lib/trine"
BINDIR="$PREFIX/bin"

echo "==> installing to $PREFIX"
sudo install -d "$LIBDIR" "$BINDIR"
sudo install -m 0755 "$ROOT/target/release/trine" "$LIBDIR/trine"

sudo tee "$BINDIR/trine" >/dev/null <<WRAPPER
exec "$LIBDIR/trine" "\$@"
WRAPPER
sudo chmod 0755 "$BINDIR/trine"

echo "==> done: $(command -v trine)"
"$BINDIR/trine" --version 2>/dev/null || true
