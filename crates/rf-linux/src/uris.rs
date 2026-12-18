//! `text/uri-list`: how files travel on the clipboard and in a drag between Linux programs (RFC 2483, `file://` URIs).

use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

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

/// The local paths of a URI list. Comment lines (`#`), empty lines and URIs that are not local files are left out:
/// only an empty authority, `localhost` or this machine's hostname is accepted so a remote `file://other-host/path`
/// never matches a local file of the same name.
pub(crate) fn paths(list: &str) -> Vec<PathBuf> {
    list.lines().filter_map(|line| path(line.trim())).collect()
}

/// A command-line argument that may be a `file://` URI (a desktop entry's `%U`, or another program's "open with"): the path it
/// names, percent-decoded; anything else (a plain path, `sftp://...`) as it came.
pub fn file_uri_arg(arg: &str) -> String {
    match path(arg) {
        Some(p) => p.to_string_lossy().into_owned(),
        None => arg.to_string(),
    }
}

fn hostname() -> Option<&'static str> {
    static NAME: OnceLock<Option<String>> = OnceLock::new();
    NAME.get_or_init(|| {
        let mut buf = [0u8; 256];
        // SAFETY: `buf` is valid for `buf.len()` bytes.
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
        if rc != 0 {
            return None;
        }
        let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        std::str::from_utf8(&buf[..len]).ok().filter(|s| !s.is_empty()).map(str::to_owned)
    })
    .as_deref()
}

fn is_local_host(host: &str) -> bool {
    host.is_empty()
        || host.eq_ignore_ascii_case("localhost")
        || hostname().is_some_and(|local| host.eq_ignore_ascii_case(local))
}

fn path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let slash = rest.find('/')?;
    if !is_local_host(&rest[..slash]) {
        return None;
    }
    let rest = &rest[slash..];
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
    fn a_file_uri_argument_becomes_its_path() {
        assert_eq!(file_uri_arg("file:///home/me/a%20b%23.txt"), "/home/me/a b#.txt");
        assert_eq!(file_uri_arg("/home/me/a%20b"), "/home/me/a%20b");
        assert_eq!(file_uri_arg("sftp://h/x%20y"), "sftp://h/x%20y");
        assert_eq!(file_uri_arg("file://other-host.invalid/x"), "file://other-host.invalid/x");
    }

    #[test]
    fn what_is_not_a_local_file_is_left_out() {
        let local = hostname().expect("local hostname");
        let list = format!(
            "# a comment\r\nhttp://example.com/x\r\nfile://localhost/etc/hosts\r\nfile://{local}/tmp/local\r\nfile://other-host.invalid/home/ana/report\r\n\r\nfile:///a%2\r\n"
        );
        assert_eq!(
            paths(&list),
            vec![PathBuf::from("/etc/hosts"), PathBuf::from("/tmp/local"), PathBuf::from("/a%2")]
        );
    }
}
