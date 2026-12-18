//! Folder watching on Linux with inotify (issue 2: a deleted, added or renamed file stayed in the list, and a second delete
//! said the file was not there; the watch was a stub, so the view never heard of any change).
//!
//! One thread per watched folder, asleep in `poll` until the kernel has events or the watch is dropped (an eventfd wakes it).
//! Events are gathered until they pause for `debounce` (and at least every `debounce` x 5 during a burst that never pauses),
//! then reported once, as the Windows side does.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// More names than this in one burst: listing the folder again is cheaper.
const MAX_NAMES: usize = 256;

pub struct Watch {
    stop: Arc<OwnedFd>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        let one: u64 = 1;
        unsafe {
            libc::write(self.stop.as_raw_fd(), &one as *const u64 as *const libc::c_void, 8);
        }
    }
}

#[derive(Default)]
pub struct Burst {
    pub names: Vec<String>,
    pub rescan: bool,
}

const MASK: u32 = libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_CLOSE_WRITE
    | libc::IN_MODIFY
    | libc::IN_ATTRIB
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF
    | libc::IN_ONLYDIR;

fn init() -> anyhow::Result<OwnedFd> {
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    anyhow::ensure!(fd >= 0, "inotify_init1: {}", std::io::Error::last_os_error());
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Starts the thread that reads `ino` until the returned value is dropped.
fn spawn<S: Default + 'static>(
    ino: OwnedFd,
    debounce: Duration,
    take: impl FnMut(&mut S, &libc::inotify_event, &[u8]) + Send + 'static,
    emit: impl Fn(S) + Send + 'static,
) -> anyhow::Result<Watch> {
    let ev = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    anyhow::ensure!(ev >= 0, "eventfd: {}", std::io::Error::last_os_error());
    let stop = Arc::new(unsafe { OwnedFd::from_raw_fd(ev) });
    let stop_thread = stop.clone();
    std::thread::Builder::new().name("rf-inotify".into()).spawn(move || run(ino, stop_thread, debounce, take, emit))?;
    Ok(Watch { stop })
}

pub fn watch(dir: &Path, debounce: Duration, on_change: impl Fn(Burst) + Send + 'static) -> anyhow::Result<Watch> {
    let ino = init()?;
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes())?;
    let wd = unsafe { libc::inotify_add_watch(ino.as_raw_fd(), c.as_ptr(), MASK) };
    anyhow::ensure!(wd >= 0, "inotify_add_watch {}: {}", dir.display(), std::io::Error::last_os_error());
    let take = |b: &mut Burst, e: &libc::inotify_event, name: &[u8]| {
        if e.mask & (libc::IN_Q_OVERFLOW | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_IGNORED) != 0 {
            b.rescan = true;
            return;
        }
        if name.is_empty() {
            return;
        }
        // (shown the way the listing shows it, so a name that is not UTF-8 matches its entry: audit finding 7)
        let name = crate::listing::display_name(std::ffi::OsStr::from_bytes(name));
        // the part file of a copy in progress is not a change to show (its rename at the end is)
        if name.ends_with(".rf-part") {
            return;
        }
        if b.names.len() < MAX_NAMES {
            if !b.names.contains(&name) {
                b.names.push(name);
            }
        } else {
            b.rescan = true;
        }
    };
    spawn(ino, debounce, take, on_change)
}

/// What changed below a watched tree in one burst.
#[derive(Default)]
pub struct TreeBurst {
    /// Full paths (with their real bytes) that were added, removed, renamed from or to, or changed.
    pub paths: Vec<PathBuf>,
    /// The paths cannot be told (events lost, too many, part of the tree not watched): look at the whole tree again.
    pub rescan: bool,
}

/// More changed paths than this in one burst: looking at the tree again is cheaper (as on Windows).
const MAX_PATHS: usize = 2048;
/// Folders one tree watch may watch: half of the user's inotify limit
/// (/proc/sys/fs/inotify/max_user_watches), so other programs and the folder views keep the rest.
/// ponytail: each tree watch takes this cap on its own, so several organizer rules on big trees
/// can still reach the kernel's limit together (their later folders then fail with ENOSPC).
fn max_watches() -> usize {
    std::fs::read_to_string("/proc/sys/fs/inotify/max_user_watches").ok().and_then(|s| s.trim().parse::<usize>().ok()).map_or(4096, |n| (n / 2).max(1))
}

