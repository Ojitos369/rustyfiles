//! Copy, move and permanent delete on Linux, behind `fileops`, `fastcopy` and `fastdelete` (issue 2: they were stubs that
//! failed with "not implemented"). Plain `std::fs` plus `renameat2`: there is no shell engine to hand the work to, so this is
//! the whole engine. It keeps the contract the app relies on with the Windows engine: undo pairs in `tracker.results`,
//! progress through `on_progress` and `bytes`, `Ok(false)` when the user cancelled, pause and the speed limit honoured,
//! and the conflicts asked in one list through `tracker.ask`.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::IntoRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use crate::fastcopy::{Conflict, Resolve};
use crate::fileops::{Tracker, Transfer};

// ---------------------------------------------------------------------------------------------------------------------
// Copy and move
// ---------------------------------------------------------------------------------------------------------------------

/// What an item is on the disk, whatever name reaches it (a link, `..`, a bind mount, a case-blind file system).
type Id = (u64, u64);

fn id_of(m: &std::fs::Metadata) -> Id {
    (m.dev(), m.ino())
}

/// What the walk found so far: items (folders, files and links) to count, bytes to show. Filled
/// beside the copy by another thread (audit finding 11: a whole walk before the first byte made a
/// big transfer wait), so a reader takes it as at least what is already done.
#[derive(Default)]
struct Meter {
    items: AtomicU32,
    bytes: AtomicU64,
}

/// Adds `p` and all it holds to `m`, until `stop` says so. An entry that cannot be read is only
/// missing from the count: the copy itself reports it. Only files have bytes to copy (a link's size
/// is its target's name, and the copy never counts it).
fn measure(p: &Path, m: &Meter, stop: &dyn Fn() -> bool) {
    if stop() {
        return;
    }
    let Ok(md) = std::fs::symlink_metadata(p) else { return };
    m.items.fetch_add(1, Ordering::Relaxed);
    if md.is_dir() {
        if let Ok(rd) = std::fs::read_dir(p) {
            for e in rd.flatten() {
                measure(&e.path(), m, stop);
            }
        }
    } else if md.is_file() {
        m.bytes.fetch_add(md.len(), Ordering::Relaxed);
    }
}

/// What a file or link was when its copy ended: a move removes the source only while it is still
/// that (the copy can be hours before the removal, and the file edited meanwhile, review v3 H1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    ino: u64,
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

fn stamp(m: &std::fs::Metadata) -> Stamp {
    Stamp { ino: m.ino(), len: m.len(), mtime: (m.mtime(), m.mtime_nsec()), ctime: (m.ctime(), m.ctime_nsec()) }
}

/// Whether a file read as `before` and then `after`, giving `read` bytes, changed meanwhile. A read
/// that stops short of the size it had and did not end with it grown is a short read (a network or
/// FUSE file system can end early): not the whole file, so a move keeps the source (review v3 H2). A
/// size of 0 says nothing (/proc).
fn changed_while_read(before: &Stamp, after: &Stamp, read: u64) -> bool {
    after.len != before.len || after.mtime != before.mtime || (before.len > 0 && read != before.len)
}

/// Whether `p` is on a network or FUSE file system (NFS, SMB/CIFS, FUSE, 9p), where one item
/// mounted twice has two device numbers.
fn remote_fs(p: &Path) -> bool {
    let Ok(c) = std::ffi::CString::new(p.as_os_str().as_bytes()) else { return false };
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: a NUL-terminated path and a struct of the right type, both living through the call
    if unsafe { libc::statfs(c.as_ptr(), &mut s) } != 0 {
        return false;
    }
    // (f_type's width differs between targets; the magic numbers are 32 bits)
    matches!(s.f_type as u32, 0x6969 | 0x517b | 0xff53_4d42 | 0xfe53_4d42 | 0x6573_5546 | 0x0102_1997)
}

/// Whether two items with different device numbers are one item seen through two mounts: on a
/// network or FUSE file system, the same inode with the same size and times to the nanosecond. A
/// move would copy it over itself and then remove the only copy (review v3 H4). Pure, for the test.
fn one_item_twice(a: (u64, Stamp), b: (u64, Stamp), remote: bool) -> bool {
    remote && a.0 != b.0 && a.1 == b.1
}

/// [`one_item_twice`] for two items on the disk.
fn seen_twice(src: &Path, a: &std::fs::Metadata, dst: &Path, b: &std::fs::Metadata) -> bool {
    let (sa, sb) = ((a.dev(), stamp(a)), (b.dev(), stamp(b)));
    // (the file systems are asked only when all else matches)
    one_item_twice(sa, sb, true) && one_item_twice(sa, sb, remote_fs(src) || remote_fs(dst))
}

/// The copied items of one source, as (source, its copy, the file or link as copied; `None` for a
/// folder), each folder after what it held.
type Copied = Vec<(PathBuf, PathBuf, Option<Stamp>)>;

struct Run<'a> {
    tracker: &'a Tracker,
    meter: &'a Meter,
    done_items: u32,
    done_bytes: u64,
    errors: Vec<String>,
    /// What went, but not quite as asked: a source kept because it changed while it was copied, a
    /// replaced item that could not be removed. Said at the end; they hold nothing else back.
    notes: Vec<String>,
    /// What the copy of the current item brought over: a move removes exactly these from the source
    /// and nothing else (audit finding 1).
    copied: Copied,
    /// The folders new entries went into, synced before a move removes its source (audit finding 4).
    dirs: HashSet<PathBuf>,
    /// The current item may take the place of what is at its destination (answered "Replace", or a
    /// folder merging into one): anything else never replaces what is there (review finding 4).
    replace: bool,
    /// A move: each file is on the disk before its source goes. A copy leaves that to the system
    /// (review finding 11: a sync per file made thousands of small files crawl).
    sync: bool,
    /// The current item's destination folder: when it lies inside what is copied, it is not copied into itself (review finding 2).
    skip: Option<Id>,
    /// What the current item brought that was not there before, the outermost of it only: what Undo
    /// removes (or, of a move, moves back). Merged into, a folder that was there is not in it; its
    /// new items are (review v3, Undo of a merged copy sent the whole folder to the trash).
    made: Vec<(PathBuf, PathBuf)>,
    /// Inside a folder in `made`: what is copied there goes with it.
    inside_new: bool,
    /// A move: an item that replaced one is in `made` too (moving it back loses nothing more); in a
    /// copy it is not, as removing it would remove the only version left of that name.
    moving: bool,
}

impl<'a> Run<'a> {
    fn new(tracker: &'a Tracker, meter: &'a Meter) -> Self {
        Run {
            tracker,
            meter,
            done_items: 0,
            done_bytes: 0,
            errors: Vec::new(),
            notes: Vec::new(),
            copied: Vec::new(),
            dirs: HashSet::new(),
            replace: false,
            sync: false,
            skip: None,
            made: Vec::new(),
            inside_new: false,
            moving: false,
        }
    }
    fn cancelled(&self) -> bool {
        // a paused operation waits here (the Status Center's pause button)
        while self.tracker.paused.load(Ordering::Relaxed) && !self.tracker.cancel.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(100));
        }
        self.tracker.cancel.load(Ordering::Relaxed)
    }
    /// The totals as far as they are known: never below what is already done.
    fn totals(&self) -> (u32, u64) {
        let items = self.meter.items.load(Ordering::Relaxed).max(self.done_items).max(1);
        (items, self.meter.bytes.load(Ordering::Relaxed).max(self.done_bytes))
    }
    fn step(&mut self, name: &Path) {
        self.done_items = self.done_items.saturating_add(1);
        let label = name.file_name().map(|n| n.to_string_lossy().into_owned());
        // (total, done): the order the app reads (status_center) and the Windows engine sends
        (self.tracker.on_progress)(self.totals().0, self.done_items, label);
    }
    fn add_bytes(&mut self, n: u64) {
        self.done_bytes += n;
        self.tracker.bytes.set(self.done_bytes, self.totals().1);
    }
    fn fail(&mut self, p: &Path, e: &std::io::Error) {
        self.tracker.failures.lock().unwrap().push((e.raw_os_error().unwrap_or(-1), Some(p.to_path_buf())));
        self.errors.push(format!("{}: {e}", p.display()));
    }
    fn note(&mut self, p: &Path, what: &str) {
        self.notes.push(format!("{}: {what}", p.display()));
    }
}

/// `name (2).ext`, `name (3).ext`… the first one free in `dir`, also skipping the names `taken`
/// already has: a plan can send several sources of one name to one folder before any of them is on
/// disk (issue 2536). The name is kept as bytes: one that is not UTF-8 stays as it is (review finding 12).
/// With all of them taken it is `name` itself, which the copy then refuses to put over what is there.
fn free_name(dir: &Path, name: &OsStr, is_dir: bool, taken: &HashSet<PathBuf>) -> PathBuf {
    let b = name.as_bytes();
    let (stem, ext) = match b.iter().rposition(|&c| c == b'.') {
        Some(i) if i > 0 && !is_dir => (&b[..i], &b[i..]),
        _ => (b, &b[..0]),
    };
    for n in 2..100_000 {
        let mut v = stem.to_vec();
        v.extend_from_slice(format!(" ({n})").as_bytes());
        v.extend_from_slice(ext);
        let p = dir.join(OsString::from_vec(v));
        if std::fs::symlink_metadata(&p).is_err() && !taken.contains(&p) {
            return p;
        }
    }
    dir.join(name)
}

fn exists(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok()
}

fn is_dir(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
}

/// A random name of our own beside `dst`, `.rf-<16 hex>.<what>`, for work in progress.
fn sibling(dst: &Path, what: &str) -> PathBuf {
    let mut r = [0u8; 8];
    // SAFETY: writes at most `r.len()` bytes into `r`
    if unsafe { libc::getrandom(r.as_mut_ptr().cast(), r.len(), 0) } != r.len() as isize {
        // no random source: still unique enough, as the name is only ever created exclusively
        static N: AtomicU64 = AtomicU64::new(0);
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
        r = (t ^ (u64::from(std::process::id()) << 40) ^ N.fetch_add(0x9e37_79b9, Ordering::Relaxed)).to_ne_bytes();
    }
    dst.with_file_name(format!(".rf-{:016x}.{what}", u64::from_ne_bytes(r)))
}

/// Whether `name` is one `sibling` makes: a folder watch leaves these out (the rename at the end is the change to show).
pub(crate) fn is_work_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(".rf-") else { return false };
    let Some((hex, what)) = rest.split_once('.') else { return false };
    hex.len() == 16 && hex.bytes().all(|b| b.is_ascii_hexdigit()) && (what == "part" || what == "old")
}

