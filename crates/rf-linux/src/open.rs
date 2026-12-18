//! Opening files, folders, and URLs on Linux via XDG desktop tools (`xdg-open`, `gio`, `xdg-mime`, and `.desktop` entries).

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::RwLock;

use crate::platform::apps;

/// If a detached opener exits with a non-zero status within this window, its error is reported
/// asynchronously via [`set_open_error_handler`] (and logged) without ever blocking the UI thread.
const OPENER_FAST_FAIL: Duration = Duration::from_millis(1500);
const CACHE_TTL: Duration = Duration::from_secs(30);

type OpenErrorCallback = Arc<dyn Fn(PathBuf, String) + Send + Sync + 'static>;
static OPEN_ERROR_HANDLER: OnceLock<RwLock<Option<OpenErrorCallback>>> = OnceLock::new();
static STDERR_SEQ: AtomicU64 = AtomicU64::new(0);

/// Registers a callback invoked on a background thread when an asynchronous opener fails quickly.
pub fn set_open_error_handler(handler: impl Fn(PathBuf, String) + Send + Sync + 'static) {
    let lock = OPEN_ERROR_HANDLER.get_or_init(|| RwLock::new(None));
    *lock.write() = Some(Arc::new(handler));
}

fn report_open_error(target: PathBuf, msg: String) {
    log::warn!("open {}: {msg}", target.display());
    if let Some(lock) = OPEN_ERROR_HANDLER.get() {
        let cb = lock.read().clone();
        if let Some(cb) = cb {
            cb(target, msg);
        }
    }
}

fn is_executable_file(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
}

fn find_on_path(program: &str, path_env: Option<&OsStr>) -> Option<PathBuf> {
    let paths = path_env?;
    std::env::split_paths(paths)
        .map(|d| d.join(program))
        .find(|p| is_executable_file(p))
}

fn has_control_bytes(bytes: &[u8]) -> bool {
    bytes.iter().any(|&b| b < 0x20 || b == 0x7f)
}

/// Ensures a local path argument cannot be mistaken for a CLI option starting with `-`.
fn safe_path_arg(path: &Path) -> OsString {
    let bytes = path.as_os_str().as_bytes();
    if bytes.starts_with(b"-") {
        let mut s = OsString::from("./");
        s.push(path.as_os_str());
        s
    } else {
        path.as_os_str().to_os_string()
    }
}

/// Percent-encodes a local path into a `file://` URI (RFC 3986, preserving raw non-UTF-8 bytes).
pub(crate) fn path_to_file_uri(path: &Path) -> String {
    let mut s = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~!$&'()*+,;=:@".contains(&b) {
            s.push(b as char);
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    s
}

/// Decodes a `file://` URI into a local [`PathBuf`]. Rejects non-local hosts and embedded NUL bytes.
fn decode_file_uri(rest: &str) -> anyhow::Result<PathBuf> {
    let after_slashes = rest
        .strip_prefix("//")
        .ok_or_else(|| anyhow::anyhow!("malformed file:// URI"))?;
    let path_part = if after_slashes.starts_with('/') {
        after_slashes
    } else if let Some(p) = after_slashes.strip_prefix("localhost/") {
        // Restore leading '/'
        return decode_percent_path(&format!("/{p}"));
    } else {
        anyhow::bail!("file:// URI with remote host is not supported");
    };
    decode_percent_path(path_part)
}

fn decode_percent_path(encoded: &str) -> anyhow::Result<PathBuf> {
    let bytes = encoded.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                let b = ((h << 4) | l) as u8;
                if b == 0 {
                    anyhow::bail!("file:// URI contains NUL byte");
                }
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    Ok(PathBuf::from(OsStr::from_bytes(&out)))
}

enum ClassifiedTarget {
    LocalFile(PathBuf),
    Url(String),
}

/// Validates and classifies `path` as either an existing local file/directory or an allowlisted URL.
///
/// Order matters:
/// 1. Control characters are always rejected.
/// 2. If `path` exists locally (following symlinks via `metadata`, so broken symlinks fail), it is
///    treated as a local file even if its name looks like `mailto:note.txt`.
/// 3. Otherwise, if it has a `<scheme>:<rest>` form, only allowlisted schemes (`http`, `https`,
///    `ftp`, `mailto`, `tel`, `magnet`, and `file` when the target exists) are accepted.
fn classify_target(path: &Path) -> anyhow::Result<ClassifiedTarget> {
    if has_control_bytes(path.as_os_str().as_bytes()) {
        anyhow::bail!("target contains control characters");
    }

    // Local existence takes priority over URI syntax (e.g. a real file named `mailto:x`).
    // `metadata` follows symlinks, so broken symlinks are rejected here.
    if let Ok(meta) = std::fs::metadata(path) {
        let canonical = std::fs::canonicalize(path).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
        check_not_executable(&canonical, &meta)?;
        return Ok(ClassifiedTarget::LocalFile(canonical));
    }

    if let Some(s) = path.to_str() {
        if let Some((scheme, rest)) = s.split_once(':') {
            let valid_scheme = !scheme.is_empty()
                && scheme
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
            if valid_scheme && !rest.is_empty() {
                let lower = scheme.to_ascii_lowercase();
                match lower.as_str() {
                    "http" | "https" | "ftp" => {
                        if let Some(after) = rest.strip_prefix("//") {
                            if !after.is_empty() {
                                return Ok(ClassifiedTarget::Url(s.to_string()));
                            }
                        }
                        anyhow::bail!("malformed {lower}:// URL");
                    }
                    "mailto" | "tel" | "magnet" => {
                        return Ok(ClassifiedTarget::Url(s.to_string()));
                    }
                    "file" => {
                        let local = decode_file_uri(rest)?;
                        let meta = std::fs::metadata(&local)
                            .map_err(|e| anyhow::anyhow!("{}: {e}", local.display()))?;
                        let canonical = std::fs::canonicalize(&local)
                            .map_err(|e| anyhow::anyhow!("{}: {e}", local.display()))?;
                        check_not_executable(&canonical, &meta)?;
                        return Ok(ClassifiedTarget::LocalFile(canonical));
                    }
                    _ => {
                        anyhow::bail!("unsupported URL scheme: {scheme}");
                    }
                }
            }
        }
    }

    // Not an existing local file (or broken symlink) and not a URI.
    match std::fs::metadata(path) {
        Ok(_) => unreachable!(),
        Err(e) => anyhow::bail!("{}: {e}", path.display()),
    }
}

/// Refuses to run `.desktop` launchers, `.AppImage` files and native binaries (ELF with an exec bit) on double-click.
/// Scripts and media are handed to the desktop as usual: on NTFS/exFAT/network mounts every file has the exec bit, so the
/// bit alone says nothing (a video there must open), and a `.sh` opens in the user's editor like any text.
fn check_not_executable(path: &Path, meta: &std::fs::Metadata) -> anyhow::Result<()> {
    if meta.is_dir() {
        return Ok(());
    }
    let is_exec_ext = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "desktop" | "appimage"));
    let is_elf_exec = (meta.permissions().mode() & 0o111) != 0 && {
        use std::io::Read;
        let mut magic = [0u8; 4];
        std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut magic)).is_ok() && &magic == b"\x7fELF"
    };
    if is_exec_ext || is_elf_exec {
        anyhow::bail!("Archivo ejecutable: confirma antes de ejecutar {}", path.display());
    }
    Ok(())
}

/// Opens a file, folder, or URL with the desktop's default application (`xdg-open`, or `gio open` if
/// `xdg-open` is not on `$PATH`). Never blocks the calling thread.
pub fn open(path: &Path) -> anyhow::Result<()> {
    let path_env = std::env::var_os("PATH");
    open_with_env_path(path, path_env.as_deref(), None)
}

fn open_with_env_path(
    path: &Path,
    path_env: Option<&OsStr>,
    on_err: Option<OpenErrorCallback>,
) -> anyhow::Result<()> {
    // a name that is not UTF-8 comes as its shown name (`\xNN`): the real bytes are opened
    let path = &crate::listing::resolve(path);
    let (target_arg, display_target): (OsString, PathBuf) = match classify_target(path)? {
        ClassifiedTarget::LocalFile(canonical) => (safe_path_arg(&canonical), canonical),
        ClassifiedTarget::Url(url) => (OsString::from(&url), PathBuf::from(url)),
    };

    let (program, args): (PathBuf, Vec<OsString>) = if let Some(p) = find_on_path("xdg-open", path_env) {
        (p, vec![target_arg])
    } else if let Some(p) = find_on_path("gio", path_env) {
        (p, vec![OsString::from("open"), OsString::from("--"), target_arg])
    } else {
        anyhow::bail!("no desktop opener found (neither xdg-open nor gio is installed)");
    };

    run_opener(&program, &args, &display_target, path_env, on_err)
}

