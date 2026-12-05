#!/usr/bin/env bash
set -euo pipefail

REPOSITORY="wilsonborba/cortex_cli"
INSTALL_DIR="${CORTEX_INSTALL_DIR:-}"
VERSION=""
DRY_RUN=0
DEFAULT_INSTALL=0
ELEVATE=0

usage() {
  cat <<'EOF'
Usage: install.sh --version VERSION [--install-dir DIR] [--dry-run]

Downloads one versioned Cortex CLI release, verifies its SHA-256 checksum,
and installs the executable into a standard directory already on PATH.
It does not edit shell profiles. A system directory can require sudo.
Supported targets are Linux, macOS and native Termux on x86_64 and arm64.

Options:
  --version VERSION     Required release version, with or without a leading v
  --install-dir DIR     Explicit destination (automatic PATH selection otherwise)
  --dry-run             Print planned URLs and destination without network or writes
  -h, --help            Show this help
EOF
}

while (($#)); do
  case "$1" in
    --version)
      (($# >= 2)) || { echo "--version needs a value." >&2; exit 2; }
      VERSION="$2"
      shift 2
      ;;
    --install-dir)
      (($# >= 2)) || { echo "--install-dir needs a value." >&2; exit 2; }
      INSTALL_DIR="$2"
      shift 2
      ;;
    --dry-run)
      DRY_RUN=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

if [[ ! "$VERSION" =~ ^v?[0-9]+\.[0-9]+\.[0-9]+([.-][0-9A-Za-z.-]+)?$ ]]; then
  echo "Provide an explicit semantic version, for example 0.1.0." >&2
  exit 2
fi
VERSION="${VERSION#v}"

PLATFORM="$(uname -s)"
ARCH="$(uname -m)"
IS_TERMUX=0
if [[ "$PLATFORM" == Linux && "$(uname -o 2>/dev/null || true)" == Android ]]; then
  case "${PREFIX:-}" in
    /data/data/com.termux/files/usr|/data/user/[0-9]*/com.termux/files/usr) IS_TERMUX=1 ;;
    *) echo "Native Android CLI installation requires the Termux environment." >&2; exit 2 ;;
  esac
  case "$ARCH" in
    aarch64|arm64) TARGET="aarch64-linux-android" ;;
    x86_64|amd64) TARGET="x86_64-linux-android" ;;
    *) echo "Termux packages support arm64 and x86_64." >&2; exit 2 ;;
  esac
else
case "$PLATFORM:$ARCH" in
  Linux:x86_64|Linux:amd64) TARGET="x86_64-unknown-linux-gnu" ;;
  Linux:aarch64|Linux:arm64) TARGET="aarch64-unknown-linux-gnu" ;;
  Darwin:x86_64|Darwin:amd64) TARGET="x86_64-apple-darwin" ;;
  Darwin:arm64|Darwin:aarch64) TARGET="aarch64-apple-darwin" ;;
  *) echo "This release installer supports Linux and macOS on x86_64 and arm64." >&2; exit 2 ;;
esac
fi

# A piped installer cannot change its parent shell's PATH. Select an existing
# PATH entry instead, and never write to unrelated toolchain or virtualenv bins.
on_path() {
  local entry
  local entries=()
  IFS=: read -r -a entries <<< "${PATH:-}"
  for entry in "${entries[@]}"; do
    [[ "${entry%/}" == "${1%/}" ]] && return 0
  done
  return 1
}

can_write_directory() {
  local parent="$1"
  while [[ ! -e "$parent" ]]; do parent="$(dirname "$parent")"; done
  [[ -d "$parent" && -w "$parent" && -x "$parent" ]]
}

if [[ -z "$INSTALL_DIR" ]]; then
  DEFAULT_INSTALL=1
  if ((IS_TERMUX)); then
    INSTALL_DIR="$PREFIX/bin"
    on_path "$INSTALL_DIR" || { echo 'Termux PREFIX/bin must be on PATH.' >&2; exit 1; }
    existing="$(type -P cortex || true)"
    if [[ -n "$existing" && "$existing" != "$INSTALL_DIR/cortex" ]]; then
      echo 'An earlier cortex command shadows the native Termux destination. Remove that old command from PATH, then retry.' >&2
      exit 1
    fi
  else
    candidates=("${HOME:?HOME must be set}/.local/bin" "$HOME/bin" "$HOME/.cargo/bin" /usr/local/bin /opt/homebrew/bin)
    # Update an existing standard installation before choosing another location.
    existing="$(type -P cortex || true)"
    if [[ -n "$existing" ]]; then
      existing_dir="$(dirname "$existing")"
      for candidate in "${candidates[@]}"; do
        if [[ "$candidate" == "$existing_dir" ]]; then INSTALL_DIR="$candidate"; break; fi
      done
      [[ -n "$INSTALL_DIR" ]] || {
        echo 'An existing cortex command is outside the standard installation directories. Use --install-dir to update it explicitly.' >&2
        exit 1
      }
    else
      for candidate in "${candidates[@]}"; do
        if on_path "$candidate" && can_write_directory "$candidate"; then INSTALL_DIR="$candidate"; break; fi
      done
      if [[ -z "$INSTALL_DIR" ]] && on_path /usr/local/bin; then INSTALL_DIR=/usr/local/bin; fi
    fi
    [[ -n "$INSTALL_DIR" ]] || {
      echo 'No standard command directory is on PATH. Add a user bin directory to PATH or use --install-dir explicitly.' >&2
      exit 1
    }
  fi
fi