/// Work items of ours left in `dir` by a copy that never ended (a crash, a power cut) and older than
/// a day, written to the log once per folder in a session. Never removed here: a `.old` can be the
/// only version left of a replaced item.
fn say_leftovers(dir: &Path) {
    static SEEN: std::sync::Mutex<Option<HashSet<PathBuf>>> = std::sync::Mutex::new(None);
    if !SEEN.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashSet::new).insert(dir.to_path_buf()) {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        if !is_work_name(&e.file_name().to_string_lossy()) {
            continue;
        }
        let age = e.metadata().ok().and_then(|m| m.modified().ok()).and_then(|t| t.elapsed().ok());
        if age.is_some_and(|a| a > Duration::from_secs(24 * 3600)) {
            log::warn!("copy: left by a copy or move that did not end: {}", e.path().display());
        }
    }
}

/// An item of ours beside the destination (a file or folder being copied, audit finding 2). It
/// goes away when dropped, on an error or a cancel, unless it was put in place.
struct Part(Option<PathBuf>);

impl Part {
    /// Makes a new item with `make` under a random name that is not there yet: `make` must fail
    /// with `AlreadyExists` rather than reuse or follow what it finds (`create_new`, `mkdir`,
    /// `symlink`), so nothing at the name, a link least of all, is ever written into.
    fn new<T>(dst: &Path, make: impl Fn(&Path) -> std::io::Result<T>) -> std::io::Result<(Part, T)> {
        for _ in 0..16 {
            let p = sibling(dst, "part");
            match make(&p) {
                Ok(v) => return Ok((Part(Some(p)), v)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(std::io::ErrorKind::AlreadyExists.into())
    }
    fn path(&self) -> &Path {
        self.0.as_deref().expect("a part in place is not used again")
    }
    fn placed(mut self) {
        self.0 = None;
    }
}

impl Drop for Part {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            // a read-only folder copied into it already has its own mode, which keeps what it holds
            // from being removed: ours, so opened up and removed again (review finding 10)
            if remove_any(&p).is_err() {
                open_up(&p);
                let _ = remove_any(&p);
            }
        }
    }
}

/// Gives every folder in `p` (ours) back the right to remove what it holds.
fn open_up(p: &Path) {
    if !is_dir(p) {
        return;
    }
    let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700));
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            open_up(&e.path());
        }
    }
}

/// `renameat2(from, to, flags)`.
fn rename_with(from: &Path, to: &Path, flags: libc::c_uint) -> std::io::Result<()> {
    let c = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes()).map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput));
    let (from, to) = (c(from)?, c(to)?);
    // SAFETY: two NUL-terminated paths that live through the call
    let rc = unsafe { libc::syscall(libc::SYS_renameat2, libc::AT_FDCWD, from.as_ptr(), libc::AT_FDCWD, to.as_ptr(), flags) };
    if rc == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

/// The kernel or file system does not know the flag asked of `renameat2`.
fn unsupported(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::EINVAL) | Some(libc::ENOSYS))
}

/// Renames onto nothing: what is at `to`, or turned up there meanwhile, is never replaced.
fn rename_new(from: &Path, to: &Path) -> std::io::Result<()> {
    match crate::fileops::rename_no_replace(from, to) {
        Err(e) if unsupported(&e) => {
            // a file system without the flag: looked at, then renamed (the window is the one rename)
            if exists(to) {
                return Err(std::io::ErrorKind::AlreadyExists.into());
            }
            std::fs::rename(from, to)
        }
        r => r,
    }
}

/// Puts `new` (a finished copy, or the source of a move) at `dst`. Without `replace`, an item at
/// `dst` stays and this fails with `AlreadyExists`. With it, a file over a file is one rename,
/// which replaces in one step; across kinds the two are swapped in one step (`RENAME_EXCHANGE`) and
/// the old one removed after; where the file system cannot swap, the old item steps aside to a
/// backup and comes back if the new one cannot go in. `Ok(Some(_))`: the new item is in place, but
/// the old one could not be removed, and is left where the text says (review finding 4).
fn place(new: &Path, dst: &Path, replace: bool) -> std::io::Result<Option<String>> {
    let new_dir = std::fs::symlink_metadata(new)?.is_dir();
    let old_dir = match std::fs::symlink_metadata(dst) {
        Ok(m) => Some(m.is_dir()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    if !replace || old_dir.is_none() {
        return rename_new(new, dst).map(|()| None);
    }
    if old_dir == Some(false) && !new_dir {
        return std::fs::rename(new, dst).map(|()| None);
    }
    let old_at = match rename_with(new, dst, libc::RENAME_EXCHANGE) {
        // the old item now has `new`'s name
        Ok(()) => new.to_path_buf(),
        Err(e) if unsupported(&e) => {
            // another file system is EXDEV here, before anything was moved aside
            let parent = dst.parent().unwrap_or(Path::new("/"));
            if std::fs::symlink_metadata(new)?.dev() != std::fs::metadata(parent)?.dev() {
                return Err(std::io::Error::from_raw_os_error(libc::EXDEV));
            }
            let backup = sibling(dst, "old");
            rename_new(dst, &backup)?;
            if let Err(e) = rename_new(new, dst) {
                if let Err(back) = rename_new(&backup, dst) {
                    return Err(std::io::Error::new(back.kind(), format!("{e}; the replaced item is kept at {}", backup.display())));
                }
                return Err(e);
            }
            backup
        }
        Err(e) => return Err(e),
    };
    Ok(remove_any(&old_at).err().map(|e| format!("in place, but the replaced item is left at {}: {e}", old_at.display())))
}

/// Syncs a folder, so the entries made in it outlive a power cut. A file system that cannot sync
/// a folder (EINVAL) has nothing more to do.
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    match std::fs::File::open(dir)?.sync_all() {
        Err(e) if e.raw_os_error() == Some(libc::EINVAL) => Ok(()),
        r => r,
    }
}

/// How the copy of one file ended.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Whole(Stamp),
    /// Copied as far as it read, but the source changed meanwhile (a log being written): a move keeps it.
    Changed,
    Cancelled,
}

/// Copies one file's bytes, permissions and times; a link as a link. The copy is made under a name
/// of our own and takes `dst`'s place only once it is whole (and, in a move, on the disk).
fn copy_file(src: &Path, dst: &Path, run: &mut Run) -> std::io::Result<Outcome> {
    let md = std::fs::symlink_metadata(src)?;
    if md.file_type().is_symlink() {
        let target = std::fs::read_link(src)?;
        let (part, ()) = Part::new(dst, |p| std::os::unix::fs::symlink(&target, p))?;
        let left = place(part.path(), dst, run.replace)?;
        part.placed();
        if let Some(left) = left {
            run.note(dst, &left);
        }
        return Ok(Outcome::Whole(stamp(&md)));
    }
    // a pipe or a device would block the read, or never end
    if !md.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
    }
    let mut from = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(src)?;
    let before = from.metadata()?;
    let start = stamp(&before);
    let (part, mut to) = Part::new(dst, |p| {
        std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(p)
    })?;
    // (no megabyte zeroed for each small file; a file of /proc says 0 and still has some)
    let mut buf = vec![0u8; (before.len() as usize).clamp(64 << 10, 1 << 20)];
    let limit = run.tracker.limit.load(Ordering::Relaxed);
    let started = std::time::Instant::now();
    let mut copied: u64 = 0;
    loop {
        if run.cancelled() {
            return Ok(Outcome::Cancelled);
        }
        // read to the end: what a file holds is what it reads, not its size (/proc, /sys, FUSE; review finding 5)
        let n = match from.read(&mut buf) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            r => r?,
        };
        if n == 0 {
            break;
        }
        to.write_all(&buf[..n])?;
        copied += n as u64;
        run.add_bytes(n as u64);
        // the speed limit from Settings (bytes per second, 0 = none)
        if limit > 0 {
            let should = Duration::from_secs_f64(copied as f64 / limit as f64);
            if let Some(wait) = should.checked_sub(started.elapsed()) {
                std::thread::sleep(wait);
            }
        }
    }
    // another program wrote to it meanwhile: the copy is what was read, and a move keeps the source
    let after = stamp(&from.metadata()?);
    let changed = changed_while_read(&start, &after, copied);
    to.set_permissions(std::fs::Permissions::from_mode(md.mode() & 0o7777))?;
    if let (Ok(a), Ok(m)) = (md.accessed(), md.modified()) {
        let _ = to.set_times(std::fs::FileTimes::new().set_accessed(a).set_modified(m));
    }
    // a move removes the source next: its copy is on the disk first, and a write the disk refuses
    // late (full, removed, I/O error) shows here (audit finding 4)
    // so does a copy that replaces a file: a power cut right after the rename must not leave an empty file instead of both
    if run.sync || (run.replace && exists(dst)) {
        match to.sync_all() {
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) => {}
            r => r?,
        }
    }
    // the copy verification from Settings, before the copy takes anything's place: Quick, the copy
    // holds as many bytes as were read; Full, it holds the same bytes as the source (review v3 H2)
    let verify = run.tracker.verify_mode();
    if verify != crate::fastcopy::Verify::Off && !changed {
        if to.metadata()?.len() != copied {
            return Err(std::io::Error::other("the copy is not the size of what was read"));
        }
        if verify == crate::fastcopy::Verify::Full && !same_bytes(src, part.path())? {
            return Err(std::io::Error::other("the copy does not hold the same bytes as the source"));
        }
    }
    // a network file system can say a failed write only at close, which dropping the file would not hear
    // SAFETY: the descriptor is ours, closed once
    if unsafe { libc::close(to.into_raw_fd()) } != 0 {
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EINTR) {
            return Err(e);
        }
    }
    let left = place(part.path(), dst, run.replace)?;
    part.placed();
    if let Some(left) = left {
        run.note(dst, &left);
    }
    Ok(if changed { Outcome::Changed } else { Outcome::Whole(after) })
}

/// Whether two files hold the same bytes, both read again.
fn same_bytes(a: &Path, b: &Path) -> std::io::Result<bool> {
    let open = |p: &Path| std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(p);
    let (mut fa, mut fb) = (open(a)?, open(b)?);
    let (mut ba, mut bb) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
    loop {
        let n = fill(&mut fa, &mut ba)?;
        if n != fill(&mut fb, &mut bb)? || ba[..n] != bb[..n] {
            return Ok(false);
        }
        if n == 0 {
            return Ok(true);
        }
    }
}

