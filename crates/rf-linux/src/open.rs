//! Opening files, folders, and URLs on Linux via XDG desktop tools (`xdg-open`, `gio`, `xdg-mime`, and `.desktop` entries).

use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::platform::apps;

/// Maximum time [`open`] waits for `xdg-open` / `gio` to report an immediate launch error before
/// detaching a background reaper thread so the UI thread is never blocked.
const OPENER_WAIT: Duration = Duration::from_millis(1500);
const OPENER_POLL: Duration = Duration::from_millis(15);

fn find_on_path(program: &str, path_env: Option<&OsStr>) -> Option<PathBuf> {
    let paths = path_env?;
    std::env::split_paths(paths)
        .map(|d| d.join(program))
        .find(|p| p.is_file())
}

/// Returns `true` when `s` looks like a URI with a scheme (`https://...`, `mailto:...`, `file://...`).
pub(crate) fn is_uri(s: &str) -> bool {
    let Some((scheme, rest)) = s.split_once(':') else {
        return false;
    };
    !scheme.is_empty()
        && !rest.is_empty()
        && scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        && (rest.starts_with("//") || scheme.eq_ignore_ascii_case("mailto"))
}

/// Opens a file, folder, or URL with the desktop's default application (`xdg-open`, or `gio open` if
/// `xdg-open` is not on `$PATH`).
pub fn open(path: &Path) -> anyhow::Result<()> {
    let path_env = std::env::var_os("PATH");
    open_with_env_path(path, path_env.as_deref())
}

fn open_with_env_path(path: &Path, path_env: Option<&OsStr>) -> anyhow::Result<()> {
    let target = path.as_os_str();
    let is_url = path.to_str().is_some_and(is_uri);
    if !is_url {
        if let Err(e) = std::fs::symlink_metadata(path) {
            anyhow::bail!("{}: {e}", path.display());
        }
    }

    let (program, args): (PathBuf, Vec<&OsStr>) = if let Some(p) = find_on_path("xdg-open", path_env) {
        (p, vec![target])
    } else if let Some(p) = find_on_path("gio", path_env) {
        (p, vec![OsStr::new("open"), target])
    } else {
        anyhow::bail!("no desktop opener found (neither xdg-open nor gio is installed)");
    };

    run_opener(&program, &args, path, path_env)
}

fn run_opener(program: &Path, args: &[&OsStr], target: &Path, path_env: Option<&OsStr>) -> anyhow::Result<()> {
    let name = program.file_name().and_then(|n| n.to_str()).unwrap_or("opener");
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if let Some(p) = path_env {
        cmd.env("PATH", p);
    }
    let mut child = cmd.spawn().map_err(|e| anyhow::anyhow!("{name}: {e}"))?;

    let deadline = Instant::now() + OPENER_WAIT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(());
                }
                let mut stderr = String::new();
                if let Some(mut err_pipe) = child.stderr.take() {
                    let mut buf = [0u8; 4096];
                    if let Ok(n) = err_pipe.read(&mut buf) {
                        stderr = String::from_utf8_lossy(&buf[..n]).trim().to_string();
                    }
                }
                return Err(format_opener_error(name, status.code(), &stderr, target));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    // Long-running handler that did not fork: reap in background so we never block UI or leave a zombie.
                    std::thread::spawn(move || {
                        let _ = child.wait();
                    });
                    return Ok(());
                }
                std::thread::sleep(OPENER_POLL);
            }
            Err(e) => anyhow::bail!("{name}: {e}"),
        }
    }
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

