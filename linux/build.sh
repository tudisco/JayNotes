#!/usr/bin/env bash
# Build the JayNotes release binary on Arch Linux.
#
#   ./build.sh              release build, no bundler
#   ./build.sh --bundles deb   (or any other `tauri build` flags)
#
# Output: src-tauri/target/release/jaynotes
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

say()  { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33m==> WARNING:\033[0m %s\n' "$*" >&2; }
die()  { printf '\033[1;31m==> ERROR:\033[0m %s\n' "$*" >&2; exit 1; }

# --- toolchain -------------------------------------------------------------
for tool in cargo node npm; do
  command -v "$tool" >/dev/null || die "'$tool' not found. Install with: sudo pacman -S --needed rust nodejs npm"
done

# --- system libraries (Tauri v2 / webkitgtk) -------------------------------
missing=()
for pc in webkit2gtk-4.1 javascriptcoregtk-4.1 gtk+-3.0 libsoup-3.0 dbus-1; do
  pkg-config --exists "$pc" 2>/dev/null || missing+=("$pc")
done
if (( ${#missing[@]} )); then
  die "missing system libraries: ${missing[*]}
     Install with: sudo pacman -S --needed webkit2gtk-4.1 gtk3 libsoup3 base-devel pkgconf"
fi

# --- rclone-crypt path dependency ------------------------------------------
# provider-encrypted-files is a default feature and pulls in a sibling checkout.
crypt_path="$(sed -n 's/^rclone-crypt = { path = "\([^"]*\)".*/\1/p' src-tauri/Cargo.toml)"
if [[ -n "$crypt_path" ]]; then
  [[ "$crypt_path" = /* ]] || crypt_path="$REPO_ROOT/src-tauri/$crypt_path"
  if [[ ! -d "$crypt_path" ]]; then
    die "rclone-crypt path dependency not found at:
       $crypt_path
     Either check out RcloneCryptRustLib next to this repo, or build without
     that provider:  ./build.sh -- --no-default-features --features provider-encrypted-db,provider-tinylord"
  fi
fi

# --- node deps --------------------------------------------------------------
# node_modules synced from another machine will hold the wrong native binaries
# (esbuild / rollup / @tauri-apps/cli are all per-platform).
if [[ ! -x node_modules/@tauri-apps/cli-linux-x64-gnu/cli.linux-x64-gnu.node ]] \
   && [[ ! -d node_modules/@tauri-apps/cli-linux-x64-gnu ]]; then
  say "installing node dependencies for linux-x64 (npm ci)"
  npm ci
fi

# --- build ------------------------------------------------------------------
say "building JayNotes (release)"
if (( $# )); then
  npm run tauri build -- "$@"
else
  npm run tauri build -- --no-bundle
fi

bin="$REPO_ROOT/src-tauri/target/release/jaynotes"
[[ -x "$bin" ]] || die "build finished but $bin is missing"
say "built: $bin ($(du -h "$bin" | cut -f1))"
say "install it with: ./linux/install.sh        (system-wide, /usr/local)"
say "             or: ./linux/install.sh --user (per-user, ~/.local)"