/// Reads until `buf` is full or the file ends.
fn fill(f: &mut std::fs::File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// Copies `src` (file or folder) to `dst`, merging into a real folder that is there when the item
/// may replace. `false`: cancelled.
fn copy_tree(src: &Path, dst: &Path, run: &mut Run) -> bool {
    if run.cancelled() {
        return false;
    }
    let md = match std::fs::symlink_metadata(src) {
        Ok(m) => m,
        Err(e) => {
            run.fail(src, &e);
            return true;
        }
    };
    // the folder this copy goes into, met inside what it copies: not copied into itself (review finding 2)
    if md.is_dir() && run.skip == Some(id_of(&md)) {
        return true;
    }
    if std::fs::symlink_metadata(dst).is_ok_and(|dm| seen_twice(src, &md, dst, &dm)) {
        run.fail(src, &std::io::Error::other("it looks like the same item as the destination, seen through two mounts: nothing was replaced or removed"));
        return true;
    }
    if let Some(parent) = dst.parent() {
        run.dirs.insert(parent.to_path_buf());
    }
    // a link in the source is copied as a link (`copy_file`), never followed into a folder
    if !md.is_dir() {
        let had = exists(dst);
        return match copy_file(src, dst, run) {
            Ok(Outcome::Whole(st)) => {
                run.copied.push((src.to_path_buf(), dst.to_path_buf(), Some(st)));
                if !run.inside_new && (!had || run.moving) {
                    run.made.push((src.to_path_buf(), dst.to_path_buf()));
                }
                run.step(src);
                true
            }
            Ok(Outcome::Changed) => {
                run.note(src, "it changed while it was copied: the copy has what was read, and the source stays");
                run.step(src);
                true
            }
            Ok(Outcome::Cancelled) => false,
            Err(e) => {
                run.fail(src, &e);
                true
            }
        };
    }
    match std::fs::symlink_metadata(dst) {
        // something turned up where nothing was to be replaced
        Ok(_) if !run.replace => {
            run.fail(dst, &std::io::ErrorKind::AlreadyExists.into());
            true
        }
        // a real folder: merged into
        Ok(m) if m.is_dir() => copy_dir_into(src, dst, &md, run, false),
        // anything else, a link to a folder too, is never written through (audit finding 3): the folder is built under a
        // name of our own and takes its place only when all of it arrived (audit finding 5)
        Ok(_) => {
            let part = match Part::new(dst, |p| std::fs::DirBuilder::new().mode(0o700).create(p)) {
                Ok((part, ())) => part,
                Err(e) => {
                    run.fail(dst, &e);
                    return true;
                }
            };
            let before = run.errors.len();
            // all of it is on the disk before the old item goes, in a copy too: a power cut right after
            // must not leave empty files instead of both (review v3 H3)
            let sync = std::mem::replace(&mut run.sync, true);
            let inside = std::mem::replace(&mut run.inside_new, true);
            let r = copy_dir_into(src, part.path(), &md, run, true);
            run.sync = sync;
            run.inside_new = inside;
            if !r {
                return false;
            }
            if run.errors.len() == before {
                let mut folders: Vec<PathBuf> = run.dirs.iter().filter(|d| d.starts_with(part.path())).cloned().collect();
                folders.push(part.path().to_path_buf());
                if let Some(e) = folders.iter().find_map(|d| sync_dir(d).err()) {
                    run.fail(dst, &e);
                    return true;
                }
                match place(part.path(), dst, true) {
                    Ok(left) => {
                        if let Some(parent) = dst.parent() {
                            let _ = sync_dir(parent);
                        }
                        if !run.inside_new && run.moving {
                            run.made.push((src.to_path_buf(), dst.to_path_buf()));
                        }
                        // the folders made inside it, and what was copied there, are now under `dst`
                        let inside: Vec<PathBuf> = run.dirs.iter().filter(|d| d.starts_with(part.path())).cloned().collect();
                        for d in inside {
                            run.dirs.remove(&d);
                            if let Ok(rel) = d.strip_prefix(part.path()) {
                                run.dirs.insert(dst.join(rel));
                            }
                        }
                        for (_, to, _) in run.copied.iter_mut() {
                            if let Ok(rel) = to.strip_prefix(part.path()) {
                                *to = if rel.as_os_str().is_empty() { dst.to_path_buf() } else { dst.join(rel) };
                            }
                        }
                        part.placed();
                        if let Some(left) = left {
                            run.note(dst, &left);
                        }
                    }
                    Err(e) => run.fail(dst, &e),
                }
            }
            true
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Err(e) = std::fs::create_dir(dst) {
                run.fail(dst, &e);
                return true;
            }
            if !run.inside_new {
                run.made.push((src.to_path_buf(), dst.to_path_buf()));
            }
            let inside = std::mem::replace(&mut run.inside_new, true);
            let r = copy_dir_into(src, dst, &md, run, true);
            run.inside_new = inside;
            r
        }
        Err(e) => {
            run.fail(dst, &e);
            true
        }
    }
}

/// Copies what the folder `src` holds into the real folder `dst`. Within it, items may replace (a merge).
/// `made`: `dst` was made by this copy, and takes the source folder's permissions; a folder that
/// was there keeps its own (review v3 H5).
fn copy_dir_into(src: &Path, dst: &Path, md: &std::fs::Metadata, run: &mut Run, made: bool) -> bool {
    if run.skip.is_none() {
        run.skip = std::fs::metadata(dst).ok().map(|m| id_of(&m));
    }
    let replace = std::mem::replace(&mut run.replace, true);
    let r = copy_dir_entries(src, dst, md, run, made);
    run.replace = replace;
    r
}

fn copy_dir_entries(src: &Path, dst: &Path, md: &std::fs::Metadata, run: &mut Run, made: bool) -> bool {
    run.step(src);
    let rd = match std::fs::read_dir(src) {
        Ok(rd) => rd,
        Err(e) => {
            run.fail(src, &e);
            return true;
        }
    };
    for entry in rd {
        // an entry that cannot be read is an error, not a file passed over: a move would remove it with its folder (audit finding 1)
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                run.fail(src, &e);
                continue;
            }
        };
        if !copy_tree(&entry.path(), &dst.join(entry.file_name()), run) {
            return false;
        }
    }
    if made {
        let _ = std::fs::set_permissions(dst, std::fs::Permissions::from_mode(md.mode() & 0o7777));
    }
    run.copied.push((src.to_path_buf(), dst.to_path_buf(), None));
    true
}

fn remove_any(p: &Path) -> std::io::Result<()> {
    let md = std::fs::symlink_metadata(p)?;
    if md.is_dir() { std::fs::remove_dir_all(p) } else { std::fs::remove_file(p) }
}

/// The end of a move across file systems: the new entries are synced, then the source loses what
/// the copy brought over, each folder after what it held. A folder that still holds something (it
/// arrived after the folder was read, or a file kept because it changed) stays and is said (audit
/// finding 1). An item that is its own copy (the same one by two names) is never removed (review
/// finding 1). `false`: something failed, the source is not all gone.
fn finish_move(run: &mut Run, copied: Copied, dirs: HashSet<PathBuf>) -> bool {
    for dir in dirs {
        if let Err(e) = sync_dir(&dir) {
            run.fail(&dir, &e);
            return false;
        }
    }
    let mut ok = true;
    // the files this removed a name of: another name of one (a hard link) has a new ctime from that alone
    let mut unlinked: HashSet<Id> = HashSet::new();
    for (p, to, copied_as) in copied {
        let id = match (std::fs::symlink_metadata(&p), std::fs::symlink_metadata(&to)) {
            (Ok(a), Ok(b)) if id_of(&a) != id_of(&b) => {
                // changed since its copy ended: the copy is the older version, so the source stays (review v3 H1).
                // (a folder has no stamp: removing what it held changes it, and a folder still holding something is not removed)
                let now = stamp(&a);
                let ours = |st: Stamp| unlinked.contains(&id_of(&a)) && Stamp { ctime: now.ctime, ..st } == now;
                if copied_as.is_some_and(|st| st != now && !ours(st)) {
                    run.note(&p, "kept: it changed after it was copied, and the copy has the older version");
                    continue;
                }
                id_of(&a)
            }
            _ => {
                run.fail(&p, &std::io::Error::other("kept: it could not be told apart from its copy"));
                ok = false;
                continue;
            }
        };
        let r = if copied_as.is_none() { std::fs::remove_dir(&p) } else { std::fs::remove_file(&p) };
        if r.is_ok() && copied_as.is_some() {
            unlinked.insert(id);
        }
        match r {
            Err(e) if e.raw_os_error() == Some(libc::ENOTEMPTY) => run.note(&p, "kept: it holds items that were not moved"),
            Err(e) => {
                run.fail(&p, &e);
                ok = false;
            }
            Ok(()) => {}
        }
    }
    ok
}