/// Expands a `.desktop` `Exec=` line into argv, substituting `%f`, `%F`, `%u`, `%U`, `%i`, `%c`, `%k`, and `%%`.
/// If none of `%f`/`%F`/`%u`/`%U` appear in `exec` and `targets` is non-empty, `targets` are appended at the end.
pub(crate) fn exec_argv_with_files(
    exec: &str,
    icon: &str,
    name: &str,
    desktop_file: &str,
    targets: &[&str],
) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut used_target = false;

    for w in crate::thumbnails::split_args(exec) {
        if w == "%F" || w == "%U" {
            used_target = true;
            for t in targets {
                out.push((*t).to_string());
            }
            continue;
        }
        if w == "%f" || w == "%u" {
            used_target = true;
            if let Some(first) = targets.first() {
                out.push((*first).to_string());
            }
            continue;
        }

        let mut word = String::new();
        let mut chars = w.chars();
        while let Some(c) = chars.next() {
            if c != '%' {
                word.push(c);
                continue;
            }
            match chars.next() {
                Some('f' | 'u') => {
                    used_target = true;
                    if let Some(first) = targets.first() {
                        word.push_str(first);
                    }
                }
                Some('F' | 'U') => {
                    used_target = true;
                    if let Some(first) = targets.first() {
                        word.push_str(first);
                    }
                }
                Some('i') if w == "%i" => {
                    if !icon.is_empty() {
                        out.push("--icon".into());
                        out.push(icon.into());
                    }
                }
                Some('c') => word.push_str(name),
                Some('k') => word.push_str(desktop_file),
                Some('%') => word.push('%'),
                Some('d' | 'D' | 'n' | 'N' | 'v' | 'm') => {}
                Some(other) => {
                    word.push('%');
                    word.push(other);
                }
                None => word.push('%'),
            }
        }
        if !word.is_empty() {
            out.push(word);
        }
    }

    if !used_target && !targets.is_empty() {
        for t in targets {
            out.push((*t).to_string());
        }
    }

    (!out.is_empty()).then_some(out)
}

