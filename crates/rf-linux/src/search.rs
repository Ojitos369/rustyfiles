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
    let root = crate::listing::resolve(&q.root);
    anyhow::ensure!(root.is_dir(), "folder not found: {}", q.root.display());
    let matcher = Matcher::new(&q.pattern);
    let mut st = SearchStats::default();
    let mut batch: Vec<SearchHit> = Vec::new();
    let mut sent_at = Instant::now();
    // (records the kernel could not give: no name to show, but not dropped without a word, finding 8)
    let mut unreadable = 0usize;
    let mut stack: Vec<(PathBuf, usize)> = if q.max_results > 0 { vec![(root, 0)] } else { Vec::new() };
    'walk: while let Some((dir, depth)) = stack.pop() {
        // the pseudo file systems are not files anyone looks for, and /proc holds links into every process
        if dir == Path::new("/proc") || dir == Path::new("/sys") {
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
            let Ok(de) = item else {
                unreadable += 1;
                continue;
            };
            st.entries_scanned += 1;
            let os_name = de.file_name();
            let name = crate::listing::display_name(&os_name);
            if !q.include_hidden && name.starts_with('.') {
                continue;
            }
            // file_type comes from the directory record and does not follow a link
            let ft = de.file_type().ok();
            if ft.is_some_and(|t| t.is_dir()) && depth < MAX_DEPTH {
                stack.push((de.path(), depth + 1));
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
            let entry = match std::fs::metadata(&path).or_else(|_| std::fs::symlink_metadata(&path)) {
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
    if st.skipped_dirs > 0 || unreadable > 0 {
        log::warn!("search {}: {} folders could not be read, {unreadable} entries could not be read", q.root.display(), st.skipped_dirs);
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
    fn glob_edge_cases() {
        let g = |p: &str, n: &str| glob_match(&fold(p), &fold(n));
        assert!(g("a*b*c", "aXXbYYc"));
        assert!(!g("a*b*c", "aXXbYY"));
        assert!(g("*", ""));
        assert!(g("?", "x") && !g("?", ""));
    }
}
