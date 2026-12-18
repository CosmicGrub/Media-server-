#!/usr/bin/env bash
# Installs a desktop icon for `lumen`, so it shows up in the application menu, can be opened with a
# double-click, pinned to a launcher/taskbar, and used as the "Open With" target for a video or audio
# file -- the file-manager side of what `main.rs`'s bare-path dispatch now accepts.
#
#   ./install-desktop-entry.sh              install for the current user only
#   ./install-desktop-entry.sh --uninstall  remove it again
#
# Per-user (~/.local/share/...), not system-wide: no root needed, and nothing to undo system-wide if
# this is run from an extracted release bundle rather than a real package. A real .deb/.rpm would
# install these same two files under /usr/share instead -- this script is the no-package path.

set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
APPS_DIR="$HOME/.local/share/applications"
ICON_DIR="$HOME/.local/share/icons/hicolor/256x256/apps"
DESKTOP_FILE="$APPS_DIR/lumen.desktop"
ICON_FILE="$ICON_DIR/lumen.png"

say() { printf '\033[36m%s\033[0m\n' "$*"; }

if [ "${1:-}" = "--uninstall" ]; then
    rm -f "$DESKTOP_FILE" "$ICON_FILE"
    command -v update-desktop-database >/dev/null && update-desktop-database "$APPS_DIR" 2>/dev/null || true
    say "removed $DESKTOP_FILE and $ICON_FILE"
    exit 0
fi

# Prefer a `lumen` already on PATH (e.g. installed by a package) over this bundle's own copy, so a
# shortcut created from an old, extracted release folder still resolves to whatever is actually
# installed if one is. Falls back to a binary sitting beside this script, which is where it ends up
# if this is run from inside the release bundle `package-linux.sh` produces.
LUMEN_BIN="$(command -v lumen || true)"
if [ -z "$LUMEN_BIN" ]; then
    for candidate in "$HERE/lumen" "$HERE/../lumen" "$HERE/../../lumen"; do
        if [ -x "$candidate" ]; then
            LUMEN_BIN="$(cd "$(dirname "$candidate")" && pwd)/$(basename "$candidate")"
            break
        fi
    done
fi
[ -n "$LUMEN_BIN" ] || {
    echo "ERROR: no 'lumen' binary found on PATH or next to this script." >&2
    echo "Run this from inside the release bundle, or install lumen first." >&2
    exit 1
}

ASSETS="$HERE/../../crates/lumen-play/assets"
[ -f "$ASSETS/lumen.desktop" ] || ASSETS="$HERE"  # released bundle ships the assets beside the script
[ -f "$ASSETS/lumen.desktop" ] || {
    echo "ERROR: lumen.desktop/lumen.png not found near this script." >&2
    exit 1
}

mkdir -p "$APPS_DIR" "$ICON_DIR"
cp "$ASSETS/lumen.png" "$ICON_FILE"

# `%f` is the freedesktop placeholder a file manager fills in with the dropped/opened file's path --
# exactly the bare-path argv `lumen` now accepts with no subcommand. `Exec=lumen %f` only works if
# `lumen` resolves on PATH for every process that reads this file (not just this script's own shell),
# so it is rewritten here to the absolute path actually found above.
#
# Not `sed`: its replacement side treats a bare `&` in $LUMEN_BIN as "the whole match" and a bare `|`
# (the delimiter chosen here) as a syntax error -- both real for a media library tool, where a path
# like "~/Movies & TV" is unremarkable. Bash's own `${var/pattern/replacement}` has the exact same `&`
# footgun (confirmed by hand -- it is not just a sed quirk), so this builds the new line with plain
# string concatenation instead, which never reinterprets `$LUMEN_BIN`'s bytes at all.
awk -v bin="$LUMEN_BIN" '
    /^Exec=lumen %f$/ { print "Exec=" bin " %f"; next }
    { print }
' "$ASSETS/lumen.desktop" > "$DESKTOP_FILE"
chmod +x "$DESKTOP_FILE"

command -v update-desktop-database >/dev/null && update-desktop-database "$APPS_DIR" 2>/dev/null || true
command -v gtk-update-icon-cache >/dev/null && \
    gtk-update-icon-cache -f "$HOME/.local/share/icons/hicolor" 2>/dev/null || true

say "installed:"
echo "  $DESKTOP_FILE  (Exec=$LUMEN_BIN %f)"
echo "  $ICON_FILE"
echo
echo "Lumen should now appear in your application menu, and a video/audio file can be opened with it"
echo "or dropped onto its icon. Remove with: $0 --uninstall"
