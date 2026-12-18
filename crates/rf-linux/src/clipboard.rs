//! The clipboard's files (copy, cut, paste) on Linux.
//!
//! On X11 the clipboard is the CLIPBOARD selection: whoever owns it answers every program that asks for its content, so
//! one background thread owns a hidden window, serves our files in the formats other file managers read (Nautilus and
//! Nemo `x-special/gnome-copied-files`, Dolphin `text/uri-list` with `application/x-kde-cutselection`), and asks the
//! owner when the clipboard is someone else's. The public calls send it a job and wait for the answer; `sequence`,
//! `has_files` and `can_paste` are called on every frame and only read what the thread last saw.
//!
//! ponytail: what we put there is gone when the program ends, as with any X11 program without a clipboard manager
//! (no SAVE_TARGETS hand-over); add it if people ask to paste after closing rustyfiles.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::Event;
use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, PropMode, Property, SelectionNotifyEvent,
    SelectionRequestEvent, Timestamp, Window, WindowClass, SELECTION_NOTIFY_EVENT,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{CURRENT_TIME, NONE};

use crate::fileops::Transfer;
use crate::uris;

pub enum Content {
    Png(Vec<u8>),
    Rgba { w: u32, h: u32, rgba: Vec<u8> },
    Text(String),
}

/// How long a caller waits for the clipboard thread (an owner that never answers must not hang a copy or a paste).
const LIMIT: Duration = Duration::from_secs(2);
/// Total deadline for an INCR transfer so a trickling owner cannot stall the clipboard thread indefinitely.
const INCR_LIMIT: Duration = Duration::from_secs(10);
/// Hard cap on raw clipboard payloads (X11 property, INCR, wl-paste) so giant copies cannot exhaust RAM.
const MAX_CLIPBOARD_BYTES: usize = 128 * 1024 * 1024;
/// Hard cap on decoded image allocations via `image::Limits`.
const MAX_DECODE_ALLOC: u64 = 256 * 1024 * 1024;
/// Timeout for `wl-paste` invocations so a hung Wayland owner cannot freeze clipboard reads.
const WL_TIMEOUT: Duration = Duration::from_secs(5);

static SEQ: AtomicU32 = AtomicU32::new(0);
static HAS_FILES: AtomicBool = AtomicBool::new(false);
static CAN_PASTE: AtomicBool = AtomicBool::new(false);
static WORKER: OnceLock<Sender<Msg>> = OnceLock::new();

pub fn clear(_owner: isize) -> anyhow::Result<()> {
    call(|w| w.clear())?
}

/// Changes every time the clipboard's content changes, by us or by another program.
pub fn sequence() -> u32 {
    worker();
    SEQ.load(Ordering::SeqCst)
}

pub fn set_files(_owner: isize, paths: &[PathBuf], kind: Transfer) -> anyhow::Result<()> {
    // the real bytes go into the URIs, not the shown `\xNN` names (H2)
    let paths = crate::listing::real_paths(paths);
    call(move |w| w.set(Ours::Files(paths, kind)))?
}

pub fn has_files() -> bool {
    worker();
    HAS_FILES.load(Ordering::SeqCst)
}

/// Files, or a picture or text that Paste writes as a new file (as on Windows).
pub fn can_paste() -> bool {
    worker();
    CAN_PASTE.load(Ordering::SeqCst)
}

pub fn get_files(_owner: isize) -> anyhow::Result<Option<(Vec<PathBuf>, Transfer)>> {
    call(|w| w.get_files())
}

/// What a clipboard without files gives a folder: a picture first (PNG, JPEG, WebP, BMP), else plain text.
/// Image decoding runs on the caller's background thread rather than inside the single X11 `Worker` thread.
pub fn get_content(_owner: isize) -> anyhow::Result<Option<Content>> {
    match call(|w| w.content_source())? {
        ContentSource::OursPng(png) => Ok(Some(Content::Png(png))),
        ContentSource::Formats(formats) => {
            pick_content_checked(&formats, |f| {
                let fmt = f.to_string();
                match call(move |w| w.read_content_format(&fmt)) {
                    Ok(res) => res,
                    Err(_) => Err(ReadErr::TimedOut),
                }
            })
        }
    }
}

/// Whether the clipboard backend is connected to an X11 server (false on pure Wayland / headless).
pub fn uses_x11() -> bool {
    call(|w| w.x.is_some()).unwrap_or(false)
}

pub fn set_image(_owner: isize, _w: u32, _h: u32, _rgba: &[u8], png: &[u8]) -> anyhow::Result<()> {
    let png = png.to_vec();
    call(move |w| w.set(Ours::Png(png)))?
}

// ---------------------------------------------------------------------------------------------------------------------
// The formats
// ---------------------------------------------------------------------------------------------------------------------

const GNOME: &str = "x-special/gnome-copied-files";
const URI_LIST: &str = "text/uri-list";
const KDE_CUT: &str = "application/x-kde-cutselection";
const UTF8: &str = "UTF8_STRING";
const TEXT_PLAIN: &str = "text/plain;charset=utf-8";
const TEXT_PLAIN_BARE: &str = "text/plain";
const STRING: &str = "STRING";
const PNG: &str = "image/png";
const JPEG: &str = "image/jpeg";
const WEBP: &str = "image/webp";
const BMP: &str = "image/bmp";

/// `copy` or `cut`, then one `file://` URI per line, no newline at the end (what Nautilus writes and reads).
fn gnome_files(paths: &[PathBuf], kind: Transfer) -> String {
    let mut s = String::from(if kind == Transfer::Move { "cut" } else { "copy" });
    for p in paths {
        s.push('\n');
        s.push_str(&uris::uri(p));
    }
    s
}

/// The files and the operation of a `x-special/gnome-copied-files` block; `None` without any local file.
fn parse_gnome(data: &[u8]) -> Option<(Vec<PathBuf>, Transfer)> {
    let text = String::from_utf8_lossy(data);
    // (some writers end it with a NUL or a newline)
    let text = text.trim_matches(|c| c == '\0' || c == '\n' || c == '\r');
    let (head, rest) = text.split_once('\n').unwrap_or((text, ""));
    let kind = if head.trim() == "cut" { Transfer::Move } else { Transfer::Copy };
    let paths = uris::paths(rest);
    (!paths.is_empty()).then_some((paths, kind))
}

/// What we hold on the clipboard.
#[derive(Clone)]
enum Ours {
    Files(Vec<PathBuf>, Transfer),
    Png(Vec<u8>),
}

impl Ours {
    /// The formats we offer, best first.
    fn formats(&self) -> Vec<&'static str> {
        match self {
            Ours::Files(_, Transfer::Move) => vec![GNOME, URI_LIST, KDE_CUT, UTF8, TEXT_PLAIN, TEXT_PLAIN_BARE],
            Ours::Files(..) => vec![GNOME, URI_LIST, UTF8, TEXT_PLAIN, TEXT_PLAIN_BARE],
            Ours::Png(_) => vec![PNG],
        }
    }

    fn data(&self, format: &str) -> Option<Vec<u8>> {
        match self {
            Ours::Files(paths, kind) => match format {
                GNOME => Some(gnome_files(paths, *kind).into_bytes()),
                URI_LIST => Some(uris::uri_list(paths).into_bytes()),
                KDE_CUT if *kind == Transfer::Move => Some(b"1".to_vec()),
                UTF8 | TEXT_PLAIN | TEXT_PLAIN_BARE => {
                    use std::os::unix::ffi::OsStrExt;
                    Some(paths.iter().map(|p| p.as_os_str().as_bytes()).collect::<Vec<_>>().join(&b'\n'))
                }
                _ => None,
            },
            Ours::Png(png) if format == PNG => Some(png.clone()),
            Ours::Png(_) => None,
        }
    }
}

/// Files out of what another program offers: GNOME's list first (it says copy or cut), else a URI list, which is a cut
/// when KDE's marker says `1`.
fn pick_files(formats: &[&str], mut fetch: impl FnMut(&str) -> Option<Vec<u8>>) -> Option<(Vec<PathBuf>, Transfer)> {
    if formats.contains(&GNOME)
        && let Some(found) = fetch(GNOME).and_then(|d| parse_gnome(&d))
    {
        return Some(found);
    }
    if !formats.contains(&URI_LIST) {
        return None;
    }
    let paths = uris::paths(&String::from_utf8_lossy(&fetch(URI_LIST)?));
    if paths.is_empty() {
        return None;
    }
    let cut = formats.contains(&KDE_CUT) && fetch(KDE_CUT).is_some_and(|d| d.trim_ascii() == b"1");
    Some((paths, if cut { Transfer::Move } else { Transfer::Copy }))
}

/// Reads files together with a clipboard generation snapshot `(seq, owner)`. If the clipboard changes mid-read
/// (e.g. between `text/uri-list` and `application/x-kde-cutselection`), retries once so a newer cut marker is never
/// paired with older copied paths; if it still changes on the retry, falls back to Copy instead of risking a Move.
fn read_files_consistent<S, T: PartialEq>(
    state: &mut S,
    mut snapshot: impl FnMut(&S) -> T,
    mut read_once: impl FnMut(&mut S) -> Option<(Vec<PathBuf>, Transfer)>,
) -> Option<(Vec<PathBuf>, Transfer)> {
    for attempt in 0..2 {
        let before = snapshot(state);
        let result = read_once(state);
        if snapshot(state) == before {
            return result;
        }
        if attempt == 1 {
            return result.map(|(paths, _)| (paths, Transfer::Copy));
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ReadErr {
    TooLarge(usize),
    TimedOut,
}

impl std::fmt::Display for ReadErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadErr::TooLarge(max) => write!(f, "clipboard content exceeds {} MiB limit", max / (1024 * 1024)),
            ReadErr::TimedOut => write!(f, "timed out reading from clipboard"),
        }
    }
}

