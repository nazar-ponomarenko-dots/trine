#!/usr/bin/env bash
# trine installer.
#
#   curl -fsSL https://raw.githubusercontent.com/nazar-ponomarenko-dots/trine/main/install.sh | bash
#
# Works in two ways:
#   - inside a git checkout (or via ./trine.sh / ./scripts/install.sh): builds
#     the local source;
#   - piped from curl: downloads a release asset `trine-<target>.tar.gz` when
#     one exists, otherwise downloads the source archive and builds it with
#     Cargo (Rust 1.95+).
#
# Environment:
#   TRINE_PREFIX (or PREFIX)        install prefix, default $HOME/.local
#   TRINE_VERSION                   release tag to install (default: latest)
#   TRINE_REF                       source branch/tag for source builds (default: main)
#   TRINE_REPO                      GitHub repo slug (default: nazar-ponomarenko-dots/trine)
#   TRINE_FROM_SOURCE=1             skip release assets and build from source
#   TRINE_NO_DEFAULT_FEATURES=1     build without `memory` (no C compiler/SQLite)
#   TRINE_RUN_TESTS=1               run `cargo test` before installing from source
#   TRINE_NO_RC=1 (or NO_RC=1)      do not modify shell rc files
#
# Flags: --version X --ref X --prefix DIR --from-source --no-default-features
#        --run-tests --no-rc --help

set -euo pipefail

REPO="${TRINE_REPO:-nazar-ponomarenko-dots/trine}"
VERSION="${TRINE_VERSION:-}"
REF="${TRINE_REF:-main}"
PREFIX="${TRINE_PREFIX:-${PREFIX:-$HOME/.local}}"
NO_RC="${TRINE_NO_RC:-${NO_RC:-0}}"
RUN_TESTS="${TRINE_RUN_TESTS:-0}"
FROM_SOURCE="${TRINE_FROM_SOURCE:-0}"
NO_DEFAULT_FEATURES="${TRINE_NO_DEFAULT_FEATURES:-0}"
LOCAL_FLAG=0

usage() {
  sed -n '2,22p' "$0" 2>/dev/null || cat <<'USAGE'
Usage: install.sh [--version TAG] [--ref REF] [--prefix DIR] [--from-source]
                  [--no-default-features] [--run-tests] [--no-rc] [--help]
USAGE
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --version)
      VERSION="${2:-}"
      [ -n "$VERSION" ] || { echo "[error] --version needs a value" >&2; exit 1; }
      shift 2
      ;;
    --ref)
      REF="${2:-}"
      [ -n "$REF" ] || { echo "[error] --ref needs a value" >&2; exit 1; }
      shift 2
      ;;
    --prefix)
      PREFIX="${2:-}"
      [ -n "$PREFIX" ] || { echo "[error] --prefix needs a directory" >&2; exit 1; }
      shift 2
      ;;
    --from-source) FROM_SOURCE=1; shift ;;
    --no-default-features) NO_DEFAULT_FEATURES=1; shift ;;
    --run-tests) RUN_TESTS=1; shift ;;
    --no-rc) NO_RC=1; shift ;;
    --local) LOCAL_FLAG=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "[error] unknown argument: $1 (try --help)" >&2; exit 1 ;;
  esac
done

log() { printf '==> %s\n' "$*"; }
warn() { printf '[warn] %s\n' "$*" >&2; }
die() { printf '[error] %s\n' "$*" >&2; exit 1; }

have() { command -v "$1" >/dev/null 2>&1; }

fetch() {
  local url="$1" out="$2"
  if have curl; then
    curl -fsSL --retry 3 --connect-timeout 15 "$url" -o "$out"
  elif have wget; then
    wget -qO "$out" "$url"
  else
    die "need curl or wget to download $url"
  fi
}

fetch_optional() {
  local url="$1" out="$2"
  if have curl; then
    curl -fsSL --connect-timeout 10 "$url" -o "$out" 2>/dev/null
  elif have wget; then
    wget -qO "$out" "$url" 2>/dev/null
  else
    return 1
  fi
}

detect_target() {
  local os arch
  os="$(uname -s 2>/dev/null || true)"
  arch="$(uname -m 2>/dev/null || true)"
  case "$os" in
    Linux) os="unknown-linux-gnu" ;;
    Darwin) os="apple-darwin" ;;
    *) die "unsupported operating system: ${os:-unknown} (fx runs on Linux and macOS)" ;;
  esac
  case "$arch" in
    x86_64|amd64) arch="x86_64" ;;
    arm64|aarch64) arch="aarch64" ;;
    *) die "unsupported architecture: ${arch:-unknown} (x86_64 and aarch64 are supported)" ;;
  esac
  printf '%s-%s' "$arch" "$os"
}

