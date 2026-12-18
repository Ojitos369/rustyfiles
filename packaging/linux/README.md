# rustyfiles on Linux: packaging

Build the binaries first (from the repository root):

    cargo build --release -p rf-app --bin rustyfiles --bin directlook

## Install for one user (no root)

    packaging/linux/install.sh            # binaries, launcher, icon under ~/.local
    packaging/linux/install.sh --default  # also: xdg-mime default rustyfiles.desktop inode/directory
    packaging/linux/uninstall.sh

`--bin DIR` takes the binaries from another folder. `~/.local/bin` must be in `PATH`.

## .deb

    packaging/linux/build-deb.sh [--bin DIR] [--out DIR]
    dpkg-deb --info rustyfiles_*.deb

`Depends` holds what the program links to (libxkbcommon-x11, Wayland, XCB, fontconfig, OpenSSL). `Recommends` holds the helpers
that features use when present: `udisks2` (mount and eject), `gvfs` + `gvfs-backends` + `gvfs-fuse` (SFTP, SMB, MTP places, through
`gio`), `poppler-utils` (PDF previews), `xdg-utils`.

## Files

- `rustyfiles.desktop`: launcher (`Exec=rustyfiles %U`, opens folders).
- `rustyfiles.svg`, `rustyfiles.png` (256 px): copies of `crates/rf-app/assets` (the project's own icon, MIT).

Not tested: AppImage, Flatpak, other distributions' packages.