fn spawn_detached(argv: &[String], dir: Option<&Path>) -> anyhow::Result<()> {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(d) = dir.filter(|d| d.is_dir()) {
        cmd.current_dir(d);
    }
    let mut child = cmd.spawn().map_err(|e| anyhow::anyhow!("{}: {e}", argv[0]))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Runs a program with an argument string in an optional working directory, detached from the UI.
pub fn run_program(program: &Path, args: &str, dir: Option<&Path>) -> anyhow::Result<()> {
    let mut argv = vec![program.to_string_lossy().into_owned()];
    argv.extend(crate::thumbnails::split_args(args));
    spawn_detached(&argv, dir)
}

/// Opens `file` using `program` (either a `.desktop` id or an executable name/path).
pub fn open_in(program: &str, file: &Path) -> anyhow::Result<()> {
    let program = program.trim();
    if program.is_empty() {
        anyhow::bail!("empty program");
    }
    if program.ends_with(".desktop") {
        let dirs = apps::data_dirs();
        if let Some(entry) = apps::entries_in(&dirs).into_iter().find(|e| e.id == program) {
            return launch_entry(&dirs, &entry, &[file.to_path_buf()]);
        }
        anyhow::bail!("{program}: desktop entry not found");
    }
    let file_str = file.to_string_lossy().into_owned();
    let argv = vec![program.to_string(), file_str];
    spawn_detached(&argv, file.parent())
}

fn launch_entry(dirs: &[PathBuf], entry: &apps::Entry, items: &[PathBuf]) -> anyhow::Result<()> {
    let desktop_file = find_desktop_file(dirs, &entry.id)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let targets: Vec<String> = items.iter().map(|p| p.to_string_lossy().into_owned()).collect();
    let target_refs: Vec<&str> = targets.iter().map(String::as_str).collect();

    // If the entry only takes a single file (%f / %u) and multiple files were passed, launch once per file.
    let single_only = (entry.exec.contains("%f") || entry.exec.contains("%u"))
        && !entry.exec.contains("%F")
        && !entry.exec.contains("%U");

    if single_only && target_refs.len() > 1 {
        for (idx, t) in target_refs.iter().enumerate() {
            let argv = exec_argv_with_files(&entry.exec, &entry.icon, &entry.name, &desktop_file, &[*t])
                .ok_or_else(|| anyhow::anyhow!("{}: empty Exec=", entry.id))?;
            spawn_detached(&argv, items.get(idx).and_then(|p| p.parent()))?;
        }
        return Ok(());
    }

    let argv = exec_argv_with_files(&entry.exec, &entry.icon, &entry.name, &desktop_file, &target_refs)
        .ok_or_else(|| anyhow::anyhow!("{}: empty Exec=", entry.id))?;
    spawn_detached(&argv, items.first().and_then(|p| p.parent()))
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

/// Fallback MIME type by file extension when `xdg-mime` is unavailable or returns a generic type.
fn mime_from_ext(ext: &str) -> Option<&'static str> {
    let ext = ext.trim_start_matches('.').to_ascii_lowercase();
    Some(match ext.as_str() {
        "txt" | "log" | "cfg" | "conf" | "ini" | "rs" | "py" | "js" | "ts" | "c" | "cpp" | "h" | "sh" | "toml" | "yaml" | "yml" => "text/plain",
        "md" | "markdown" => "text/markdown",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "json" => "application/json",
        "xml" => "application/xml",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "tar" => "application/x-tar",
        "gz" => "application/gzip",
        "7z" => "application/x-7z-compressed",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "flac" => "audio/flac",
        "mp4" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "avi" => "video/x-msvideo",
        "mov" => "video/quicktime",
        _ => return None,
    })
}

/// Queries the MIME type of `path` using `xdg-mime query filetype`, falling back to extension mapping.
pub(crate) fn mime_for_path(path: &Path) -> Option<String> {
    let path_env = std::env::var_os("PATH");
    mime_for_path_with_env(path, path_env.as_deref())
}

fn mime_for_path_with_env(path: &Path, path_env: Option<&OsStr>) -> Option<String> {
    if path.is_dir() {
        return Some("inode/directory".into());
    }
    if let Some(xdg_mime) = find_on_path("xdg-mime", path_env) {
        let mut cmd = Command::new(xdg_mime);
        cmd.args(["query", "filetype"])
            .arg(path)
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        if let Some(p) = path_env {
            cmd.env("PATH", p);
        }
        if let Ok(out) = cmd.output() {
            if out.status.success() {
                let mime = String::from_utf8_lossy(&out.stdout).trim().to_ascii_lowercase();
                if !mime.is_empty() && mime != "application/octet-stream" {
                    return Some(mime);
                }
            }
        }
    }
    path.extension()
        .and_then(|e| e.to_str())
        .and_then(mime_from_ext)
        .map(str::to_string)
}

fn default_desktop_id(mime: &str, path_env: Option<&OsStr>) -> Option<String> {
    let xdg_mime = find_on_path("xdg-mime", path_env)?;
    let mut cmd = Command::new(xdg_mime);
    cmd.args(["query", "default", mime])
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    if let Some(p) = path_env {
        cmd.env("PATH", p);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!id.is_empty()).then_some(id)
}

fn desktop_display_name(dirs: &[PathBuf], id: &str) -> Option<String> {
    let path = find_desktop_file(dirs, id)?;
    let text = std::fs::read_to_string(path).ok()?;
    let mut in_entry = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            if k.trim() == "Name" {
                let name = v.trim();
                if !name.is_empty() {
                    return Some(name.to_string());
                }
            }
        }
    }
    None
}

/// Returns the display name of the default application for `path` (e.g. `"Text Editor"`), or `None`.
pub fn opens_with(path: &Path) -> Option<String> {
    let path_env = std::env::var_os("PATH");
    opens_with_in(path, &apps::data_dirs(), path_env.as_deref())
}