struct Tree {
    fd: i32,
    dirs: HashMap<i32, PathBuf>,
    root: PathBuf,
    root_wd: i32,
    cap: usize,
    /// Part of the tree is not watched because the cap or the kernel's limit was reached.
    partial: bool,
    /// The cap or the kernel's limit was what stopped it (reported as an error at the start).
    exhausted: bool,
}

impl Tree {
    /// Watches `dir` and every folder below it (links are not followed); the files met inside go
    /// into `found` (they may have been made before the watch was in place, so no event tells them).
    fn add(&mut self, dir: &Path, mut found: Option<&mut Vec<PathBuf>>) {
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            if self.dirs.len() >= self.cap {
                if !self.exhausted {
                    log::warn!("tree watch: more than {} folders below {}; the rest is not watched", self.cap, self.root.display());
                }
                self.partial = true;
                self.exhausted = true;
                return;
            }
            let Ok(c) = std::ffi::CString::new(d.as_os_str().as_bytes()) else { continue };
            // (the watched folder itself may be a link to a folder; nothing below it is followed)
            let mask = if d == dir { MASK } else { MASK | libc::IN_DONT_FOLLOW };
            let wd = unsafe { libc::inotify_add_watch(self.fd, c.as_ptr(), mask) };
            if wd < 0 {
                let e = std::io::Error::last_os_error();
                if e.raw_os_error() != Some(libc::ENOENT) {
                    log::warn!("tree watch {}: {e}", d.display());
                    // Only the limit makes the rest of the tree unseen. A folder that cannot be read
                    // (no permission) stays out: asking for a rescan on every burst would not read it
                    // either, and the organizer would never get paths again.
                    if e.raw_os_error() == Some(libc::ENOSPC) {
                        self.partial = true;
                        self.exhausted = true;
                    }
                }
                continue;
            }
            self.dirs.insert(wd, d.clone());
            let Ok(rd) = std::fs::read_dir(&d) else { continue };
            for de in rd.flatten() {
                if de.file_type().is_ok_and(|t| t.is_dir()) {
                    stack.push(de.path());
                } else if let Some(f) = found.as_deref_mut() {
                    f.push(de.path());
                }
            }
        }
    }

    /// Stops watching `dir` and the folders below it (moved out of the tree, or away inside it).
    fn remove(&mut self, dir: &Path) {
        let fd = self.fd;
        self.dirs.retain(|&wd, p| {
            let gone = p.starts_with(dir);
            if gone {
                unsafe { libc::inotify_rm_watch(fd, wd) };
            }
            !gone
        });
    }
}

/// `dir` and every folder below it watched with inotify (audit finding 10: the organizer's rules
/// "with subfolders" were never told of a change). One watch per folder, up to half the inotify limit;
/// new folders are watched as they come, folders moved away are let go.
pub fn watch_tree(dir: &Path, debounce: Duration, on_change: impl Fn(TreeBurst) + Send + 'static) -> anyhow::Result<Watch> {
    watch_tree_capped(dir, debounce, max_watches(), on_change)
}

fn watch_tree_capped(dir: &Path, debounce: Duration, cap: usize, on_change: impl Fn(TreeBurst) + Send + 'static) -> anyhow::Result<Watch> {
    let ino = init()?;
    let mut t = Tree { fd: ino.as_raw_fd(), dirs: HashMap::new(), root: dir.to_path_buf(), root_wd: -1, cap, partial: false, exhausted: false };
    anyhow::ensure!(dir.is_dir(), "not a folder: {}", dir.display());
    t.add(dir, None);
    // A tree only partly watched would miss changes without saying so: refuse it with a reason the
    // user can act on (the organizer logs it) instead of answering Ok.
    anyhow::ensure!(
        !t.exhausted,
        "{} has more folders than inotify may watch ({} of fs.inotify.max_user_watches = {}); raise that limit or pick a smaller folder",
        dir.display(),
        t.cap,
        t.cap * 2
    );
    t.root_wd = t.dirs.iter().find(|(_, p)| p.as_path() == dir).map(|(&wd, _)| wd).ok_or_else(|| anyhow::anyhow!("inotify_add_watch {}: cannot watch", dir.display()))?;
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let take = move |b: &mut TreeBurst, e: &libc::inotify_event, name: &[u8]| tree_take(&mut t, &mut seen, b, e, name);
    spawn(ino, debounce, take, move |mut b: TreeBurst| {
        if b.rescan {
            b.paths.clear();
        }
        on_change(b)
    })
}

