//! Recursive filename search ("in this folder and subfolders") on Linux (audit finding 6: the stub
//! returned empty statistics, so a search never found anything).
//!
//! The walk runs on the calling thread (rf-app calls it from a thread of its own), one folder at a
//! time from an explicit stack: `cancelled` is polled before every entry and hits go out in batches
//! of [`BATCH`] or every [`BATCH_EVERY`], so the list fills while the walk goes on. Symbolic links
//! are listed (and can match) but never entered, so a link to a parent cannot loop. Matching is the
//! Windows side's (rf-win/src/search.rs), copied because that crate does not build here.
//!
//! There is no index on Linux: `indexer::search` answers `None`, and the search view walks with this.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rf_core::Entry;

const BATCH: usize = 200;
const BATCH_EVERY: Duration = Duration::from_millis(50);
/// Folders deeper than this below the root are not entered (a pathological tree cannot run for ever).
const MAX_DEPTH: usize = 64;

#[derive(Debug, Clone)]
pub struct SearchQuery {
    pub root: PathBuf,
    /// Case-insensitive substring, or a glob when it contains `*` / `?` (matched against the whole name).
    pub pattern: String,
    pub include_hidden: bool,
    pub max_results: usize,
}

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub path: PathBuf,
    pub entry: Entry,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SearchStats {
    pub dirs_scanned: usize,
    pub entries_scanned: usize,
    pub hits: usize,
    /// Directories that could not be read (permission denied etc.).
    pub skipped_dirs: usize,
    /// Stopped because `max_results` was reached.
    pub truncated: bool,
    pub cancelled: bool,
    /// Linux: directory records the kernel could not give (no name to show).
    pub unreadable_entries: usize,
    /// Linux: folders not entered because they were [`MAX_DEPTH`] levels down.
    pub too_deep: usize,
    /// Linux: folders not entered because they were met already (a bind mount of a folder above)
    /// or are the mount point of a file system nobody searches or that can hang (/proc, a network share).
    pub skipped_mounts: usize,
    /// Linux: of those, the network and FUSE mounts (a share, an sshfs, a gocryptfs vault): files the
    /// user may be looking for, so the note says they were left out (the kernel views are not counted).
    pub skipped_network: usize,
}

impl SearchStats {
    /// The words for a search that did not see everything, or `None` when it saw all it could.
    pub fn partial_note(&self) -> Option<String> {
        let mut parts = Vec::new();
        if self.skipped_dirs > 0 {
            parts.push(format!("{} folders could not be read", self.skipped_dirs));
        }
        if self.unreadable_entries > 0 {
            parts.push(format!("{} entries could not be read", self.unreadable_entries));
        }
        if self.too_deep > 0 {
            parts.push(format!("{} folders were deeper than {MAX_DEPTH} levels", self.too_deep));
        }
        if self.skipped_network > 0 {
            parts.push(format!("{} network or FUSE mounts were left out", self.skipped_network));
        }
        (!parts.is_empty()).then(|| parts.join(", "))
    }
}

/// Where a folder lives, so each one is entered once.
fn dir_id(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

/// A mount point the search does not walk into, and whether it is a network or FUSE one (counted in
/// the note) rather than a kernel view.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Skip {
    point: PathBuf,
    network: bool,
}

/// Whether a search leaves a file system of this type out when it meets it from outside: `Some(true)`
/// for network and FUSE mounts, whose reads can block in the kernel for minutes (devices.rs's list,
/// autofs and any `fuse.*`), `Some(false)` for kernel views with links into every process. Local
/// FUSE disks (`fuseblk`: ntfs-3g, exFAT) are walked.
fn hangs_or_pseudo(fstype: &str, mount: &Path) -> Option<bool> {
    if crate::devices::NETWORK_FS.contains(&fstype) || fstype == "autofs" || fstype == "fuse" || fstype.starts_with("fuse.") {
        return Some(true);
    }
    let pseudo = matches!(
        fstype,
        "proc" | "sysfs" | "devpts" | "devtmpfs" | "fusectl" | "cgroup" | "cgroup2" | "debugfs" | "tracefs" | "securityfs" | "pstore" | "bpf" | "configfs" | "binfmt_misc" | "mqueue" | "hugetlbfs" | "efivarfs" | "rpc_pipefs"
    ) || (fstype == "tmpfs" && mount.starts_with("/dev"));
    pseudo.then_some(false)
}

