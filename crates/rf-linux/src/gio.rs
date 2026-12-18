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
    ["sftp://", "ssh://", "smb://", "ftp://", "ftps://", "dav://", "davs://", "nfs://", "mtp://", "afp://"].iter().any(|p| l.starts_with(p))
}

/// Runs `prog args` with no stdin (a password prompt fails instead of hanging) and a time limit.
fn run(prog: &str, args: &[&str], limit: Duration) -> anyhow::Result<String> {
    let mut child = Command::new(prog).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| {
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
    anyhow::ensure!(status.success(), "{}", e.trim().trim_start_matches("gio: ").to_string());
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

fn local_path_with(prog: &str, uri: &str) -> anyhow::Result<Option<PathBuf>> {
    Ok(parse_local_path(&run(prog, &["info", "-a", "standard::name", uri], Duration::from_secs(20))?))
}

fn mounts_with(prog: &str) -> anyhow::Result<Vec<Mount>> {
    let text = run(prog, &["mount", "-l"], Duration::from_secs(20))?;
    Ok(parse_mounts(&text).into_iter().map(|(name, uri)| { let path = local_path_with(prog, &uri).ok().flatten(); Mount { name, uri, path } }).collect())
}

fn mount_with(prog: &str, uri: &str) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(is_uri(uri), "not a network address: {uri}");
    if let Ok(Some(p)) = local_path_with(prog, uri) {
        return Ok(p); // already mounted
    }
    run(prog, &["mount", uri], Duration::from_secs(60)).map_err(|e| anyhow::anyhow!("could not mount {uri}: {e}"))?;
    local_path_with(prog, uri)?.ok_or_else(|| anyhow::anyhow!("{uri} is mounted but has no folder (is gvfs-fuse running?)"))
}

/// The network and device mounts (SFTP, SMB, MTP...) with their folders.
pub fn mounts() -> anyhow::Result<Vec<Mount>> { mounts_with("gio") }

/// Mounts `uri` if it is not mounted and returns the folder it is at (the one of the path in `uri`, not the mount's root).
pub fn mount(uri: &str) -> anyhow::Result<PathBuf> { mount_with("gio", uri) }

pub fn unmount(uri: &str) -> anyhow::Result<()> {
    run("gio", &["mount", "-u", uri], Duration::from_secs(30)).map(|_| ()).map_err(|e| anyhow::anyhow!("could not unmount {uri}: {e}"))
}

/// Sidebar entries: every mounted place that has a folder. Empty without gio.
pub fn shortcuts() -> Vec<(String, PathBuf)> {
    mounts().unwrap_or_default().into_iter().filter_map(|m| m.path.map(|p| (m.name, p))).collect()
}

/// The entries of a folder at `uri`, mounting it first.
pub fn list_uri(uri: &str) -> anyhow::Result<Vec<rf_core::Entry>> {
    let dir = mount(uri)?;
    let mut all = Vec::new();
    crate::platform::listing::list_dir(&dir, 512, &|| false, &mut |b| all.extend(b)).map_err(|e| anyhow::anyhow!("{uri}: {e}"))?;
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

    /// A `gio` made of a shell script: `mount -l` lists, `info` knows only sftp://me@host, `mount` succeeds, `mount -u` fails.
    fn fake(dir: &std::path::Path) -> String {
        let p = dir.join("gio");
        let body = format!(
            "#!/bin/sh\ncase \"$1\" in\n mount) case \"$2\" in -l) printf '%s' '{}';; -u) echo 'gio: not mounted' >&2; exit 1;; *) exit 0;; esac;;\n info) case \"$4\" in sftp://me@host*|mtp://*) echo 'local path: /run/user/1/gvfs/x';; *) echo 'gio: Error: not mounted' >&2; exit 1;; esac;;\nesac\n",
            LIST.replace('\'', "")
        );
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn a_fake_gio_lists_and_mounts() {
        let d = std::env::temp_dir().join(format!("rf-gio-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let g = fake(&d);
        let m = mounts_with(&g).unwrap();
        assert_eq!(m.len(), 2);
        assert_eq!(m[1].path, Some(PathBuf::from("/run/user/1/gvfs/x")));
        assert_eq!(mount_with(&g, "sftp://me@host/a").unwrap(), PathBuf::from("/run/user/1/gvfs/x"));
        // not mounted yet: mount succeeds but there is still no folder
        assert!(mount_with(&g, "smb://other/s").is_err());
        assert!(mount_with(&g, "/plain").unwrap_err().to_string().contains("not a network address"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_missing_gio_says_what_to_install() {
        let e = mounts_with("/nonexistent/gio").unwrap_err().to_string();
        assert!(e.contains("libglib2.0-bin"), "{e}");
    }
}
