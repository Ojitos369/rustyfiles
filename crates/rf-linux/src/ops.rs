//! Copy, move and permanent delete on Linux, behind `fileops`, `fastcopy` and `fastdelete` (issue 2: they were stubs that
//! failed with "not implemented"). Plain `std::fs` plus `renameat2`: there is no shell engine to hand the work to, so this is
//! the whole engine. It keeps the contract the app relies on with the Windows engine: undo pairs in `tracker.results`,
//! progress through `on_progress` and `bytes`, `Ok(false)` when the user cancelled, pause and the speed limit honoured,
//! and the conflicts asked in one list through `tracker.ask`.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use crate::fastcopy::{Conflict, Resolve};
use crate::fileops::{Tracker, Transfer};

// ---------------------------------------------------------------------------------------------------------------------
// Copy and move
// ---------------------------------------------------------------------------------------------------------------------

/// What the walk found so far: items (folders, files and links) to count, bytes to show. Filled
/// beside the copy by another thread (audit finding 11: a whole walk before the first byte made a
/// big transfer wait), so a reader takes it as at least what is already done.
#[derive(Default)]
struct Meter {
    items: AtomicU32,
    bytes: AtomicU64,
}

/// Adds `p` and all it holds to `m`. An entry that cannot be read is only missing from the count:
/// the copy itself reports it.
fn measure(p: &Path, m: &Meter, cancel: &AtomicBool) {
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    let Ok(md) = std::fs::symlink_metadata(p) else { return };
    m.items.fetch_add(1, Ordering::Relaxed);
    if md.is_dir() {
        if let Ok(rd) = std::fs::read_dir(p) {
            for e in rd.flatten() {
                measure(&e.path(), m, cancel);
            }
        }
    } else {
        m.bytes.fetch_add(md.len(), Ordering::Relaxed);
    }
}

struct Run<'a> {
    tracker: &'a Tracker,
    meter: &'a Meter,
    done_items: u32,
    done_bytes: u64,
    errors: Vec<String>,
    /// What the copy of the current item brought over, as (source, is a folder), each folder after
    /// what it held: a move removes exactly these from the source and nothing else (audit finding 1).
    copied: Vec<(PathBuf, bool)>,
    /// The folders new entries went into, synced before a move removes its source (audit finding 4).
    dirs: HashSet<PathBuf>,
}

impl<'a> Run<'a> {
    fn new(tracker: &'a Tracker, meter: &'a Meter) -> Self {
        Run { tracker, meter, done_items: 0, done_bytes: 0, errors: Vec::new(), copied: Vec::new(), dirs: HashSet::new() }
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
}

/// `name (2).ext`, `name (3).ext`… the first one free in `dir`.
fn keep_both_name(dir: &Path, name: &str, is_dir: bool) -> PathBuf {
    free_name(dir, name, is_dir, &HashSet::new())
}

/// The same, also skipping the names `taken` already has: a plan can send several sources of one
/// name to one folder before any of them is on disk (issue 2536).
fn free_name(dir: &Path, name: &str, is_dir: bool, taken: &HashSet<PathBuf>) -> PathBuf {
    let (stem, ext) = if is_dir { (name, "") } else { split_ext(name) };
    for n in 2..100_000 {
        let candidate = if ext.is_empty() { format!("{stem} ({n})") } else { format!("{stem} ({n}).{ext}") };
        let p = dir.join(candidate);
        if std::fs::symlink_metadata(&p).is_err() && !taken.contains(&p) {
            return p;
        }
    }
    dir.join(name)
}

fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i + 1..]),
        _ => (name, ""),
    }
}

fn exists(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok()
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
            let _ = remove_any(&p);
        }
    }
}