/// Copy or move `sources` into `dest_dir`. Returns like `fileops::transfer_tracked`.
pub fn transfer(kind: Transfer, sources: &[PathBuf], dest_dir: &Path, tracker: &Tracker) -> anyhow::Result<bool> {
    // the real folders the destination is in (as far as they exist yet), by what they are, not by the names given (review findings 1 and 2)
    let dest_chain: Vec<Id> = dest_dir.ancestors().find_map(|a| std::fs::canonicalize(a).ok()).map_or_else(Vec::new, |real| {
        real.ancestors().filter_map(|a| std::fs::metadata(a).ok()).map(|m| id_of(&m)).collect()
    });
    // A source inside another source (a folder and something in it, from a search result or on
    // the shelf) is moved with it: left in the list, its turn comes after the folder has taken it
    // away and the move fails with "path not found" (issue 2498).
    let mut kept: Vec<PathBuf> = Vec::with_capacity(sources.len());
    if kind == Transfer::Move {
        // (a set: comparing every source with every other one stalls on a hundred thousand of them, audit finding 11)
        let all: HashSet<&Path> = sources.iter().map(PathBuf::as_path).collect();
        for s in sources {
            if !s.ancestors().skip(1).any(|a| all.contains(a)) {
                kept.push(s.clone());
            }
        }
    } else {
        kept.extend_from_slice(sources);
    }
    let sources = kept;
    // A folder into itself or one of its own subfolders, by any name (a link, `..`, a bind mount), is
    // refused before anything is made, in the type the app shows in its own words (shellless.rs).
    for src in &sources {
        let own = std::fs::symlink_metadata(src).ok().filter(|m| m.is_dir()).is_some_and(|m| dest_chain.contains(&id_of(&m)));
        if own || (is_dir(src) && dest_dir.starts_with(src)) {
            return Err(crate::fileops::IntoOwnFolder { folder: src.clone() }.into());
        }
    }
    // (only now: a refused folder gets no new folder made inside it)
    std::fs::create_dir_all(dest_dir)?;
    say_leftovers(dest_dir);
    let dest_id = id_of(&std::fs::metadata(dest_dir)?);
    // what goes where, and whether it may replace what is there; a copy into its own folder keeps both without asking (Explorer's "- Copy")
    let mut plan: Vec<(PathBuf, PathBuf, bool)> = Vec::new();
    let mut conflicts: Vec<Conflict> = Vec::new();
    // where each conflict's item sits in the plan
    let mut conflict_at: Vec<usize> = Vec::new();
    for src in &sources {
        let Some(name) = src.file_name() else { continue };
        let dst = dest_dir.join(name);
        // already in the destination folder, by this name or another one
        let home = src.parent().and_then(|p| std::fs::metadata(p).ok()).is_some_and(|m| id_of(&m) == dest_id);
        if home || dst == *src {
            if kind == Transfer::Move {
                continue;
            }
            plan.push((src.clone(), free_name(dest_dir, name, is_dir(src), &HashSet::new()), false));
            continue;
        }
        if exists(&dst) {
            conflict_at.push(plan.len());
            let (sm, dm) = (std::fs::symlink_metadata(src).ok(), std::fs::symlink_metadata(&dst).ok());
            conflicts.push(Conflict {
                src: src.clone(),
                dst: dst.clone(),
                src_dir: sm.as_ref().is_some_and(|m| m.is_dir()),
                dst_dir: dm.as_ref().is_some_and(|m| m.is_dir()),
                src_size: sm.as_ref().map_or(0, |m| m.len()),
                dst_size: dm.as_ref().map_or(0, |m| m.len()),
                src_time: sm.and_then(|m| m.modified().ok()),
                dst_time: dm.and_then(|m| m.modified().ok()),
            });
        }
        plan.push((src.clone(), dst, false));
    }
    // the conflicts in one question (no question asked: the existing items are replaced, as the shell would after asking)
    if !conflicts.is_empty() {
        let answers = match &tracker.ask {
            Some(ask) => match ask(&conflicts) {
                Some(a) => a,
                None => return Ok(false),
            },
            None => vec![Resolve::Replace; conflicts.len()],
        };
        let mut skip = vec![false; plan.len()];
        for ((c, r), &i) in conflicts.iter().zip(answers).zip(&conflict_at) {
            match r {
                // a folder over a folder merges; anything else is replaced once the new item is whole (`place`)
                Resolve::Replace => plan[i].2 = true,
                Resolve::Skip => skip[i] = true,
                Resolve::KeepBoth => {
                    plan[i].1 = free_name(dest_dir, c.dst.file_name().unwrap_or_default(), c.src_dir, &HashSet::new());
                }
                Resolve::As(name) => {
                    // a name, not a path: nothing typed reaches outside the destination folder (review finding 4)
                    if Path::new(&name).file_name() != Some(OsStr::new(&name)) {
                        anyhow::bail!("not a file name: {name}");
                    }
                    plan[i].1 = dest_dir.join(name);
                }
            }
        }
        let mut i = 0;
        plan.retain(|_| {
            i += 1;
            !skip[i - 1]
        });
    }

    // Two sources of one name must not end at one path: the second copy would write over the
    // first, and a move then deletes both sources (issue 2536). The first keeps the name; the
    // others are kept beside it, as "Keep both" does.
    let mut taken: HashSet<PathBuf> = HashSet::with_capacity(plan.len());
    for (src, dst, replace) in plan.iter_mut() {
        if taken.contains(dst) {
            *dst = free_name(dest_dir, dst.file_name().unwrap_or_default(), is_dir(src), &taken);
            *replace = false;
        }
        taken.insert(dst.clone());
    }

    let meter = Meter::default();
    let mut run = Run::new(tracker, &meter);
    run.sync = kind == Transfer::Move;
    run.moving = kind == Transfer::Move;
    tracker.bytes.set(0, 0);
    (tracker.on_progress)(1, 0, None);

    // A move within one file system is a rename, at once, and no byte of it goes through the engine
    // (issue 1292). The renames go first, so only what is really copied is measured.
    let mut copies: Vec<(PathBuf, PathBuf, bool)> = Vec::with_capacity(plan.len());
    for (src, dst, replace) in plan {
        // (into an existing folder of the same name: merged by the copy below)
        if kind == Transfer::Copy || (is_dir(&src) && is_dir(&dst)) {
            copies.push((src, dst, replace));
            continue;
        }
        if run.cancelled() {
            return Ok(false);
        }
        match place(&src, &dst, replace) {
            Ok(left) => {
                if let Some(left) = left {
                    run.note(&dst, &left);
                }
                meter.items.fetch_add(1, Ordering::Relaxed);
                run.step(&dst);
                tracker.results.lock().unwrap().push((src, dst));
            }
            Err(e) if e.raw_os_error() == Some(libc::EXDEV) => copies.push((src, dst, replace)),
            Err(e) => run.fail(&src, &e),
        }
    }

    // the items copied whole, with what each brought over: a move removes their sources once the walk has stopped
    let mut whole: Vec<(Vec<(PathBuf, PathBuf)>, Copied, HashSet<PathBuf>)> = Vec::new();
    let stop = AtomicBool::new(false);
    let finished = std::thread::scope(|s| {
        // the totals for the bar, measured beside the copy (audit finding 11), until the copy ends
        // or fails, so neither waits for the other nor walks a source being removed (review finding 9)
        let (to_measure, meter, stop, cancel) = (&copies, &meter, &stop, &*tracker.cancel);
        s.spawn(move || {
            let stopped = || stop.load(Ordering::Relaxed) || cancel.load(Ordering::Relaxed);
            for (src, _, _) in to_measure {
                measure(src, meter, &stopped);
            }
        });
        let mut copy_all = || {
            for (src, dst, replace) in &copies {
                if run.cancelled() {
                    return false;
                }
                // the same item by two names (a bind mount): already there
                if matches!((std::fs::symlink_metadata(src), std::fs::symlink_metadata(dst)), (Ok(a), Ok(b)) if id_of(&a) == id_of(&b)) {
                    continue;
                }
                let before = run.errors.len();
                run.copied.clear();
                run.dirs.clear();
                run.made.clear();
                run.replace = *replace;
                run.skip = None;
                if !copy_tree(src, dst, &mut run) {
                    return false;
                }
                // only what arrived whole is undone or has its source removed (review finding 3)
                if run.errors.len() == before {
                    whole.push((std::mem::take(&mut run.made), std::mem::take(&mut run.copied), std::mem::take(&mut run.dirs)));
                }
            }
            true
        };
        let r = copy_all();
        stop.store(true, Ordering::Relaxed);
        r
    });
    // (after a cancel too: the items that arrived whole before it are a move that is done)
    for (made, copied, dirs) in whole {
        if kind == Transfer::Move && !finish_move(&mut run, copied, dirs) {
            continue;
        }
        // of a move, only what left its source: moving back a copy whose source stayed (it changed) would put the older version over it
        let undo = made.into_iter().filter(|(src, _)| kind == Transfer::Copy || !exists(src));
        tracker.results.lock().unwrap().extend(undo);
    }
    if !finished {
        return Ok(false);
    }
    let (items, bytes) = run.totals();
    tracker.bytes.set(run.done_bytes, bytes);
    (tracker.on_progress)(items, run.done_items.min(items), None);
    // A warning (a source kept because it changed) is not a failure: the rest went as asked, and
    // its Undo record already holds only what arrived whole. The app has no warning state, so it
    // still ends as an error, but one that says nothing was lost (review v3, point 8).
    if !run.errors.is_empty() {
        let mut text = format!("{} item(s) failed:\n{}", run.errors.len(), run.errors.join("\n"));
        if !run.notes.is_empty() {
            text += &format!("\nWarnings:\n{}", run.notes.join("\n"));
        }
        anyhow::bail!(text);
    }
    if !run.notes.is_empty() {
        anyhow::bail!("Done, with {} warning(s); nothing was lost:\n{}", run.notes.len(), run.notes.join("\n"));
    }
    Ok(true)
}

// ---------------------------------------------------------------------------------------------------------------------
// Delete and trash
// ---------------------------------------------------------------------------------------------------------------------

fn delete_tree(p: &Path, run: &mut Run) -> bool {
    if run.cancelled() {
        return false;
    }
    let md = match std::fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                run.fail(p, &e);
            }
            return true;
        }
    };
    if md.is_dir() {
        if let Ok(rd) = std::fs::read_dir(p) {
            for e in rd.flatten() {
                if !delete_tree(&e.path(), run) {
                    return false;
                }
            }
        }
        if let Err(e) = std::fs::remove_dir(p) {
            run.fail(p, &e);
        }
    } else if let Err(e) = std::fs::remove_file(p) {
        run.fail(p, &e);
    } else {
        run.add_bytes(md.len());
    }
    run.step(p);
    true
}

pub fn delete_permanent(paths: &[PathBuf], tracker: &Tracker) -> anyhow::Result<bool> {
    let meter = Meter::default();
    for p in paths {
        measure(p, &meter, &|| tracker.cancel.load(Ordering::Relaxed));
    }
    let mut run = Run::new(tracker, &meter);
    for p in paths {
        if !delete_tree(p, &mut run) {
            return Ok(false);
        }
    }
    if !run.errors.is_empty() {
        anyhow::bail!("{} item(s) could not be deleted:\n{}", run.errors.len(), run.errors.join("\n"));
    }
    Ok(true)
}

/// Moves `paths` into `trash` (rf-core's freedesktop implementation), reporting each one like
/// [`delete_permanent`] does and remembering where each went in `tracker.results` (the undo record).
fn trash_into(trash: &rf_core::freedesktop_trash::Trash, paths: &[PathBuf], tracker: &Tracker) -> anyhow::Result<bool> {
    let meter = Meter::default();
    for p in paths {
        measure(p, &meter, &|| tracker.cancel.load(Ordering::Relaxed));
    }
    let mut run = Run::new(tracker, &meter);
    let (items, bytes) = run.totals();
    tracker.bytes.set(0, bytes);
    (tracker.on_progress)(items, 0, None);
    for p in paths {
        if run.cancelled() {
            return Ok(false);
        }
        let one = Meter::default();
        measure(p, &one, &|| tracker.cancel.load(Ordering::Relaxed));
        let one = (one.items.into_inner(), one.bytes.into_inner());
        // one path at a time: the operation can be cancelled between two of them
        match trash.trash(std::slice::from_ref(p)).pop() {
            Some((_, Ok(dest))) => {
                tracker.results.lock().unwrap().push((p.clone(), dest));
                run.done_items = run.done_items.saturating_add(one.0.saturating_sub(1));
                run.add_bytes(one.1);
                run.step(p);
            }
            Some((_, Err(e))) => {
                run.fail(p, &e);
                run.step(p);
            }
            None => {}
        }
    }
    if !run.errors.is_empty() {
        anyhow::bail!("{} item(s) could not be moved to the trash:\n{}", run.errors.len(), run.errors.join("\n"));
    }
    Ok(true)
}