/// Creates an unlinked temporary file for capturing child `stderr` without pipe buffer deadlocks.
fn make_stderr_file() -> Option<(File, File)> {
    let seq = STDERR_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = std::env::temp_dir().join(format!("rf-open-err-{}-{seq}", std::process::id()));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&tmp)
        .ok()?;
    let _ = std::fs::remove_file(&tmp);
    let child_fd = file.try_clone().ok()?;
    Some((file, child_fd))
}

fn read_stderr_snippet(mut file: File) -> String {
    let _ = file.seek(SeekFrom::Start(0));
    let mut buf = [0u8; 4096];
    match file.read(&mut buf) {
        Ok(n) => String::from_utf8_lossy(&buf[..n]).trim().to_string(),
        Err(_) => String::new(),
    }
}

fn spawn_reaped(
    mut cmd: Command,
    label: String,
    target: PathBuf,
    on_err: Option<OpenErrorCallback>,
) -> anyhow::Result<()> {
    let err_pair = make_stderr_file();
    let (reader, stderr_stdio) = match err_pair {
        Some((r, w)) => (Some(r), Stdio::from(w)),
        None => (None, Stdio::null()),
    };
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr_stdio);
    // Start in its own session so group signals sent to rustyfiles do not hit opened apps.
    unsafe {
        cmd.pre_exec(|| {
            let _ = libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|e| anyhow::anyhow!("{label}: {e}"))?;
    let started = Instant::now();
    std::thread::spawn(move || {
        if let Ok(status) = child.wait() {
            if !status.success() && started.elapsed() <= OPENER_FAST_FAIL {
                let stderr = reader.map(read_stderr_snippet).unwrap_or_default();
                let err = format_opener_error(&label, status.code(), &stderr, &target);
                if let Some(cb) = on_err {
                    cb(target, err.to_string());
                } else {
                    report_open_error(target, err.to_string());
                }
            }
        }
    });
    Ok(())
}

fn run_opener(
    program: &Path,
    args: &[OsString],
    target: &Path,
    path_env: Option<&OsStr>,
    on_err: Option<OpenErrorCallback>,
) -> anyhow::Result<()> {
    let name = program
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("opener")
        .to_string();
    let mut cmd = Command::new(program);
    cmd.args(args);
    if let Some(p) = path_env {
        cmd.env("PATH", p);
    }
    spawn_reaped(cmd, name, target.to_path_buf(), on_err)
}

fn format_opener_error(program: &str, code: Option<i32>, stderr: &str, target: &Path) -> anyhow::Error {
    if !stderr.is_empty() {
        return anyhow::anyhow!("{program} failed for {}: {stderr}", target.display());
    }
    match (program, code) {
        ("xdg-open", Some(2)) => anyhow::anyhow!("file not found: {}", target.display()),
        ("xdg-open", Some(3)) => anyhow::anyhow!("xdg-open: a required desktop tool could not be found"),
        ("xdg-open", Some(4)) => anyhow::anyhow!("no application found to open {}", target.display()),
        (_, Some(c)) => anyhow::anyhow!("{program} exited with status {c} for {}", target.display()),
        (_, None) => anyhow::anyhow!("{program} terminated by signal for {}", target.display()),
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Desktop Entry Exec= parsing & expansion (Freedesktop Desktop Entry Specification)
// ---------------------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct ExecToken {
    /// Each character paired with whether it appeared inside quotes (`"..."` or `'...'`).
    chars: Vec<(char, bool)>,
    /// `true` if any quote appeared in this token (preserves empty `""` arguments).
    had_quotes: bool,
}

impl ExecToken {
    fn plain(&self) -> String {
        self.chars.iter().map(|(c, _)| *c).collect()
    }

    fn all_quoted(&self) -> bool {
        self.had_quotes && !self.chars.is_empty() && self.chars.iter().all(|(_, q)| *q)
    }

    fn is_unquoted_exact(&self, expected: &str) -> bool {
        !self.had_quotes && self.plain() == expected
    }
}

/// Tokenizes a Desktop Entry `Exec=` line respecting quotes and backslash escapes (`\"`, `\\`, `\$`, `` \` ``).
fn tokenize_exec(exec: &str) -> Vec<ExecToken> {
    let mut out = Vec::new();
    let mut cur: Vec<(char, bool)> = Vec::new();
    let mut had_quotes = false;
    let mut quote: Option<char> = None;
    let mut chars = exec.chars();

    while let Some(ch) = chars.next() {
        match (quote, ch) {
            (Some('"'), '\\') => {
                if let Some(next) = chars.next() {
                    if matches!(next, '"' | '\\' | '$' | '`') {
                        cur.push((next, true));
                    } else {
                        cur.push(('\\', true));
                        cur.push((next, true));
                    }
                } else {
                    cur.push(('\\', true));
                }
            }
            (Some(q), c) if c == q => {
                quote = None;
            }
            (Some(_), c) => {
                cur.push((c, true));
            }
            (None, '\\') => {
                if let Some(next) = chars.next() {
                    cur.push((next, false));
                } else {
                    cur.push(('\\', false));
                }
            }
            (None, '"' | '\'') => {
                quote = Some(ch);
                had_quotes = true;
            }
            (None, c) if c.is_whitespace() => {
                if had_quotes || !cur.is_empty() {
                    out.push(ExecToken {
                        chars: std::mem::take(&mut cur),
                        had_quotes,
                    });
                    had_quotes = false;
                }
            }
            (None, c) => {
                cur.push((c, false));
            }
        }
    }
    if had_quotes || !cur.is_empty() {
        out.push(ExecToken { chars: cur, had_quotes });
    }
    out
}

fn is_shell_binary(cmd: &str) -> bool {
    let base = Path::new(cmd)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(cmd);
    matches!(base, "sh" | "bash" | "dash" | "zsh" | "ksh" | "ash")
}

/// Checks if a shell script string inside `sh -c "..."` contains unescaped `%f`/`%u`/`%F`/`%U`.
fn rewrite_shell_script_field_codes(script: &str) -> (String, Option<char>) {
    let mut out = String::with_capacity(script.len());
    let mut found: Option<char> = None;
    let bytes = script.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // Handle quoted placeholders like '%f' or "%f" by replacing the whole token with "$1" / "$@"
        if (bytes[i] == b'\'' || bytes[i] == b'"') && i + 3 < bytes.len() && bytes[i + 1] == b'%' && bytes[i + 3] == bytes[i] {
            let code = bytes[i + 2] as char;
            if matches!(code, 'f' | 'u' | 'F' | 'U') {
                found = Some(code);
                if matches!(code, 'f' | 'u') {
                    out.push_str("\"$1\"");
                } else {
                    out.push_str("\"$@\"");
                }
                i += 4;
                continue;
            }
        }
        if bytes[i] == b'%' && i + 1 < bytes.len() {
            let code = bytes[i + 1] as char;
            match code {
                '%' => {
                    out.push('%');
                    i += 2;
                    continue;
                }
                'f' | 'u' => {
                    found = Some(code);
                    out.push_str("\"$1\"");
                    i += 2;
                    continue;
                }
                'F' | 'U' => {
                    found = Some(code);
                    out.push_str("\"$@\"");
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        let ch = script[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    (out, found)
}

/// Returns `true` when `exec` expects a single file (`%f` / `%u`) and NOT multiple files (`%F` / `%U`).
/// Properly ignores escaped `%%f` and `%%u`.
pub(crate) fn exec_is_single_only(exec: &str) -> bool {
    let tokens = tokenize_exec(exec);
    let mut has_single = false;
    let mut has_multi = false;
    let is_sh_c = tokens.len() >= 3
        && is_shell_binary(&tokens[0].plain())
        && matches!(tokens[1].plain().as_str(), "-c" | "-lc");

    for (idx, tok) in tokens.iter().enumerate() {
        if is_sh_c && idx == 2 && tok.all_quoted() {
            let (_, code) = rewrite_shell_script_field_codes(&tok.plain());
            match code {
                Some('f' | 'u') => has_single = true,
                Some('F' | 'U') => has_multi = true,
                _ => {}
            }
            continue;
        }
        let mut i = 0;
        while i < tok.chars.len() {
            let (c, q) = tok.chars[i];
            if !q && c == '%' && i + 1 < tok.chars.len() {
                let (next_c, next_q) = tok.chars[i + 1];
                if !next_q {
                    match next_c {
                        '%' => {
                            i += 2;
                            continue;
                        }
                        'f' | 'u' => has_single = true,
                        'F' | 'U' => has_multi = true,
                        _ => {}
                    }
                    i += 2;
                    continue;
                }
            }
            i += 1;
        }
    }
    has_single && !has_multi
}

fn target_as_uri(target: &Path) -> String {
    if let Some(s) = target.to_str() {
        if s.contains("://") || s.starts_with("mailto:") {
            return s.to_string();
        }
    }
    path_to_file_uri(target)
}

fn target_as_path_str(target: &Path) -> String {
    target.to_string_lossy().into_owned()
}

/// Expands a `.desktop` `Exec=` line into argv, following the Freedesktop Desktop Entry Specification:
/// - Respects quotes, backslash escapes, and empty quoted arguments (`""`).
/// - Never expands `%f`/`%u` inside quoted arguments; for `sh -c "..."`, rewrites to positional `$1`/`$@`
///   and passes targets after `"_"` to prevent shell command injection.
/// - Expands `%u`/`%U` as percent-encoded `file://` URIs, `%f`/`%F` as local paths.
/// - Repeats embedded `%F`/`%U` arguments (e.g. `--file=%F`) for every target.
/// - If no file/URL field code appears and `targets` is non-empty, appends `targets` at the end.
pub(crate) fn exec_argv_with_files(
    exec: &str,
    icon: &str,
    name: &str,
    desktop_file: &str,
    targets: &[&Path],
) -> Option<Vec<String>> {
    let tokens = tokenize_exec(exec);
    if tokens.is_empty() {
        return None;
    }

    let is_sh_c = tokens.len() >= 3
        && is_shell_binary(&tokens[0].plain())
        && matches!(tokens[1].plain().as_str(), "-c" | "-lc");

    let mut out = Vec::new();
    let mut used_target = false;
    let mut shell_positional: Option<(bool, Vec<String>)> = None; // (as_uri, values)

    for (idx, tok) in tokens.iter().enumerate() {
        // Special safe handling for `sh -c "cmd '%f'"` — never interpolate filenames into shell code.
        if is_sh_c && idx == 2 && tok.all_quoted() {
            let plain = tok.plain();
            let (rewritten, code) = rewrite_shell_script_field_codes(&plain);
            if let Some(c) = code {
                used_target = true;
                out.push(rewritten);
                let as_uri = matches!(c, 'u' | 'U');
                let vals: Vec<String> = match c {
                    'f' => targets.first().map(|t| target_as_path_str(t)).into_iter().collect(),
                    'u' => targets.first().map(|t| target_as_uri(t)).into_iter().collect(),
                    'F' => targets.iter().map(|t| target_as_path_str(t)).collect(),
                    'U' => targets.iter().map(|t| target_as_uri(t)).collect(),
                    _ => Vec::new(),
                };
                shell_positional = Some((as_uri, vals));
                continue;
            }
            out.push(plain);
            continue;
        }

        // Preserve empty quoted arguments `""`.
        if tok.chars.is_empty() && tok.had_quotes {
            out.push(String::new());
            continue;
        }

        // Standalone unquoted field codes.
        if tok.is_unquoted_exact("%F") {
            used_target = true;
            for t in targets {
                out.push(target_as_path_str(t));
            }
            continue;
        }
        if tok.is_unquoted_exact("%U") {
            used_target = true;
            for t in targets {
                out.push(target_as_uri(t));
            }
            continue;
        }
        if tok.is_unquoted_exact("%f") {
            used_target = true;
            if let Some(first) = targets.first() {
                out.push(target_as_path_str(first));
            }
            continue;
        }
        if tok.is_unquoted_exact("%u") {
            used_target = true;
            if let Some(first) = targets.first() {
                out.push(target_as_uri(first));
            }
            continue;
        }
        if tok.is_unquoted_exact("%i") {
            if !icon.is_empty() {
                out.push("--icon".into());
                out.push(icon.into());
            }
            continue;
        }

        // Check if this token has an unquoted embedded `%F` or `%U` (e.g. `--file=%F`).
        let mut embedded_multi: Option<char> = None;
        let mut embedded_single: Option<char> = None;
        {
            let mut i = 0;
            while i < tok.chars.len() {
                let (c, q) = tok.chars[i];
                if !q && c == '%' && i + 1 < tok.chars.len() {
                    let (nc, nq) = tok.chars[i + 1];
                    if !nq {
                        match nc {
                            '%' => {
                                i += 2;
                                continue;
                            }
                            'F' | 'U' => embedded_multi = Some(nc),
                            'f' | 'u' => embedded_single = Some(nc),
                            _ => {}
                        }
                        i += 2;
                        continue;
                    }
                }
                i += 1;
            }
        }

        if let Some(multi_code) = embedded_multi {
            used_target = true;
            for t in targets {
                let val = if multi_code == 'U' {
                    target_as_uri(t)
                } else {
                    target_as_path_str(t)
                };
                out.push(expand_token_chars(&tok.chars, icon, name, desktop_file, Some(&val)));
            }
            continue;
        }

        if let Some(single_code) = embedded_single {
            used_target = true;
            if let Some(first) = targets.first() {
                let val = if single_code == 'u' {
                    target_as_uri(first)
                } else {
                    target_as_path_str(first)
                };
                out.push(expand_token_chars(&tok.chars, icon, name, desktop_file, Some(&val)));
            }
            // If no target was passed, omit `--file=%f` rather than leaving dangling `--file=`.
            continue;
        }

        let word = expand_token_chars(&tok.chars, icon, name, desktop_file, None);
        if !word.is_empty() || tok.had_quotes {
            out.push(word);
        }
    }

    if let Some((_, vals)) = shell_positional {
        if !vals.is_empty() {
            out.push("_".into());
            out.extend(vals);
        }
    } else if !used_target && !targets.is_empty() {
        for t in targets {
            out.push(target_as_path_str(t));
        }
    }

    (!out.is_empty()).then_some(out)
}

fn expand_token_chars(
    chars: &[(char, bool)],
    _icon: &str,
    name: &str,
    desktop_file: &str,
    target_val: Option<&str>,
) -> String {
    let mut word = String::new();
    let mut i = 0;
    while i < chars.len() {
        let (c, q) = chars[i];
        // Never expand field codes inside quoted segments.
        if q || c != '%' {
            word.push(c);
            i += 1;
            continue;
        }
        if i + 1 < chars.len() && !chars[i + 1].1 {
            let next = chars[i + 1].0;
            match next {
                'f' | 'u' | 'F' | 'U' => {
                    if let Some(v) = target_val {
                        word.push_str(v);
                    }
                }
                'c' => word.push_str(name),
                'k' => word.push_str(desktop_file),
                '%' => word.push('%'),
                'd' | 'D' | 'n' | 'N' | 'v' | 'm' => {}
                other => {
                    word.push('%');
                    word.push(other);
                }
            }
            i += 2;
        } else {
            word.push('%');
            i += 1;
        }
    }
    word
}

/// Wraps `argv` so it runs inside `term` (used for `.desktop` entries with `Terminal=true`).
pub(crate) fn wrap_in_terminal(term: &str, argv: Vec<String>) -> Vec<String> {
    let base = Path::new(term)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(term);
    let mut wrapped = vec![term.to_string()];
    match base {
        "gnome-terminal" => wrapped.push("--".into()),
        "xfce4-terminal" => wrapped.push("-x".into()),
        "wezterm" => {
            wrapped.push("start".into());
            wrapped.push("--".into());
        }
        "kitty" | "foot" => {}
        _ => wrapped.push("-e".into()),
    }
    wrapped.extend(argv);
    wrapped
}

fn spawn_detached(argv: &[String], dir: Option<&Path>, target: &Path) -> anyhow::Result<()> {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    if let Some(d) = dir.filter(|d| d.is_dir()) {
        cmd.current_dir(d);
    }
    spawn_reaped(cmd, argv[0].clone(), target.to_path_buf(), None)
}

/// Runs a program with an argument string in an optional working directory, detached from the UI.
pub fn run_program(program: &Path, args: &str, dir: Option<&Path>) -> anyhow::Result<()> {
    let mut argv = vec![program.to_string_lossy().into_owned()];
    argv.extend(crate::thumbnails::split_args(args));
    spawn_detached(&argv, dir, program)
}

/// Opens `file` using `program` (either a `.desktop` id or an executable name/path).
pub fn open_in(program: &str, file: &Path) -> anyhow::Result<()> {
    let file = &crate::listing::resolve(file);
    let program = program.trim();
    if program.is_empty() {
        anyhow::bail!("empty program");
    }
    if has_control_bytes(file.as_os_str().as_bytes()) {
        anyhow::bail!("file path contains control characters");
    }
    // Reject broken symlinks and canonicalize relative paths so `current_dir(parent)` never breaks them.
    let _ = std::fs::metadata(file).map_err(|e| anyhow::anyhow!("{}: {e}", file.display()))?;
    let canonical = std::fs::canonicalize(file).map_err(|e| anyhow::anyhow!("{}: {e}", file.display()))?;

    if program.ends_with(".desktop") {
        let dirs = apps::data_dirs();
        if let Some(entry) = cached_entries(&dirs).into_iter().find(|e| e.id == program) {
            return launch_entry(&dirs, &entry, &[canonical]);
        }
        anyhow::bail!("{program}: desktop entry not found");
    }
    let file_arg = safe_path_arg(&canonical).to_string_lossy().into_owned();
    let argv = vec![program.to_string(), file_arg];
    spawn_detached(&argv, canonical.parent(), &canonical)
}

fn launch_entry(dirs: &[PathBuf], entry: &apps::Entry, items: &[PathBuf]) -> anyhow::Result<()> {
    let desktop_file = find_desktop_file(dirs, &entry.id)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();

    // Canonicalize existing local paths so relative paths (e.g. `sub/doc.txt`) never break when
    // `current_dir` is set to the file's parent or `entry.path`.
    let canonical_items: Vec<PathBuf> = items
        .iter()
        .map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
        .collect();
    let target_refs: Vec<&Path> = canonical_items.iter().map(PathBuf::as_path).collect();

    let entry_dir: Option<PathBuf> = entry
        .path
        .as_deref()
        .map(PathBuf::from)
        .filter(|d| d.is_dir());

    let terminal_bin: Option<String> = if entry.terminal {
        let wanted = std::env::var("TERMINAL").ok();
        let installed = |p: &str| {
            if p.contains('/') {
                is_executable_file(Path::new(p))
            } else {
                find_on_path(p, std::env::var_os("PATH").as_deref()).is_some()
            }
        };
        Some(
            crate::platform::shell::terminal_program(wanted.as_deref(), &installed)
                .ok_or_else(|| anyhow::anyhow!("{}: requires a terminal (set $TERMINAL)", entry.id))?,
        )
    } else {
        None
    };

    let finish_argv = |argv: Vec<String>| -> Vec<String> {
        match &terminal_bin {
            Some(term) => wrap_in_terminal(term, argv),
            None => argv,
        }
    };

    if exec_is_single_only(&entry.exec) && target_refs.len() > 1 {
        for (idx, t) in target_refs.iter().enumerate() {
            let argv = exec_argv_with_files(&entry.exec, &entry.icon, &entry.name, &desktop_file, &[*t])
                .ok_or_else(|| anyhow::anyhow!("{}: empty Exec=", entry.id))?;
            let argv = finish_argv(argv);
            let dir = entry_dir
                .as_deref()
                .or_else(|| canonical_items.get(idx).and_then(|p| p.parent()));
            spawn_detached(&argv, dir, t)?;
        }
        return Ok(());
    }

    let argv = exec_argv_with_files(&entry.exec, &entry.icon, &entry.name, &desktop_file, &target_refs)
        .ok_or_else(|| anyhow::anyhow!("{}: empty Exec=", entry.id))?;
    let argv = finish_argv(argv);
    let dir = entry_dir
        .as_deref()
        .or_else(|| canonical_items.first().and_then(|p| p.parent()));
    let primary = canonical_items.first().map(PathBuf::as_path).unwrap_or_else(|| Path::new(&entry.id));
    spawn_detached(&argv, dir, primary)
}

fn find_desktop_file(dirs: &[PathBuf], id: &str) -> Option<PathBuf> {
    for d in dirs {
        let apps_dir = d.join("applications");
        let direct = apps_dir.join(id);
        if direct.is_file() {
            return Some(direct);
        }
        if id.contains('-') {
            let nested = apps_dir.join(id.replace('-', "/"));
            if nested.is_file() {
                return Some(nested);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------------------------------------------------
// Fast, zero-subprocess MIME & .desktop caching (safe to call from UI thread)
// ---------------------------------------------------------------------------------------------------------------------

/// Built-in extension -> MIME fallback table when `/usr/share/mime/globs2` is absent or lacks an entry.
fn mime_from_ext(ext: &str) -> Option<&'static str> {
    let ext = ext.trim_start_matches('.').to_ascii_lowercase();
    Some(match ext.as_str() {
        "txt" | "log" | "cfg" | "conf" | "ini" | "toml" | "env" => "text/plain",
        "rs" => "text/rust",
        "py" => "text/x-python",
        "js" | "mjs" | "cjs" => "text/javascript",
        "ts" | "tsx" => "text/typescript",
        "c" => "text/x-csrc",
        "h" => "text/x-chdr",
        "cpp" | "cc" | "cxx" => "text/x-c++src",
        "hpp" => "text/x-c++hdr",
        "go" => "text/x-go",
        "java" => "text/x-java",
        "sh" | "bash" | "zsh" => "application/x-shellscript",
        "csv" => "text/csv",
        "md" | "markdown" => "text/markdown",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "json" => "application/json",
        "xml" => "application/xml",
        "yaml" | "yml" => "application/x-yaml",
        "pdf" => "application/pdf",
        "epub" => "application/epub+zip",
        "rtf" => "application/rtf",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "odt" => "application/vnd.oasis.opendocument.text",
        "ods" => "application/vnd.oasis.opendocument.spreadsheet",
        "odp" => "application/vnd.oasis.opendocument.presentation",
        "zip" => "application/zip",
        "tar" => "application/x-tar",
        "gz" => "application/gzip",
        "bz2" => "application/x-bzip2",
        "xz" => "application/x-xz",
        "zst" => "application/zstd",
        "7z" => "application/x-7z-compressed",
        "rar" => "application/vnd.rar",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "ico" => "image/vnd.microsoft.icon",
        "tif" | "tiff" => "image/tiff",
        "avif" => "image/avif",
        "heic" => "image/heic",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" | "oga" => "audio/ogg",
        "flac" => "audio/flac",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "opus" => "audio/opus",
        "mp4" | "m4v" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "avi" => "video/x-msvideo",
        "mov" => "video/quicktime",
        "wmv" => "video/x-ms-wmv",
        "flv" => "video/x-flv",
        "desktop" => "application/x-desktop",
        _ => return None,
    })
}

/// Loads `mime/globs2` from XDG data dirs once so extension -> MIME lookup is O(1) in memory
/// with zero subprocesses.
fn ext_mime_map() -> &'static HashMap<String, String> {
    static MAP: OnceLock<HashMap<String, String>> = OnceLock::new();
    MAP.get_or_init(|| load_globs2_from_dirs(&apps::data_dirs()))
}

fn load_globs2_from_dirs(dirs: &[PathBuf]) -> HashMap<String, String> {
    let mut weights: HashMap<String, (u32, String)> = HashMap::new();
    // Iterate in reverse so higher-priority XDG dirs override equal weights.
    for d in dirs.iter().rev() {
        let Ok(text) = std::fs::read_to_string(d.join("mime").join("globs2")) else { continue };
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut parts = line.splitn(3, ':');
            let (Some(w_str), Some(mime), Some(pattern)) = (parts.next(), parts.next(), parts.next()) else {
                continue;
            };
            let Ok(weight) = w_str.parse::<u32>() else { continue };
            // Only simple `*.ext` patterns (strip optional `:cs` suffix).
            let pattern = pattern.split(':').next().unwrap_or(pattern);
            let Some(ext) = pattern.strip_prefix("*.") else { continue };
            if ext.is_empty() || ext.contains('*') || ext.contains('?') || ext.contains('[') || ext.contains('.') {
                continue;
            }
            let key = ext.to_ascii_lowercase();
            let replace = weights.get(&key).is_none_or(|(prev_w, _)| weight >= *prev_w);
            if replace {
                weights.insert(key, (weight, mime.to_ascii_lowercase()));
            }
        }
    }
    weights.into_iter().map(|(k, (_, v))| (k, v)).collect()
}

/// Fast, zero-subprocess MIME lookup by file extension (uses cached `globs2` + built-in table).
pub(crate) fn mime_for_ext_fast(ext: &str) -> Option<String> {
    let key = ext.trim_start_matches('.').to_ascii_lowercase();
    if key.is_empty() {
        return None;
    }
    if let Some(m) = ext_mime_map().get(&key) {
        return Some(m.clone());
    }
    mime_from_ext(&key).map(str::to_string)
}

fn mime_for_path_fast(path: &Path) -> Option<String> {
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        if let Some(m) = mime_for_ext_fast(ext) {
            return Some(m);
        }
    }
    if path.is_dir() {
        return Some("inode/directory".into());
    }
    None
}

struct CachedEntries {
    at: Instant,
    dirs: Vec<PathBuf>,
    entries: Vec<apps::Entry>,
}

fn entries_cache() -> &'static RwLock<Option<CachedEntries>> {
    static CACHE: OnceLock<RwLock<Option<CachedEntries>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(None))
}

fn cached_entries(dirs: &[PathBuf]) -> Vec<apps::Entry> {
    {
        let guard = entries_cache().read();
        if let Some(c) = guard.as_ref() {
            if c.at.elapsed() < CACHE_TTL && c.dirs == dirs {
                return c.entries.clone();
            }
        }
    }
    let entries = apps::entries_in_with_hidden(dirs, true);
    let mut guard = entries_cache().write();
    *guard = Some(CachedEntries {
        at: Instant::now(),
        dirs: dirs.to_vec(),
        entries: entries.clone(),
    });
    entries
}

struct CachedDefaults {
    at: Instant,
    defaults: HashMap<String, String>,
}

fn defaults_cache() -> &'static RwLock<Option<CachedDefaults>> {
    static CACHE: OnceLock<RwLock<Option<CachedDefaults>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(None))
}

fn invalidate_caches() {
    *defaults_cache().write() = None;
    *entries_cache().write() = None;
}

fn parse_mimeapps_into(path: &Path, out: &mut HashMap<String, String>) {
    let Ok(text) = std::fs::read_to_string(path) else { return };
    let mut in_default = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_default = line == "[Default Applications]";
            continue;
        }
        if !in_default || line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((mime, apps_str)) = line.split_once('=') else { continue };
        let mime = mime.trim().to_ascii_lowercase();
        if mime.is_empty() || out.contains_key(&mime) {
            continue;
        }
        if let Some(first_id) = apps_str.split(';').map(str::trim).find(|s| !s.is_empty()) {
            out.insert(mime, first_id.to_string());
        }
    }
}

