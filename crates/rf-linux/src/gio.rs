//! Network and device mounts through GIO/GVfs, by the `gio` command (no library): `sftp://`, `smb://`, `ftp://`, `dav://` and
//! MTP phones. A mounted place is an ordinary folder under `/run/user/<uid>/gvfs/<mount>` (FUSE), so once it is mounted the rest
//! of the app lists and opens it like any path (audit finding 14).

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// A mounted network place or device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    pub name: String,
    pub uri: String,
    /// Where it shows up as a folder (None when gvfs-fuse is not running).
    pub path: Option<PathBuf>,
}

/// Schemes `mount` takes.
pub fn is_uri(s: &str) -> bool {
    let l = s.to_ascii_lowercase();
    let Some(rest) = SCHEMES.iter().find_map(|p| l.strip_prefix(p)) else { return false };
    // a host that starts with '-' would be read as an option by whatever program gvfs hands it to (audit)
    let host = rest.split('/').next().unwrap_or("").rsplit('@').next().unwrap_or("");
    !host.starts_with('-') && !s.chars().any(|c| c.is_control())
}

const SCHEMES: &[&str] = &["sftp://", "ssh://", "smb://", "ftp://", "ftps://", "dav://", "davs://", "nfs://", "mtp://", "afp://"];

/// True for an address `mount` takes (any scheme of [`is_uri`]).
pub fn is_gio_address(p: &std::path::Path) -> bool {
    p.to_str().is_some_and(is_uri)
}

/// `uri` without the `user:password@` part: what may be shown in an error or a log (audit: the password was repeated in them).
pub fn strip_userinfo(uri: &str) -> String {
    let Some((scheme, rest)) = uri.split_once("://") else { return uri.to_string() };
    let end = rest.find('/').unwrap_or(rest.len());
    match rest[..end].rfind('@') {
        Some(at) => format!("{scheme}://{}", &rest[at + 1..]),
        None => uri.to_string(),
    }
}

/// The text of an error with the `user:password@` of `uri` taken out of it, wherever gio repeated it.
fn scrub(text: &str, uri: &str) -> String {
    let mut t = text.replace(uri, &strip_userinfo(uri));
    if let Some((_, rest)) = uri.split_once("://") {
        let end = rest.find('/').unwrap_or(rest.len());
        if let Some(at) = rest[..end].rfind('@') {
            t = t.replace(&rest[..at + 1], "");
        }
    }
    t
}

/// Runs `prog args` with no stdin (a password prompt fails instead of hanging) and a time limit.
/// The language is fixed to English (UTF-8, so non-ASCII names stay): `local path:` of `gio info` is translated otherwise.
fn run(prog: &str, args: &[&str], limit: Duration) -> anyhow::Result<String> {
    let mut child = Command::new(prog).args(args).env("LC_ALL", "C.UTF-8").env("LANG", "C.UTF-8").env_remove("LANGUAGE").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            anyhow::anyhow!("`gio` is not installed (install libglib2.0-bin and gvfs, plus gvfs-backends for sftp/smb/mtp)")
        } else {
            anyhow::anyhow!("gio: {e}")
        }
    })?;
    // read both pipes on threads so a full pipe cannot stall the child
    let mut out = child.stdout.take().unwrap();
    let mut err = child.stderr.take().unwrap();
    let o = std::thread::spawn(move || { let mut s = String::new(); let _ = out.read_to_string(&mut s); s });
    let e = std::thread::spawn(move || { let mut s = String::new(); let _ = err.read_to_string(&mut s); s });
    let start = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if start.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("gio {} timed out after {} s (a password may be needed: use a key or ssh-agent)", args.first().copied().unwrap_or(""), limit.as_secs());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let (o, e) = (o.join().unwrap_or_default(), e.join().unwrap_or_default());
    anyhow::ensure!(status.success(), "{}", e.trim().trim_start_matches("gio: "));
    Ok(o)
}

/// `Mount(0): Name -> sftp://host/` lines of `gio mount -l`, without the local disks (`file://`, udisks handles those).
fn parse_mounts(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|l| {
            let rest = l.trim_start().strip_prefix("Mount(")?;
            let (_, rest) = rest.split_once("): ")?;
            let (name, uri) = rest.rsplit_once(" -> ")?;
            let uri = uri.trim();
            (!uri.is_empty() && !uri.starts_with("file://")).then(|| (name.trim().to_string(), uri.to_string()))
        })
        .collect()
}

/// The `local path: ...` line of `gio info`.
fn parse_local_path(text: &str) -> Option<PathBuf> {
    text.lines().find_map(|l| l.trim().strip_prefix("local path:")).map(|p| PathBuf::from(p.trim())).filter(|p| p.is_absolute())
}