sha256_of() {
  if have sha256sum; then
    sha256sum "$1" | awk '{print $1}'
  elif have shasum; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    return 1
  fi
}

# Find the source checkout when this script is run from the repository.
script_path="${BASH_SOURCE[0]:-}"
local_source=""
if [ "$LOCAL_FLAG" = 1 ] || [ -n "$script_path" ] && [ -f "$script_path" ]; then
  if [ -n "$script_path" ] && [ -f "$script_path" ]; then
    script_dir="$(CDPATH='' cd -- "$(dirname -- "$script_path")" && pwd)"
    if [ -f "$script_dir/Cargo.toml" ] && [ -f "$script_dir/src/main.rs" ]; then
      local_source="$script_dir"
    fi
  fi
fi

work_dir="$(mktemp -d "${TMPDIR:-/tmp}/trine-install.XXXXXX")"
cleanup() { rm -rf "$work_dir"; }
trap cleanup EXIT INT TERM

TARGET="$(detect_target)"
BIN=""
SOURCE_DIR=""

if [ -z "$local_source" ] && [ "$FROM_SOURCE" != 1 ]; then
  release_file="$work_dir/trine-$TARGET.tar.gz"
  if [ -n "$VERSION" ]; then
    release_url="https://github.com/$REPO/releases/download/$VERSION/trine-$TARGET.tar.gz"
  else
    release_url="https://github.com/$REPO/releases/latest/download/trine-$TARGET.tar.gz"
  fi
  log "trying release asset $release_url"
  if fetch "$release_url" "$release_file" 2>/dev/null; then
    if fetch_optional "$release_url.sha256" "$release_file.sha256"; then
      expected="$(awk '{print $1}' "$release_file.sha256" | head -1)"
      actual="$(sha256_of "$release_file" || true)"
      if [ -n "$expected" ] && [ -n "$actual" ] && [ "$expected" != "$actual" ]; then
        die "checksum mismatch for $release_url"
      fi
    fi
    mkdir -p "$work_dir/release"
    if tar -xzf "$release_file" -C "$work_dir/release" 2>/dev/null; then
      BIN="$(find "$work_dir/release" -maxdepth 4 -type f -name trine 2>/dev/null | head -1)"
    fi
    if [ -n "$BIN" ] && [ -x "$BIN" ]; then
      log "downloaded release binary for $TARGET"
    else
      warn "release asset was not a usable trine archive; falling back to source"
      BIN=""
    fi
  else
    log "no release asset for $TARGET; building from source"
  fi
fi

if [ -z "$BIN" ]; then
  if ! have cargo; then
    die "cargo not found — install Rust 1.95+ first: curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh, then reopen your shell"
  fi
  rustc_version="$(rustc --version 2>/dev/null || true)"
  if [ -n "$rustc_version" ]; then
    rust_minor="$(printf '%s\n' "$rustc_version" | sed -n 's/^rustc 1\.\([0-9][0-9]*\).*/\1/p')"
    if [ -n "$rust_minor" ] && [ "$rust_minor" -lt 95 ]; then
      die "Rust 1.95+ is required (found: $rustc_version). Update with: rustup update stable"
    fi
  fi

  if [ -n "$local_source" ]; then
    SOURCE_DIR="$local_source"
    log "building local checkout $SOURCE_DIR"
  else
    SOURCE_DIR="$work_dir/src"
    mkdir -p "$SOURCE_DIR"
    log "downloading source $REF from github.com/$REPO"
    source_archive="$work_dir/source.tar.gz"
    fetch "https://github.com/$REPO/archive/$REF.tar.gz" "$source_archive" || \
      die "cannot download source archive for ref '$REF'"
    tar -xzf "$source_archive" -C "$SOURCE_DIR" --strip-components=1 || \
      die "cannot extract source archive"
  fi

  # Source archives have no .git: resolve the commit from the GitHub API so
  # `trine --version` and the startup update check still know this build.
  if [ -z "$local_source" ] && [ -z "${TRINE_GIT_COMMIT:-}" ]; then
    commit_file="$work_dir/commit.json"
    if fetch_optional "https://api.github.com/repos/$REPO/commits/$REF" "$commit_file"; then
      sha="$(grep -o '"sha"[[:space:]]*:[[:space:]]*"[0-9a-f]\{40\}"' "$commit_file" 2>/dev/null | head -1 | sed 's/.*"\([0-9a-f]\{40\}\)"/\1/')"
      date="$(grep -o '"date"[[:space:]]*:[[:space:]]*"[^"]*"' "$commit_file" 2>/dev/null | head -1 | sed 's/.*"\([^"]*\)"/\1/')"
      if [ -n "$sha" ]; then
        TRINE_GIT_COMMIT="${sha:0:7}"
        TRINE_GIT_COMMIT_FULL="$sha"
        [ -n "$date" ] && TRINE_GIT_COMMIT_DATE="$date"
        export TRINE_GIT_COMMIT TRINE_GIT_COMMIT_FULL TRINE_GIT_COMMIT_DATE
      fi
    fi
  fi

  build_args=(build --release --locked)
  test_args=(test --locked)
  if [ "$NO_DEFAULT_FEATURES" = 1 ]; then
    build_args+=(--no-default-features)
    test_args+=(--no-default-features)
  fi
  if [ "$RUN_TESTS" = 1 ]; then
    log "running cargo test"
    (cd "$SOURCE_DIR" && cargo "${test_args[@]}")
  fi
  log "building release binary"
  (cd "$SOURCE_DIR" && cargo "${build_args[@]}")
  target_dir="${CARGO_TARGET_DIR:-$SOURCE_DIR/target}"
  BIN="$target_dir/release/trine"
  [ -x "$BIN" ] || die "build finished but binary not found at $BIN"