/// One event of a tree watch into the burst being gathered (a function of its own so tests can feed it).
fn tree_take(t: &mut Tree, seen: &mut HashSet<PathBuf>, b: &mut TreeBurst, e: &libc::inotify_event, name: &[u8]) {
    if b.paths.is_empty() {
        seen.clear();
    }
    if t.partial {
        b.rescan = true;
    }
    if e.mask & libc::IN_Q_OVERFLOW != 0 {
        // Events were lost, folders made meanwhile among them: walk the tree again so they are
        // watched from now on (watching a folder twice gives back the same watch), then rescan.
        b.rescan = true;
        let root = t.root.clone();
        t.add(&root, None);
        return;
    }
    if e.mask & libc::IN_IGNORED != 0 {
        t.dirs.remove(&e.wd);
        b.rescan |= e.wd == t.root_wd;
        return;
    }
    if e.mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0 {
        // a folder below says so in its parent's event too
        b.rescan |= e.wd == t.root_wd;
        return;
    }
    let Some(parent) = t.dirs.get(&e.wd) else { return };
    if name.is_empty() || name.ends_with(b".rf-part") {
        return;
    }
    let path = parent.join(std::ffi::OsStr::from_bytes(name));
    let mut paths = vec![path.clone()];
    if e.mask & libc::IN_ISDIR != 0 {
        if e.mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0 {
            t.add(&path, Some(&mut paths));
        } else if e.mask & (libc::IN_MOVED_FROM | libc::IN_DELETE) != 0 {
            t.remove(&path);
        }
    }
    for p in paths {
        if b.rescan || b.paths.len() >= MAX_PATHS {
            b.rescan = true;
            break;
        }
        if seen.insert(p.clone()) {
            b.paths.push(p);
        }
    }
}

