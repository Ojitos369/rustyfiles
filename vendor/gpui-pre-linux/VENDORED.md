# gpui-pre-linux 0.3.11, vendored with two changes

This is the `gpui-pre-linux` crate 0.3.11 from crates.io (Apache-2.0), used through `[patch.crates-io]` in the workspace's
Cargo.toml.

The first change, in `src/linux/x11/client.rs` (`Event::SelectionNotify`): the list of dropped files (the `XDND_DATA` property)
is read whole. It was read up to 1024 words, 4096 bytes, and the rest was ignored: a drop of many files, from another file
manager or from our own window, brought only the first of them, and nothing said so.

The second change: `src/wayland_bridge.rs` (public as `gpui_linux::wayland_bridge`) and its handling in
`src/linux/wayland/client.rs` (`handle_bridge_request`, the `BridgeDrag`/`BridgeSelection` data sources, the
`Selection` event, the pointer release that ends a drag that never started, and the trimming of old offers, which no
longer destroys the current clipboard's offer) plus `offer_id`, `set_own` and `connection` in
`src/linux/wayland/clipboard.rs`. On Wayland only the client that owns the window may start a drag or take the
clipboard, and the compositor tells only the focused client what the clipboard holds; rustyfiles' rf-linux uses this
door to drag files out of the window and to read, watch and fill the clipboard with its files (all types it offers
on X11) instead of running `wl-copy`/`wl-paste`.

To move to a newer gpui-pre-linux: copy the new crate here and make the same changes again (or drop this folder and the
patch line if they are upstream by then).