/// The mount points of such file systems, from /proc/self/mountinfo: read once per search and
/// matched by path, so no call ever touches a dead share (a stat or statfs on its mount point
/// would already block there). Read as bytes (L2): a mount point whose name is not UTF-8 made the
/// whole file unreadable as text, or, decoded lossily, never matched.
fn skipped_mounts() -> Vec<Skip> {
    std::fs::read("/proc/self/mountinfo").map(|s| parse_mountinfo(&s)).unwrap_or_default()
}

fn parse_mountinfo(text: &[u8]) -> Vec<Skip> {
    use std::os::unix::ffi::OsStringExt;
    text.split(|&b| b == b'\n')
        .filter_map(|l| {
            let sep = l.windows(3).position(|w| w == b" - ")?;
            let point = l[..sep].split(|&b| b == b' ').nth(4)?;
            let fstype = std::str::from_utf8(l[sep + 3..].split(|&b| b == b' ').next()?).ok()?;
            let point = PathBuf::from(std::ffi::OsString::from_vec(unescape_octal(point)));
            hangs_or_pseudo(fstype, &point).map(|network| Skip { point, network })
        })
        .collect()
}

/// mountinfo's `\040` escapes (space, tab, newline, backslash) back into bytes.
fn unescape_octal(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c)) {
            out.push(((b[i + 1] - b'0') << 6) | ((b[i + 2] - b'0') << 3) | (b[i + 3] - b'0'));
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    out
}

/// Case-folded for matching, with the Turkish letters counting as their plain ones (see rf-win).
fn fold(s: &str) -> Vec<char> {
    s.to_lowercase()
        .chars()
        .filter(|&c| c != '\u{307}')
        .map(|c| match c {
            'ı' | 'î' => 'i',
            'ş' => 's',
            'ğ' => 'g',
            'ü' | 'û' => 'u',
            'ö' => 'o',
            'ç' => 'c',
            'â' => 'a',
            c => c,
        })
        .collect()
}

enum Matcher {
    All,
    Substr(Vec<char>),
    Glob(Vec<char>),
    /// `ext:pdf` words in the text: the extension is one of those, and the name matches what the other words ask.
    Ext(Box<Matcher>, rf_core::namefilter::NameFilter),
}

impl Matcher {
    fn new(pattern: &str) -> Self {
        if rf_core::namefilter::has_ext_word(pattern) {
            let f = rf_core::namefilter::parse(pattern);
            return Matcher::Ext(Box::new(Matcher::new(&f.name)), f);
        }
        let p = fold(pattern.trim());
        if p.is_empty() {
            Matcher::All
        } else if p.iter().any(|&c| c == '*' || c == '?') {
            Matcher::Glob(p)
        } else {
            Matcher::Substr(p)
        }
    }

    fn is_match(&self, name: &str) -> bool {
        match self {
            Matcher::All => true,
            Matcher::Substr(p) => {
                let n = fold(name);
                n.len() >= p.len() && n.windows(p.len()).any(|w| w == p.as_slice())
            }
            Matcher::Glob(p) => glob_match(p, &fold(name)),
            Matcher::Ext(m, f) => f.ext_ok(name) && m.is_match(name),
        }
    }
}

