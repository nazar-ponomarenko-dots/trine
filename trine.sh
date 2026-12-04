#!/usr/bin/env bash
# Build trine in release mode and make the `trine` command available in PATH.
#
#   ./trine.sh                 build + install to ~/.local/bin (+ PATH setup)
#   PREFIX=/usr ./trine.sh     install elsewhere (bin -> $PREFIX/bin)
#   NO_RC=1 ./trine.sh         do not touch shell rc files
#
# Idempotent: safe to re-run after pulling new code.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PREFIX="${PREFIX:-$HOME/.local}"
BIN_DIR="$PREFIX/bin"
LIB_DIR="$PREFIX/lib/trine"

cd "$ROOT"

if ! command -v cargo >/dev/null 2>&1; then
  echo "[error] cargo not found — install Rust 1.95+ (https://rustup.rs)" >&2
  exit 1
fi

echo "==> cargo build --release"
cargo build --release

echo "==> installing binary to $LIB_DIR"
mkdir -p "$BIN_DIR" "$LIB_DIR"
install -m 0755 "$ROOT/target/release/trine" "$LIB_DIR/trine"

# OpenTUI frontend (optional, needs Bun at runtime).
if [ -f "$ROOT/tui/index.ts" ]; then
  echo "==> installing TUI frontend to $LIB_DIR/tui"
  rm -rf "$LIB_DIR/tui"
  mkdir -p "$LIB_DIR/tui"
  cp -a "$ROOT/tui/." "$LIB_DIR/tui/" 2>/dev/null || true
  if command -v bun >/dev/null 2>&1; then
    (cd "$LIB_DIR/tui" && bun install --silent) || echo "[warn] bun install failed — TUI may not start"
  else
    echo "[warn] bun not found — 'trine tui' will not work until you run: (cd $LIB_DIR/tui && bun install)"
  fi
fi

echo "==> creating launcher $BIN_DIR/trine"
mkdir -p "$BIN_DIR"
cat > "$BIN_DIR/trine" <<WRAPPER
#!/usr/bin/env bash
export TRINE_TUI_DIR="\${TRINE_TUI_DIR:-$LIB_DIR/tui}"
exec "$LIB_DIR/trine" "\$@"
WRAPPER
chmod 0755 "$BIN_DIR/trine"

# Detect stale trine copies in directories that come BEFORE $BIN_DIR in PATH:
# the shell would run those instead of the freshly installed binary.
shadow=""
IFS=':' read -ra _path_dirs <<< "$PATH"
for _dir in "${_path_dirs[@]}"; do
  [ -z "$_dir" ] && continue
  [ "$_dir" = "$BIN_DIR" ] && break
  if [ -e "$_dir/trine" ]; then
    if [ -e "$BIN_DIR/trine" ] && [ "$_dir/trine" -ef "$BIN_DIR/trine" ]; then
      break
    fi
    shadow="$shadow $_dir/trine"
  fi
done
if [ -n "$shadow" ]; then
  echo "[warn] other trine found in PATH before $BIN_DIR — your shell may run the OLD one:"
  for _s in $shadow; do
    echo "         $_s"
    if [ -f "$_s" ] && head -2 "$_s" | grep -q "^#!/usr/bin/env bash"; then
      _lib="$(sed -n 's|^exec "\(.*\)/trine".*|\1|p' "$_s" | head -1)"
      [ -n "$_lib" ] && echo "         (points to $_lib)"
    fi
  done
  echo "       remove them with sudo, then reopen the shell (or run 'hash -r' / 'rehash'):"
  echo "         sudo rm$shadow && sudo rm -rf /usr/local/lib/trine"
fi

case ":$PATH:" in
  *":$BIN_DIR:"*) ;;
  *)
    if [ "${NO_RC:-0}" != "1" ]; then
      marker="# trine command (added by trine.sh)"
      line="export PATH=\"$BIN_DIR:\$PATH\""
      for rc in "$HOME/.bashrc" "$HOME/.zshrc"; do
        if [ -f "$rc" ] && ! grep -qF "$marker" "$rc"; then
          printf '\n%s\n%s\n' "$marker" "$line" >> "$rc"
          echo "==> PATH updated in $rc"
        fi
      done
      if [ -f "$HOME/.profile" ] && ! grep -qF "$marker" "$HOME/.profile"; then
        printf '\n%s\n%s\n' "$marker" "$line" >> "$HOME/.profile"
        echo "==> PATH updated in $HOME/.profile"
      fi
      echo "[note] open a new shell or run: export PATH=\"$BIN_DIR:\$PATH\""
    else
      echo "[note] NO_RC=1 — add $BIN_DIR to PATH manually"
    fi
    ;;
esac

echo "==> done"
"$BIN_DIR/trine" --version 2>/dev/null || "$LIB_DIR/trine" --version || true
