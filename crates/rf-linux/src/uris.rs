//! `text/uri-list`: how files travel on the clipboard and in a drag between Linux programs (RFC 2483, `file://` URIs).

use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

/// One `file://` URI per path, each line ended with CRLF as the format asks.
pub(crate) fn uri_list(paths: &[PathBuf]) -> String {
    paths.iter().map(|p| uri(p) + "\r\n").collect()
}

/// `file:///home/me/a%20b.txt`: every byte outside the unreserved set is percent-encoded (the name's bytes, not its UTF-8 guess).
pub(crate) fn uri(path: &Path) -> String {
    let mut out = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The local paths of a URI list. Comment lines (`#`), empty lines and URIs that are not local files are left out;
/// `file://host/path` is taken as local, the way file managers write it.
pub(crate) fn paths(list: &str) -> Vec<PathBuf> {
    list.lines().filter_map(|line| path(line.trim())).collect()
}

fn path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let rest = &rest[rest.find('/')?..];
    let raw = rest.as_bytes();
    let mut bytes = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let hex = (raw[i] == b'%').then(|| raw.get(i + 1..i + 3)).flatten().and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok());
        match hex {
            Some(b) => {
                bytes.push(b);
                i += 3;
            }
            None => {
                bytes.push(raw[i]);
                i += 1;
            }
        }
    }
    Some(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_goes_out_and_comes_back() {
        let files = vec![PathBuf::from("/home/me/a b.txt"), PathBuf::from("/tmp/ñandú #1%.png"), PathBuf::from(std::ffi::OsString::from_vec(b"/tmp/\xff".to_vec()))];
        let list = uri_list(&files);
        assert!(list.starts_with("file:///home/me/a%20b.txt\r\n"), "{list}");
        assert_eq!(paths(&list), files);
    }

    #[test]
    fn what_is_not_a_local_file_is_left_out() {
        assert_eq!(paths("# a comment\r\nhttp://example.com/x\r\nfile://localhost/etc/hosts\r\n\r\nfile:///a%2\r\n"), vec![PathBuf::from("/etc/hosts"), PathBuf::from("/a%2")]);
    }
}
