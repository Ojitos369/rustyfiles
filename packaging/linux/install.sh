#!/bin/sh
# Installs rustyfiles under ~/.local (no root). Usage: install.sh [--default] [--bin DIR]
#   --default   also make rustyfiles the default handler of folders (xdg-mime)
#   --bin DIR   where the built binaries are (default: <repo>/target/release)
set -eu
here=$(cd "$(dirname "$0")" && pwd)
bin="$here/../../target/release"
default=0
while [ $# -gt 0 ]; do
  case "$1" in
    --default) default=1 ;;
    --bin) shift; bin=${1:?--bin needs a folder} ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
  shift
done
[ -x "$bin/rustyfiles" ] || { echo "no $bin/rustyfiles: build it first (cargo build --release -p rf-app --bin rustyfiles --bin directlook)" >&2; exit 1; }
prefix=${HOME}/.local
mkdir -p "$prefix/bin" "$prefix/share/applications" "$prefix/share/icons/hicolor/scalable/apps" "$prefix/share/icons/hicolor/256x256/apps"
install -m 755 "$bin/rustyfiles" "$prefix/bin/rustyfiles"
[ -x "$bin/directlook" ] && install -m 755 "$bin/directlook" "$prefix/bin/directlook"
install -m 644 "$here/rustyfiles.desktop" "$prefix/share/applications/rustyfiles.desktop"
install -m 644 "$here/rustyfiles.svg" "$prefix/share/icons/hicolor/scalable/apps/rustyfiles.svg"
install -m 644 "$here/rustyfiles.png" "$prefix/share/icons/hicolor/256x256/apps/rustyfiles.png"
command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "$prefix/share/applications" 2>/dev/null || true
command -v gtk-update-icon-cache >/dev/null 2>&1 && gtk-update-icon-cache -q -t "$prefix/share/icons/hicolor" 2>/dev/null || true
if [ "$default" = 1 ]; then
  # the handler it replaces is kept, so uninstall.sh can give it back
  mkdir -p "$prefix/share/rustyfiles"
  prev=$(xdg-mime query default inode/directory 2>/dev/null || true)
  [ "$prev" = rustyfiles.desktop ] || printf '%s' "$prev" > "$prefix/share/rustyfiles/previous-folder-handler"
  xdg-mime default rustyfiles.desktop inode/directory
fi
echo "installed in $prefix (make sure $prefix/bin is in PATH)"