fn load_mimeapps_defaults(config_dirs: &[PathBuf], data_dirs: &[PathBuf]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for d in config_dirs {
        parse_mimeapps_into(&d.join("mimeapps.list"), &mut out);
    }
    for d in data_dirs {
        let apps_dir = d.join("applications");
        parse_mimeapps_into(&apps_dir.join("mimeapps.list"), &mut out);
        parse_mimeapps_into(&apps_dir.join("defaults.list"), &mut out);
    }
    out
}

fn xdg_config_dirs() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Some(c) = dirs::config_dir() {
        v.push(c);
    }
    let sys = std::env::var("XDG_CONFIG_DIRS").unwrap_or_else(|_| "/etc/xdg".into());
    v.extend(sys.split(':').filter(|s| !s.is_empty()).map(PathBuf::from));
    v
}

fn cached_default_desktop_id(mime: &str) -> Option<String> {
    {
        let guard = defaults_cache().read();
        if let Some(c) = guard.as_ref() {
            if c.at.elapsed() < CACHE_TTL {
                return c.defaults.get(mime).cloned();
            }
        }
    }
    let defaults = load_mimeapps_defaults(&xdg_config_dirs(), &apps::data_dirs());
    let result = defaults.get(mime).cloned();
    *defaults_cache().write() = Some(CachedDefaults {
        at: Instant::now(),
        defaults,
    });
    result
}

