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
use std::sync::{Arc, Mutex};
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

/// Whether the watch was dropped (its eventfd was written), without waiting.
fn stopped(stop: i32) -> bool {
    wait_stop(stop, Duration::ZERO)
}

/// Sleeps up to `d`, or less when the watch is dropped meanwhile; true when it was.
fn wait_stop(stop: i32, d: Duration) -> bool {
    if stop < 0 {
        std::thread::sleep(d);
        return false;
    }
    let mut fd = libc::pollfd { fd: stop, events: libc::POLLIN, revents: 0 };
    let ms = d.as_millis().min(i32::MAX as u128) as i32;
    unsafe { libc::poll(&mut fd, 1, ms) > 0 && fd.revents != 0 }
}

/// Starts the thread that reads `ino` until the returned value is dropped. `start` runs first on that
/// thread with the stop eventfd (to give up early when the watch is dropped meanwhile); what it gives
/// back in `Ok` is the first burst, gathered with the events that follow.
fn spawn<S: Default + 'static>(
    ino: OwnedFd,
    debounce: Duration,
    start: impl FnOnce(i32) -> Result<Option<S>, S> + Send + 'static,
    take: impl FnMut(&mut S, &libc::inotify_event, &[u8]) + Send + 'static,
    emit: impl Fn(S) + Send + 'static,
) -> anyhow::Result<Watch> {
    let ev = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    anyhow::ensure!(ev >= 0, "eventfd: {}", std::io::Error::last_os_error());
    let stop = Arc::new(unsafe { OwnedFd::from_raw_fd(ev) });
    let stop_thread = stop.clone();
    std::thread::Builder::new().name("rf-inotify".into()).spawn(move || {
        // (the slow part of starting, a tree walk, runs here and not on the caller's thread)
        let first = start(stop_thread.as_raw_fd());
        // M4: a watch dropped while it started says nothing more (an organizer rule that is gone showed
        // the error of its walk), and its watches go with `ino` now
        if stopped(stop_thread.as_raw_fd()) {
            return;
        }
        match first {
            Err(s) => emit(s),
            Ok(first) => run(ino, stop_thread, debounce, first, take, emit),
        }
    })?;
    Ok(Watch { stop })
}

/// A copy's part file (`a.rf-part`) or work item (`.rf-<hex>.part`/`.old`): not a change to show, the rename at the end is.
fn is_temp_name(name: &str) -> bool {
    name.ends_with(".rf-part") || crate::ops::is_work_name(name)
}

