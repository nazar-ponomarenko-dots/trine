#!/usr/bin/env bash
# Local checkout installer: build trine in release mode and install it to
# ~/.local/bin (updates PATH in shell rc files when needed).
#
#   ./trine.sh                 build + install to ~/.local/bin (+ PATH setup)
#   PREFIX=/usr ./trine.sh     install elsewhere (bin -> $PREFIX/bin)
#   NO_RC=1 ./trine.sh         do not touch shell rc files
#
# Idempotent: safe to re-run after pulling new code. Delegates to ./install.sh.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
exec "$ROOT/install.sh" --local "$@"