/// Returns the display name of the default application for `path` (e.g. `"Text Editor"`), or `None`.
/// Uses cached `globs2`, `mimeapps.list`, and `.desktop` entries — never spawns subprocesses.
pub fn opens_with(path: &Path) -> Option<String> {
    let mime = mime_for_path_fast(path)?;
    let id = cached_default_desktop_id(&mime)?;
    let dirs = apps::data_dirs();
    let entries = cached_entries(&dirs);
    Some(
        entries
            .iter()
            .find(|e| e.id == id)
            .map(|e| e.name.clone())
            .unwrap_or_else(|| id.strip_suffix(".desktop").unwrap_or(&id).to_string()),
    )
}

#[cfg(test)]
fn opens_with_in(path: &Path, config_dirs: &[PathBuf], data_dirs: &[PathBuf]) -> Option<String> {
    let mime = mime_for_path_fast(path)?;
    let defaults = load_mimeapps_defaults(config_dirs, data_dirs);
    let id = defaults.get(&mime)?;
    let entries = apps::entries_in_with_hidden(data_dirs, true);
    Some(
        entries
            .iter()
            .find(|e| &e.id == id)
            .map(|e| e.name.clone())
            .unwrap_or_else(|| id.strip_suffix(".desktop").unwrap_or(id).to_string()),
    )
}