/// Puts `new` (a finished copy, or the source of a move) at `dst`. Onto nothing, or a file onto a
/// file or link, it is one rename, which replaces in one step. Onto an item of the other kind a
/// rename cannot work, so the old item steps aside to a backup, comes back if the new one cannot
/// go in, and is removed only once the new one is there (audit finding 5).
fn place(new: &Path, dst: &Path) -> std::io::Result<()> {
    let new_dir = std::fs::symlink_metadata(new)?.is_dir();
    let old_dir = match std::fs::symlink_metadata(dst) {
        Ok(m) => Some(m.is_dir()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    if old_dir.is_none() || (old_dir == Some(false) && !new_dir) {
        return std::fs::rename(new, dst);
    }
    let backup = sibling(dst, "old");
    std::fs::rename(dst, &backup)?;
    if let Err(e) = std::fs::rename(new, dst) {
        if let Err(back) = std::fs::rename(&backup, dst) {
            return Err(std::io::Error::new(back.kind(), format!("{e}; the replaced item is kept at {}", backup.display())));
        }
        return Err(e);
    }
    remove_any(&backup).map_err(|e| std::io::Error::new(e.kind(), format!("the replaced item is left at {}: {e}", backup.display())))
}

/// Syncs a folder, so the entries made in it outlive a power cut. A file system that cannot sync
/// a folder (EINVAL) has nothing more to do.
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    match std::fs::File::open(dir)?.sync_all() {
        Err(e) if e.raw_os_error() == Some(libc::EINVAL) => Ok(()),
        r => r,
    }
}

/// Copies one file's bytes, permissions and times; a link as a link. The copy is made under a name
/// of our own and takes `dst`'s place only once it is whole and on the disk. `Ok(false)`: cancelled.
fn copy_file(src: &Path, dst: &Path, run: &mut Run) -> std::io::Result<bool> {
    let md = std::fs::symlink_metadata(src)?;
    if md.file_type().is_symlink() {
        let target = std::fs::read_link(src)?;
        let (part, ()) = Part::new(dst, |p| std::os::unix::fs::symlink(&target, p))?;
        place(part.path(), dst)?;
        part.placed();
        return Ok(true);
    }
    // a pipe or a device would block the read, or never end
    if !md.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
    }
    let mut from = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(src)?;
    let (part, mut to) = Part::new(dst, |p| {
        std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(p)
    })?;
    let mut buf = vec![0u8; 1 << 20];
    let limit = run.tracker.limit.load(Ordering::Relaxed);
    let started = std::time::Instant::now();
    let mut copied: u64 = 0;
    loop {
        if run.cancelled() {
            return Ok(false);
        }
        let n = from.read(&mut buf)?;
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
    // what arrived is the whole file: a file another program cut short or grew meanwhile is not passed off as copied
    let now = from.metadata()?.len();
    if copied != now {
        return Err(std::io::Error::other(format!("the file changed while it was copied ({copied} of {now} bytes)")));
    }
    to.set_permissions(std::fs::Permissions::from_mode(md.mode() & 0o7777))?;
    if let (Ok(a), Ok(m)) = (md.accessed(), md.modified()) {
        let _ = to.set_times(std::fs::FileTimes::new().set_accessed(a).set_modified(m));
    }
    // a write the disk refuses late (full, removed, I/O error) shows here: the copy is not published (audit finding 4)
    to.sync_all()?;
    drop(to);
    place(part.path(), dst)?;
    part.placed();
    Ok(true)
}

/// Copies `src` (file or folder) to `dst`, merging into a real folder that is there. `false`: cancelled.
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
    if let Some(parent) = dst.parent() {
        run.dirs.insert(parent.to_path_buf());
    }
    // a link in the source is copied as a link (`copy_file`), never followed into a folder
    if !md.is_dir() {
        return match copy_file(src, dst, run) {
            Ok(true) => {
                run.copied.push((src.to_path_buf(), false));
                run.step(src);
                true
            }
            Ok(false) => false,
            Err(e) => {
                run.fail(src, &e);
                true
            }
        };
    }
    match std::fs::symlink_metadata(dst) {
        // a real folder: merged into
        Ok(m) if m.is_dir() => copy_dir_into(src, dst, &md, run),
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
            if !copy_dir_into(src, part.path(), &md, run) {
                return false;
            }
            if run.errors.len() == before {
                match place(part.path(), dst) {
                    Ok(()) => {
                        // the folders made inside it are now under `dst`: the move syncs them there
                        let inside: Vec<PathBuf> = run.dirs.iter().filter(|d| d.starts_with(part.path())).cloned().collect();
                        for d in inside {
                            run.dirs.remove(&d);
                            if let Ok(rel) = d.strip_prefix(part.path()) {
                                run.dirs.insert(dst.join(rel));
                            }
                        }
                        part.placed();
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
            copy_dir_into(src, dst, &md, run)
        }
        Err(e) => {
            run.fail(dst, &e);
            true
        }
    }
}

/// Copies what the folder `src` holds into the real folder `dst`.
fn copy_dir_into(src: &Path, dst: &Path, md: &std::fs::Metadata, run: &mut Run) -> bool {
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
    let _ = std::fs::set_permissions(dst, std::fs::Permissions::from_mode(md.mode() & 0o7777));
    run.copied.push((src.to_path_buf(), true));
    true
}

fn remove_any(p: &Path) -> std::io::Result<()> {
    let md = std::fs::symlink_metadata(p)?;
    if md.is_dir() { std::fs::remove_dir_all(p) } else { std::fs::remove_file(p) }
}

/// The end of a move across file systems: the new entries are synced, then the source loses what
/// the copy brought over, each folder after what it held. A folder that still holds something (it
/// arrived after the folder was read) stays and is reported (audit finding 1).
fn finish_move(run: &mut Run) {
    let copied = std::mem::take(&mut run.copied);
    for dir in std::mem::take(&mut run.dirs) {
        if let Err(e) = sync_dir(&dir) {
            run.fail(&dir, &e);
            return;
        }
    }
    for (p, dir) in copied {
        let r = if dir { std::fs::remove_dir(&p) } else { std::fs::remove_file(&p) };
        match r {
            Err(e) if e.raw_os_error() == Some(libc::ENOTEMPTY) => {
                let e = std::io::Error::new(e.kind(), "kept: it holds items that were not moved");
                run.fail(&p, &e);
            }
            Err(e) => run.fail(&p, &e),
            Ok(()) => {}
        }
    }
}

/// Copy or move `sources` into `dest_dir`. Returns like `fileops::transfer_tracked`.
pub fn transfer(kind: Transfer, sources: &[PathBuf], dest_dir: &Path, tracker: &Tracker) -> anyhow::Result<bool> {
    std::fs::create_dir_all(dest_dir)?;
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
    // what goes where; a copy into its own folder keeps both without asking (Explorer's "- Copy")
    let mut plan: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut conflicts: Vec<Conflict> = Vec::new();
    // where each conflict's item sits in the plan
    let mut conflict_at: Vec<usize> = Vec::new();
    for src in &sources {
        let Some(name) = src.file_name() else { continue };
        let dst = dest_dir.join(name);
        if dst == *src {
            if kind == Transfer::Move {
                continue;
            }
            let is_dir = src.is_dir();
            plan.push((src.clone(), keep_both_name(dest_dir, &name.to_string_lossy(), is_dir)));
            continue;
        }
        if dest_dir.starts_with(src) {
            // the type the app knows, so it shows its own sentence (shellless.rs)
            return Err(crate::fileops::IntoOwnFolder { folder: src.clone() }.into());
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
        plan.push((src.clone(), dst));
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
                Resolve::Replace => {}
                Resolve::Skip => skip[i] = true,
                Resolve::KeepBoth => {
                    let name = c.dst.file_name().unwrap_or_default().to_string_lossy().into_owned();
                    plan[i].1 = keep_both_name(dest_dir, &name, c.src_dir);
                }
                Resolve::As(name) => {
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
    for (src, dst) in plan.iter_mut() {
        if taken.contains(dst) {
            let name = dst.file_name().unwrap_or_default().to_string_lossy().into_owned();
            *dst = free_name(dest_dir, &name, src.is_dir(), &taken);
        }
        taken.insert(dst.clone());
    }

    let meter = Meter::default();
    let mut run = Run::new(tracker, &meter);
    tracker.bytes.set(0, 0);
    (tracker.on_progress)(1, 0, None);

    // A move within one file system is a rename, at once, and no byte of it goes through the engine
    // (issue 1292). The renames go first, so only what is really copied is measured.
    let mut copies: Vec<(PathBuf, PathBuf)> = Vec::with_capacity(plan.len());
    for (src, dst) in plan {
        let is_dir = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
        // (into an existing folder of the same name: merged by the copy below)
        if kind == Transfer::Copy || (is_dir(&src) && is_dir(&dst)) {
            copies.push((src, dst));
            continue;
        }
        if run.cancelled() {
            return Ok(false);
        }
        match place(&src, &dst) {
            Ok(()) => {
                meter.items.fetch_add(1, Ordering::Relaxed);
                run.step(&dst);
                tracker.results.lock().unwrap().push((src, dst));
            }
            Err(e) if e.raw_os_error() == Some(libc::EXDEV) => copies.push((src, dst)),
            Err(e) => run.fail(&src, &e),
        }
    }

    let finished = std::thread::scope(|s| {
        // the totals for the bar, measured beside the copy (audit finding 11)
        let (to_measure, meter, cancel) = (&copies, &meter, &*tracker.cancel);
        s.spawn(move || {
            for (src, _) in to_measure {
                measure(src, meter, cancel);
            }
        });
        for (src, dst) in &copies {
            if run.cancelled() {
                return false;
            }
            let before = run.errors.len();
            run.copied.clear();
            run.dirs.clear();
            if !copy_tree(src, dst, &mut run) {
                return false;
            }
            tracker.results.lock().unwrap().push((src.clone(), dst.clone()));
            // a move removes from the source only what arrived, and only when all of it did
            if kind == Transfer::Move && run.errors.len() == before {
                finish_move(&mut run);
            }
        }
        true
    });
    if !finished {
        return Ok(false);
    }
    let (items, bytes) = run.totals();
    tracker.bytes.set(run.done_bytes, bytes);
    (tracker.on_progress)(items, run.done_items.min(items), None);
    if !run.errors.is_empty() {
        anyhow::bail!("{} item(s) failed:\n{}", run.errors.len(), run.errors.join("\n"));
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
        measure(p, &meter, &tracker.cancel);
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
        measure(p, &meter, &tracker.cancel);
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
        measure(p, &one, &tracker.cancel);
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
        assert_eq!(std::fs::read(&late).unwrap(), b"late", "a file the move never copied is not deleted");
        assert!(r.unwrap_err().to_string().contains("src"), "the source left behind is said");
        assert_eq!(std::fs::read(d.join("out/src/f1")).unwrap(), b"1");
        assert!(!d.join("src/f1").exists(), "what was copied left the source");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Audit finding 2: the temporary file had a fixed name and was opened with truncation, so a
    /// link standing at that name had its target overwritten.
    #[test]
    fn a_link_at_the_temporary_name_is_not_followed() {
        let d = scratch("part-link");
        std::fs::create_dir(d.join("out")).unwrap();
        std::fs::write(d.join("a"), b"new").unwrap();
        std::fs::write(d.join("victim"), b"keep").unwrap();
        std::os::unix::fs::symlink(d.join("victim"), d.join("out/.a.rf-part")).unwrap();
        assert!(transfer(Transfer::Copy, &[d.join("a")], &d.join("out"), &tracker()).unwrap());
        assert_eq!(std::fs::read(d.join("victim")).unwrap(), b"keep");
        assert_eq!(std::fs::read(d.join("out/a")).unwrap(), b"new");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Audit finding 2: a copy that fails half way leaves no temporary file behind.
    #[test]
    fn a_failed_read_leaves_no_temporary_file() {
        let d = scratch("part-clean");
        // a regular file that opens and then fails to read (EIO)
        let src = PathBuf::from("/proc/self/mem");
        assert!(transfer(Transfer::Copy, &[src], &d, &tracker()).is_err());
        let left: Vec<_> = std::fs::read_dir(&d).unwrap().flatten().map(|e| e.file_name()).collect();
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
}