fn opens_with_in(path: &Path, dirs: &[PathBuf], path_env: Option<&OsStr>) -> Option<String> {
    let mime = mime_for_path_with_env(path, path_env)?;
    let id = default_desktop_id(&mime, path_env)?;
    Some(
        desktop_display_name(dirs, &id)
            .unwrap_or_else(|| id.strip_suffix(".desktop").unwrap_or(&id).to_string()),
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
    mime_from_ext(s).map(str::to_string)
}

/// Returns the MIME type (or `.ext` fallback) shared by `items`, for the "Open with" menu.
pub fn ext_for_items(items: &[PathBuf]) -> Option<String> {
    let path_env = std::env::var_os("PATH");
    ext_for_items_with_env(items, path_env.as_deref())
}

fn ext_for_items_with_env(items: &[PathBuf], path_env: Option<&OsStr>) -> Option<String> {
    let first = items.first()?;
    if first.is_dir() {
        return None;
    }
    if items.len() == 1 {
        return mime_for_path_with_env(first, path_env).or_else(|| {
            first
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| format!(".{}", e.to_ascii_lowercase()))
        });
    }
    let ext = first.extension()?.to_str()?.to_ascii_lowercase();
    if items
        .iter()
        .all(|p| !p.is_dir() && p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case(&ext)))
    {
        mime_from_ext(&ext)
            .map(str::to_string)
            .or_else(|| Some(format!(".{ext}")))
    } else {
        None
    }
}

/// Returns the `.desktop` applications that handle `ext_or_mime`, with the default app first.
pub fn handlers(ext_or_mime: &str) -> Vec<crate::openwith::App> {
    let path_env = std::env::var_os("PATH");
    handlers_in(ext_or_mime, &apps::data_dirs(), path_env.as_deref())
}

