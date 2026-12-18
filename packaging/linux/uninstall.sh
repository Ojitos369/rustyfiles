#!/bin/sh
# Removes what install.sh put under ~/.local, and the folder default if install.sh --default set it. Settings (~/.config/rustyfiles) stay.
set -eu
prefix=${HOME}/.local
rm -f "$prefix/bin/rustyfiles" "$prefix/bin/directlook" \
  "$prefix/share/applications/rustyfiles.desktop" \
  "$prefix/share/icons/hicolor/scalable/apps/rustyfiles.svg" \
  "$prefix/share/icons/hicolor/256x256/apps/rustyfiles.png"
command -v gtk-update-icon-cache >/dev/null 2>&1 && gtk-update-icon-cache -q -t "$prefix/share/icons/hicolor" 2>/dev/null || true
# the folder default is given back only if install.sh --default was what set it (it kept the one it replaced)
saved="$prefix/share/rustyfiles/previous-folder-handler"
if [ -f "$saved" ]; then
  prev=$(cat "$saved")
  if [ "$(xdg-mime query default inode/directory 2>/dev/null)" = rustyfiles.desktop ]; then
    [ -z "$prev" ] || xdg-mime default "$prev" inode/directory
  fi
  rm -f "$saved"
fi
command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "$prefix/share/applications" 2>/dev/null || true
echo "removed from $prefix"