fn run<S: Default>(ino: OwnedFd, stop: Arc<OwnedFd>, debounce: Duration, mut take: impl FnMut(&mut S, &libc::inotify_event, &[u8]), emit: impl Fn(S)) {
    let mut buf = vec![0u8; 64 * 1024];
    let mut state = S::default();
    let mut first: Option<Instant> = None;
    let mut last = Instant::now();
    let debounce = debounce.max(Duration::from_millis(10));
    loop {
        // waiting: for ever when nothing is gathered, else until the burst pauses or is due
        let timeout_ms: i32 = match first {
            None => -1,
            Some(f) => {
                let quiet = debounce.saturating_sub(last.elapsed());
                let due = (debounce * 5).saturating_sub(f.elapsed());
                quiet.min(due).as_millis().min(i32::MAX as u128) as i32
            }
        };
        let mut fds = [
            libc::pollfd { fd: ino.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: stop.as_raw_fd(), events: libc::POLLIN, revents: 0 },
        ];
        let r = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms) };
        if r < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return;
        }
        if fds[1].revents != 0 {
            return;
        }
        if fds[0].revents & libc::POLLIN != 0 {
            let n = unsafe { libc::read(ino.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n > 0 {
                let mut off = 0usize;
                let header = std::mem::size_of::<libc::inotify_event>();
                while off + header <= n as usize {
                    let e: libc::inotify_event = unsafe { std::ptr::read_unaligned(buf.as_ptr().add(off) as *const libc::inotify_event) };
                    let name_bytes = &buf[off + header..off + header + e.len as usize];
                    off += header + e.len as usize;
                    let end = name_bytes.iter().position(|&b| b == 0).unwrap_or(name_bytes.len());
                    take(&mut state, &e, &name_bytes[..end]);
                }
                last = Instant::now();
                first.get_or_insert(last);
            }
        }
        if let Some(f) = first {
            if last.elapsed() >= debounce || f.elapsed() >= debounce * 5 {
                emit(std::mem::take(&mut state));
                first = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{Receiver, channel};

    fn scratch(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("rf-inotify-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Every burst until `done` says enough was seen (a slow machine may split one change in two bursts), or 5 s.
    fn gather(rx: &Receiver<Burst>, done: impl Fn(&[String], bool) -> bool) -> (Vec<String>, bool) {
        let (mut names, mut rescan) = (Vec::new(), false);
        let end = Instant::now() + Duration::from_secs(5);
        while !done(&names, rescan) {
            let Ok(b) = rx.recv_timeout(end.saturating_duration_since(Instant::now())) else { break };
            names.extend(b.names);
            rescan |= b.rescan;
        }
        names.sort();
        names.dedup();
        (names, rescan)
    }

    #[test]
    fn a_delete_and_a_create_are_reported_by_name() {
        let d = scratch("names");
        std::fs::write(d.join("old"), b"x").unwrap();
        let (tx, rx) = channel();
        let w = watch(&d, Duration::from_millis(50), move |b| {
            let _ = tx.send(b);
        })
        .unwrap();
        std::fs::remove_file(d.join("old")).unwrap();
        std::fs::write(d.join("new"), b"y").unwrap();
        std::fs::write(d.join("a.rf-part"), b"z").unwrap();
        let (names, _) = gather(&rx, |n, _| n.len() >= 2);
        assert_eq!(names, vec!["new".to_string(), "old".to_string()]);
        drop(w);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_folder_itself_going_asks_for_a_rescan() {
        let d = scratch("gone");
        let (tx, rx) = channel();
        let _w = watch(&d, Duration::from_millis(50), move |b| {
            let _ = tx.send(b);
        })
        .unwrap();
        std::fs::remove_dir(&d).unwrap();
        let (_, rescan) = gather(&rx, |_, r| r);
        assert!(rescan);
    }

    #[test]
    fn nothing_is_reported_after_the_watch_is_dropped() {
        let d = scratch("drop");
        let (tx, rx) = channel();
        let w = watch(&d, Duration::from_millis(20), move |b| {
            let _ = tx.send(b);
        })
        .unwrap();
        drop(w);
        std::thread::sleep(Duration::from_millis(100));
        std::fs::write(d.join("late"), b"x").unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn rename_reports_old_and_new_names_and_stat_sees_only_new() {
        let d = scratch("rename-watch");
        let old = d.join("antes.txt");
        std::fs::write(&old, b"hola").unwrap();
        let (tx, rx) = channel();
        let w = watch(&d, Duration::from_millis(50), move |b| {
            let _ = tx.send(b);
        })
        .unwrap();

        assert!(crate::fileops::rename(&old, "después.txt").unwrap());
        let (names, rescan) = gather(&rx, |n, _| n.iter().any(|s| s == "antes.txt") && n.iter().any(|s| s == "después.txt"));
        assert!(!rescan);
        assert!(names.contains(&"antes.txt".to_string()));
        assert!(names.contains(&"después.txt".to_string()));

        // Mirror what FolderView's watcher callback does: stat_entry on each reported name
        assert!(crate::stat_entry(&d, "antes.txt").unwrap().is_none());
        let entry = crate::stat_entry(&d, "después.txt").unwrap().expect("renamed entry must exist");
        assert_eq!(entry.name.as_ref(), "después.txt");

        drop(w);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Every tree burst until `done` says enough was seen, or 5 s.
    fn gather_tree(rx: &Receiver<TreeBurst>, done: impl Fn(&[PathBuf]) -> bool) -> (Vec<PathBuf>, bool) {
        let (mut paths, mut rescan) = (Vec::new(), false);
        let end = Instant::now() + Duration::from_secs(5);
        while !done(&paths) {
            let Ok(b) = rx.recv_timeout(end.saturating_duration_since(Instant::now())) else { break };
            paths.extend(b.paths);
            rescan |= b.rescan;
        }
        (paths, rescan)
    }

    #[test]
    fn tree_watch_sees_deep_files_new_folders_and_stops_when_dropped() {
        let d = scratch("tree");
        std::fs::create_dir_all(d.join("a/b/c")).unwrap();
        std::os::unix::fs::symlink(&d, d.join("a/loop")).unwrap(); // not followed: no endless watch
        let (tx, rx) = channel();
        let w = watch_tree(&d, Duration::from_millis(50), move |b| {
            let _ = tx.send(b);
        })
        .unwrap();

        // a file deep below
        let deep = d.join("a/b/c/deep.txt");
        std::fs::write(&deep, b"x").unwrap();
        let (paths, rescan) = gather_tree(&rx, |p| p.contains(&deep));
        assert!(!rescan && paths.contains(&deep), "{paths:?}");

        // a new folder, a file made in it at once (maybe before its watch), then another later
        let fresh = d.join("new/inner");
        std::fs::create_dir_all(&fresh).unwrap();
        std::fs::write(fresh.join("early.txt"), b"x").unwrap();
        let early = fresh.join("early.txt");
        let (paths, _) = gather_tree(&rx, |p| p.contains(&early));
        assert!(paths.contains(&early), "{paths:?}");
        std::thread::sleep(Duration::from_millis(100));
        let late = fresh.join("late.txt");
        std::fs::write(&late, b"x").unwrap();
        let (paths, _) = gather_tree(&rx, |p| p.contains(&late));
        assert!(paths.contains(&late), "{paths:?}");

        // a folder moved out of the tree is let go: changes there are not reported
        let outside = scratch("tree-out");
        std::fs::rename(d.join("a"), outside.join("a")).unwrap();
        let _ = gather_tree(&rx, |p| p.iter().any(|x| x.ends_with("a")));
        std::fs::write(outside.join("a/b/c/after.txt"), b"x").unwrap();
        let (paths, _) = gather_tree(&rx, |_| false);
        assert!(!paths.iter().any(|p| p.ends_with("after.txt")), "{paths:?}");

        drop(w);
        std::thread::sleep(Duration::from_millis(100));
        std::fs::write(d.join("new/gone.txt"), b"x").unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn tree_watch_overflow_rescans_and_watches_folders_made_meanwhile() {
        let d = scratch("tree-overflow");
        let ino = init().unwrap();
        let mut t = Tree { fd: ino.as_raw_fd(), dirs: HashMap::new(), root: d.clone(), root_wd: -1, cap: 100, partial: false, exhausted: false };
        t.add(&d, None);
        assert_eq!(t.dirs.len(), 1);
        // made while the events were being lost: no IN_CREATE for it ever comes
        std::fs::create_dir_all(d.join("lost/deeper")).unwrap();
        let mut e: libc::inotify_event = unsafe { std::mem::zeroed() };
        e.wd = -1;
        e.mask = libc::IN_Q_OVERFLOW;
        let (mut b, mut seen) = (TreeBurst::default(), HashSet::new());
        tree_take(&mut t, &mut seen, &mut b, &e, b"");
        assert!(b.rescan);
        assert!(t.dirs.values().any(|p| p == &d.join("lost/deeper")), "{:?}", t.dirs);
        assert_eq!(t.dirs.len(), 3);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn tree_watch_past_the_limit_is_a_clear_error() {
        let d = scratch("tree-cap");
        std::fs::create_dir_all(d.join("a/b")).unwrap();
        std::fs::create_dir_all(d.join("c")).unwrap();
        let err = watch_tree_capped(&d, Duration::from_millis(50), 2, |_| {}).err().expect("over the cap");
        assert!(format!("{err:#}").contains("max_user_watches"), "{err:#}");
        assert!(watch_tree_capped(&d, Duration::from_millis(50), 4, |_| {}).is_ok());
        assert!(max_watches() >= 1);
        let _ = std::fs::remove_dir_all(&d);
    }
}