pub fn watch(dir: &Path, debounce: Duration, on_change: impl Fn(Burst) + Send + 'static) -> anyhow::Result<Watch> {
    // a folder whose name is not UTF-8 comes as its shown name (the watch failed with ENOENT)
    let dir = &crate::listing::resolve(dir);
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
        if is_temp_name(&name) {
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
    spawn(ino, debounce, |_| Ok(None), take, on_change)
}

/// What changed below a watched tree in one burst.
#[derive(Default)]
pub struct TreeBurst {
    /// Full paths (with their real bytes) that were added, removed, renamed from or to, or changed.
    pub paths: Vec<PathBuf>,
    /// The paths cannot be told (events lost, too many, part of the tree not watched): look at the whole tree again.
    pub rescan: bool,
    /// The tree could not be watched (the first walk met the cap or the kernel's limit); nothing more
    /// comes after it. The walk runs on the watch's own thread, so this arrives after `watch_tree`
    /// has already answered Ok (the organizer calls it on the interface thread).
    pub error: Option<String>,
}

/// More changed paths than this in one burst: looking at the tree again is cheaper (as on Windows).
const MAX_PATHS: usize = 2048;
/// After an overflow the tree is walked again at most this often (a big tree with steady writes
/// overflowed again during its own walk, and walked for ever).
const WALK_EVERY: Duration = Duration::from_secs(1);

/// Folders one tree watch may watch: half of the user's inotify limit
/// (/proc/sys/fs/inotify/max_user_watches), so other programs and the folder views keep the rest.
/// Also gives the limit as read (`None` when /proc could not be read), for the error text.
/// ponytail: each tree watch takes this cap on its own, so several organizer rules on big trees
/// can still reach the kernel's limit together (their later folders then fail with ENOSPC).
fn max_watches() -> (usize, Option<usize>) {
    let limit = std::fs::read_to_string("/proc/sys/fs/inotify/max_user_watches").ok().and_then(|s| s.trim().parse::<usize>().ok());
    (limit.map_or(4096, |n| (n / 2).max(1)), limit)
}

struct Tree {
    fd: i32,
    dirs: HashMap<i32, PathBuf>,
    root: PathBuf,
    root_wd: i32,
    cap: usize,
    /// The kernel's limit as read from /proc, for the error text.
    limit: Option<usize>,
    /// Part of the tree is not watched because the cap or the kernel's limit was reached.
    partial: bool,
    /// The cap or the kernel's limit was what stopped it (reported as an error at the start).
    exhausted: bool,
    /// The root was moved or deleted: nothing more is watched (the paths would carry its old place).
    dead: bool,
    /// An overflow asked for a new walk that has not run yet (it runs when the burst goes out).
    walk_due: bool,
    last_walk: Option<Instant>,
    /// The watch's stop eventfd (-1 in tests without a thread): a walk gives up when it is written.
    stop: i32,
    /// A walk gave up because the watch was dropped.
    stopped: bool,
    /// During the first walk (L1): when `watch_tree` answered Ok. A file made after that in a folder
    /// not yet watched has no event; the walk finds it by its time and reports it in `late`.
    since: Option<std::time::SystemTime>,
    late: Vec<PathBuf>,
}

/// A walk looks at the stop eventfd once every this many folders.
const STOP_EVERY: usize = 32;

impl Tree {
    fn new(fd: i32, root: &Path, cap: usize, limit: Option<usize>) -> Self {
        Tree { fd, dirs: HashMap::new(), root: root.to_path_buf(), root_wd: -1, cap, limit, partial: false, exhausted: false, dead: false, walk_due: false, last_walk: None, stop: -1, stopped: false, since: None, late: Vec::new() }
    }

    /// Watches `dir` and every folder below it (links are not followed); the files met inside go
    /// into `found` (they may have been made before the watch was in place, so no event tells them).
    /// Gives back the watches it met (old and new).
    fn add(&mut self, dir: &Path, mut found: Option<&mut Vec<PathBuf>>) -> HashSet<i32> {
        let mut met = HashSet::new();
        let mut stack = vec![dir.to_path_buf()];
        let mut done = 0usize;
        while let Some(d) = stack.pop() {
            // M4: dropping the watch stops a walk of a big tree too (it went on to the end, holding up
            // to `cap` watches that a new walk, of the organizer's next rules, needed)
            if done % STOP_EVERY == 0 && self.stop >= 0 && stopped(self.stop) {
                self.stopped = true;
                return met;
            }
            done += 1;
            let Ok(c) = std::ffi::CString::new(d.as_os_str().as_bytes()) else { continue };
            // (only the root may be a link to a folder; nothing below it is followed, a folder that
            // turned into a link between its event and this call neither)
            let mask = if d == self.root { MASK } else { MASK | libc::IN_DONT_FOLLOW };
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
            // A folder already watched gives back its watch and costs nothing; only a new one counts
            // against the cap (a tree of exactly `cap` folders was marked partial on its first re-walk).
            if !self.dirs.contains_key(&wd) && self.dirs.len() >= self.cap {
                unsafe { libc::inotify_rm_watch(self.fd, wd) };
                if !self.exhausted {
                    log::warn!("tree watch: more than {} folders below {}; the rest is not watched", self.cap, self.root.display());
                }
                self.partial = true;
                self.exhausted = true;
                return met;
            }
            // (also corrects the path of a folder renamed while its event was lost)
            self.dirs.insert(wd, d.clone());
            met.insert(wd);
            // (the root was watched before Ok: what was made in it after that has its event)
            let since = self.since.filter(|_| d != self.root && changed_since(&d, self.since));
            let Ok(rd) = std::fs::read_dir(&d) else { continue };
            for de in rd.flatten() {
                if de.file_type().is_ok_and(|t| t.is_dir()) {
                    stack.push(de.path());
                } else if let Some(f) = found.as_deref_mut() {
                    f.push(de.path());
                } else if since.is_some() && changed_since(&de.path(), since) {
                    self.late.push(de.path());
                }
            }
        }
        met
    }

    /// Walks the whole tree again. A walk that saw everything clears `partial` (one ENOSPC made
    /// every later burst a full rescan for ever) and lets go of watches it did not meet (the
    /// IN_IGNORED of folders gone while events were lost never came, and they counted against the cap).
    fn walk(&mut self) {
        self.partial = false;
        self.exhausted = false;
        let root = self.root.clone();
        let met = self.add(&root, None);
        if self.stopped {
            return;
        }
        if !self.partial {
            let fd = self.fd;
            self.dirs.retain(|wd, _| {
                let keep = met.contains(wd);
                if !keep {
                    // (still held by the kernel when its folder moved out unseen; EINVAL when already gone)
                    unsafe { libc::inotify_rm_watch(fd, *wd) };
                }
                keep
            });
        }
        self.last_walk = Some(Instant::now());
        self.walk_due = false;
    }

    /// The text of the error for a tree the cap or the kernel's limit kept from being watched.
    fn exhausted_error(&self) -> String {
        let limit = self.limit.map_or_else(|| "unknown, /proc could not be read".to_string(), |n| n.to_string());
        format!(
            "{} has more folders than inotify may watch ({} of fs.inotify.max_user_watches = {limit}); raise that limit or pick a smaller folder",
            self.root.display(),
            self.cap
        )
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

/// Whether `p` (not followed) was changed at `since` or later, by its status time: a file made, moved
/// in or written. None: never.
fn changed_since(p: &Path, since: Option<std::time::SystemTime>) -> bool {
    use std::os::unix::fs::MetadataExt;
    let (Some(since), Ok(m)) = (since, std::fs::symlink_metadata(p)) else { return false };
    let at = std::time::UNIX_EPOCH + Duration::new(m.ctime().max(0) as u64, m.ctime_nsec().clamp(0, 999_999_999) as u32);
    at >= since
}

/// `dir` and every folder below it watched with inotify (audit finding 10: the organizer's rules
/// "with subfolders" were never told of a change). One watch per folder, up to half the inotify limit;
/// new folders are watched as they come, folders moved away are let go.
/// Answers at once: only the root is watched here, the walk of the tree runs on the watch's thread,
/// and a tree too big to watch says so later in a burst with `error`.
pub fn watch_tree(dir: &Path, debounce: Duration, on_change: impl Fn(TreeBurst) + Send + 'static) -> anyhow::Result<Watch> {
    let (cap, limit) = max_watches();
    watch_tree_capped(dir, debounce, cap, limit, on_change)
}

fn watch_tree_capped(dir: &Path, debounce: Duration, cap: usize, limit: Option<usize>, on_change: impl Fn(TreeBurst) + Send + 'static) -> anyhow::Result<Watch> {
    anyhow::ensure!(dir.is_dir(), "not a folder: {}", dir.display());
    let ino = init()?;
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes())?;
    let root_wd = unsafe { libc::inotify_add_watch(ino.as_raw_fd(), c.as_ptr(), MASK) };
    anyhow::ensure!(root_wd >= 0, "inotify_add_watch {}: {}", dir.display(), std::io::Error::last_os_error());
    let mut t = Tree::new(ino.as_raw_fd(), dir, cap, limit);
    t.root_wd = root_wd;
    // (a little before now: the kernel stamps files with a coarse clock, a few ms behind)
    t.since = Some(std::time::SystemTime::now() - Duration::from_millis(50));
    t.dirs.insert(root_wd, dir.to_path_buf());
    let t = Arc::new(Mutex::new((t, HashSet::<PathBuf>::new())));
    let (t_start, t_emit) = (t.clone(), t.clone());
    let start = move |stop: i32| {
        let mut g = t_start.lock().unwrap();
        g.0.stop = stop;
        g.0.walk();
        g.0.since = None;
        // A tree only partly watched would miss changes without saying so: refuse it with a reason
        // the user can act on (the organizer shows it) instead of watching part of it.
        if g.0.exhausted {
            return Err(TreeBurst { error: Some(g.0.exhausted_error()), ..Default::default() });
        }
        let late = std::mem::take(&mut g.0.late);
        Ok((!late.is_empty()).then(|| TreeBurst { paths: late, ..Default::default() }))
    };
    let take = move |b: &mut TreeBurst, e: &libc::inotify_event, name: &[u8]| {
        let mut g = t.lock().unwrap();
        let (t, seen) = &mut *g;
        tree_take(t, seen, b, e, name)
    };
    spawn(ino, debounce, start, take, move |mut b: TreeBurst| {
        {
            let mut g = t_emit.lock().unwrap();
            let t = &mut g.0;
            // The walk an overflow (or a folder going from a partial tree) asked for, at most once a
            // second: a big tree under steady writes overflowed again during its own walk and walked
            // for ever. Waiting here holds the reader; the kernel keeps the events meanwhile.
            if t.walk_due && !t.dead {
                // (a dropped watch stops waiting at once, M4)
                if let Some(left) = t.last_walk.map(|w| WALK_EVERY.saturating_sub(w.elapsed())) {
                    if wait_stop(t.stop, left) {
                        return;
                    }
                }
                t.walk();
                if t.stopped {
                    return;
                }
            }
        }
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
    if t.dead {
        return;
    }
    if t.partial {
        b.rescan = true;
    }
    if e.mask & libc::IN_Q_OVERFLOW != 0 {
        // Events were lost, folders made meanwhile among them: walk the tree again (when the burst
        // goes out, see watch_tree) so they are watched from now on, then rescan.
        b.rescan = true;
        t.walk_due = true;
        return;
    }
    if e.wd == t.root_wd && e.mask & (libc::IN_IGNORED | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0 {
        // The root went away or moved: its new place is not known, and every path built from the old
        // one would be wrong. One rescan, then nothing; the organizer sees the folder missing.
        b.rescan = true;
        t.dead = true;
        let root = t.root.clone();
        t.remove(&root);
        return;
    }
    if e.mask & libc::IN_IGNORED != 0 {
        t.dirs.remove(&e.wd);
        return;
    }
    if e.mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0 {
        // a folder below says so in its parent's event too
        return;
    }
    let Some(parent) = t.dirs.get(&e.wd) else { return };
    if name.is_empty() || is_temp_name(&String::from_utf8_lossy(name)) {
        return;
    }
    let path = parent.join(std::ffi::OsStr::from_bytes(name));
    let mut paths = vec![path.clone()];
    if e.mask & libc::IN_ISDIR != 0 {
        if e.mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0 {
            t.add(&path, Some(&mut paths));
        } else if e.mask & (libc::IN_MOVED_FROM | libc::IN_DELETE) != 0 {
            t.remove(&path);
            // a partial tree may fit again once a folder is gone: walk it again to know
            t.walk_due |= t.partial;
        }
        // (the new folder may be the one past the cap)
        b.rescan |= t.partial;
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

fn run<S: Default>(ino: OwnedFd, stop: Arc<OwnedFd>, debounce: Duration, init: Option<S>, mut take: impl FnMut(&mut S, &libc::inotify_event, &[u8]), emit: impl Fn(S)) {
    let mut buf = vec![0u8; 64 * 1024];
    let mut last = Instant::now();
    // (a burst given by `start` goes out like one gathered here)
    let mut first: Option<Instant> = init.is_some().then_some(last);
    let mut state = init.unwrap_or_default();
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
    fn work_names_are_ignored_by_both_watches() {
        assert!(is_temp_name(".rf-0123456789abcdef.part") && is_temp_name(".rf-0123456789abcdef.old") && is_temp_name("a.rf-part"));
        assert!(!is_temp_name("a.txt") && !is_temp_name(".rf-xyz.part"));
        let d = scratch("tree-temp");
        let (_ino, mut t) = bare_tree(&d, 100);
        let (mut b, mut seen) = (TreeBurst::default(), HashSet::new());
        let e = event(t.root_wd, libc::IN_CREATE);
        tree_take(&mut t, &mut seen, &mut b, &e, b".rf-0123456789abcdef.part");
        tree_take(&mut t, &mut seen, &mut b, &e, b".rf-0123456789abcdef.old");
        assert!(b.paths.is_empty() && !b.rescan);
        tree_take(&mut t, &mut seen, &mut b, &e, b"real.txt");
        assert_eq!(b.paths, vec![d.join("real.txt")]);
        let _ = std::fs::remove_dir_all(&d);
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
        // the copy engine's names for work in progress (ops.rs `sibling`)
        std::fs::write(d.join(".rf-0123456789abcdef.part"), b"z").unwrap();
        std::fs::write(d.join(".rf-0123456789abcdef.old"), b"z").unwrap();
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

        // a file deep below (written again until seen: the tree is walked on the watch's thread
        // after watch_tree answered, so the first write may come before the folder's watch)
        let deep = d.join("a/b/c/deep.txt");
        let end = Instant::now() + Duration::from_secs(5);
        let (mut paths, mut rescan) = (Vec::new(), false);
        while !paths.contains(&deep) && Instant::now() < end {
            std::fs::write(&deep, b"x").unwrap();
            if let Ok(b) = rx.recv_timeout(Duration::from_millis(200)) {
                paths.extend(b.paths);
                rescan |= b.rescan;
            }
        }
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

    fn event(wd: i32, mask: u32) -> libc::inotify_event {
        let mut e: libc::inotify_event = unsafe { std::mem::zeroed() };
        e.wd = wd;
        e.mask = mask;
        e
    }

    /// A tree watch on `d` without its thread, so a test can feed it events one by one.
    fn bare_tree(d: &Path, cap: usize) -> (OwnedFd, Tree) {
        let ino = init().unwrap();
        let mut t = Tree::new(ino.as_raw_fd(), d, cap, Some(cap * 2));
        t.walk();
        t.root_wd = t.dirs.iter().find(|(_, p)| p.as_path() == d).map(|(&wd, _)| wd).unwrap();
        (ino, t)
    }

    #[test]
    fn a_new_folder_s_files_made_before_its_watch_are_reported() {
        // The race made real: the folder and its file exist before the folder is watched, so only the
        // walk of the new folder (not an event) can tell the file.
        let d = scratch("tree-race");
        let (_ino, mut t) = bare_tree(&d, 100);
        std::fs::create_dir_all(d.join("new/inner")).unwrap();
        std::fs::write(d.join("new/inner/early.txt"), b"x").unwrap();
        let (mut b, mut seen) = (TreeBurst::default(), HashSet::new());
        let e = event(t.root_wd, libc::IN_CREATE | libc::IN_ISDIR);
        tree_take(&mut t, &mut seen, &mut b, &e, b"new");
        assert!(!b.rescan);
        assert!(b.paths.contains(&d.join("new/inner/early.txt")), "{:?}", b.paths);
        assert!(t.dirs.values().any(|p| p == &d.join("new/inner")));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_real_overflow_rescans_and_watches_folders_made_meanwhile() {
        let d = scratch("tree-overflow");
        let (ino, mut t) = bare_tree(&d, 100);
        assert_eq!(t.dirs.len(), 1);
        // made while the events are being lost: no IN_CREATE for it is ever read
        std::fs::create_dir_all(d.join("lost/deeper")).unwrap();
        // more events than the kernel queues (fs.inotify.max_queued_events, 16384 by default) while nobody reads
        let queued = std::fs::read_to_string("/proc/sys/fs/inotify/max_queued_events").ok().and_then(|s| s.trim().parse::<usize>().ok()).unwrap_or(16384);
        if queued > 200_000 {
            eprintln!("max_queued_events = {queued}: too many to overflow in a test, skipped");
            return;
        }
        for i in 0..queued / 2 + 10 {
            let f = d.join(format!("f{i}"));
            std::fs::write(&f, b"").unwrap();
            std::fs::remove_file(&f).unwrap();
        }
        let mut buf = vec![0u8; 64 * 1024];
        let (mut b, mut seen, mut overflowed) = (TreeBurst::default(), HashSet::new(), false);
        loop {
            let n = unsafe { libc::read(ino.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n <= 0 {
                break;
            }
            let mut off = 0usize;
            let header = std::mem::size_of::<libc::inotify_event>();
            while off + header <= n as usize {
                let e: libc::inotify_event = unsafe { std::ptr::read_unaligned(buf.as_ptr().add(off) as *const libc::inotify_event) };
                let name = &buf[off + header..off + header + e.len as usize];
                off += header + e.len as usize;
                let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
                overflowed |= e.mask & libc::IN_Q_OVERFLOW != 0;
                tree_take(&mut t, &mut seen, &mut b, &e, &name[..end]);
            }
        }
        assert!(overflowed, "the kernel did not overflow");
        assert!(b.rescan && t.walk_due);
        // the walk runs when the burst goes out (watch_tree's emit does this)
        t.walk();
        assert!(!t.walk_due && !t.partial);
        assert!(t.dirs.values().any(|p| p == &d.join("lost/deeper")), "{:?}", t.dirs);
        assert_eq!(t.dirs.len(), 3);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_tree_of_exactly_the_cap_is_not_partial_after_a_new_walk() {
        let d = scratch("tree-exact");
        std::fs::create_dir_all(d.join("a/b")).unwrap();
        let (_ino, mut t) = bare_tree(&d, 3);
        assert!(!t.partial && t.dirs.len() == 3);
        t.walk();
        assert!(!t.partial, "re-walking the same folders must not count them twice");
        // one folder too many: partial; once it is gone, a walk clears it again
        std::fs::create_dir(d.join("c")).unwrap();
        t.walk();
        assert!(t.partial);
        std::fs::remove_dir(d.join("c")).unwrap();
        t.walk();
        assert!(!t.partial);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_partial_tree_gives_paths_again_once_a_folder_is_gone() {
        // the real thread: over the cap every burst is a rescan; a folder removed lets it fit again
        let d = scratch("tree-refit");
        std::fs::create_dir_all(d.join("a/b")).unwrap();
        let (tx, rx) = channel();
        let _w = watch_tree_capped(&d, Duration::from_millis(50), 3, None, move |b| {
            let _ = tx.send(b);
        })
        .unwrap();
        // M5: the first walk (of 3 folders, the cap) must be over before the 4th folder comes, or the
        // walk meets 4 and fails. Events are read only after it: the first burst says it is over.
        let probe = d.join("probe.txt");
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            std::fs::write(&probe, b"x").unwrap();
            if rx.recv_timeout(Duration::from_millis(100)).is_ok() || Instant::now() > end {
                break;
            }
        }
        while rx.recv_timeout(Duration::from_millis(150)).is_ok() {}
        std::fs::create_dir(d.join("c")).unwrap(); // the 4th folder: not watched, the tree is partial
        let b = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(b.rescan && b.error.is_none());
        std::fs::write(d.join("x.txt"), b"x").unwrap();
        assert!(rx.recv_timeout(Duration::from_secs(5)).unwrap().rescan, "partial: a rescan");
        std::fs::remove_dir(d.join("c")).unwrap();
        let _ = rx.recv_timeout(Duration::from_secs(5)).unwrap(); // the removal (walks again as it goes out)
        let late = d.join("a/b/late.txt");
        std::fs::write(&late, b"x").unwrap();
        let (paths, rescan) = gather_tree(&rx, |p| p.contains(&late));
        assert!(!rescan && paths.contains(&late), "{paths:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn dropping_the_watch_stops_a_walk_and_its_start_error() {
        // M4: a walk of a big tree went on to the end after the watch was dropped
        let d = scratch("tree-stop");
        for i in 0..200 {
            std::fs::create_dir_all(d.join(format!("d{i}"))).unwrap();
        }
        let ev = unsafe { OwnedFd::from_raw_fd(libc::eventfd(1, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK)) };
        let ino = init().unwrap();
        let mut t = Tree::new(ino.as_raw_fd(), &d, 1000, None);
        t.stop = ev.as_raw_fd();
        t.walk();
        assert!(t.stopped && t.dirs.len() <= STOP_EVERY, "{} folders watched", t.dirs.len());
        // the same walk with nobody stopping it watches all of them
        let mut t = Tree::new(ino.as_raw_fd(), &d, 1000, None);
        t.walk();
        assert!(!t.stopped && t.dirs.len() == 201);
        // what a start gives after the watch was dropped (the error of a rule that is gone) is not told
        let (tx, rx) = channel::<TreeBurst>();
        let w = spawn(
            init().unwrap(),
            Duration::from_millis(20),
            |stop| {
                let _ = wait_stop(stop, Duration::from_secs(5));
                Err(TreeBurst { error: Some("too many".into()), ..Default::default() })
            },
            |_: &mut TreeBurst, _, _| {},
            move |b| {
                let _ = tx.send(b);
            },
        )
        .unwrap();
        drop(w);
        assert!(rx.recv_timeout(Duration::from_millis(500)).is_err());
        // ... and a dropped watch does not sleep out the wait before its next walk
        assert!(wait_stop(ev.as_raw_fd(), Duration::from_secs(5)));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_file_made_after_ok_before_its_folder_s_watch_is_reported() {
        // L1: watch_tree answers Ok before the walk; a file made in a subfolder meanwhile had no event
        let d = scratch("tree-late");
        std::fs::create_dir_all(d.join("a/b")).unwrap();
        std::fs::write(d.join("a/b/old.txt"), b"x").unwrap();
        std::fs::write(d.join("root-old.txt"), b"x").unwrap();
        std::thread::sleep(Duration::from_millis(150));
        let ino = init().unwrap();
        let mut t = Tree::new(ino.as_raw_fd(), &d, 100, None);
        t.since = Some(std::time::SystemTime::now() - Duration::from_millis(50));
        std::fs::write(d.join("a/b/new.txt"), b"x").unwrap();
        t.walk();
        assert_eq!(t.late, vec![d.join("a/b/new.txt")]);
        // the burst that the start gives goes out through the run loop
        let (tx, rx) = channel();
        let w = spawn(init().unwrap(), Duration::from_millis(20), |_| Ok(Some(TreeBurst { paths: vec![PathBuf::from("x")], ..Default::default() })), |_: &mut TreeBurst, _, _| {}, move |b| {
            let _ = tx.send(b);
        })
        .unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap().paths, vec![PathBuf::from("x")]);
        drop(w);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_walk_lets_go_of_watches_whose_ignored_event_was_lost() {
        let d = scratch("tree-stale");
        std::fs::create_dir_all(d.join("a")).unwrap();
        let (_ino, mut t) = bare_tree(&d, 100);
        t.dirs.insert(9999, d.join("gone")); // as if its IN_IGNORED had been lost in an overflow
        t.walk();
        assert!(!t.dirs.contains_key(&9999), "{:?}", t.dirs);
        assert_eq!(t.dirs.len(), 2);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_moved_root_stops_the_tree_instead_of_giving_old_paths() {
        let d = scratch("tree-moved");
        std::fs::create_dir_all(d.join("a")).unwrap();
        let (_ino, mut t) = bare_tree(&d, 100);
        let a_wd = t.dirs.iter().find(|(_, p)| p.ends_with("a")).map(|(&wd, _)| wd).unwrap();
        let (mut b, mut seen) = (TreeBurst::default(), HashSet::new());
        let e = event(t.root_wd, libc::IN_MOVE_SELF);
        tree_take(&mut t, &mut seen, &mut b, &e, b"");
        assert!(b.rescan && t.dead && t.dirs.is_empty());
        let mut b = TreeBurst::default();
        tree_take(&mut t, &mut seen, &mut b, &event(a_wd, libc::IN_CREATE), b"x.txt");
        assert!(b.paths.is_empty() && !b.rescan);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn tree_watch_answers_at_once_and_tells_the_limit_later() {
        let d = scratch("tree-cap");
        std::fs::create_dir_all(d.join("a/b")).unwrap();
        std::fs::create_dir_all(d.join("c")).unwrap();
        let (tx, rx) = channel();
        // over the cap: Ok at once (the walk is the thread's), the error comes as a burst
        let _w = watch_tree_capped(&d, Duration::from_millis(50), 2, Some(1234), move |b| {
            let _ = tx.send(b);
        })
        .expect("answers Ok before walking");
        let b = rx.recv_timeout(Duration::from_secs(5)).expect("the error burst");
        let err = b.error.expect("an error");
        assert!(err.contains("max_user_watches = 1234"), "{err}");
        // the limit not read: the text does not make one up
        let (tx, rx) = channel();
        let _w = watch_tree_capped(&d, Duration::from_millis(50), 2, None, move |b| {
            let _ = tx.send(b);
        })
        .unwrap();
        let err = rx.recv_timeout(Duration::from_secs(5)).unwrap().error.unwrap();
        assert!(err.contains("unknown") && !err.contains("= 4"), "{err}");
        // under the cap: no error
        let (tx, rx) = channel();
        let _w = watch_tree_capped(&d, Duration::from_millis(50), 4, None, move |b| {
            let _ = tx.send(b);
        })
        .unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        assert!(max_watches().0 >= 1);
        let _ = std::fs::remove_dir_all(&d);
    }
}