fn resolve_mime(ext_or_mime: &str) -> Option<String> {
    let s = ext_or_mime.trim();
    if s.is_empty() {
        return None;
    }
    if s.contains('/') {
        return Some(s.to_ascii_lowercase());
    }
    mime_for_ext_fast(s)
}

/// Returns the MIME type (or `.ext` fallback) shared by `items`, for the "Open with" menu.
/// Runs synchronously on the UI thread: uses only the in-memory extension->MIME cache and never
/// spawns `xdg-mime`.
pub fn ext_for_items(items: &[PathBuf]) -> Option<String> {
    let first = items.first()?;
    let ext = first.extension()?.to_str()?.to_ascii_lowercase();
    if ext.is_empty() {
        return None;
    }
    if items.len() == 1 {
        if first.is_dir() {
            return None;
        }
        return mime_for_ext_fast(&ext).or_else(|| Some(format!(".{ext}")));
    }
    if items.iter().all(|p| {
        p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case(&ext))
            && !p.is_dir()
    }) {
        mime_for_ext_fast(&ext).or_else(|| Some(format!(".{ext}")))
    } else {
        None
    }
}

/// Returns the `.desktop` applications that handle `ext_or_mime`, with the default app first.
pub fn handlers(ext_or_mime: &str) -> Vec<crate::openwith::App> {
    let dirs = apps::data_dirs();
    let entries = cached_entries(&dirs);
    let mime = match resolve_mime(ext_or_mime) {
        Some(m) => m,
        None => return Vec::new(),
    };
    let default_id = cached_default_desktop_id(&mime);
    handlers_from_entries(&mime, entries, default_id.as_deref())
}

fn handlers_from_entries(
    mime: &str,
    entries: Vec<apps::Entry>,
    default_id: Option<&str>,
) -> Vec<crate::openwith::App> {
    let super_wildcard = mime.split_once('/').map(|(t, _)| format!("{t}/*"));

    let mut matched: Vec<apps::Entry> = entries
        .into_iter()
        .filter(|e| {
            e.mime_types
                .iter()
                .any(|m| m == mime || super_wildcard.as_ref().is_some_and(|w| m == w))
        })
        .collect();

    if let Some(def) = default_id {
        if let Some(pos) = matched.iter().position(|e| e.id == def) {
            let entry = matched.remove(pos);
            matched.insert(0, entry);
        }
    }

    matched
        .into_iter()
        .map(|e| crate::openwith::App {
            name: e.name,
            icon_location: e.id,
            icon_index: 0,
            icon: None,
        })
        .collect()
}

/// Launches the `.desktop` application named `name` (or matching `.desktop` id) with `items`.
pub fn invoke(ext_or_mime: &str, name: &str, items: &[PathBuf]) -> anyhow::Result<()> {
    let dirs = apps::data_dirs();
    let entries = cached_entries(&dirs);
    invoke_in(ext_or_mime, name, items, &dirs, &entries)
}

fn invoke_in(
    ext_or_mime: &str,
    name: &str,
    items: &[PathBuf],
    dirs: &[PathBuf],
    entries: &[apps::Entry],
) -> anyhow::Result<()> {
    let items = &crate::listing::real_paths(items);
    if items.is_empty() {
        anyhow::bail!("no items to open");
    }
    let mime = resolve_mime(ext_or_mime);
    let super_wildcard = mime
        .as_deref()
        .and_then(|m| m.split_once('/').map(|(t, _)| format!("{t}/*")));

    let entry = entries
        .iter()
        .find(|e| e.id == name)
        .or_else(|| {
            mime.as_deref().and_then(|m| {
                entries.iter().find(|e| {
                    e.name == name
                        && e.mime_types
                            .iter()
                            .any(|mt| mt == m || super_wildcard.as_ref().is_some_and(|w| mt == w))
                })
            })
        })
        .or_else(|| entries.iter().find(|e| e.name == name))
        .ok_or_else(|| anyhow::anyhow!("{name}: application not found"))?;

    launch_entry(dirs, entry, items)
}

fn sanitize_dialog_entries<'a>(entries: &'a [apps::Entry], mime: Option<&str>) -> Vec<&'a apps::Entry> {
    let mut ordered: Vec<&apps::Entry> = Vec::with_capacity(entries.len());
    let valid = |e: &&apps::Entry| {
        !e.name.is_empty()
            && !e.id.is_empty()
            && !has_control_bytes(e.name.as_bytes())
            && !has_control_bytes(e.id.as_bytes())
    };
    if let Some(m) = mime {
        for e in entries.iter().filter(valid) {
            if e.mime_types.iter().any(|mt| mt == m) {
                ordered.push(e);
            }
        }
    }
    for e in entries.iter().filter(valid) {
        if !ordered.iter().any(|o| o.id == e.id) {
            ordered.push(e);
        }
    }
    ordered
}

