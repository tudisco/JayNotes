#!/usr/bin/env bash
# Remove a JayNotes install placed by install.sh.
#
#   ./uninstall.sh          from /usr/local  (uses sudo)
#   ./uninstall.sh --user   from ~/.local
#
# Removes only the binary, icons and desktop entry. Your notes, vault settings
# and search indexes are untouched -- see the note at the bottom of the output.
set -euo pipefail

APP_ID="jaynotes"
say()  { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
die()  { printf '\033[1;31m==> ERROR:\033[0m %s\n' "$*" >&2; exit 1; }

MODE=system
while (( $# )); do
  case "$1" in
    --user)   MODE=user ;;
    --system) MODE=system ;;
    -h|--help) sed -n '2,9p' "${BASH_SOURCE[0]}" | sed 's/^# \?//'; exit 0 ;;
    *) die "unknown option: $1 (try --help)" ;;
  esac
  shift
done

if [[ $MODE == user ]]; then
  PREFIX="${PREFIX:-$HOME/.local}"; SUDO=()
else
  PREFIX="${PREFIX:-/usr/local}"
  if [[ $EUID -eq 0 ]]; then SUDO=(); else SUDO=(sudo); fi
fi

APPDIR="$PREFIX/share/applications"
ICONROOT="$PREFIX/share/icons/hicolor"
LIBDIR="$PREFIX/lib/$APP_ID"

say "removing JayNotes from $PREFIX"
"${SUDO[@]}" rm -fv "$PREFIX/bin/$APP_ID" "$APPDIR/$APP_ID.desktop"
"${SUDO[@]}" rm -rfv "$LIBDIR"
for size in 32x32 64x64 128x128 256x256 512x512; do
  "${SUDO[@]}" rm -f "$ICONROOT/$size/apps/$APP_ID.png"
done

command -v update-desktop-database >/dev/null && "${SUDO[@]}" update-desktop-database -q "$APPDIR" || true
command -v gtk-update-icon-cache   >/dev/null && "${SUDO[@]}" gtk-update-icon-cache -q -t -f "$ICONROOT" || true

say "done."
say "User data was NOT removed. To also wipe it:"
say "  rm -rf ~/.local/share/biz.tudisco.jaynotes ~/.config/biz.tudisco.jaynotes"
