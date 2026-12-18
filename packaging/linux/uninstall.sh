#!/bin/sh
# Removes what install.sh put under ~/.local. Does not touch settings (~/.config/rustyfiles) nor the folder default.
set -eu
prefix=${HOME}/.local
rm -f "$prefix/bin/rustyfiles" "$prefix/bin/directlook" \
  "$prefix/share/applications/rustyfiles.desktop" \
  "$prefix/share/icons/hicolor/scalable/apps/rustyfiles.svg" \
  "$prefix/share/icons/hicolor/256x256/apps/rustyfiles.png"
command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "$prefix/share/applications" 2>/dev/null || true
echo "removed from $prefix"
