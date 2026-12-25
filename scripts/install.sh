#!/usr/bin/env bash
# Developer installer: run tests, build release, install system-wide.
# Delegates to the root installer; PREFIX defaults to /usr/local.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PREFIX="${PREFIX:-/usr/local}"
exec "$ROOT/install.sh" --local --run-tests --prefix "$PREFIX" "$@"