enum DecodeErr {
    Limit(anyhow::Error),
    Invalid(anyhow::Error),
}

fn decode_image_limited(data: &[u8], expected: image::ImageFormat) -> Result<image::DynamicImage, DecodeErr> {
    decode_image_with_limits(data, expected, MAX_CLIPBOARD_BYTES, MAX_DECODE_ALLOC)
}

fn decode_image_with_limits(
    data: &[u8],
    expected: image::ImageFormat,
    max_bytes: usize,
    max_alloc: u64,
) -> Result<image::DynamicImage, DecodeErr> {
    if data.len() > max_bytes {
        return Err(DecodeErr::Limit(anyhow::anyhow!(
            "clipboard image exceeds {} MiB limit",
            max_bytes / (1024 * 1024)
        )));
    }
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(data), expected);
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(max_alloc);
    reader.limits(limits);
    reader.decode().map_err(|e| match e {
        image::ImageError::Limits(le) => DecodeErr::Limit(anyhow::anyhow!("clipboard image exceeds memory limit: {le}")),
        other => DecodeErr::Invalid(anyhow::Error::new(other)),
    })
}

/// Decodes clipboard text: truncates at the first NUL byte (as on Windows), decodes X11 `STRING` as ISO-8859-1
/// (Latin-1 per ICCCM) and UTF-8 targets as UTF-8, and rejects empty or whitespace-only text.
fn decode_text(format: &str, data: &[u8]) -> Option<String> {
    let raw = match data.iter().position(|&b| b == 0) {
        Some(i) => &data[..i],
        None => data,
    };
    let text = if format == STRING {
        raw.iter().map(|&b| char::from(b)).collect::<String>()
    } else {
        String::from_utf8_lossy(raw).into_owned()
    };
    (!text.trim().is_empty()).then_some(text)
}

/// Picks a picture first (validated PNG or another image MIME type decoded to RGBA with memory limits), and plain text
/// only when no valid picture is offered (so copying an image with alt-text/URL from a browser pastes the image, not a .txt).
fn pick_content_checked(
    formats: &[&str],
    mut fetch: impl FnMut(&str) -> Result<Option<Vec<u8>>, ReadErr>,
) -> anyhow::Result<Option<Content>> {
    let mut limit_err: Option<anyhow::Error> = None;
    if formats.contains(&PNG) {
        match fetch(PNG) {
            Ok(Some(d)) if !d.is_empty() => match decode_image_limited(&d, image::ImageFormat::Png) {
                Ok(_) => return Ok(Some(Content::Png(d))),
                Err(DecodeErr::Limit(e)) => {
                    log::warn!("clipboard: PNG exceeds limit: {e:#}");
                    limit_err = Some(e);
                }
                Err(DecodeErr::Invalid(e)) => {
                    log::warn!("clipboard: ignoring corrupt PNG: {e:#}");
                }
            },
            Err(e) => {
                log::warn!("clipboard: PNG read failed: {e}");
                limit_err = Some(anyhow::anyhow!("{e}"));
            }
            _ => {}
        }
    }
    for (mime, fmt) in [(JPEG, image::ImageFormat::Jpeg), (WEBP, image::ImageFormat::WebP), (BMP, image::ImageFormat::Bmp)] {
        if formats.contains(&mime) {
            match fetch(mime) {
                Ok(Some(d)) if !d.is_empty() => match decode_image_limited(&d, fmt) {
                    Ok(img) => {
                        let rgba = img.into_rgba8();
                        return Ok(Some(Content::Rgba { w: rgba.width(), h: rgba.height(), rgba: rgba.into_raw() }));
                    }
                    Err(DecodeErr::Limit(e)) => {
                        log::warn!("clipboard: {mime} exceeds limit: {e:#}");
                        limit_err = Some(e);
                    }
                    Err(DecodeErr::Invalid(e)) => {
                        log::warn!("clipboard: ignoring corrupt {mime}: {e:#}");
                    }
                },
                Err(e) => {
                    log::warn!("clipboard: {mime} read failed: {e}");
                    limit_err = Some(anyhow::anyhow!("{e}"));
                }
                _ => {}
            }
        }
    }
    for f in [UTF8, TEXT_PLAIN, TEXT_PLAIN_BARE, STRING] {
        if formats.contains(&f) {
            match fetch(f) {
                Ok(Some(d)) => {
                    if let Some(text) = decode_text(f, &d) {
                        return Ok(Some(Content::Text(text)));
                    }
                }
                Err(e) => {
                    log::warn!("clipboard: {f} read failed: {e}");
                    limit_err = Some(anyhow::anyhow!("{e}"));
                }
                _ => {}
            }
        }
    }
    if let Some(err) = limit_err {
        return Err(err);
    }
    Ok(None)
}

#[cfg(test)]
fn pick_content(formats: &[&str], mut fetch: impl FnMut(&str) -> Option<Vec<u8>>) -> Option<Content> {
    pick_content_checked(formats, |f| Ok(fetch(f))).ok().flatten()
}

/// The cache the cheap calls read.
fn publish(formats: &[&str]) {
    let files = formats.contains(&GNOME) || formats.contains(&URI_LIST);
    HAS_FILES.store(files, Ordering::SeqCst);
    CAN_PASTE.store(
        files || [PNG, JPEG, WEBP, BMP, UTF8, TEXT_PLAIN, TEXT_PLAIN_BARE, STRING].iter().any(|f| formats.contains(f)),
        Ordering::SeqCst,
    );
}

// ---------------------------------------------------------------------------------------------------------------------
// The thread
// ---------------------------------------------------------------------------------------------------------------------

struct Job {
    /// `None`: runs however late it gets (state changes that must not be lost, unlike an answer nobody waits for).
    deadline: Option<Instant>,
    run: Box<dyn FnOnce(&mut Worker) + Send>,
}

impl Job {
    fn new(deadline: Instant, f: impl FnOnce(&mut Worker) + Send + 'static) -> Self {
        Self { deadline: Some(deadline), run: Box::new(f) }
    }

    /// A job that never expires.
    fn always(f: impl FnOnce(&mut Worker) + Send + 'static) -> Self {
        Self { deadline: None, run: Box::new(f) }
    }

    /// Runs the job only if its caller has not already timed out waiting for it.
    fn run_if_fresh(self, w: &mut Worker) {
        if self.deadline.is_none_or(|d| Instant::now() < d) {
            (self.run)(w);
        }
    }
}

enum ContentSource {
    OursPng(Vec<u8>),
    Formats(Vec<&'static str>),
}

/// The formats we know among what another program offers.
enum Msg {
    Job(Job),
    Event(Event),
}

/// The clipboard thread, started by the first call of this module (so it watches other programs' copies from then on).
fn worker() -> &'static Sender<Msg> {
    WORKER.get_or_init(|| {
        let (tx, rx) = mpsc::channel();
        let events = tx.clone();
        std::thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || Worker::run(events, rx))
            .expect("clipboard thread");
        tx
    })
}

/// Runs `f` on the clipboard thread and waits for it, at most `LIMIT`.
fn call<R: Send + 'static>(f: impl FnOnce(&mut Worker) -> R + Send + 'static) -> anyhow::Result<R> {
    let (tx, rx) = mpsc::channel();
    let deadline = Instant::now() + LIMIT;
    worker()
        .send(Msg::Job(Job::new(deadline, move |w| {
            let _ = tx.send(f(w));
        })))
        .map_err(|_| anyhow::anyhow!("clipboard thread is gone"))?;
    rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| anyhow::anyhow!("the clipboard did not answer"))
}

fn bump() {
    SEQ.fetch_add(1, Ordering::SeqCst);
}

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        CLIPBOARD,
        TARGETS,
        MULTIPLE,
        TIMESTAMP,
        INCR,
        ATOM_PAIR,
        UTF8_STRING,
        GNOME_FILES: b"x-special/gnome-copied-files",
        URI_LIST: b"text/uri-list",
        KDE_CUT: b"application/x-kde-cutselection",
        TEXT_PLAIN: b"text/plain;charset=utf-8",
        TEXT_PLAIN_BARE: b"text/plain",
        IMAGE_PNG: b"image/png",
        IMAGE_JPEG: b"image/jpeg",
        IMAGE_WEBP: b"image/webp",
        IMAGE_BMP: b"image/bmp",
        RF_CLIP: b"_RUSTYFILES_CLIPBOARD",
        RF_TIME: b"_RUSTYFILES_TIME",
    }
}

struct X {
    conn: Arc<RustConnection>,
    win: Window,
    atoms: Atoms,
    /// The time of our last SetSelectionOwner (taking or letting go): XFixes tells us of our own change too, and that one
    /// must not count again (`sequence` went up when we made it).
    our_change: Timestamp,
    /// When we took the selection (TIMESTAMP's answer).
    owned_since: Timestamp,
}

