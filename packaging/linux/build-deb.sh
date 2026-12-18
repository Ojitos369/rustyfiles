#!/bin/sh
# Builds rustyfiles_<version>_<arch>.deb with dpkg-deb from the release binaries. Usage: build-deb.sh [--bin DIR] [--out DIR]
set -eu
here=$(cd "$(dirname "$0")" && pwd)
root="$here/../.."
bin="$root/target/release"
out="$here"
while [ $# -gt 0 ]; do
  case "$1" in
    --bin) shift; bin=${1:?} ;;
    --out) shift; out=${1:?} ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
  shift
done
[ -x "$bin/rustyfiles" ] || { echo "no $bin/rustyfiles: build it first" >&2; exit 1; }
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)
# 1.3.0-beta.1 -> 1.3.0~beta.1 (a beta sorts before the release in dpkg)
version=$(printf '%s' "$version" | sed 's/-/~/')
arch=$(dpkg --print-architecture)
pkg=$(mktemp -d)
trap 'rm -rf "$pkg"' EXIT
chmod 0755 "$pkg" # mktemp -d makes it 0700; dpkg-deb wants 0755 on the package root
install -d "$pkg/DEBIAN" "$pkg/usr/bin" "$pkg/usr/share/applications" "$pkg/usr/share/icons/hicolor/scalable/apps" "$pkg/usr/share/icons/hicolor/256x256/apps" "$pkg/usr/share/doc/rustyfiles"
install -m 755 "$bin/rustyfiles" "$pkg/usr/bin/rustyfiles"
[ -x "$bin/directlook" ] && install -m 755 "$bin/directlook" "$pkg/usr/bin/directlook"
install -m 644 "$here/rustyfiles.desktop" "$pkg/usr/share/applications/rustyfiles.desktop"
install -m 644 "$here/rustyfiles.svg" "$pkg/usr/share/icons/hicolor/scalable/apps/rustyfiles.svg"
install -m 644 "$here/rustyfiles.png" "$pkg/usr/share/icons/hicolor/256x256/apps/rustyfiles.png"
install -m 644 "$root/LICENSE" "$pkg/usr/share/doc/rustyfiles/copyright"
cat > "$pkg/DEBIAN/control" <<EOF
Package: rustyfiles
Version: $version
Section: utils
Priority: optional
Architecture: $arch
Maintainer: rustyfiles <noreply@example.invalid>
Depends: libc6, libxkbcommon-x11-0, libxkbcommon0, libwayland-client0, libxcb1, libfontconfig1
Recommends: udisks2, libglib2.0-bin, gvfs, gvfs-backends, gvfs-fuse, poppler-utils, xdg-utils
Suggests: ffmpeg
Description: Fast file manager
 rustyfiles: a fast, tabbed file manager. Network places (SFTP, SMB, MTP)
 go through GVfs, USB disks through udisks2.
EOF
mkdir -p "$out"
dpkg-deb --root-owner-group --build "$pkg" "$out/rustyfiles_${version}_${arch}.deb"