fn build_chooser_args(tool: &str, ordered: &[&apps::Entry], set_default: bool) -> Vec<String> {
    let (title, prompt_text) = if set_default {
        (
            "Change default application",
            "Choose the new default application for this file type (this will update your desktop default):",
        )
    } else {
        ("Open with", "Choose an application to open this file:")
    };
    let mut args = Vec::new();
    if tool == "zenity" {
        args.extend([
            "--list".into(),
            format!("--title={title}"),
            format!("--text={prompt_text}"),
            "--column=Application".into(),
            "--column=ID".into(),
            "--hide-column=2".into(),
            "--print-column=2".into(),
            "--width=420".into(),
            "--height=480".into(),
            "--".into(),
        ]);
        for e in ordered {
            args.push(e.name.clone());
            args.push(e.id.clone());
        }
    } else {
        args.extend([
            "--title".into(),
            title.into(),
            "--menu".into(),
            prompt_text.into(),
            "--".into(),
        ]);
        for e in ordered {
            args.push(e.id.clone());
            args.push(e.name.clone());
        }
    }
    args
}

/// Shows an application chooser (`zenity` or `kdialog`) for `path` and launches the picked app.
/// When `set_default` is `true` ("Change default application"), explicitly informs the user in the
/// dialog text and updates the desktop default via `xdg-mime default`.
fn choose_and_open(path: &Path, set_default: bool) -> anyhow::Result<()> {
    let path_env = std::env::var_os("PATH");
    choose_and_open_in(path, set_default, &apps::data_dirs(), path_env.as_deref())
}

fn choose_and_open_in(
    path: &Path,
    set_default: bool,
    dirs: &[PathBuf],
    path_env: Option<&OsStr>,
) -> anyhow::Result<()> {
    let path = &crate::listing::resolve(path);
    // Reject broken symlinks and missing files before showing any dialog.
    let _ = std::fs::metadata(path).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    let canonical = std::fs::canonicalize(path).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;

    let all_entries = apps::entries_in(dirs);
    if all_entries.is_empty() {
        anyhow::bail!("no desktop applications found");
    }

    let mime = mime_for_path_fast(&canonical);
    let ordered = sanitize_dialog_entries(&all_entries, mime.as_deref());
    if ordered.is_empty() {
        anyhow::bail!("no desktop applications found");
    }

    let picked_id = if let Some(zenity) = find_on_path("zenity", path_env) {
        let mut cmd = Command::new(zenity);
        cmd.args(build_chooser_args("zenity", &ordered, set_default))
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        if let Some(p) = path_env {
            cmd.env("PATH", p);
        }
        let out = cmd.output()?;
        if !out.status.success() {
            return Ok(());
        }
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    } else if let Some(kdialog) = find_on_path("kdialog", path_env) {
        let mut cmd = Command::new(kdialog);
        cmd.args(build_chooser_args("kdialog", &ordered, set_default))
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        if let Some(p) = path_env {
            cmd.env("PATH", p);
        }
        let out = cmd.output()?;
        if !out.status.success() {
            return Ok(());
        }
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    } else {
        anyhow::bail!("no application chooser available (install zenity or kdialog)");
    };

    if picked_id.is_empty() {
        return Ok(());
    }
    let entry = all_entries
        .iter()
        .find(|e| e.id == picked_id)
        .ok_or_else(|| anyhow::anyhow!("{picked_id}: application not found"))?;

    if set_default {
        if let Some(m) = &mime {
            if !entry.id.starts_with('-')
                && !m.starts_with('-')
                && !has_control_bytes(entry.id.as_bytes())
                && !has_control_bytes(m.as_bytes())
            {
                if let Some(xdg_mime) = find_on_path("xdg-mime", path_env) {
                    let mut cmd = Command::new(xdg_mime);
                    cmd.args(["default", &entry.id, m])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null());
                    if let Some(p) = path_env {
                        cmd.env("PATH", p);
                    }
                    let status = cmd.status().map_err(|e| anyhow::anyhow!("xdg-mime default: {e}"))?;
                    if !status.success() {
                        anyhow::bail!("xdg-mime default failed for {} ({m})", entry.id);
                    }
                    invalidate_caches();
                }
            }
        }
    }

    launch_entry(dirs, entry, &[canonical])
}

/// Opens the desktop's "Open with" chooser for `path` and launches the selected application.
/// Does NOT modify the user's default application.
pub fn open_with(path: &Path) -> anyhow::Result<()> {
    choose_and_open(path, false)
}