if [[ "$INSTALL_DIR" != /* ]]; then
  echo "--install-dir must be an absolute path." >&2
  exit 2
fi
if [[ -d "$INSTALL_DIR/cortex" ]]; then
  echo 'The Cortex destination is a directory. No files were replaced.' >&2
  exit 1
fi
if ((!DRY_RUN)) && ! can_write_directory "$INSTALL_DIR"; then
  if ((DEFAULT_INSTALL)) && [[ "$INSTALL_DIR" == /usr/local/bin ]] && command -v sudo >/dev/null 2>&1; then
    ELEVATE=1
  else
    echo "Installation directory is not writable: $INSTALL_DIR" >&2
    exit 1
  fi
fi

ASSET="cortex-v${VERSION}-${TARGET}.tar.gz"
BASE_URL="https://github.com/${REPOSITORY}/releases/download/v${VERSION}"
ARCHIVE_URL="${BASE_URL}/${ASSET}"
CHECKSUMS_URL="${BASE_URL}/SHA256SUMS"

if ((DRY_RUN)); then
  printf 'Version: v%s\nTarget: %s\nArchive: %s\nChecksums: %s\nInstall: %s/cortex\n' \
    "$VERSION" "$TARGET" "$ARCHIVE_URL" "$CHECKSUMS_URL" "$INSTALL_DIR"
  printf 'No network requests or filesystem changes were made.\n'
  exit 0
fi

if command -v curl >/dev/null 2>&1; then
  download() { curl --fail --location --silent --show-error "$1" --output "$2"; }
elif command -v wget >/dev/null 2>&1; then
  download() { wget --quiet "$1" --output-document="$2"; }
else
  echo "curl or wget is required." >&2
  exit 1
fi

if command -v sha256sum >/dev/null 2>&1; then
  hash_file() { sha256sum "$1" | awk '{print $1}'; }
elif command -v shasum >/dev/null 2>&1; then
  hash_file() { shasum -a 256 "$1" | awk '{print $1}'; }
else
  echo "sha256sum or shasum is required to verify the release." >&2
  exit 1
fi

TEMP_DIR="$(mktemp -d)"
STAGED_INSTALL=""
cleanup() {
  if [[ -n "$STAGED_INSTALL" ]]; then
    privileged rm -f "$STAGED_INSTALL"
  fi
  rm -rf "$TEMP_DIR"
}
trap cleanup EXIT
privileged() {
  if ((ELEVATE)); then sudo -- "$@"; else "$@"; fi
}
download "$ARCHIVE_URL" "$TEMP_DIR/$ASSET"
download "$CHECKSUMS_URL" "$TEMP_DIR/SHA256SUMS"

EXPECTED="$(awk -v name="$ASSET" '$2 == name { print $1; count++ } END { if (count != 1) exit 1 }' "$TEMP_DIR/SHA256SUMS")" || {
  echo "The release checksum manifest has no unique entry for $ASSET." >&2
  exit 1
}
if [[ ! "$EXPECTED" =~ ^[[:xdigit:]]{64}$ ]] || [[ "$(hash_file "$TEMP_DIR/$ASSET")" != "$EXPECTED" ]]; then
  echo "The release archive failed SHA-256 verification." >&2
  exit 1
fi

MEMBERS="$(tar -tzf "$TEMP_DIR/$ASSET")"
if [[ "$MEMBERS" != cortex ]]; then
  echo "The release archive must contain only the cortex executable." >&2
  exit 1
fi
DETAILS="$(tar -tvzf "$TEMP_DIR/$ASSET")"
if [[ "${DETAILS:0:1}" != "-" ]]; then
  echo "The release archive member must be a regular file." >&2
  exit 1
fi
tar -xzf "$TEMP_DIR/$ASSET" -C "$TEMP_DIR"
if [[ -L "$TEMP_DIR/cortex" || ! -f "$TEMP_DIR/cortex" || ! -x "$TEMP_DIR/cortex" ]]; then
  echo "The release archive member must be an executable regular file." >&2
  exit 1
fi
# Check the actual ABI and runtime dependencies before replacing an older CLI.
if ! actual_version="$("$TEMP_DIR/cortex" --version)" || [[ "$actual_version" != "Cortex $VERSION" ]]; then
  echo "The downloaded Cortex executable cannot run here or has the wrong version. The previous installation was not changed." >&2
  exit 1
fi
if ((ELEVATE)); then
  echo 'Installing in /usr/local/bin so cortex is available now. sudo may request your password.'
  sudo -v
fi
privileged mkdir -p "$INSTALL_DIR"
STAGED_INSTALL="$(privileged mktemp "$INSTALL_DIR/.cortex.new.XXXXXX")"
privileged install -m 0755 "$TEMP_DIR/cortex" "$STAGED_INSTALL"
if ! actual_version="$("$STAGED_INSTALL" --version)" || [[ "$actual_version" != "Cortex $VERSION" ]]; then
  echo 'Cortex could not run from the installation directory. The previous installation was not changed.' >&2
  exit 1
fi
[[ ! -d "$INSTALL_DIR/cortex" ]] || { echo 'The Cortex destination became a directory.' >&2; exit 1; }
privileged mv -f "$STAGED_INSTALL" "$INSTALL_DIR/cortex"
STAGED_INSTALL=""

echo "Installed Cortex v${VERSION} to ${INSTALL_DIR}/cortex."
if ((DEFAULT_INSTALL)); then
  echo 'Ready. Run: cortex'
else
  printf 'Run: %q\n' "$INSTALL_DIR/cortex"
fi
if [[ "$TARGET" == *linux-gnu ]]; then
  echo "Linux may require the system D-Bus runtime library for Secret Service keyring access."
fi
