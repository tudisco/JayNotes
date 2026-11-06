#!/usr/bin/env bash
# Install JayNotes into the desktop environment (Arch Linux / any freedesktop DE).
#
#   ./install.sh            system-wide into /usr/local          (uses sudo)
#   ./install.sh --user     per-user into ~/.local               (no root)
#   PREFIX=/opt/jaynotes ./install.sh --system
#
# Installs what a launcher menu needs:
#   1. the real binary  -> $PREFIX/lib/jaynotes/jaynotes
#   2. a launcher shim  -> $PREFIX/bin/jaynotes      (sets the WebKit workaround)
#   3. hicolor icons    -> $PREFIX/share/icons/hicolor/<size>/apps/jaynotes.png
#   4. a desktop entry  -> $PREFIX/share/applications/jaynotes.desktop
# then refreshes the desktop + icon caches so the entry shows up immediately.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
HERE="$REPO_ROOT/linux"
BIN_SRC="$REPO_ROOT/src-tauri/target/release/jaynotes"
ICON_SRC="$REPO_ROOT/src-tauri/icons"
APP_ID="jaynotes"
# GTK sets the Wayland app_id / X11 WM_CLASS from the executable name, which is
# the shim -- verified with `hyprctl clients`. Must match or the taskbar shows a
# generic icon instead of ours.
WM_CLASS="jaynotes"

say()  { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33m==> WARNING:\033[0m %s\n' "$*" >&2; }
die()  { printf '\033[1;31m==> ERROR:\033[0m %s\n' "$*" >&2; exit 1; }

MODE=system
while (( $# )); do
  case "$1" in
    --user)   MODE=user ;;
    --system) MODE=system ;;
    -h|--help) sed -n '2,15p' "${BASH_SOURCE[0]}" | sed 's/^# \?//'; exit 0 ;;
    *) die "unknown option: $1 (try --help)" ;;
  esac
  shift
done

if [[ $MODE == user ]]; then
  PREFIX="${PREFIX:-$HOME/.local}"
  SUDO=()
else
  PREFIX="${PREFIX:-/usr/local}"
  if [[ $EUID -eq 0 ]]; then SUDO=(); else
    command -v sudo >/dev/null || die "sudo not found; re-run as root or use --user"
    SUDO=(sudo)
  fi
fi

BINDIR="$PREFIX/bin"
LIBDIR="$PREFIX/lib/$APP_ID"
APPDIR="$PREFIX/share/applications"
ICONROOT="$PREFIX/share/icons/hicolor"

[[ -x "$BIN_SRC" ]] || die "no release binary at $BIN_SRC
     Build it first:  ./linux/build.sh"

say "installing JayNotes into $PREFIX ($MODE)"

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

# 1. the real binary, out of $PATH so the shim owns the name
"${SUDO[@]}" install -Dm755 "$BIN_SRC" "$LIBDIR/$APP_ID"
say "binary  -> $LIBDIR/$APP_ID"

# 2. launcher shim
sed -e "s|@REALBIN@|$LIBDIR/$APP_ID|" "$HERE/$APP_ID.in" > "$tmp/$APP_ID"
"${SUDO[@]}" install -Dm755 "$tmp/$APP_ID" "$BINDIR/$APP_ID"
say "shim    -> $BINDIR/$APP_ID"

# 3. icons, mapped from Tauri's icon set onto hicolor sizes
declare -A ICONS=(
  [32x32]="32x32.png"
  [64x64]="64x64.png"
  [128x128]="128x128.png"
  [256x256]="128x128@2x.png"
  [512x512]="icon.png"
)
for size in "${!ICONS[@]}"; do
  src="$ICON_SRC/${ICONS[$size]}"
  [[ -f "$src" ]] || { warn "missing icon $src, skipping $size"; continue; }
  "${SUDO[@]}" install -Dm644 "$src" "$ICONROOT/$size/apps/$APP_ID.png"
done
say "icons   -> $ICONROOT/<size>/apps/$APP_ID.png"

# 4. desktop entry (absolute Exec, so it works even if $BINDIR is off the
#    session PATH -- a common trap with ~/.local/bin under display managers)
sed -e "s|@EXEC@|$BINDIR/$APP_ID|" -e "s|@WMCLASS@|$WM_CLASS|" \
    "$HERE/$APP_ID.desktop.in" > "$tmp/$APP_ID.desktop"
"${SUDO[@]}" install -Dm644 "$tmp/$APP_ID.desktop" "$APPDIR/$APP_ID.desktop"
say "entry   -> $APPDIR/$APP_ID.desktop"

# 5. refresh caches so the launcher picks it up without a re-login
if command -v update-desktop-database >/dev/null; then
  "${SUDO[@]}" update-desktop-database -q "$APPDIR" || true
fi
if command -v gtk-update-icon-cache >/dev/null; then
  "${SUDO[@]}" gtk-update-icon-cache -q -t -f "$ICONROOT" || true
fi
if command -v desktop-file-validate >/dev/null; then
  desktop-file-validate "$APPDIR/$APP_ID.desktop" || warn "desktop entry failed validation"
fi

say "done. Launch from your app menu, or run: $APP_ID"
if [[ $MODE == user && ":$PATH:" != *":$BINDIR:"* ]]; then
  warn "$BINDIR is not on your PATH; the menu entry still works (absolute Exec)."
fi