struct Worker {
    rx: Receiver<Msg>,
    /// Jobs that came in while the thread waited on another program; they run after it.
    later: Vec<Job>,
    x: Option<X>,
    ours: Option<Ours>,
    /// Another program took the clipboard: the cache is read again once the current job is done.
    stale: bool,
}

impl Worker {
    fn run(events: Sender<Msg>, rx: Receiver<Msg>) {
        let events_for_wl = events.clone();
        let x = if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            None
        } else {
            X::connect(events).map_err(|e| log::warn!("clipboard: no X11 ({e:#}), the clipboard stays inside the program")).ok()
        };
        if x.is_none() {
            wl::watch(events_for_wl);
        }
        let mut w = Worker { rx, later: Vec::new(), x, ours: None, stale: true };
        loop {
            if w.stale {
                w.stale = false;
                w.refresh();
            }
            if let Some(job) = (!w.later.is_empty()).then(|| w.later.remove(0)) {
                job.run_if_fresh(&mut w);
                continue;
            }
            match w.rx.recv() {
                Ok(Msg::Job(job)) => job.run_if_fresh(&mut w),
                Ok(Msg::Event(e)) => w.handle(e),
                Err(_) => return,
            }
        }
    }

    /// Waits for an event `want` picks, handling everything else meanwhile (we keep answering other programs while we wait).
    fn wait(&mut self, limit: Duration, mut want: impl FnMut(&X, &Event) -> bool) -> Option<Event> {
        let x = self.x.as_ref()?;
        let _ = x.conn.flush();
        let end = Instant::now() + limit;
        loop {
            match self.rx.recv_timeout(end.checked_duration_since(Instant::now())?) {
                Ok(Msg::Job(job)) => self.later.push(job),
                Ok(Msg::Event(e)) => {
                    if want(self.x.as_ref()?, &e) {
                        return Some(e);
                    }
                    self.handle(e);
                }
                Err(_) => return None,
            }
        }
    }

    fn handle(&mut self, e: Event) {
        let Some(x) = self.x.as_mut() else { return };
        match e {
            Event::SelectionRequest(req) => {
                if let Some(ours) = &self.ours {
                    x.answer(&req, ours);
                } else {
                    x.refuse(&req);
                }
            }
            Event::SelectionClear(c) if c.selection == x.atoms.CLIPBOARD => self.ours = None,
            Event::XfixesSelectionNotify(n) if n.selection == x.atoms.CLIPBOARD => {
                if n.selection_timestamp == x.our_change && (n.owner == x.win || n.owner == NONE) {
                    return;
                }
                if n.owner != x.win {
                    self.ours = None;
                }
                bump();
                self.stale = true;
            }
            _ => {}
        }
    }

    /// The server's time, which selections must be set with (ICCCM): an empty append to a property of our window comes
    /// back as a PropertyNotify that carries it.
    fn now(&mut self) -> anyhow::Result<Timestamp> {
        let x = self.x.as_ref().ok_or_else(|| anyhow::anyhow!("no X11"))?;
        let (win, a) = (x.win, x.atoms.RF_TIME);
        x.conn.change_property8(PropMode::APPEND, win, a, AtomEnum::STRING, &[])?;
        match self.wait(LIMIT, |_, e| matches!(e, Event::PropertyNotify(p) if p.window == win && p.atom == a)) {
            Some(Event::PropertyNotify(p)) => Ok(p.time),
            _ => anyhow::bail!("the X server did not answer"),
        }
    }

    fn set(&mut self, ours: Ours) -> anyhow::Result<()> {
        if self.x.is_some() {
            let t = self.now()?;
            let x = self.x.as_mut().unwrap();
            x.our_change = t;
            x.conn.set_selection_owner(x.win, x.atoms.CLIPBOARD, t)?;
            anyhow::ensure!(x.conn.get_selection_owner(x.atoms.CLIPBOARD)?.reply()?.owner == x.win, "could not take the clipboard");
            x.owned_since = t;
        } else {
            wl::set(&ours)?;
        }
        publish(&ours.formats());
        self.ours = Some(ours);
        bump();
        Ok(())
    }

    fn clear(&mut self) -> anyhow::Result<()> {
        self.ours = None;
        if self.x.is_some() {
            let t = self.now()?;
            let x = self.x.as_mut().unwrap();
            x.our_change = t;
            x.conn.set_selection_owner(NONE, x.atoms.CLIPBOARD, t)?;
            x.conn.flush()?;
        } else {
            wl::clear();
        }
        publish(&[]);
        bump();
        Ok(())
    }

    /// Reads what the clipboard offers again, for the cheap calls.
    fn refresh(&mut self) {
        let formats = match &self.ours {
            Some(ours) => ours.formats(),
            None if self.x.is_some() => self.formats(Duration::from_millis(500)),
            None => wl::formats().unwrap_or_default(),
        };
        publish(&formats);
    }

    fn clipboard_snapshot(&self) -> (u32, Option<Window>) {
        let owner = self
            .x
            .as_ref()
            .and_then(|x| x.conn.get_selection_owner(x.atoms.CLIPBOARD).ok()?.reply().ok())
            .map(|r| r.owner);
        (SEQ.load(Ordering::SeqCst), owner)
    }

    fn get_files(&mut self) -> Option<(Vec<PathBuf>, Transfer)> {
        if self.x.is_none() {
            // (through gpui's clipboard our own content is ours until another program copies: reading it back through
            // the pipe would wait on the UI thread, which may be the one waiting here)
            if self.ours.is_some() && wl::bridged() && !wl::ours_stale() {
                return self.ours_files();
            }
            return self.get_files_no_x(wl::formats(), wl::read);
        }
        if self.ours.is_some() {
            return self.ours_files();
        }
        read_files_consistent(self, Worker::clipboard_snapshot, |w| {
            if w.ours.is_some() {
                return w.ours_files();
            }
            let formats = w.formats(LIMIT);
            pick_files(&formats, |f| w.read(f))
        })
    }

    fn get_files_no_x(&self, formats: Option<Vec<&'static str>>, read: impl FnMut(&str) -> Option<Vec<u8>>) -> Option<(Vec<PathBuf>, Transfer)> {
        formats.map_or_else(|| self.ours_files(), |f| pick_files(&f, read))
    }

    fn ours_files(&self) -> Option<(Vec<PathBuf>, Transfer)> {
        match &self.ours {
            Some(Ours::Files(paths, kind)) => Some((paths.clone(), *kind)),
            _ => None,
        }
    }

    fn content_source(&mut self) -> ContentSource {
        let ours_png = |w: &Self| match &w.ours {
            Some(Ours::Png(png)) => ContentSource::OursPng(png.clone()),
            _ => ContentSource::Formats(Vec::new()),
        };
        if self.x.is_none() {
            if self.ours.is_some() && wl::bridged() && !wl::ours_stale() {
                return ours_png(self);
            }
            return match wl::formats() {
                Some(f) => ContentSource::Formats(f),
                None => ours_png(self),
            };
        }
        if self.ours.is_some() {
            return ours_png(self);
        }
        ContentSource::Formats(self.formats(LIMIT))
    }

    fn read_content_format(&mut self, format: &str) -> Result<Option<Vec<u8>>, ReadErr> {
        if self.x.is_none() {
            return wl::read_checked(format);
        }
        let Some(atom) = self.x.as_ref().and_then(|x| x.known().into_iter().find(|(f, _)| *f == format)).map(|(_, a)| a) else {
            return Ok(None);
        };
        self.convert_with_limits(atom, LIMIT, INCR_LIMIT, MAX_CLIPBOARD_BYTES).map(|opt| opt.map(|(_, d)| d))
    }

    /// The formats another program's clipboard offers that we know (its TARGETS).
    fn formats(&mut self, limit: Duration) -> Vec<&'static str> {
        let Some(targets) = self.x.as_ref().map(|x| x.atoms.TARGETS) else { return Vec::new() };
        let Some((_, data)) = self.convert(targets, limit) else { return Vec::new() };
        let x = self.x.as_ref().unwrap();
        let atoms: Vec<Atom> = data.chunks_exact(4).map(|c| u32::from_ne_bytes(c.try_into().unwrap())).collect();
        x.known().into_iter().filter(|(_, a)| atoms.contains(a)).map(|(f, _)| f).collect()
    }

    fn read(&mut self, format: &str) -> Option<Vec<u8>> {
        let atom = self.x.as_ref()?.known().into_iter().find(|(f, _)| *f == format)?.1;
        self.convert(atom, LIMIT).map(|(_, d)| d)
    }

    /// Asks the clipboard's owner for `target` and reads the answer, in pieces (INCR) when it is large.
    fn convert(&mut self, target: Atom, limit: Duration) -> Option<(Atom, Vec<u8>)> {
        self.convert_with_limits(target, limit, INCR_LIMIT, MAX_CLIPBOARD_BYTES).ok().flatten()
    }

    #[cfg(test)]
    fn convert_with_incr_limit(&mut self, target: Atom, limit: Duration, incr_limit: Duration) -> Option<(Atom, Vec<u8>)> {
        self.convert_with_limits(target, limit, incr_limit, MAX_CLIPBOARD_BYTES).ok().flatten()
    }

    fn convert_with_limits(
        &mut self,
        target: Atom,
        limit: Duration,
        incr_limit: Duration,
        max_bytes: usize,
    ) -> Result<Option<(Atom, Vec<u8>)>, ReadErr> {
        let Some(x) = self.x.as_ref() else { return Ok(None) };
        let (conn, win, prop) = (x.conn.clone(), x.win, x.atoms.RF_CLIP);
        let (clipboard, incr) = (x.atoms.CLIPBOARD, x.atoms.INCR);
        if conn.delete_property(win, prop).is_err() || conn.convert_selection(win, clipboard, target, prop, CURRENT_TIME).is_err() {
            return Ok(None);
        }
        let Some(Event::SelectionNotify(n)) = self.wait(limit, |_, e| {
            matches!(e, Event::SelectionNotify(n) if n.requestor == win && n.selection == clipboard && n.target == target)
        })
        else {
            return Err(ReadErr::TimedOut);
        };
        if n.property == NONE {
            return Ok(None);
        }
        let Ok(cookie) = conn.get_property(true, win, prop, AtomEnum::ANY, 0, u32::MAX / 4) else { return Ok(None) };
        let Ok(reply) = cookie.reply() else { return Ok(None) };
        if reply.type_ != incr {
            if reply.value.len() > max_bytes {
                log::warn!("clipboard X11 transfer exceeded {} bytes limit", max_bytes);
                return Err(ReadErr::TooLarge(max_bytes));
            }
            return Ok(Some((reply.type_, reply.value)));
        }
        // INCR: the owner writes the data in pieces, each after we delete the last one, and ends with an empty one.
        // Bound the whole transfer by `incr_limit` and `max_bytes` so a trickling or huge owner cannot stall or OOM us.
        let _ = conn.flush();
        let incr_end = Instant::now() + incr_limit;
        let mut data = Vec::new();
        loop {
            let Some(left) = incr_end.checked_duration_since(Instant::now()) else {
                return Err(ReadErr::TimedOut);
            };
            if self.wait(left.min(limit), |_, e| matches!(e, Event::PropertyNotify(p) if p.window == win && p.atom == prop && p.state == Property::NEW_VALUE)).is_none() {
                return Err(ReadErr::TimedOut);
            }
            let Ok(cookie) = conn.get_property(true, win, prop, AtomEnum::ANY, 0, u32::MAX / 4) else { return Ok(None) };
            let Ok(part) = cookie.reply() else { return Ok(None) };
            if part.value.is_empty() {
                return Ok(Some((part.type_, data)));
            }
            if data.len().saturating_add(part.value.len()) > max_bytes {
                log::warn!("clipboard X11 INCR transfer exceeded {} bytes limit", max_bytes);
                let _ = conn.delete_property(win, prop);
                let _ = conn.flush();
                return Err(ReadErr::TooLarge(max_bytes));
            }
            data.extend_from_slice(&part.value);
            let _ = conn.flush();
        }
    }
}

