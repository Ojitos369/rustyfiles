# gpui-pre-linux 0.3.11, vendored with one change

This is the `gpui-pre-linux` crate 0.3.11 from crates.io (Apache-2.0), used through `[patch.crates-io]` in the workspace's
Cargo.toml.

The one change, in `src/linux/x11/client.rs` (`Event::SelectionNotify`): the list of dropped files (the `XDND_DATA` property)
is read whole. It was read up to 1024 words, 4096 bytes, and the rest was ignored: a drop of many files, from another file
manager or from our own window, brought only the first of them, and nothing said so.

To move to a newer gpui-pre-linux: copy the new crate here and make the same change again (or drop this folder and the patch
line if the read is whole by then).