/// Opens the desktop's "Change default application" chooser for `path`, updates the default via
/// `xdg-mime default`, and launches the selected application.
pub fn open_with_dialog(_owner: isize, path: &Path) -> anyhow::Result<()> {
    choose_and_open(path, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rf-open-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn write_executable(path: &Path, body: &str) {
        std::fs::write(path, body).unwrap();
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).unwrap();
    }

    fn wait_for_non_empty(path: &Path) -> String {
        for _ in 0..200 {
            if let Ok(s) = std::fs::read_to_string(path) {
                if !s.trim().is_empty() {
                    return s;
                }
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        std::fs::read_to_string(path).unwrap_or_default()
    }

    #[test]
    fn open_by_a_shown_name_hands_the_real_bytes_to_xdg_open() {
        use std::os::unix::ffi::OsStrExt;
        let d = scratch("xdg-open-raw");
        let bin = d.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let log_file = d.join("received.log");
        write_executable(&bin.join("xdg-open"), &format!("#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"{}\"\n", log_file.display()));
        let real = d.join(OsStr::from_bytes(b"n\xff.txt"));
        std::fs::write(&real, b"x").unwrap();
        open_with_env_path(&d.join("n\\xFF.txt"), Some(bin.as_os_str()), None).unwrap();
        let mut got = Vec::new();
        for _ in 0..200 {
            got = std::fs::read(&log_file).unwrap_or_default();
            if !got.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(got.windows(6).any(|w| w == b"n\xff.txt"), "{:?}", String::from_utf8_lossy(&got));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn open_passes_txt_and_mp4_with_spaces_and_non_ascii_intact_to_xdg_open() {
        let d = scratch("xdg-open-ok");
        let bin = d.join("bin");
        let files = d.join("files");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&files).unwrap();

        let log_file = d.join("received.log");
        let xdg = bin.join("xdg-open");
        write_executable(
            &xdg,
            &format!("#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"{}\"\n", log_file.display()),
        );

        let txt = files.join("nota con espacios y ñ.txt");
        let mp4 = files.join("vídeo prueba café.mp4");
        std::fs::write(&txt, b"hola").unwrap();
        std::fs::write(&mp4, b"mp4bytes").unwrap();

        open_with_env_path(&txt, Some(bin.as_os_str()), None).unwrap();
        open_with_env_path(&mp4, Some(bin.as_os_str()), None).unwrap();

        // Wait until both lines are written (atomic append).
        let mut logged = String::new();
        for _ in 0..200 {
            if let Ok(s) = std::fs::read_to_string(&log_file) {
                if s.lines().count() >= 2 {
                    logged = s;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let mut lines: Vec<&str> = logged.lines().collect();
        lines.sort();
        let mut expected = vec![
            std::fs::canonicalize(&txt).unwrap().to_string_lossy().into_owned(),
            std::fs::canonicalize(&mp4).unwrap().to_string_lossy().into_owned(),
        ];
        expected.sort();
        assert_eq!(lines, expected);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn open_falls_back_to_gio_with_double_dash_and_skips_non_exec_xdg_open() {
        let d = scratch("gio-fallback");
        let bin = d.join("bin");
        std::fs::create_dir_all(&bin).unwrap();

        // Non-executable xdg-open on PATH must be skipped!
        std::fs::write(bin.join("xdg-open"), "#!/bin/sh\nexit 99\n").unwrap();

        let log_file = d.join("gio.log");
        write_executable(
            &bin.join("gio"),
            &format!("#!/bin/sh\nprintf '%s|%s|%s\\n' \"$1\" \"$2\" \"$3\" >> \"{}\"\n", log_file.display()),
        );

        let txt = d.join("-leading-dash.txt");
        std::fs::write(&txt, b"hi").unwrap();

        open_with_env_path(&txt, Some(bin.as_os_str()), None).unwrap();
        let logged = wait_for_non_empty(&log_file);
        let canon = std::fs::canonicalize(&txt).unwrap();
        assert_eq!(logged.trim(), format!("open|--|{}", canon.display()));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn open_never_blocks_and_reports_fast_failure_asynchronously_without_stderr_deadlock() {
        let d = scratch("nonblock-async-err");
        let bin = d.join("bin");
        std::fs::create_dir_all(&bin).unwrap();

        // Slow opener that writes >100 KiB to stderr (would deadlock an undrained pipe) and sleeps 2s.
        write_executable(
            &bin.join("xdg-open"),
            "#!/bin/sh\nhead -c 131072 /dev/zero | tr '\\0' 'x' >&2\nsleep 2\n",
        );
        let sample = d.join("sample.txt");
        std::fs::write(&sample, b"hi").unwrap();

        let t0 = Instant::now();
        open_with_env_path(&sample, Some(bin.as_os_str()), None).unwrap();
        // Must return immediately without blocking for 1500 ms.
        assert!(t0.elapsed() < Duration::from_millis(300), "open blocked for {:?}", t0.elapsed());

        // Fast-failing opener must trigger the async error callback.
        let bin_fail = d.join("bin_fail");
        std::fs::create_dir_all(&bin_fail).unwrap();
        write_executable(&bin_fail.join("xdg-open"), "#!/bin/sh\necho 'boom stderr' >&2\nexit 4\n");

        let (tx, rx) = mpsc::channel();
        let cb: OpenErrorCallback = Arc::new(move |_p, msg| {
            let _ = tx.send(msg);
        });
        open_with_env_path(&sample, Some(bin_fail.as_os_str()), Some(cb)).unwrap();
        let msg = rx.recv_timeout(Duration::from_secs(2)).expect("expected async error callback");
        assert!(msg.contains("boom stderr"), "{msg}");

        // Missing file and missing opener still fail synchronously.
        let missing = d.join("does_not_exist.txt");
        let err_missing = open_with_env_path(&missing, Some(bin.as_os_str()), None).unwrap_err();
        let empty = d.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let err_no_opener = open_with_env_path(&sample, Some(empty.as_os_str()), None).unwrap_err();
        assert!(err_missing.to_string().contains("does_not_exist.txt"), "{err_missing}");
        assert!(err_no_opener.to_string().contains("no desktop opener found"), "{err_no_opener}");

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn open_rejects_broken_symlinks() {
        let d = scratch("broken-symlink");
        let bin = d.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        write_executable(&bin.join("xdg-open"), "#!/bin/sh\nexit 0\n");

        let link = d.join("broken.txt");
        std::os::unix::fs::symlink(d.join("nonexistent-target.txt"), &link).unwrap();

        let err = open_with_env_path(&link, Some(bin.as_os_str()), None).unwrap_err();
        assert!(err.to_string().contains("broken.txt"), "{err}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn open_enforces_url_allowlist_control_chars_and_local_file_precedence() {
        let d = scratch("url-rules");
        let bin = d.join("bin");
        std::fs::create_dir_all(&bin).unwrap();

        let log_file = d.join("url.log");
        write_executable(
            &bin.join("xdg-open"),
            &format!("#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"{}\"\n", log_file.display()),
        );

        // Allowlisted URLs work.
        open_with_env_path(Path::new("https://example.com/docs?q=1"), Some(bin.as_os_str()), None).unwrap();
        assert!(wait_for_non_empty(&log_file).contains("https://example.com/docs?q=1"));

        // Dangerous/unknown schemes are rejected.
        for bad in [
            "javascript:alert(1)",
            "javascript://alert(1)",
            "ssh://evil.example/host",
            "smb://server/share",
            "steam://run/123",
            "https://example.com/\nfoo",
            "file:///nonexistent/path/to/nothing.txt",
        ] {
            assert!(
                open_with_env_path(Path::new(bad), Some(bin.as_os_str()), None).is_err(),
                "expected {bad} to be rejected"
            );
        }

        // file:// works when the local target exists (and is not executable).
        let local = d.join("hello world.txt");
        std::fs::write(&local, b"hi").unwrap();
        let uri = path_to_file_uri(&local);
        let log2 = d.join("url2.log");
        write_executable(
            &bin.join("xdg-open"),
            &format!("#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"{}\"\n", log2.display()),
        );
        open_with_env_path(Path::new(&uri), Some(bin.as_os_str()), None).unwrap();
        let got = wait_for_non_empty(&log2);
        assert_eq!(got.trim(), std::fs::canonicalize(&local).unwrap().display().to_string());

        // Local file named `mailto:nota.txt` opens as a local file, not a mailto URI.
        let mailto_file = d.join("mailto:nota.txt");
        std::fs::write(&mailto_file, b"content").unwrap();
        let log3 = d.join("url3.log");
        write_executable(
            &bin.join("xdg-open"),
            &format!("#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"{}\"\n", log3.display()),
        );
        open_with_env_path(&mailto_file, Some(bin.as_os_str()), None).unwrap();
        let got3 = wait_for_non_empty(&log3);
        assert_eq!(got3.trim(), std::fs::canonicalize(&mailto_file).unwrap().display().to_string());

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn open_blocks_binaries_desktop_and_appimage_but_allows_media_scripts_and_directories() {
        let d = scratch("exec-guard");
        let bin = d.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        write_executable(&bin.join("xdg-open"), "#!/bin/sh\nexit 0\n");

        // Directory has +x bit and must be allowed.
        let sub = d.join("folder");
        std::fs::create_dir_all(&sub).unwrap();
        open_with_env_path(&sub, Some(bin.as_os_str()), None).unwrap();

        // A native binary (ELF + exec bit) must be blocked.
        let bin_file = d.join("tool");
        std::fs::write(&bin_file, b"\x7fELF\x02\x01\x01\0").unwrap();
        std::fs::set_permissions(&bin_file, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let e1 = open_with_env_path(&bin_file, Some(bin.as_os_str()), None).unwrap_err();
        assert!(e1.to_string().contains("Archivo ejecutable: confirma"), "{e1}");

        // .desktop and .AppImage are blocked even without the exec bit.
        for name in ["evil.desktop", "app.AppImage"] {
            let f = d.join(name);
            std::fs::write(&f, b"data").unwrap();
            let err = open_with_env_path(&f, Some(bin.as_os_str()), None).unwrap_err();
            assert!(err.to_string().contains("Archivo ejecutable: confirma"), "{name}: {err}");
        }

        // Media and scripts open, even with the exec bit set (NTFS/exFAT mounts mark everything executable).
        for name in ["movie.mp4", "run.sh", "notes.txt"] {
            let f = d.join(name);
            std::fs::write(&f, b"data").unwrap();
            std::fs::set_permissions(&f, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
            open_with_env_path(&f, Some(bin.as_os_str()), None).unwrap_or_else(|e| panic!("{name}: {e}"));
        }

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn exec_argv_follows_desktop_entry_spec_and_blocks_sh_c_injection() {
        // Escapes, quotes, and empty quoted argument preservation.
        assert_eq!(
            exec_argv_with_files(r#""/opt/My \"App\"/bin" "" %f"#, "", "App", "", &[Path::new("/tmp/a.txt")]).unwrap(),
            vec![r#"/opt/My "App"/bin"#, "", "/tmp/a.txt"]
        );
        assert_eq!(
            exec_argv_with_files(r#"/opt/My\ App/run --flag %%f %f"#, "", "App", "", &[Path::new("/tmp/a.txt")]).unwrap(),
            vec!["/opt/My App/run", "--flag", "%f", "/tmp/a.txt"]
        );

        // %%f is NOT single_only.
        assert!(!exec_is_single_only("tool %%f"));
        assert!(exec_is_single_only("tool %f"));
        assert!(!exec_is_single_only("tool %F"));

        // %u / %U produce percent-encoded file:// URIs (handles #, ?, spaces).
        assert_eq!(
            exec_argv_with_files("mpv --quiet %U", "", "MPV", "", &[Path::new("/tmp/a #1?b.mp4"), Path::new("/tmp/c.mp4")]).unwrap(),
            vec!["mpv", "--quiet", "file:///tmp/a%20%231%3Fb.mp4", "file:///tmp/c.mp4"]
        );

        // Embedded %F repeats the argument for all targets.
        assert_eq!(
            exec_argv_with_files("app --file=%F", "", "App", "", &[Path::new("/tmp/1.txt"), Path::new("/tmp/2.txt")]).unwrap(),
            vec!["app", "--file=/tmp/1.txt", "--file=/tmp/2.txt"]
        );

        // Embedded %f with no targets omits the dangling flag.
        assert_eq!(
            exec_argv_with_files("app --file=%f", "", "App", "", &[]).unwrap(),
            vec!["app"]
        );

        // sh -c "cmd '%f'" must NEVER interpolate the filename into the shell string.
        let evil = Path::new("/tmp/$(touch /tmp/pwned)'`id`.txt");
        let argv = exec_argv_with_files(r#"sh -c "cat '%f'""#, "", "Cat", "", &[evil]).unwrap();
        assert_eq!(argv, vec!["sh", "-c", r#"cat "$1""#, "_", "/tmp/$(touch /tmp/pwned)'`id`.txt"]);
        assert!(exec_is_single_only(r#"sh -c "cat '%f'""#));

        // Terminal=true wrapping.
        assert_eq!(wrap_in_terminal("gnome-terminal", vec!["vim".into(), "/tmp/a".into()]), vec!["gnome-terminal", "--", "vim", "/tmp/a"]);
        assert_eq!(wrap_in_terminal("x-terminal-emulator", vec!["vim".into()]), vec!["x-terminal-emulator", "-e", "vim"]);
        assert_eq!(wrap_in_terminal("wezterm", vec!["vim".into()]), vec!["wezterm", "start", "--", "vim"]);
    }

    #[test]
    fn chooser_separates_options_with_double_dash_and_only_sets_default_in_dialog_mode() {
        let d = scratch("chooser");
        let bin = d.join("bin");
        let data_dir = d.join("xdg_data");
        let apps_dir = data_dir.join("applications");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&apps_dir).unwrap();

        let launched_log = d.join("launched.log");
        let xdg_mime_log = d.join("xdg_mime.log");
        let zenity_log = d.join("zenity.log");

        let runner = bin.join("my-app");
        write_executable(
            &runner,
            &format!("#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"{}\"\n", launched_log.display()),
        );
        write_executable(
            &bin.join("xdg-mime"),
            &format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"{}\"\nexit 0\n", xdg_mime_log.display()),
        );
        write_executable(
            &bin.join("zenity"),
            &format!("#!/bin/sh\nprintf '%s\\n' \"$*\" > \"{}\"\necho my-app.desktop\n", zenity_log.display()),
        );

        std::fs::write(
            apps_dir.join("my-app.desktop"),
            format!("[Desktop Entry]\nType=Application\nName=-Dash App\nExec={} %f\nMimeType=text/plain;\n", runner.display()),
        )
        .unwrap();

        let txt = d.join("doc.txt");
        std::fs::write(&txt, b"hello").unwrap();

        // open_with (set_default = false): must NOT call xdg-mime default, must include `--`.
        choose_and_open_in(&txt, false, &[data_dir.clone()], Some(bin.as_os_str())).unwrap();
        let z_args = std::fs::read_to_string(&zenity_log).unwrap();
        assert!(z_args.contains("-- -Dash App"), "zenity args missing -- separator: {z_args}");
        assert!(z_args.contains("--title=Open with"), "{z_args}");
        assert!(!xdg_mime_log.exists(), "open_with must not call xdg-mime default");

        // open_with_dialog (set_default = true): dialog says Change default application and calls xdg-mime default.
        choose_and_open_in(&txt, true, &[data_dir], Some(bin.as_os_str())).unwrap();
        let z_args2 = std::fs::read_to_string(&zenity_log).unwrap();
        assert!(z_args2.contains("Change default application"), "{z_args2}");
        let mime_call = wait_for_non_empty(&xdg_mime_log);
        assert_eq!(mime_call.trim(), "default my-app.desktop text/plain");

        let launched = wait_for_non_empty(&launched_log);
        assert_eq!(launched.lines().next().unwrap().trim(), std::fs::canonicalize(&txt).unwrap().display().to_string());

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn opens_with_handlers_and_invoke_use_mimeapps_without_subprocesses() {
        let d = scratch("openwith-cached");
        let bin = d.join("bin");
        let cfg_dir = d.join("xdg_config");
        let data_dir = d.join("xdg_data");
        let apps_dir = data_dir.join("applications");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::create_dir_all(&apps_dir).unwrap();

        let log_file = d.join("invoked.log");
        let runner = bin.join("fake-editor");
        write_executable(
            &runner,
            &format!("#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"{}\"\n", log_file.display()),
        );

        std::fs::write(
            cfg_dir.join("mimeapps.list"),
            "[Default Applications]\ntext/plain=fake-editor.desktop;\n",
        )
        .unwrap();
        std::fs::write(
            apps_dir.join("a-other.desktop"),
            format!("[Desktop Entry]\nType=Application\nName=AAA Other\nExec={} %F\nMimeType=text/*;\n", runner.display()),
        )
        .unwrap();
        std::fs::write(
            apps_dir.join("fake-editor.desktop"),
            format!("[Desktop Entry]\nType=Application\nName=Fake Editor\nExec={} %F\nMimeType=text/plain;\n", runner.display()),
        )
        .unwrap();

        let txt1 = d.join("hola mundo.txt");
        let txt2 = d.join("otro.txt");
        std::fs::write(&txt1, b"hello").unwrap();
        std::fs::write(&txt2, b"world").unwrap();

        // Multi-file ext_for_items resolves common MIME without subprocesses.
        assert_eq!(ext_for_items(&[txt1.clone(), txt2.clone()]).as_deref(), Some("text/plain"));
        assert_eq!(ext_for_items(&[d.join("a.docx"), d.join("b.docx")]).as_deref(), Some("application/vnd.openxmlformats-officedocument.wordprocessingml.document"));

        let default_name = opens_with_in(&txt1, &[cfg_dir], &[data_dir.clone()]);
        assert_eq!(default_name.as_deref(), Some("Fake Editor"));

        // Default app is sorted first even though "AAA Other" sorts alphabetically before "Fake Editor".
        let entries = apps::entries_in_with_hidden(&[data_dir.clone()], true);
        let list = handlers_from_entries("text/plain", entries.clone(), Some("fake-editor.desktop"));
        assert_eq!(
            list.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(),
            vec!["Fake Editor", "AAA Other"]
        );

        invoke_in("text/plain", "Fake Editor", &[txt1.clone()], &[data_dir], &entries).unwrap();
        let got = wait_for_non_empty(&log_file);
        assert_eq!(got.trim(), std::fs::canonicalize(&txt1).unwrap().display().to_string());

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn desktop_path_and_hidden_shadowing_and_open_in_canonicalization_work() {
        let d = scratch("path-hidden-canon");
        let work_dir = d.join("custom_workdir");
        let sub = d.join("sub");
        let hi_dir = d.join("hi_xdg");
        let lo_dir = d.join("lo_xdg");
        std::fs::create_dir_all(&work_dir).unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(hi_dir.join("applications")).unwrap();
        std::fs::create_dir_all(lo_dir.join("applications")).unwrap();

        let log_file = d.join("pwd.log");
        let runner = d.join("record-pwd.sh");
        write_executable(
            &runner,
            &format!("#!/bin/sh\nprintf '%s|%s\\n' \"$PWD\" \"$1\" > \"{}\"\n", log_file.display()),
        );

        // User-level Hidden=true must shadow the system-level entry with the same id.
        std::fs::write(
            hi_dir.join("applications").join("shadowed.desktop"),
            "[Desktop Entry]\nType=Application\nName=Shadowed\nExec=true\nHidden=true\n",
        )
        .unwrap();
        std::fs::write(
            lo_dir.join("applications").join("shadowed.desktop"),
            "[Desktop Entry]\nType=Application\nName=Shadowed\nExec=true\n",
        )
        .unwrap();
        std::fs::write(
            hi_dir.join("applications").join("with-path.desktop"),
            format!(
                "[Desktop Entry]\nType=Application\nName=WithPath\nExec={} %f\nPath={}\nMimeType=text/plain;\n",
                runner.display(),
                work_dir.display()
            ),
        )
        .unwrap();

        let dirs = vec![hi_dir, lo_dir];
        let entries = apps::entries_in_with_hidden(&dirs, true);
        assert!(!entries.iter().any(|e| e.id == "shadowed.desktop"), "Hidden=true must shadow lower dir");

        let doc = sub.join("doc.txt");
        std::fs::write(&doc, b"ok").unwrap();
        let entry = entries.iter().find(|e| e.id == "with-path.desktop").unwrap();
        launch_entry(&dirs, entry, &[doc.clone()]).unwrap();

        let got = wait_for_non_empty(&log_file);
        let expected_pwd = std::fs::canonicalize(&work_dir).unwrap();
        let expected_doc = std::fs::canonicalize(&doc).unwrap();
        assert_eq!(got.trim(), format!("{}|{}", expected_pwd.display(), expected_doc.display()));

        // open_in rejects broken symlinks.
        let broken = d.join("broken_open_in.txt");
        std::os::unix::fs::symlink(d.join("missing.txt"), &broken).unwrap();
        assert!(open_in(runner.to_str().unwrap(), &broken).is_err());

        let _ = std::fs::remove_dir_all(&d);
    }
}