pub fn delete_tracked(paths: &[PathBuf], permanent: bool, tracker: &Tracker) -> anyhow::Result<bool> {
    if permanent {
        return delete_permanent(paths, tracker);
    }
    let Some(trash) = rf_core::freedesktop_trash::Trash::from_env() else {
        anyhow::bail!("no home folder: the trash cannot be found");
    };
    trash_into(&trash, paths, tracker)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn tracker() -> Tracker {
        Tracker::new(Box::new(|_, _, _| {}), Arc::new(Default::default()))
    }

    /// Whether `other` and the scratch folders are on two file systems (TMPDIR can be /dev/shm too).
    fn two_file_systems(other: &Path) -> bool {
        let dev = |p: &Path| std::fs::metadata(p).map(|m| m.dev()).ok();
        dev(other).is_some() && dev(other) != dev(&std::env::temp_dir())
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rf-linux-ops-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn work_names_are_recognised() {
        let p = sibling(Path::new("/x/a.txt"), "part");
        assert!(is_work_name(&p.file_name().unwrap().to_string_lossy()), "{p:?}");
        assert!(is_work_name(&sibling(Path::new("/x/a"), "old").file_name().unwrap().to_string_lossy()));
        for n in [".rf-part", "a.part", ".rf-xyz.part", ".rf-0123456789abcdef.txt", ".rf-0123456789abcdef.part.x"] {
            assert!(!is_work_name(n), "{n}");
        }
    }

    #[test]
    fn copy_into_same_folder_keeps_both() {
        let d = scratch("same");
        std::fs::write(d.join("a.txt"), b"x").unwrap();
        let t = tracker();
        assert!(transfer(Transfer::Copy, &[d.join("a.txt")], &d, &t).unwrap());
        assert_eq!(std::fs::read(d.join("a (2).txt")).unwrap(), b"x");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn copy_and_move_a_tree_with_a_link() {
        let d = scratch("tree");
        std::fs::create_dir_all(d.join("src/inner")).unwrap();
        std::fs::write(d.join("src/inner/f"), b"hello").unwrap();
        std::os::unix::fs::symlink("inner/f", d.join("src/link")).unwrap();
        std::fs::create_dir(d.join("out")).unwrap();
        let t = tracker();
        assert!(transfer(Transfer::Copy, &[d.join("src")], &d.join("out"), &t).unwrap());
        assert_eq!(std::fs::read(d.join("out/src/inner/f")).unwrap(), b"hello");
        assert_eq!(std::fs::read_link(d.join("out/src/link")).unwrap(), PathBuf::from("inner/f"));
        assert_eq!(t.results.lock().unwrap().len(), 1);
        std::fs::create_dir(d.join("moved")).unwrap();
        assert!(transfer(Transfer::Move, &[d.join("src")], &d.join("moved"), &tracker()).unwrap());
        assert!(!d.join("src").exists());
        assert!(d.join("moved/src/inner/f").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Issue 1292: a move inside one file system is a rename, so no byte goes through the engine.
    /// Counting them as done at once makes the speed read as gigabytes a second.
    #[test]
    fn a_move_by_rename_reports_no_bytes_arriving_at_once() {
        let d = scratch("rename-bytes");
        std::fs::create_dir(d.join("out")).unwrap();
        std::fs::write(d.join("big.bin"), vec![0u8; 2 * 1024 * 1024]).unwrap();
        let t = tracker();
        assert!(transfer(Transfer::Move, &[d.join("big.bin")], &d.join("out"), &t).unwrap());
        assert!(d.join("out/big.bin").exists());
        let (done, total) = t.bytes.get();
        assert_eq!((done, total), (0, 0), "a rename writes nothing: neither the speed nor the bytes left may count it");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn conflicts_are_asked_and_skip_is_kept() {
        let d = scratch("conflict");
        std::fs::create_dir(d.join("out")).unwrap();
        std::fs::write(d.join("a"), b"new").unwrap();
        std::fs::write(d.join("out/a"), b"old").unwrap();
        let mut t = tracker();
        t.ask = Some(Box::new(|c| {
            assert_eq!(c.len(), 1);
            Some(vec![Resolve::Skip])
        }));
        assert!(transfer(Transfer::Copy, &[d.join("a")], &d.join("out"), &t).unwrap());
        assert_eq!(std::fs::read(d.join("out/a")).unwrap(), b"old");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_conflict_kept_under_a_typed_name_leaves_the_old_file() {
        let d = scratch("as");
        std::fs::create_dir(d.join("out")).unwrap();
        std::fs::write(d.join("a"), b"new").unwrap();
        std::fs::write(d.join("out/a"), b"old").unwrap();
        let mut t = tracker();
        t.ask = Some(Box::new(|_| Some(vec![Resolve::As("b".into())])));
        assert!(transfer(Transfer::Move, &[d.join("a")], &d.join("out"), &t).unwrap());
        assert_eq!(std::fs::read(d.join("out/a")).unwrap(), b"old");
        assert_eq!(std::fs::read(d.join("out/b")).unwrap(), b"new");
        assert!(!d.join("a").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn delete_permanent_removes_a_tree() {
        let d = scratch("del");
        std::fs::create_dir_all(d.join("x/y")).unwrap();
        std::fs::write(d.join("x/y/z"), b"1").unwrap();
        assert!(delete_permanent(&[d.join("x")], &tracker()).unwrap());
        assert!(!d.join("x").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Issue 2536: two sources of one name must not end at one path. Without a
    /// clash question the second copy wrote over the first.
    #[test]
    fn two_sources_of_one_name_both_arrive() {
        let d = scratch("twice");
        for sub in ["a", "b", "out"] {
            std::fs::create_dir(d.join(sub)).unwrap();
        }
        std::fs::write(d.join("a/report.txt"), b"first").unwrap();
        std::fs::write(d.join("b/report.txt"), b"second").unwrap();
        let sources = [d.join("a/report.txt"), d.join("b/report.txt")];
        assert!(transfer(Transfer::Copy, &sources, &d.join("out"), &tracker()).unwrap());
        assert_eq!(std::fs::read(d.join("out/report.txt")).unwrap(), b"first");
        assert_eq!(std::fs::read(d.join("out/report (2).txt")).unwrap(), b"second");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Issue 2536: "Replace" answered for both sources of one name wrote both to
    /// one path, and the move then deleted both sources: one file was lost.
    #[test]
    fn replacing_twice_keeps_the_second_file_beside_the_first() {
        let d = scratch("twice-replace");
        for sub in ["a", "b", "out"] {
            std::fs::create_dir(d.join(sub)).unwrap();
        }
        std::fs::write(d.join("a/report.txt"), b"first").unwrap();
        std::fs::write(d.join("b/report.txt"), b"second").unwrap();
        std::fs::write(d.join("out/report.txt"), b"old").unwrap();
        let mut t = tracker();
        t.ask = Some(Box::new(|c| {
            assert_eq!(c.len(), 2, "one clash for each source");
            Some(vec![Resolve::Replace; c.len()])
        }));
        let sources = [d.join("a/report.txt"), d.join("b/report.txt")];
        assert!(transfer(Transfer::Move, &sources, &d.join("out"), &t).unwrap());
        assert_eq!(std::fs::read(d.join("out/report.txt")).unwrap(), b"first");
        assert_eq!(std::fs::read(d.join("out/report (2).txt")).unwrap(), b"second");
        assert!(!d.join("a/report.txt").exists() && !d.join("b/report.txt").exists(), "both sources moved");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A deleted file goes to the freedesktop trash, not away for good, and where it went is
    /// remembered for the undo record (the same as the Recycle Bin on Windows).
    #[test]
    fn trashing_a_file_moves_it_to_the_trash_and_records_it() {
        let d = scratch("trash");
        let trash = rf_core::freedesktop_trash::Trash::new(d.join("Trash"));
        let f = d.join("notes.txt");
        std::fs::write(&f, b"hello").unwrap();
        let t = tracker();
        assert!(trash_into(&trash, &[f.clone()], &t).unwrap());
        assert!(!f.exists(), "the deleted file left its folder");
        let items = trash.list().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].original_path, f);
        assert_eq!(items[0].deletion_date.len(), 19, "YYYY-MM-DDTHH:MM:SS");
        let results = t.results.lock().unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0], (f, items[0].trashed_path.clone()));
        assert!(t.failures.lock().unwrap().is_empty());
        drop(results);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// One path that cannot go does not stop the rest: the failure is recorded in the tracker and
    /// said in the error the app shows, and the file after it is still trashed.
    #[test]
    fn a_file_that_cannot_be_trashed_is_reported_and_the_rest_goes() {
        let d = scratch("trash-fail");
        let trash = rf_core::freedesktop_trash::Trash::new(d.join("Trash"));
        let ok = d.join("ok.txt");
        std::fs::write(&ok, b"x").unwrap();
        let missing = d.join("gone.txt");
        let t = tracker();
        let err = trash_into(&trash, &[missing.clone(), ok.clone()], &t).unwrap_err();
        assert!(err.to_string().contains("gone.txt"), "{err}");
        assert!(!ok.exists());
        assert_eq!(t.results.lock().unwrap().len(), 1);
        assert_eq!(t.failures.lock().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Issue 2498: a folder and something inside it (both rows of a search result, or on the
    /// shelf) are moved once. The child goes with its folder; left in the list its turn comes
    /// after the folder has taken it away and the move fails with "path not found".
    #[test]
    fn a_folder_and_a_file_inside_it_are_moved_once() {
        let d = scratch("nested");
        std::fs::create_dir_all(d.join("src/sub")).unwrap();
        std::fs::write(d.join("src/sub/f.txt"), b"x").unwrap();
        std::fs::create_dir(d.join("out")).unwrap();
        // the file first and the folder first: either order is one move
        for sources in [[d.join("src/sub/f.txt"), d.join("src")], [d.join("src"), d.join("src/sub/f.txt")]] {
            assert!(transfer(Transfer::Move, &sources, &d.join("out"), &tracker()).unwrap(), "{sources:?}");
            assert_eq!(std::fs::read(d.join("out/src/sub/f.txt")).unwrap(), b"x");
            std::fs::rename(d.join("out/src"), d.join("src")).unwrap();
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A move that fails must not take the file it would have replaced: a file renamed over a
    /// file replaces it in one step on Linux, so the destination is only removed first when it is
    /// of another kind (a folder where a file goes, or the other way).
    #[test]
    fn a_failed_move_keeps_the_file_it_would_have_replaced() {
        let d = scratch("move-fails");
        std::fs::create_dir(d.join("out")).unwrap();
        std::fs::write(d.join("a"), b"new").unwrap();
        std::fs::write(d.join("out/a"), b"old").unwrap();
        let src = d.join("a");
        let vanish = src.clone();
        let mut t = tracker();
        // the source is gone by the time the move runs, as when another program deletes it
        t.ask = Some(Box::new(move |_| {
            std::fs::remove_file(&vanish).unwrap();
            Some(vec![Resolve::Replace])
        }));
        assert!(transfer(Transfer::Move, &[src], &d.join("out"), &t).is_err());
        assert_eq!(std::fs::read(d.join("out/a")).unwrap(), b"old", "a failed move leaves the destination as it was");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Move between two file systems (tmpfs to disk): renameat2 fails with EXDEV, so it copies and removes the source.
    #[test]
    fn a_move_across_file_systems_copies_then_removes_the_source() {
        let shm = PathBuf::from("/dev/shm");
        if !shm.is_dir() {
            return;
        }
        if !two_file_systems(&shm) {
            return;
        }
        let src_dir = shm.join(format!("rf-linux-xdev-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&src_dir);
        std::fs::create_dir_all(src_dir.join("tree/sub")).unwrap();
        std::fs::write(src_dir.join("tree/sub/f"), b"data").unwrap();
        std::fs::write(src_dir.join("one.txt"), b"1").unwrap();
        let d = scratch("xdev");
        assert!(transfer(Transfer::Move, &[src_dir.join("tree"), src_dir.join("one.txt")], &d, &tracker()).unwrap());
        assert_eq!(std::fs::read(d.join("tree/sub/f")).unwrap(), b"data");
        assert_eq!(std::fs::read(d.join("one.txt")).unwrap(), b"1");
        assert!(!src_dir.join("tree").exists() && !src_dir.join("one.txt").exists());
        let _ = std::fs::remove_dir_all(&src_dir);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Audit finding 1: a move that merges into a folder of the same name copies, then removes the
    /// source. A file that turns up in the source after it was listed was never copied, and
    /// removing the whole source tree took it with it.
    #[test]
    fn a_move_keeps_a_file_that_arrived_in_the_source_during_the_copy() {
        let d = scratch("late");
        std::fs::create_dir_all(d.join("src")).unwrap();
        std::fs::write(d.join("src/f1"), b"1").unwrap();
        std::fs::create_dir_all(d.join("out/src")).unwrap();
        let late = d.join("src/late.txt");
        let maker = late.clone();
        let t = Tracker::new(
            Box::new(move |_, _, label| {
                if label.as_deref() == Some("f1") {
                    std::fs::write(&maker, b"late").unwrap();
                }
            }),
            Arc::new(Default::default()),
        );
        let r = transfer(Transfer::Move, &[d.join("src")], &d.join("out"), &t);
        // whether a listing still open sees an entry made after it began is up to the file system:
        // the file is either moved with the rest or kept in the source, and never lost
        if d.join("out/src/late.txt").exists() {
            assert_eq!(std::fs::read(d.join("out/src/late.txt")).unwrap(), b"late");
        } else {
            assert_eq!(std::fs::read(&late).unwrap(), b"late", "a file the move never copied is not deleted");
            assert!(r.unwrap_err().to_string().contains("src"), "the source left behind is said");
        }
        assert_eq!(std::fs::read(d.join("out/src/f1")).unwrap(), b"1");
        assert!(!d.join("src/f1").exists(), "what was copied left the source");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Audit finding 2: the temporary file had a fixed name and was opened with truncation, so a
    /// link standing at that name had its target overwritten.
    /// The name is random now, so the link is planted at the very name the first try picks
    /// (review finding 13: the test planted it at the old fixed name, which nothing used).
    #[test]
    fn a_link_at_the_temporary_name_is_not_followed() {
        let d = scratch("part-link");
        std::fs::write(d.join("victim"), b"keep").unwrap();
        let tries = std::sync::Mutex::new(Vec::<PathBuf>::new());
        let (part, mut f) = Part::new(&d.join("a"), |p| {
            let mut tries = tries.lock().unwrap();
            if tries.is_empty() {
                std::os::unix::fs::symlink(d.join("victim"), p).unwrap();
            }
            tries.push(p.to_path_buf());
            std::fs::OpenOptions::new().write(true).create_new(true).custom_flags(libc::O_NOFOLLOW).open(p)
        })
        .unwrap();
        f.write_all(b"new").unwrap();
        let tries = tries.into_inner().unwrap();
        assert_eq!(tries.len(), 2, "the name with the link was passed over");
        assert_eq!(part.path(), tries[1]);
        assert_eq!(std::fs::read(d.join("victim")).unwrap(), b"keep");
        drop(part);
        assert!(!tries[1].exists(), "a part not put in place goes away");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Audit finding 2: a copy stopped half way leaves no temporary file behind. (It read
    /// /proc/self/mem before, which some kernels refuse to open: then no temporary was ever made,
    /// and the test passed without trying anything, review finding 13.) The speed limit holds the
    /// copy after its first megabyte; the cancel comes meanwhile.
    #[test]
    fn a_copy_stopped_half_way_leaves_no_temporary_file() {
        let d = scratch("part-clean");
        std::fs::create_dir(d.join("out")).unwrap();
        std::fs::write(d.join("big"), vec![1u8; 3 << 20]).unwrap();
        let t = tracker();
        t.limit.store(1 << 20, Ordering::Relaxed);
        let cancel = t.cancel.clone();
        let saw_part = std::thread::scope(|s| {
            let out = d.join("out");
            let watcher = s.spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                let parts = std::fs::read_dir(&out).unwrap().flatten().filter(|e| is_work_name(&e.file_name().to_string_lossy())).count();
                cancel.store(true, Ordering::Relaxed);
                parts
            });
            assert!(!transfer(Transfer::Copy, &[d.join("big")], &d.join("out"), &t).unwrap(), "cancelled");
            watcher.join().unwrap()
        });
        assert_eq!(saw_part, 1, "the copy was under way");
        let left: Vec<_> = std::fs::read_dir(d.join("out")).unwrap().flatten().map(|e| e.file_name()).collect();
        assert!(left.is_empty(), "{left:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Audit finding 3: merging a folder into one that holds a link to a folder elsewhere wrote
    /// through the link, outside the destination. A link of the source is copied as a link.
    #[test]
    fn a_merge_never_writes_through_a_link_in_the_destination() {
        let d = scratch("dst-link");
        std::fs::create_dir_all(d.join("src/sub")).unwrap();
        std::fs::write(d.join("src/sub/f"), b"x").unwrap();
        std::fs::create_dir(d.join("elsewhere")).unwrap();
        std::fs::write(d.join("elsewhere/mine"), b"mine").unwrap();
        std::os::unix::fs::symlink(d.join("elsewhere"), d.join("src/dirlink")).unwrap();
        std::fs::create_dir_all(d.join("out/src")).unwrap();
        std::os::unix::fs::symlink(d.join("elsewhere"), d.join("out/src/sub")).unwrap();
        assert!(transfer(Transfer::Copy, &[d.join("src")], &d.join("out"), &tracker()).unwrap());
        assert!(!d.join("elsewhere/f").exists(), "nothing written outside the destination");
        // the link in the merge is replaced by the folder (as a file there would be), its target left alone
        assert!(std::fs::symlink_metadata(d.join("out/src/sub")).unwrap().is_dir());
        assert_eq!(std::fs::read(d.join("out/src/sub/f")).unwrap(), b"x");
        assert_eq!(std::fs::read(d.join("elsewhere/mine")).unwrap(), b"mine");
        assert!(std::fs::symlink_metadata(d.join("out/src/dirlink")).unwrap().file_type().is_symlink());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Audit finding 5: replacing a folder with a file removed the folder first; when the copy
    /// then failed, the folder was gone. Both at the top and inside a merge.
    #[test]
    fn a_folder_replaced_by_a_file_that_cannot_be_copied_stays() {
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let d = scratch("replace-kind");
        std::fs::write(d.join("a"), b"x").unwrap();
        std::fs::set_permissions(d.join("a"), std::fs::Permissions::from_mode(0o000)).unwrap();
        std::fs::create_dir_all(d.join("s")).unwrap();
        std::fs::write(d.join("s/x"), b"x").unwrap();
        std::fs::set_permissions(d.join("s/x"), std::fs::Permissions::from_mode(0o000)).unwrap();
        std::fs::create_dir_all(d.join("out/a")).unwrap();
        std::fs::write(d.join("out/a/keep"), b"k").unwrap();
        std::fs::create_dir_all(d.join("out/s/x")).unwrap();
        std::fs::write(d.join("out/s/x/keep"), b"k").unwrap();
        let mut t = tracker();
        t.ask = Some(Box::new(|c| Some(vec![Resolve::Replace; c.len()])));
        assert!(transfer(Transfer::Copy, &[d.join("a"), d.join("s")], &d.join("out"), &t).is_err());
        assert_eq!(std::fs::read(d.join("out/a/keep")).unwrap(), b"k");
        assert_eq!(std::fs::read(d.join("out/s/x/keep")).unwrap(), b"k");
        assert!(t.failures.lock().unwrap().iter().any(|(_, p)| p.as_deref() == Some(d.join("a").as_path())));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Audit finding 5: a replacement that works puts the new item where the old one was, of
    /// either kind, and leaves no backup behind.
    #[test]
    fn replacing_across_kinds_works_both_ways() {
        let d = scratch("replace-ok");
        std::fs::write(d.join("a"), b"file").unwrap();
        std::fs::create_dir_all(d.join("b")).unwrap();
        std::fs::write(d.join("b/in"), b"dir").unwrap();
        std::fs::create_dir_all(d.join("out/a")).unwrap();
        std::fs::write(d.join("out/b"), b"old").unwrap();
        let mut t = tracker();
        t.ask = Some(Box::new(|c| Some(vec![Resolve::Replace; c.len()])));
        assert!(transfer(Transfer::Copy, &[d.join("a"), d.join("b")], &d.join("out"), &t).unwrap());
        assert_eq!(std::fs::read(d.join("out/a")).unwrap(), b"file");
        assert_eq!(std::fs::read(d.join("out/b/in")).unwrap(), b"dir");
        let names: Vec<_> = std::fs::read_dir(d.join("out")).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(names.len(), 2, "{names:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Audit finding 11: the totals are measured beside the copy, not before it, and still end
    /// right: the last progress call is every item done, and the bytes add up.
    #[test]
    fn progress_ends_at_the_whole_tree() {
        let d = scratch("progress");
        std::fs::create_dir_all(d.join("src/a/b")).unwrap();
        for (i, f) in ["src/1", "src/a/2", "src/a/b/3"].iter().enumerate() {
            std::fs::write(d.join(f), vec![7u8; 1000 * (i + 1)]).unwrap();
        }
        std::fs::create_dir(d.join("out")).unwrap();
        let calls = Arc::new(std::sync::Mutex::new(Vec::<(u32, u32)>::new()));
        let seen = calls.clone();
        // the app reads (total, done): a total of 1 with 100 done showed a full bar after the first item
        let t = Tracker::new(Box::new(move |total, done, _| seen.lock().unwrap().push((total, done))), Arc::new(Default::default()));
        assert!(transfer(Transfer::Copy, &[d.join("src")], &d.join("out"), &t).unwrap());
        let calls = calls.lock().unwrap();
        assert!(calls.iter().all(|&(t, d)| t >= d && t > 0), "{calls:?}");
        assert_eq!(calls.first(), Some(&(1, 0)), "nothing done yet");
        assert_eq!(calls.last(), Some(&(6, 6)), "3 folders and 3 files");
        assert_eq!(t.bytes.get(), (6000, 6000));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Audit findings 4 and 5: a move across file systems onto a file where a folder goes builds the
    /// folder under a name of its own; the folders synced before the source goes are the ones in place.
    #[test]
    fn a_move_across_file_systems_replaces_a_file_with_a_folder() {
        let shm = PathBuf::from("/dev/shm");
        if !shm.is_dir() {
            return;
        }
        if !two_file_systems(&shm) {
            return;
        }
        let src_dir = shm.join(format!("rf-linux-xdev-kind-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&src_dir);
        std::fs::create_dir_all(src_dir.join("tree/sub")).unwrap();
        std::fs::write(src_dir.join("tree/sub/f"), b"data").unwrap();
        let d = scratch("xdev-kind");
        std::fs::write(d.join("tree"), b"old file").unwrap();
        let mut t = tracker();
        t.ask = Some(Box::new(|c| Some(vec![Resolve::Replace; c.len()])));
        assert!(transfer(Transfer::Move, &[src_dir.join("tree")], &d, &t).unwrap());
        assert_eq!(std::fs::read(d.join("tree/sub/f")).unwrap(), b"data");
        assert!(!src_dir.join("tree").exists());
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1, "no part or backup left");
        let _ = std::fs::remove_dir_all(&src_dir);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Review finding 1: a folder moved onto itself by another name (a link to its parent, `..`)
    /// was copied over itself and then its source, the only copy, was removed.
    #[test]
    fn a_folder_moved_onto_itself_by_another_name_is_kept() {
        let d = scratch("self-move");
        std::fs::create_dir_all(d.join("real/dir")).unwrap();
        std::fs::create_dir(d.join("x")).unwrap();
        std::fs::write(d.join("real/dir/f"), b"only copy").unwrap();
        std::os::unix::fs::symlink(d.join("real"), d.join("link")).unwrap();
        let _ = transfer(Transfer::Move, &[d.join("real/dir")], &d.join("link"), &tracker());
        assert_eq!(std::fs::read(d.join("real/dir/f")).unwrap(), b"only copy");
        let _ = transfer(Transfer::Move, &[d.join("x/../real/dir")], &d.join("real"), &tracker());
        assert_eq!(std::fs::read(d.join("real/dir/f")).unwrap(), b"only copy");
        // a copy there keeps both, as into its own folder
        assert!(transfer(Transfer::Copy, &[d.join("real/dir")], &d.join("link"), &tracker()).unwrap());
        assert_eq!(std::fs::read(d.join("real/dir/f")).unwrap(), b"only copy");
        assert_eq!(std::fs::read(d.join("real/dir (2)/f")).unwrap(), b"only copy");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Review finding 2: a folder copied into itself through a link was copied into itself
    /// again and again. It is refused before anything is made, with the app's error type.
    #[test]
    fn a_folder_copied_into_itself_through_a_link_is_refused() {
        let d = scratch("self-into");
        std::fs::create_dir_all(d.join("A/sub")).unwrap();
        std::fs::write(d.join("A/f"), b"x").unwrap();
        std::os::unix::fs::symlink(d.join("A"), d.join("L")).unwrap();
        // (destinations not made yet too: nothing is made inside the folder before it is refused)
        for dest in [d.join("L"), d.join("L/sub"), d.join("A/sub/../sub"), d.join("A/new/sub"), d.join("L/new")] {
            for kind in [Transfer::Copy, Transfer::Move] {
                let err = transfer(kind, &[d.join("A")], &dest, &tracker()).unwrap_err();
                assert!(err.downcast_ref::<crate::fileops::IntoOwnFolder>().is_some(), "{dest:?}: {err}");
            }
        }
        assert!(!d.join("A/A").exists() && !d.join("A/sub/A").exists() && !d.join("A/new").exists());
        assert_eq!(std::fs::read(d.join("A/f")).unwrap(), b"x");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Review finding 3: a copy that failed still left its pair for the undo, which then put the
    /// destination (the old item it kept) in the trash.
    #[test]
    fn a_failed_copy_leaves_nothing_to_undo() {
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let d = scratch("undo-fail");
        std::fs::create_dir(d.join("out")).unwrap();
        std::fs::write(d.join("a"), b"new").unwrap();
        std::fs::set_permissions(d.join("a"), std::fs::Permissions::from_mode(0o000)).unwrap();
        std::fs::write(d.join("out/a"), b"old").unwrap();
        std::fs::write(d.join("b"), b"b").unwrap();
        let mut t = tracker();
        t.ask = Some(Box::new(|c| Some(vec![Resolve::Replace; c.len()])));
        assert!(transfer(Transfer::Copy, &[d.join("a"), d.join("b")], &d.join("out"), &t).is_err());
        assert_eq!(std::fs::read(d.join("out/a")).unwrap(), b"old");
        assert_eq!(*t.results.lock().unwrap(), vec![(d.join("b"), d.join("out/b"))], "only what arrived");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Review finding 4: a name typed for a conflict cannot reach outside the destination folder.
    #[test]
    fn a_typed_name_with_a_folder_in_it_is_refused() {
        let d = scratch("as-escape");
        std::fs::create_dir(d.join("out")).unwrap();
        std::fs::write(d.join("a"), b"new").unwrap();
        std::fs::write(d.join("out/a"), b"old").unwrap();
        std::fs::write(d.join("victim"), b"keep").unwrap();
        let mut t = tracker();
        t.ask = Some(Box::new(|_| Some(vec![Resolve::As("../victim".into())])));
        assert!(transfer(Transfer::Copy, &[d.join("a")], &d.join("out"), &t).is_err());
        assert_eq!(std::fs::read(d.join("victim")).unwrap(), b"keep");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Review finding 4: putting an item where nothing was planned never replaces what turned up there meanwhile.
    #[test]
    fn placing_onto_a_name_that_turned_up_does_not_replace_it() {
        let d = scratch("noreplace");
        std::fs::write(d.join("new"), b"new").unwrap();
        std::fs::write(d.join("dst"), b"theirs").unwrap();
        assert_eq!(place(&d.join("new"), &d.join("dst"), false).unwrap_err().kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(d.join("dst")).unwrap(), b"theirs");
        assert_eq!(place(&d.join("new"), &d.join("dst"), true).unwrap(), None);
        assert_eq!(std::fs::read(d.join("dst")).unwrap(), b"new");
        // across kinds, the folder is swapped in and the file it replaced is gone
        std::fs::create_dir_all(d.join("folder/in")).unwrap();
        assert_eq!(place(&d.join("folder"), &d.join("dst"), true).unwrap(), None);
        assert!(d.join("dst/in").is_dir());
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Review finding 5: a file whose size is not what it reads (/proc) copies whole.
    #[test]
    fn a_file_of_proc_is_copied_whole() {
        let d = scratch("proc");
        let src = PathBuf::from("/proc/version");
        if std::fs::metadata(&src).map(|m| m.len()).ok() != Some(0) {
            return;
        }
        assert!(transfer(Transfer::Copy, &[src.clone()], &d, &tracker()).unwrap());
        assert_eq!(std::fs::read(d.join("version")).unwrap(), std::fs::read(&src).unwrap());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Review finding 5: a file written to while it is copied (a log) is copied as far as it read,
    /// and a move keeps it in the source and says so, while the rest of the folder moves on.
    #[test]
    fn a_move_keeps_a_file_that_changed_while_it_was_copied() {
        let d = scratch("growing");
        std::fs::create_dir_all(d.join("src")).unwrap();
        std::fs::write(d.join("src/log"), vec![1u8; 3 << 20]).unwrap();
        std::fs::write(d.join("src/small"), b"s").unwrap();
        // into a folder of the same name: a merge, so it copies
        std::fs::create_dir_all(d.join("out/src")).unwrap();
        let t = tracker();
        t.limit.store(2 << 20, Ordering::Relaxed);
        let log = d.join("src/log");
        let r = std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(150));
                std::fs::OpenOptions::new().append(true).open(&log).unwrap().write_all(b"more").unwrap();
            });
            transfer(Transfer::Move, &[d.join("src")], &d.join("out"), &t)
        });
        let err = r.unwrap_err().to_string();
        assert!(err.contains("changed while it was copied"), "{err}");
        assert_eq!(std::fs::metadata(&log).unwrap().len(), (3 << 20) + 4, "the source of what changed stays");
        assert!(d.join("out/src/log").exists());
        assert!(!d.join("src/small").exists(), "the rest moved");
        assert_eq!(std::fs::read(d.join("out/src/small")).unwrap(), b"s");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Review finding 10: a folder built under a name of its own, holding a read-only folder already
    /// copied, could not be removed when something else in it failed, and stayed behind.
    #[test]
    fn a_failed_folder_with_a_read_only_folder_in_it_leaves_nothing() {
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let d = scratch("ro-part");
        std::fs::create_dir_all(d.join("src/ro")).unwrap();
        std::fs::write(d.join("src/ro/f"), b"x").unwrap();
        std::fs::set_permissions(d.join("src/ro"), std::fs::Permissions::from_mode(0o500)).unwrap();
        std::fs::write(d.join("src/locked"), b"x").unwrap();
        std::fs::set_permissions(d.join("src/locked"), std::fs::Permissions::from_mode(0o000)).unwrap();
        std::fs::create_dir(d.join("out")).unwrap();
        // a file where the folder goes: the folder is built beside it under a name of ours
        std::fs::write(d.join("out/src"), b"old").unwrap();
        let mut t = tracker();
        t.ask = Some(Box::new(|c| Some(vec![Resolve::Replace; c.len()])));
        assert!(transfer(Transfer::Copy, &[d.join("src")], &d.join("out"), &t).is_err());
        let left: Vec<_> = std::fs::read_dir(d.join("out")).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(left, vec![std::ffi::OsString::from("src")], "only the old file");
        assert_eq!(std::fs::read(d.join("out/src")).unwrap(), b"old");
        std::fs::set_permissions(d.join("src/ro"), std::fs::Permissions::from_mode(0o700)).unwrap();
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Review finding 12: "Keep both" keeps a name that is not UTF-8 as it is, and a link to a
    /// folder is named as the link it is.
    #[test]
    fn keep_both_keeps_the_bytes_of_a_name_and_a_link_is_a_link() {
        use std::os::unix::ffi::OsStrExt;
        let d = scratch("names");
        let name = OsStr::from_bytes(b"caf\xe9.txt");
        std::fs::write(d.join(name), b"x").unwrap();
        std::fs::create_dir(d.join("folder")).unwrap();
        std::os::unix::fs::symlink(d.join("folder"), d.join("go.lnk")).unwrap();
        assert!(transfer(Transfer::Copy, &[d.join(name), d.join("go.lnk")], &d, &tracker()).unwrap());
        assert_eq!(std::fs::read(d.join(OsStr::from_bytes(b"caf\xe9 (2).txt"))).unwrap(), b"x");
        assert!(std::fs::symlink_metadata(d.join("go (2).lnk")).unwrap().file_type().is_symlink());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Review finding 11: a copy no longer syncs each file. Copies 2000 files of 1 KiB with the
    /// sync of a move and without it, and prints both times. Run alone on a real disk (not tmpfs):
    /// `cargo test -p rf-linux --lib -- --ignored --nocapture many_small_files` (RF_PERF_DIR picks the folder).
    #[test]
    #[ignore = "a measurement that depends on the disk"]
    fn many_small_files_copy_without_a_sync_each() {
        let base = std::env::var_os("RF_PERF_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        let d = base.join(format!("rf-linux-ops-perf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("src")).unwrap();
        for i in 0..2000 {
            std::fs::write(d.join(format!("src/{i}")), [7u8; 1024]).unwrap();
        }
        let mut times = Vec::new();
        for sync in [true, false] {
            let dst = d.join(format!("out-{sync}"));
            let t = tracker();
            let meter = Meter::default();
            let mut run = Run::new(&t, &meter);
            run.sync = sync;
            let started = std::time::Instant::now();
            assert!(copy_tree(&d.join("src"), &dst, &mut run));
            assert!(run.errors.is_empty(), "{:?}", run.errors);
            times.push(started.elapsed());
            assert_eq!(std::fs::read_dir(&dst).unwrap().count(), 2000);
        }
        println!("2000 x 1 KiB: with a sync per file {:?}, without {:?}", times[0], times[1]);
        assert!(times[1] < times[0]);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Review v3 H1: a move across file systems removes its sources at the end of the whole
    /// operation; a file edited after its copy ended was removed with its new contents.
    #[test]
    fn a_move_keeps_a_source_changed_after_its_copy() {
        let d = scratch("changed-after");
        let t = tracker();
        let meter = Meter::default();
        let mut run = Run::new(&t, &meter);
        run.sync = true;
        for n in ["a", "b"] {
            std::fs::write(d.join(n), b"old").unwrap();
            assert!(copy_tree(&d.join(n), &d.join(format!("{n}.copy")), &mut run));
        }
        let copied = std::mem::take(&mut run.copied);
        // edited between its copy and the removal
        std::fs::write(d.join("a"), b"new text").unwrap();
        assert!(finish_move(&mut run, copied, HashSet::new()));
        assert_eq!(std::fs::read(d.join("a")).unwrap(), b"new text", "the changed source stays");
        assert!(!d.join("b").exists(), "an unchanged source goes");
        assert!(run.notes.iter().any(|n| n.contains("changed after it was copied")), "{:?}", run.notes);
        assert!(run.errors.is_empty());
    }

    /// Review v3 H2: a read that ends before the size the file had is not a whole copy.
    #[test]
    fn a_short_read_is_not_a_whole_copy() {
        let st = |len| Stamp { ino: 1, len, mtime: (5, 0), ctime: (5, 0) };
        assert!(!changed_while_read(&st(10), &st(10), 10));
        assert!(changed_while_read(&st(10), &st(10), 4), "short read, same size");
        assert!(changed_while_read(&st(10), &st(12), 12), "grew");
        assert!(!changed_while_read(&st(0), &st(0), 30), "/proc says 0 and has some");
        let mut later = st(10);
        later.mtime = (6, 0);
        assert!(changed_while_read(&st(10), &later, 10));
    }

    /// Review v3 H2: the verification from Settings is honoured, and a full one passes a good copy.
    #[test]
    fn a_full_verification_passes_a_good_copy() {
        let d = scratch("verify-full");
        std::fs::create_dir_all(d.join("to")).unwrap();
        std::fs::write(d.join("f"), vec![7u8; 3 << 20]).unwrap();
        let t = tracker();
        t.set_verify(crate::fastcopy::Verify::Full);
        assert!(transfer(Transfer::Copy, &[d.join("f")], &d.join("to"), &t).unwrap());
        assert_eq!(std::fs::read(d.join("to/f")).unwrap(), vec![7u8; 3 << 20]);
        assert!(same_bytes(&d.join("f"), &d.join("to/f")).unwrap());
        std::fs::write(d.join("g"), vec![7u8; 3 << 20]).unwrap();
        std::fs::OpenOptions::new().write(true).open(d.join("g")).unwrap().write_all(b"x").unwrap();
        assert!(!same_bytes(&d.join("f"), &d.join("g")).unwrap());
    }


    /// Review v3 H4: one network file seen through two mounts has two device numbers.
    #[test]
    fn one_file_through_two_mounts_is_recognised() {
        let st = Stamp { ino: 42, len: 10, mtime: (5, 1), ctime: (5, 2) };
        assert!(one_item_twice((1, st), (2, st), true));
        assert!(!one_item_twice((1, st), (2, st), false), "a local disk: two real files");
        assert!(!one_item_twice((1, st), (1, st), true), "same device: told apart by (dev, ino) already");
        let mut other = st;
        other.ctime = (5, 3);
        assert!(!one_item_twice((1, st), (2, other), true));
    }


    /// Review v3 H5: merging into a folder that was there left it with the source folder's permissions.
    #[test]
    fn a_merge_keeps_the_permissions_of_the_folder_that_was_there() {
        let d = scratch("merge-mode");
        std::fs::create_dir_all(d.join("src/x")).unwrap();
        std::fs::create_dir_all(d.join("to/x")).unwrap();
        std::fs::write(d.join("src/x/f"), b"1").unwrap();
        std::fs::set_permissions(d.join("src/x"), std::fs::Permissions::from_mode(0o777)).unwrap();
        std::fs::set_permissions(d.join("to/x"), std::fs::Permissions::from_mode(0o750)).unwrap();
        let t = tracker();
        assert!(transfer(Transfer::Copy, &[d.join("src/x")], &d.join("to"), &t).unwrap());
        assert_eq!(std::fs::read(d.join("to/x/f")).unwrap(), b"1");
        assert_eq!(std::fs::metadata(d.join("to/x")).unwrap().mode() & 0o7777, 0o750);
    }

    /// Review v3 H3: a file replaced by a folder in a copy: the new folder is whole and in place.
    #[test]
    fn a_copy_replacing_a_file_with_a_folder_puts_all_of_it_there() {
        let d = scratch("replace-sync");
        std::fs::create_dir_all(d.join("src/x/in")).unwrap();
        std::fs::write(d.join("src/x/in/f"), b"data").unwrap();
        std::fs::create_dir_all(d.join("to")).unwrap();
        std::fs::write(d.join("to/x"), b"old file").unwrap();
        let t = tracker();
        assert!(transfer(Transfer::Copy, &[d.join("src/x")], &d.join("to"), &t).unwrap());
        assert_eq!(std::fs::read(d.join("to/x/in/f")).unwrap(), b"data");
        assert!(std::fs::read_dir(d.join("to")).unwrap().all(|e| !is_work_name(&e.unwrap().file_name().to_string_lossy())));
    }


    /// Review v3, Undo: a copy merged into a folder that was there recorded that folder, and Undo
    /// sent all of it to the trash, the files it held before too. Now only the new items are recorded.
    #[test]
    fn undo_of_a_merged_copy_removes_only_what_it_made() {
        let d = scratch("undo-merge");
        std::fs::create_dir_all(d.join("src/x/s")).unwrap();
        std::fs::write(d.join("src/x/f"), b"1").unwrap();
        std::fs::write(d.join("src/x/s/g"), b"2").unwrap();
        std::fs::write(d.join("src/x/same"), b"3").unwrap();
        std::fs::create_dir_all(d.join("to/x")).unwrap();
        std::fs::write(d.join("to/x/mine"), b"own").unwrap();
        std::fs::write(d.join("to/x/same"), b"old").unwrap();
        let t = tracker();
        assert!(transfer(Transfer::Copy, &[d.join("src/x")], &d.join("to"), &t).unwrap());
        let mut got = t.results.lock().unwrap().clone();
        got.sort();
        assert_eq!(got, vec![(d.join("src/x/f"), d.join("to/x/f")), (d.join("src/x/s"), d.join("to/x/s"))]);
        // what Undo of a copy does with them (undo.rs: each destination to the trash)
        for (_, dst) in &got {
            remove_any(dst).unwrap();
        }
        assert_eq!(std::fs::read(d.join("to/x/mine")).unwrap(), b"own", "the folder's own file stays");
        assert_eq!(std::fs::read(d.join("to/x/same")).unwrap(), b"3", "a replaced file is not removed by Undo");

        // a move records the same, with the replaced file, and each pair moves back to its own folder
        let m = scratch("undo-merge-move");
        std::fs::create_dir_all(m.join("src/x/s")).unwrap();
        std::fs::write(m.join("src/x/s/g"), b"2").unwrap();
        std::fs::create_dir_all(m.join("to/x")).unwrap();
        std::fs::write(m.join("to/x/mine"), b"own").unwrap();
        let t = tracker();
        assert!(transfer(Transfer::Move, &[m.join("src/x")], &m.join("to"), &t).unwrap());
        assert_eq!(*t.results.lock().unwrap(), vec![(m.join("src/x/s"), m.join("to/x/s"))]);
    }


    /// Review v3, point 8 (and H1 end to end): a source kept because it changed after its copy is
    /// a warning that says nothing was lost; the rest of the move is done, and Undo holds only that.
    #[test]
    fn a_source_kept_because_it_changed_is_a_warning() {
        let d = scratch("warn-only");
        std::fs::create_dir_all(d.join("src/x")).unwrap();
        std::fs::write(d.join("src/x/f"), b"1").unwrap();
        std::fs::write(d.join("src/x/g"), b"2").unwrap();
        // a folder onto a folder: merged by the copy, then the sources removed, on one file system too
        std::fs::create_dir_all(d.join("to/x")).unwrap();
        let f = d.join("src/x/f");
        // `step` reports each item right after its copy: the file is edited then, before the removal
        let t = Tracker::new(
            Box::new(move |_, _, name| {
                if name.as_deref() == Some("f") {
                    std::fs::write(&f, b"edited").unwrap();
                }
            }),
            Arc::new(Default::default()),
        );
        let err = transfer(Transfer::Move, &[d.join("src/x")], &d.join("to"), &t).unwrap_err().to_string();
        assert!(err.starts_with("Done, with 2 warning(s); nothing was lost") && err.contains("changed after it was copied"), "{err}");
        assert_eq!(std::fs::read(d.join("src/x/f")).unwrap(), b"edited");
        assert!(!d.join("src/x/g").exists());
        assert_eq!(std::fs::read(d.join("to/x/g")).unwrap(), b"2");
        assert_eq!(*t.results.lock().unwrap(), vec![(d.join("src/x/g"), d.join("to/x/g"))]);
    }


    /// Removing one name of a file with two (a hard link) changes its ctime: the other name was
    /// then taken for a file changed after its copy, and kept with a false warning.
    #[test]
    fn a_move_removes_both_names_of_a_hard_linked_file() {
        let d = scratch("hard-links");
        std::fs::create_dir_all(d.join("src/x")).unwrap();
        std::fs::write(d.join("src/x/a"), b"1").unwrap();
        std::fs::hard_link(d.join("src/x/a"), d.join("src/x/b")).unwrap();
        // a folder onto a folder: copied, then the sources removed, on one file system too
        std::fs::create_dir_all(d.join("to/x")).unwrap();
        let t = tracker();
        assert!(transfer(Transfer::Move, &[d.join("src/x")], &d.join("to"), &t).unwrap());
        assert!(!d.join("src/x").exists());
        assert_eq!(std::fs::read(d.join("to/x/b")).unwrap(), b"1");
    }

}