fi

BIN_DIR="$PREFIX/bin"
log "installing trine to $BIN_DIR/trine"
install_bin() {
  local tmp="$BIN_DIR/.trine.install.$$"
  if mkdir -p "$BIN_DIR" 2>/dev/null \
    && install -m 0755 "$BIN" "$tmp" 2>/dev/null \
    && mv -f "$tmp" "$BIN_DIR/trine" 2>/dev/null; then
    return 0
  fi
  rm -f "$tmp" 2>/dev/null || true
  if have sudo; then
    sudo install -d "$BIN_DIR"
    sudo install -m 0755 "$BIN" "$BIN_DIR/.trine.install.$$"
    sudo mv -f "$BIN_DIR/.trine.install.$$" "$BIN_DIR/trine"
    return 0
  fi
  die "cannot write to $BIN_DIR (set TRINE_PREFIX to a writable directory)"
}
install_bin

# Warn when another trine earlier in PATH would shadow the fresh install.
shadow=""
IFS=':' read -ra _path_dirs <<< "${PATH:-}"
for _dir in "${_path_dirs[@]}"; do
  [ -z "$_dir" ] && continue
  [ "$_dir" = "$BIN_DIR" ] && break
  if [ -e "$_dir/trine" ]; then
    if [ -e "$BIN_DIR/trine" ] && [ "$_dir/trine" -ef "$BIN_DIR/trine" ]; then
      break
    fi
    case " $shadow " in
      *" $_dir/trine "*) ;;
      *) shadow="$shadow $_dir/trine" ;;
    esac
  fi
done
if [ -n "$shadow" ]; then
  warn "other trine found in PATH before $BIN_DIR; your shell may run the old one:"
  for _s in $shadow; do
    printf '       %s\n' "$_s" >&2
  done
  printf '       remove them or reorder PATH, then run: hash -r\n' >&2
fi

case ":${PATH:-}:" in
  *":$BIN_DIR:"*)
    path_ready=1
    ;;
  *)
    path_ready=0
    if [ "$NO_RC" != 1 ] && [ -n "${HOME:-}" ]; then
      marker="# trine command (added by installer)"
      line="export PATH=\"$BIN_DIR:\$PATH\""
      for rc in "$HOME/.bashrc" "$HOME/.zshrc" "$HOME/.profile"; do
        [ -f "$rc" ] || continue
        if ! grep -qF "$marker" "$rc"; then
          printf '\n%s\n%s\n' "$marker" "$line" >> "$rc"
          log "PATH updated in $rc"
        fi
      done
    fi
    ;;
esac

log "done: $BIN_DIR/trine"
"$BIN_DIR/trine" --version 2>/dev/null || true
if [ "$path_ready" = 0 ]; then
  printf '\nAdd trine to PATH for this shell:\n  export PATH="%s:$PATH"\n' "$BIN_DIR"
fi