impl X {
    fn connect(events: Sender<Msg>) -> anyhow::Result<X> {
        let (conn, screen) = x11rb::connect(None)?;
        let conn = Arc::new(conn);
        let root = conn.setup().roots[screen].root;
        let atoms = Atoms::new(&*conn)?.reply()?;
        let win = conn.generate_id()?;
        conn.create_window(0, win, root, -1, -1, 1, 1, 0, WindowClass::INPUT_OUTPUT, 0,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE))?;
        conn.xfixes_query_version(5, 0)?.reply()?;
        conn.xfixes_select_selection_input(win, atoms.CLIPBOARD,
            SelectionEventMask::SET_SELECTION_OWNER | SelectionEventMask::SELECTION_WINDOW_DESTROY | SelectionEventMask::SELECTION_CLIENT_CLOSE)?;
        conn.flush()?;
        // Events come in on their own thread so the clipboard thread can wait on one channel for both jobs and events.
        let reader = conn.clone();
        std::thread::Builder::new().name("clipboard-x11".into()).spawn(move || {
            while let Ok(e) = reader.wait_for_event() {
                if events.send(Msg::Event(e)).is_err() {
                    return;
                }
            }
        })?;
        Ok(X { conn, win, atoms, our_change: CURRENT_TIME, owned_since: CURRENT_TIME })
    }

    fn known(&self) -> [(&'static str, Atom); 11] {
        let a = &self.atoms;
        [
            (GNOME, a.GNOME_FILES),
            (URI_LIST, a.URI_LIST),
            (KDE_CUT, a.KDE_CUT),
            (UTF8, a.UTF8_STRING),
            (TEXT_PLAIN, a.TEXT_PLAIN),
            (TEXT_PLAIN_BARE, a.TEXT_PLAIN_BARE),
            (STRING, AtomEnum::STRING.into()),
            (PNG, a.IMAGE_PNG),
            (JPEG, a.IMAGE_JPEG),
            (WEBP, a.IMAGE_WEBP),
            (BMP, a.IMAGE_BMP),
        ]
    }

    fn answer(&self, req: &SelectionRequestEvent, ours: &Ours) {
        // (an old client that names no property wants the answer in the one named like the target)
        let prop = if req.property == NONE { req.target } else { req.property };
        let ok = if req.target == self.atoms.MULTIPLE {
            self.multiple(req.requestor, prop, ours)
        } else {
            self.write(req.requestor, prop, req.target, ours)
        };
        self.notify(req, if ok { prop } else { NONE });
    }

    fn refuse(&self, req: &SelectionRequestEvent) {
        self.notify(req, NONE);
    }

    fn notify(&self, req: &SelectionRequestEvent, property: Atom) {
        let ev = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: req.time,
            requestor: req.requestor,
            selection: req.selection,
            target: req.target,
            property,
        };
        let _ = self.conn.send_event(false, req.requestor, EventMask::NO_EVENT, ev);
        let _ = self.conn.flush();
    }

    /// Writes `target` of what we hold into `prop` of the requestor's window; false when we do not have it.
    fn write(&self, requestor: Window, prop: Atom, target: Atom, ours: &Ours) -> bool {
        let a = &self.atoms;
        let c = &self.conn;
        if target == a.TARGETS {
            let mut list = vec![a.TARGETS, a.MULTIPLE, a.TIMESTAMP];
            list.extend(self.known().into_iter().filter(|(f, _)| ours.formats().contains(f)).map(|(_, t)| t));
            return c.change_property32(PropMode::REPLACE, requestor, prop, AtomEnum::ATOM, &list).is_ok();
        }
        if target == a.TIMESTAMP {
            return c.change_property32(PropMode::REPLACE, requestor, prop, AtomEnum::INTEGER, &[self.owned_since]).is_ok();
        }
        let Some((format, _)) = self.known().into_iter().find(|(_, t)| *t == target) else { return false };
        let Some(data) = ours.data(format) else { return false };
        // ponytail: no INCR when we send: data larger than one request (16 MiB with BIG-REQUESTS, a huge PNG) is refused.
        // Add the PropertyNotify-driven sending if pictures that big must be pasted elsewhere.
        if data.len() + 64 > c.maximum_request_bytes() {
            return false;
        }
        // (the type is the target itself, as GTK and Qt write it; UTF8_STRING is its own type too)
        c.change_property8(PropMode::REPLACE, requestor, prop, target, &data).is_ok()
    }

    /// MULTIPLE: the requestor's property holds pairs of (target, property); each is written, and a pair we cannot give
    /// gets its property set to None, as ICCCM asks.
    fn multiple(&self, requestor: Window, prop: Atom, ours: &Ours) -> bool {
        let Some(reply) = self.conn.get_property(false, requestor, prop, self.atoms.ATOM_PAIR, 0, u32::MAX / 4).ok().and_then(|c| c.reply().ok()) else { return false };
        let Some(pairs) = reply.value32() else { return false };
        let mut pairs: Vec<u32> = pairs.collect();
        for pair in pairs.chunks_exact_mut(2) {
            if pair[0] == self.atoms.MULTIPLE || !self.write(requestor, pair[1], pair[0], ours) {
                pair[1] = NONE;
            }
        }
        self.conn.change_property32(PropMode::REPLACE, requestor, prop, self.atoms.ATOM_PAIR, &pairs).is_ok()
    }
}

/// Wayland, or no X server. When gpui runs on Wayland, its own `wl_data_device` carries the clipboard
/// (`gpui_linux::wayland_bridge`): we offer every type we offer on X11, read another program's content through the
/// offer's pipe, and hear of every change (the compositor tells the focused window, so a copy made in another program
/// shows when rustyfiles gets the focus back). Otherwise (gpui on XWayland, a compositor without a data device) the
/// clipboard lives in this process and `wl-copy` / `wl-paste` (wl-clipboard), when installed, carry it to and from
/// other programs; then `sequence` only moves with our own changes and `wl-copy` offers one type per call (a copy goes
/// out as `text/uri-list`, a cut as GNOME's list).
mod wl {
    use super::*;
    use gpui_linux::wayland_bridge as bridge;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::process::{Command, ExitStatus, Stdio};

    /// Whether gpui's own Wayland clipboard is in use.
    pub(super) fn bridged() -> bool {
        bridge::selection_mime_types().is_some()
    }