/// `*` = any run (including empty), `?` = exactly one char. Iterative with backtracking.
fn glob_match(p: &[char], n: &[char]) -> bool {
    let (mut pi, mut ni) = (0, 0);
    let (mut star, mut mark) = (usize::MAX, 0);
    while ni < n.len() {
        if pi < p.len() && p[pi] == '*' {
            star = pi;
            mark = ni;
            pi += 1;
        } else if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            mark += 1;
            ni = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Searches `q.root` recursively. `on_batch` receives up to [`BATCH`] hits at a time; `cancelled` is
/// polled before every entry. Hidden entries (a leading dot) are skipped, and hidden folders not
/// entered, unless `include_hidden`. Blocking: call off the UI thread.
pub fn search(q: &SearchQuery, cancelled: &dyn Fn() -> bool, on_batch: &mut dyn FnMut(Vec<SearchHit>)) -> anyhow::Result<SearchStats> {
    search_with(q, cancelled, on_batch, &dir_id, &skipped_mounts())
}

fn search_with(q: &SearchQuery, cancelled: &dyn Fn() -> bool, on_batch: &mut dyn FnMut(Vec<SearchHit>), probe: &dyn Fn(&Path) -> Option<(u64, u64)>, skip: &[Skip]) -> anyhow::Result<SearchStats> {
    let root = crate::listing::resolve(&q.root);
    anyhow::ensure!(root.is_dir(), "folder not found: {}", q.root.display());
    // mountinfo names mount points by their real path; a root reached through a link (`/home` ->
    // `/var/home` on Fedora Atomic, a folder opened through a link) never matched them (M2). Links are
    // not entered below the root, so every folder walked is the canonical root plus its own names.
    let canon = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
    let real_of = |p: &Path| -> PathBuf { p.strip_prefix(&root).map(|rel| canon.join(rel)).unwrap_or_else(|_| p.to_path_buf()) };
    let matcher = Matcher::new(&q.pattern);
    let mut st = SearchStats::default();
    let mut batch: Vec<SearchHit> = Vec::new();
    let mut sent_at = Instant::now();
    // (a search that starts on such a file system walks it)
    let skip: Vec<&Skip> = skip.iter().filter(|m| !canon.starts_with(&m.point)).collect();
    // every folder entered, by device and inode: a bind mount of a folder above is a real folder,
    // not a link, and walking it again went round until the depth cap
    let mut visited: std::collections::HashSet<(u64, u64)> = std::collections::HashSet::new();
    let mut stack: Vec<(PathBuf, usize)> = if q.max_results > 0 { vec![(root.clone(), 0)] } else { Vec::new() };
    'walk: while let Some((dir, depth)) = stack.pop() {
        // (also before each folder: a read_dir on a slow disk is where the time goes)
        if cancelled() {
            st.cancelled = true;
            break 'walk;
        }
        // (a skipped mount point never gets here: it is left out when its parent lists it, below)
        if probe(&dir).is_some_and(|id| !visited.insert(id)) {
            st.skipped_mounts += 1;
            continue;
        }
        let rd = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) => {
                log::debug!("search: {}: {e}", dir.display());
                st.skipped_dirs += 1;
                continue;
            }
        };
        st.dirs_scanned += 1;
        for item in rd {
            if cancelled() {
                st.cancelled = true;
                break 'walk;
            }
            // (records the kernel could not give: no name to show, but not dropped without a word, finding 8)
            let Ok(de) = item else {
                st.unreadable_entries += 1;
                continue;
            };
            st.entries_scanned += 1;
            let os_name = de.file_name();
            let name = crate::listing::display_name(&os_name);
            if !q.include_hidden && name.starts_with('.') {
                continue;
            }
            // A1: the mount point of a network share is an entry of its parent like any other; a
            // file_type (when the record has no type), a stat or a read_dir on it enters the share and
            // can block in the kernel, where `cancelled` cannot reach. It is matched by path only.
            if let Some(m) = skip.iter().find(|m| m.point == real_of(&de.path())) {
                st.skipped_mounts += 1;
                st.skipped_network += m.network as usize;
                if !matcher.is_match(&name) {
                    continue;
                }
                if st.hits >= q.max_results {
                    st.truncated = true;
                    break 'walk;
                }
                let mut attrs = rf_core::entry::attrs::DIRECTORY;
                if name.starts_with('.') {
                    attrs |= rf_core::entry::attrs::HIDDEN;
                }
                st.hits += 1;
                batch.push(SearchHit { path: de.path(), entry: Entry::new(&name, rf_core::EntryKind::Dir, 0, 0, 0, attrs) });
                continue;
            }
            // file_type comes from the directory record and does not follow a link
            let ft = de.file_type().ok();
            if ft.is_some_and(|t| t.is_dir()) {
                if depth < MAX_DEPTH {
                    stack.push((de.path(), depth + 1));
                } else {
                    st.too_deep += 1;
                }
            }
            if !matcher.is_match(&name) {
                continue;
            }
            if st.hits >= q.max_results {
                st.truncated = true;
                break 'walk;
            }
            let path = de.path();
            let link = ft.is_some_and(|t| t.is_symlink());
            // the entry itself, never what a link points at: a link to a dead NFS share or an autofs
            // path blocked, or mounted it, only because its name matched
            let entry = match std::fs::symlink_metadata(&path) {
                Ok(meta) => crate::listing::entry_from(&name, &meta, link),
                Err(_) => crate::listing::bare_entry(&name, ft, link),
            };
            st.hits += 1;
            batch.push(SearchHit { path, entry });
            if batch.len() >= BATCH || sent_at.elapsed() >= BATCH_EVERY {
                on_batch(std::mem::take(&mut batch));
                sent_at = Instant::now();
            }
        }
        if !batch.is_empty() && sent_at.elapsed() >= BATCH_EVERY {
            on_batch(std::mem::take(&mut batch));
            sent_at = Instant::now();
        }
    }
    if let Some(note) = st.partial_note() {
        log::warn!("search {}: {note}", q.root.display());
        if !st.cancelled {
            crate::notices::push(&root, format!("{}: {note}", q.root.display()));
        }
    }
    if st.cancelled {
        // a cancelled search delivers nothing more (as on Windows): the view has moved on
        return Ok(st);
    }
    if !batch.is_empty() {
        on_batch(batch);
    }
    Ok(st)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("rf-search-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("a/b/c")).unwrap();
        std::fs::create_dir_all(root.join("d")).unwrap();
        std::fs::create_dir_all(root.join(".hid")).unwrap();
        for f in ["Report.TXT", "a/report2.txt", "a/b/c/deep_report.md", "a/b/notes.txt", "d/İstanbul.txt", "d/other.bin", ".hid/report_hidden.txt"] {
            std::fs::write(root.join(f), b"x").unwrap();
        }
        root
    }

    fn run_h(root: &Path, pat: &str, max: usize, hidden: bool) -> (Vec<String>, SearchStats) {
        let q = SearchQuery { root: root.to_path_buf(), pattern: pat.into(), include_hidden: hidden, max_results: max };
        let mut names = Vec::new();
        let st = search(&q, &|| false, &mut |b| names.extend(b.into_iter().map(|h| h.entry.name.to_string()))).unwrap();
        names.sort();
        (names, st)
    }
    fn run(root: &Path, pat: &str, max: usize) -> (Vec<String>, SearchStats) {
        run_h(root, pat, max, false)
    }

    #[test]
    fn substring_case_insensitive_nested() {
        let root = tree("sub");
        let (n, st) = run(&root, "REPORT", 100);
        assert_eq!(n, vec!["Report.TXT", "deep_report.md", "report2.txt"]);
        assert_eq!(st.hits, 3);
        assert!(st.dirs_scanned >= 5 && !st.truncated && !st.cancelled);
        // hidden folders are entered only when asked
        assert!(run_h(&root, "REPORT", 100, true).0.contains(&"report_hidden.txt".to_string()));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn wildcards() {
        let root = tree("glob");
        assert_eq!(run(&root, "*.txt", 100).0, vec!["Report.TXT", "notes.txt", "report2.txt", "İstanbul.txt"]);
        assert_eq!(run(&root, "report?.txt", 100).0, vec!["report2.txt"]);
        assert_eq!(run(&root, "*", 100).0.len(), 6 + 4); // files + dirs a, b, c, d
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn turkish_case_folding() {
        let root = tree("tr");
        assert_eq!(run(&root, "istanbul", 100).0, vec!["İstanbul.txt"]);
        assert_eq!(run(&root, "İSTANBUL", 100).0, vec!["İstanbul.txt"]);
        std::fs::remove_dir_all(&root).unwrap();
        assert!(Matcher::new("sarki").is_match("Şarkı listesi.mp3"));
        assert!(!Matcher::new("sarki").is_match("saray.txt"));
    }

    #[test]
    fn max_results_and_cancel() {
        let root = tree("max");
        let (n, st) = run(&root, "*.txt", 2);
        assert_eq!(n.len(), 2);
        assert!(st.truncated);
        let q = SearchQuery { root: root.clone(), pattern: "*".into(), include_hidden: false, max_results: 100 };
        let mut got = 0;
        let st = search(&q, &|| true, &mut |b| got += b.len()).unwrap();
        assert!(st.cancelled);
        assert_eq!(got, 0);
        assert_eq!(run(&root, "*", 0).0.len(), 0);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn links_are_listed_but_not_followed() {
        let root = tree("link");
        // a link to the root itself: following it would loop until the depth cap
        std::os::unix::fs::symlink(&root, root.join("a/loop")).unwrap();
        let (n, _) = run(&root, "report2", 100);
        assert_eq!(n, vec!["report2.txt"]);
        assert_eq!(run(&root, "loop", 100).0, vec!["loop"]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn ten_thousand_files_in_batches_and_in_time() {
        let root = std::env::temp_dir().join(format!("rf-search-big-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in 0..100 {
            let sub = root.join(format!("d{d}/inner"));
            std::fs::create_dir_all(&sub).unwrap();
            for i in 0..100 {
                std::fs::write(sub.join(format!("f{d}_{i}.dat")), b"").unwrap();
            }
        }
        let q = SearchQuery { root: root.clone(), pattern: ".dat".into(), include_hidden: false, max_results: 100_000 };
        let mut sizes = Vec::new();
        let t = Instant::now();
        let st = search(&q, &|| false, &mut |b| sizes.push(b.len())).unwrap();
        let took = t.elapsed();
        assert_eq!(sizes.iter().sum::<usize>(), 10_000);
        assert_eq!(st.hits, 10_000);
        assert!(sizes.iter().all(|&s| s <= BATCH) && sizes.len() >= 50);
        assert!(took < Duration::from_secs(20), "10 000 files took {took:?}");
        // cancelling mid-way stops at once
        let n = std::cell::Cell::new(0usize);
        let st = search(&q, &|| n.get() > 0, &mut |b| n.set(n.get() + b.len())).unwrap();
        assert!(st.cancelled && n.get() <= BATCH);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_folder_met_twice_or_a_pseudo_mount_is_not_walked() {
        // A bind mount needs root here, so the probe says what one would: `a/bind` is the root again
        // (same device and inode). `d` is given as the mount point of a /proc or a network share.
        let root = tree("bind");
        std::fs::create_dir_all(root.join("a/bind/a/b/c")).unwrap();
        std::fs::write(root.join("a/bind/a/b/c/deep_report.md"), b"x").unwrap();
        let r = root.clone();
        let probe = move |p: &Path| if p == r.join("a/bind") { dir_id(&r) } else { dir_id(p) };
        let skip = vec![Skip { point: std::fs::canonicalize(&root).unwrap().join("d"), network: true }];
        let q = SearchQuery { root: root.clone(), pattern: "*".into(), include_hidden: false, max_results: 100 };
        let mut names = Vec::new();
        let st = search_with(&q, &|| false, &mut |b| names.extend(b.into_iter().map(|h| h.path)), &probe, &skip).unwrap();
        assert_eq!(st.skipped_mounts, 2, "{st:?}");
        assert_eq!(st.skipped_network, 1, "{st:?}");
        assert!(st.partial_note().unwrap().contains("1 network or FUSE mounts"), "{st:?}");
        assert!(!names.iter().any(|p| p.starts_with(root.join("a/bind/a"))), "{names:?}");
        assert!(!names.iter().any(|p| p.starts_with(root.join("d")) && *p != root.join("d")), "{names:?}");
        assert!(names.contains(&root.join("a/b/c/deep_report.md")));
        // the same mount is walked when the search starts on it
        let qd = SearchQuery { root: root.join("d"), pattern: "*".into(), include_hidden: false, max_results: 100 };
        let mut n = 0;
        let st = search_with(&qd, &|| false, &mut |b| n += b.len(), &probe, &skip).unwrap();
        assert_eq!((st.skipped_mounts, n), (0, 2));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_skipped_mount_point_is_listed_without_touching_it() {
        // A1: `d` stands for a dead share's mount point and its name matches; it was lstat'ed (which
        // blocks on a dead share). Now it comes from the path alone: a folder with no size and no dates.
        let root = tree("skipentry");
        let skip = vec![Skip { point: std::fs::canonicalize(&root).unwrap().join("d"), network: true }];
        let q = SearchQuery { root: root.clone(), pattern: "d".into(), include_hidden: false, max_results: 100 };
        let mut hits = Vec::new();
        search_with(&q, &|| false, &mut |b| hits.extend(b), &dir_id, &skip).unwrap();
        let d = hits.iter().find(|h| h.path == root.join("d")).expect("the mount point is still a hit");
        assert!(d.entry.kind == rf_core::EntryKind::Dir && d.entry.modified_ms == 0, "{:?}", d.entry);
        // a real entry beside it does get its dates
        assert!(hits.iter().any(|h| h.entry.name.as_ref() == "deep_report.md" && h.entry.modified_ms != 0));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_root_reached_through_a_link_still_leaves_the_mount_out() {
        // M2: mountinfo gives real paths; a search started at `link` (-> the tree) compared
        // `link/d` with `<tree>/d` and walked into the share
        let root = tree("viaLink");
        let link = std::env::temp_dir().join(format!("rf-search-viaLink-link-{}", std::process::id()));
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&root, &link).unwrap();
        let skip = vec![Skip { point: std::fs::canonicalize(&root).unwrap().join("d"), network: true }];
        let q = SearchQuery { root: link.clone(), pattern: "*".into(), include_hidden: false, max_results: 100 };
        let mut names = Vec::new();
        let st = search_with(&q, &|| false, &mut |b| names.extend(b.into_iter().map(|h| h.path)), &dir_id, &skip).unwrap();
        assert_eq!(st.skipped_network, 1, "{st:?}");
        assert!(!names.iter().any(|p| p.starts_with(link.join("d")) && *p != link.join("d")), "{names:?}");
        // hits keep the path the search was started with
        assert!(names.contains(&link.join("a/report2.txt")), "{names:?}");
        std::fs::remove_file(&link).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn mountinfo_names_the_mounts_to_leave_out() {
        let text = "\
22 1 8:2 / / rw,relatime shared:1 - ext4 /dev/sda2 rw
23 22 0:5 / /proc rw,nosuid shared:12 - proc proc rw
24 22 0:40 / /mnt/my\\040share rw shared:30 - cifs //nas/s rw
25 22 0:41 / /run/user/1000/gvfs rw shared:31 - fuse.gvfsd-fuse gvfsd-fuse rw
26 22 8:17 / /media/usb rw shared:32 - fuseblk /dev/sdb1 rw
27 22 0:6 / /dev rw shared:2 - devtmpfs udev rw
28 22 0:30 / /tmp rw shared:3 - tmpfs tmpfs rw
29 22 0:42 / /mnt/v rw shared:33 - virtiofs share rw
30 22 0:43 / /mnt/g rw shared:34 - fuse.gocryptfs vault rw
31 22 0:44 / /mnt/c rw shared:35 - ceph 10.0.0.1:/ rw
";
        let mut bytes = text.as_bytes().to_vec();
        // a mount point whose name is not UTF-8 (L2): the whole file was unreadable as text
        bytes.extend_from_slice(b"32 22 0:45 / /mnt/n\xe9as rw shared:36 - nfs4 nas:/ rw\n");
        let m: Vec<(PathBuf, bool)> = parse_mountinfo(&bytes).into_iter().map(|s| (s.point, s.network)).collect();
        use std::os::unix::ffi::OsStrExt;
        let nonutf8 = PathBuf::from(std::ffi::OsStr::from_bytes(b"/mnt/n\xe9as"));
        assert_eq!(
            m,
            vec![
                (PathBuf::from("/proc"), false),
                (PathBuf::from("/mnt/my share"), true),
                (PathBuf::from("/run/user/1000/gvfs"), true),
                (PathBuf::from("/dev"), false),
                (PathBuf::from("/mnt/v"), true),
                (PathBuf::from("/mnt/g"), true),
                (PathBuf::from("/mnt/c"), true),
                (nonutf8, true),
            ]
        );
    }

    #[test]
    fn too_deep_is_counted_and_a_link_s_target_is_not_read() {
        let root = std::env::temp_dir().join(format!("rf-search-deep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut p = root.clone();
        for _ in 0..=MAX_DEPTH + 1 {
            p.push("d");
        }
        std::fs::create_dir_all(&p).unwrap();
        // a link whose target cannot be read: listed as the link itself
        std::os::unix::fs::symlink("/nonexistent/target_report", root.join("link_report")).unwrap();
        let q = SearchQuery { root: root.clone(), pattern: "report".into(), include_hidden: false, max_results: 100 };
        let mut hits = Vec::new();
        let st = search(&q, &|| false, &mut |b| hits.extend(b)).unwrap();
        assert!(st.too_deep >= 1, "{st:?}");
        assert!(st.partial_note().unwrap().contains("deeper"));
        assert_eq!(hits.len(), 1);
        assert!(hits[0].entry.link);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn glob_edge_cases() {
        let g = |p: &str, n: &str| glob_match(&fold(p), &fold(n));
        assert!(g("a*b*c", "aXXbYYc"));
        assert!(!g("a*b*c", "aXXbYY"));
        assert!(g("*", ""));
        assert!(g("?", "x") && !g("?", ""));
    }
}