fn local_path_with(prog: &str, uri: &str, limit: Duration) -> anyhow::Result<Option<PathBuf>> {
    run(prog, &["info", "-a", "standard::name", "--", uri], limit).map(|t| parse_local_path(&t)).map_err(|e| anyhow::anyhow!("{}", scrub(&e.to_string(), uri)))
}

/// The mounts, each one's folder asked on a thread of its own with `limit`: a hung server costs `limit` once, not once per mount.
fn mounts_with(prog: &str, limit: Duration) -> anyhow::Result<Vec<Mount>> {
    let text = run(prog, &["mount", "-l"], limit)?;
    let threads: Vec<_> = parse_mounts(&text)
        .into_iter()
        .map(|(name, uri)| {
            let prog = prog.to_string();
            std::thread::spawn(move || {
                let path = local_path_with(&prog, &uri, limit).ok().flatten();
                Mount { name, uri: strip_userinfo(&uri), path }
            })
        })
        .collect();
    Ok(threads.into_iter().filter_map(|t| t.join().ok()).collect())
}

fn mount_with(prog: &str, uri: &str) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(is_uri(uri), "not a network address: {}", strip_userinfo(uri));
    let shown = strip_userinfo(uri);
    if let Ok(Some(p)) = local_path_with(prog, uri, Duration::from_secs(20)) {
        return Ok(p); // already mounted
    }
    // the address (with its password, if it has one) goes to gio only; what is shown has no `user:password@`
    run(prog, &["mount", "--", uri], Duration::from_secs(60)).map_err(|e| anyhow::anyhow!("could not mount {shown}: {}", scrub(&e.to_string(), uri)))?;
    local_path_with(prog, uri, Duration::from_secs(20))?.ok_or_else(|| anyhow::anyhow!("{shown} is mounted but has no folder (is gvfs-fuse running?)"))
}

/// The network and device mounts (SFTP, SMB, MTP...) with their folders.
pub fn mounts() -> anyhow::Result<Vec<Mount>> { mounts_with("gio", Duration::from_secs(3)) }

/// Mounts `uri` if it is not mounted and returns the folder it is at (the one of the path in `uri`, not the mount's root).
pub fn mount(uri: &str) -> anyhow::Result<PathBuf> { mount_with("gio", uri) }

pub fn unmount(uri: &str) -> anyhow::Result<()> { unmount_with("gio", uri) }

fn unmount_with(prog: &str, uri: &str) -> anyhow::Result<()> {
    anyhow::ensure!(is_uri(uri), "not a network address: {}", strip_userinfo(uri));
    run(prog, &["mount", "-u", "--", uri], Duration::from_secs(30)).map(|_| ()).map_err(|e| anyhow::anyhow!("could not unmount {}: {}", strip_userinfo(uri), scrub(&e.to_string(), uri)))
}

/// Sidebar entries: every mounted place that has a folder. Empty without gio. Slow servers are asked together and for 3 s at most:
/// one that does not answer is left out of this reading, it does not hold the rest.
pub fn shortcuts() -> Vec<(String, PathBuf)> {
    mounts().unwrap_or_default().into_iter().filter_map(|m| m.path.map(|p| (m.name, p))).collect()
}