    /// The type that marks a clipboard as ours (another instance of the program has another number).
    pub(super) fn marker() -> &'static str {
        static MARKER: OnceLock<String> = OnceLock::new();
        MARKER.get_or_init(|| format!("application/x-rustyfiles-owner-{}", std::process::id()))
    }

    /// The types we know among `offered`, in our order.
    pub(super) fn known(offered: &[String]) -> Vec<&'static str> {
        [GNOME, URI_LIST, KDE_CUT, UTF8, TEXT_PLAIN, TEXT_PLAIN_BARE, STRING, PNG, JPEG, WEBP, BMP]
            .into_iter()
            .filter(|f| offered.iter().any(|o| o == f))
            .collect()
    }

    /// Every type of `ours` with its bytes, and the marker.
    pub(super) fn offers(ours: &Ours) -> Vec<(String, Vec<u8>)> {
        let mut out: Vec<(String, Vec<u8>)> =
            ours.formats().into_iter().filter_map(|f| Some((f.to_string(), ours.data(f)?))).collect();
        out.push((marker().to_string(), Vec::new()));
        out
    }

    /// Set when another program took the clipboard after us; cleared by our next copy.
    static OURS_STALE: AtomicBool = AtomicBool::new(false);
    /// Until when the next empty selection is the echo of our own `clear`.
    static OWN_CLEAR: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);

    pub(super) fn ours_stale() -> bool {
        OURS_STALE.load(Ordering::SeqCst)
    }

    /// Whether an empty selection arriving at `now` is the echo of our own clear (consumes the expectation).
    pub(super) fn swallow_own_clear(slot: &mut Option<Instant>, now: Instant) -> bool {
        slot.take().is_some_and(|until| now < until)
    }

    /// Hears of every change of the clipboard (on gpui's thread: only atomics and a message to the clipboard thread).
    pub(super) fn watch(events: Sender<Msg>) {
        let events = std::sync::Mutex::new(events);
        bridge::on_selection_change(move |types| {
            if types.iter().any(|t| t == marker()) {
                return;
            }
            // the empty selection that our own `clear` causes was already counted by it (as `our_change` on X11)
            if types.is_empty() && swallow_own_clear(&mut OWN_CLEAR.lock().unwrap_or_else(|e| e.into_inner()), Instant::now()) {
                return;
            }
            // from here on what we hold is not the clipboard any more, even before the clipboard thread hears of it
            OURS_STALE.store(true, Ordering::SeqCst);
            publish(&known(types));
            bump();
            if let Ok(tx) = events.lock() {
                // never expires: a late `ours = None` would keep serving files another program has already replaced
                let _ = tx.send(Msg::Job(Job::always(|w| w.ours = None)));
            }
        });
    }

    /// Reads a pipe to its end, at most `max_bytes`, giving up after `timeout` (an owner that never writes or never closes).
    pub(super) fn read_pipe(fd: OwnedFd, timeout: Duration, max_bytes: usize) -> Result<Vec<u8>, ReadErr> {
        let deadline = Instant::now() + timeout;
        let mut file = std::fs::File::from(fd);
        let mut out = Vec::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(ReadErr::TimedOut);
            }
            let mut pfd = libc::pollfd { fd: file.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            let ms = left.as_millis().min(i32::MAX as u128) as i32;
            match unsafe { libc::poll(&mut pfd, 1, ms.max(1)) } {
                0 => return Err(ReadErr::TimedOut),
                n if n < 0 => {
                    if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Ok(out);
                }
                _ => {}
            }
            match file.read(&mut buf) {
                Ok(0) => return Ok(out),
                Ok(n) => {
                    if out.len().saturating_add(n) > max_bytes {
                        return Err(ReadErr::TooLarge(max_bytes));
                    }
                    out.extend_from_slice(&buf[..n]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return Ok(out),
            }
        }
    }

    fn read_capped<R: Read>(mut r: R, max_bytes: usize) -> Result<Vec<u8>, ReadErr> {
        let mut out = Vec::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            match r.read(&mut buf) {
                Ok(0) => return Ok(out),
                Ok(n) => {
                    if out.len().saturating_add(n) > max_bytes {
                        return Err(ReadErr::TooLarge(max_bytes));
                    }
                    out.extend_from_slice(&buf[..n]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return Ok(out),
            }
        }
    }

    pub(super) fn run_with_limits(
        cmd: &mut Command,
        timeout: Duration,
        max_bytes: usize,
        capture_stderr: bool,
    ) -> Result<Option<(Vec<u8>, Vec<u8>, ExitStatus)>, ReadErr> {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(if capture_stderr { Stdio::piped() } else { Stdio::null() });
        let Ok(mut child) = cmd.spawn() else { return Ok(None) };
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take();

        let (tx, rx) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            let out = read_capped(stdout, max_bytes);
            let err = stderr.map(|s| read_capped(s, 4096).unwrap_or_default()).unwrap_or_default();
            let _ = tx.send((out, err));
        });

        let deadline = Instant::now() + timeout;
        let (out_res, err_bytes) = match rx.recv_timeout(timeout) {
            Ok(pair) => pair,
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(ReadErr::TimedOut);
            }
        };

        let out_bytes = match out_res {
            Ok(b) => b,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(e);
            }
        };

        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = reader.join();
                        return Err(ReadErr::TimedOut);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return Ok(None);
                }
            }
        };
        let _ = reader.join();
        Ok(Some((out_bytes, err_bytes, status)))
    }

    fn run(cmd: &mut Command) -> Result<Option<Vec<u8>>, ReadErr> {
        match run_with_limits(cmd, WL_TIMEOUT, MAX_CLIPBOARD_BYTES, false)? {
            Some((out, _, status)) if status.success() => Ok(Some(out)),
            _ => Ok(None),
        }
    }

    /// wl-copy forks a child that keeps serving the clipboard: with its output left open, waiting for that output would
    /// wait until another program copies, so only its exit is waited for.
    fn copy(args: &[&str], input: &[u8]) {
        let Ok(mut child) = Command::new("wl-copy").args(args).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() else { return };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(input);
        }
        let _ = child.wait();
    }

    pub(super) fn set(ours: &Ours) -> anyhow::Result<()> {
        if bridge::available() {
            // no `wl-copy` after a refusal: the request may still be applied late, and two owners would race
            anyhow::ensure!(bridge::set_selection(offers(ours), LIMIT / 2), "the compositor did not take the clipboard");
            OURS_STALE.store(false, Ordering::SeqCst);
            return Ok(());
        }
        if !crate::on_path("wl-copy") {
            return Ok(());
        }
        let format = match ours {
            Ours::Files(_, Transfer::Move) => GNOME,
            Ours::Files(..) => URI_LIST,
            Ours::Png(_) => PNG,
        };
        if let Some(data) = ours.data(format) {
            copy(&["--type", format], &data);
        }
        Ok(())
    }

    pub(super) fn clear() {
        if bridge::available() {
            *OWN_CLEAR.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now() + LIMIT / 2);
            if !bridge::set_selection(Vec::new(), LIMIT / 2) {
                *OWN_CLEAR.lock().unwrap_or_else(|e| e.into_inner()) = None;
            }
            return;
        }
        if crate::on_path("wl-copy") {
            copy(&["--clear"], &[]);
        }
    }

    /// The formats we know among what the clipboard offers:
    /// - `Some(vec)` when the Wayland clipboard answered (including `Some(vec![])` when the clipboard is empty),
    /// - `None` when `wl-paste` is missing or cannot reach a compositor (fall back to in-memory `self.ours`).
    pub(super) fn formats() -> Option<Vec<&'static str>> {
        if let Some(types) = bridge::selection_mime_types() {
            return Some(known(&types));
        }
        if !crate::on_path("wl-paste") {
            return None;
        }
        let mut cmd = Command::new("wl-paste");
        cmd.arg("--list-types");
        formats_from(&mut cmd)
    }

    pub(super) fn formats_from(cmd: &mut Command) -> Option<Vec<&'static str>> {
        let (out, err, status) = run_with_limits(cmd, WL_TIMEOUT, 1024 * 1024, true).ok()??;
        if !status.success() {
            let err_text = String::from_utf8_lossy(&err).to_ascii_lowercase();
            // wl-paste exits 1 with "Nothing is copied" / "No selection" when the compositor is reachable
            // and the clipboard is genuinely empty: return Some([]) so stale in-memory `self.ours` is not returned.
            if err_text.contains("nothing is copied") || err_text.contains("no selection") {
                return Some(Vec::new());
            }
            return None;
        }
        let list = String::from_utf8_lossy(&out);
        let offered: Vec<&str> = list.lines().map(str::trim).collect();
        Some([GNOME, URI_LIST, KDE_CUT, UTF8, TEXT_PLAIN, TEXT_PLAIN_BARE, STRING, PNG, JPEG, WEBP, BMP]
            .into_iter()
            .filter(|f| offered.contains(f))
            .collect())
    }

    pub(super) fn read(format: &str) -> Option<Vec<u8>> {
        read_checked(format).ok().flatten()
    }

    pub(super) fn read_checked(format: &str) -> Result<Option<Vec<u8>>, ReadErr> {
        if bridge::selection_mime_types().is_some() {
            return match bridge::receive_selection(format) {
                Some(fd) => read_pipe(fd, WL_TIMEOUT, MAX_CLIPBOARD_BYTES).map(Some),
                None => Ok(None),
            };
        }
        run(Command::new("wl-paste").args(["--no-newline", "--type", format]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn odd_paths() -> Vec<PathBuf> {
        vec![PathBuf::from("/home/me/a b.txt"), PathBuf::from("/tmp/ñandú #1%.png"), PathBuf::from("/tmp/日本")]
    }

    #[test]
    fn gnome_files_go_out_and_come_back() {
        let files = odd_paths();
        let copy = gnome_files(&files, Transfer::Copy);
        assert!(copy.starts_with("copy\nfile:///home/me/a%20b.txt\nfile:///tmp/"), "{copy}");
        assert!(!copy.ends_with('\n'));
        assert_eq!(parse_gnome(copy.as_bytes()), Some((files.clone(), Transfer::Copy)));
        let cut = gnome_files(&files, Transfer::Move);
        assert!(cut.starts_with("cut\n"));
        assert_eq!(parse_gnome(cut.as_bytes()), Some((files.clone(), Transfer::Move)));
        // what other writers add at the end is read the same
        assert_eq!(parse_gnome(format!("{cut}\n\0").as_bytes()), Some((files, Transfer::Move)));
        assert_eq!(parse_gnome(b"copy\n"), None);
        assert_eq!(parse_gnome(b"copy\nhttp://example.com/"), None);
    }

    #[test]
    fn files_are_picked_from_gnome_first_then_a_uri_list_with_kde_cut() {
        let files = odd_paths();
        let ours = Ours::Files(files.clone(), Transfer::Move);
        let all = ours.formats();
        assert_eq!(pick_files(&all, |f| ours.data(f)), Some((files.clone(), Transfer::Move)));
        assert_eq!(pick_files(&[URI_LIST, KDE_CUT], |f| ours.data(f)), Some((files.clone(), Transfer::Move)));
        assert_eq!(pick_files(&[URI_LIST], |f| ours.data(f)), Some((files, Transfer::Copy)));
        assert_eq!(pick_files(&[UTF8], |f| ours.data(f)), None);
    }

    #[test]
    fn get_files_retries_once_on_clipboard_change_then_falls_back_to_copy() {
        let files = odd_paths();

        // Stable snapshot: returns Move in one attempt.
        let mut state = (0usize, 1u32);
        let res = read_files_consistent(
            &mut state,
            |s| s.1,
            |s| {
                s.0 += 1;
                Some((files.clone(), Transfer::Move))
            },
        );
        assert_eq!(res, Some((files.clone(), Transfer::Move)));
        assert_eq!(state.0, 1);

        // Changes during first read, stable on retry: retries once and keeps the retry's result.
        let mut state = (0usize, 1u32);
        let res = read_files_consistent(
            &mut state,
            |s| s.1,
            |s| {
                s.0 += 1;
                if s.0 == 1 {
                    s.1 += 1;
                    Some((files[..1].to_vec(), Transfer::Move))
                } else {
                    Some((files.clone(), Transfer::Copy))
                }
            },
        );
        assert_eq!(res, Some((files.clone(), Transfer::Copy)));
        assert_eq!(state.0, 2);

        // Changes on both attempts: downgrades Move to Copy instead of risking a destructive move.
        let mut state = (0usize, 1u32);
        let res = read_files_consistent(
            &mut state,
            |s| s.1,
            |s| {
                s.0 += 1;
                s.1 += 1;
                Some((files.clone(), Transfer::Move))
            },
        );
        assert_eq!(res, Some((files, Transfer::Copy)));
        assert_eq!(state.0, 2);
    }

    #[test]
    fn expired_job_is_dropped_without_running() {
        let (_tx, rx) = mpsc::channel();
        let kept = odd_paths();
        let mut w = Worker { rx, later: Vec::new(), x: None, ours: Some(Ours::Files(kept.clone(), Transfer::Copy)), stale: false };

        let expired = Job::new(Instant::now() - Duration::from_millis(1), |w| {
            w.ours = None;
        });
        expired.run_if_fresh(&mut w);
        assert_eq!(w.ours_files(), Some((kept, Transfer::Copy)));

        let fresh = Job::new(Instant::now() + Duration::from_secs(5), |w| {
            w.ours = None;
        });
        fresh.run_if_fresh(&mut w);
        assert_eq!(w.ours_files(), None);
    }

    #[test]
    fn a_job_that_never_expires_runs_even_when_late() {
        let (_tx, rx) = mpsc::channel();
        let mut w = Worker { rx, later: Vec::new(), x: None, ours: Some(Ours::Files(vec![PathBuf::from("/a")], Transfer::Copy)), stale: false };
        std::thread::sleep(Duration::from_millis(5));
        Job::always(|w| w.ours = None).run_if_fresh(&mut w);
        assert_eq!(w.ours_files(), None);
    }

    #[test]
    fn the_echo_of_our_own_clear_is_swallowed_once_and_only_while_fresh() {
        let now = Instant::now();
        let mut slot = Some(now + Duration::from_secs(1));
        assert!(wl::swallow_own_clear(&mut slot, now));
        assert!(!wl::swallow_own_clear(&mut slot, now), "a second empty selection is another program's");
        let mut late = Some(now + Duration::from_secs(1));
        assert!(!wl::swallow_own_clear(&mut late, now + Duration::from_secs(2)));
        assert!(late.is_none(), "an expired expectation is dropped");
        assert!(!wl::swallow_own_clear(&mut None, now));
    }

    #[test]
    fn failing_wl_paste_falls_back_to_in_memory_files() {
        let (_tx, rx) = mpsc::channel();
        let files = odd_paths();
        let w = Worker { rx, later: Vec::new(), x: None, ours: Some(Ours::Files(files.clone(), Transfer::Move)), stale: false };

        let mut fail = std::process::Command::new("false");
        assert_eq!(wl::formats_from(&mut fail), None);
        assert_eq!(w.get_files_no_x(wl::formats_from(&mut fail), |_| None), Some((files.clone(), Transfer::Move)));

        let mut ok = std::process::Command::new("printf");
        ok.arg("text/uri-list\n");
        assert_eq!(wl::formats_from(&mut ok), Some(vec![URI_LIST]));

        if crate::on_path("wl-paste") {
            let mut no_compositor = std::process::Command::new("wl-paste");
            no_compositor.arg("--list-types").env("WAYLAND_DISPLAY", "rustyfiles-nonexistent-display");
            assert_eq!(w.get_files_no_x(wl::formats_from(&mut no_compositor), wl::read), Some((files, Transfer::Move)));
        }
    }

    /// The in-process clipboard (Wayland without wl-clipboard). Run alone, as the mode is chosen once per process:
    /// `WAYLAND_DISPLAY=none cargo test -p rf-linux in_memory -- --ignored`
    #[test]
    #[ignore]
    fn in_memory_copy_and_paste_work_inside_the_program() {
        if std::env::var_os("WAYLAND_DISPLAY").is_none() || crate::on_path("wl-copy") || crate::on_path("wl-paste") {
            eprintln!("skipped: needs WAYLAND_DISPLAY set and no wl-clipboard");
            return;
        }
        let files = odd_paths();
        let before = sequence();
        set_files(0, &files, Transfer::Move).unwrap();
        assert_eq!(sequence(), before + 1);
        assert!(has_files() && can_paste());
        assert_eq!(get_files(0).unwrap(), Some((files, Transfer::Move)));
        clear(0).unwrap();
        assert_eq!(sequence(), before + 2);
        assert!(!has_files() && !can_paste());
        assert_eq!(get_files(0).unwrap(), None);
    }

    // -----------------------------------------------------------------------------------------------------------------
    // Against a real X server, with xclip as the other program. Run under Xvfb, never on the desktop's display:
    // `env -u WAYLAND_DISPLAY xvfb-run -a cargo test -p rf-linux clipboard -- --ignored --test-threads=1`
    // -----------------------------------------------------------------------------------------------------------------

    /// Whether the X tests can run here: xclip is installed and the display is not the desktop's.
    fn xvfb() -> bool {
        let display = std::env::var("DISPLAY").unwrap_or_default();
        if display.is_empty() || display == ":0" || std::env::var_os("WAYLAND_DISPLAY").is_some() || !crate::on_path("xclip") {
            eprintln!("skipped: needs xclip and Xvfb (xvfb-run -a), never the desktop's display");
            return false;
        }
        true
    }

    fn xclip_out(target: &str) -> String {
        let out = std::process::Command::new("xclip").args(["-o", "-selection", "clipboard", "-t", target]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// xclip takes the clipboard with `data` as `target` and keeps serving it in the background (killed by the guard).
    struct Xclip(std::process::Child);
    impl Drop for Xclip {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    fn xclip_in_bytes(target: &str, data: &[u8]) -> Xclip {
        use std::io::Write;
        let mut child = std::process::Command::new("xclip")
            .args(["-i", "-selection", "clipboard", "-t", target, "-quiet"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(data).unwrap();
        Xclip(child)
    }

    fn xclip_in(target: &str, data: &str) -> Xclip {
        xclip_in_bytes(target, data.as_bytes())
    }

    fn until(what: impl Fn() -> bool) -> bool {
        let end = Instant::now() + Duration::from_secs(3);
        while Instant::now() < end {
            if what() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        what()
    }

    #[test]
    #[ignore]
    fn x11_other_programs_read_our_files() {
        if !xvfb() {
            return;
        }
        let files = odd_paths();
        set_files(0, &files, Transfer::Move).unwrap();
        assert_eq!(xclip_out(GNOME), gnome_files(&files, Transfer::Move));
        assert_eq!(xclip_out(URI_LIST), uris::uri_list(&files));
        assert_eq!(xclip_out(KDE_CUT), "1");
        let targets = xclip_out("TARGETS");
        for t in ["TARGETS", GNOME, URI_LIST, KDE_CUT, UTF8, TEXT_PLAIN] {
            assert!(targets.lines().any(|l| l == t), "{t} missing from {targets}");
        }
        assert_eq!(xclip_out(UTF8), "/home/me/a b.txt\n/tmp/ñandú #1%.png\n/tmp/日本");
        set_files(0, &files, Transfer::Copy).unwrap();
        assert!(xclip_out(GNOME).starts_with("copy\n"));
        assert!(!xclip_out("TARGETS").contains(KDE_CUT));
        // ours comes back without asking X
        assert_eq!(get_files(0).unwrap(), Some((files, Transfer::Copy)));
    }

    #[test]
    #[ignore]
    fn x11_sequence_and_cache_follow_every_change_and_paste_reads_others() {
        if !xvfb() {
            return;
        }
        let files = odd_paths();
        let before = sequence();
        set_files(0, &files, Transfer::Copy).unwrap();
        let ours = sequence();
        assert_eq!(ours, before + 1);
        assert!(has_files() && can_paste());
        // our own ownership change, seen by XFixes later, does not count again
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(sequence(), ours);

        // another program cuts files
        let cut = gnome_files(&files[..1], Transfer::Move);
        let xclip = xclip_in(GNOME, &cut);
        assert!(until(|| sequence() != ours), "sequence did not move when xclip took the clipboard");
        assert!(until(|| has_files() && can_paste()));
        assert_eq!(get_files(0).unwrap(), Some((files[..1].to_vec(), Transfer::Move)));
        drop(xclip);

        // another program copies text: no files, but it can be pasted
        let seq = sequence();
        let xclip = xclip_in(UTF8, "hello ñ");
        assert!(until(|| sequence() != seq));
        assert!(until(|| !has_files() && can_paste()));
        assert_eq!(get_files(0).unwrap(), None);
        assert!(matches!(get_content(0).unwrap(), Some(Content::Text(t)) if t == "hello ñ"));
        drop(xclip);

        // clear empties it, counted once
        set_files(0, &files, Transfer::Copy).unwrap();
        let seq = sequence();
        clear(0).unwrap();
        assert_eq!(sequence(), seq + 1);
        assert_eq!(get_files(0).unwrap(), None);
        assert!(!has_files() && !can_paste());
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(sequence(), seq + 1);
        assert!(xclip_out("TARGETS").is_empty());
    }

    #[test]
    #[ignore]
    fn x11_a_large_answer_is_read_in_pieces() {
        if !xvfb() {
            return;
        }
        // 3 MB is more than xclip sends in one property, so it answers with INCR
        let text: String = "0123456789abcdef".repeat(3 << 16);
        let _xclip = xclip_in(UTF8, &text);
        assert!(until(|| can_paste() && !has_files()));
        assert!(matches!(get_content(0).unwrap(), Some(Content::Text(t)) if t == text));
    }

    #[test]
    #[ignore]
    fn x11_a_picture_is_served_as_png() {
        if !xvfb() {
            return;
        }
        let png = vec![0x89, b'P', b'N', b'G', 1, 2, 3];
        set_image(0, 1, 1, &[0; 4], &png).unwrap();
        let out = std::process::Command::new("xclip").args(["-o", "-selection", "clipboard", "-t", PNG]).output().unwrap();
        assert_eq!(out.stdout, png);
        assert!(!has_files() && can_paste());
        assert!(matches!(get_content(0).unwrap(), Some(Content::Png(p)) if p == png));
    }

    #[test]
    #[ignore]
    fn x11_incr_transfer_stops_at_total_deadline() {
        if !xvfb() {
            return;
        }
        // A trickling owner sends one small INCR chunk every 40 ms forever: per-chunk timeout (2 s) would never fire,
        // so the total INCR deadline must cut it off.
        let stop = Arc::new(AtomicBool::new(false));
        let stop_owner = stop.clone();
        let (ready_tx, ready_rx) = mpsc::channel();
        let owner_thread = std::thread::spawn(move || {
            let (conn, screen) = x11rb::connect(None).unwrap();
            let root = conn.setup().roots[screen].root;
            let atoms = Atoms::new(&conn).unwrap().reply().unwrap();
            let win = conn.generate_id().unwrap();
            conn.create_window(0, win, root, -1, -1, 1, 1, 0, WindowClass::INPUT_OUTPUT, 0, &CreateWindowAux::new()).unwrap();
            conn.set_selection_owner(win, atoms.CLIPBOARD, CURRENT_TIME).unwrap();
            conn.flush().unwrap();
            let _ = ready_tx.send(());

            while !stop_owner.load(Ordering::SeqCst) {
                match conn.poll_for_event().unwrap() {
                    Some(Event::SelectionRequest(req)) if req.target == atoms.UTF8_STRING => {
                        let prop = if req.property == NONE { req.target } else { req.property };
                        let _ = conn.change_property32(PropMode::REPLACE, req.requestor, prop, atoms.INCR, &[1024]);
                        let ev = SelectionNotifyEvent {
                            response_type: SELECTION_NOTIFY_EVENT,
                            sequence: 0,
                            time: req.time,
                            requestor: req.requestor,
                            selection: req.selection,
                            target: req.target,
                            property: prop,
                        };
                        let _ = conn.send_event(false, req.requestor, EventMask::NO_EVENT, ev);
                        let _ = conn.flush();
                        while !stop_owner.load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(40));
                            let _ = conn.change_property8(PropMode::REPLACE, req.requestor, prop, atoms.UTF8_STRING, b"chunk");
                            let _ = conn.flush();
                        }
                    }
                    Some(_) => {}
                    None => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        });
        ready_rx.recv().unwrap();

        let (tx, rx) = mpsc::channel();
        let x = X::connect(tx).unwrap();
        let utf8 = x.atoms.UTF8_STRING;
        let mut w = Worker { rx, later: Vec::new(), x: Some(x), ours: None, stale: false };
        let start = Instant::now();
        let res = w.convert_with_incr_limit(utf8, LIMIT, Duration::from_millis(200));
        let elapsed = start.elapsed();

        stop.store(true, Ordering::SeqCst);
        let _ = owner_thread.join();

        assert!(res.is_none(), "trickling INCR transfer should time out");
        assert!(elapsed < Duration::from_secs(1), "INCR transfer took too long: {elapsed:?}");
    }

    fn make_test_png(w: u32, h: u32, pixel: [u8; 4]) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba(pixel));
        let mut png = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
        png
    }

    #[test]
    fn pick_content_prefers_image_over_text_and_supports_plain_text() {
        let png = make_test_png(3, 2, [10, 20, 30, 255]);
        // When both image/png and text are offered, image wins so browser/screenshot copies paste as an image.
        let got = pick_content(&[UTF8, PNG], |f| match f {
            UTF8 => Some(b"https://example.com/pic.png".to_vec()),
            PNG => Some(png.clone()),
            _ => None,
        });
        assert!(matches!(got, Some(Content::Png(ref p)) if p == &png));

        // Non-PNG image (JPEG) is decoded to RGBA when no PNG is offered.
        let rgb = image::RgbImage::from_pixel(4, 3, image::Rgb([200, 100, 50]));
        let mut jpg = Vec::new();
        rgb.write_to(&mut std::io::Cursor::new(&mut jpg), image::ImageFormat::Jpeg).unwrap();
        let got = pick_content(&[JPEG, TEXT_PLAIN_BARE], |f| match f {
            JPEG => Some(jpg.clone()),
            TEXT_PLAIN_BARE => Some(b"fallback".to_vec()),
            _ => None,
        });
        assert!(matches!(got, Some(Content::Rgba { w: 4, h: 3, ref rgba }) if rgba.len() == 4 * 3 * 4));

        // Plain text (including bare text/plain and STRING) is picked when no image is present; whitespace-only is ignored.
        let got = pick_content(&[TEXT_PLAIN_BARE], |_| Some(b"hello world".to_vec()));
        assert!(matches!(got, Some(Content::Text(ref t)) if t == "hello world"));
        let got = pick_content(&[STRING], |_| Some(b"   \n\t ".to_vec()));
        assert!(got.is_none());
    }

    #[test]
    fn pasted_png_writes_unique_file_and_reopens_with_image_crate() {
        let png = make_test_png(4, 4, [12, 34, 56, 255]);
        let Some(Content::Png(bytes)) = pick_content(&[PNG], |f| (f == PNG).then(|| png.clone())) else {
            panic!("expected Content::Png");
        };

        let dir = std::env::temp_dir().join(format!("rf-linux-clip-paste-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let p1 = crate::platform::fileops::unique_name(&dir, "Captura 2026-12-17 09.30.12", ".png");
        assert_eq!(p1.file_name().and_then(|n| n.to_str()), Some("Captura 2026-12-17 09.30.12.png"));
        std::fs::write(&p1, &bytes).unwrap();
        let p2 = crate::platform::fileops::unique_name(&dir, "Captura 2026-12-17 09.30.12", ".png");
        assert_eq!(p2.file_name().and_then(|n| n.to_str()), Some("Captura 2026-12-17 09.30.12 (2).png"));
        std::fs::write(&p2, &bytes).unwrap();

        // A dangling symlink at the target name counts as taken so create_new(true) will not fail with EEXIST.
        let p3_expected = dir.join("Captura 2026-12-17 09.30.12 (3).png");
        std::os::unix::fs::symlink(dir.join("missing-target.png"), &p3_expected).unwrap();
        let p4 = crate::platform::fileops::unique_name(&dir, "Captura 2026-12-17 09.30.12", ".png");
        assert_eq!(p4.file_name().and_then(|n| n.to_str()), Some("Captura 2026-12-17 09.30.12 (4).png"));

        // Bare extension without leading dot (used by local callers like new_text_file) also yields a single dot.
        let bare = crate::platform::fileops::unique_name(&dir, "nota", "txt");
        assert_eq!(bare.file_name().and_then(|n| n.to_str()), Some("nota.txt"));

        let reopened = image::open(&p1).unwrap().into_rgba8();
        assert_eq!(reopened.dimensions(), (4, 4));
        assert_eq!(reopened.get_pixel(0, 0).0, [12, 34, 56, 255]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_png_falls_back_to_next_image_or_text() {
        let rgb = image::RgbImage::from_pixel(3, 2, image::Rgb([10, 20, 30]));
        let mut jpg = Vec::new();
        rgb.write_to(&mut std::io::Cursor::new(&mut jpg), image::ImageFormat::Jpeg).unwrap();

        // Corrupt PNG must not be chosen when a valid JPEG is available.
        let got = pick_content(&[PNG, JPEG], |f| match f {
            PNG => Some(b"not-a-valid-png".to_vec()),
            JPEG => Some(jpg.clone()),
            _ => None,
        });
        assert!(matches!(got, Some(Content::Rgba { w: 3, h: 2, .. })));

        // Corrupt PNG with only plain text falls back to text.
        let got = pick_content(&[PNG, UTF8], |f| match f {
            PNG => Some(b"\x89PNG\r\n\x1a\ncorrupt".to_vec()),
            UTF8 => Some(b"fallback text".to_vec()),
            _ => None,
        });
        assert!(matches!(got, Some(Content::Text(ref t)) if t == "fallback text"));

        // Corrupt PNG alone returns None.
        let got = pick_content(&[PNG], |_| Some(b"garbage".to_vec()));
        assert!(got.is_none());
    }

    #[test]
    fn string_target_decodes_latin1_and_rejects_nul_only_text() {
        // ICCCM STRING is ISO-8859-1 (Latin-1): 0xF1 = 'ñ', 0xE9 = 'é'.
        let got = pick_content(&[STRING], |_| Some(b"ni\xf1o caf\xe9\0ignored".to_vec()));
        assert!(matches!(got, Some(Content::Text(ref t)) if t == "niño café"), "got: {:?}", got.as_ref().map(|_| "non-none"));

        // Leading NUL or whitespace-before-NUL must be discarded instead of creating a 1-byte NUL file.
        assert!(pick_content(&[UTF8], |_| Some(b"\0".to_vec())).is_none());
        assert!(pick_content(&[STRING], |_| Some(b"   \0after".to_vec())).is_none());
    }

    #[test]
    fn decode_image_and_pick_content_enforce_limits() {
        let png = make_test_png(32, 32, [1, 2, 3, 255]);
        // Raw byte cap trips DecodeErr::Limit.
        assert!(matches!(
            decode_image_with_limits(&png, image::ImageFormat::Png, 8, MAX_DECODE_ALLOC),
            Err(DecodeErr::Limit(_))
        ));
        // Decoded allocation cap trips DecodeErr::Limit (32*32*4 = 4096 bytes > 64 bytes).
        assert!(matches!(
            decode_image_with_limits(&png, image::ImageFormat::Png, MAX_CLIPBOARD_BYTES, 64),
            Err(DecodeErr::Limit(_))
        ));

        // Oversized or timed-out read surfaces a clear error when no other format succeeds.
        let err = pick_content_checked(&[PNG], |_| Err(ReadErr::TooLarge(MAX_CLIPBOARD_BYTES))).err().expect("expected TooLarge error");
        assert!(err.to_string().contains("128 MiB"), "unexpected error: {err}");
        let err = pick_content_checked(&[UTF8], |_| Err(ReadErr::TimedOut)).err().expect("expected TimedOut error");
        assert!(err.to_string().contains("timed out"), "unexpected error: {err}");
    }

    #[test]
    fn wl_run_enforces_byte_limit_and_timeout() {
        let start = Instant::now();
        let mut slow = std::process::Command::new("sleep");
        slow.arg("5");
        let res = wl::run_with_limits(&mut slow, Duration::from_millis(120), 1024, false);
        assert_eq!(res.unwrap_err(), ReadErr::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(2));

        let mut flood = std::process::Command::new("sh");
        flood.args(["-c", "head -c 65536 /dev/zero"]);
        let res = wl::run_with_limits(&mut flood, Duration::from_secs(2), 4096, false);
        assert_eq!(res.unwrap_err(), ReadErr::TooLarge(4096));
    }

    #[test]
    fn wayland_empty_clipboard_does_not_return_stale_ours() {
        let (_tx, rx) = mpsc::channel();
        let files = odd_paths();
        let w = Worker { rx, later: Vec::new(), x: None, ours: Some(Ours::Files(files, Transfer::Copy)), stale: false };

        let mut empty = std::process::Command::new("sh");
        empty.args(["-c", "echo 'Nothing is copied' >&2; exit 1"]);
        let formats = wl::formats_from(&mut empty);
        assert_eq!(formats, Some(Vec::new()));
        assert_eq!(w.get_files_no_x(formats, |_| None), None);
    }

    #[test]
    #[ignore]
    fn x11_real_xclip_png_and_text_paste_roundtrip() {
        if !xvfb() {
            return;
        }
        let png = make_test_png(5, 3, [90, 180, 45, 255]);
        let seq = sequence();
        let _xclip = xclip_in_bytes(PNG, &png);
        assert!(until(|| sequence() != seq));
        assert!(until(|| !has_files() && can_paste()));
        let Some(Content::Png(got)) = get_content(0).unwrap() else {
            panic!("expected Content::Png from xclip");
        };
        let reopened = image::load_from_memory(&got).unwrap().into_rgba8();
        assert_eq!(reopened.dimensions(), (5, 3));
        assert_eq!(reopened.get_pixel(2, 1).0, [90, 180, 45, 255]);
        drop(_xclip);

        let seq = sequence();
        let _xclip_txt = xclip_in(TEXT_PLAIN_BARE, "texto plano xclip");
        assert!(until(|| sequence() != seq));
        assert!(until(|| !has_files() && can_paste()));
        assert!(matches!(get_content(0).unwrap(), Some(Content::Text(ref t)) if t == "texto plano xclip"));
    }

    #[test]
    fn wayland_offers_carry_every_type_and_our_marker() {
        let files = odd_paths();
        let ours = Ours::Files(files.clone(), Transfer::Move);
        let offers = wl::offers(&ours);
        let types: Vec<String> = offers.iter().map(|(t, _)| t.clone()).collect();
        assert_eq!(&types[..types.len() - 1], &ours.formats().iter().map(|f| f.to_string()).collect::<Vec<_>>()[..]);
        assert_eq!(types.last().unwrap(), wl::marker());
        assert!(wl::marker().ends_with(&std::process::id().to_string()));
        // what a reader of those types gets back is our files and the cut
        let known = wl::known(&types);
        assert!(!known.contains(&wl::marker()));
        let data = |f: &str| offers.iter().find(|(t, _)| t == f).map(|(_, d)| d.clone());
        assert_eq!(pick_files(&known, data), Some((files, Transfer::Move)));
    }

    #[test]
    fn wayland_known_types_keep_our_order_and_drop_the_rest() {
        let offered: Vec<String> =
            ["image/png", "pid/123", "text/uri-list", "SAVE_TARGETS", "text/plain;charset=utf-8"].map(String::from).to_vec();
        assert_eq!(wl::known(&offered), vec![URI_LIST, TEXT_PLAIN, PNG]);
        assert!(wl::known(&[]).is_empty());
    }

    #[test]
    fn wayland_pipe_reads_whole_with_a_cap_and_a_deadline() {
        use std::io::Write;
        use std::os::fd::OwnedFd;
        let (r, mut w) = std::io::pipe().unwrap();
        let writer = std::thread::spawn(move || {
            w.write_all(&vec![7u8; 200_000]).unwrap();
        });
        let got = wl::read_pipe(OwnedFd::from(r), Duration::from_secs(5), MAX_CLIPBOARD_BYTES).ok().unwrap();
        writer.join().unwrap();
        assert_eq!(got.len(), 200_000);

        let (r, mut w) = std::io::pipe().unwrap();
        let writer = std::thread::spawn(move || {
            let _ = w.write_all(&vec![7u8; 100_000]);
        });
        assert!(matches!(wl::read_pipe(OwnedFd::from(r), Duration::from_secs(5), 1000), Err(ReadErr::TooLarge(1000))));
        writer.join().unwrap();

        // an owner that never writes nor closes
        let (r, w) = std::io::pipe().unwrap();
        let t = Instant::now();
        assert!(matches!(wl::read_pipe(OwnedFd::from(r), Duration::from_millis(150), 1000), Err(ReadErr::TimedOut)));
        assert!(t.elapsed() < Duration::from_secs(2));
        drop(w);
    }
}