fn handlers_in(ext_or_mime: &str, dirs: &[PathBuf], path_env: Option<&OsStr>) -> Vec<crate::openwith::App> {
    let Some(mime) = resolve_mime(ext_or_mime) else {
        return Vec::new();
    };
    let default_id = default_desktop_id(&mime, path_env);
    let entries = apps::entries_in(dirs);
    let super_wildcard = mime.split_once('/').map(|(t, _)| format!("{t}/*"));

    let mut matched: Vec<apps::Entry> = entries
        .into_iter()
        .filter(|e| {
            e.mime_types.iter().any(|m| {
                m == &mime || super_wildcard.as_ref().is_some_and(|w| m == w)
            })
        })
        .collect();

    if let Some(def) = &default_id {
        if let Some(pos) = matched.iter().position(|e| &e.id == def) {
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

/// Launches the `.desktop` application named `name` with `items`.
pub fn invoke(ext_or_mime: &str, name: &str, items: &[PathBuf]) -> anyhow::Result<()> {
    invoke_in(ext_or_mime, name, items, &apps::data_dirs())
}

fn invoke_in(ext_or_mime: &str, name: &str, items: &[PathBuf], dirs: &[PathBuf]) -> anyhow::Result<()> {
    if items.is_empty() {
        anyhow::bail!("no items to open");
    }
    let entries = apps::entries_in(dirs);
    let mime = resolve_mime(ext_or_mime);

    let entry = mime
        .as_deref()
        .and_then(|m| entries.iter().find(|e| e.name == name && e.mime_types.iter().any(|mt| mt == m)))
        .or_else(|| entries.iter().find(|e| e.name == name))
        .ok_or_else(|| anyhow::anyhow!("{name}: application not found"))?;

    launch_entry(dirs, entry, items)
}

/// Shows an application chooser (`zenity` or `kdialog`) for `path` and launches the picked app.
/// When `set_default` is `true` and `xdg-mime` is available, also updates the default handler.
fn choose_and_open(path: &Path, set_default: bool) -> anyhow::Result<()> {
    if let Err(e) = std::fs::symlink_metadata(path) {
        anyhow::bail!("{}: {e}", path.display());
    }
    let dirs = apps::data_dirs();
    let all_entries = apps::entries_in(&dirs);
    if all_entries.is_empty() {
        anyhow::bail!("no desktop applications found");
    }

    let mime = mime_for_path(path);
    // Put MIME-matching apps first, then the remaining installed apps.
    let mut ordered: Vec<&apps::Entry> = Vec::with_capacity(all_entries.len());
    if let Some(m) = &mime {
        for e in &all_entries {
            if e.mime_types.iter().any(|mt| mt == m) {
                ordered.push(e);
            }
        }
    }
    for e in &all_entries {
        if !ordered.iter().any(|o| o.id == e.id) {
            ordered.push(e);
        }
    }

    let picked_id = if crate::on_path("zenity") {
        let mut cmd = Command::new("zenity");
        cmd.args([
            "--list",
            "--title=Open with",
            "--text=Choose an application:",
            "--column=Application",
            "--column=ID",
            "--hide-column=2",
            "--print-column=2",
            "--width=420",
            "--height=480",
        ]);
        for e in &ordered {
            cmd.arg(&e.name);
            cmd.arg(&e.id);
        }
        let out = cmd.stdin(Stdio::null()).stderr(Stdio::null()).output()?;
        if !out.status.success() {
            return Ok(());
        }
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    } else if crate::on_path("kdialog") {
        let mut cmd = Command::new("kdialog");
        cmd.args(["--menu", "Choose an application:"]);
        for e in &ordered {
            cmd.arg(&e.id);
            cmd.arg(&e.name);
        }
        let out = cmd.stdin(Stdio::null()).stderr(Stdio::null()).output()?;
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
            if crate::on_path("xdg-mime") {
                let _ = Command::new("xdg-mime")
                    .args(["default", &entry.id, m])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }

    launch_entry(&dirs, entry, &[path.to_path_buf()])
}

/// Opens the desktop's "Open with" chooser for `path` and launches the selected application.
pub fn open_with(path: &Path) -> anyhow::Result<()> {
    choose_and_open(path, false)
}

/// Opens the desktop's "Open with" chooser for `path`, sets the chosen app as default, and launches it.
pub fn open_with_dialog(_owner: isize, path: &Path) -> anyhow::Result<()> {
    choose_and_open(path, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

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

        open_with_env_path(&txt, Some(bin.as_os_str())).unwrap();
        open_with_env_path(&mp4, Some(bin.as_os_str())).unwrap();

        let logged = std::fs::read_to_string(&log_file).unwrap();
        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(lines, vec![txt.to_str().unwrap(), mp4.to_str().unwrap()]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn open_falls_back_to_gio_when_xdg_open_is_missing() {
        let d = scratch("gio-fallback");
        let bin = d.join("bin");
        std::fs::create_dir_all(&bin).unwrap();

        let log_file = d.join("gio.log");
        write_executable(
            &bin.join("gio"),
            &format!("#!/bin/sh\nprintf '%s|%s\\n' \"$1\" \"$2\" >> \"{}\"\n", log_file.display()),
        );

        let txt = d.join("sample.txt");
        std::fs::write(&txt, b"hi").unwrap();

        open_with_env_path(&txt, Some(bin.as_os_str())).unwrap();
        let logged = std::fs::read_to_string(&log_file).unwrap();
        assert_eq!(logged.trim(), format!("open|{}", txt.display()));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn open_returns_clear_error_when_no_app_or_missing_file() {
        let d = scratch("open-err");
        let bin = d.join("bin");
        std::fs::create_dir_all(&bin).unwrap();

        write_executable(&bin.join("xdg-open"), "#!/bin/sh\nexit 4\n");

        let unknown = d.join("archive.unknownext");
        std::fs::write(&unknown, b"data").unwrap();
        let missing = d.join("does_not_exist.txt");

        let err_no_app = open_with_env_path(&unknown, Some(bin.as_os_str())).unwrap_err();
        let err_missing = open_with_env_path(&missing, Some(bin.as_os_str())).unwrap_err();
        let empty = d.join("empty");
        let err_no_opener = open_with_env_path(&unknown, Some(empty.as_os_str())).unwrap_err();

        assert!(err_no_app.to_string().contains("no application found"), "{err_no_app}");
        assert!(err_missing.to_string().contains("does_not_exist.txt"), "{err_missing}");
        assert!(err_no_opener.to_string().contains("no desktop opener found"), "{err_no_opener}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn open_accepts_urls_without_local_existence_check() {
        let d = scratch("open-url");
        let bin = d.join("bin");
        std::fs::create_dir_all(&bin).unwrap();

        let log_file = d.join("url.log");
        write_executable(
            &bin.join("xdg-open"),
            &format!("#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"{}\"\n", log_file.display()),
        );

        open_with_env_path(Path::new("https://example.com/docs?q=1"), Some(bin.as_os_str())).unwrap();
        assert_eq!(std::fs::read_to_string(&log_file).unwrap().trim(), "https://example.com/docs?q=1");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn exec_argv_expands_file_codes_and_appends_when_absent() {
        assert_eq!(
            exec_argv_with_files("mpv --quiet %U", "", "MPV", "", &["/tmp/a b.mp4", "/tmp/c.mp4"]).unwrap(),
            vec!["mpv", "--quiet", "/tmp/a b.mp4", "/tmp/c.mp4"]
        );
        assert_eq!(
            exec_argv_with_files("gedit %f", "", "Gedit", "", &["/tmp/nota ñ.txt"]).unwrap(),
            vec!["gedit", "/tmp/nota ñ.txt"]
        );
        assert_eq!(
            exec_argv_with_files("myeditor", "", "MyEditor", "", &["/tmp/a.txt"]).unwrap(),
            vec!["myeditor", "/tmp/a.txt"]
        );
    }

    #[test]
    fn opens_with_and_openwith_handlers_and_invoke_work_with_desktop_entries() {
        let d = scratch("openwith");
        let bin = d.join("bin");
        let data_dir = d.join("xdg_data");
        let apps_dir = data_dir.join("applications");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&apps_dir).unwrap();

        let log_file = d.join("invoked.log");
        let runner = bin.join("fake-editor");
        write_executable(
            &runner,
            &format!("#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"{}\"\n", log_file.display()),
        );
        write_executable(
            &bin.join("xdg-mime"),
            "#!/bin/sh\nif [ \"$1\" = \"query\" ] && [ \"$2\" = \"filetype\" ]; then echo text/plain; exit 0; fi\nif [ \"$1\" = \"query\" ] && [ \"$2\" = \"default\" ]; then echo fake-editor.desktop; exit 0; fi\nexit 1\n",
        );

        std::fs::write(
            apps_dir.join("fake-editor.desktop"),
            format!(
                "[Desktop Entry]\nType=Application\nName=Fake Editor\nExec={} %F\nMimeType=text/plain;\n",
                runner.display()
            ),
        )
        .unwrap();

        let txt = d.join("hola mundo.txt");
        std::fs::write(&txt, b"hello").unwrap();

        let dirs = vec![data_dir];
        let default_name = opens_with_in(&txt, &dirs, Some(bin.as_os_str()));
        let ext = ext_for_items_with_env(&[txt.clone()], Some(bin.as_os_str()));
        let list = ext.as_deref().map(|e| handlers_in(e, &dirs, Some(bin.as_os_str()))).unwrap_or_default();
        invoke_in(ext.as_deref().unwrap_or(""), "Fake Editor", &[txt.clone()], &dirs).unwrap();

        assert_eq!(default_name.as_deref(), Some("Fake Editor"));
        assert_eq!(ext.as_deref(), Some("text/plain"));
        assert_eq!(list.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), vec!["Fake Editor"]);

        for _ in 0..100 {
            if log_file.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(std::fs::read_to_string(&log_file).unwrap().trim(), txt.display().to_string());
        let _ = std::fs::remove_dir_all(&d);
    }
}