/// The entries of a folder at `uri`, mounting it first.
pub fn list_uri(uri: &str) -> anyhow::Result<Vec<rf_core::Entry>> {
    let dir = mount(uri)?;
    let mut all = Vec::new();
    crate::platform::listing::list_dir(&dir, 512, &|| false, &mut |b| all.extend(b)).map_err(|e| anyhow::anyhow!("{}: {e}", strip_userinfo(uri)))?;
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const LIST: &str = "Drive(0): SAMSUNG\n  Type: GProxyDrive\nVolume(0): data\n  Type: GProxyVolume\n  Mount(0): data -> file:///media/u/data\n    Type: GProxyShadowMount\nMount(0): phone -> mtp://SM_1234/\n  Type: GDaemonMount\nMount(1): me on host -> sftp://me@host/\n  Type: GDaemonMount\n";

    #[test]
    fn mount_list_is_parsed_without_local_disks() {
        assert_eq!(parse_mounts(LIST), vec![("phone".into(), "mtp://SM_1234/".into()), ("me on host".into(), "sftp://me@host/".into())]);
        assert!(parse_mounts("").is_empty());
    }

    #[test]
    fn local_path_is_read_from_info() {
        assert_eq!(parse_local_path("display name: x\nlocal path: /run/user/1000/gvfs/sftp:host=h\nuri: sftp://h/\n"), Some(PathBuf::from("/run/user/1000/gvfs/sftp:host=h")));
        assert_eq!(parse_local_path("name: x\n"), None);
    }

    #[test]
    fn schemes() {
        assert!(is_uri("SFTP://h/x") && is_uri("smb://s/share") && is_uri("dav://h") && is_uri("ftp://h"));
        assert!(!is_uri("/home/u") && !is_uri("http://x"));
    }

    /// A `gio` made of a shell script: `mount -l` lists, `info` knows only sftp://me@host, `mount` succeeds, `mount -u` fails. It
    /// answers in Spanish unless it was started with the English locale `run` sets (what a real gio does with the user's language).
    fn fake(dir: &std::path::Path) -> String {
        let p = dir.join("gio");
        let body = format!(
            "#!/bin/sh\nkey='ruta local:'; [ \"$LC_ALL\" = C.UTF-8 ] && [ -z \"$LANGUAGE\" ] && key='local path:'\nfor a; do last=$a; done\ncase \"$1\" in\n mount) case \"$2\" in -l) printf '%s' '{}';; -u) echo \"gio: not mounted $last\" >&2; exit 1;; *) exit 0;; esac;;\n info) case \"$last\" in sftp://me@host*|mtp://*) echo \"$key /run/user/1/gvfs/x\";; *) echo \"gio: Error: not mounted $last\" >&2; exit 1;; esac;;\nesac\n",
            LIST.replace('\'', "")
        );
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p.to_string_lossy().into_owned()
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rf-gio-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_fake_gio_lists_and_mounts_and_is_asked_in_english() {
        let d = tmp("a");
        let g = fake(&d);
        let m = mounts_with(&g, Duration::from_secs(5)).unwrap();
        assert_eq!(m.len(), 2);
        // a Spanish answer ("ruta local:") would leave no path: the language must be fixed for every call
        assert_eq!(m[1].path, Some(PathBuf::from("/run/user/1/gvfs/x")));
        assert_eq!(m[1].uri, "sftp://host/", "the user name is not kept in what is shown");
        assert_eq!(mount_with(&g, "sftp://me@host/a").unwrap(), PathBuf::from("/run/user/1/gvfs/x"));
        // not mounted yet: mount succeeds but there is still no folder
        assert!(mount_with(&g, "smb://other/s").is_err());
        assert!(mount_with(&g, "/plain").unwrap_err().to_string().contains("not a network address"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_hung_server_costs_one_limit_not_one_per_mount() {
        let d = tmp("b");
        let p = d.join("gio");
        std::fs::write(&p, "#!/bin/sh\ncase \"$1\" in mount) printf '%s' 'Mount(0): a -> sftp://a/\nMount(1): b -> sftp://b/\nMount(2): c -> sftp://c/\n';; info) sleep 30;; esac\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        let t = Instant::now();
        let m = mounts_with(p.to_str().unwrap(), Duration::from_secs(1)).unwrap();
        assert_eq!(m.len(), 3);
        assert!(m.iter().all(|m| m.path.is_none()));
        assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_password_in_the_address_is_not_in_the_errors() {
        let d = tmp("c");
        let g = fake(&d);
        let uri = "smb://me:hunter2@other/s";
        let e = format!("{:#}", mount_with(&g, uri).unwrap_err());
        assert!(!e.contains("hunter2") && !e.contains("me:"), "{e}");
        let e = unmount_with(&g, uri).unwrap_err().to_string();
        assert!(!e.contains("hunter2"), "{e}");
        assert_eq!(strip_userinfo("sftp://me:p%40ss@host:22/a@b"), "sftp://host:22/a@b");
        assert_eq!(strip_userinfo("sftp://host/a@b"), "sftp://host/a@b");
        assert_eq!(strip_userinfo("/plain"), "/plain");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn hosts_that_look_like_options_are_refused() {
        assert!(!is_uri("sftp://-oProxyCommand=x/") && !is_uri("sftp://me@-oProxyCommand=x/") && !is_uri("smb://-s/"));
        assert!(is_uri("sftp://me@host/-a") && is_uri("mtp://[usb:001,002]/"));
        assert!(is_uri("DAV://h") && is_uri("davs://h") && is_uri("nfs://h/x") && !is_uri("sftp://h/\n-x"));
        assert!(unmount("-s smb").unwrap_err().to_string().contains("not a network address"));
    }

    #[test]
    fn a_missing_gio_says_what_to_install() {
        let e = mounts_with("/nonexistent/gio", Duration::from_secs(1)).unwrap_err().to_string();
        assert!(e.contains("libglib2.0-bin"), "{e}");
    }
}
