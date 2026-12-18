//! Scaffolding implementations for the Linux platform layer.
//!
//! Only the minimum needed to compile `rf-app` and open a working window on
//! Linux lives here for now (`known`, `drives`, `listing`, `encoding`, `osver`,
//! `single_instance`, `handover`). Full freedesktop implementations (Trash,
//! UDisks2, inotify, `copy_file_range`, icon themes, `xdg-mime`) will replace
//! these stubs in follow-up PRs.
#![allow(dead_code, unused_variables)]

pub mod accent {
    use std::sync::atomic::{AtomicU32, Ordering};

    pub const DEFAULT_ACCENT: u32 = 0x0078D4;
    static OVERRIDE: AtomicU32 = AtomicU32::new(u32::MAX);

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct AccentPalette {
        pub shades: [u32; 7],
    }

    impl AccentPalette {
        pub fn light2(&self) -> u32 { self.shades[1] }
        pub fn dark1(&self) -> u32 { self.shades[4] }
        pub fn base(&self) -> u32 { self.shades[3] }
    }

    pub fn parse_palette(raw: &[u8]) -> Option<AccentPalette> {
        if raw.len() < 28 { return None; }
        let mut shades = [0u32; 7];
        for (i, chunk) in raw.chunks_exact(4).take(7).enumerate() {
            shades[i] = ((chunk[0] as u32) << 16) | ((chunk[1] as u32) << 8) | (chunk[2] as u32);
        }
        Some(AccentPalette { shades })
    }

    // The desktop's accent colour (issue 2): KDE's AccentColor, a pywal palette (the colour a riced Hyprland or Sway desktop is
    // drawn in), GNOME's accent-color. Files are read at once; GNOME's setting needs `gsettings`, asked on a thread of its own so the
    // first paint never waits for it (the next paint has it).
    static GNOME: std::sync::OnceLock<(Option<u32>, Option<bool>)> = std::sync::OnceLock::new();
    static ASKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    fn home() -> std::path::PathBuf { std::env::var_os("HOME").map(Into::into).unwrap_or_default() }

    fn rgb_of(text: &str) -> Option<u32> {
        let p: Vec<u32> = text.split(',').filter_map(|x| x.trim().parse().ok()).collect();
        (p.len() >= 3).then(|| (p[0].min(255) << 16) | (p[1].min(255) << 8) | p[2].min(255))
    }

    fn kde_value(section: &str, key: &str) -> Option<String> {
        kde_value_in(&std::fs::read_to_string(dirs::config_dir()?.join("kdeglobals")).ok()?, section, key)
    }

    /// A value of KDE's `kdeglobals` (an ini file).
    fn kde_value_in(text: &str, section: &str, key: &str) -> Option<String> {
        let mut inside = false;
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('[') {
                inside = line == format!("[{section}]");
            } else if inside {
                if let Some(v) = line.strip_prefix(key).and_then(|r| r.strip_prefix('=')) {
                    return Some(v.to_string());
                }
            }
        }
        None
    }

    fn pywal() -> Option<(u32, bool)> {
        pywal_in(&std::fs::read_to_string(home().join(".cache/wal/colors.json")).ok()?)
    }

    /// pywal's `colors.json`: its `color4` is the colour a pywal theme draws its accents in (bars, borders), and its background
    /// says dark or light.
    fn pywal_in(text: &str) -> Option<(u32, bool)> {
        let v: serde_json::Value = serde_json::from_str(text).ok()?;
        let accent = parse_hex(v["colors"]["color4"].as_str()?)?;
        let bg = parse_hex(v["special"]["background"].as_str()?)?;
        Some((accent, luminance(bg) < 0.5))
    }

    pub fn gnome_named(name: &str) -> Option<u32> {
        Some(match name.trim().trim_matches('\'') {
            "blue" => 0x3584E4,
            "teal" => 0x2190A4,
            "green" => 0x3A944A,
            "yellow" => 0xC88800,
            "orange" => 0xED5B00,
            "red" => 0xE62D42,
            "pink" => 0xD56199,
            "purple" => 0x9141AC,
            "slate" => 0x6F8396,
            _ => return None,
        })
    }

    fn gnome() -> (Option<u32>, Option<bool>) {
        if let Some(v) = GNOME.get() {
            return *v;
        }
        if !ASKED.swap(true, Ordering::Relaxed) {
            std::thread::spawn(|| {
                let ask = |key: &str| {
                    std::process::Command::new("gsettings").args(["get", "org.gnome.desktop.interface", key]).stderr(std::process::Stdio::null()).output().ok()
                        .filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                };
                let accent = ask("accent-color").and_then(|n| gnome_named(&n));
                let dark = ask("color-scheme").map(|s| s.contains("dark"));
                let _ = GNOME.set((accent, dark));
            });
        }
        (None, None)
    }

    fn luminance(c: u32) -> f32 {
        let (r, g, b) = ((c >> 16) & 255, (c >> 8) & 255, c & 255);
        (0.2126 * r as f32 + 0.7152 * g as f32 + 0.0722 * b as f32) / 255.0
    }

    /// (accent, dark), read again at most every few seconds: the palette asks on every paint, and a changed wallpaper (pywal) or
    /// desktop setting is followed soon enough
    /// The desktop's colour as last read: (when, accent, dark, whether GNOME had answered).
    static LAST: parking_lot::Mutex<Option<(std::time::Instant, Option<u32>, bool, bool)>> = parking_lot::Mutex::new(None);

    /// Forgets the colour read last: the next look reads the desktop again (a new pywal palette was just written; without this
    /// it showed only once the 3 s were over).
    pub fn forget() { *LAST.lock() = None; }

    fn desktop() -> (Option<u32>, bool) {
        let mut last = LAST.lock();
        let gnome_now = GNOME.get().is_some();
        if let Some((at, a, d, had_gnome)) = *last {
            if at.elapsed() < std::time::Duration::from_secs(3) && had_gnome == gnome_now {
                return (a, d);
            }
        }
        let accent = kde_value("General", "AccentColor").and_then(|v| rgb_of(&v)).or_else(|| pywal().map(|p| p.0)).or_else(|| gnome().0);
        let dark = read_dark();
        *last = Some((std::time::Instant::now(), accent, dark, GNOME.get().is_some()));
        (accent, dark)
    }

    pub fn desktop_accent() -> Option<u32> { desktop().0 }

    fn mix(c: u32, with: u32, t: f32) -> u32 {
        let ch = |s: u32| -> u32 {
            let (a, b) = (((c >> s) & 255) as f32, ((with >> s) & 255) as f32);
            ((a + (b - a) * t).round() as u32).min(255) << s
        };
        ch(16) | ch(8) | ch(0)
    }

    pub fn system_palette() -> Option<AccentPalette> { Some(from_color(desktop_accent().unwrap_or(DEFAULT_ACCENT))) }

    pub fn set_override(color: Option<u32>) {
        OVERRIDE.store(color.unwrap_or(u32::MAX), Ordering::Relaxed);
    }

    pub fn override_color() -> Option<u32> {
        let v = OVERRIDE.load(Ordering::Relaxed);
        (v != u32::MAX).then_some(v)
    }

    pub fn palette() -> Option<AccentPalette> {
        Some(from_color(color()))
    }

    /// Windows' seven accent shades (light 3, 2, 1, the colour, dark 1, 2, 3), made from one colour.
    pub fn from_color(base: u32) -> AccentPalette {
        let w = 0xFFFFFF;
        AccentPalette { shades: [mix(base, w, 0.60), mix(base, w, 0.40), mix(base, w, 0.20), base, mix(base, 0, 0.20), mix(base, 0, 0.40), mix(base, 0, 0.60)] }
    }

    pub fn parse_hex(text: &str) -> Option<u32> {
        let s = text.trim().trim_start_matches('#');
        if s.len() != 6 { return None; }
        u32::from_str_radix(s, 16).ok()
    }

    pub fn to_hex(color: u32) -> String { format!("#{:06X}", color & 0x00FF_FFFF) }
    pub fn color() -> u32 { override_color().or_else(desktop_accent).unwrap_or(DEFAULT_ACCENT) }
    pub fn dark_from_value(light_theme: Option<u32>) -> bool { light_theme == Some(0) }
    /// KDE's window colour, a pywal background, GNOME's colour scheme, a GTK theme named dark; dark when nothing says.
    pub fn system_is_dark() -> bool { desktop().1 }
    fn read_dark() -> bool {
        if let Some(bg) = kde_value("Colors:Window", "BackgroundNormal").and_then(|v| rgb_of(&v)) {
            return luminance(bg) < 0.5;
        }
        if let Some((_, dark)) = pywal() {
            return dark;
        }
        if let Some(dark) = gnome().1 {
            return dark;
        }
        std::env::var("GTK_THEME").map_or(true, |t| t.to_ascii_lowercase().contains("dark"))
    }
    pub fn apps_use_dark() -> bool { system_is_dark() }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn kde_accent_and_window_colour_are_read() {
            let text = "[General]\nAccentColor=61,174,233\n\n[Colors:Window]\nBackgroundNormal=32,35,38\n";
            assert_eq!(kde_value_in(text, "General", "AccentColor").and_then(|v| rgb_of(&v)), Some(0x3DAEE9));
            let bg = kde_value_in(text, "Colors:Window", "BackgroundNormal").and_then(|v| rgb_of(&v)).unwrap();
            assert!(luminance(bg) < 0.5);
            assert_eq!(kde_value_in(text, "Colors:View", "BackgroundNormal"), None);
        }

        #[test]
        fn a_pywal_palette_gives_the_accent_and_dark() {
            let text = r##"{"special": {"background": "#0b0d10", "foreground": "#c2c2c3"}, "colors": {"color0": "#0b0d10", "color4": "#3D5E85"}}"##;
            assert_eq!(pywal_in(text), Some((0x3D5E85, true)));
            assert_eq!(pywal_in("{}"), None);
        }

        #[test]
        fn gnome_names_and_shades() {
            assert_eq!(gnome_named("'purple'"), Some(0x9141AC));
            assert_eq!(gnome_named("'nope'"), None);
            let p = from_color(0x3D5E85);
            assert_eq!(p.base(), 0x3D5E85);
            // lighter shades before the colour, darker after it
            assert!(luminance(p.light2()) > luminance(p.base()) && luminance(p.dark1()) < luminance(p.base()));
        }
    }
}

pub mod apppkg {
    use std::path::Path;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Kind { Msix, MsixBundle, Apk, Ipa, Nuget }

    #[derive(Debug, Clone, Default)]
    pub struct AppInfo {
        pub name: Option<String>,
        pub id: Option<String>,
        pub version: Option<String>,
        pub publisher: Option<String>,
        pub arch: Vec<String>,
        pub min_os: Option<String>,
        pub permissions: usize,
        pub description: Option<String>,
        pub icon_png: Option<Vec<u8>>,
    }

    pub fn icon(_bytes: &[u8], _max: u32) -> Option<crate::thumbs::Bgra> { None }
    pub fn kind_of(_path: &Path) -> Option<Kind> { None }
    pub fn info(_path: &Path) -> Option<(Kind, AppInfo)> { None }
}

pub mod apps {
    use std::path::{Path, PathBuf};

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct App {
        pub name: String,
        pub id: String,
    }

    impl App {
        pub fn parsing(&self) -> String { self.id.clone() }
    }

    #[derive(Debug, Clone)]
    pub enum Direct {
        Shortcut(PathBuf),
        Packaged(String),
        Nothing,
    }

    pub fn direct_way(_id: &str, _target: Option<PathBuf>, _args: Option<String>, _shortcut: Option<PathBuf>) -> Direct {
        Direct::Nothing
    }
    pub fn direct_way_of(_app: &App) -> Direct { Direct::Nothing }
    pub fn launch_directly_for_probe(_app: &App) -> anyhow::Result<()> { anyhow::bail!("not implemented on Linux yet") }

    /// The folders applications' `.desktop` entries are read from: the user's first, then the system's (XDG Base Directory).
    pub(crate) fn data_dirs() -> Vec<PathBuf> {
        let mut v = Vec::new();
        if let Some(d) = dirs::data_dir() {
            v.push(d);
        }
        let sys = std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
        v.extend(sys.split(':').filter(|s| !s.is_empty()).map(PathBuf::from));
        v
    }

    /// One application's `[Desktop Entry]`, as much of it as the app list and starting it need.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct Entry {
        /// The `.desktop` file's name ("firefox.desktop"): the id the list gives and the app gives back.
        pub(crate) id: String,
        pub(crate) name: String,
        pub(crate) exec: String,
        pub(crate) icon: String,
        pub(crate) mime_types: Vec<String>,
        pub(crate) terminal: bool,
        pub(crate) path: Option<String>,
        pub(crate) no_display: bool,
    }

    enum ParsedEntry {
        /// Entry exists and is not hidden.
        Valid(Entry),
        /// Entry is explicitly `Hidden=true` and must shadow lower-priority directories.
        Hidden,
        /// Not a usable application entry.
        Ignored,
    }

    /// Parses a `.desktop` file's `[Desktop Entry]` section.
    fn parse_entry(id: &str, text: &str) -> ParsedEntry {
        let mut section = false;
        let (mut name, mut exec, mut icon, mut kind) = (String::new(), String::new(), String::new(), String::new());
        let (mut try_exec, mut hidden, mut no_display, mut terminal) = (None, false, false, false);
        let mut work_path: Option<String> = None;
        let mut mime_types = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('[') {
                section = line == "[Desktop Entry]";
                continue;
            }
            if !section || line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else { continue };
            let v = v.trim();
            match k.trim() {
                "Name" => name = v.to_string(),
                "Exec" => exec = v.to_string(),
                "Icon" => icon = v.to_string(),
                "TryExec" => try_exec = Some(v.to_string()),
                "Type" => kind = v.to_string(),
                "Path" if !v.is_empty() => work_path = Some(v.to_string()),
                "Terminal" => terminal = v.eq_ignore_ascii_case("true"),
                "MimeType" => {
                    mime_types = v
                        .split(';')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_ascii_lowercase())
                        .collect();
                }
                "NoDisplay" => no_display = v.eq_ignore_ascii_case("true"),
                "Hidden" => hidden = v.eq_ignore_ascii_case("true"),
                _ => {}
            }
        }
        if hidden {
            return ParsedEntry::Hidden;
        }
        if kind != "Application" || name.is_empty() || exec.is_empty() {
            return ParsedEntry::Ignored;
        }
        if let Some(t) = try_exec.filter(|t| !t.is_empty()) {
            let there = if t.contains('/') { Path::new(&t).is_file() } else { crate::on_path(&t) };
            if !there {
                return ParsedEntry::Ignored;
            }
        }
        ParsedEntry::Valid(Entry { id: id.to_string(), name, exec, icon, mime_types, terminal, path: work_path, no_display })
    }

    /// The applications of these data folders, each `.desktop` id once (the first folder keeps one it shares with a later
    /// folder, including `Hidden=true` shadowing), sorted by name. When `include_no_display` is `false`, `NoDisplay=true`
    /// entries are omitted (for the app launcher list); when `true`, they are kept (for MIME handlers).
    pub(crate) fn entries_in_with_hidden(dirs: &[PathBuf], include_no_display: bool) -> Vec<Entry> {
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut by_id: std::collections::BTreeMap<String, Entry> = std::collections::BTreeMap::new();
        for d in dirs {
            let Ok(rd) = std::fs::read_dir(d.join("applications")) else { continue };
            for e in rd.flatten() {
                let path = e.path();
                if path.extension().and_then(|x| x.to_str()) != Some("desktop") {
                    continue;
                }
                let Some(id) = path.file_name().and_then(|n| n.to_str()).map(str::to_string) else { continue };
                if !seen.insert(id.clone()) {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(&path) else { continue };
                match parse_entry(&id, &text) {
                    ParsedEntry::Valid(entry) => {
                        if include_no_display || !entry.no_display {
                            by_id.insert(id, entry);
                        }
                    }
                    ParsedEntry::Hidden | ParsedEntry::Ignored => {}
                }
            }
        }
        let mut v: Vec<Entry> = by_id.into_values().collect();
        v.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.id.cmp(&b.id)));
        v
    }

    /// The visible applications of these data folders (`NoDisplay=true` excluded), sorted by name.
    pub(crate) fn entries_in(dirs: &[PathBuf]) -> Vec<Entry> {
        entries_in_with_hidden(dirs, false)
    }

    /// The installed applications of the desktop: what "All apps" lists and what the default-app chooser offers.
    pub fn list() -> anyhow::Result<Vec<App>> {
        Ok(entries_in(&data_dirs()).into_iter().map(|e| App { name: e.name, id: e.id }).collect())
    }

    /// An `Exec=` line as a program and its arguments, with the field codes the spec gives: `%f %F %u %U` are the file (none
    /// here: the app list starts a program, not a file), `%i` the icon, `%c` the name, `%k` the desktop file, `%%` a percent.
    fn exec_argv(exec: &str, icon: &str, name: &str, desktop_file: &str) -> Option<Vec<String>> {
        crate::open::exec_argv_with_files(exec, icon, name, desktop_file, &[])
    }

    /// Starts `argv` and leaves it running on its own: without a terminal, and reaped on a thread of its own so it is no
    /// zombie of this window.
    fn spawn(argv: &[String]) -> anyhow::Result<()> {
        let mut child = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| anyhow::anyhow!("{}: {e}", argv[0]))?;
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }

    /// Starts one application of the list.
    pub fn launch(app: &App) -> anyhow::Result<()> {
        let dirs = data_dirs();
        let entry = entries_in(&dirs).into_iter().find(|e| e.id == app.id).ok_or_else(|| anyhow::anyhow!("{}: no application entry", app.id))?;
        let file = dirs.iter().map(|d| d.join("applications").join(&entry.id)).find(|p| p.is_file()).unwrap_or_default();
        let argv = exec_argv(&entry.exec, &entry.icon, &entry.name, &file.to_string_lossy())
            .ok_or_else(|| anyhow::anyhow!("{}: empty Exec=", entry.id))?;
        spawn(&argv)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn scratch(name: &str) -> PathBuf {
            let d = std::env::temp_dir().join(format!("rf-apps-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            d
        }

        fn desktop(name: &str, exec: &str) -> String {
            format!("[Desktop Entry]\nType=Application\nName={name}\nExec={exec}\n")
        }

        /// The list the app asks for is the desktop's own applications (the public call, over XDG's folders).
        #[test]
        fn the_installed_applications_are_listed() {
            let d = scratch("xdg");
            let apps = d.join("applications");
            std::fs::create_dir_all(&apps).unwrap();
            std::fs::write(apps.join("firefox.desktop"), desktop("Firefox", "/usr/bin/firefox %u")).unwrap();
            std::fs::write(apps.join("hidden.desktop"), "[Desktop Entry]\nType=Application\nName=Hidden\nExec=x\nNoDisplay=true\n").unwrap();
            // SAFETY: this test alone sets these two variables, and it puts them back before it ends
            unsafe {
                std::env::set_var("XDG_DATA_HOME", &d);
                std::env::set_var("XDG_DATA_DIRS", d.join("system"));
            }
            let got = list();
            unsafe {
                std::env::remove_var("XDG_DATA_HOME");
                std::env::remove_var("XDG_DATA_DIRS");
            }
            let names: Vec<String> = got.unwrap().into_iter().map(|a| a.name).collect();
            assert_eq!(names, ["Firefox"]);
            let _ = std::fs::remove_dir_all(&d);
        }

        /// The list is read from the data folders: the user's entry wins over the system's of the same id, hidden and
        /// non-program entries are not apps, and the list is by name.
        #[test]
        fn the_application_list_is_read_once_per_id_and_sorted() {
            let d = scratch("list");
            let (user, system) = (d.join("user").join("applications"), d.join("system").join("applications"));
            std::fs::create_dir_all(&user).unwrap();
            std::fs::create_dir_all(&system).unwrap();
            std::fs::write(user.join("firefox.desktop"), desktop("Firefox", "/usr/bin/firefox %u")).unwrap();
            std::fs::write(system.join("firefox.desktop"), desktop("Firefox (system)", "/usr/bin/firefox")).unwrap();
            std::fs::write(system.join("gimp.desktop"), desktop("GIMP", "gimp %U")).unwrap();
            std::fs::write(system.join("hidden.desktop"), "[Desktop Entry]\nType=Application\nName=Hidden\nExec=x\nNoDisplay=true\n").unwrap();
            std::fs::write(system.join("gone.desktop"), "[Desktop Entry]\nType=Application\nName=Gone\nExec=x\nHidden=true\n").unwrap();
            std::fs::write(system.join("link.desktop"), "[Desktop Entry]\nType=Link\nName=A link\nURL=https://example.com\n").unwrap();
            std::fs::write(system.join("nothere.desktop"), "[Desktop Entry]\nType=Application\nName=Not here\nExec=x\nTryExec=/nonexistent/program\n").unwrap();
            std::fs::write(system.join("notes.txt"), "not a desktop entry").unwrap();
            let got: Vec<String> = entries_in(&[d.join("user"), d.join("system")]).into_iter().map(|e| e.name).collect();
            assert_eq!(got, ["Firefox", "GIMP"]);
            let _ = std::fs::remove_dir_all(&d);
        }

        /// `Exec=` becomes the program and its arguments; the field codes that stand for a file go (no file is opened), and
        /// the others are filled in.
        #[test]
        fn an_exec_line_becomes_the_program_and_its_arguments() {
            let argv = |exec, icon, name, file| exec_argv(exec, icon, name, file).unwrap();
            assert_eq!(argv("/usr/bin/firefox --new-window %u", "firefox", "Firefox", "/x/f.desktop"), ["/usr/bin/firefox", "--new-window"]);
            assert_eq!(argv("gimp %i %c %k %%", "gimp", "GIMP", "/x/g.desktop"), ["gimp", "--icon", "gimp", "GIMP", "/x/g.desktop", "%"]);
            // an empty icon gets no --icon with an empty argument
            assert_eq!(argv("app %i", "", "App", ""), ["app"]);
            assert_eq!(exec_argv("%f", "", "", ""), None, "nothing to start");
        }

        /// The Desktop Entry spec expands a field code wherever it stands in an argument ("--title=%c"), and
        /// the deprecated ones (%d %D %n %N %v %m) are removed. %i stands for two arguments, so it is only
        /// expanded where it is the whole one.
        #[test]
        fn field_codes_inside_an_argument_are_expanded() {
            let argv = |exec, icon, name, file| exec_argv(exec, icon, name, file).unwrap();
            assert_eq!(
                argv("app --title=%c --icon=%k %d", "appicon", "My App", "/x/a.desktop"),
                ["app", "--title=My App", "--icon=/x/a.desktop"]
            );
            assert_eq!(argv("app %%f", "", "", ""), ["app", "%f"], "%% is a percent, not a code");
            assert_eq!(argv("app --icon=%i", "appicon", "", ""), ["app", "--icon=%i"], "a two-argument code only whole");
        }

        /// A program of the list really starts, detached, with the arguments its entry asks for.
        #[test]
        fn an_application_starts_from_its_entry() {
            let d = scratch("launch");
            let apps = d.join("applications");
            std::fs::create_dir_all(&apps).unwrap();
            let mark = d.join("started");
            std::fs::write(apps.join("probe.desktop"), desktop("Probe", &format!("/bin/sh -c \"echo hi > {}\" %U", mark.display()))).unwrap();
            let entry = entries_in(&[d.clone()]).into_iter().find(|e| e.id == "probe.desktop").unwrap();
            let argv = exec_argv(&entry.exec, &entry.icon, &entry.name, "").unwrap();
            spawn(&argv).unwrap();
            for _ in 0..100 {
                if mark.exists() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            assert_eq!(std::fs::read_to_string(&mark).unwrap(), "hi\n");
            let _ = std::fs::remove_dir_all(&d);
        }
    }
}


pub mod complete {
    use std::path::PathBuf;

    /// Folder completions for `input`: the folders whose name starts with what was typed after
    /// the last separator, in any case, sorted the way the file list sorts names and at most
    /// `limit` of them. `~` at the start is the user's folder; hidden folders are left out unless
    /// `include_hidden`, or the typed name itself starts with a dot. Only folders, and only for an
    /// absolute place (what `completable` takes).
    pub fn complete_dirs(input: &str, limit: usize, include_hidden: bool) -> Vec<PathBuf> {
        if limit == 0 {
            return Vec::new();
        }
        let input = input.trim().trim_matches('"');
        let home = std::env::var("HOME").unwrap_or_default();
        let input = expand_home(input, &home);
        let Some(cut) = input.rfind('/') else { return Vec::new() };
        let (dir, prefix) = (&input[..=cut], input[cut + 1..].to_lowercase());
        if !dir.starts_with('/') {
            return Vec::new();
        }
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir(dir) else { return out };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            // A typed dot asks for the hidden ones (issue 2909): the rest stay out unless asked for.
            if !include_hidden && name.starts_with('.') && !prefix.starts_with('.') {
                continue;
            }
            if !name.to_lowercase().starts_with(&prefix) {
                continue;
            }
            // (a link to a folder counts, as it does in the file list)
            let path = PathBuf::from(dir).join(entry.file_name());
            if !path.is_dir() {
                continue;
            }
            out.push(path);
        }
        out.sort_by(|a, b| {
            rf_core::sort::natural_cmp(&a.file_name().unwrap_or_default().to_string_lossy(), &b.file_name().unwrap_or_default().to_string_lossy())
        });
        out.truncate(limit);
        out
    }

    /// `~` and `~/...` with the user's folder, as a shell and the address bar read them; any other
    /// text (another user's `~name`, a path) is kept as it is.
    fn expand_home(input: &str, home: &str) -> String {
        let home = home.trim_end_matches('/');
        if home.is_empty() {
            return input.to_string();
        }
        match input.strip_prefix('~') {
            Some("") => home.to_string(),
            Some(rest) if rest.starts_with('/') => format!("{home}{rest}"),
            _ => input.to_string(),
        }
    }
    pub fn completable(p: &str) -> bool { p.starts_with('/') || p.starts_with('~') }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn scratch(name: &str) -> PathBuf {
            let d = std::env::temp_dir().join(format!("rf-complete-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            d
        }

        #[test]
        fn typed_paths_complete_to_their_folders() {
            let base = scratch("dirs");
            for dir in ["Alpha", "alphabet", "Beta", ".hidden"] {
                std::fs::create_dir_all(base.join(dir)).unwrap();
            }
            std::fs::write(base.join("Alpha.txt"), b"x").unwrap();

            let names = |input: &str, limit: usize, hidden: bool| -> Vec<String> {
                complete_dirs(input, limit, hidden).iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect()
            };
            assert_eq!(names(&format!("{}/Al", base.display()), 10, false), ["Alpha", "alphabet"], "prefix in any case, files left out");
            assert_eq!(names(&format!("{}/", base.display()), 10, false), ["Alpha", "alphabet", "Beta"], "hidden folders only when asked");
            assert!(names(&format!("{}/", base.display()), 10, true).contains(&".hidden".to_string()));
            assert_eq!(names(&format!("{}/", base.display()), 2, true).len(), 2, "the limit is kept");
            std::os::unix::fs::symlink(base.join("Alpha"), base.join("link")).unwrap();
            assert!(names(&format!("{}/li", base.display()), 10, false).contains(&"link".to_string()), "a link to a folder completes too");
            assert!(complete_dirs("relative/Al", 5, false).is_empty());
            assert!(complete_dirs(&format!("{}/missing/", base.display()), 5, false).is_empty());
            assert!(complete_dirs(&format!("{}/Al", base.display()), 0, false).is_empty(), "no limit, nothing");
            std::fs::remove_dir_all(&base).unwrap();
        }

        /// Issue 2909: a typed dot means the hidden folders are what is asked for. With
        /// hidden items off the rest stay out, but ".con" completes ".config".
        #[test]
        fn a_typed_dot_completes_hidden_folders() {
            let base = scratch("hidden-prefix");
            std::fs::create_dir_all(base.join(".config")).unwrap();
            std::fs::create_dir_all(base.join("config")).unwrap();
            let names = |input: &str| -> Vec<String> {
                complete_dirs(input, 10, false).iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect()
            };
            assert_eq!(names(&format!("{}/.con", base.display())), [".config"], "the dot asks for the hidden one");
            assert_eq!(names(&format!("{}/con", base.display())), ["config"], "without it hidden folders stay out");
            std::fs::remove_dir_all(&base).unwrap();
        }

        #[test]
        fn a_tilde_is_the_home_folder() {
            assert_eq!(expand_home("~/Pictures", "/home/ada"), "/home/ada/Pictures");
            assert_eq!(expand_home("~", "/home/ada"), "/home/ada");
            assert_eq!(expand_home("~", "/home/ada/"), "/home/ada");
            assert_eq!(expand_home("/tmp/x", "/home/ada"), "/tmp/x");
            assert_eq!(expand_home("~other/x", "/home/ada"), "~other/x");
            assert_eq!(expand_home("~/x", ""), "~/x", "no home known: as typed");
        }
    }
}

pub mod datefmt {
    use chrono::{DateTime, Local};

    pub fn short_date_time(dt: &DateTime<Local>) -> Option<String> {
        Some(dt.format("%Y-%m-%d %H:%M").to_string())
    }
    pub fn short_date(dt: &DateTime<Local>) -> Option<String> {
        Some(dt.format("%Y-%m-%d").to_string())
    }
}

pub mod design {
    use std::path::Path;

    pub const EXTENSIONS: &[&str] = &[
        "cdr", "cdrt", "ai", "eps", "epsf", "fig", "kra", "ora", "sketch", "xd", "xmind", "pdn", "pip", "pix", "procreate",
    ];
    pub fn is_design_ext(ext: &str) -> bool {
        EXTENSIONS.iter().any(|e| e.eq_ignore_ascii_case(ext))
    }
    pub fn sniff(_ext: &str, _head: &[u8]) -> bool { false }
    pub fn preview(_path: &Path) -> Option<image::RgbaImage> { None }
}

pub mod dialogs {
    use std::path::{Path, PathBuf};

    pub enum Pick<'a> {
        Folder,
        File { filters: &'a [(&'a str, &'a str)] },
        Save { filters: &'a [(&'a str, &'a str)], default_name: &'a str },
    }

    /// The desktop's own chooser: zenity (GTK) or, on KDE, kdialog. Issue 2: as a stub every "Choose a folder" (Ferry's folder
    /// for received files among them) did nothing on Linux. None when cancelled or when neither program is there.
    pub fn pick(_owner: isize, title: &str, kind: Pick<'_>) -> Option<PathBuf> {
        let out = if crate::on_path("zenity") {
            let mut c = std::process::Command::new("zenity");
            c.args(["--file-selection", &format!("--title={title}")]);
            match &kind {
                Pick::Folder => {
                    c.arg("--directory");
                }
                Pick::File { filters } => {
                    c.args(zenity_filters(filters));
                }
                Pick::Save { filters, default_name } => {
                    c.args(["--save", "--confirm-overwrite", &format!("--filename={default_name}")]).args(zenity_filters(filters));
                }
            }
            c.output().ok()?
        } else if crate::on_path("kdialog") {
            let mut c = std::process::Command::new("kdialog");
            c.args(["--title", title]);
            match &kind {
                Pick::Folder => c.args(["--getexistingdirectory", "."]),
                Pick::File { .. } => c.args(["--getopenfilename", "."]),
                Pick::Save { default_name, .. } => c.args(["--getsavefilename", default_name]),
            };
            c.output().ok()?
        } else {
            log::warn!("pick: neither zenity nor kdialog is installed");
            return None;
        };
        let path = String::from_utf8_lossy(&out.stdout).trim_end_matches(['\r', '\n']).to_string();
        (out.status.success() && !path.is_empty()).then(|| PathBuf::from(path))
    }
    /// Windows' filters ("Pictures", "*.png;*.jpg") as zenity's ("--file-filter=Pictures | *.png *.jpg").
    fn zenity_filters(filters: &[(&str, &str)]) -> Vec<String> {
        filters.iter().map(|(name, pattern)| format!("--file-filter={name} | {}", pattern.replace(';', " "))).collect()
    }
    #[cfg(test)]
    #[test]
    fn filters_are_written_the_zenity_way() {
        assert_eq!(zenity_filters(&[("Pictures", "*.png;*.jpg")]), vec!["--file-filter=Pictures | *.png *.jpg".to_string()]);
    }
    // Start at sign-in is XDG Autostart (hallazgo 20): a desktop entry in `$XDG_CONFIG_HOME/autostart`, which the session reads
    // at login. The switch shows the file's state, not a stored flag. The app starts with a window (no `--background`: Linux has
    // no tray yet to open a windowless one from).
    const AUTOSTART_NAME: &str = "rustyfiles";

    /// The autostart file of `name` under the config folder `config`.
    fn autostart_file(config: &Path, name: &str) -> PathBuf {
        config.join("autostart").join(format!("{}.desktop", name.to_ascii_lowercase()))
    }

    /// A name that is one plain file name and one line of text: it goes into a path and into `Name=`.
    fn autostart_name_ok(name: &str) -> bool {
        !name.is_empty() && !name.starts_with('.') && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ' '))
    }

    /// The entry: `Hidden` and `X-GNOME-Autostart-enabled` say it is on (a desktop's own switch can turn either one off).
    /// `X-RustyFiles` marks it as ours, so turning the switch off never deletes somebody else's file.
    fn autostart_text(name: &str, exe: &Path, args: &[&str], on: bool) -> String {
        let mut exec = crate::default_fm::exec_quote(&exe.to_string_lossy());
        for a in args {
            exec.push(' ');
            exec.push_str(&crate::default_fm::exec_quote(a));
        }
        format!("[Desktop Entry]\nType=Application\nName={name}\nExec={exec}\nIcon=rustyfiles\nTerminal=false\nHidden={h}\nX-GNOME-Autostart-enabled={on}\nX-RustyFiles=true\n", h = !on)
    }

    /// The `key=value` lines of the `[Desktop Entry]` group alone (a later group may repeat a key with another meaning).
    fn desktop_entry_value(text: &str, key: &str) -> Option<String> {
        let mut inside = false;
        for l in text.lines() {
            let l = l.trim();
            if l.starts_with('[') {
                inside = l == "[Desktop Entry]";
            } else if inside && let Some((k, v)) = l.split_once('=') && k.trim() == key {
                return Some(v.trim().to_string());
            }
        }
        None
    }

    /// Whether `text` starts the program at sign-in: an entry with an `Exec`, not `Hidden`, not `X-GNOME-Autostart-enabled=false`.
    /// An empty or damaged file starts nothing.
    fn autostart_text_enabled(text: &str) -> bool {
        let value = |k: &str| desktop_entry_value(text, k).map(|v| v.to_ascii_lowercase());
        desktop_entry_value(text, "Exec").is_some_and(|e| !e.is_empty()) && value("Hidden").as_deref() != Some("true") && value("X-GNOME-Autostart-enabled").as_deref() != Some("false")
    }

    /// Whether the file is the entry this program wrote: our mark, or an `Exec` that names `exe`.
    fn autostart_is_ours(text: &str, exe: &Path) -> bool {
        if desktop_entry_value(text, "X-RustyFiles").as_deref() == Some("true") {
            return true;
        }
        let exe = exe.file_name().and_then(|n| n.to_str()).unwrap_or("");
        !exe.is_empty() && desktop_entry_value(text, "Exec").is_some_and(|e| e.contains(exe))
    }

    /// The system folders of autostart entries (`$XDG_CONFIG_DIRS`, default `/etc/xdg`).
    fn autostart_system_dirs() -> Vec<PathBuf> {
        let dirs = std::env::var("XDG_CONFIG_DIRS").ok().filter(|d| !d.is_empty()).unwrap_or_else(|| "/etc/xdg".to_string());
        std::env::split_paths(&dirs).map(|d| d.join("autostart")).collect()
    }

    fn autostart_enabled_in(config: &Path, system: &[PathBuf], name: &str) -> bool {
        // the user's file wins over a system one of the same name
        if let Ok(t) = std::fs::read_to_string(autostart_file(config, name)) {
            return autostart_text_enabled(&t);
        }
        let file = format!("{}.desktop", name.to_ascii_lowercase());
        system.iter().any(|d| std::fs::read_to_string(d.join(&file)).is_ok_and(|t| autostart_text_enabled(&t)))
    }

    fn set_autostart_in(config: &Path, system: &[PathBuf], name: &str, exe: &Path, args: &[&str], on: bool) -> anyhow::Result<()> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        anyhow::ensure!(autostart_name_ok(name), "not a name for a startup entry: {name:?}");
        let file = autostart_file(config, name);
        let existing = std::fs::read_to_string(&file).ok();
        if let Some(t) = &existing
            && !autostart_is_ours(t, exe)
        {
            anyhow::bail!("{} is not an entry of this program; it was left as it is", file.display());
        }
        let dir = file.parent().ok_or_else(|| anyhow::anyhow!("no autostart folder"))?;
        let in_system = system.iter().any(|d| d.join(format!("{}.desktop", name.to_ascii_lowercase())).is_file());
        if !on && !in_system {
            return match std::fs::remove_file(&file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(anyhow::anyhow!("{}: {e}", file.display())),
                _ => Ok(()),
            };
        }
        // a system entry cannot be removed: the user's file of the same name hides it (XDG Autostart)
        std::fs::create_dir_all(dir).map_err(|e| anyhow::anyhow!("{}: {e}", dir.display()))?;
        // written beside the file under a name nobody can guess, and renamed over it, so a session starting at that moment
        // reads the old entry or the new one
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let tmp = dir.join(format!(".{}.{}.{nanos}.tmp", name.to_ascii_lowercase(), std::process::id()));
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o644).open(&tmp).map_err(|e| anyhow::anyhow!("{}: {e}", tmp.display()))?;
        let wrote = f.write_all(autostart_text(name, exe, args, on).as_bytes());
        drop(f);
        wrote.map_err(|e| anyhow::anyhow!("{}: {e}", tmp.display())).and_then(|_| {
            std::fs::rename(&tmp, &file).map_err(|e| anyhow::anyhow!("{}: {e}", file.display()))
        }).inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
    }

    pub fn starts_with_windows() -> bool { starts_with_windows_as(AUTOSTART_NAME) }
    pub fn starts_with_windows_as(name: &str) -> bool { dirs::config_dir().is_some_and(|c| autostart_enabled_in(&c, &autostart_system_dirs(), name)) }
    pub fn set_start_with_windows(exe: &Path, on: bool) -> anyhow::Result<()> { set_start_with_windows_as(AUTOSTART_NAME, exe, &[], on) }
    pub fn set_sign_in_task(_exe: &Path, _on: bool) -> std::io::Result<()> { Ok(()) }
    pub fn set_start_with_windows_as(name: &str, exe: &Path, args: &[&str], on: bool) -> anyhow::Result<()> {
        let config = dirs::config_dir().ok_or_else(|| anyhow::anyhow!("no config folder"))?;
        set_autostart_in(&config, &autostart_system_dirs(), name, exe, args, on)
    }

    #[cfg(test)]
    mod autostart_tests {
        use super::*;

        #[test]
        fn autostart_is_a_desktop_entry_that_the_switch_reads_back() {
            let home = std::env::temp_dir().join(format!("rf-autostart-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&home);
            let config = home.join(".config");
            let exe = Path::new("/opt/my apps/$rusty\"files");
            let none: Vec<PathBuf> = vec![];
            assert!(!autostart_enabled_in(&config, &none, "rustyfiles"));
            set_autostart_in(&config, &none, "rustyfiles", exe, &[], true).unwrap();
            let file = config.join("autostart/rustyfiles.desktop");
            let text = std::fs::read_to_string(&file).unwrap();
            assert!(text.contains("Exec=\"/opt/my apps/\\\\$rusty\\\\\"files\"\n"), "{text}");
            assert!(text.contains("X-GNOME-Autostart-enabled=true"));
            assert!(autostart_enabled_in(&config, &none, "rustyfiles"));
            // the desktop's own switch turns it off by Hidden, or by the GNOME key: the box follows
            std::fs::write(&file, text.replace("Hidden=false", "Hidden=true")).unwrap();
            assert!(!autostart_enabled_in(&config, &none, "rustyfiles"));
            std::fs::write(&file, text.replace("enabled=true", "enabled=false")).unwrap();
            assert!(!autostart_enabled_in(&config, &none, "rustyfiles"));
            // rewriting turns it on again, and off removes the file; off twice is no error
            set_autostart_in(&config, &none, "rustyfiles", exe, &["--x"], true).unwrap();
            assert!(autostart_enabled_in(&config, &none, "rustyfiles"));
            assert!(std::fs::read_to_string(&file).unwrap().contains("\" \"--x\"\n"));
            set_autostart_in(&config, &none, "rustyfiles", exe, &[], false).unwrap();
            assert!(!file.exists());
            set_autostart_in(&config, &none, "rustyfiles", exe, &[], false).unwrap();
            // no temporary file is left behind
            assert_eq!(std::fs::read_dir(config.join("autostart")).unwrap().count(), 0);
            // a config folder that cannot be made is an error the caller shows
            std::fs::write(home.join("blocker"), "").unwrap();
            assert!(set_autostart_in(&home.join("blocker"), &none, "rustyfiles", exe, &[], true).is_err());
            let _ = std::fs::remove_dir_all(&home);
        }

        #[test]
        fn autostart_leaves_other_peoples_files_and_hides_system_ones() {
            let home = std::env::temp_dir().join(format!("rf-autostart2-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&home);
            let config = home.join(".config");
            let sys = home.join("etc/autostart");
            std::fs::create_dir_all(config.join("autostart")).unwrap();
            std::fs::create_dir_all(&sys).unwrap();
            let exe = Path::new("/opt/rustyfiles");
            // somebody else's file of that name is neither read as ours nor deleted nor overwritten
            let other = config.join("autostart/rustyfiles.desktop");
            std::fs::write(&other, "[Desktop Entry]\nType=Application\nExec=/usr/bin/other\n").unwrap();
            assert!(set_autostart_in(&config, &[], "rustyfiles", exe, &[], false).is_err());
            assert!(set_autostart_in(&config, &[], "rustyfiles", exe, &[], true).is_err());
            assert!(std::fs::read_to_string(&other).unwrap().contains("/usr/bin/other"));
            std::fs::remove_file(&other).unwrap();
            // a system entry is turned off by a Hidden file of the user's, not by deleting
            std::fs::write(sys.join("rustyfiles.desktop"), autostart_text("rustyfiles", exe, &[], true)).unwrap();
            let sysd = vec![sys.clone()];
            assert!(autostart_enabled_in(&config, &sysd, "rustyfiles"));
            set_autostart_in(&config, &sysd, "rustyfiles", exe, &[], false).unwrap();
            assert!(other.exists());
            assert!(!autostart_enabled_in(&config, &sysd, "rustyfiles"));
            assert!(sys.join("rustyfiles.desktop").exists());
            // names that are not one plain name are refused
            for bad in ["", "../x", "a/b", "a\nExec=evil", ".hid"] {
                assert!(set_autostart_in(&config, &[], bad, exe, &[], true).is_err(), "{bad:?}");
            }
            // an empty or damaged file, and a key outside [Desktop Entry], start nothing
            assert!(!autostart_text_enabled(""));
            assert!(!autostart_text_enabled("garbage"));
            assert!(!autostart_text_enabled("[Desktop Entry]\nHidden=false\n"));
            assert!(autostart_text_enabled("[Desktop Entry]\nExec=x\n[Desktop Action a]\nHidden=true\n"));
            let _ = std::fs::remove_dir_all(&home);
        }
    }
}

pub mod diskusage {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU64};

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Metric { Logical, OnDisk }

    #[derive(Default)]
    pub struct Progress {
        pub entries: AtomicU64,
        pub bytes: AtomicU64,
    }

    #[derive(Clone)]
    pub struct DiskTree {
        root: PathBuf,
    }

    impl DiskTree {
        pub fn build(root: &Path, _cancel: &AtomicBool, _progress: &Progress) -> DiskTree {
            DiskTree { root: root.to_path_buf() }
        }
        pub fn root_path(&self) -> &Path { &self.root }
        pub fn len(&self) -> usize { 0 }
        pub fn is_empty(&self) -> bool { true }
        pub fn cancelled(&self) -> bool { false }
        pub fn skipped(&self) -> u32 { 0 }
        pub fn memory(&self) -> usize { 0 }
        pub fn name(&self, _i: u32) -> &str { "" }
        pub fn is_dir(&self, _i: u32) -> bool { false }
        pub fn parent(&self, _i: u32) -> Option<u32> { None }
        pub fn size(&self, _i: u32) -> u64 { 0 }
        pub fn allocated(&self, _i: u32) -> u64 { 0 }
        pub fn weight(&self, _i: u32, _m: Metric) -> u64 { 0 }
        pub fn files(&self, _i: u32) -> u32 { 0 }
        pub fn children(&self, _i: u32) -> impl Iterator<Item = u32> + '_ { 0..0 }
        pub fn remove(&mut self, _i: u32) {}
        pub fn lies_in(&self, _i: u32, _dir: u32) -> bool { false }
        pub fn sorted_children(&self, _i: u32, _m: Metric) -> Vec<u32> { Vec::new() }
        pub fn path(&self, _i: u32) -> PathBuf { self.root.clone() }
        pub fn find(&self, _path: &Path) -> Option<u32> { None }
    }

    pub struct DiskScan {
        root: PathBuf,
        done: std::sync::atomic::AtomicBool,
    }

    impl DiskScan {
        pub fn start(root: PathBuf) -> DiskScan {
            DiskScan { root, done: std::sync::atomic::AtomicBool::new(false) }
        }
        pub fn start_with(root: PathBuf, _fast: impl FnOnce(&Path, &std::sync::atomic::AtomicBool, &Progress) -> Option<DiskTree> + Send + 'static) -> DiskScan {
            Self::start(root)
        }
        pub fn progress(&self) -> (u64, u64) { (0, 0) }
        pub fn take(&self) -> Option<DiskTree> {
            if !self.done.swap(true, std::sync::atomic::Ordering::Relaxed) {
                Some(DiskTree { root: self.root.clone() })
            } else {
                None
            }
        }
        pub fn cancel(&self) {}
    }
}

pub mod docs {
    use std::path::Path;

    pub mod binary {}

    pub enum Doc {
        Markdown(String),
        Html(String),
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Kind { Docx, Xlsx, Pptx, Odf, Rtf, Html, Sqlite, Minidump, Prefetch }

    pub type Tr<'a> = &'a dyn Fn(&'static str) -> String;

    pub fn kind_of(_ext: &str, _head: &[u8]) -> Option<Kind> { None }
    pub fn read(_path: &Path, _kind: Kind, _tr: Tr) -> anyhow::Result<Doc> {
        anyhow::bail!("document preview not implemented on Linux yet")
    }
}

pub mod drives {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};

    static HIDDEN_MASK: AtomicU32 = AtomicU32::new(0);

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum DriveKind { Fixed, Removable, Network, Optical, RamDisk, Unknown }

    #[derive(Debug, Clone)]
    pub struct Drive {
        pub root: PathBuf,
        pub letter: char,
        pub label: String,
        pub kind: DriveKind,
        pub total: u64,
        pub free: u64,
        pub fs: String,
        pub external: bool,
        /// Listed but not mounted (an unmounted partition, a card reader with no card), as on Windows.
        pub no_media: bool,
    }

    impl Drive {
        pub fn display_name(&self) -> String {
            if self.label.is_empty() {
                self.root.display().to_string()
            } else {
                self.label.clone()
            }
        }
        pub fn used_fraction(&self) -> f32 {
            if self.total == 0 { return 0.0; }
            (self.total.saturating_sub(self.free) as f64 / self.total as f64) as f32
        }
    }

    pub fn letter_bit(letter: char) -> Option<u32> {
        let up = letter.to_ascii_uppercase();
        if up.is_ascii_uppercase() { Some(1u32 << (up as u32 - 'A' as u32)) } else { None }
    }
    pub fn mask_of_letters<S: AsRef<str>>(letters: &[S]) -> u32 {
        letters.iter().filter_map(|s| s.as_ref().chars().next().and_then(letter_bit)).fold(0, |a, b| a | b)
    }
    pub fn letters_of_mask(mask: u32) -> Vec<char> {
        (0..26).filter(|i| mask & (1 << i) != 0).map(|i| (b'A' + i) as char).collect()
    }
    pub fn set_hidden(mask: u32) { HIDDEN_MASK.store(mask, Ordering::Relaxed); }
    pub fn hidden() -> u32 { HIDDEN_MASK.load(Ordering::Relaxed) }
    pub fn policy_hidden() -> u32 { 0 }
    pub fn visible_drives() -> Vec<Drive> {
        let hidden = hidden();
        list_drives().into_iter().filter(|d| letter_bit(d.letter).is_none_or(|b| hidden & b == 0)).collect()
    }
    pub fn letter_present(letter: char) -> bool { list_drives().iter().any(|d| d.letter.eq_ignore_ascii_case(&letter)) }

    /// The mounted and mountable volumes (crate::devices: sysfs, udev and mountinfo).
    pub fn list_drives() -> Vec<Drive> { crate::devices::drives().into_iter().map(|(d, _)| d).collect() }

    pub fn share_label(_share: &str) -> Option<String> { None }
    pub fn mapped_label(_share: &str) -> Option<String> { None }
    pub fn set_mapped_label(_share: &str, _label: &str) -> std::io::Result<()> { Ok(()) }
    pub fn share_of(_letter: char) -> Option<String> { None }
    pub fn mapped_drives() -> Vec<(char, String)> { Vec::new() }
    fn volume_of(p: &Path) -> Option<crate::devices::Volume> {
        // the volume whose mount point is the longest prefix of the path
        crate::devices::scan().into_iter().filter(|v| v.mount.as_ref().is_some_and(|m| p.starts_with(m))).max_by_key(|v| v.mount.as_ref().map_or(0, |m| m.as_os_str().len()))
    }
    pub fn is_network_path(p: &Path) -> bool { volume_of(p).is_some_and(|v| v.network) }
    pub fn external_bus(letter: char) -> bool { list_drives().iter().any(|d| d.letter.eq_ignore_ascii_case(&letter) && d.external) }
    pub fn is_removable(path: &Path) -> bool { volume_of(path).is_some_and(|v| v.removable) }
    pub fn slow_to_read(path: &Path) -> bool { volume_of(path).is_some_and(|v| v.network || v.rotational) }
    pub fn drive_mask() -> u32 { crate::devices::mask() }
    pub fn space_of(root: &Path) -> Option<(u64, u64)> { crate::devices::free_and_total(root) }
    pub fn label_and_fs_of(_root: &Path) -> Option<(String, String)> { None }
    pub fn seek_penalty(path: &Path) -> Option<bool> { volume_of(path).filter(|v| !v.network).map(|v| v.rotational) }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Bus { Nvme, Sata, Usb, Sd, Raid, Spaces, Scsi, Virtual, Other(u32) }

    #[derive(Debug, Clone, Default)]
    pub struct DiskInfo {
        pub bus: Option<Bus>,
        pub model: Option<String>,
        pub seek_penalty: Option<bool>,
        pub removable: bool,
        pub host_memory_buffer_kib: Option<(u32, u32)>,
    }

    impl DiskInfo {
        pub fn dramless(&self) -> Option<bool> { None }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
    pub enum DiskKind { Hdd, SataSsd, NvmeSsd, DramlessSsd, UsbStick, Network, Unknown }

    impl DiskKind {
        pub const CHOICES: [DiskKind; 6] = [
            DiskKind::Hdd, DiskKind::SataSsd, DiskKind::NvmeSsd, DiskKind::DramlessSsd, DiskKind::UsbStick, DiskKind::Network,
        ];
    }

    pub fn disk_info(path: &Path) -> DiskInfo {
        let Some(v) = volume_of(path) else { return DiskInfo::default() };
        let bus = if v.network { None } else if v.usb { Some(Bus::Usb) } else if v.disk.starts_with("nvme") { Some(Bus::Nvme) } else if v.disk.starts_with("mmcblk") { Some(Bus::Sd) } else if v.disk.starts_with("sd") { Some(Bus::Sata) } else { Some(Bus::Other(0)) };
        DiskInfo { bus, model: (!v.model.is_empty()).then(|| v.model.clone()), seek_penalty: (!v.network).then_some(v.rotational), removable: v.removable, host_memory_buffer_kib: None }
    }
    pub fn disk_kind(path: &Path) -> DiskKind {
        if volume_of(path).is_some_and(|v| v.network) { return DiskKind::Network; }
        kind_from(&disk_info(path))
    }
    pub fn kind_from(i: &DiskInfo) -> DiskKind {
        match (i.bus, i.seek_penalty) {
            (Some(Bus::Usb | Bus::Sd), Some(false)) if i.removable => DiskKind::UsbStick,
            (_, Some(true)) => DiskKind::Hdd,
            (Some(Bus::Nvme), _) => DiskKind::NvmeSsd,
            (Some(_), Some(false)) => DiskKind::SataSsd,
            _ => DiskKind::Unknown,
        }
    }
}

pub mod editors {
    use std::path::{Path, PathBuf};

    #[derive(Debug, Clone)]
    pub struct Editor {
        pub name: &'static str,
        pub exe: PathBuf,
    }

    pub fn peek() -> (Vec<Editor>, bool) { (Vec::new(), true) }
    pub fn refresh() -> bool { false }
    pub fn installed() -> Vec<Editor> { Vec::new() }
    pub fn name_of(list: &[Editor], exe: &Path) -> Option<&'static str> {
        list.iter().find(|e| e.exe == exe).map(|e| e.name)
    }
    pub fn registered_program(_name: &str, _exe: &str) -> Option<PathBuf> { None }
}

pub mod elf {
    use std::path::Path;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Kind { Unknown, Relocatable, Executable, Shared, Core }

    #[derive(Debug, Clone)]
    pub struct ElfInfo {
        pub bits: u8,
        pub little_endian: bool,
        pub machine: String,
        pub kind: Kind,
        pub os: Option<&'static str>,
        pub interpreter: Option<String>,
        pub soname: Option<String>,
        pub needed: Vec<String>,
    }

    pub fn is_elf(_path: &Path) -> bool { false }
    pub fn info(_path: &Path) -> Option<ElfInfo> { None }
    pub fn parse(_b: &[u8]) -> Option<ElfInfo> { None }
}

pub mod encoding {
    pub fn legacy_ansi_codepage() -> u32 { 65001 }
    pub fn decode_text(raw: &[u8]) -> String { String::from_utf8_lossy(raw).into_owned() }
    pub fn user_locale_is_turkish() -> bool {
        ["LC_ALL", "LC_COLLATE", "LANG"]
            .iter()
            .filter_map(|k| std::env::var(k).ok())
            .find(|v| !v.is_empty())
            .is_some_and(|v| v.to_ascii_lowercase().starts_with("tr"))
    }
}

pub mod fastcopy {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::SystemTime;
    use crate::drives::DiskKind;
    use crate::fileops::{Tracker, Transfer};

    pub static DROP_WSL_ZONE: AtomicBool = AtomicBool::new(false);
    pub const NOT_VERIFIED: &str = "Unverified files";
    pub const VERIFYING: &str = "Verifying…";

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Verify { Off, Quick, Full }

    #[derive(Debug, Clone)]
    pub struct Conflict {
        pub src: PathBuf,
        pub dst: PathBuf,
        pub src_dir: bool,
        pub dst_dir: bool,
        pub src_size: u64,
        pub dst_size: u64,
        pub src_time: Option<SystemTime>,
        pub dst_time: Option<SystemTime>,
    }

    impl Conflict {
        pub fn mismatched(&self) -> bool { self.src_dir != self.dst_dir }
    }

    /// As on Windows: `As` is "keep both" under a name the user typed.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Resolve { Replace, Skip, KeepBoth, As(String) }

    #[derive(Debug, Clone, Default)]
    pub struct Outcome {
        pub undo: Vec<(PathBuf, PathBuf)>,
        pub failed: Vec<(PathBuf, PathBuf)>,
        pub whole: Vec<PathBuf>,
    }

    #[derive(Debug, Clone)]
    pub struct Interrupted {
        pub journal: PathBuf,
        pub kind: Transfer,
        pub verify: Verify,
        pub sources: Vec<PathBuf>,
        pub dest: PathBuf,
        pub files: usize,
        pub done: usize,
    }

    pub fn on_wsl(_p: &Path) -> bool { false }
    pub fn set_journal_dir(_dir: PathBuf) {}
    pub fn interrupted() -> Vec<Interrupted> { Vec::new() }
    pub fn discard(_journal: &Path) {}
    pub fn resume(_journal: &Path, _tracker: Arc<Tracker>) -> anyhow::Result<bool> { Ok(false) }
    pub fn set_disk_overrides(_list: Vec<(String, DiskKind)>) {}
    pub fn kind_for(_p: &Path) -> DiskKind { DiskKind::Unknown }
    pub fn threads_for_kind(_kind: DiskKind, _cores: usize) -> usize { 1 }
    pub fn copy(sources: &[PathBuf], dest_dir: &Path, tracker: &Tracker, _threads: usize) -> Outcome {
        let before = tracker.results.lock().unwrap().len();
        let ok = crate::ops::transfer(Transfer::Copy, sources, dest_dir, tracker).is_ok();
        let undo = tracker.results.lock().unwrap()[before..].to_vec();
        let failed = if ok { Vec::new() } else { tracker.failures.lock().unwrap().iter().filter_map(|(_, p)| p.clone().map(|p| (p, dest_dir.to_path_buf()))).collect() };
        Outcome { undo, failed, whole: Vec::new() }
    }
    pub fn transfer(kind: Transfer, sources: &[PathBuf], dest_dir: &Path, tracker: Arc<Tracker>) -> anyhow::Result<bool> {
        crate::ops::transfer(kind, sources, dest_dir, &tracker)
    }
}

pub mod fastdelete {
    use std::path::PathBuf;
    use std::sync::Arc;
    use crate::fileops::Tracker;

    pub fn delete_permanent(paths: &[PathBuf], tracker: Arc<Tracker>, _threads: usize) -> anyhow::Result<bool> {
        crate::ops::delete_permanent(paths, &tracker)
    }
    pub fn delete_without_shell(paths: &[PathBuf], tracker: Arc<Tracker>, _threads: usize) -> anyhow::Result<bool> {
        crate::ops::delete_permanent(paths, &tracker)
    }
    pub fn remove_verified(_files: &[PathBuf], _dirs: &[PathBuf]) -> bool { false }
    pub fn threads_for(_paths: &[PathBuf]) -> usize { 1 }
}

pub mod fastrecycle {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use crate::fileops::Tracker;

    pub fn info_bytes(_size: u64, _deleted: u64, _original: &str) -> Vec<u8> { Vec::new() }
    pub fn bin_names(_item: &Path, _six: &str) -> (String, String) { (String::new(), String::new()) }
    pub fn recycle(paths: &[PathBuf], _tracker: &Arc<Tracker>) -> Vec<PathBuf> { paths.to_vec() }
    pub fn bin_refuses_any(_paths: &[PathBuf]) -> bool { false }
}

pub mod fileactions {
    use std::path::{Path, PathBuf};

    pub fn is_image(p: &Path) -> bool {
        p.extension().and_then(|e| e.to_str()).is_some_and(|e| {
            matches!(e.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg" | "bmp" | "webp" | "gif")
        })
    }
    pub fn is_font(p: &Path) -> bool {
        p.extension().and_then(|e| e.to_str()).is_some_and(|e| {
            matches!(e.to_ascii_lowercase().as_str(), "ttf" | "otf" | "ttc" | "woff" | "woff2")
        })
    }
    /// Whether the file is an ELF binary or a script with an execute bit: it reads the disk (the file's first bytes), so it runs on a
    /// thread of its own (a network or FUSE mount that is slow must not stop the window).
    fn looks_runnable(p: &Path) -> bool {
        use std::os::unix::fs::PermissionsExt;
        use std::io::Read;
        // (every file on a FAT, exFAT or NTFS volume has its execute bits: a program is an ELF binary or a script with a `#!` line)
        let program = || {
            let mut head = [0u8; 4];
            std::fs::File::open(p).and_then(|mut f| f.read_exact(&mut head)).is_ok() && (head == *b"\x7fELF" || head[..2] == *b"#!")
        };
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0) && program() && crate::shell::may_run_elevated(p)
    }

    /// A program that can be run as administrator, only where pkexec is there. The answer comes from a cache that a thread fills,
    /// so the call (made while a menu is built, on the interface thread) never touches the disk: a file not seen before says
    /// "no" this time and the right answer the next time the menu opens.
    pub fn is_runnable(p: &Path) -> bool {
        use std::collections::HashMap;
        use std::sync::{Mutex, OnceLock};
        use std::time::{Duration, Instant};
        if !crate::shell::admin_available() {
            return false;
        }
        // (the answer, when it was found; None while a thread is working on it)
        type Cache = Mutex<HashMap<PathBuf, (bool, Option<Instant>)>>;
        static CACHE: OnceLock<Cache> = OnceLock::new();
        let cache = CACHE.get_or_init(Default::default);
        let mut map = cache.lock().unwrap_or_else(|e| e.into_inner());
        let known = map.get(p).copied();
        let stale = known.is_none_or(|(_, at)| at.is_some_and(|t| t.elapsed() > Duration::from_secs(10)));
        if stale {
            if map.len() > 512 {
                map.clear();
            }
            map.insert(p.to_path_buf(), (known.is_some_and(|k| k.0), None));
            let path = p.to_path_buf();
            std::thread::spawn(move || {
                let ok = looks_runnable(&path);
                CACHE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner()).insert(path, (ok, Some(Instant::now())));
            });
        }
        known.is_some_and(|k| k.0)
    }
    pub fn is_msi(_p: &Path) -> bool { false }
    pub fn is_disk_image(p: &Path) -> bool {
        p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("iso"))
    }
    pub fn has_verb(_p: &Path, _verb: &str) -> bool { false }
    pub fn has_drop_handler(_p: &Path) -> bool { false }

    /// One program that puts a picture on the background, with its arguments.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct WallpaperCommand {
        pub program: String,
        pub args: Vec<String>,
    }

    /// The desktops the session names, lower case, each once, in the order they are named: `XDG_CURRENT_DESKTOP` is a
    /// colon-separated list ("ubuntu:GNOME"), `XDG_SESSION_DESKTOP` and `DESKTOP_SESSION` name one each ("plasma", "xfce").
    /// A full path in `DESKTOP_SESSION` ("/usr/share/xsessions/plasma") gives its last part. Pure.
    pub fn desktop_names(current: Option<&str>, session: Option<&str>, desktop_session: Option<&str>) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for text in [current, session, desktop_session].into_iter().flatten() {
            for name in text.split([':', ';']) {
                let name = name.rsplit('/').next().unwrap_or(name).trim().to_lowercase();
                if !name.is_empty() && !out.contains(&name) {
                    out.push(name);
                }
            }
        }
        out
    }

    /// `path` as a `file://` URI, the form the GSettings schemas take: everything outside the unreserved characters is
    /// percent-encoded (`%20` for a space, the UTF-8 bytes of a Turkish letter), so a picture whose name has spaces or non-ASCII
    /// letters still reaches the desktop. Pure.
    pub fn file_uri(path: &Path) -> String {
        let mut out = String::from("file://");
        for &b in path.as_os_str().as_encoded_bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
        out
    }

    /// The programs to run to put `path` on the background, in order: the desktop's own tool, else a generic X11 one. `has` says
    /// whether a program is in $PATH. Empty when nothing here can do it. Pure: nothing runs.
    pub fn wallpaper_commands(path: &Path, desktops: &[String], has: &dyn Fn(&str) -> bool) -> Vec<WallpaperCommand> {
        let plain = path.display().to_string();
        let uri = file_uri(path);
        let named = |names: &[&str]| desktops.iter().any(|d| names.contains(&d.as_str()));
        let cmd = |program: &str, args: &[&str]| WallpaperCommand {
            program: program.into(),
            args: args.iter().map(|a| a.to_string()).collect(),
        };
        let mut out: Vec<WallpaperCommand> = Vec::new();
        if named(&["gnome", "ubuntu", "unity", "budgie", "pantheon", "pop"]) && has("gsettings") {
            // both the light and the dark picture: without the second, a desktop in dark mode keeps its old one
            out.push(cmd("gsettings", &["set", "org.gnome.desktop.background", "picture-uri", &uri]));
            out.push(cmd("gsettings", &["set", "org.gnome.desktop.background", "picture-uri-dark", &uri]));
        } else if named(&["cinnamon"]) && has("gsettings") {
            out.push(cmd("gsettings", &["set", "org.cinnamon.desktop.background", "picture-uri", &uri]));
        } else if named(&["mate"]) && has("gsettings") {
            out.push(cmd("gsettings", &["set", "org.mate.background", "picture-filename", &plain]));
        } else if named(&["kde", "plasma"]) && has("qdbus") {
            // each desktop's background is its own plasma item: a script asks every one for its configuration.
            // The URI is percent-encoded, so no quote of the user's file name can end the script's string.
            let script = format!(
                concat!(
                    "var ds = desktops(); ",
                    "for (i = 0; i < ds.length; i++) {{ ",
                    "d = ds[i]; d.wallpaperPlugin = \"org.kde.image\"; ",
                    "d.currentConfigGroup = Array(\"Wallpaper\", \"org.kde.image\", \"General\"); ",
                    "d.writeConfig(\"Image\", \"{}\"); }}"
                ),
                uri
            );
            out.push(cmd("qdbus", &["org.kde.plasmashell", "/PlasmaShell", "org.kde.PlasmaShell.evaluateScript", &script]));
        } else if named(&["xfce", "xfce5"]) && has("xfconf-query") {
            out.push(cmd("xfconf-query", &["-c", "xfce4-desktop", "-p", "/backdrop/screen0/monitor0/workspace0/last-image", "-s", &plain]));
        } else if named(&["sway"]) && has("swaymsg") {
            out.push(cmd("swaymsg", &["output", "*", "bg", &plain, "fill"]));
        } else if named(&["hyprland"]) && has("hyprctl") {
            out.push(cmd("hyprctl", &["hyprpaper", "wallpaper", &format!(",{plain}")]));
        } else if named(&["lxde", "lxqt"]) && has("pcmanfm") {
            out.push(cmd("pcmanfm", &["--set-wallpaper", &plain]));
        }
        if out.is_empty() {
            // a desktop with no tool of its own (or an unknown one): the X11 tools that set the root picture
            if has("feh") {
                out.push(cmd("feh", &["--bg-fill", &plain]));
            } else if has("hsetroot") {
                out.push(cmd("hsetroot", &["-fill", &plain]));
            } else if has("xwallpaper") {
                out.push(cmd("xwallpaper", &["--zoom", &plain]));
            }
        }
        out
    }

    /// Puts `path` on the background with the first tool that works ([`wallpaper_commands`]). The picture must be a file of its
    /// own: a picture inside an archive is extracted by the app before this is called.
    pub fn set_wallpaper(path: &Path) -> anyhow::Result<()> {
        if !path.is_file() {
            anyhow::bail!("the picture {} is not a file", path.display());
        }
        let desktops = desktop_names(
            std::env::var("XDG_CURRENT_DESKTOP").ok().as_deref(),
            std::env::var("XDG_SESSION_DESKTOP").ok().as_deref(),
            std::env::var("DESKTOP_SESSION").ok().as_deref(),
        );
        let commands = wallpaper_commands(path, &desktops, &crate::on_path);
        if commands.is_empty() {
            anyhow::bail!(
                "no program here sets the wallpaper (desktop: {})",
                if desktops.is_empty() { "unknown".to_string() } else { desktops.join(", ") }
            );
        }
        // every command is tried (GNOME's dark picture may not exist on an old desktop) and one that worked is enough;
        // the first error is kept for when none did
        let mut first_error: Option<anyhow::Error> = None;
        let mut worked = false;
        for c in &commands {
            match std::process::Command::new(&c.program).args(&c.args).status() {
                Ok(s) if s.success() => worked = true,
                Ok(s) => {
                    first_error.get_or_insert(anyhow::anyhow!("{} exited with {s}", c.program));
                }
                Err(e) => {
                    first_error.get_or_insert(anyhow::anyhow!("{}: {e}", c.program));
                }
            };
        }
        if worked { Ok(()) } else { Err(first_error.unwrap_or_else(|| anyhow::anyhow!("the wallpaper was not set"))) }
    }

    /// Copies a font into the user's font folder (`$XDG_DATA_HOME/fonts`) and refreshes fontconfig's cache.
    pub fn install_font_for_user(path: &Path) -> anyhow::Result<PathBuf> {
        let base = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
            .ok_or_else(|| anyhow::anyhow!("cannot find the user's data folder"))?;
        let dest = install_font_into(path, &base.join("fonts"))?;
        // fc-cache is optional (apps rescan the folder on their own), so it gets ten seconds and is then dropped
        if let Ok(mut child) = std::process::Command::new("fc-cache").arg("-f").arg(dest.parent().unwrap_or(&base))
            .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn()
        {
            let start = std::time::Instant::now();
            loop {
                match child.try_wait() {
                    Ok(None) if start.elapsed() < std::time::Duration::from_secs(10) => std::thread::sleep(std::time::Duration::from_millis(20)),
                    Ok(None) | Err(_) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                    Ok(Some(_)) => break,
                }
            }
        }
        Ok(dest)
    }

    /// Copies the font into `dir` under a name that is free (`F.ttf`, then `F (2).ttf`...), never over another
    /// file and never through a link: the copy is made with `create_new`. A font that is already there with
    /// the same bytes is not copied again.
    fn install_font_into(path: &Path, dir: &Path) -> anyhow::Result<PathBuf> {
        let name = path.file_name().ok_or_else(|| anyhow::anyhow!("not a font file"))?;
        std::fs::create_dir_all(dir)?;
        let first = dir.join(name);
        if first == path {
            return Ok(first);
        }
        let bytes = std::fs::read(path)?;
        let stem = Path::new(name).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let ext = Path::new(name).extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
        for n in 1..=999 {
            let dest = if n == 1 { first.clone() } else { dir.join(format!("{stem} ({n}){ext}")) };
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&dest) {
                Ok(mut f) => {
                    use std::io::Write;
                    if let Err(e) = f.write_all(&bytes) {
                        let _ = std::fs::remove_file(&dest);
                        return Err(e.into());
                    }
                    return Ok(dest);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    // a regular file with the same bytes: already installed
                    if std::fs::symlink_metadata(&dest).is_ok_and(|m| m.is_file()) && std::fs::read(&dest).is_ok_and(|b| b == bytes) {
                        return Ok(dest);
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
        anyhow::bail!("too many fonts with this name in the fonts folder")
    }

    #[cfg(test)]
    mod font_tests {
        #[test]
        fn font_is_copied_into_the_fonts_folder() {
            let d = std::env::temp_dir().join(format!("rf-font-{}", std::process::id()));
            std::fs::create_dir_all(&d).unwrap();
            let f = d.join("My.ttf");
            std::fs::write(&f, b"font").unwrap();
            let got = super::install_font_into(&f, &d.join("home/fonts")).unwrap();
            assert_eq!(std::fs::read(got).unwrap(), b"font");
            assert!(super::install_font_into(&d.join("missing.ttf"), &d.join("home/fonts")).is_err());
            // same bytes: already installed, same path back
            assert_eq!(super::install_font_into(&f, &d.join("home/fonts")).unwrap(), d.join("home/fonts/My.ttf"));
            // different bytes under the same name: the old one is kept, the new one gets a free name
            let g = d.join("other/My.ttf");
            std::fs::create_dir_all(g.parent().unwrap()).unwrap();
            std::fs::write(&g, b"another font").unwrap();
            let second = super::install_font_into(&g, &d.join("home/fonts")).unwrap();
            assert_eq!(second, d.join("home/fonts/My (2).ttf"));
            assert_eq!(std::fs::read(d.join("home/fonts/My.ttf")).unwrap(), b"font");
            assert_eq!(std::fs::read(&second).unwrap(), b"another font");
            // a link in the way (even a dangling one) is never written through
            let victim = d.join("victim");
            std::os::unix::fs::symlink(&victim, d.join("home/fonts/Link.ttf")).unwrap();
            let h = d.join("other/Link.ttf");
            std::fs::write(&h, b"x").unwrap();
            let third = super::install_font_into(&h, &d.join("home/fonts")).unwrap();
            assert_eq!(third, d.join("home/fonts/Link (2).ttf"));
            assert!(!victim.exists());
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    #[cfg(test)]
    mod wallpaper_tests {
        use super::*;

        fn tools(names: &'static [&'static str]) -> impl Fn(&str) -> bool {
            move |p| names.contains(&p)
        }

        fn argv(c: &WallpaperCommand) -> Vec<&str> {
            c.args.iter().map(String::as_str).collect()
        }

        #[test]
        fn the_session_names_its_desktops_once_each_in_order() {
            assert_eq!(desktop_names(Some("ubuntu:GNOME"), Some("ubuntu"), None), ["ubuntu", "gnome"]);
            assert_eq!(desktop_names(None, None, Some("/usr/share/xsessions/plasma")), ["plasma"]);
            assert_eq!(desktop_names(Some("KDE"), None, Some("plasma")), ["kde", "plasma"]);
            assert!(desktop_names(None, None, None).is_empty());
        }

        #[test]
        fn a_file_uri_encodes_what_a_shell_would_not_take() {
            assert_eq!(file_uri(Path::new("/home/ali/Pictures/cat.jpg")), "file:///home/ali/Pictures/cat.jpg");
            assert_eq!(file_uri(Path::new("/home/ali/My Pictures/cat 1.jpg")), "file:///home/ali/My%20Pictures/cat%201.jpg");
            assert_eq!(file_uri(Path::new("/tmp/göl.jpg")), "file:///tmp/g%C3%B6l.jpg");
        }

        #[test]
        fn gnome_takes_the_picture_for_both_modes() {
            let cmds = wallpaper_commands(Path::new("/tmp/a.png"), &["gnome".into()], &tools(&["gsettings"]));
            assert_eq!(cmds.len(), 2);
            assert_eq!(cmds[0].program, "gsettings");
            assert_eq!(argv(&cmds[0])[..3], ["set", "org.gnome.desktop.background", "picture-uri"]);
            assert_eq!(argv(&cmds[0])[3], "file:///tmp/a.png");
            assert_eq!(argv(&cmds[1])[2], "picture-uri-dark");
        }

        #[test]
        fn kde_gets_a_script_that_sets_every_desktops_picture() {
            let cmds = wallpaper_commands(Path::new("/tmp/a b.png"), &["kde".into()], &tools(&["qdbus"]));
            assert_eq!(cmds.len(), 1);
            assert_eq!(cmds[0].program, "qdbus");
            let script = cmds[0].args.last().unwrap();
            assert!(script.contains("org.kde.image") && script.contains("file:///tmp/a%20b.png"), "{script}");
        }

        #[test]
        fn the_desktops_own_tool_wins_and_a_missing_one_falls_back() {
            let p = Path::new("/tmp/a.png");
            let own = wallpaper_commands(p, &["sway".into()], &tools(&["swaymsg", "feh"]));
            assert_eq!(own.len(), 1);
            assert_eq!(own[0].program, "swaymsg");
            assert_eq!(argv(&own[0])[..3], ["output", "*", "bg"]);
            let fallback = wallpaper_commands(p, &["sway".into()], &tools(&["feh"]));
            assert_eq!(fallback[0].program, "feh");
        }

        #[test]
        fn the_generic_x11_tools_are_tried_in_order() {
            let p = Path::new("/tmp/a.png");
            assert_eq!(wallpaper_commands(p, &[], &tools(&["hsetroot", "feh"]))[0].program, "feh");
            assert_eq!(wallpaper_commands(p, &[], &tools(&["hsetroot"]))[0].program, "hsetroot");
            assert_eq!(wallpaper_commands(p, &[], &tools(&["xwallpaper"]))[0].program, "xwallpaper");
            assert!(wallpaper_commands(p, &[], &tools(&[])).is_empty());
            assert!(wallpaper_commands(p, &["unknown-desktop".into()], &tools(&[])).is_empty());
        }
    }
}

pub mod fileinfo {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::Path;

    pub const READONLY: u32 = 0x1;
    pub const HIDDEN: u32 = 0x2;
    pub const ARCHIVE: u32 = 0x20;
    pub const NOT_INDEXED: u32 = 0x2000;
    pub const COMPRESSED: u32 = 0x800;
    pub const ENCRYPTED: u32 = 0x4000;
    /// A file with an execute bit (`chmod +x`): the one attribute of Linux's own that Properties offers beside read-only. A bit
    /// no Windows attribute uses.
    pub const EXECUTABLE: u32 = 0x8000_0000;

    #[derive(Debug, Clone, Default)]
    pub struct Info {
        pub is_dir: bool,
        pub size: u64,
        pub size_on_disk: Option<u64>,
        pub created_ms: i64,
        pub modified_ms: i64,
        pub accessed_ms: i64,
        pub attrs: u32,
        pub opens_with: Option<String>,
        pub type_name: Option<String>,
    }

    fn ms(t: std::io::Result<std::time::SystemTime>) -> i64 {
        t.ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }

    fn attrs_of(path: &Path, meta: &std::fs::Metadata) -> u32 {
        let mut attrs = 0u32;
        if !meta.file_type().is_symlink() && (meta.mode() & 0o222) == 0 {
            attrs |= READONLY;
        }
        if path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with('.')) {
            attrs |= HIDDEN;
        }
        if meta.is_file() && (meta.mode() & 0o111) != 0 {
            attrs |= EXECUTABLE;
        }
        attrs
    }

    pub fn info(path: &Path) -> std::io::Result<Info> {
        let mut out = info_for_totals(path)?;
        if !out.is_dir {
            out.opens_with = opens_with(path);
            out.type_name = type_name(path);
        }
        Ok(out)
    }

    pub fn size_on_disk(path: &Path) -> Option<u64> {
        let meta = std::fs::symlink_metadata(path).ok()?;
        if meta.is_dir() {
            None
        } else {
            Some(meta.blocks().saturating_mul(512))
        }
    }

    pub fn opens_with(path: &Path) -> Option<String> { crate::open::opens_with(path) }
    pub fn type_name(_path: &Path) -> Option<String> { None }
    pub fn zone_blocked(_path: &Path) -> bool { false }
    pub fn streams(_path: &Path) -> Vec<(String, u64)> { Vec::new() }
    pub fn mark_downloaded(_path: &Path, _from: &str) -> std::io::Result<()> { Ok(()) }
    pub fn unblock(_path: &Path) -> std::io::Result<()> { Ok(()) }
    pub fn set_flags(path: &Path, readonly: Option<bool>, _hidden: Option<bool>) -> std::io::Result<()> {
        match readonly {
            Some(true) => set_attrs(path, READONLY, 0),
            Some(false) => set_attrs(path, 0, READONLY),
            None => Ok(()),
        }
    }
    /// Read-only (the write bits) and executable (the execute bits, where the file can be read) are what a Unix file has; the
    /// other Windows attributes (hidden, system, archive, indexing) are not there to set, and asking for one is an error and
    /// not a success that changed nothing (hallazgo 16).
    pub fn set_attrs(path: &Path, set: u32, clear: u32) -> std::io::Result<()> {
        const NOT_HERE: u32 = HIDDEN | ARCHIVE | NOT_INDEXED | COMPRESSED | ENCRYPTED | 0x4;
        if (set | clear) & NOT_HERE != 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "this attribute does not exist on Linux"));
        }
        let want_ro = if set & READONLY != 0 {
            Some(true)
        } else if clear & READONLY != 0 {
            Some(false)
        } else {
            None
        };
        let want_x = if set & EXECUTABLE != 0 {
            Some(true)
        } else if clear & EXECUTABLE != 0 {
            Some(false)
        } else {
            None
        };
        if want_ro.is_none() && want_x.is_none() {
            return Ok(());
        }
        let meta = std::fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() {
            return Ok(());
        }
        let mode = meta.mode() & 0o7777;
        let mut next = mode;
        match want_ro {
            Some(true) => next &= !0o222,
            Some(false) => next |= 0o200,
            None => {}
        }
        // (a folder needs its execute bits to be entered: they are not the file's switch)
        if !meta.is_dir() {
            match want_x {
                // `chmod +x`: an execute bit wherever there is a read bit
                Some(true) => next |= (next & 0o444) >> 2,
                Some(false) => next &= !0o111,
                None => {}
            }
        }
        if next != mode {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(next))?;
        }
        Ok(())
    }
    pub fn set_attrs_tree(dir: &Path, set: u32, clear: u32, cancel: &dyn Fn() -> bool) -> std::io::Result<usize> {
        let mut count = 0usize;
        let mut stack = vec![dir.to_path_buf()];
        while let Some(p) = stack.pop() {
            if cancel() {
                break;
            }
            set_attrs(&p, set, clear)?;
            count += 1;
            // Never descend through a symlink (root or nested): its target is outside the selected folder.
            if !std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir()) {
                continue;
            }
            if let Ok(rd) = std::fs::read_dir(&p) {
                for entry in rd.flatten() {
                    let child = entry.path();
                    if std::fs::symlink_metadata(&child).is_ok_and(|m| m.is_dir()) {
                        stack.push(child);
                    } else {
                        if cancel() {
                            break;
                        }
                        set_attrs(&child, set, clear)?;
                        count += 1;
                    }
                }
            }
        }
        Ok(count)
    }
    pub fn set_compressed(_path: &Path, _on: bool) -> std::io::Result<()> {
        Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "compression is not offered on Linux"))
    }
    pub fn set_encrypted(_path: &Path, _on: bool) -> std::io::Result<()> {
        Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "encryption is not offered on Linux"))
    }
    pub fn volume_caps(_path: &Path) -> (bool, bool) { (false, false) }
    pub fn share_of(_dir: &Path) -> Option<String> { None }
    /// Windows keeps a file's access time when it is read; Linux has nothing to put back, so this only runs `read`.
    pub fn keeping_access_time<T>(_path: &Path, read: impl FnOnce() -> T) -> T { read() }
    pub fn info_for_totals(path: &Path) -> std::io::Result<Info> {
        let meta = std::fs::symlink_metadata(path)?;
        let is_dir = meta.is_dir();
        Ok(Info {
            is_dir,
            size: if is_dir { 0 } else { meta.len() },
            size_on_disk: if is_dir { None } else { Some(meta.blocks().saturating_mul(512)) },
            created_ms: ms(meta.created()),
            modified_ms: ms(meta.modified()),
            accessed_ms: ms(meta.accessed()),
            attrs: attrs_of(path, &meta),
            opens_with: None,
            type_name: None,
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_execute_bit_is_set_and_cleared_and_what_does_not_exist_is_refused() {
            let base = std::env::temp_dir().join(format!("rf-linux-exec-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(&base).unwrap();
            let f = base.join("run.sh");
            std::fs::write(&f, b"#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o640)).unwrap();
            assert_eq!(info(&f).unwrap().attrs & EXECUTABLE, 0);
            set_attrs(&f, EXECUTABLE, 0).unwrap();
            // `chmod +x`: only where there is a read bit
            assert_eq!(std::fs::metadata(&f).unwrap().mode() & 0o777, 0o750);
            assert_ne!(info(&f).unwrap().attrs & EXECUTABLE, 0);
            set_attrs(&f, 0, EXECUTABLE).unwrap();
            assert_eq!(std::fs::metadata(&f).unwrap().mode() & 0o777, 0o640);
            // a folder keeps the execute bits it is entered with
            set_attrs(&base, 0, EXECUTABLE).unwrap();
            assert_ne!(std::fs::metadata(&base).unwrap().mode() & 0o100, 0);
            // hidden, system, archive, indexing, compression and encryption are not there: an error, not a success that did nothing
            for bit in [HIDDEN, ARCHIVE, NOT_INDEXED, COMPRESSED, ENCRYPTED, 0x4] {
                assert!(set_attrs(&f, bit, 0).is_err());
                assert!(set_attrs(&f, 0, bit).is_err());
            }
            assert!(set_compressed(&f, true).is_err());
            assert!(set_encrypted(&f, true).is_err());
            assert!(set_attrs(&base.join("gone"), EXECUTABLE, 0).is_err());
            let _ = std::fs::remove_dir_all(&base);
        }

        #[test]
        fn set_attrs_tree_does_not_follow_symlinked_dirs() {
            let base = std::env::temp_dir().join(format!("rf-attrtree-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            let outside = base.join("outside");
            let inside = base.join("inside");
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::create_dir_all(&inside).unwrap();
            let victim = outside.join("v.txt");
            std::fs::write(&victim, b"x").unwrap();
            std::os::unix::fs::symlink(&outside, inside.join("link")).unwrap();
            let rootlink = base.join("rootlink");
            std::os::unix::fs::symlink(&outside, &rootlink).unwrap();
            set_attrs_tree(&inside, READONLY, 0, &|| false).unwrap();
            set_attrs_tree(&rootlink, READONLY, 0, &|| false).unwrap();
            assert_ne!(std::fs::metadata(&victim).unwrap().mode() & 0o200, 0, "target of a symlink was chmod-ed");
            let _ = std::fs::remove_dir_all(&base);
        }

        #[test]
        fn info_reads_size_timestamps_and_readonly_hidden_attrs() {
            let base = std::env::temp_dir().join(format!("rf-linux-fileinfo-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(&base).unwrap();

            let f = base.join(".secret.txt");
            std::fs::write(&f, b"hello world").unwrap();
            let i = info(&f).unwrap();
            assert!(!i.is_dir);
            assert_eq!(i.size, 11);
            assert!(i.size_on_disk.is_some());
            assert!(i.modified_ms > 0);
            assert!(i.accessed_ms > 0);
            assert_ne!(i.attrs & HIDDEN, 0);
            assert_eq!(i.attrs & READONLY, 0);

            set_attrs(&f, READONLY, 0).unwrap();
            let i_ro = info(&f).unwrap();
            assert_ne!(i_ro.attrs & READONLY, 0);

            set_flags(&f, Some(false), None).unwrap();
            let i_rw = info(&f).unwrap();
            assert_eq!(i_rw.attrs & READONLY, 0);

            let _ = std::fs::remove_dir_all(&base);
        }

        #[test]
        fn new_folder_and_text_file_avoid_collisions() {
            let base = std::env::temp_dir().join(format!("rf-linux-newitem-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(&base).unwrap();

            let d1 = crate::fileops::new_folder(&base, "New folder").unwrap();
            let d2 = crate::fileops::new_folder(&base, "New folder").unwrap();
            assert!(d1.is_dir() && d2.is_dir() && d1 != d2);

            let f1 = crate::fileops::new_text_file(&base, "note.txt").unwrap();
            let f2 = crate::fileops::new_text_file(&base, "note.txt").unwrap();
            assert!(f1.is_file() && f2.is_file() && f1 != f2);

            let _ = std::fs::remove_dir_all(&base);
        }
    }
}

pub mod fileops {
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Transfer { Copy, Move }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Held { Delete, Move }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum NoRoom { Retry, Anyway, Cancel }

    #[derive(Debug)]
    pub struct InUse;
    impl std::fmt::Display for InUse {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("file is in use")
        }
    }
    impl std::error::Error for InUse {}

    #[derive(Default)]
    pub struct ByteProgress {
        done: AtomicU64,
        total: AtomicU64,
    }

    impl ByteProgress {
        pub fn set(&self, done: u64, total: u64) {
            // total first: a reader that sees the new `done` never pairs it with an older, smaller total
            self.total.store(total, Ordering::Relaxed);
            self.done.store(done.min(total), Ordering::Relaxed);
        }
        pub fn get(&self) -> (u64, u64) {
            let done = self.done.load(Ordering::Relaxed);
            let total = self.total.load(Ordering::Relaxed);
            (done.min(total), total)
        }
    }

    pub struct Tracker {
        pub bytes: Arc<ByteProgress>,
        pub on_progress: Box<dyn Fn(u32, u32, Option<String>) + Send + Sync>,
        pub cancel: Arc<AtomicBool>,
        pub results: Mutex<Vec<(PathBuf, PathBuf)>>,
        pub paused: Arc<AtomicBool>,
        pub limit: AtomicU64,
        pub verify: AtomicU8,
        pub ask: Option<Box<dyn Fn(&[crate::fastcopy::Conflict]) -> Option<Vec<crate::fastcopy::Resolve>> + Send + Sync>>,
        pub failures: Mutex<Vec<(i32, Option<PathBuf>)>>,
        pub in_use: Option<Box<dyn Fn(&[PathBuf], Held) -> bool + Send + Sync>>,
        pub no_room: Option<Box<dyn Fn(&Path, u64, u64) -> NoRoom + Send + Sync>>,
        pub retitle: Option<Box<dyn Fn(String) + Send + Sync>>,
    }

    impl Tracker {
        pub fn set_verify(&self, v: crate::fastcopy::Verify) {
            let n = match v {
                crate::fastcopy::Verify::Off => 0,
                crate::fastcopy::Verify::Quick => 1,
                crate::fastcopy::Verify::Full => 2,
            };
            self.verify.store(n, Ordering::Relaxed);
        }
        pub fn verify_mode(&self) -> crate::fastcopy::Verify {
            match self.verify.load(Ordering::Relaxed) {
                1 => crate::fastcopy::Verify::Quick,
                2 => crate::fastcopy::Verify::Full,
                _ => crate::fastcopy::Verify::Off,
            }
        }
        pub fn new(on_progress: Box<dyn Fn(u32, u32, Option<String>) + Send + Sync>, cancel: Arc<AtomicBool>) -> Self {
            Self {
                bytes: Arc::new(ByteProgress::default()),
                on_progress,
                cancel,
                results: Mutex::new(Vec::new()),
                paused: Arc::new(AtomicBool::new(false)),
                limit: AtomicU64::new(0),
                verify: AtomicU8::new(0),
                ask: None,
                failures: Mutex::new(Vec::new()),
                in_use: None,
                no_room: None,
                retitle: None,
            }
        }
    }

    pub fn set_dialog_owner(_hwnd: isize) {}
    /// A delete or a move skipped the items another program holds open; the rest was done (rf-app's "in use" card).
    #[derive(Debug, Clone)]
    pub struct HeldSkipped {
        pub held: Held,
        pub left: Vec<PathBuf>,
    }

    impl std::fmt::Display for HeldSkipped {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            let verb = if self.held == Held::Delete { "deleted" } else { "moved" };
            write!(f, "{} item(s) skipped because another program has them open; the rest was {verb}", self.left.len())
        }
    }

    impl std::error::Error for HeldSkipped {}

    /// A folder was asked to go into itself or into one of its own subfolders; refused before anything is touched.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct IntoOwnFolder {
        pub folder: PathBuf,
    }

    impl std::fmt::Display for IntoOwnFolder {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "The destination folder is a subfolder of the source folder ({}). Nothing was changed.", self.folder.display())
        }
    }

    impl std::error::Error for IntoOwnFolder {}
    pub fn shell_copy(_sources: &[PathBuf], _dest_dir: &Path, _flags: u32) -> anyhow::Result<()> {
        anyhow::bail!("not implemented on Linux yet")
    }
    fn quiet() -> Tracker { Tracker::new(Box::new(|_, _, _| {}), Arc::new(AtomicBool::new(false))) }
    /// Paths built from shown names, back to the real bytes (audit finding 7: see `listing::resolve`).
    fn real(paths: &[PathBuf]) -> Vec<PathBuf> {
        paths.iter().map(|p| crate::listing::resolve(p)).collect()
    }
    pub fn transfer(kind: Transfer, sources: &[PathBuf], dest_dir: &Path) -> anyhow::Result<bool> {
        crate::ops::transfer(kind, &real(sources), &crate::listing::resolve(dest_dir), &quiet())
    }
    pub fn transfer_tracked(kind: Transfer, sources: &[PathBuf], dest_dir: &Path, tracker: Arc<Tracker>) -> anyhow::Result<bool> {
        crate::ops::transfer(kind, &real(sources), &crate::listing::resolve(dest_dir), &tracker)
    }
    pub fn delete(paths: &[PathBuf], permanent: bool) -> anyhow::Result<bool> {
        crate::ops::delete_tracked(&real(paths), permanent, &quiet())
    }
    pub fn delete_tracked(paths: &[PathBuf], permanent: bool, tracker: Arc<Tracker>) -> anyhow::Result<bool> {
        crate::ops::delete_tracked(&real(paths), permanent, &tracker)
    }
    /// (Windows only: there a name such as `nul` is a device's; here it is a file like any other)
    pub fn device_named(_p: &Path) -> bool { false }
    pub fn rename(path: &Path, new_name: &str) -> anyhow::Result<bool> {
        if new_name.is_empty() || new_name == "." || new_name == ".." || new_name.contains(['/', '\0']) {
            anyhow::bail!("invalid file name: {new_name:?}");
        }
        let path = &crate::listing::resolve(path);
        let parent = path.parent().ok_or_else(|| anyhow::anyhow!("cannot rename root path: {}", path.display()))?;
        let old_name = path.file_name().ok_or_else(|| anyhow::anyhow!("path has no file name: {}", path.display()))?;
        // A name that is not UTF-8 is edited in its shown form, so its `\xNN` escapes stay the same
        // bytes. Only then is the new name decoded: renaming a UTF-8 name to `regex\x41.txt` keeps
        // that text as typed. A decoded name never holds a slash or NUL, nor is `.` or `..`.
        let new_os: std::ffi::OsString = match old_name.to_str() {
            None => crate::listing::unescape(new_name).unwrap_or_else(|| new_name.into()),
            Some(_) => new_name.into(),
        };
        if new_os == "." || new_os == ".." || std::os::unix::ffi::OsStrExt::as_bytes(new_os.as_os_str()).iter().any(|&b| b == b'/' || b == 0) {
            anyhow::bail!("invalid file name: {new_name:?}");
        }
        let to = parent.join(&new_os);
        if old_name == new_os.as_os_str() {
            std::fs::symlink_metadata(path)?;
            return Ok(true);
        }
        let same_case_insensitive_entry = || -> bool {
            use std::os::unix::fs::MetadataExt;
            // both in the shown form (the old name was lossy and the new one escaped)
            let (old_s, new_s) = (crate::listing::display_name(old_name), crate::listing::display_name(&new_os));
            if old_s.to_lowercase() != new_s.to_lowercase() {
                return false;
            }
            match (std::fs::symlink_metadata(path), std::fs::symlink_metadata(&to)) {
                (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino() && (a.is_dir() || a.nlink() == 1),
                _ => false,
            }
        };
        match rename_no_replace(path, &to) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && same_case_insensitive_entry() => {
                std::fs::rename(path, &to)?;
                Ok(true)
            }
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOSYS | libc::EINVAL)) => {
                if std::fs::symlink_metadata(&to).is_ok() && !same_case_insensitive_entry() {
                    return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists).into());
                }
                std::fs::rename(path, &to)?;
                Ok(true)
            }
            Err(e) => Err(e.into()),
        }
    }
    pub fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let src = CString::new(from.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "source path contains NUL byte"))?;
        let dst = CString::new(to.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "destination path contains NUL byte"))?;
        let rc = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                src.as_ptr(),
                libc::AT_FDCWD,
                dst.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
    pub fn unique_name(dir: &Path, stem: &str, ext: &str) -> PathBuf {
        // (a folder with a name that is not UTF-8 comes as its shown name)
        let dir = &crate::listing::resolve(dir);
        // Match rf_win::fileops::unique_name (ext carries its leading '.', e.g. ".png"), while
        // still accepting a bare extension like "txt" from local callers.
        let dot_ext: std::borrow::Cow<'_, str> = if ext.is_empty() || ext.starts_with('.') {
            std::borrow::Cow::Borrowed(ext)
        } else {
            std::borrow::Cow::Owned(format!(".{ext}"))
        };
        // Use symlink_metadata so a dangling symlink counts as taken and create_new(true) does not hit EEXIST.
        let taken = |p: &Path| std::fs::symlink_metadata(p).is_ok();
        let first = dir.join(format!("{stem}{dot_ext}"));
        if !taken(&first) { return first; }
        for n in 2..=9999 {
            let p = dir.join(format!("{stem} ({n}){dot_ext}"));
            if !taken(&p) { return p; }
        }
        first
    }
    pub fn new_folder(dir: &Path, name: &str) -> anyhow::Result<PathBuf> {
        let p = unique_name(dir, name, "");
        std::fs::create_dir(&p)?;
        Ok(p)
    }
    pub fn new_folder_in_shell(_parsing: &str, _name: &str) -> anyhow::Result<bool> {
        anyhow::bail!("shell folders are not implemented on Linux yet")
    }
    pub fn new_text_file(dir: &Path, name: &str) -> anyhow::Result<PathBuf> {
        let (stem, ext) = name.rsplit_once('.').unwrap_or((name, ""));
        let p = unique_name(dir, stem, ext);
        std::fs::write(&p, b"")?;
        Ok(p)
    }

    #[cfg(test)]
    mod tests {
        use super::ByteProgress;

        /// The interface reads the counters while the copy thread writes them. A `done` read
        /// beside an older, smaller `total` must not read as past the end, or the bar shows the
        /// whole of it while the copy still runs (issue 1408). The Windows tracker clamps the same way.
        #[test]
        fn done_never_reads_past_the_total() {
            let p = ByteProgress::default();
            p.set(150, 100);
            assert_eq!(p.get(), (100, 100));
            p.set(40, 100);
            assert_eq!(p.get(), (40, 100));
        }
    }
}

pub mod foldersize {
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::io::Read;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::{Duration, Instant};

    pub use crate::hash::Cancelled;
    pub const PERSIST_LIMIT: usize = 20_000;

    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct FolderSize {
        pub bytes: u64,
        pub files: u64,
        pub dirs: u64,
        pub allocated: Option<u64>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum SizeState {
        Partial(u64),
        Provisional(FolderSize),
        Done(FolderSize),
    }

    /// Everything under one folder, counted without following links: a symbolic link is neither
    /// counted nor entered (Windows leaves its reparse points out the same way), an unreadable
    /// sub-folder is skipped silently. `stop` is asked before every entry, `progress` gets the
    /// running totals once a folder has been listed.
    fn walk(root: &Path, stop: &dyn Fn() -> bool, progress: &mut dyn FnMut(&FolderSize)) -> FolderSize {
        use std::os::unix::fs::MetadataExt as _;
        let (mut bytes, mut files, mut dirs) = (0u64, 0u64, 0u64);
        let (mut allocated, mut any_alloc) = (0u64, false);
        let mut todo = vec![root.to_path_buf()];
        while let Some(dir) = todo.pop() {
            if stop() {
                break;
            }
            let Ok(entries) = std::fs::read_dir(&dir) else { continue };
            for entry in entries.flatten() {
                if stop() {
                    break;
                }
                let Ok(kind) = entry.file_type() else { continue };
                if kind.is_symlink() {
                    continue;
                }
                if kind.is_dir() {
                    dirs += 1;
                    todo.push(entry.path());
                } else if kind.is_file() {
                    let Ok(md) = entry.metadata() else { continue };
                    bytes = bytes.saturating_add(md.len());
                    files += 1;
                    allocated = allocated.saturating_add(md.blocks().saturating_mul(512));
                    any_alloc = true;
                }
            }
            progress(&FolderSize { bytes, files, dirs, allocated: any_alloc.then_some(allocated) });
        }
        FolderSize { bytes, files, dirs, allocated: any_alloc.then_some(allocated) }
    }

    #[derive(Default)]
    struct Slot {
        bytes: AtomicU64,
        files: AtomicU64,
        dirs: AtomicU64,
        allocated: AtomicU64,
        any_alloc: AtomicBool,
        done: AtomicBool,
        /// A value remembered from an earlier run: shown until the fresh one ends.
        seed: Option<FolderSize>,
    }

    impl Slot {
        fn snapshot(&self) -> FolderSize {
            FolderSize {
                bytes: self.bytes.load(Ordering::Relaxed),
                files: self.files.load(Ordering::Relaxed),
                dirs: self.dirs.load(Ordering::Relaxed),
                allocated: self.any_alloc.load(Ordering::Relaxed).then(|| self.allocated.load(Ordering::Relaxed)),
            }
        }

        fn fill(&self, s: FolderSize) {
            self.bytes.store(s.bytes, Ordering::Relaxed);
            self.files.store(s.files, Ordering::Relaxed);
            self.dirs.store(s.dirs, Ordering::Relaxed);
            if let Some(a) = s.allocated {
                self.allocated.store(a, Ordering::Relaxed);
                self.any_alloc.store(true, Ordering::Relaxed);
            }
        }
    }

    /// Sizes of several folders, measured together by a few threads. Each folder finishes on its
    /// own; a folder already measured and unchanged comes from [`shared_cache`].
    pub struct SizeBatch {
        slots: Vec<Slot>,
        roots: Vec<PathBuf>,
        next: AtomicUsize,
        stop: AtomicBool,
    }

    impl SizeBatch {
        /// Starts at once and returns immediately: nothing touches the disk on the calling thread.
        pub fn start(dirs: Vec<PathBuf>) -> Arc<Self> {
            let b = Arc::new(SizeBatch {
                slots: dirs.iter().map(|d| Slot { seed: shared_cache().provisional(d), ..Default::default() }).collect(),
                roots: dirs,
                next: AtomicUsize::new(0),
                stop: AtomicBool::new(false),
            });
            let workers = std::thread::available_parallelism().map_or(2, |n| n.get()).min(4).min(b.roots.len().max(1));
            for _ in 0..workers {
                let b = b.clone();
                let _ = std::thread::Builder::new().name("rf-foldersize".into()).spawn(move || {
                    loop {
                        let i = b.next.fetch_add(1, Ordering::Relaxed);
                        let Some(root) = b.roots.get(i) else { break };
                        let slot = &b.slots[i];
                        let stop = || b.stop.load(Ordering::Relaxed);
                        slot.fill(walk(root, &stop, &mut |_| {}));
                        slot.done.store(true, Ordering::Release);
                    }
                });
            }
            b
        }

        pub fn len(&self) -> usize {
            self.slots.len()
        }

        pub fn is_empty(&self) -> bool {
            self.slots.is_empty()
        }

        pub fn state(&self, i: usize) -> SizeState {
            let s = &self.slots[i];
            if s.done.load(Ordering::Acquire) {
                SizeState::Done(s.snapshot())
            } else if let Some(seed) = s.seed {
                SizeState::Provisional(seed)
            } else {
                SizeState::Partial(s.bytes.load(Ordering::Relaxed))
            }
        }

        /// Running totals (final once [`finished`](Self::finished)).
        pub fn totals(&self, i: usize) -> FolderSize {
            self.slots[i].snapshot()
        }

        pub fn finished(&self) -> bool {
            self.slots.iter().all(|s| s.done.load(Ordering::Acquire))
        }

        /// Stops all walks soon; a stopped result is not put in the cache.
        pub fn cancel(&self) {
            self.stop.store(true, Ordering::Relaxed);
        }
    }

    /// Totals for everything under `dir` (blocking: call it off the UI thread). `on_progress` gets
    /// the running totals about every 100 ms, `cancel` is asked at the same pace; on cancel the
    /// error downcasts to [`Cancelled`].
    pub fn folder_size(dir: &Path, cancel: &dyn Fn() -> bool, on_progress: &mut dyn FnMut(&FolderSize)) -> anyhow::Result<FolderSize> {
        let dir = &crate::listing::resolve(dir);
        anyhow::ensure!(dir.is_dir(), rf_core::tr::tr("Klasör bulunamadı: {path}").replace("{path}", &dir.display().to_string()));
        let mut since = Instant::now();
        let size = walk(dir, cancel, &mut |s| {
            if since.elapsed() >= Duration::from_millis(100) {
                since = Instant::now();
                on_progress(s);
            }
        });
        anyhow::ensure!(!cancel(), Cancelled);
        on_progress(&size);
        Ok(size)
    }

    struct CacheEntry {
        size: FolderSize,
        seq: u64,
        /// Read from the cache file, not measured in this run: good for showing, not for trusting.
        provisional: bool,
    }

    #[derive(Default)]
    struct Inner {
        map: HashMap<PathBuf, CacheEntry>,
        seq: u64,
    }

    /// Folder sizes shared by the Size column, the preview pane and Properties. Sizes keep
    /// least-recently inserted first out; a value read from the file is provisional until the
    /// folder is measured again.
    pub struct FolderSizeCache {
        capacity: usize,
        inner: Mutex<Inner>,
    }

    impl FolderSizeCache {
        pub fn new(capacity: usize) -> Self {
            Self { capacity: capacity.max(1), inner: Mutex::new(Inner::default()) }
        }

        fn trim(g: &mut Inner, capacity: usize) {
            while g.map.len() > capacity {
                let Some(oldest) = g.map.iter().min_by_key(|(_, e)| e.seq).map(|(k, _)| k.clone()) else { break };
                g.map.remove(&oldest);
            }
        }

        pub fn get(&self, dir: &Path) -> Option<FolderSize> {
            let g = self.inner.lock().ok()?;
            g.map.get(dir).filter(|e| !e.provisional).map(|e| e.size)
        }

        pub fn provisional(&self, dir: &Path) -> Option<FolderSize> {
            let g = self.inner.lock().ok()?;
            g.map.get(dir).filter(|e| e.provisional).map(|e| e.size)
        }

        pub fn insert(&self, dir: &Path, size: FolderSize) {
            let Ok(mut g) = self.inner.lock() else { return };
            g.seq += 1;
            let seq = g.seq;
            g.map.insert(dir.to_path_buf(), CacheEntry { size, seq, provisional: false });
            Self::trim(&mut g, self.capacity);
        }

        pub fn invalidate(&self, dir: &Path) {
            if let Ok(mut g) = self.inner.lock() {
                g.map.remove(dir);
            }
        }

        /// Forgets `dir` and every folder above it (a change inside one moves all their sizes), not the ones beside them.
        pub fn invalidate_up(&self, dir: &Path) {
            let Ok(mut g) = self.inner.lock() else { return };
            for a in dir.ancestors() {
                g.map.remove(a);
            }
        }

        pub fn clear(&self) {
            if let Ok(mut g) = self.inner.lock() {
                g.map.clear();
            }
        }

        pub fn get_or_compute(&self, dir: &Path, cancel: &dyn Fn() -> bool, on_progress: &mut dyn FnMut(&FolderSize)) -> anyhow::Result<FolderSize> {
            if let Some(size) = self.get(dir) {
                return Ok(size);
            }
            let size = folder_size(dir, cancel, on_progress)?;
            self.insert(dir, size);
            Ok(size)
        }

        pub fn save_to(&self, path: &Path, limit: usize) -> std::io::Result<()> {
            let entries: Vec<(PathBuf, FolderSize)> = {
                let Ok(g) = self.inner.lock() else { return Ok(()) };
                let mut entries: Vec<(&PathBuf, &CacheEntry)> = g.map.iter().collect();
                entries.sort_by_key(|(_, e)| std::cmp::Reverse(e.seq));
                entries.into_iter().take(limit).map(|(p, e)| (p.clone(), e.size)).collect()
            };
            let mut out = Vec::new();
            out.extend_from_slice(b"RFFS1");
            out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
            for (p, s) in entries {
                out.extend_from_slice(&s.bytes.to_le_bytes());
                out.extend_from_slice(&s.files.to_le_bytes());
                out.extend_from_slice(&s.dirs.to_le_bytes());
                out.extend_from_slice(&s.allocated.unwrap_or(u64::MAX).to_le_bytes());
                let p = p.as_os_str().as_bytes();
                out.extend_from_slice(&(p.len() as u32).to_le_bytes());
                out.extend_from_slice(p);
            }
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::write(path, out)
        }

        pub fn load_from(&self, path: &Path) -> usize {
            let Ok(bytes) = std::fs::File::open(path).and_then(|mut f| {
                let mut b = Vec::new();
                f.read_to_end(&mut b).map(|_| b)
            }) else {
                return 0;
            };
            if bytes.get(..5) != Some(b"RFFS1") {
                return 0;
            }
            let mut at = 5;
            let mut take = |n: usize| -> Option<&[u8]> {
                let out = bytes.get(at..at + n)?;
                at += n;
                Some(out)
            };
            let Some(n) = take(4).and_then(|b| b.try_into().ok()).map(u32::from_le_bytes) else { return 0 };
            let Ok(mut g) = self.inner.lock() else { return 0 };
            let mut loaded = 0;
            for _ in 0..n {
                let Some(num) = take(32) else { break };
                let word = |i: usize| u64::from_le_bytes(num[i * 8..i * 8 + 8].try_into().unwrap());
                let size = FolderSize {
                    bytes: word(0),
                    files: word(1),
                    dirs: word(2),
                    allocated: (word(3) != u64::MAX).then(|| word(3)),
                };
                let Some(len) = take(4).and_then(|b| b.try_into().ok()).map(u32::from_le_bytes) else { break };
                let Some(p) = take(len as usize) else { break };
                let p = PathBuf::from(OsString::from_vec(p.to_vec()));
                g.seq += 1;
                let seq = g.seq;
                g.map.entry(p).and_modify(|e| {
                    if e.provisional {
                        e.size = size;
                        e.seq = seq;
                    }
                }).or_insert(CacheEntry { size, seq, provisional: true });
                loaded += 1;
            }
            Self::trim(&mut g, self.capacity);
            loaded
        }

        /// Writes the cache in the background (called when the app ends).
        pub fn persist(&'static self, path: PathBuf) {
            std::thread::spawn(move || {
                let _ = self.save_to(&path, PERSIST_LIMIT);
            });
        }
    }

    pub fn shared_cache() -> &'static FolderSizeCache {
        static CACHE: OnceLock<FolderSizeCache> = OnceLock::new();
        CACHE.get_or_init(|| FolderSizeCache::new(PERSIST_LIMIT))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn tree(tag: &str) -> PathBuf {
            let root = std::env::temp_dir().join(format!("rf-linux-fsize-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("a/b")).unwrap();
            std::fs::create_dir_all(root.join("empty")).unwrap();
            std::fs::write(root.join("x.bin"), vec![1u8; 1000]).unwrap();
            std::fs::write(root.join("a/y.bin"), vec![2u8; 5000]).unwrap();
            std::fs::write(root.join("a/b/z.bin"), vec![3u8; 70_000]).unwrap();
            root
        }

        #[test]
        fn sums_a_tree_and_counts_its_folders() {
            let root = tree("sum");
            let s = folder_size(&root, &|| false, &mut |_| {}).unwrap();
            assert_eq!((s.bytes, s.files, s.dirs), (76_000, 3, 3));
            assert!(s.allocated.is_some_and(|a| a >= s.bytes), "block sizes: {s:?}");
            std::fs::remove_dir_all(&root).unwrap();
        }

        #[test]
        fn cancel_and_missing() {
            let root = tree("cancel");
            let e = folder_size(&root, &|| true, &mut |_| {}).unwrap_err();
            assert!(e.downcast_ref::<Cancelled>().is_some(), "{e}");
            assert!(folder_size(Path::new("/definitely/not/here/rf"), &|| false, &mut |_| {}).is_err());
            std::fs::remove_dir_all(&root).unwrap();
        }

        fn wait(b: &SizeBatch) {
            let t = Instant::now();
            while !b.finished() {
                assert!(t.elapsed() < Duration::from_secs(10), "batch did not finish");
                std::thread::sleep(Duration::from_millis(2));
            }
        }

        #[test]
        fn a_batch_sizes_each_folder() {
            let (r1, r2) = (tree("batch1"), tree("batch2"));
            std::fs::write(r2.join("extra.bin"), vec![0u8; 24_000]).unwrap();
            let missing = PathBuf::from("/definitely/not/here/rf");
            let b = SizeBatch::start(vec![r1.clone(), r2.clone(), r1.join("empty"), missing]);
            wait(&b);
            let got = |i| match b.state(i) {
                SizeState::Done(s) => (s.bytes, s.files, s.dirs),
                s => panic!("{s:?}"),
            };
            assert_eq!(got(0), (76_000, 3, 3));
            assert_eq!(got(1), (100_000, 4, 3));
            assert_eq!(got(2), (0, 0, 0));
            assert_eq!(got(3), (0, 0, 0), "unreadable: empty, but finished");
            std::fs::remove_dir_all(&r1).unwrap();
            std::fs::remove_dir_all(&r2).unwrap();
        }

        #[test]
        fn the_cache_remembers_forgets_upwards_and_reads_back_provisional() {
            let root = tree("cache");
            let c = FolderSizeCache::new(10);
            let s = c.get_or_compute(&root, &|| false, &mut |_| {}).unwrap();
            assert_eq!(c.get(&root), Some(s));
            assert_eq!(c.provisional(&root), None);
            // a change deep inside forgets every folder above, not the ones beside
            let beside = root.join("empty");
            c.insert(&beside, FolderSize::default());
            c.invalidate_up(&root.join("a/b"));
            assert_eq!(c.get(&root), None);
            assert_eq!(c.get(&root.join("a")), None);
            assert_eq!(c.get(&beside), Some(FolderSize::default()));
            // what the file holds is shown, but measured again when asked for
            let file = root.join("foldersizes.bin");
            c.insert(&root, s);
            c.save_to(&file, 100).unwrap();
            let d = FolderSizeCache::new(10);
            assert!(d.load_from(&file) >= 1);
            assert_eq!(d.get(&root), None);
            assert_eq!(d.provisional(&root), Some(s));
            std::fs::remove_dir_all(&root).unwrap();
        }
    }
}

pub mod git {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use anyhow::Result;

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum FileState { Modified, Added, Deleted, Renamed, Untracked, Ignored, Conflicted }

    impl FileState {
        pub fn label(self) -> &'static str {
            match self {
                Self::Modified => "M",
                Self::Added => "A",
                Self::Deleted => "D",
                Self::Renamed => "R",
                Self::Untracked => "?",
                Self::Ignored => "!",
                Self::Conflicted => "U",
            }
        }
    }

    #[derive(Debug, Clone, Default)]
    pub struct GitStatus {
        pub root: PathBuf,
        pub branch: String,
        pub ahead: u32,
        pub behind: u32,
        pub files: HashMap<PathBuf, FileState>,
        pub dirs: HashMap<PathBuf, FileState>,
    }

    impl GitStatus {
        pub fn reindex(&mut self) {}
        pub fn is_clean(&self) -> bool { self.files.is_empty() }
    }

    #[derive(Debug, Clone)]
    pub struct Branch {
        pub name: String,
        pub is_remote: bool,
        pub is_head: bool,
        pub upstream: Option<String>,
        pub ahead: u32,
        pub behind: u32,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum CheckoutMode { Normal, Stash, Discard }

    #[derive(Debug, Clone)]
    pub struct Commit {
        pub sha: String,
        pub message: String,
        pub author: String,
        pub time_ms: i64,
    }

    pub fn repo_root(_dir: &Path) -> Option<PathBuf> { None }
    pub fn status(_repo_root: &Path) -> Result<GitStatus> { anyhow::bail!("git not wired on Linux yet") }
    pub fn parse_porcelain_v2(root: &Path, _raw: &[u8]) -> GitStatus {
        GitStatus { root: root.to_path_buf(), ..Default::default() }
    }
    pub fn state_for_child(_status: &GitStatus, _dir: &Path, _name: &str) -> Option<FileState> { None }
    pub fn states_in(_status: &GitStatus, _dir: &Path) -> Vec<FileState> { Vec::new() }
    pub fn branches(_root: &Path) -> Result<Vec<Branch>> { Ok(Vec::new()) }
    pub fn checkout(_root: &Path, _branch: &str, _mode: CheckoutMode) -> Result<()> { anyhow::bail!("not implemented") }
    pub fn is_valid_branch_name(name: &str) -> bool { !name.is_empty() && !name.contains(' ') }
    pub fn create_branch(_root: &Path, _name: &str, _from: Option<&str>, _checkout: bool) -> Result<()> { anyhow::bail!("not implemented") }
    pub fn delete_branch(_root: &Path, _name: &str, _force: bool) -> Result<()> { anyhow::bail!("not implemented") }
    pub fn fetch(_root: &Path, _on_progress: &mut dyn FnMut(&str)) -> Result<()> { anyhow::bail!("not implemented") }
    pub fn pull(_root: &Path, _on_progress: &mut dyn FnMut(&str)) -> Result<()> { anyhow::bail!("not implemented") }
    pub fn push(_root: &Path, _on_progress: &mut dyn FnMut(&str)) -> Result<()> { anyhow::bail!("not implemented") }
    pub fn sync(_root: &Path, _on_progress: &mut dyn FnMut(&str)) -> Result<()> { anyhow::bail!("not implemented") }
    pub fn remote_url(_root: &Path) -> Option<String> { None }
    pub fn connect_remote(_root: &Path, _url: &str) -> Result<()> { anyhow::bail!("not implemented") }
    pub fn has_changes(_root: &Path) -> bool { false }
    pub fn commit_all(_root: &Path, _message: &str) -> Result<()> { anyhow::bail!("not implemented") }
    pub fn init(_dir: &Path) -> Result<()> { anyhow::bail!("not implemented") }
    pub fn clone(_url: &str, _dest_parent: &Path, _on_progress: &mut dyn FnMut(&str)) -> Result<PathBuf> { anyhow::bail!("not implemented") }
    pub fn last_commit(_root: &Path, _path: Option<&Path>) -> Option<Commit> { None }
    pub fn last_commits_of_children(_root: &Path, _dir: &Path, _names: &[String], _max_commits: usize) -> HashMap<String, Commit> {
        HashMap::new()
    }
}

pub mod git_program {
    pub fn set(_program: &str) {}
    pub fn peek(_setting: &str) -> (Option<Option<String>>, bool) { (Some(None), true) }
    pub fn refresh(_setting: &str) -> bool { false }
    pub fn forget(_setting: &str) {}
}

pub mod handover {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use crate::single_instance::{InstanceGuard, Role};

    pub struct Limits {
        pub connect: Duration,
        pub stall: Duration,
        pub exit_wait: Duration,
    }

    pub const LIMITS: Limits = Limits {
        connect: Duration::from_secs(2),
        stall: Duration::from_secs(5),
        exit_wait: Duration::from_secs(5),
    };

    pub struct Gate {
        leaving: AtomicBool,
    }

    impl Gate {
        pub const fn new() -> Gate { Gate { leaving: AtomicBool::new(false) } }
        pub fn admit(&self) -> bool { !self.leaving.load(Ordering::Relaxed) }
        pub fn finished(&self) -> bool { false }
        pub fn try_leave(&self) -> bool {
            self.leaving.store(true, Ordering::Relaxed);
            true
        }
        pub fn leave_now(&self) { self.leaving.store(true, Ordering::Relaxed); }
        pub fn is_leaving(&self) -> bool { self.leaving.load(Ordering::Relaxed) }
        pub fn stay(&self) { self.leaving.store(false, Ordering::Relaxed); }
    }

    pub static GATE: Gate = Gate::new();
    /// For the sockets of programs that never leave half-way (DirectLook, the dock's search): always admits.
    pub static OPEN: Gate = Gate::new();

    /// Whether `RUSTYFILES_TRACE_HANDOVER` is on, as on Windows; the steps then go to the log.
    pub fn tracing() -> bool { std::env::var_os("RUSTYFILES_TRACE_HANDOVER").is_some() }
    pub fn trace(step: &str) {
        if tracing() {
            log::info!("handover: {step}");
        }
    }

    // One running rustyfiles per user: a second launch hands its folder to the first through a Unix socket in
    // $XDG_RUNTIME_DIR and ends (the Windows side does this with a named pipe). A line goes over, a line ("ok" or
    // "no") comes back. Issue 2: without it every folder opened from another program was a new process.
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;

    /// The socket each first instance listens on, by app name, from `acquire_in` until `serve_with` takes it.
    static LISTENERS: parking_lot::Mutex<Vec<(String, UnixListener)>> = parking_lot::Mutex::new(Vec::new());

    fn take_listener(app: &str) -> Option<UnixListener> {
        let mut l = LISTENERS.lock();
        let i = l.iter().position(|(a, _)| a == app)?;
        Some(l.remove(i).1)
    }

    /// Binds `app`'s socket for `serve_with` to take, taking over one a crash left behind.
    pub(crate) fn bind(app: &str) {
        if let Some(l) = listen(app) {
            LISTENERS.lock().push((app.to_string(), l));
        }
    }
    fn listen(app: &str) -> Option<UnixListener> {
        let path = socket_path(app);
        let _ = std::fs::remove_file(&path);
        let l = UnixListener::bind(&path).map_err(|e| log::warn!("single instance socket {}: {e}", path.display())).ok()?;
        // only this user may hand folders over (the socket falls back to the shared temp folder without $XDG_RUNTIME_DIR)
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        Some(l)
    }
    #[cfg(test)]
    pub(crate) fn unbind(app: &str) { let _ = std::fs::remove_file(socket_path(app)); }
    /// Sends one line to `app`: None when nobody listens, else whether it answered "ok".
    pub(crate) fn send_line(app: &str, message: &str, limit: Duration) -> Option<bool> {
        send(app, message, &Limits { connect: limit, stall: limit, exit_wait: limit })
    }

    fn socket_path(app: &str) -> PathBuf {
        let dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        dir.join(format!("{app}-{}.sock", unsafe { libc::getuid() }))
    }

    pub struct Ack(Option<UnixStream>);
    impl Ack {
        fn answer(&mut self, word: &str) -> bool {
            self.0.take().is_some_and(|mut s| s.write_all(word.as_bytes()).is_ok())
        }
        /// (the return is whether a quit was held back for this request: never here, `Gate::try_leave` holds none back)
        pub fn done(mut self) -> bool { self.answer("ok\n"); false }
        pub fn refuse(mut self) -> bool { trace("first: request refused, the second launch shows it itself"); self.answer("no\n"); false }
    }
    impl Drop for Ack {
        fn drop(&mut self) { let _ = self.answer("ok\n"); }
    }

    pub fn serve(on_message: impl Fn(String, Ack) + Send + Sync + 'static) { serve_with("rustyfiles", &GATE, on_message) }
    pub fn serve_with(app: &str, gate: &'static Gate, on_message: impl Fn(String, Ack) + Send + Sync + 'static) {
        // (a program that took no socket in `acquire_in`, such as the dock's search, makes it here)
        let Some(listener) = take_listener(app).or_else(|| listen(app)) else { return };
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = stream.set_read_timeout(Some(LIMITS.connect));
                let mut line = String::new();
                if BufReader::new(&stream).read_line(&mut line).is_err() {
                    continue;
                }
                let msg = line.trim_end_matches(['\r', '\n']).to_string();
                let mut ack = Ack(Some(stream));
                if !gate.admit() {
                    ack.answer("no\n");
                    continue;
                }
                on_message(msg, ack);
            }
        });
    }

    fn send(app: &str, message: &str, lim: &Limits) -> Option<bool> {
        let mut s = UnixStream::connect(socket_path(app)).ok()?;
        let _ = s.set_write_timeout(Some(lim.connect));
        let _ = s.set_read_timeout(Some(lim.stall));
        s.write_all(format!("{}\n", message.replace('\n', " ")).as_bytes()).ok()?;
        let mut reply = String::new();
        BufReader::new(&s).read_line(&mut reply).ok()?;
        Some(reply.trim() == "ok")
    }

    /// Brings the running window forward: Wayland gives no program that right, Hyprland's own command does.
    fn raise_running() {
        if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
            let _ = std::process::Command::new("hyprctl").args(["dispatch", "focuswindow", "class:com.rustyfiles.linux"]).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
        }
    }

    pub fn acquire(message: &str) -> Role { acquire_in("rustyfiles", message, &LIMITS) }
    pub fn send_followup(message: &str) -> bool { send("rustyfiles", message, &LIMITS).unwrap_or(false) }
    pub fn acquire_in(app: &str, message: &str, lim: &Limits) -> Role {
        // A "no" is asked again for a moment: the running one may be between two states (a window closing, one being made). Going on
        // at once made a second rustyfiles with a window of its own, which then lived on in the background (issue 2).
        let mut answer = send(app, message, lim);
        let mut tries = 0;
        while answer == Some(false) && tries < 6 {
            std::thread::sleep(Duration::from_millis(250));
            tries += 1;
            answer = send(app, message, lim);
        }
        match answer {
            Some(true) => {
                trace(&format!("second: handed over (after {tries} retries)"));
                std::thread::sleep(Duration::from_millis(150));
                raise_running();
                return Role::Forwarded;
            }
            // the running one is leaving: this one shows the folder itself (without the socket)
            Some(false) => {
                trace("second: refused, showing it here");
                return Role::Primary(InstanceGuard);
            }
            None => trace("second: nobody answered, this one is the first"),
        }
        // nobody answered: a socket left by a crash is taken over
        bind(app);
        Role::Primary(InstanceGuard)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        static TEST_GATE: Gate = Gate::new();

        #[test]
        fn a_second_launch_is_handed_to_the_first() {
            let app = format!("rf-test-{}", std::process::id());
            let lim = Limits { connect: Duration::from_secs(1), stall: Duration::from_secs(2), exit_wait: Duration::from_secs(1) };
            // nobody there: this one is the first, and holds the socket
            assert!(matches!(acquire_in(&app, "", &lim), Role::Primary(_)));
            let (tx, rx) = std::sync::mpsc::channel();
            serve_with(&app, &TEST_GATE, move |m, ack| {
                let _ = tx.send(m);
                ack.done();
            });
            assert!(matches!(send(&app, "/tmp/some folder", &lim), Some(true)));
            assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), "/tmp/some folder");
            let _ = std::fs::remove_file(socket_path(&app));
        }

        #[test]
        fn a_socket_left_by_a_crash_is_taken_over() {
            let app = format!("rf-test-stale-{}", std::process::id());
            let lim = Limits { connect: Duration::from_secs(1), stall: Duration::from_secs(1), exit_wait: Duration::from_secs(1) };
            // a socket file nobody listens on
            drop(UnixListener::bind(socket_path(&app)).unwrap());
            assert!(matches!(acquire_in(&app, "", &lim), Role::Primary(_)));
            assert!(take_listener(&app).is_some());
            let _ = std::fs::remove_file(socket_path(&app));
        }
    }
}

pub mod hash {
    use std::io::Read;
    use std::path::Path;

    #[derive(Debug, Clone, Default)]
    pub struct Hashes {
        pub md5: String,
        pub sha1: String,
        pub sha256: String,
        pub sha384: String,
        pub sha512: String,
        pub crc32: String,
        pub size: u64,
    }

    #[derive(Debug)]
    pub struct Cancelled;

    impl std::fmt::Display for Cancelled {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("Cancelled")
        }
    }
    impl std::error::Error for Cancelled {}

    const BUF: usize = 1 << 20;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn compute(
        path: &Path,
        on_progress: &mut dyn FnMut(u64, u64),
        cancel: &dyn Fn() -> bool,
    ) -> anyhow::Result<Hashes> {
        let mut f = std::fs::File::open(path)?;
        let total = f.metadata()?.len();
        compute_reader(&mut f, total, on_progress, cancel)
    }

    pub fn compute_reader(
        reader: &mut dyn Read,
        total: u64,
        on_progress: &mut dyn FnMut(u64, u64),
        cancel: &dyn Fn() -> bool,
    ) -> anyhow::Result<Hashes> {
        use md5::Md5;
        use sha1::Sha1;
        use sha2::{Digest, Sha256, Sha384, Sha512};
        let (mut md5, mut sha1, mut sha256, mut sha384, mut sha512) =
            (Md5::new(), Sha1::new(), Sha256::new(), Sha384::new(), Sha512::new());
        let mut crc = crc32fast::Hasher::new();
        let mut buf = vec![0u8; BUF];
        let mut done = 0u64;
        loop {
            if cancel() {
                return Err(Cancelled.into());
            }
            // Read a whole chunk where the reader has it, so progress is reported per MiB and not per pipe read.
            let mut n = 0;
            while n < BUF {
                let k = reader.read(&mut buf[n..])?;
                if k == 0 {
                    break;
                }
                n += k;
            }
            if n == 0 {
                break;
            }
            let chunk = &buf[..n];
            // one pass over the file fills all six
            md5.update(chunk);
            sha1.update(chunk);
            sha256.update(chunk);
            sha384.update(chunk);
            sha512.update(chunk);
            crc.update(chunk);
            done += n as u64;
            on_progress(done, total.max(done));
            if n < BUF {
                break;
            }
        }
        Ok(Hashes {
            md5: hex(&md5.finalize()),
            sha1: hex(&sha1.finalize()),
            sha256: hex(&sha256.finalize()),
            sha384: hex(&sha384.finalize()),
            sha512: hex(&sha512.finalize()),
            crc32: format!("{:08x}", crc.finalize()),
            size: done,
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn known_vectors() {
            let mut data: &[u8] = b"abc";
            let h = compute_reader(&mut data, 3, &mut |_, _| {}, &|| false).unwrap();
            assert_eq!(h.md5, "900150983cd24fb0d6963f7d28e17f72");
            assert_eq!(h.sha1, "a9993e364706816aba3e25717850c26c9cd0d89d");
            assert_eq!(h.sha256, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
            assert_eq!(h.sha384, "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7");
            assert_eq!(h.sha512, "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f");
            assert_eq!(h.crc32, "352441c2");
            assert_eq!(h.size, 3);
        }

        #[test]
        fn an_empty_reader_hashes_the_empty_string() {
            let mut data: &[u8] = b"";
            let h = compute_reader(&mut data, 0, &mut |_, _| {}, &|| false).unwrap();
            assert_eq!(h.md5, "d41d8cd98f00b204e9800998ecf8427e");
            assert_eq!(h.sha1, "da39a3ee5e6b4b0d3255bfef95601890afd80709");
            assert_eq!(h.sha256, "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
            assert_eq!(h.sha384, "38b060a751ac96384cd9327eb1b1e36a21fdb71114be07434c0cc7bf63f6e1da274edebfe76f65fbd51ad2f14898b95b");
            assert_eq!(h.sha512, "cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e");
            assert_eq!(h.crc32, "00000000");
            assert_eq!(h.size, 0);
        }

        #[test]
        fn progress_is_reported_per_chunk_and_a_cancel_stops() {
            let p = std::env::temp_dir().join(format!("rf-linux-hash-{}.bin", std::process::id()));
            std::fs::write(&p, vec![7u8; (1 << 20) * 2 + (1 << 19)]).unwrap();
            let mut calls = Vec::new();
            compute(&p, &mut |d, t| calls.push((d, t)), &|| false).unwrap();
            assert_eq!(calls.len(), 3);
            assert_eq!(calls.last().unwrap().0, (1 << 20) * 2 + (1 << 19));
            let e = compute(&p, &mut |_, _| {}, &|| true).unwrap_err();
            assert!(e.downcast_ref::<Cancelled>().is_some());
            let _ = std::fs::remove_file(&p);
        }
    }
}


pub mod known {
    use std::path::PathBuf;

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum KnownFolder { Desktop, Downloads, Documents, Pictures, Music, Videos, Profile }

    impl KnownFolder {
        pub const PINNED_DEFAULTS: [KnownFolder; 6] = [
            KnownFolder::Desktop,
            KnownFolder::Downloads,
            KnownFolder::Documents,
            KnownFolder::Pictures,
            KnownFolder::Music,
            KnownFolder::Videos,
        ];

        pub fn title(self) -> &'static str {
            match self {
                Self::Desktop => "Desktop",
                Self::Downloads => "Downloads",
                Self::Documents => "Documents",
                Self::Pictures => "Pictures",
                Self::Music => "Music",
                Self::Videos => "Videos",
                Self::Profile => "Home",
            }
        }

        pub fn this_pc_name(self) -> &'static str {
            self.title()
        }

        pub fn path(self) -> Option<PathBuf> {
            match self {
                Self::Desktop => dirs::desktop_dir(),
                Self::Downloads => dirs::download_dir(),
                Self::Documents => dirs::document_dir(),
                Self::Pictures => dirs::picture_dir(),
                Self::Music => dirs::audio_dir(),
                Self::Videos => dirs::video_dir(),
                Self::Profile => dirs::home_dir(),
            }
        }
    }

    pub fn known_folders() -> Vec<(KnownFolder, PathBuf)> {
        [
            KnownFolder::Profile,
            KnownFolder::Desktop,
            KnownFolder::Downloads,
            KnownFolder::Documents,
            KnownFolder::Pictures,
            KnownFolder::Music,
            KnownFolder::Videos,
        ]
        .into_iter()
        .filter_map(|k| k.path().filter(|p| p.exists()).map(|p| (k, p)))
        .collect()
    }
}

pub mod listing {
    use std::path::Path;
    use std::time::UNIX_EPOCH;
    use rf_core::{Entry, EntryKind};

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum ListError {
        NotFound,
        AccessDenied,
        InvalidName,
        NotReady,
        NetworkPath,
        ServerSilent,
        Os(u32),
        Cancelled,
    }

    impl std::fmt::Display for ListError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::NotFound => f.write_str("not found"),
                Self::AccessDenied => f.write_str("access denied"),
                Self::InvalidName => f.write_str("invalid name"),
                Self::NotReady => f.write_str("not ready"),
                Self::NetworkPath => f.write_str("network path"),
                Self::ServerSilent => f.write_str("server did not answer"),
                Self::Os(code) => write!(f, "OS error {code}"),
                Self::Cancelled => f.write_str("cancelled"),
            }
        }
    }
    impl std::error::Error for ListError {}

    fn map_err(e: std::io::Error) -> ListError {
        match e.kind() {
            std::io::ErrorKind::NotFound => ListError::NotFound,
            std::io::ErrorKind::PermissionDenied => ListError::AccessDenied,
            _ => ListError::Os(e.raw_os_error().unwrap_or(0) as u32),
        }
    }

    /// The name shown for a file name (audit finding 7). A valid UTF-8 name is itself; in a name
    /// that is not, every byte that does not decode becomes `\xNN` and a backslash of the name
    /// becomes `\x5C`, so two names that are not UTF-8 never show the same (the lossy conversion
    /// made every bad byte U+FFFD; a literal `\x41` in such a name was decoded too) and
    /// [`resolve`] can turn the shown name back into the real bytes when the file is operated on.
    /// What is left: a valid UTF-8 name that holds the text `\xFF` shows the same as the name with
    /// the byte 0xFF there; [`resolve`] then takes the one literally written, when it exists.
    pub fn display_name(name: &std::ffi::OsStr) -> String {
        use std::os::unix::ffi::OsStrExt;
        let mut bytes = name.as_bytes();
        if let Ok(s) = std::str::from_utf8(bytes) {
            return s.to_owned();
        }
        let mut out = String::with_capacity(bytes.len() + 8);
        loop {
            match std::str::from_utf8(bytes) {
                Ok(s) => {
                    out.push_str(&s.replace('\\', "\\x5C"));
                    return out;
                }
                Err(e) => {
                    let (good, rest) = bytes.split_at(e.valid_up_to());
                    out.push_str(&std::str::from_utf8(good).unwrap_or_default().replace('\\', "\\x5C"));
                    let bad = e.error_len().unwrap_or(rest.len());
                    for b in &rest[..bad] {
                        out.push_str(&format!("\\x{b:02X}"));
                    }
                    bytes = &rest[bad..];
                }
            }
        }
    }

    /// The `\xNN` escapes of [`display_name`] turned back into bytes; `None` when there is none.
    pub(crate) fn unescape(s: &str) -> Option<std::ffi::OsString> {
        use std::os::unix::ffi::OsStringExt;
        if !s.contains("\\x") {
            return None;
        }
        let b = s.as_bytes();
        let (mut out, mut i, mut any) = (Vec::with_capacity(b.len()), 0, false);
        while i < b.len() {
            let hex = b.get(i + 2..i + 4).filter(|h| h.iter().all(u8::is_ascii_hexdigit)).and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok());
            match hex {
                Some(v) if b[i] == b'\\' && b[i + 1] == b'x' => {
                    out.push(v);
                    i += 4;
                    any = true;
                }
                _ => {
                    out.push(b[i]);
                    i += 1;
                }
            }
        }
        any.then(|| std::ffi::OsString::from_vec(out))
    }

    /// The real path for a path built from shown names (audit finding 7): each component that does
    /// not exist as written but does once its `\xNN` escapes are decoded is taken decoded. A path
    /// that already holds the real bytes comes back as it is.
    /// A decoded component that holds a slash or NUL, or is `.` or `..`, is never taken (a typed
    /// `\x2E\x2E` must not climb out of the folder).
    /// ponytail: a folder holding both a file literally named `a\xFF` (valid UTF-8) and one named
    /// `a` + byte 0xFF shows both as `a\xFF`, and the literal one wins; escaping the backslash of
    /// every UTF-8 name too would end that, at the cost of showing ordinary names differently.
    pub fn resolve(path: &std::path::Path) -> std::path::PathBuf {
        use std::os::unix::ffi::OsStrExt;
        use std::path::{Component, PathBuf};
        if !path.as_os_str().to_str().is_some_and(|s| s.contains("\\x")) || std::fs::symlink_metadata(path).is_ok() {
            return path.to_path_buf();
        }
        let (mut out, mut changed) = (PathBuf::new(), false);
        for c in path.components() {
            match c {
                Component::Normal(n) => {
                    let literal = out.join(n);
                    match n.to_str().and_then(unescape) {
                        // (M1: only a decoded name that is NOT UTF-8 can have come from `display_name`; a UTF-8 one
                        // that is missing as written is simply missing, never another file such as `aA` for `a\x41`)
                        Some(raw) if std::str::from_utf8(raw.as_bytes()).is_err() && plain_component(&raw) && std::fs::symlink_metadata(&literal).is_err() && std::fs::symlink_metadata(out.join(&raw)).is_ok() => {
                            out.push(raw);
                            changed = true;
                        }
                        _ => out = literal,
                    }
                }
                c => out.push(c.as_os_str()),
            }
        }
        // (nothing decoded: the path exactly as it came, so a URL handed to `open` keeps its `//`)
        if changed { out } else { path.to_path_buf() }
    }

    /// A decoded name that is one name: not empty, `.` or `..`, no slash, no NUL.
    fn plain_component(raw: &std::ffi::OsStr) -> bool {
        use std::os::unix::ffi::OsStrExt;
        let b = raw.as_bytes();
        !b.is_empty() && b != b"." && b != b".." && !b.iter().any(|&c| c == b'/' || c == 0)
    }

    /// [`resolve`] for each path (the clipboard, a drag and "open with" got the shown names and
    /// other programs found no such file).
    pub fn real_paths(paths: &[std::path::PathBuf]) -> Vec<std::path::PathBuf> {
        paths.iter().map(|p| resolve(p)).collect()
    }

    /// An entry for a name whose metadata cannot be read (audit finding 8: such names were dropped
    /// and the folder looked complete): kind from the directory record, no size, no dates.
    pub(crate) fn bare_entry(name: &str, ft: Option<std::fs::FileType>, link: bool) -> Entry {
        let is_dir = ft.is_some_and(|t| t.is_dir());
        let mut attrs = 0u32;
        if is_dir { attrs |= rf_core::entry::attrs::DIRECTORY; }
        if name.starts_with('.') { attrs |= rf_core::entry::attrs::HIDDEN; }
        if link { attrs |= rf_core::entry::attrs::REPARSE_POINT; }
        let mut e = Entry::new(name, if is_dir { EntryKind::Dir } else { EntryKind::File }, 0, 0, 0, attrs);
        e.link = link;
        e
    }

    pub(crate) fn entry_from(name: &str, meta: &std::fs::Metadata, link: bool) -> Entry {
        let is_dir = meta.is_dir();
        let kind = if is_dir { EntryKind::Dir } else { EntryKind::File };
        let to_ms = |t: std::io::Result<std::time::SystemTime>| -> i64 {
            t.ok()
                .and_then(|s| s.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_millis() as i64)
        };
        let mut attrs = 0u32;
        if is_dir { attrs |= rf_core::entry::attrs::DIRECTORY; }
        if name.starts_with('.') { attrs |= rf_core::entry::attrs::HIDDEN; }
        if meta.permissions().readonly() { attrs |= rf_core::entry::attrs::READONLY; }
        if link { attrs |= rf_core::entry::attrs::REPARSE_POINT; }
        let mut e = Entry::new(
            name,
            kind,
            if is_dir { 0 } else { meta.len() },
            to_ms(meta.modified()),
            to_ms(meta.created()),
            attrs,
        );
        e.link = link;
        e
    }

    /// Minimal `read_dir` scaffolding so opening a folder works; full POSIX
    /// listing with tests lands in the next PR.
    pub fn list_dir(
        dir: &Path,
        batch_size: usize,
        cancel: &dyn Fn() -> bool,
        on_batch: &mut dyn FnMut(Vec<Entry>),
    ) -> Result<usize, ListError> {
        let real = resolve(dir);
        if real != dir {
            return list_dir(&real, batch_size, cancel, on_batch);
        }
        // a drive in the list that is not mounted yet: opening it mounts it (udisks2)
        if !dir.exists() {
            match crate::devices::mount_for(dir) {
                Ok(Some(at)) if at != dir => {
                    let r = list_dir(&at, batch_size, cancel, on_batch);
                    // (the view asks for its note by the folder it opened, not by where it got mounted)
                    crate::notices::rekey(&at, dir);
                    return r;
                }
                Ok(Some(_)) => {}
                Ok(None) => return Err(ListError::NotFound),
                Err(e) => {
                    log::warn!("mount {}: {e:#}", dir.display());
                    return Err(ListError::NotReady);
                }
            }
        }
        let rd = std::fs::read_dir(dir).map_err(map_err)?;
        let cap = batch_size.max(1).min(4096);
        let mut batch = Vec::with_capacity(cap);
        let mut total = 0usize;
        let (mut unreadable, mut no_meta) = (0usize, 0usize);
        for item in rd {
            if cancel() {
                return Err(ListError::Cancelled);
            }
            // (a record the kernel could not give has no name to show: counted and told below)
            let Ok(de) = item else {
                unreadable += 1;
                continue;
            };
            let name = display_name(&de.file_name());
            let ft = de.file_type().ok();
            let link = ft.is_some_and(|t| t.is_symlink());
            let entry = match de.metadata().or_else(|_| std::fs::symlink_metadata(de.path())) {
                Ok(meta) => entry_from(&name, &meta, link),
                Err(_) => {
                    no_meta += 1;
                    bare_entry(&name, ft, link)
                }
            };
            batch.push(entry);
            total += 1;
            if batch.len() >= cap {
                on_batch(std::mem::replace(&mut batch, Vec::with_capacity(cap)));
            }
        }
        if !batch.is_empty() {
            on_batch(batch);
        }
        if unreadable > 0 || no_meta > 0 {
            let note = format!("{}: {unreadable} entries could not be read, {no_meta} shown without size or dates", dir.display());
            log::warn!("list {note}");
            crate::notices::push(dir, note);
        }
        Ok(total)
    }

    pub fn stat_entry(dir: &Path, name: &str) -> Result<Option<Entry>, ListError> {
        let path = resolve(&dir.join(name));
        let link = std::fs::symlink_metadata(&path).map_or(false, |m| m.file_type().is_symlink());
        match std::fs::metadata(&path).or_else(|_| std::fs::symlink_metadata(&path)) {
            Ok(meta) => Ok(Some(entry_from(name, &meta, link))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(map_err(e)),
        }
    }
}

pub mod look {
    pub mod keys {
        pub const VK_RETURN: u32 = 0x0D;
        pub const VK_ESCAPE: u32 = 0x1B;
        pub const VK_SPACE: u32 = 0x20;
        pub const VK_LEFT: u32 = 0x25;
        pub const VK_UP: u32 = 0x26;
        pub const VK_RIGHT: u32 = 0x27;
        pub const VK_DOWN: u32 = 0x28;
        pub const VK_F5: u32 = 0x74;
        pub const VK_F11: u32 = 0x7A;
        pub const HOLD_CLOSE_MS: u64 = 750;
        pub const GUARD_MS: u64 = 1000;

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum LookKey { Space, Enter, Escape, Up, Down, Left, Right, F5, F11 }
        impl LookKey {
            pub fn from_vk(_vk: u32) -> Option<LookKey> { None }
        }

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum LookAction { Toggle, RunAndClose, Close, Reload, Fullscreen, SelectionMoved }

        #[derive(Default)]
        pub struct KeyGate;
        impl KeyGate {
            pub fn new() -> KeyGate { KeyGate }
            pub fn foreground_changed(&mut self) {}
            pub fn space_held(&self) -> bool { false }
            pub fn pointer_used(&mut self) {}
            pub fn on_key(&mut self, _vk: u32, _down: bool, _modifiers: bool, _now_ms: u64, _target_ok: bool) -> Option<LookAction> {
                None
            }
        }
    }

    pub mod target {
        use std::path::PathBuf;

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum TargetKind { Explorer, Desktop, Dialog, Everything, DirectoryOpus, None }

        pub enum ExplorerPlace {
            Path(PathBuf),
            Shell(String),
            None,
        }

        pub fn classify(_class: &str, _title: &str, _has_shell_view: bool, _has_dui_view: bool) -> TargetKind {
            TargetKind::None
        }
        pub fn foreground_target() -> (TargetKind, isize) { (TargetKind::None, 0) }
        pub fn is_typing(_hwnd: isize) -> bool { false }
        pub fn selected_path(_kind: TargetKind, _hwnd: isize) -> Option<PathBuf> { None }
        pub fn explorer_place(_hwnd: isize) -> Option<crate::explorer_catch::Caught> { None }
        pub fn explorer_place_now(_hwnd: isize) -> ExplorerPlace { ExplorerPlace::None }
        pub fn open_explorer_folders() -> Vec<PathBuf> { Vec::new() }
    }

    pub mod hook {
        use super::keys::LookAction;
        use super::target::TargetKind;

        pub struct LookEvent {
            pub action: LookAction,
            pub target: TargetKind,
            pub hwnd: isize,
        }

        pub struct HookHandle;
        impl HookHandle {
            pub fn stop(self) {}
        }

        pub fn set_own_windows(_hwnds: Vec<isize>) {}
        pub fn pointer_in_preview() {}
        pub fn start(_on_event: impl Fn(LookEvent) + Send + 'static) -> HookHandle { HookHandle }
    }

    pub mod win {
        pub fn work_area_at_cursor() -> [f32; 4] { [0.0, 0.0, 1920.0, 1080.0] }
        pub fn work_area_of(_hwnd: isize) -> [f32; 4] { [0.0, 0.0, 1920.0, 1080.0] }
        pub fn allow_any_foreground() {}
        pub fn set_topmost(_hwnd: isize, _on: bool) {}
        pub fn set_rect(_hwnd: isize, _rect: [f32; 4], _scale: f32) {}
        pub fn set_show_in_taskbar(_hwnd: isize, _show: bool) {}
        pub fn process_running(_exe: &str) -> bool { false }
        pub fn in_top_strip(_p: (i32, i32), _width: i32, _strip: i32) -> bool { false }
        pub fn pointer_in_top_strip(_hwnd: isize, _strip: i32) -> bool { false }
        pub fn raise_without_focus(_hwnd: isize) {}
    }

    pub mod decode {
        use std::path::Path;
        use crate::thumbs::Bgra;

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum DecodedSource {
            Image,
            WindowsCodec,
            EmbeddedJpeg,
            ShellThumbnail,
            ShellImage,
        }

        pub struct Decoded {
            pub source: DecodedSource,
            pub frames: Vec<(Bgra, u32)>,
            pub orientation: u8,
            pub exif: Vec<(String, String)>,
            pub width: u32,
            pub height: u32,
        }

        pub fn is_raw(_ext: &str) -> bool { false }
        pub fn decode_raw_preview(_path: &Path, _max_side: u32) -> Option<Decoded> { None }
        /// Size as shown (EXIF turn applied), read from the header only.
        pub fn dimensions(path: &Path) -> Option<(u32, u32)> {
            use image::ImageDecoder;
            if !crate::thumbnails::decodable(path) {
                return None;
            }
            // header only: `into_decoder` reads no pixels, so this is cheap even for a huge picture
            let mut dec = image::ImageReader::open(path).ok()?.with_guessed_format().ok()?.into_decoder().ok()?;
            dec.set_limits(crate::thumbnails::limits()).ok()?;
            let (w, h) = dec.dimensions();
            let turned = dec.orientation().map(|o| matches!(o,
                image::metadata::Orientation::Rotate90 | image::metadata::Orientation::Rotate270
                | image::metadata::Orientation::Rotate90FlipH | image::metadata::Orientation::Rotate270FlipH)).unwrap_or(false);
            Some(if turned { (h, w) } else { (w, h) })
        }

        /// Most frames and most bytes (after shrinking) an animation may keep in memory.
        const MAX_GIF_FRAMES: usize = 300;
        const MAX_GIF_BYTES: usize = 256 * 1024 * 1024;

        /// An animated GIF as shrunk frames, shrunk one at a time so the originals are never all held at once.
        /// `Ok(None)` for a still picture; `Err` when the animation passes the frame or memory budget.
        fn animated_gif(path: &Path, max_side: u32) -> anyhow::Result<Option<Vec<(Bgra, u32)>>> {
            use image::{AnimationDecoder, ImageDecoder};
            if path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref() != Some("gif") {
                return Ok(None);
            }
            let file = std::io::BufReader::new(std::fs::File::open(path)?);
            let mut dec = image::codecs::gif::GifDecoder::new(file)?;
            dec.set_limits(crate::thumbnails::limits())?;
            let mut out: Vec<(Bgra, u32)> = Vec::new();
            let mut bytes = 0usize;
            for f in dec.into_frames() {
                let f = f?;
                anyhow::ensure!(out.len() < MAX_GIF_FRAMES, "this animation has more than {MAX_GIF_FRAMES} frames");
                let (n, d) = f.delay().numer_denom_ms();
                let ms = if d == 0 { 100 } else { (n / d).max(20) };
                let b = crate::thumbnails::to_bgra(&crate::thumbnails::fit(f.into_buffer(), max_side));
                bytes = bytes.saturating_add(b.data.len());
                anyhow::ensure!(bytes <= MAX_GIF_BYTES, "this animation is too large to show");
                out.push((b, ms));
            }
            Ok(if out.len() < 2 { None } else { Some(out) })
        }

        pub fn decode_full(path: &Path, max_side: u32) -> anyhow::Result<Decoded> {
            let img = crate::thumbnails::open_oriented(path)?;
            let (width, height) = img.dimensions();
            let frames = match animated_gif(path, max_side)? {
                Some(f) => f,
                None => vec![(crate::thumbnails::to_bgra(&crate::thumbnails::fit(img, max_side)), 0)],
            };
            Ok(Decoded { source: DecodedSource::Image, frames, orientation: 1, exif: Vec::new(), width, height })
        }
        pub fn decode_picture(path: &Path, max_side: u32) -> anyhow::Result<Decoded> { decode_full(path, max_side) }
        pub fn decode_raw_detail(
            _path: &Path,
            _max_side: u32,
            _preview_orientation: u8,
            _preview_size: (u32, u32),
        ) -> anyhow::Result<Decoded> {
            anyhow::bail!("RAW decode not implemented on Linux yet")
        }
        pub fn same_raw_aspect(_a: (u32, u32), _b: (u32, u32)) -> bool { true }
    }

    pub mod pdf {
        use std::path::Path;
        use crate::thumbs::Bgra;

        pub const MAX_WIDTH: u32 = 4096;
        /// No page is rasterised taller than this, however tall the page (a 4096-wide strip of a poster page
        /// would otherwise be hundreds of megabytes).
        pub const MAX_HEIGHT: u32 = 8192;
        /// A poppler tool that has not finished by now is killed.
        const TOOL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

        #[derive(Debug, PartialEq, Eq)]
        pub enum PdfError { Password, Unreadable }
        impl std::fmt::Display for PdfError {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(match self { PdfError::Password => "PDF password error", PdfError::Unreadable => "PDF cannot be read" })
            }
        }
        impl std::error::Error for PdfError {}

        /// A PDF read through poppler's `pdfinfo` and `pdftoppm` (no library is linked in); without them
        /// `open` fails with a message that says what to install, and the viewer shows it. One `pdfinfo` per
        /// document reads the page count and every page's size. Passwords are not supported: poppler only takes
        /// one on the command line, where every user of the machine could read it.
        pub struct Pdf {
            path: std::path::PathBuf,
            sizes: Vec<Option<(f32, f32)>>,
        }

        fn drain<R: std::io::Read + Send + 'static>(r: Option<R>) -> std::thread::JoinHandle<Vec<u8>> {
            std::thread::spawn(move || {
                let mut v = Vec::new();
                if let Some(mut r) = r {
                    let _ = r.read_to_end(&mut v);
                }
                v
            })
        }

        /// Runs a tool to its end, or kills it after [`TOOL_TIMEOUT`].
        fn run(c: std::process::Command) -> anyhow::Result<std::process::Output> {
            run_for(c, TOOL_TIMEOUT)
        }

        fn run_for(mut c: std::process::Command, limit: std::time::Duration) -> anyhow::Result<std::process::Output> {
            let program = c.get_program().to_string_lossy().into_owned();
            c.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
            let mut child = c.spawn().map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    anyhow::anyhow!("PDF preview needs poppler-utils (pdfinfo, pdftoppm) installed")
                } else {
                    anyhow::Error::from(e)
                }
            })?;
            let (so, se) = (drain(child.stdout.take()), drain(child.stderr.take()));
            let start = std::time::Instant::now();
            let status = loop {
                if let Some(s) = child.try_wait()? {
                    break s;
                }
                if start.elapsed() > limit {
                    let _ = child.kill();
                    let _ = child.wait();
                    anyhow::bail!("{program} took too long and was stopped");
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            };
            Ok(std::process::Output { status, stdout: so.join().unwrap_or_default(), stderr: se.join().unwrap_or_default() })
        }

        fn parse_pages(info: &str) -> Option<u32> {
            info.lines().find_map(|l| l.strip_prefix("Pages:")).and_then(|v| v.trim().parse().ok())
        }

        fn parse_size_after(rest: &str) -> Option<(f32, f32)> {
            let mut it = rest.split(" x ");
            let w = it.next()?.trim().parse().ok()?;
            let h = it.next()?.trim().split_whitespace().next()?.parse().ok()?;
            Some((w, h))
        }

        fn parse_page_size(info: &str) -> Option<(f32, f32)> {
            parse_size_after(info.lines().find(|l| l.starts_with("Page") && l.contains("size:"))?.split("size:").nth(1)?)
        }

        /// Every `Page   N size: W x H pts` line of a `pdfinfo -f 1 -l <last>` listing, by page.
        fn parse_all_sizes(info: &str, pages: u32) -> Vec<Option<(f32, f32)>> {
            let mut v = vec![None; pages as usize];
            for l in info.lines().filter(|l| l.starts_with("Page") && l.contains("size:")) {
                let n = l.strip_prefix("Page").and_then(|r| r.split_whitespace().next()).and_then(|n| n.parse::<usize>().ok());
                if let (Some(n), Some(sz)) = (n, l.split("size:").nth(1).and_then(parse_size_after)) {
                    if (1..=v.len()).contains(&n) {
                        v[n - 1] = Some(sz);
                    }
                }
            }
            v
        }

        /// A private scratch folder, made with `create_dir` (so an existing or planted one is an error, never
        /// reused) and removed when dropped.
        struct Scratch(std::path::PathBuf);
        impl Scratch {
            fn new() -> std::io::Result<Scratch> {
                use std::os::unix::fs::DirBuilderExt;
                for _ in 0..20 {
                    let p = std::env::temp_dir().join(format!("rf-pdf-{}-{}", std::process::id(), crate::thumbnails::rand_hex()));
                    match std::fs::DirBuilder::new().mode(0o700).create(&p) {
                        Ok(()) => return Ok(Scratch(p)),
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                        Err(e) => return Err(e),
                    }
                }
                Err(std::io::Error::other("cannot make a scratch folder"))
            }
        }
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        impl Pdf {
            pub fn open(path: &Path, password: Option<&str>) -> anyhow::Result<Pdf> {
                if password.is_some() {
                    return Err(anyhow::Error::from(PdfError::Unreadable)
                        .context("PDF passwords are not supported on Linux (poppler only takes them on the command line)"));
                }
                // absolute, so a name that starts with '-' is never read as an option
                let path = std::fs::canonicalize(path)?;
                let mut c = std::process::Command::new("pdfinfo");
                c.args(["-f", "1", "-l", "100000"]).arg(&path);
                let out = run(c)?;
                if !out.status.success() {
                    let err = String::from_utf8_lossy(&out.stderr);
                    if err.contains("ncorrect password") {
                        return Err(anyhow::Error::from(PdfError::Password).context("this PDF requires a password"));
                    }
                    return Err(anyhow::Error::from(PdfError::Unreadable).context(err.trim().to_string()));
                }
                let text = String::from_utf8_lossy(&out.stdout);
                let pages = parse_pages(&text).ok_or(PdfError::Unreadable)?;
                Ok(Pdf { sizes: parse_all_sizes(&text, pages), path })
            }
            pub fn page_count(&self) -> u32 { self.sizes.len() as u32 }
            pub fn page_size(&self, index: u32) -> anyhow::Result<(f32, f32)> {
                self.sizes.get(index as usize).copied().flatten().ok_or_else(|| anyhow::anyhow!("page {} has no size", index + 1))
            }
            pub fn render(&self, index: u32, width: u32) -> anyhow::Result<Bgra> {
                let mut width = width.clamp(1, MAX_WIDTH);
                if let Ok((pw, ph)) = self.page_size(index) {
                    let height = width as f64 * f64::from(ph) / f64::from(pw.max(1.0));
                    if height > f64::from(MAX_HEIGHT) {
                        width = ((f64::from(width) * f64::from(MAX_HEIGHT) / height) as u32).max(1);
                    }
                }
                let n = (index + 1).to_string();
                let dir = Scratch::new()?;
                let root = dir.0.join("page");
                let mut c = std::process::Command::new("pdftoppm");
                c.args(["-f", &n, "-l", &n, "-png", "-singlefile", "-scale-to-x", &width.to_string(), "-scale-to-y", "-1"]).arg(&self.path).arg(&root);
                let out = run(c)?;
                anyhow::ensure!(out.status.success(), "pdftoppm: {}", String::from_utf8_lossy(&out.stderr).trim());
                let img = image::open(root.with_extension("png"))?.into_rgba8();
                Ok(crate::thumbnails::to_bgra(&img))
            }
        }

        #[cfg(test)]
        mod tests {
            use super::*;

            #[test]
            fn parses_pdfinfo_output() {
                assert_eq!(parse_pages("Title: x\nPages:           19\nEncrypted: no"), Some(19));
                assert_eq!(parse_page_size("Page    1 size:  609.714 x 789.041 pts\nPage 1 rot: 0"), Some((609.714, 789.041)));
                assert_eq!(parse_page_size("Page    1 size:  595 x 842 pts (A4)"), Some((595.0, 842.0)));
            }

            #[test]
            fn parses_every_page_size_from_one_listing() {
                let v = parse_all_sizes("Pages: 2\nPage    1 size: 595 x 842 pts (A4)\nPage    2 size: 100.5 x 200 pts\n", 2);
                assert_eq!(v, vec![Some((595.0, 842.0)), Some((100.5, 200.0))]);
            }

            #[test]
            fn scratch_folders_are_unique_private_and_removed_on_drop() {
                use std::os::unix::fs::PermissionsExt;
                let (a, b) = (Scratch::new().unwrap(), Scratch::new().unwrap());
                assert_ne!(a.0, b.0);
                assert_eq!(std::fs::metadata(&a.0).unwrap().permissions().mode() & 0o777, 0o700);
                let p = a.0.clone();
                drop(a);
                assert!(!p.exists());
            }

            #[test]
            fn a_tool_that_hangs_is_killed_and_a_password_is_refused() {
                let mut c = std::process::Command::new("sleep");
                c.arg("30");
                let t = std::time::Instant::now();
                let e = run_for(c, std::time::Duration::from_millis(200)).unwrap_err();
                assert!(e.to_string().contains("too long") && t.elapsed().as_secs() < 5);
                assert!(Pdf::open(Path::new("/nonexistent.pdf"), Some("x")).is_err());
                let e = Pdf::open(Path::new("/nonexistent.pdf"), Some("x")).err().unwrap();
                assert!(format!("{e:#}").contains("passwords are not supported"));
            }

            #[test]
            fn opens_and_renders_a_pdf_when_poppler_is_installed() {
                let f = Path::new("/usr/share/doc/shared-mime-info/shared-mime-info-spec.pdf");
                if !f.exists() || std::process::Command::new("pdftoppm").arg("-v").output().is_err() {
                    return;
                }
                let pdf = Pdf::open(f, None).unwrap();
                assert!(pdf.page_count() > 1);
                let (w, h) = pdf.page_size(0).unwrap();
                assert!(w > 0.0 && h > w);
                let img = pdf.render(0, 300).unwrap();
                assert_eq!(img.width, 300);
                assert!(img.height > 300);
                assert!(Pdf::open(Path::new("/nonexistent.pdf"), None).is_err());
            }
        }
    }
}

pub mod memory {
    pub fn trim_working_set() {}
}

pub mod openrules {
    use std::path::Path;
    use std::sync::{Arc, OnceLock};
    use parking_lot::RwLock;
    use rf_core::openrules::OpenRule;

    fn store() -> &'static RwLock<Arc<Vec<OpenRule>>> {
        static RULES: OnceLock<RwLock<Arc<Vec<OpenRule>>>> = OnceLock::new();
        RULES.get_or_init(|| RwLock::new(Arc::new(Vec::new())))
    }

    pub fn set(rules: Vec<OpenRule>) { *store().write() = Arc::new(rules); }
    pub fn set_open_alone(_on: bool) {}
    pub fn rules() -> Arc<Vec<OpenRule>> { store().read().clone() }
    pub fn programs_for(path: &Path) -> Vec<String> {
        match rf_core::openrules::ext_of(path) {
            Some(ext) => rf_core::openrules::programs_for(&rules(), &ext).to_vec(),
            None => Vec::new(),
        }
    }
    pub fn open_many(files: Vec<std::path::PathBuf>, _sort: rf_core::SortSpec) {
        for f in files {
            if let Err(e) = open(&f) {
                log::warn!("open {f:?}: {e:#}");
            }
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Opened { Default, With(String) }

    pub fn default_for(path: &Path, rules: &[OpenRule], is_dir: impl Fn(&Path) -> bool) -> Option<String> {
        let ext = rf_core::openrules::ext_of(path)?;
        let program = rf_core::openrules::default_program(rules, &ext)?;
        (!is_dir(path)).then(|| program.to_string())
    }
    pub fn open(path: &Path) -> anyhow::Result<Opened> {
        open_in_order(path, rf_core::sort::SortKey::Name, true)
    }
    pub fn open_in_order(path: &Path, _key: rf_core::sort::SortKey, _ascending: bool) -> anyhow::Result<Opened> {
        if let Some(program) = default_for(path, &rules(), |p| p.is_dir()) {
            match open_in(&program, path) {
                Ok(()) => return Ok(Opened::With(program)),
                Err(e) => log::warn!("open rules: {program:?} could not be started for {path:?}: {e:#}"),
            }
        }
        crate::shell::open(path)?;
        Ok(Opened::Default)
    }
    pub fn open_in(program: &str, file: &Path) -> anyhow::Result<()> {
        crate::open::open_in(program, file)
    }
}

pub mod organize {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use rf_core::organize::{FileFact, FileKind, ProtectedPaths, Step};

    pub trait Recycler {
        fn can_recycle(&self, path: &Path) -> bool;
        fn bin_takes(&self, _path: &Path) -> bool { true }
        fn recycle(&self, paths: &[PathBuf]) -> anyhow::Result<Vec<(PathBuf, PathBuf)>>;
    }

    pub const SETTLE_MS: i64 = 10_000;
    pub const AUTO_CAP: usize = 500;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Why { Gone, NotAFile, Hidden, Partial, OutsideRoot, Link, InUse, TooYoung, NoRecycleBin, BinRefuses, Changed }
    impl Why {
        pub fn text(self) -> &'static str { "" }
        pub fn retry_later(self) -> bool { false }
    }

    #[derive(Debug, Clone)]
    pub struct Skip { pub path: PathBuf, pub why: Why }
    #[derive(Debug, Clone)]
    pub struct Failure { pub path: PathBuf, pub message: String }

    #[derive(Debug, Clone, Default)]
    pub struct Record {
        pub token: u64,
        pub moves: Vec<(PathBuf, PathBuf)>,
        pub recycled: Vec<(PathBuf, PathBuf)>,
        pub created_dirs: Vec<PathBuf>,
    }
    impl Record {
        pub fn count(&self) -> usize { self.moves.len() + self.recycled.len() }
    }

    #[derive(Debug, Clone, Default)]
    pub struct Report {
        pub record: Record,
        pub failed: Vec<Failure>,
        pub skipped: Vec<Skip>,
        pub deferred_by_cap: usize,
        pub cancelled: bool,
    }
    impl Report {
        pub fn retry_later(&self) -> Vec<PathBuf> { Vec::new() }
    }

    #[derive(Debug, Clone)]
    pub struct RunOptions { pub automatic: bool, pub cap: usize, pub now_ms: i64 }
    impl RunOptions {
        pub fn manual(now_ms: i64) -> Self { Self { automatic: false, cap: usize::MAX, now_ms } }
        pub fn automatic(now_ms: i64) -> Self { Self { automatic: true, cap: AUTO_CAP, now_ms } }
    }

    pub struct ShellRecycler { pub tracker: Arc<crate::fileops::Tracker> }
    impl Recycler for ShellRecycler {
        fn can_recycle(&self, _path: &Path) -> bool { false }
        fn recycle(&self, _paths: &[PathBuf]) -> anyhow::Result<Vec<(PathBuf, PathBuf)>> {
            anyhow::bail!("not implemented on Linux yet")
        }
    }

    #[derive(Debug, Clone, Copy, Default)]
    pub struct BinSettings { pub disabled: bool, pub max_bytes: Option<u64>, pub drive_bytes: u64 }
    pub fn bin_accepts(_s: BinSettings, _size: u64) -> bool { false }
    pub fn bin_settings(_path: &Path) -> BinSettings { BinSettings::default() }
    pub fn move_no_replace(from: &Path, to: &Path) -> std::io::Result<()> { crate::fileops::rename_no_replace(from, to) }
    pub fn run(_steps: &[Step], _opts: &RunOptions, _recycler: &dyn Recycler, _progress: &dyn Fn(usize, usize, &str), _cancel: &AtomicBool) -> Report {
        Report::default()
    }

    #[derive(Debug, Clone, Default)]
    pub struct UndoReport { pub restored: usize, pub failed: Vec<Failure> }
    pub fn undo_moves(_rec: &Record) -> UndoReport { UndoReport::default() }
    pub fn redo_moves(_rec: &Record) -> UndoReport { UndoReport::default() }
    pub fn scan(_root: &Path, _subfolders: bool, _classify: fn(&str) -> FileKind, _protected: &ProtectedPaths, _cancelled: &dyn Fn() -> bool) -> Vec<FileFact> {
        Vec::new()
    }
    pub fn facts_for_names(_dir: &Path, _names: &[String], _classify: fn(&str) -> FileKind) -> Vec<FileFact> { Vec::new() }
    pub fn facts_for_paths(_paths: &[PathBuf], _classify: fn(&str) -> FileKind) -> Vec<FileFact> { Vec::new() }
    pub fn folder_problem(_root: &Path) -> Option<String> { None }
    pub fn exists(p: &Path) -> bool { p.exists() }
}

pub mod osver {
    pub const SYSTEM_BACKDROP_BUILD: u32 = 22621;
    pub fn build() -> u32 { 0 }
    pub fn system_backdrops() -> bool { false }
    pub fn has_system_backdrops(_build: u32) -> bool { false }
}

pub mod ownfolder {
    use std::path::{Path, PathBuf};

    pub fn is_inside(dir: &Path, root: &Path) -> bool { dir.starts_with(root) }
    pub fn install_root(_exe: &Path) -> Option<PathBuf> { None }
    pub fn neutral(profile: Option<PathBuf>, temp: PathBuf) -> PathBuf { profile.unwrap_or(temp) }
    pub fn must_leave(_exe: &Path, _cwd: &Path) -> bool { false }
    pub fn leave() -> Option<PathBuf> { None }
}

pub mod pane_picture {
    use std::path::Path;
    use crate::thumbs::Bgra;

    pub fn handles(_path: &Path) -> bool { false }
    pub fn decode(_path: &Path, _max_side: u32) -> anyhow::Result<Bgra> {
        anyhow::bail!("not implemented on Linux yet")
    }
}

pub mod pe {
    use std::path::Path;

    #[derive(Debug, Clone, Default)]
    pub struct PeInfo {
        pub arch: &'static str,
        pub version: Option<String>,
        pub product: Option<String>,
        pub company: Option<String>,
        pub description: Option<String>,
        pub product_version: Option<String>,
        pub copyright: Option<String>,
        pub original_filename: Option<String>,
        pub language: Option<String>,
        pub trademarks: Option<String>,
        pub internal_name: Option<String>,
    }

    pub fn info(_path: &Path) -> Option<PeInfo> { None }
}

pub mod portable {
    use std::path::{Path, PathBuf};

    pub fn data_dir_for(_exe: &Path, _is_file: &dyn Fn(&Path) -> bool) -> Option<PathBuf> { None }
    pub fn data_dir() -> Option<PathBuf> { None }
    pub fn launcher() -> Option<PathBuf> { None }
    pub fn mark_window(_hwnd: isize, _app_id: &str) {}
}

pub mod psd_thumb {
    use std::path::Path;
    use crate::thumbs::Bgra;

    pub fn handles(_path: &Path) -> bool { false }
    pub fn thumbnail(_path: &Path, _size: u32) -> Option<Bgra> { None }
}

pub mod recycle {
    use std::path::{Path, PathBuf};

    #[derive(Debug, Clone)]
    pub struct RecycleItem {
        pub name: String,
        pub original_location: String,
        pub deleted_ms: i64,
        pub size: u64,
        pub parsing_path: String,
        pub is_dir: bool,
    }

    #[derive(Debug, Clone, Default)]
    pub struct Restored {
        pub done: usize,
        pub gone: usize,
        pub taken: Vec<(PathBuf, PathBuf)>,
    }

    pub struct ShellBin;
    impl ShellBin {
        /// Same constructor as the Windows one; the paths are not needed without a shell recycle bin.
        pub fn new(_paths: &[String]) -> Self { Self }
    }
    impl crate::organize::Recycler for ShellBin {
        fn can_recycle(&self, path: &Path) -> bool {
            let Some(trash) = rf_core::freedesktop_trash::Trash::from_env() else { return false };
            !path.starts_with(trash.root())
        }
        fn recycle(&self, paths: &[PathBuf]) -> anyhow::Result<Vec<(PathBuf, PathBuf)>> {
            let trash = rf_core::freedesktop_trash::Trash::from_env()
                .ok_or_else(|| anyhow::anyhow!("cannot determine home trash directory"))?;
            let mut moved = Vec::new();
            for (orig, res) in trash.trash(paths) {
                match res {
                    Ok(dest) => moved.push((orig, dest)),
                    Err(e) => return Err(anyhow::anyhow!("{}: {e}", orig.display())),
                }
            }
            Ok(moved)
        }
    }
    impl rf_core::recycle_bin::BinBackend for ShellBin {
        fn list_keys(&self) -> anyhow::Result<Vec<String>> { list_keys_only() }
        fn delete_keys(&self, keys: &[String]) -> anyhow::Result<()> { delete_by_keys(keys) }
    }

    fn to_recycle_item(item: rf_core::freedesktop_trash::TrashItem) -> RecycleItem {
        let original_location = item.original_location();
        let parsing_path = item.trashed_path.to_string_lossy().into_owned();
        RecycleItem {
            name: item.name,
            original_location,
            deleted_ms: item.deleted_ms,
            size: item.size,
            parsing_path,
            is_dir: item.is_dir,
        }
    }

    fn home_trash() -> anyhow::Result<rf_core::freedesktop_trash::Trash> {
        rf_core::freedesktop_trash::Trash::from_env()
            .ok_or_else(|| anyhow::anyhow!("cannot determine home trash directory"))
    }

    fn list_in(trash: &rf_core::freedesktop_trash::Trash) -> anyhow::Result<Vec<RecycleItem>> {
        Ok(trash.list()?.into_iter().map(to_recycle_item).collect())
    }

    fn restore_in(trash: &rf_core::freedesktop_trash::Trash, items: &[RecycleItem]) -> anyhow::Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let listed = trash.list()?;
        let mut targets = Vec::with_capacity(items.len());
        for item in items {
            let key = Path::new(&item.parsing_path);
            if let Some(found) = listed.iter().find(|t| t.trashed_path == key) {
                targets.push(found.clone());
            } else {
                targets.push(rf_core::freedesktop_trash::TrashItem {
                    name: item.name.clone(),
                    original_path: PathBuf::from(&item.original_location).join(&item.name),
                    deletion_date: String::new(),
                    deleted_ms: item.deleted_ms,
                    size: item.size,
                    trashed_path: key.to_path_buf(),
                    is_dir: item.is_dir,
                });
            }
        }
        for (item, res) in trash.restore(&targets) {
            if let Err(e) = res {
                anyhow::bail!("restore {}: {e}", item.original_path.display());
            }
        }
        Ok(())
    }

    fn delete_by_keys_in(trash: &rf_core::freedesktop_trash::Trash, keys: &[String]) -> anyhow::Result<()> {
        if keys.is_empty() {
            return Ok(());
        }
        let listed = trash.list()?;
        let targets: Vec<_> = listed
            .into_iter()
            .filter(|t| keys.iter().any(|k| Path::new(k) == t.trashed_path))
            .collect();
        trash.delete(&targets)?;
        Ok(())
    }

    fn info_in(trash: &rf_core::freedesktop_trash::Trash) -> anyhow::Result<(u64, u64)> {
        let items = trash.list()?;
        let count = items.len() as u64;
        let bytes = items.iter().map(|i| i.size).sum();
        Ok((count, bytes))
    }

    fn load_records_in(
        trash: &rf_core::freedesktop_trash::Trash,
        batch: usize,
        cancel: &dyn Fn() -> bool,
        on_batch: &mut dyn FnMut(Vec<RecycleItem>),
    ) -> anyhow::Result<Listing> {
        let items = list_in(trash)?;
        let chunk_size = batch.max(1);
        for chunk in items.chunks(chunk_size) {
            if cancel() {
                break;
            }
            on_batch(chunk.to_vec());
        }
        Ok(Listing::default())
    }

    pub fn attribute_survey() -> anyhow::Result<(usize, usize, usize, usize, usize)> {
        let count = list().map(|v| v.len()).unwrap_or(0);
        Ok((count, 0, 0, 0, 0))
    }
    pub fn list_keys_only() -> anyhow::Result<Vec<String>> {
        Ok(list()?.into_iter().map(|i| i.parsing_path).collect())
    }
    pub fn list() -> anyhow::Result<Vec<RecycleItem>> {
        let trash = home_trash()?;
        list_in(&trash)
    }
    pub fn restore(items: &[RecycleItem]) -> anyhow::Result<()> {
        let trash = home_trash()?;
        restore_in(&trash, items)
    }

    /// Puts back what a delete moved to the trash (the undo of a delete): each pair is (where it
    /// was, where the trash keeps it now). A file whose old place is taken again is left in the
    /// trash and reported in `taken`, never written over. `cancel` stops between two items.
    pub fn restore_moved(pairs: &[(PathBuf, PathBuf)], cancel: &dyn Fn() -> bool) -> Restored {
        let trash = rf_core::freedesktop_trash::Trash::from_env();
        restore_moved_into(trash.as_ref(), pairs, cancel)
    }

    fn restore_moved_into(trash: Option<&rf_core::freedesktop_trash::Trash>, pairs: &[(PathBuf, PathBuf)], cancel: &dyn Fn() -> bool) -> Restored {
        let mut out = Restored::default();
        for (orig, bin) in pairs {
            if cancel() {
                break;
            }
            if std::fs::symlink_metadata(bin).is_err() {
                out.gone += 1;
                continue;
            }
            if std::fs::symlink_metadata(orig).is_ok() {
                out.taken.push((orig.clone(), bin.clone()));
                continue;
            }
            let r = match trash {
                // the trash knows its record file and how to cross a file system
                Some(t) => t
                    .restore(&[rf_core::freedesktop_trash::TrashItem {
                        name: bin.file_name().unwrap_or_default().to_string_lossy().into_owned(),
                        original_path: orig.clone(),
                        deletion_date: String::new(),
                        deleted_ms: 0,
                        size: 0,
                        trashed_path: bin.clone(),
                        is_dir: false,
                    }])
                    .pop()
                    .map(|(_, r)| r)
                    .unwrap_or_else(|| Err(std::io::Error::other("nothing to restore"))),
                None => crate::fileops::rename_no_replace(bin, orig).map(|()| orig.clone()),
            };
            match r {
                Ok(_) => out.done += 1,
                Err(e) => {
                    log::warn!("restore {}: {e}", orig.display());
                    out.taken.push((orig.clone(), bin.clone()));
                }
            }
        }
        out
    }

    pub fn cut(_items: &[RecycleItem]) -> anyhow::Result<()> { Ok(()) }
    pub fn in_bin(path: &Path) -> bool {
        rf_core::freedesktop_trash::Trash::from_env().is_some_and(|t| path.starts_with(t.files_dir()))
    }
    pub fn delete_by_keys(keys: &[String]) -> anyhow::Result<()> {
        let trash = home_trash()?;
        delete_by_keys_in(&trash, keys)
    }
    /// `confirm == true` asks the backend to ask the user (Windows shows its own question); there is no such
    /// question here, so that call is refused instead of deleting without anyone being asked. The interface's
    /// own callers ask first and pass `false`.
    pub fn empty(confirm: bool) -> anyhow::Result<()> {
        anyhow::ensure!(!confirm, "emptying the trash needs a confirmation this backend cannot show");
        let trash = home_trash()?;
        trash.empty()?;
        Ok(())
    }
    #[cfg(test)]
    #[test]
    fn empty_that_wants_a_confirmation_does_nothing_and_errors() {
        assert!(empty(true).is_err());
    }
    pub fn info() -> anyhow::Result<(u64, u64)> {
        let trash = home_trash()?;
        info_in(&trash)
    }
    /// Read-error counts of a [`load_records`] pass.
    #[derive(Debug, Default)]
    pub struct Listing {
        pub skipped: usize,
        pub errors: usize,
    }
    pub fn items_by_keys(keys: &[String]) -> anyhow::Result<Vec<RecycleItem>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let all = list()?;
        Ok(all.into_iter().filter(|i| keys.iter().any(|k| k == &i.parsing_path)).collect())
    }
    pub fn load_records(batch: usize, cancel: &dyn Fn() -> bool, on_batch: &mut dyn FnMut(Vec<RecycleItem>)) -> anyhow::Result<Listing> {
        let trash = home_trash()?;
        load_records_in(&trash, batch, cancel, on_batch)
    }
    pub fn is_full() -> Option<bool> {
        let trash = rf_core::freedesktop_trash::Trash::from_env()?;
        Some(!trash.list().ok()?.is_empty())
    }
    pub fn latest_item() -> anyhow::Result<Option<RecycleItem>> {
        Ok(list()?.into_iter().next())
    }
    pub fn drag_out(_owner: isize, _ui_thread: u32, _keys: &[String]) -> anyhow::Result<crate::dnd::DropEffect> {
        Ok(crate::dnd::DropEffect(0))
    }
    pub fn drop_into(_owner: isize, _dir: &Path, _bin_paths: &[PathBuf]) -> anyhow::Result<()> { Ok(()) }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn scratch(name: &str) -> PathBuf {
            let d = std::env::temp_dir().join(format!("rf-linux-recycle-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            d
        }

        #[test]
        fn undoing_a_delete_puts_the_file_back_and_clears_its_trash_record() {
            let d = scratch("undo");
            let trash = rf_core::freedesktop_trash::Trash::new(d.join("Trash"));
            let f = d.join("notes.txt");
            std::fs::write(&f, b"hello").unwrap();
            let dest = trash.trash(std::slice::from_ref(&f)).pop().unwrap().1.unwrap();
            assert!(!f.exists() && dest.exists());
            let r = restore_moved_into(Some(&trash), &[(f.clone(), dest.clone())], &|| false);
            assert_eq!((r.done, r.gone, r.taken.len()), (1, 0, 0));
            assert_eq!(std::fs::read(&f).unwrap(), b"hello");
            assert!(!dest.exists());
            assert!(trash.list().unwrap().is_empty(), "the .trashinfo record goes too");
            let _ = std::fs::remove_dir_all(&d);
        }

        #[test]
        fn a_taken_place_is_reported_and_the_trash_entry_kept() {
            let d = scratch("undo-taken");
            let trash = rf_core::freedesktop_trash::Trash::new(d.join("Trash"));
            let f = d.join("notes.txt");
            std::fs::write(&f, b"old").unwrap();
            let dest = trash.trash(std::slice::from_ref(&f)).pop().unwrap().1.unwrap();
            std::fs::write(&f, b"new").unwrap();
            let r = restore_moved_into(Some(&trash), &[(f.clone(), dest.clone())], &|| false);
            assert_eq!((r.done, r.taken.len()), (0, 1));
            assert_eq!(std::fs::read(&f).unwrap(), b"new", "the file there is not written over");
            assert_eq!(std::fs::read(&dest).unwrap(), b"old");
            let _ = std::fs::remove_dir_all(&d);
        }

        #[test]
        fn a_missing_trash_entry_is_counted_as_gone() {
            let d = scratch("undo-gone");
            let gone = d.join("Trash/files/notes.txt");
            let r = restore_moved_into(None, &[(d.join("notes.txt"), gone)], &|| false);
            assert_eq!((r.done, r.gone, r.taken.len()), (0, 1, 0));
            let _ = std::fs::remove_dir_all(&d);
        }

        #[test]
        fn list_restore_delete_info_and_empty_work_via_freedesktop_trash() {
            let d = scratch("full-cycle");
            let trash = rf_core::freedesktop_trash::Trash::new(d.join("Trash"));
            let a = d.join("alpha.txt");
            let b = d.join("beta.txt");
            std::fs::write(&a, b"aaaa").unwrap();
            std::fs::write(&b, b"bbbbbb").unwrap();
            trash.trash(&[a.clone(), b.clone()]).into_iter().for_each(|(_, r)| {
                r.unwrap();
            });

            let listed = list_in(&trash).unwrap();
            assert_eq!(listed.len(), 2);
            let (count, bytes) = info_in(&trash).unwrap();
            assert_eq!((count, bytes), (2, 10));

            let mut batched = Vec::new();
            load_records_in(&trash, 1, &|| false, &mut |batch| batched.extend(batch)).unwrap();
            assert_eq!(batched.len(), 2);

            let alpha_item = listed.iter().find(|i| i.name == "alpha.txt").cloned().unwrap();
            restore_in(&trash, &[alpha_item]).unwrap();
            assert_eq!(std::fs::read(&a).unwrap(), b"aaaa");
            assert_eq!(list_in(&trash).unwrap().len(), 1);

            let beta_key = list_in(&trash).unwrap()[0].parsing_path.clone();
            delete_by_keys_in(&trash, &[beta_key]).unwrap();
            assert!(list_in(&trash).unwrap().is_empty());

            std::fs::write(&b, b"ccc").unwrap();
            trash.trash(std::slice::from_ref(&b)).pop().unwrap().1.unwrap();
            assert_eq!(info_in(&trash).unwrap(), (1, 3));
            trash.empty().unwrap();
            assert_eq!(info_in(&trash).unwrap(), (0, 0));

            let _ = std::fs::remove_dir_all(&d);
        }
    }
}

pub mod rotate {
    use std::path::Path;

    fn ext(p: &Path) -> String {
        p.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).unwrap_or_default()
    }

    pub fn can_rotate(p: &Path) -> bool {
        matches!(ext(p).as_str(), "jpg" | "jpeg" | "jpe" | "jfif" | "png" | "bmp") && p.is_file()
    }
    pub fn next_orientation(cur: u16, _clockwise: bool) -> u16 { cur }

    /// Turns the picture a quarter and writes it back through a private temp file in the same folder (created
    /// with `create_new`, so it never truncates or follows anything), then renames it over the real file (a
    /// symlink is resolved first, so the link stays a link). The turn is baked into the pixels, so any EXIF
    /// orientation is applied first. Permissions and modified time are kept. A JPEG is re-encoded (quality 95);
    /// its EXIF (orientation reset to 1, the embedded thumbnail and pixel-size tags are left as they were) and
    /// ICC profile segments are copied across. Read-only files are refused.
    pub fn rotate(path: &Path, clockwise: bool) -> anyhow::Result<()> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        anyhow::ensure!(can_rotate(path), "this file type cannot be rotated");
        let real = std::fs::canonicalize(path)?;
        let meta = std::fs::metadata(&real)?;
        anyhow::ensure!(meta.is_file(), "this file type cannot be rotated");
        anyhow::ensure!(std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o222 != 0, "the file is read-only");
        let original = std::fs::read(&real)?;
        let img = image::DynamicImage::ImageRgba8(crate::thumbnails::open_oriented(&real)?);
        let img = if clockwise { img.rotate90() } else { img.rotate270() };
        let mut bytes = std::io::Cursor::new(Vec::new());
        match ext(&real).as_str() {
            "png" => img.write_to(&mut bytes, image::ImageFormat::Png)?,
            "bmp" => img.write_to(&mut bytes, image::ImageFormat::Bmp)?,
            _ => {
                let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 95);
                img.to_rgb8().write_with_encoder(enc)?;
            }
        }
        let mut bytes = bytes.into_inner();
        if !matches!(ext(&real).as_str(), "png" | "bmp") {
            bytes = jpeg_keep_metadata(&original, bytes);
        }
        drop(original);
        let name = real.file_name().and_then(|n| n.to_str()).unwrap_or("image");
        let (mut file, tmp) = (0..20)
            .find_map(|_| {
                let t = real.with_file_name(format!(".{name}.{}.rf-rotate.tmp", crate::thumbnails::rand_hex()));
                std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&t).ok().map(|f| (f, t))
            })
            .ok_or_else(|| anyhow::anyhow!("cannot create a temporary file next to the picture"))?;
        let result = (|| -> anyhow::Result<()> {
            file.write_all(&bytes)?;
            file.set_permissions(meta.permissions())?;
            if let Ok(m) = meta.modified() {
                file.set_modified(m)?;
            }
            file.sync_all()?;
            std::fs::rename(&tmp, &real)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    /// Copies the EXIF (APP1) and ICC (APP2) segments of `old` into the fresh JPEG `new`, with the EXIF
    /// orientation set back to 1 because the pixels are already turned. Anything unparsable leaves `new` as is.
    fn jpeg_keep_metadata(old: &[u8], new: Vec<u8>) -> Vec<u8> {
        let segs = |d: &[u8]| -> Vec<(u8, usize, usize)> {
            let mut v = Vec::new();
            let mut i = 2;
            while i + 4 <= d.len() && d[i] == 0xFF && (0xE0..=0xEF).contains(&d[i + 1]) {
                let len = u16::from_be_bytes([d[i + 2], d[i + 3]]) as usize;
                if len < 2 || i + 2 + len > d.len() {
                    break;
                }
                v.push((d[i + 1], i, i + 2 + len));
                i += 2 + len;
            }
            v
        };
        if old.len() < 4 || old[..2] != [0xFF, 0xD8] || new.len() < 4 || new[..2] != [0xFF, 0xD8] {
            return new;
        }
        let mut keep = Vec::new();
        for (m, s, e) in segs(old) {
            let body = &old[s + 4..e];
            if m == 0xE1 && body.starts_with(b"Exif\0\0") {
                let mut seg = old[s..e].to_vec();
                reset_exif_orientation(&mut seg[10..]);
                keep.extend_from_slice(&seg);
            } else if m == 0xE2 && body.starts_with(b"ICC_PROFILE\0") {
                keep.extend_from_slice(&old[s..e]);
            }
        }
        if keep.is_empty() {
            return new;
        }
        let at = segs(&new).into_iter().find(|(m, ..)| *m == 0xE0).map_or(2, |(_, _, e)| e);
        let mut out = Vec::with_capacity(new.len() + keep.len());
        out.extend_from_slice(&new[..at]);
        out.extend_from_slice(&keep);
        out.extend_from_slice(&new[at..]);
        out
    }

    /// Sets the orientation tag (0x0112) of an EXIF TIFF block to 1, in place.
    fn reset_exif_orientation(tiff: &mut [u8]) {
        if tiff.len() < 8 {
            return;
        }
        let le = match &tiff[..2] { b"II" => true, b"MM" => false, _ => return };
        let r16 = |b: &[u8], o: usize| -> Option<u16> { let x = [*b.get(o)?, *b.get(o + 1)?]; Some(if le { u16::from_le_bytes(x) } else { u16::from_be_bytes(x) }) };
        let r32 = |b: &[u8], o: usize| -> Option<u32> { let x = [*b.get(o)?, *b.get(o + 1)?, *b.get(o + 2)?, *b.get(o + 3)?]; Some(if le { u32::from_le_bytes(x) } else { u32::from_be_bytes(x) }) };
        let Some(ifd) = r32(tiff, 4) else { return };
        let ifd = ifd as usize;
        let Some(n) = r16(tiff, ifd) else { return };
        for k in 0..n as usize {
            let e = ifd + 2 + k * 12;
            if r16(tiff, e) == Some(0x0112) && e + 10 <= tiff.len() {
                let one = if le { 1u16.to_le_bytes() } else { 1u16.to_be_bytes() };
                tiff[e + 8..e + 10].copy_from_slice(&one);
                return;
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn rotates_png_and_jpeg_a_quarter_and_leaves_no_temp_file() {
            let d = std::env::temp_dir().join(format!("rf-rot-{}", std::process::id()));
            std::fs::create_dir_all(&d).unwrap();
            for name in ["a.png", "a.jpg"] {
                let p = d.join(name);
                image::RgbImage::from_pixel(4, 2, image::Rgb([200, 10, 10])).save(&p).unwrap();
                assert!(can_rotate(&p));
                rotate(&p, true).unwrap();
                assert_eq!(image::image_dimensions(&p).unwrap(), (2, 4));
                rotate(&p, false).unwrap();
                assert_eq!(image::image_dimensions(&p).unwrap(), (4, 2));
            }
            assert_eq!(std::fs::read_dir(&d).unwrap().count(), 2);
            assert!(!can_rotate(&d.join("missing.png")));
            let _ = std::fs::remove_dir_all(&d);
        }

        /// A tiny JPEG with an Exif block (orientation 6) and an ICC segment spliced in after the JFIF header.
        fn jpeg_with_exif_and_icc(p: &Path) {
            let mut buf = std::io::Cursor::new(Vec::new());
            let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 90);
            image::RgbImage::from_pixel(4, 2, image::Rgb([9, 9, 200])).write_with_encoder(enc).unwrap();
            let j = buf.into_inner();
            let mut tiff = b"MM\0\x2A\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0".to_vec();
            tiff.extend_from_slice(b"");
            let seg = |m: u8, body: &[u8]| { let mut v = vec![0xFF, m]; v.extend_from_slice(&((body.len() + 2) as u16).to_be_bytes()); v.extend_from_slice(body); v };
            let mut exif = b"Exif\0\0".to_vec();
            exif.extend_from_slice(&tiff);
            let mut icc = b"ICC_PROFILE\0\x01\x01".to_vec();
            icc.extend_from_slice(b"FAKEPROFILE");
            let at = 2 + 2 + u16::from_be_bytes([j[4], j[5]]) as usize;
            assert_eq!(j[3], 0xE0);
            let mut out = j[..at].to_vec();
            out.extend(seg(0xE1, &exif));
            out.extend(seg(0xE2, &icc));
            out.extend_from_slice(&j[at..]);
            std::fs::write(p, out).unwrap();
        }

        #[test]
        fn rotate_is_safe_for_links_modes_times_and_metadata() {
            use std::os::unix::fs::PermissionsExt;
            let d = std::env::temp_dir().join(format!("rf-rot2-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            let real = d.join("real.jpg");
            jpeg_with_exif_and_icc(&real);
            std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).unwrap();
            let old = std::time::SystemTime::now() - std::time::Duration::from_secs(86_400 * 30);
            std::fs::File::options().write(true).open(&real).unwrap().set_modified(old).unwrap();
            let link = d.join("link.jpg");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            // a stale predictable temp name must not be touched
            std::fs::write(d.join(".real.jpg.rf-rotate.tmp"), b"keep").unwrap();
            rotate(&link, true).unwrap();
            assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink(), "link was replaced by a file");
            assert_eq!(std::fs::read(d.join(".real.jpg.rf-rotate.tmp")).unwrap(), b"keep");
            let m = std::fs::metadata(&real).unwrap();
            assert_eq!(m.permissions().mode() & 0o777, 0o640);
            assert_eq!(m.modified().unwrap(), old);
            let out = std::fs::read(&real).unwrap();
            assert!(out.windows(11).any(|w| w == b"FAKEPROFILE"), "ICC lost");
            let ex = out.windows(6).position(|w| w == b"Exif\0\0").expect("EXIF lost");
            assert_eq!(&out[ex + 6 + 18..ex + 6 + 20], &[0, 1], "orientation not reset");
            // 4x2 turned once by EXIF (6 = rotate 90) then once more by us: 4x2 again
            assert_eq!(image::image_dimensions(&real).unwrap(), (4, 2));
            assert_eq!(std::fs::read_dir(&d).unwrap().count(), 3);
            // read-only: refused, untouched
            std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o444)).unwrap();
            let before = std::fs::read(&real).unwrap();
            assert!(rotate(&real, true).is_err());
            assert_eq!(std::fs::read(&real).unwrap(), before);
            let _ = std::fs::remove_dir_all(&d);
        }

        #[test]
        fn decode_full_reads_formats_fits_and_reports_size() {
            let d = std::env::temp_dir().join(format!("rf-dec-{}", std::process::id()));
            std::fs::create_dir_all(&d).unwrap();
            for name in ["a.png", "a.jpg", "a.bmp", "a.gif", "a.webp", "a.tiff", "a.ico"] {
                let p = d.join(name);
                let (w, h) = if name == "a.ico" { (32, 16) } else { (40, 20) };
                let px = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(w, h, image::Rgba([1, 2, 3, 255])));
                let px = if name == "a.jpg" { image::DynamicImage::ImageRgb8(px.to_rgb8()) } else { px };
                px.save(&p).unwrap_or_else(|e| panic!("{name}: {e}"));
                let r = crate::platform::look::decode::decode_full(&p, 0).unwrap_or_else(|e| panic!("{name}: {e}"));
                assert_eq!((r.width, r.height), (w, h), "{name}");
                assert_eq!(crate::platform::look::decode::dimensions(&p), Some((w, h)), "{name}");
                let small = crate::platform::look::decode::decode_full(&p, 10).unwrap();
                assert_eq!(small.frames[0].0.width, 10, "{name}");
            }
            assert!(crate::platform::look::decode::decode_full(&d.join("nope.png"), 0).is_err());
            // a picture past the size cap is refused with an error, not decoded
            let wide = d.join("wide.png");
            image::GrayImage::from_pixel(17000, 1, image::Luma([1])).save(&wide).unwrap();
            assert!(crate::platform::look::decode::decode_full(&wide, 0).is_err());
            assert_eq!(crate::platform::look::decode::dimensions(&wide), None);
            // an animation with too many frames is refused
            let gif = d.join("many.gif");
            {
                let mut enc = image::codecs::gif::GifEncoder::new(std::fs::File::create(&gif).unwrap());
                for _ in 0..301 {
                    enc.encode_frame(image::Frame::new(image::RgbaImage::from_pixel(2, 2, image::Rgba([1, 2, 3, 255])))).unwrap();
                }
            }
            let e = crate::platform::look::decode::decode_full(&gif, 0).err().expect("must refuse");
            assert!(e.to_string().contains("frames"), "{e}");
            let _ = std::fs::remove_dir_all(&d);
        }
    }
}

pub mod runcmd {
    //! Running the program of a command typed into the address field (issue 3204: on Linux a typed program did nothing).
    use std::path::{Path, PathBuf};
    use std::time::Duration;
    use rf_core::addrcmd::{self, CommandLine};

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Found {
        pub exe: PathBuf,
        pub args: String,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Started { Yes, Declined, Pending, Failed(String) }

    /// Whether `p` is a file that can be run. On Unix that means a regular file with an
    /// execute bit: a script needs one too (Windows starts `.bat`/`.cmd` by their name).
    pub fn is_program_file(p: &Path) -> bool {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }

    /// The folders a bare program name is looked for in: `PATH`, each folder once, empty
    /// entries left out (an empty entry would mean the open folder, which is not searched).
    pub fn search_dirs() -> Vec<PathBuf> {
        dirs_from_path(std::env::var_os("PATH").as_deref())
    }

    fn dirs_from_path(path: Option<&std::ffi::OsStr>) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = Vec::new();
        for d in path.map(std::env::split_paths).into_iter().flatten() {
            // an entry may be quoted or hold a %VAR% (as Windows' PATH does)
            let d = PathBuf::from(addrcmd::expand_vars(d.to_string_lossy().trim_matches('"'), &|n| std::env::var(n).ok()));
            if !d.as_os_str().is_empty() && !dirs.contains(&d) {
                dirs.push(d);
            }
        }
        dirs
    }

    /// Looks for the program of the first reading that names one. `work_dir` is the folder a
    /// relative program with a folder part is taken from.
    pub fn find(readings: &[CommandLine], work_dir: &Path) -> Option<Found> {
        find_with(readings, work_dir, &search_dirs(), &is_program_file)
    }

    /// [`find`] with the world passed in (tests use folders they made themselves).
    ///
    /// A bare name (`htop`) is looked for in `dirs` only, never in the open folder: a file
    /// planted in a downloaded folder must not be started by typing a well-known name. A name
    /// with a folder part (`./tool`, `/usr/bin/tool`, `sub/tool`) is taken from there, and from
    /// nowhere else.
    pub fn find_with(readings: &[CommandLine], work_dir: &Path, dirs: &[PathBuf], exists: &dyn Fn(&Path) -> bool) -> Option<Found> {
        for r in readings {
            let program = addrcmd::expand_vars(r.program.trim(), &|n| std::env::var(n).ok());
            let program = addrcmd::expand_home(&program, &std::env::var("HOME").unwrap_or_default()).unwrap_or(program);
            if program.is_empty() {
                continue;
            }
            let hit = if program.contains('/') {
                let base = if Path::new(&program).is_absolute() { PathBuf::from(&program) } else { work_dir.join(&program) };
                exists(&base).then_some(base)
            } else {
                dirs.iter().map(|d| d.join(&program)).find(|p| exists(p))
            };
            if let Some(exe) = hit {
                return Some(Found { exe, args: r.args.clone() });
            }
        }
        None
    }

    /// Starts the program with the arguments as typed, in `work_dir`, and answers at once.
    /// A thread waits for it, so a program that has ended does not stay a zombie.
    pub fn start(found: &Found, work_dir: &Path) -> Started {
        let mut cmd = std::process::Command::new(&found.exe);
        cmd.args(crate::thumbnails::split_args(&found.args));
        if !work_dir.as_os_str().is_empty() {
            cmd.current_dir(work_dir);
        }
        match cmd.spawn() {
            Ok(mut child) => {
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                Started::Yes
            }
            Err(e) => Started::Failed(e.to_string()),
        }
    }

    /// What the starting thread answered, or that it had not answered by `limit`.
    pub fn wait_for_start(rx: &std::sync::mpsc::Receiver<Result<(), (u32, String)>>, limit: Duration) -> Started {
        use std::sync::mpsc::RecvTimeoutError;
        match rx.recv_timeout(limit) {
            Ok(Ok(())) => Started::Yes,
            Ok(Err((_, message))) => Started::Failed(message),
            Err(RecvTimeoutError::Timeout) => Started::Pending,
            Err(RecvTimeoutError::Disconnected) => Started::Failed("the thread that starts programs ended without an answer".into()),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn scratch(name: &str) -> PathBuf {
            let d = std::env::temp_dir().join(format!("rf-runcmd-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            d
        }

        fn cl(program: &str, args: &str) -> CommandLine {
            CommandLine { program: program.into(), args: args.into() }
        }

        fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
            use std::os::unix::fs::PermissionsExt as _;
            let p = dir.join(name);
            std::fs::write(&p, body).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        }

        #[test]
        fn only_an_executable_file_is_a_program() {
            let d = scratch("prog");
            let p = script(&d, "hello", "#!/bin/sh\nexit 0\n");
            assert!(is_program_file(&p), "an executable file is a program");
            let plain = d.join("notes.txt");
            std::fs::write(&plain, b"x").unwrap();
            assert!(!is_program_file(&plain), "no execute bit");
            assert!(!is_program_file(&d), "a folder is not a program");
            assert!(!is_program_file(&d.join("missing")));
            let _ = std::fs::remove_dir_all(&d);
        }

        #[test]
        fn the_search_path_is_read_once_per_folder_and_without_empty_entries() {
            use std::ffi::OsStr;
            assert_eq!(dirs_from_path(Some(OsStr::new("/a:/b::/a"))), [PathBuf::from("/a"), PathBuf::from("/b")]);
            assert!(dirs_from_path(None).is_empty());
            let d = scratch("path");
            let quoted = format!("\"{}\"", d.display());
            assert_eq!(dirs_from_path(Some(OsStr::new(&quoted))), [d.clone()], "a quoted entry is still a folder");
            let _ = std::fs::remove_dir_all(&d);
        }

        #[test]
        fn a_bare_name_is_found_on_the_search_path() {
            let d = scratch("bare");
            let p = script(&d, "mytool", "#!/bin/sh\nexit 0\n");
            let found = find_with(&[cl("mytool", "-x")], Path::new("/"), &[d.clone()], &|c: &Path| c.is_file());
            let found = found.expect("mytool is on the search path");
            assert_eq!(found.exe, p);
            assert_eq!(found.args, "-x");
            let _ = std::fs::remove_dir_all(&d);
        }

        #[test]
        fn a_bare_name_is_not_taken_from_the_open_folder() {
            let work = scratch("work");
            let _ = script(&work, "planted", "#!/bin/sh\nexit 0\n");
            assert!(find_with(&[cl("planted", "")], &work, &[], &|c: &Path| c.is_file()).is_none(), "the open folder is not searched");
            let _ = std::fs::remove_dir_all(&work);
        }

        #[test]
        fn a_relative_program_is_taken_from_the_open_folder() {
            let d = scratch("rel");
            let sub = d.join("sub");
            std::fs::create_dir_all(&sub).unwrap();
            let p = script(&sub, "tool", "#!/bin/sh\nexit 0\n");
            let found = find_with(&[cl("sub/tool", "")], &d, &[], &|c: &Path| c.is_file()).expect("sub/tool is under the open folder");
            assert_eq!(found.exe, p);
            let _ = std::fs::remove_dir_all(&d);
        }

        #[test]
        fn the_first_reading_that_names_a_program_wins() {
            let d = scratch("first");
            let _ = script(&d, "second", "#!/bin/sh\nexit 0\n");
            let found = find_with(&[cl("missing", ""), cl("second", "z")], Path::new("/"), &[d.clone()], &|c: &Path| c.is_file());
            assert_eq!(found.map(|f| f.args), Some("z".to_string()));
            let _ = std::fs::remove_dir_all(&d);
        }

        #[test]
        fn a_started_program_runs_with_its_arguments_in_the_folder() {
            let d = scratch("start");
            let mark = d.join("mark.txt");
            let p = script(&d, "writer", "#!/bin/sh\nprintf %s \"$1\" > \"$2\"\n");
            let found = Found { exe: p, args: format!("hello \"{}\"", mark.display()) };
            assert!(matches!(start(&found, &d), Started::Yes));
            let mut waited = 0;
            while !mark.exists() && waited < 5_000 {
                std::thread::sleep(Duration::from_millis(20));
                waited += 20;
            }
            assert_eq!(std::fs::read_to_string(&mark).unwrap(), "hello");
            let _ = std::fs::remove_dir_all(&d);
        }

        #[test]
        fn the_answer_of_the_starting_thread_is_read() {
            let (tx, rx) = std::sync::mpsc::channel();
            tx.send(Ok(())).unwrap();
            assert!(matches!(wait_for_start(&rx, Duration::from_secs(1)), Started::Yes));

            let (tx, rx) = std::sync::mpsc::channel();
            tx.send(Err((1, "no".to_string()))).unwrap();
            assert!(matches!(wait_for_start(&rx, Duration::from_secs(1)), Started::Failed(m) if m == "no"));

            let (_tx, rx) = std::sync::mpsc::channel::<Result<(), (u32, String)>>();
            assert!(matches!(wait_for_start(&rx, Duration::from_millis(10)), Started::Pending));
        }
    }
}

pub mod runfind {
    pub use crate::runcmd::{Found, find, is_program_file, search_dirs};
}

#[path = "search.rs"]
pub mod search;

pub mod shell {
    use std::path::{Path, PathBuf};

    pub fn ensure_com() {}
    pub fn mark_ui_thread() {}
    pub fn suppress_critical_error_dialogs() {}
    pub fn notify_updated(_dir: &Path) {}
    pub fn note_recent(_path: &Path) {}
    pub fn records_recent(_path: &Path) -> bool { false }
    /// The terminal the setting names (hallazgo 19); "" is "Automatic": `$TERMINAL`, then the first installed of [`TERMINALS`].
    static CHOSEN_TERMINAL: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
    pub fn set_terminal(program: &str, _profile: &str) {
        *CHOSEN_TERMINAL.lock().unwrap_or_else(|e| e.into_inner()) = program.trim().to_string();
    }
    pub fn chosen_terminal() -> String { CHOSEN_TERMINAL.lock().unwrap_or_else(|e| e.into_inner()).clone() }
    pub fn is_windows_terminal(_program: &str) -> bool { false }
    pub fn open(path: &Path) -> anyhow::Result<()> { crate::open::open(path) }
    pub fn open_with(path: &Path) -> anyhow::Result<()> { crate::open::open_with(path) }
    pub fn open_with_dialog(owner: isize, path: &Path) -> anyhow::Result<()> {
        crate::open::open_with_dialog(owner, path)
    }
    pub fn properties(_path: &Path) -> anyhow::Result<()> { Ok(()) }
    pub fn run_program(program: &Path, args: &str, dir: Option<&Path>) -> anyhow::Result<()> {
        crate::open::run_program(program, args, dir)
    }
    /// The terminal programs tried when `$TERMINAL` names none, in the order they are preferred: the desktop's own first,
    /// then the common ones.
    pub const TERMINALS: &[&str] = &["x-terminal-emulator", "gnome-terminal", "konsole", "xfce4-terminal", "alacritty", "kitty", "wezterm", "foot", "tilix", "xterm"];

    /// The terminal to start: `$TERMINAL` when it is set and installed (the user's own choice), else the first of
    /// [`TERMINALS`] that is. `installed` says whether a program is there (the tests give their own answer).
    pub fn terminal_program(wanted: Option<&str>, installed: &dyn Fn(&str) -> bool) -> Option<String> {
        let wanted = wanted.map(str::trim).filter(|w| !w.is_empty());
        if let Some(w) = wanted
            && installed(w)
        {
            return Some(w.to_string());
        }
        TERMINALS.iter().find(|t| installed(t)).map(|t| t.to_string())
    }

    /// The terminal a program really is, as the program to run and its kind. `x-terminal-emulator` (and any `.wrapper`) is a
    /// script that only knows xterm's options and ignores the others (`--working-directory`, `--`): it is followed to the real
    /// terminal it stands for (`gnome-terminal.wrapper` is `gnome-terminal`), and that one is run. When the real one cannot be
    /// found the wrapper is kept as an unknown program, which gets xterm's `-e` and the folder as its working directory only.
    /// `lookup` finds a program in `$PATH`.
    fn resolve_terminal_with(program: &str, lookup: &dyn Fn(&str) -> Option<String>) -> (String, String) {
        let name = |p: &str| Path::new(p).file_name().and_then(|n| n.to_str()).unwrap_or(p).to_string();
        let kind = name(program);
        if kind != "x-terminal-emulator" && !kind.ends_with(".wrapper") {
            return (program.to_string(), kind);
        }
        let found = if program.contains('/') { Some(program.to_string()) } else { lookup(program) };
        let Some(real) = found.and_then(|f| std::fs::canonicalize(f).ok()).map(|r| name(&r.to_string_lossy())) else {
            return (program.to_string(), kind);
        };
        match real.strip_suffix(".wrapper") {
            // (a wrapper of a terminal with no rule of ours stays: it is what turns the `-e` that follows into that terminal's own way)
            Some(base) if is_known_terminal(base) => match lookup(base) {
                Some(path) => (path, base.to_string()),
                None => (program.to_string(), kind),
            },
            Some(_) => (program.to_string(), kind),
            None => (lookup(&real).unwrap_or_else(|| program.to_string()), real),
        }
    }

    /// A terminal whose way of taking a command is known here ([`exec_flag_of`]); xterm is the model of `-e`.
    fn is_known_terminal(kind: &str) -> bool {
        TERMINALS.iter().any(|t| *t != "x-terminal-emulator" && *t == kind)
    }

    /// Whether the line of a terminal that runs a program with SEVERAL arguments ("as administrator") can be built for `kind`: a
    /// known terminal, or `x-terminal-emulator` or a `.wrapper` (Debian's script that turns xterm's `-e` into the real one's). Any
    /// other terminal (mate-terminal, terminator, lxterminal...) takes `-e` as ONE string or not at all: its shell would not be root.
    fn admin_terminal_supported(kind: &str) -> bool {
        is_known_terminal(kind) || kind == "x-terminal-emulator" || kind.ends_with(".wrapper")
    }

    fn resolve_terminal(program: &str) -> (String, String) {
        resolve_terminal_with(program, &which)
    }

    fn terminal_kind(program: &str) -> String {
        resolve_terminal(program).1
    }

    /// The argument that makes a terminal run the command after it instead of a shell. None: the rest of the line is the command
    /// (kitty, foot).
    fn terminal_exec_flag(program: &str) -> Vec<String> {
        exec_flag_of(&terminal_kind(program))
    }

    fn exec_flag_of(kind: &str) -> Vec<String> {
        match kind {
            "gnome-terminal" => vec!["--".into()],
            // Tilix takes the command as one string, which it splits like a shell does
            "tilix" => vec!["-e".into()],
            "xfce4-terminal" => vec!["-x".into()],
            "wezterm" => vec!["--".into()],
            "kitty" | "foot" => vec![],
            _ => vec!["-e".into()],
        }
    }

    /// How a terminal is told to open in `dir`: the arguments that name the folder, for the ones that do not keep the
    /// working directory they are started in (a running GNOME Terminal or Konsole reuses its own window and ignores it).
    /// A program we know nothing special about gets none: it is started in the folder and opens there.
    /// The folder keeps its real bytes (L5: a folder whose name is not UTF-8 was named with U+FFFD).
    pub fn terminal_args(program: &str, dir: &Path) -> Vec<std::ffi::OsString> {
        args_of(&terminal_kind(program), dir)
    }

    fn args_of(kind: &str, dir: &Path) -> Vec<std::ffi::OsString> {
        let with = |flag: &str| {
            let mut a = std::ffi::OsString::from(flag);
            a.push(dir.as_os_str());
            a
        };
        match kind {
            // one token, so that a folder name starting with "-" is never read as an option
            "gnome-terminal" | "xfce4-terminal" | "tilix" | "alacritty" | "foot" => vec![with("--working-directory=")],
            "konsole" => vec![with("--workdir=")],
            "wezterm" => vec!["start".into(), with("--cwd=")],
            "kitty" => vec![with("--directory=")],
            _ => Vec::new(),
        }
    }

    fn program_installed(p: &str) -> bool {
        if p.contains('/') { crate::is_executable_file(Path::new(p)) } else { crate::on_path(p) }
    }

    /// The terminals of [`TERMINALS`] that are in `$PATH`, for the choice in Settings.
    pub fn installed_terminals() -> Vec<String> {
        TERMINALS.iter().filter(|t| program_installed(t)).map(|t| t.to_string()).collect()
    }

    /// The terminal program to start for `chosen` (the setting) and `env` (`$TERMINAL`): the setting wins when it is installed,
    /// else `$TERMINAL`, else the first installed one.
    fn terminal_to_start(chosen: &str, env: Option<&str>, installed: &dyn Fn(&str) -> bool) -> Option<String> {
        let chosen = chosen.trim();
        if !chosen.is_empty() && installed(chosen) {
            return Some(chosen.to_string());
        }
        terminal_program(env, installed)
    }

    pub fn open_terminal(dir: &Path) -> anyhow::Result<()> {
        open_terminal_with(dir, std::env::var("TERMINAL").ok().as_deref())
    }

    /// [`open_terminal`] with `$TERMINAL` given (the tests give theirs; none of them changes the process's environment).
    fn open_terminal_with(dir: &Path, env: Option<&str>) -> anyhow::Result<()> {
        let dir = &crate::listing::resolve(dir);
        let program = terminal_to_start(&chosen_terminal(), env, &program_installed).ok_or_else(|| anyhow::anyhow!("no terminal found (set $TERMINAL)"))?;
        let (exe, _) = resolve_terminal(&program);
        let mut child = std::process::Command::new(&exe)
            .args(terminal_args(&program, dir))
            .current_dir(dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| anyhow::anyhow!("{program}: {e}"))?;
        // reaped on a thread of its own, so a terminal that stays open is no zombie of this window
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }

    // Administrator rights on Linux are polkit's pkexec (hallazgo 18): there is no "runas" verb. The actions are offered only
    // where it is installed.

    /// A system program by its full path, looked for only in the folders root's own programs live in: never in the user's `$PATH`,
    /// where anything the user (or a program running as the user) can write would be started with root's rights.
    fn trusted_tool(name: &str) -> Option<String> {
        ["/usr/bin", "/bin", "/run/wrappers/bin", "/usr/sbin", "/sbin"].iter().map(|d| Path::new(d).join(name)).find(|p| crate::is_executable_file(p)).map(|p| p.to_string_lossy().into_owned())
    }

    pub fn admin_available() -> bool {
        // (asked once: the menus ask it every time one is drawn)
        static THERE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *THERE.get_or_init(|| trusted_tool("pkexec").is_some())
    }

    /// The command line that runs `argv` as root in `dir` through pkexec. pkexec cleans the environment and starts in the root's
    /// home, so the display variables go in again by `env` and the folder by a shell that changes to it and then becomes `argv`.
    /// `tools` are the full paths of pkexec, env and sh. The shell first says on stderr that the folder was entered and the program
    /// is about to start ([`STARTED`]): what comes before that mark is pkexec's, what comes after is the program's.
    fn pkexec_argv(dir: &Path, argv: &[String], env: &[(String, String)], tools: [&str; 3]) -> Vec<String> {
        let [pkexec, env_bin, sh] = tools;
        let mut out = vec![pkexec.to_string(), env_bin.to_string()];
        out.extend(env.iter().map(|(k, v)| format!("{k}={v}")));
        out.extend([sh.to_string(), "-c".into(), format!("cd -- \"$1\" || exit 125; shift; printf '{STARTED_PRINTF}' >&2; exec \"$@\""), "sh".into(), dir.to_string_lossy().into_owned()]);
        out.extend(argv.iter().cloned());
        out
    }

    /// What the elevated shell prints (as printf's format) and what the reader then finds at the start of the log.
    const STARTED_PRINTF: &str = "\\001rf-started\\n";
    const STARTED: &str = "\u{1}rf-started\n";
    /// How much of what the elevated program said is kept and shown.
    const LOG_CAP: usize = 4096;

    /// What the end of the elevated command means. `said` is what it wrote on stderr. pkexec exits 126 when the dialog was dismissed
    /// and 127 when it is not authorized or has no agent to ask, both BEFORE the program starts (no [`STARTED`] mark): a dismissed
    /// dialog is no error. The same codes after the mark come from the program or from the shell that could not run it (a `noexec`
    /// mount, a missing interpreter): a failure, with what was said.
    fn elevated_outcome(code: Option<i32>, said: &str) -> anyhow::Result<()> {
        let (started, said) = match said.strip_prefix(STARTED) {
            Some(rest) => (true, rest.trim()),
            None => (false, said.trim()),
        };
        match code {
            Some(126) if !started => Ok(()),
            Some(127) if !started => anyhow::bail!("{}", if said.is_empty() { "pkexec: not authorized" } else { said }),
            Some(c) if c != 0 && !said.is_empty() => anyhow::bail!("{said}"),
            _ => Ok(()),
        }
    }

    /// Runs `argv` as root in `dir` and waits for it to end; what [`elevated_outcome`] decides.
    fn run_elevated(dir: &Path, argv: &[String]) -> anyhow::Result<()> {
        use std::io::Read;
        use std::process::Stdio;
        let (Some(pkexec), Some(env_bin), Some(sh)) = (trusted_tool("pkexec"), trusted_tool("env"), trusted_tool("sh")) else {
            anyhow::bail!("pkexec (polkit) is not installed");
        };
        // only what a root X11 client needs: the user's runtime folder and session bus belong to the user, and root must not be
        // pointed at them
        let mut env: Vec<(String, String)> = ["DISPLAY", "XAUTHORITY"].iter().filter_map(|k| std::env::var(k).ok().map(|v| (k.to_string(), v))).collect();
        if !env.iter().any(|(k, _)| k == "XAUTHORITY")
            && let Some(x) = dirs::home_dir().map(|h| h.join(".Xauthority")).filter(|x| x.is_file())
        {
            // root's HOME is /root: without this X11 would look for /root/.Xauthority
            env.push(("XAUTHORITY".into(), x.to_string_lossy().into_owned()));
        }
        // (`exec` has no portable "--": the program is an absolute path, which no option looks like)
        anyhow::ensure!(argv.first().is_some_and(|a| a.starts_with('/')), "the program to run as administrator needs a full path");
        let line = pkexec_argv(dir, argv, &env, [&pkexec, &env_bin, &sh]);
        // what the root program says on stderr is read through a pipe, of which only the first [`LOG_CAP`] bytes are kept (the rest is
        // read and dropped, so a noisy program neither fills a disk nor waits on a full pipe): no file for anyone to swap
        let mut child = std::process::Command::new(&line[0]).args(&line[1..]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().map_err(|e| anyhow::anyhow!("pkexec: {e}"))?;
        let said = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let reader = child.stderr.take().map(|mut err| {
            let said = said.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 2048];
                while let Ok(n) = err.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let mut keep = said.lock().unwrap_or_else(|e| e.into_inner());
                    let room = LOG_CAP.saturating_sub(keep.len());
                    keep.extend_from_slice(&buf[..n.min(room)]);
                }
            })
        });
        let status = child.wait().map_err(|e| anyhow::anyhow!("pkexec: {e}"))?;
        // (a program that left a process behind keeps the pipe open: its reader is not waited for beyond a moment)
        for _ in 0..30 {
            if reader.as_ref().is_none_or(|r| r.is_finished()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let said = String::from_utf8_lossy(&said.lock().unwrap_or_else(|e| e.into_inner())).into_owned();
        elevated_outcome(status.code(), &said)
    }

    /// What runs inside the terminal of "as administrator": pkexec starts a root shell in the folder. The terminal itself is the
    /// user's, not root's (a root terminal cannot reach the user's session bus, and GNOME Terminal or Tilix would hand the window to
    /// the user's own server and open a shell that is not root). The root shell is run as a child that always ends with 0, so that
    /// 125 (the folder cannot be entered), 126 (dismissed) and 127 (refused) can only be pkexec's and never the exit status of a
    /// session that did start (`exit` after a failed command ends the shell with that command's 127). When pkexec did not start the
    /// shell the terminal says so and waits, instead of closing under the message. `pkexec` and `sh` are full paths.
    fn admin_script(pkexec: &str, sh: &str) -> String {
        format!("{pkexec} {sh} -c 'cd -- \"$1\" || {{ printf \"cannot enter %s\\n\" \"$1\" >&2; exit 125; }}; s=${{SHELL:-/bin/sh}}; [ -x \"$s\" ] || s=/bin/sh; \"$s\"; exit 0' sh \"$1\"; rc=$?; if [ $rc -eq 125 ] || [ $rc -eq 126 ] || [ $rc -eq 127 ]; then printf '\\npkexec: %s (%s)\\n' 'no administrator shell was started' \"$rc\"; printf 'Enter to close '; read -r _; fi")
    }

    /// `s` as one word of a POSIX shell line.
    fn sh_quote(s: &str) -> String {
        format!("'{}'", s.replace('\'', "'\\''"))
    }

    /// The line that starts `terminal` with the root shell of [`ADMIN_SCRIPT`] in `dir`.
    fn admin_terminal_argv(program: &str, dir: &Path, pkexec: &str) -> anyhow::Result<Vec<String>> {
        let (exe, kind) = resolve_terminal(program);
        anyhow::ensure!(admin_terminal_supported(&kind), "{kind} cannot start a program with arguments the way this needs: choose another terminal in Settings (gnome-terminal, konsole, xfce4-terminal, xterm...) to open one as administrator");
        let mut argv = vec![exe];
        argv.extend(terminal_args(program, dir).into_iter().map(|a| a.to_string_lossy().into_owned()));
        argv.extend(terminal_exec_flag(program));
        let d = dir.to_string_lossy().into_owned();
        let script = admin_script(pkexec, &trusted_tool("sh").unwrap_or_else(|| "/bin/sh".into()));
        if kind == "tilix" {
            argv.push(format!("sh -c {} sh {}", sh_quote(&script), sh_quote(&d)));
        } else {
            argv.extend(["sh".into(), "-c".into(), script, "sh".into(), d]);
        }
        Ok(argv)
    }

    /// Whether `argv` really starts pkexec as a program: the script handed to the shell begins with it (not just a mention of the
    /// word somewhere in the text), and so does the one string Tilix is given.
    fn runs_pkexec(argv: &[String]) -> bool {
        let is_pkexec = |s: &str| s.split_whitespace().next().is_some_and(|w| Path::new(w).file_name().is_some_and(|n| n == "pkexec"));
        argv.iter().any(|a| is_pkexec(a) || a.strip_prefix("sh -c '").is_some_and(is_pkexec))
    }

    /// "Open in Terminal as administrator": the user's terminal, in `dir`, with a root shell (pkexec) in it. A terminal that cannot
    /// start is an error the caller shows; a refused password is shown by the terminal itself.
    pub fn open_terminal_admin(dir: &Path) -> anyhow::Result<()> {
        let pkexec = trusted_tool("pkexec").ok_or_else(|| anyhow::anyhow!("pkexec (polkit) is not installed"))?;
        let env = std::env::var("TERMINAL").ok();
        let program = terminal_to_start(&chosen_terminal(), env.as_deref(), &program_installed).ok_or_else(|| anyhow::anyhow!("no terminal found (set $TERMINAL)"))?;
        let argv = admin_terminal_argv(&program, dir, &pkexec)?;
        // the line must start pkexec: a terminal that ignored it would open a plain shell that only looks like an administrator's
        anyhow::ensure!(runs_pkexec(&argv), "the administrator command is missing");
        let mut child = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .current_dir(dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| anyhow::anyhow!("{program}: {e}"))?;
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }

    /// The user's own id (the owner of `/proc/self`).
    fn my_uid() -> u32 {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata("/proc/self").map_or(u32::MAX, |m| m.uid())
    }

    /// Why a program is not run as root. The path in it is the one that is wrong (the file, or the folder above it).
    #[derive(Debug, Clone, PartialEq)]
    pub enum Refusal {
        /// The file is in a folder everyone writes (/tmp...).
        SharedTemp(PathBuf),
        /// The file or a folder above it belongs to someone who is neither root nor the user.
        OtherOwner(PathBuf),
        /// Others (or a group that is not the user's own) can write the file.
        FileWritable(PathBuf),
        /// Others (or a group that is not the user's own) can write a folder above the file, and so swap the file for theirs.
        FolderWritable(PathBuf),
    }

    impl std::fmt::Display for Refusal {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Refusal::SharedTemp(p) => write!(f, "{} is in a shared temporary folder: it is not run as administrator", p.display()),
                Refusal::OtherOwner(p) => write!(f, "{} belongs to another user: it is not run as administrator", p.display()),
                Refusal::FileWritable(p) => write!(f, "{} can be written by others (chmod g-w,o-w fixes it): it is not run as administrator", p.display()),
                Refusal::FolderWritable(p) => write!(f, "the folder {} can be written by others (chmod g-w,o-w fixes it): it is not run as administrator", p.display()),
            }
        }
    }

    impl std::error::Error for Refusal {}

    /// Owner, group and mode of a file or folder.
    #[derive(Clone, Copy, Debug)]
    struct Node {
        uid: u32,
        gid: u32,
        mode: u32,
    }

    /// Whether group `gid` is the user's own private one (the usual `user:user` group of Ubuntu and Fedora): its id is the user's
    /// and nobody else is in it, as a member or by primary group. `passwd` and `group` are the texts of /etc/passwd and /etc/group.
    fn group_is_private_in(passwd: &str, group: &str, gid: u32, me: u32) -> bool {
        if gid != me {
            return false;
        }
        let field = |l: &str, i: usize| l.split(':').nth(i).map(str::to_string);
        let num = |l: &str, i: usize| field(l, i).and_then(|v| v.parse::<u32>().ok());
        let Some(my_name) = passwd.lines().find(|l| num(l, 2) == Some(me)).and_then(|l| field(l, 0)) else { return false };
        // someone else whose main group it is
        if passwd.lines().any(|l| num(l, 3) == Some(gid) && num(l, 2) != Some(me)) {
            return false;
        }
        // someone else that was added to it
        !group.lines().filter(|l| num(l, 2) == Some(gid)).any(|l| field(l, 3).unwrap_or_default().split(',').any(|m| !m.is_empty() && m != my_name))
    }

    fn group_is_private(gid: u32, me: u32) -> bool {
        let read = |p: &str| std::fs::read_to_string(p).unwrap_or_default();
        group_is_private_in(&read("/etc/passwd"), &read("/etc/group"), gid, me)
    }

    /// Why `chain` must not be run as root, or None. `chain[0]` is the file (already resolved) and the rest are the folders above it,
    /// nearest first, up to `/`. Root would run what another user owns, or what others may write, with root's rights; and whoever
    /// can write a folder above the file can swap it for his own, so those are looked at too. A shared temporary folder is all of
    /// that by definition. `private` says whether a group is the user's own (see [`group_is_private_in`]): writing by it is the
    /// user's own writing. A folder others write is harmless when its sticky bit is set (they cannot rename what is not theirs).
    fn elevation_refusal_in(chain: &[(PathBuf, Node)], me: u32, private: &dyn Fn(u32) -> bool) -> Option<Refusal> {
        let (path, _) = chain.first()?;
        if ["/tmp", "/var/tmp", "/dev/shm"].iter().any(|t| path.starts_with(t)) {
            return Some(Refusal::SharedTemp(path.clone()));
        }
        let others_write = |n: &Node, dir: bool| !(dir && n.mode & 0o1000 != 0) && (n.mode & 0o002 != 0 || (n.mode & 0o020 != 0 && !private(n.gid)));
        for (i, (p, n)) in chain.iter().enumerate() {
            if n.uid != 0 && n.uid != me {
                return Some(Refusal::OtherOwner(p.clone()));
            }
            if others_write(n, i > 0) {
                return Some(if i == 0 { Refusal::FileWritable(path.clone()) } else { Refusal::FolderWritable(p.clone()) });
            }
        }
        None
    }

    /// [`elevation_refusal_in`] for a real file: reads the file and every folder above it. It touches the disk, so not on the
    /// interface thread. A window of time remains between this look and the program starting (a folder that is swapped in between
    /// by someone who can write above it is caught by the folder check only for the folders that are fixed): a known limit.
    fn elevation_refusal(path: &Path) -> anyhow::Result<Option<Refusal>> {
        use std::os::unix::fs::MetadataExt;
        let node = |p: &Path| std::fs::metadata(p).map(|m| Node { uid: m.uid(), gid: m.gid(), mode: m.mode() }).map_err(|e| anyhow::anyhow!("{}: {e}", p.display()));
        let mut chain = vec![(path.to_path_buf(), node(path)?)];
        for a in path.ancestors().skip(1) {
            chain.push((a.to_path_buf(), node(a)?));
        }
        let me = my_uid();
        Ok(elevation_refusal_in(&chain, me, &|g| group_is_private(g, me)))
    }

    /// For the menu (on a thread, not the interface's): whether `path` may be offered "as administrator".
    pub(crate) fn may_run_elevated(path: &Path) -> bool {
        std::fs::canonicalize(path).ok().is_some_and(|p| matches!(elevation_refusal(&p), Ok(None)))
    }

    /// Runs the program `path` as root (the menu's "Run as administrator"); waits for it to end. A [`Refusal`] is the error when
    /// the program is not one root may run.
    pub fn run_as_admin(path: &Path) -> anyhow::Result<()> {
        let path = std::fs::canonicalize(path).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
        if let Some(why) = elevation_refusal(&path)? {
            return Err(why.into());
        }
        // the folder comes from the resolved path, not from a link that may point elsewhere
        let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("/"));
        run_elevated(dir, &[path.to_string_lossy().into_owned()])
    }

    /// The full path of `program` in `$PATH` (root's own `$PATH` may not have the user's folders).
    fn which(program: &str) -> Option<String> {
        std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(program)).find(|p| crate::is_executable_file(p)).map(|p| p.to_string_lossy().into_owned())
    }
    pub fn resolve_shell_path(_s: &str) -> Option<PathBuf> { None }
    pub fn is_inalterm(_program: &str) -> bool { false }
    pub fn is_inalterm_selected() -> bool { false }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        const PK: &str = "/usr/bin/pkexec";

        fn scratch(name: &str) -> PathBuf {
            let d = std::env::temp_dir().join(format!("rf-shell-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            d
        }

        #[test]
        fn the_users_terminal_wins_and_then_the_desktops() {
            let there = |p: &str| ["my-term", "konsole", "xterm"].contains(&p);
            assert_eq!(terminal_program(Some("my-term"), &there).as_deref(), Some("my-term"));
            // one that is not installed is passed over
            assert_eq!(terminal_program(Some("gone"), &there).as_deref(), Some("konsole"));
            assert_eq!(terminal_program(Some("  "), &there).as_deref(), Some("konsole"));
            assert_eq!(terminal_program(None, &there).as_deref(), Some("konsole"));
            // the desktop's own comes before the rest of the list
            assert_eq!(terminal_program(None, &|p| p == "xterm" || p == "x-terminal-emulator").as_deref(), Some("x-terminal-emulator"));
            assert_eq!(terminal_program(Some("konsole"), &|_| false), None);
        }

        #[test]
        fn the_setting_governs_the_terminal() {
            let there = |p: &str| ["my-term", "kitty", "xterm", "tilix"].contains(&p);
            // the chosen one, installed: wins over $TERMINAL
            assert_eq!(terminal_to_start("kitty", Some("my-term"), &there).as_deref(), Some("kitty"));
            // "Automatic": $TERMINAL, then the list
            assert_eq!(terminal_to_start("", Some("my-term"), &there).as_deref(), Some("my-term"));
            assert_eq!(terminal_to_start("  ", None, &there).as_deref(), Some("kitty"));
            // a chosen one that is gone (or Windows' "pwsh.exe" from an imported file) falls back
            assert_eq!(terminal_to_start("pwsh.exe", Some("my-term"), &there).as_deref(), Some("my-term"));
            assert_eq!(terminal_to_start("konsole", None, &|_| false), None);
            assert_eq!(terminal_args("tilix", Path::new("/x")), ["--working-directory=/x"]);
            assert_eq!(terminal_args("kitty", Path::new("/x")), ["--directory=/x"]);
        }

        #[test]
        fn the_administrator_terminal_is_the_users_with_a_root_shell_inside() {
            let a = admin_terminal_argv("gnome-terminal", Path::new("/tmp/a b"), PK).unwrap();
            assert_eq!(&a[..3], ["gnome-terminal", "--working-directory=/tmp/a b", "--"]);
            assert_eq!(&a[3..5], ["sh", "-c"]);
            assert!(a[5].starts_with(&format!("{PK} {} -c ", trusted_tool("sh").unwrap_or_else(|| "/bin/sh".into()))), "{}", a[5]);
            assert_eq!(&a[6..], ["sh", "/tmp/a b"]);
            assert_eq!(&admin_terminal_argv("xfce4-terminal", Path::new("/x"), PK).unwrap()[..3], ["xfce4-terminal", "--working-directory=/x", "-x"]);
            assert_eq!(&admin_terminal_argv("konsole", Path::new("/x"), PK).unwrap()[..3], ["konsole", "--workdir=/x", "-e"]);
            assert_eq!(&admin_terminal_argv("wezterm", Path::new("/x"), PK).unwrap()[..4], ["wezterm", "start", "--cwd=/x", "--"]);
            // kitty and foot take the command as the rest of the line
            assert_eq!(&admin_terminal_argv("kitty", Path::new("/x"), PK).unwrap()[..3], ["kitty", "--directory=/x", "sh"]);
            // Tilix takes one string, quoted for a shell, even when the folder has a quote in it
            let t = admin_terminal_argv("tilix", Path::new("/x/it's"), PK).unwrap();
            assert_eq!(&t[..3], ["tilix", "--working-directory=/x/it's", "-e"]);
            assert_eq!(t.len(), 4);
            let words = std::process::Command::new("sh").args(["-c", "eval \"set -- $1\"; printf '%s\\n' \"$#\" \"$1\" \"$2\" \"$4\" \"$5\"", "sh", &t[3]]).output().unwrap();
            assert_eq!(String::from_utf8_lossy(&words.stdout), format!("5\nsh\n-c\nsh\n/x/it's\n"));
            // the script is valid shell
            let ok = std::process::Command::new("sh").args(["-n", "-c", &admin_script(PK, "/bin/sh")]).status().unwrap();
            assert!(ok.success());
        }

        #[test]
        fn the_administrator_script_names_a_folder_that_starts_with_a_dash() {
            // cd and exec take "--": the folder "-x" is entered, not read as an option (pkexec itself is left out here)
            let d = scratch("dash");
            std::fs::create_dir_all(d.join("-x")).unwrap();
            let script = admin_script(PK, "/bin/sh").replace(&format!("{PK} /bin/sh"), "sh");
            let out = std::process::Command::new("sh").current_dir(&d).args(["-c", &script, "sh", "-x"]).env("SHELL", "/bin/pwd").output().unwrap();
            assert!(String::from_utf8_lossy(&out.stdout).trim_end().ends_with("/-x"), "{:?}", out);
            // a folder that cannot be entered says so and waits for Enter instead of closing under the message
            let out = std::process::Command::new("sh").current_dir(&d).args(["-c", &script, "sh", "/no/such/dir"]).stdin(std::process::Stdio::null()).output().unwrap();
            let all = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            assert!(all.contains("cannot enter /no/such/dir") && all.contains("Enter to close"), "{all}");
            let _ = std::fs::remove_dir_all(&d);
        }

        #[test]
        fn x_terminal_emulator_runs_the_real_terminal_it_stands_for() {
            let d = scratch("xte");
            let real = d.join("gnome-terminal.wrapper");
            std::fs::write(&real, "").unwrap();
            let link = d.join("x-terminal-emulator");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            let lk = link.to_string_lossy().into_owned();
            // the real terminal is found: that one is run, with its own flags
            let b = d.join("gnome-terminal").to_string_lossy().into_owned();
            let find = |n: &str| (n == "gnome-terminal").then(|| b.clone());
            assert_eq!(resolve_terminal_with(&lk, &find), (b.clone(), "gnome-terminal".to_string()));
            // it is not found: the wrapper stays, and is taken for a program that only knows -e
            let (exe, kind) = resolve_terminal_with(&lk, &|_| None);
            assert_eq!((exe.as_str(), kind.as_str()), (lk.as_str(), "x-terminal-emulator"));
            assert!(args_of("x-terminal-emulator", Path::new("/x")).is_empty());
            assert_eq!(exec_flag_of("x-terminal-emulator"), ["-e"]);
            // a plain terminal is itself
            assert_eq!(resolve_terminal_with("/usr/bin/konsole", &|_| None), ("/usr/bin/konsole".to_string(), "konsole".to_string()));
            // a wrapper of a terminal with no rule here (mate-terminal) is kept even when that terminal is installed: the wrapper
            // is what translates `-e`
            let mate = d.join("mate-terminal.wrapper");
            std::fs::write(&mate, "").unwrap();
            let link2 = d.join("x-terminal-emulator2");
            std::os::unix::fs::symlink(&mate, &link2).unwrap();
            let lk2 = link2.to_string_lossy().into_owned();
            let (exe, kind) = resolve_terminal_with(&lk2, &|n| (n == "mate-terminal").then(|| "/usr/bin/mate-terminal".to_string()));
            assert_eq!((exe.as_str(), kind.as_str()), (lk2.as_str(), "x-terminal-emulator2"));
            assert!(!admin_terminal_supported("mate-terminal") && !admin_terminal_supported("terminator") && !admin_terminal_supported("lxterminal") && !admin_terminal_supported("qterminal"));
            assert!(admin_terminal_supported("x-terminal-emulator") && admin_terminal_supported("konsole") && admin_terminal_supported("mate-terminal.wrapper"));
            assert!(admin_terminal_argv("mate-terminal", Path::new("/x"), PK).is_err());
            assert!(admin_terminal_argv("/usr/bin/terminator", Path::new("/x"), PK).is_err());
            // the guard looks at the program, not at the text of the script
            assert!(runs_pkexec(&admin_terminal_argv("konsole", Path::new("/x"), PK).unwrap()) && runs_pkexec(&admin_terminal_argv("tilix", Path::new("/x"), PK).unwrap()));
            assert!(!runs_pkexec(&["xterm".into(), "-e".into(), "sh".into(), "-c".into(), "echo pkexec".into()]));
            let _ = std::fs::remove_dir_all(&d);
        }

        #[test]
        fn only_files_that_can_run_are_programs() {
            let d = scratch("exec");
            let f = d.join("t");
            std::fs::write(&f, "").unwrap();
            assert!(!program_installed(&f.to_string_lossy()));
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert!(program_installed(&f.to_string_lossy()));
            let _ = std::fs::remove_dir_all(&d);
        }

        fn node(uid: u32, gid: u32, mode: u32) -> Node {
            Node { uid, gid, mode }
        }

        /// A file with the folders above it (`/home/u` and `/home` and `/`), nearest first.
        fn chain(path: &str, file: Node, dirs: [Node; 3]) -> Vec<(PathBuf, Node)> {
            let mut v = vec![(PathBuf::from(path), file)];
            for (d, n) in ["/home/u", "/home", "/"].iter().zip(dirs) {
                v.push((PathBuf::from(*d), n));
            }
            v
        }

        #[test]
        fn root_does_not_run_what_others_own_or_write() {
            let dirs = [node(1000, 1000, 0o755), node(0, 0, 0o755), node(0, 0, 0o755)];
            let none = |_: u32| false;
            let mine = |g: u32| g == 1000;
            let check = |path: &str, f: Node, d: [Node; 3], pr: &dyn Fn(u32) -> bool| elevation_refusal_in(&chain(path, f, d), 1000, pr);
            assert_eq!(check("/home/u/x", node(0, 0, 0o755), dirs, &none), None);
            assert_eq!(check("/home/u/x", node(1000, 1000, 0o700), dirs, &none), None);
            assert!(matches!(check("/home/u/x", node(1001, 1001, 0o755), dirs, &none), Some(Refusal::OtherOwner(_))));
            assert!(matches!(check("/home/u/x", node(0, 0, 0o757), dirs, &none), Some(Refusal::FileWritable(_))));
            assert!(matches!(check("/tmp/x", node(1000, 1000, 0o700), dirs, &none), Some(Refusal::SharedTemp(_))));
            // g+w: refused for a group that others are in, fine for the user's own private one
            assert!(matches!(check("/home/u/x", node(1000, 1000, 0o775), dirs, &none), Some(Refusal::FileWritable(_))));
            assert_eq!(check("/home/u/x", node(1000, 1000, 0o775), dirs, &mine), None);
            assert!(matches!(check("/home/u/x", node(1000, 50, 0o775), dirs, &mine), Some(Refusal::FileWritable(_))));
            // a folder above it that others write (0777 without sticky, or a shared group) lets them swap the file
            let open = [node(1000, 1000, 0o755), node(0, 0, 0o777), node(0, 0, 0o755)];
            assert!(matches!(check("/home/u/x", node(1000, 1000, 0o700), open, &none), Some(Refusal::FolderWritable(p)) if p == Path::new("/home")));
            let shared = [node(1000, 1000, 0o755), node(0, 0, 0o755), node(0, 50, 0o775)];
            assert!(matches!(check("/home/u/x", node(1000, 1000, 0o700), shared, &mine), Some(Refusal::FolderWritable(p)) if p == Path::new("/")));
            // sticky keeps others from renaming what is not theirs
            let sticky = [node(1000, 1000, 0o755), node(0, 0, 0o1777), node(0, 0, 0o755)];
            assert_eq!(check("/home/u/x", node(1000, 1000, 0o700), sticky, &none), None);
            // a folder of another user
            let foreign = [node(1001, 1001, 0o755), node(0, 0, 0o755), node(0, 0, 0o755)];
            assert!(matches!(check("/home/u/x", node(1000, 1000, 0o700), foreign, &none), Some(Refusal::OtherOwner(p)) if p == Path::new("/home/u")));
        }

        #[test]
        fn a_private_group_is_the_users_alone() {
            let passwd = "root:x:0:0::/root:/bin/sh\nme:x:1000:1000::/home/me:/bin/sh\nother:x:1001:1001::/home/o:/bin/sh\nstaff:x:1002:50::/h:/bin/sh\n";
            let group = "root:x:0:\nme:x:1000:\nother:x:1001:\nusers:x:50:me,other\nshared:x:1000:me,other\n";
            assert!(group_is_private_in(passwd, "me:x:1000:\nusers:x:50:me,other\n", 1000, 1000));
            assert!(group_is_private_in(passwd, "me:x:1000:me\n", 1000, 1000));
            // another member
            assert!(!group_is_private_in(passwd, group, 1000, 1000));
            // another user whose main group it is
            assert!(!group_is_private_in("me:x:1000:1000::/h:/bin/sh\nmate:x:1001:1000::/h:/bin/sh\n", "me:x:1000:\n", 1000, 1000));
            // a group that is not the user's id, or a user that is not there
            assert!(!group_is_private_in(passwd, group, 50, 1000));
            assert!(!group_is_private_in("", "", 1000, 1000));
        }

        #[test]
        fn a_refusal_names_the_fix() {
            let f = Refusal::FileWritable(PathBuf::from("/home/u/x")).to_string();
            assert!(f.contains("/home/u/x") && f.contains("chmod g-w,o-w"), "{f}");
            let d = Refusal::FolderWritable(PathBuf::from("/srv")).to_string();
            assert!(d.contains("folder /srv") && d.contains("chmod"), "{d}");
        }

        #[test]
        fn a_real_file_in_a_private_folder_of_the_user_may_run_but_not_one_others_write() {
            let d = scratch("refuse");
            // (the scratch folder is under /tmp: a shared temporary folder, always refused)
            let f = d.join("x");
            std::fs::write(&f, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert!(matches!(elevation_refusal(&f), Ok(Some(Refusal::SharedTemp(_)))));
            assert!(!may_run_elevated(&f));
            let _ = std::fs::remove_dir_all(&d);
        }

        #[test]
        fn pkexec_gets_the_display_the_folder_and_the_program() {
            let line = pkexec_argv(Path::new("/tmp/a b"), &["/usr/bin/konsole".into(), "--workdir=/tmp/a b".into()], &[("DISPLAY".into(), ":0".into())], ["/usr/bin/pkexec", "/usr/bin/env", "/bin/sh"]);
            assert_eq!(&line[..4], ["/usr/bin/pkexec", "/usr/bin/env", "DISPLAY=:0", "/bin/sh"]);
            assert_eq!(line[4], "-c");
            assert_eq!(&line[6..], ["sh", "/tmp/a b", "/usr/bin/konsole", "--workdir=/tmp/a b"]);
        }

        /// Runs the elevated shell of [`pkexec_argv`] without pkexec, and gives its exit code and stderr.
        fn run_inner(dir: &str, program: &str, args: &[&str]) -> (Option<i32>, String) {
            let mut argv = vec![program.to_string()];
            argv.extend(args.iter().map(|a| a.to_string()));
            let line = pkexec_argv(Path::new(dir), &argv, &[], ["pkexec", "/usr/bin/env", "/bin/sh"]);
            let out = std::process::Command::new(&line[1]).args(&line[2..]).stdin(std::process::Stdio::null()).output().unwrap();
            (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned())
        }

        #[test]
        fn only_pkexecs_126_is_a_dismissed_dialog() {
            let d = scratch("rc126");
            let dir = d.to_string_lossy().into_owned();
            // the dialog was dismissed: pkexec's 126 with no mark in front of it
            assert!(elevated_outcome(Some(126), "Error executing command as another user: Request dismissed\n").is_ok());
            // pkexec refused: 127 before the mark
            assert!(elevated_outcome(Some(127), "Error executing command as another user: Not authorized\n").is_err());
            // a program that cannot be started (no execute right: the shell's 126) has passed the mark: it is a failure with its message
            let plain = d.join("plain");
            std::fs::write(&plain, "x").unwrap();
            let (code, said) = run_inner(&dir, &plain.to_string_lossy(), &[]);
            assert_eq!(code, Some(126));
            assert!(said.starts_with(STARTED), "{said:?}");
            assert!(elevated_outcome(code, &said).is_err(), "{said:?}");
            // a program that ends with 126 on its own after saying why
            let (code, said) = run_inner(&dir, "/bin/sh", &["-c", "echo boom >&2; exit 126"]);
            assert_eq!(code, Some(126));
            assert_eq!(elevated_outcome(code, &said).unwrap_err().to_string(), "boom");
            // one that ends well says nothing wrong, and a folder that cannot be entered is a failure with its message
            let (code, said) = run_inner(&dir, "/bin/true", &[]);
            assert!(elevated_outcome(code, &said).is_ok());
            let (code, said) = run_inner("/no/such/folder", "/bin/true", &[]);
            assert_eq!(code, Some(125));
            assert!(elevated_outcome(code, &said).is_err());
            let _ = std::fs::remove_dir_all(&d);
        }

        #[test]
        fn the_log_of_the_elevated_program_is_cut() {
            let said = format!("{STARTED}{}", "x".repeat(10_000));
            // (the reader keeps LOG_CAP bytes: here the message is what a reader of that size would have)
            let kept = &said[..LOG_CAP];
            assert!(elevated_outcome(Some(1), kept).unwrap_err().to_string().len() <= LOG_CAP);
        }

        #[test]
        fn the_root_shell_of_the_terminal_always_ends_with_zero() {
            // a session that ends with the 127 of a failed command is no failed start: no message, no waiting for Enter
            let script = admin_script(PK, "/bin/sh").replace(&format!("{PK} /bin/sh"), "sh");
            let out = std::process::Command::new("sh").args(["-c", "printf 'exit 127\\n' | sh -c \"$1\" sh /", "sh", &script]).env("SHELL", "/bin/sh").output().unwrap();
            assert!(out.status.success() && !String::from_utf8_lossy(&out.stdout).contains("no administrator shell"), "{out:?}");
            // (an empty stdin: the shell ends at once with 0; that one with the stand-in for a refused pkexec says so)
            let refused = admin_script("sh -c 'exit 126' --", "/bin/sh");
            let out = std::process::Command::new("sh").args(["-c", &refused, "sh", "/"]).stdin(std::process::Stdio::null()).output().unwrap();
            assert!(String::from_utf8_lossy(&out.stdout).contains("no administrator shell was started"), "{out:?}");
        }

        #[test]
        fn the_folder_is_named_the_way_each_terminal_takes_it() {
            let d = Path::new("/tmp/a folder");
            assert_eq!(terminal_args("gnome-terminal", d), ["--working-directory=/tmp/a folder"]);
            assert_eq!(terminal_args("/usr/bin/konsole", d), ["--workdir=/tmp/a folder"]);
            assert_eq!(terminal_args("wezterm", d), ["start", "--cwd=/tmp/a folder"]);
            assert_eq!(terminal_args("alacritty", d), ["--working-directory=/tmp/a folder"]);
            // a terminal we know nothing special about opens where it is started
            assert!(terminal_args("xterm", d).is_empty());
            // a folder whose name is not UTF-8 keeps its bytes
            use std::os::unix::ffi::OsStrExt;
            let raw = Path::new(std::ffi::OsStr::from_bytes(b"/tmp/raw\xff"));
            assert_eq!(terminal_args("gnome-terminal", raw)[0].as_bytes(), b"--working-directory=/tmp/raw\xff");
        }

        #[test]
        fn open_terminal_starts_it_in_the_folder() {
            use std::os::unix::ffi::OsStrExt;
            let d = scratch("terminal");
            let dir = d.join("work");
            std::fs::create_dir_all(&dir).unwrap();
            let mark = d.join("mark");
            let script = d.join("gnome-terminal");
            std::fs::write(&script, format!("#!/bin/sh\nprintf \"%s|%s\\n\" \"$PWD\" \"$*\" > {}\n", mark.display())).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let wait_mark = || {
                for _ in 0..200 {
                    if let Ok(t) = std::fs::read(&mark) {
                        if !t.is_empty() {
                            return t;
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Vec::new()
            };
            // a folder whose name is not UTF-8, given by its shown name, opens the real one
            let raw = d.join(std::ffi::OsStr::from_bytes(b"raw\xff"));
            std::fs::create_dir_all(&raw).unwrap();
            open_terminal_with(&d.join("raw\\xFF"), script.to_str()).unwrap();
            let got = wait_mark();
            // in the working folder and in the argument naming it (the line is "$PWD|$*")
            assert_eq!(got.windows(4).filter(|w| *w == b"raw\xff").count(), 2, "{:?}", String::from_utf8_lossy(&got));
            std::fs::remove_file(&mark).unwrap();
            open_terminal_with(&dir, script.to_str()).unwrap();
            let text = String::from_utf8(wait_mark()).unwrap();
            let (pwd, args) = text.trim().split_once('|').unwrap();
            assert_eq!(std::fs::canonicalize(pwd).unwrap(), std::fs::canonicalize(&dir).unwrap());
            assert_eq!(args, format!("--working-directory={}", dir.display()));
            let _ = std::fs::remove_dir_all(&d);
        }
    }
}

pub mod single_instance {
    use std::time::Duration;

    pub enum Role {
        Primary(InstanceGuard),
        Forwarded,
    }

    pub struct InstanceGuard;
    pub struct Presence;

    pub fn session_id() -> u32 { 0 }
    pub fn instance_name() -> String { "rustyfiles".into() }
    pub fn announce(_what: &str) -> Option<Presence> { Some(Presence) }
    pub fn is_announced(_what: &str) -> bool { false }
    pub fn wait_until_gone(_what: &str) -> bool { true }
    pub fn acquire(_message: &str) -> Role { Role::Primary(InstanceGuard) }
    // The other programs (DirectLook, the dock's search) talk over the same kind of socket as the file manager's own launches
    // (`handover`): one per program and user in $XDG_RUNTIME_DIR, a line over and "ok" back. Issue 2: as stubs, Space in rustyfiles
    // never reached DirectLook, and a second DirectLook started for every file.

    /// The first copy of `app` takes its socket; a later one hands `message` to it and is told to end.
    pub fn acquire_app(app: &str, message: &str) -> Role {
        match crate::handover::send_line(app, message, Duration::from_secs(2)) {
            Some(true) => Role::Forwarded,
            _ => {
                crate::handover::bind(app);
                Role::Primary(InstanceGuard)
            }
        }
    }
    /// Whether a running `app` took the line.
    pub fn send_to(app: &str, message: &str) -> bool { crate::handover::send_line(app, message, Duration::from_secs(2)) == Some(true) }
    pub fn serve(on_message: impl Fn(String) + Send + Sync + 'static) { serve_app(&instance_name(), on_message) }
    /// Every line that comes to `app`'s socket, on a thread of its own; the socket is made here when `acquire_app` did not.
    pub fn serve_app(app: &str, on_message: impl Fn(String) + Send + Sync + 'static) {
        crate::handover::serve_with(app, &crate::handover::OPEN, move |m, ack| {
            on_message(m);
            ack.done();
        });
    }
    pub fn runs_elevated_elsewhere(_app: &str) -> bool { false }
    pub fn wait_for_process(_pid: u32) -> bool { false }
    pub fn elevated_copy_runs() -> bool { false }
    pub fn notice(_title: &str, _text: &str) {}

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_line_reaches_the_program_that_serves_it() {
            let app = format!("rf-test-look-{}", std::process::id());
            assert!(!send_to(&app, "x"), "nobody serves it yet");
            assert!(matches!(acquire_app(&app, "first"), Role::Primary(_)));
            let (tx, rx) = std::sync::mpsc::channel();
            serve_app(&app, move |m| {
                let _ = tx.send(m);
            });
            assert!(send_to(&app, "hello"));
            assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), "hello");
            assert!(matches!(acquire_app(&app, "second"), Role::Forwarded));
            assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), "second");
            crate::handover::unbind(&app);
        }
    }
}

pub mod sta {
    pub fn run(f: impl FnOnce(isize) + Send + 'static) { std::thread::spawn(move || f(0)); }
    pub fn run_drag(f: impl FnOnce(isize) + Send + 'static) { std::thread::spawn(move || f(0)); }
    pub fn run_preview(f: impl FnOnce(isize) + Send + 'static) { std::thread::spawn(move || f(0)); }
    pub fn run_clipboard(f: impl FnOnce(isize) + Send + 'static) { std::thread::spawn(move || f(0)); }
    pub fn run_menu(f: impl FnOnce(isize) + Send + 'static) { std::thread::spawn(move || f(0)); }
    pub fn call<R: Send + 'static>(limit: std::time::Duration, f: impl FnOnce() -> R + Send + 'static) -> Option<R> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || { let _ = tx.send(f()); });
        rx.recv_timeout(limit).ok()
    }
}

pub mod thumbs {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    #[derive(Clone)]
    pub struct Bgra {
        pub width: u32,
        pub height: u32,
        pub data: Vec<u8>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Kind { Icon, Thumbnail, ThumbnailOnly }

    pub fn has_provider(ext: &str) -> bool { crate::thumbnails::has_provider(ext) }
    pub fn stand_in(_is_dir: bool, _ext: &str) -> PathBuf { PathBuf::new() }
    pub fn keep_gdiplus_alive() {}
    pub fn folder_has_own_icon(_attrs: u32) -> bool { false }
    pub fn has_unique_icon(_ext: &str) -> bool { false }
    pub fn picture_only(path: &Path, size: u32) -> Option<Bgra> { crate::thumbnails::thumbnail(path, size) }
    pub fn set_video_thumbnail(_f: fn(&Path, u32) -> Option<Bgra>) {}
    pub fn get_image(path: &Path, size: u32, kind: Kind) -> anyhow::Result<Bgra> {
        // (a file type's icon is the app's own on Linux, from its icon set: only a file's own picture is made here)
        if kind == Kind::Icon {
            anyhow::bail!("no file icons from the system on Linux");
        }
        crate::thumbnails::thumbnail(path, size).ok_or_else(|| anyhow::anyhow!("no thumbnail"))
    }

    #[derive(Clone)]
    pub struct Request {
        pub key: u64,
        pub path: PathBuf,
        pub size: u32,
        pub kind: Kind,
        pub urgent: bool,
        pub fit: Option<u32>,
        pub keep_icon: bool,
    }

    impl Request {
        pub fn new(key: u64, path: PathBuf, size: u32, kind: Kind) -> Self {
            Self { key, path, size, kind, urgent: false, fit: None, keep_icon: false }
        }
    }

    pub struct Response {
        pub key: u64,
        pub image: Option<Arc<Bgra>>,
        pub dropped: bool,
        pub waited: Duration,
        pub took: Duration,
        pub urgent: bool,
    }

    type Queue = Arc<(parking_lot::Mutex<Vec<(Request, std::time::Instant)>>, parking_lot::Condvar)>;

    /// Workers for thumbnails. The newest requests go first (they are the rows the user looks at now), an `urgent` one (the
    /// preview of the file just selected) before them all; the workers run at a lower priority (nice 10), so a folder of large
    /// pictures never slows the window down.
    pub struct ThumbPool {
        queue: Queue,
        on_done: Arc<dyn Fn(Response) + Send + Sync>,
    }

    /// Requests waiting past this many: the oldest half (scrolled away) is dropped and told, to be asked again when seen.
    const BACKLOG: usize = 512;

    impl ThumbPool {
        pub fn with_priority(workers: usize, _foreground: bool, on_done: impl Fn(Response) + Send + Sync + 'static) -> Self {
            Self::new(workers, on_done)
        }
        pub fn new(workers: usize, on_done: impl Fn(Response) + Send + Sync + 'static) -> Self {
            let queue: Queue = Arc::new(Default::default());
            let on_done: Arc<dyn Fn(Response) + Send + Sync> = Arc::new(on_done);
            for i in 0..workers.max(1) {
                let (queue, on_done) = (queue.clone(), on_done.clone());
                let _ = std::thread::Builder::new().name(format!("rf-thumb-{i}")).spawn(move || {
                    unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 10) };
                    loop {
                        let (req, queued) = {
                            let mut q = queue.0.lock();
                            loop {
                                if let Some(i) = q.iter().rposition(|(r, _)| r.urgent) {
                                    break q.remove(i);
                                }
                                if let Some(x) = q.pop() {
                                    break x;
                                }
                                queue.1.wait(&mut q);
                            }
                        };
                        let started = std::time::Instant::now();
                        let image = get_image(&req.path, req.fit.unwrap_or(req.size), req.kind).ok().map(Arc::new);
                        on_done(Response { key: req.key, image, dropped: false, waited: started - queued, took: started.elapsed(), urgent: req.urgent });
                    }
                });
            }
            Self { queue, on_done }
        }
        pub fn request(&self, req: Request) {
            let mut q = self.queue.0.lock();
            let dropped: Vec<(Request, std::time::Instant)> = if q.len() >= BACKLOG { q.drain(0..BACKLOG / 2).collect() } else { Vec::new() };
            q.push((req, std::time::Instant::now()));
            drop(q);
            self.queue.1.notify_one();
            for (d, at) in dropped {
                (self.on_done)(Response { key: d.key, image: None, dropped: true, waited: at.elapsed(), took: Duration::ZERO, urgent: d.urgent });
            }
        }
        pub fn clear(&self) { self.queue.0.lock().clear(); }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_pool_answers_every_request() {
            let d = std::env::temp_dir().join(format!("rf-thumbpool-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            let p = d.join("a.txt-not-a-picture");
            std::fs::write(&p, b"x").unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            let tx = parking_lot::Mutex::new(tx);
            let pool = ThumbPool::new(2, move |r| {
                let _ = tx.lock().send(r.key);
            });
            for k in 0..5 {
                pool.request(Request::new(k, p.clone(), 96, Kind::Thumbnail));
            }
            let mut got: Vec<u64> = (0..5).map(|_| rx.recv_timeout(Duration::from_secs(5)).unwrap()).collect();
            got.sort();
            assert_eq!(got, vec![0, 1, 2, 3, 4]);
            let _ = std::fs::remove_dir_all(&d);
        }
    }
}

pub mod toast_post {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    pub struct Button {
        pub label: String,
        pub argument: String,
    }

    pub struct Toast<'a> {
        pub tag: &'a str,
        pub title: &'a str,
        pub lines: &'a [&'a str],
        pub launch: &'a str,
        pub buttons: &'a [Button],
        pub stays: bool,
    }

    // The desktop's own notifications (any freedesktop notification daemon: mako, dunst, swaync, GNOME's, KDE's) through
    // notify-send, which waits for a click and prints the chosen action. Issue 2: as a stub Ferry's "Accept?" question and its
    // "received" note never showed on Linux. notify-send rather than a D-Bus crate: no new dependency, and libnotify is on
    // practically every desktop.

    /// The notifications on screen, by tag, with the id the daemon gave them (to close or replace them).
    static SHOWN: parking_lot::Mutex<Vec<(String, u32)>> = parking_lot::Mutex::new(Vec::new());

    pub fn available() -> bool { crate::on_path("notify-send") }

    pub fn show(_app_id: &str, toast: &Toast<'_>, on_activate: impl Fn(String) + Send + Sync + 'static) -> anyhow::Result<()> {
        let mut cmd = Command::new("notify-send");
        cmd.args(["--app-name=rustyfiles", "--icon=rustyfiles", "--print-id"]);
        // (one that asks stays until answered, as the Windows toast with scenario "reminder" does)
        cmd.arg(if toast.stays { "--expire-time=0" } else { "--expire-time=8000" });
        if let Some(id) = id_of(toast.tag) {
            cmd.arg(format!("--replace-id={id}"));
        }
        let mut arguments = Vec::new();
        if !toast.launch.is_empty() {
            // ("default" is the click on the notification itself)
            cmd.arg("--action=default=Open");
            arguments.push(("default".to_string(), toast.launch.to_string()));
        }
        for (i, b) in toast.buttons.iter().enumerate() {
            cmd.arg(format!("--action=b{i}={}", b.label));
            arguments.push((format!("b{i}"), b.argument.clone()));
        }
        cmd.arg(toast.title).arg(toast.lines.join("\n"));
        let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
        let out = child.stdout.take().ok_or_else(|| anyhow::anyhow!("notify-send: no output"))?;
        let tag = toast.tag.to_string();
        std::thread::spawn(move || {
            let mut lines = BufReader::new(out).lines();
            // first the id, then (after a click) the action's name
            if let Some(Ok(id)) = lines.next()
                && let Ok(id) = id.trim().parse::<u32>()
            {
                let mut shown = SHOWN.lock();
                shown.retain(|(t, _)| *t != tag);
                shown.push((tag.clone(), id));
            }
            let chosen = lines.next().and_then(Result::ok);
            let _ = child.wait();
            SHOWN.lock().retain(|(t, _)| *t != tag);
            if let Some(argument) = chosen.and_then(|c| arguments.into_iter().find(|(n, _)| *n == c.trim()).map(|(_, a)| a)) {
                on_activate(argument);
            }
        });
        Ok(())
    }

    fn id_of(tag: &str) -> Option<u32> { SHOWN.lock().iter().find(|(t, _)| t == tag).map(|(_, id)| *id) }

    /// Takes the notification away (the question was answered in the window, or the other side stopped waiting).
    pub fn remove(_app_id: &str, tag: &str) {
        let Some(id) = id_of(tag) else { return };
        let _ = Command::new("gdbus")
            .args([
                "call", "--session", "--dest", "org.freedesktop.Notifications", "--object-path", "/org/freedesktop/Notifications",
                "--method", "org.freedesktop.Notifications.CloseNotification",
            ])
            .arg(id.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

/// What a listing or a search could not see (it only went to the log), by folder, until the view
/// of that folder shows it. Listings of other parts (the sidebar tree, a prefetch) wait here too
/// and are not shown in an unrelated view.
pub mod notices {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    static QUEUE: Mutex<Vec<(PathBuf, String)>> = Mutex::new(Vec::new());
    pub fn push(dir: &Path, note: String) {
        let mut q = QUEUE.lock().unwrap();
        q.retain(|(d, _)| d != dir);
        // (bounded: the oldest of the listings nobody shows goes first)
        if q.len() >= 32 {
            q.remove(0);
        }
        q.push((dir.to_path_buf(), note));
    }
    /// The note waiting under `from` now waits under `to`.
    pub fn rekey(from: &Path, to: &Path) {
        let mut q = QUEUE.lock().unwrap();
        let Some(i) = q.iter().position(|(d, _)| d == from) else { return };
        let (_, note) = q.remove(i);
        q.retain(|(d, _)| d != to);
        q.push((to.to_path_buf(), note));
    }
    /// The notes for `dir` (a shown or a real path), taken out of the queue.
    pub fn take_for(dir: &Path) -> Vec<String> {
        let dir = crate::listing::resolve(dir);
        let mut q = QUEUE.lock().unwrap();
        let (mine, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut *q).into_iter().partition(|(d, _)| *d == dir);
        *q = rest;
        mine.into_iter().map(|(_, n)| n).collect()
    }
}

pub mod tree_watch {
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    /// Keeps the recursive watch alive (crate::inotify::watch_tree); drop to stop.
    pub struct TreeWatch(#[allow(dead_code)] crate::inotify::Watch);
    #[derive(Debug, Clone, Default)]
    pub struct TreeChanges {
        pub paths: Vec<PathBuf>,
        pub rescan: bool,
        /// Linux only: the tree could not be watched (too many folders for inotify). It comes after
        /// `watch_tree` answered Ok, because the tree is walked on the watch's thread.
        pub error: Option<String>,
    }

    /// Audit finding 10: this answered Ok without watching anything, so the organizer's rules with
    /// subfolders never ran by themselves. Now one inotify watch per folder of the tree.
    pub fn watch_tree(dir: &Path, debounce: Duration, on_change: impl Fn(TreeChanges) + Send + Sync + 'static) -> anyhow::Result<TreeWatch> {
        let dir = crate::listing::resolve(dir);
        Ok(TreeWatch(crate::inotify::watch_tree(&dir, debounce, move |b| on_change(TreeChanges { paths: b.paths, rescan: b.rescan, error: b.error }))?))
    }
}

pub mod volume {
    use std::path::{Path, PathBuf};

    #[derive(Debug, Clone, Default)]
    pub struct VolumeInfo {
        pub root: PathBuf,
        pub label: String,
        pub filesystem: String,
        pub serial: u32,
        pub total: u64,
        pub free: u64,
        pub drive_type: String,
    }

    impl VolumeInfo {
        pub fn serial_string(&self) -> String { format!("{:08X}", self.serial) }
    }

    pub fn drive_type_name(_t: u32) -> &'static str { "Fixed" }
    pub fn volume_info(root: &Path) -> anyhow::Result<VolumeInfo> {
        let v = crate::devices::scan().into_iter().filter(|v| v.mount.as_ref().is_some_and(|m| root.starts_with(m))).max_by_key(|v| v.mount.as_ref().map_or(0, |m| m.as_os_str().len()));
        let (free, total) = crate::devices::free_and_total(root).unwrap_or((0, 0));
        let serial = v.as_ref().map_or(0, |v| u32::from_str_radix(&v.uuid.replace('-', "").chars().take(8).collect::<String>(), 16).unwrap_or(0));
        let drive_type = match &v { Some(v) if v.network => "Network", Some(v) if v.removable => "Removable", _ => "Fixed" };
        Ok(VolumeInfo { root: root.to_path_buf(), label: v.as_ref().map(|v| v.label.clone()).unwrap_or_default(), filesystem: v.map(|v| v.fs).unwrap_or_default(), serial, total, free, drive_type: drive_type.into() })
    }
    pub fn set_label(_root: &Path, _label: &str) -> std::io::Result<()> {
        Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "a volume's label cannot be changed from here on Linux"))
    }
    pub fn bitlocker_state(_letter: char) -> Option<u32> { None }
    pub fn bitlocker_locked(_letter: char) -> bool { false }
    pub fn bitlocker_unlock_prompt(_letter: char) -> std::io::Result<()> { Ok(()) }
    pub fn removable_drives() -> Vec<(char, String)> {
        crate::drives::list_drives().into_iter().filter(|d| d.kind == crate::drives::DriveKind::Removable).map(|d| (d.letter, d.display_name())).collect()
    }
    pub fn eject(drive_letter: char) -> anyhow::Result<()> { crate::devices::eject(drive_letter) }
}

pub mod watch {
    use std::path::Path;
    use std::time::Duration;

    /// Keeps the watch alive (crate::inotify); drop to stop.
    pub struct DirWatch(#[allow(dead_code)] crate::inotify::Watch);
    #[derive(Debug, Clone, Default)]
    pub struct Changes {
        pub names: Vec<String>,
        pub rescan: bool,
    }

    pub fn watch_dir(dir: &Path, debounce: Duration, on_change: impl Fn() + Send + Sync + 'static) -> anyhow::Result<DirWatch> {
        Ok(DirWatch(crate::inotify::watch(dir, debounce, move |_| on_change())?))
    }
    pub fn watch_dir_tree(dir: &Path, debounce: Duration, on_change: impl Fn() + Send + Sync + 'static) -> anyhow::Result<DirWatch> {
        watch_dir(dir, debounce, on_change)
    }
    // (crate::inotify::watch turns a shown name back into the real one)
    pub fn watch_dir_changes(dir: &Path, debounce: Duration, on_change: impl Fn(Changes) + Send + Sync + 'static) -> anyhow::Result<DirWatch> {
        Ok(DirWatch(crate::inotify::watch(dir, debounce, move |b| on_change(Changes { names: b.names, rescan: b.rescan }))?))
    }
}

pub mod wide {
    use std::ffi::OsStr;
    use std::path::Path;

    pub fn wide<S: AsRef<OsStr>>(s: S) -> Vec<u16> {
        s.as_ref().to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect()
    }
    pub fn from_wide(buf: &[u16]) -> String {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    }
    pub fn long_path(p: &Path) -> Vec<u16> { wide(p) }
    pub fn shell_name<S: AsRef<OsStr>>(s: S) -> Vec<u16> { wide(s) }
}

pub mod window {
    pub fn set_topmost(_hwnd: isize, _on: bool) -> anyhow::Result<()> { Ok(()) }
    pub fn is_topmost(_hwnd: isize) -> bool { false }
    pub fn app_in_front() -> bool { true }
    pub fn rect(_hwnd: isize) -> Option<([i32; 4], bool)> { None }
    pub fn place(_hwnd: isize, _r: [i32; 4]) {}
    pub fn place_quietly(_hwnd: isize, _r: [i32; 4]) {}
    pub fn other_window_at_cursor(_own: isize) -> bool { false }
    pub fn root_window_at(_own: isize, _x: i32, _y: i32) -> Option<(isize, (i32, i32))> { None }
    pub fn is_minimized(_hwnd: isize) -> bool { false }
    pub fn maximize(_hwnd: isize) {}
    pub fn set_min_size(_hwnd: isize, _size: Option<(u16, u16)>) {}
    pub fn set_app_id(_id: &str) {}
    pub fn set_rounded_no_border(_hwnd: isize) {}
    pub fn set_border_color(_hwnd: isize, _colorref: u32) {}
    pub fn set_dark_mode(_hwnd: isize, _dark: bool) {}
    pub fn set_system_corners(_hwnd: isize) {}
    pub fn set_small_corners(_hwnd: isize) {}
    pub fn set_round_corners(_hwnd: isize) {}
    pub fn set_owner(_hwnd: isize, _owner: isize) {}
    pub fn raise_above_owner(_hwnd: isize) {}
    pub fn owner_chain_topmost(_hwnd: isize) -> bool { false }
    pub fn enable(_hwnd: isize) {}
    /// (the window that has the foreground now, whether it was taken): nothing is taken on Linux.
    pub fn hand_foreground(owner: isize) -> (isize, bool) { (owner, false) }
    pub fn bring_to_front(_hwnd: isize) {}
    pub fn bring_to_front_quietly(_hwnd: isize) {}
    pub fn is_foreground(_hwnd: isize) -> bool { true }
    pub fn screen_color(_hwnd: isize, _x: i32, _y0: i32, _y1: i32) -> Option<[u8; 3]> { None }
    pub fn describe(_hwnd: isize) -> String { String::new() }
    pub fn owner_of(_hwnd: isize) -> isize { 0 }
    pub fn is_above(_a: isize, _b: isize) -> Option<bool> { None }
    pub fn exists(_hwnd: isize) -> bool { false }
    pub fn foreground() -> isize { 0 }
    pub fn set_cloaked(_hwnd: isize, _cloaked: bool) {}
    pub fn set_click_through(_hwnd: isize) {}
    pub fn rect_of(_hwnd: isize) -> Option<[i32; 4]> { None }
    pub fn look_active(_hwnd: isize) {}
    pub fn reveal_workspace(_hwnd: isize) {}
    pub fn scale_at_screen(_x: i32, _y: i32) -> f32 { 1.0 }
    pub fn raise_no_activate(_hwnd: isize) {}
    pub fn root_window_at_screen_excluding(_x: i32, _y: i32, _skip: isize) -> isize { 0 }
}

#[cfg(test)]
mod rename_tests {
    use super::fileops;
    use std::path::PathBuf;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rf-linux-rename-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn rename_file_spaces_accents_case_extension_and_undo() {
        let d = scratch("cases");
        let orig = d.join("nota.txt");
        std::fs::write(&orig, b"contenido").unwrap();

        // Plain rename with spaces and accents
        assert!(fileops::rename(&orig, "Mi archivo áéíóú ñ.txt").unwrap());
        let accented = d.join("Mi archivo áéíóú ñ.txt");
        assert!(!orig.exists());
        assert_eq!(std::fs::read(&accented).unwrap(), b"contenido");

        // Extension-only change
        assert!(fileops::rename(&accented, "Mi archivo áéíóú ñ.md").unwrap());
        let md = d.join("Mi archivo áéíóú ñ.md");
        assert!(!accented.exists());
        assert_eq!(std::fs::read(&md).unwrap(), b"contenido");

        // Case-only change
        assert!(fileops::rename(&md, "MI ARCHIVO ÁÉÍÓÚ Ñ.MD").unwrap());
        let upper = d.join("MI ARCHIVO ÁÉÍÓÚ Ñ.MD");
        assert!(!md.exists());
        assert_eq!(std::fs::read(&upper).unwrap(), b"contenido");

        // Undo back to original name (same path as Ctrl+Z in undo.rs)
        assert!(fileops::rename(&upper, "nota.txt").unwrap());
        assert!(!upper.exists());
        assert_eq!(std::fs::read(&orig).unwrap(), b"contenido");

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn rename_folder_preserves_contents() {
        let d = scratch("dir");
        let old_dir = d.join("carpeta vieja");
        std::fs::create_dir(&old_dir).unwrap();
        std::fs::write(old_dir.join("dentro.txt"), b"ok").unwrap();

        assert!(fileops::rename(&old_dir, "carpeta nueva").unwrap());
        let new_dir = d.join("carpeta nueva");
        assert!(!old_dir.exists());
        assert!(new_dir.is_dir());
        assert_eq!(std::fs::read(new_dir.join("dentro.txt")).unwrap(), b"ok");

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn rename_refuses_existing_target_and_invalid_names() {
        let d = scratch("errors");
        let a = d.join("a.txt");
        let b = d.join("b.txt");
        let broken = d.join("roto");
        std::fs::write(&a, b"A").unwrap();
        std::fs::write(&b, b"B").unwrap();
        std::os::unix::fs::symlink(d.join("no-existe"), &broken).unwrap();

        assert!(fileops::rename(&a, "b.txt").is_err());
        assert_eq!(std::fs::read(&a).unwrap(), b"A");
        assert_eq!(std::fs::read(&b).unwrap(), b"B");

        // On case-sensitive filesystems, renaming "a.txt" onto an existing "A.txt" must fail without overwriting.
        let upper_a = d.join("A.txt");
        if std::fs::OpenOptions::new().write(true).create_new(true).open(&upper_a).is_ok() {
            std::fs::write(&upper_a, b"UPPER").unwrap();
            assert!(fileops::rename(&a, "A.txt").is_err());
            assert_eq!(std::fs::read(&a).unwrap(), b"A");
            assert_eq!(std::fs::read(&upper_a).unwrap(), b"UPPER");
        }

        assert!(fileops::rename(&a, "roto").is_err());
        assert_eq!(std::fs::read(&a).unwrap(), b"A");

        for bad in ["", ".", "..", "sub/name.txt", "a\0b"] {
            assert!(fileops::rename(&a, bad).is_err(), "should reject {bad:?}");
        }
        assert_eq!(std::fs::read(&a).unwrap(), b"A");

        let _ = std::fs::remove_dir_all(&d);
    }
}

/// Names that are not UTF-8 and listings with unreadable entries (audit findings 7 and 8).
#[cfg(test)]
mod odd_name_tests {
    use super::fileops::{new_folder, new_text_file, unique_name};
    use super::foldersize::folder_size;
    use super::{fileops, listing, tree_watch};
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rf-odd-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v = Vec::new();
        listing::list_dir(dir, 64, &|| false, &mut |b| v.extend(b.into_iter().map(|e| e.name.to_string()))).unwrap();
        v.sort();
        v
    }

    #[test]
    fn shown_names_are_distinct_and_reversible() {
        assert_eq!(listing::display_name(OsStr::from_bytes(b"caf\xe9.txt")), "caf\\xE9.txt");
        assert_eq!(listing::display_name(OsStr::from_bytes(b"\xff\xfe")), "\\xFF\\xFE");
        assert_eq!(listing::display_name(OsStr::new("café")), "café");
        assert_eq!(listing::unescape("caf\\xE9.txt").unwrap().as_bytes(), b"caf\xe9.txt");
        assert!(listing::unescape("plain").is_none());
        assert!(listing::unescape("\\x+F").is_none());
    }

    #[test]
    fn a_literal_escape_beside_a_bad_byte_stays_distinct_and_reachable() {
        // `a\x41` (the text) + byte 0xFF was shown `a\x41\xFF`, decoded to `aA` + 0xFF, and was
        // reachable by no name; now its backslash shows as \x5C
        let d = scratch("collide");
        let lit = OsStr::from_bytes(b"a\\x41\xff");
        let dec = OsStr::from_bytes(b"aA\xff");
        std::fs::write(d.join(lit), b"lit").unwrap();
        std::fs::write(d.join(dec), b"dec").unwrap();
        let (sl, sd) = (listing::display_name(lit), listing::display_name(dec));
        assert_eq!(sl, "a\\x5Cx41\\xFF");
        assert_eq!(sd, "aA\\xFF");
        assert_eq!(std::fs::read(listing::resolve(&d.join(&sl))).unwrap(), b"lit");
        assert_eq!(std::fs::read(listing::resolve(&d.join(&sd))).unwrap(), b"dec");
        // the case left: a UTF-8 name with the text `\xFF` and the name with the byte; the literal wins
        std::fs::write(d.join("b\\xFF"), b"utf8").unwrap();
        std::fs::write(d.join(OsStr::from_bytes(b"b\xff")), b"byte").unwrap();
        assert_eq!(std::fs::read(listing::resolve(&d.join("b\\xFF"))).unwrap(), b"utf8");
        // a decoded component never climbs out nor splits
        std::fs::create_dir(d.join("sub")).unwrap();
        assert_eq!(listing::resolve(&d.join("sub").join("\\x2E\\x2E")), d.join("sub").join("\\x2E\\x2E"));
        std::fs::create_dir_all(d.join("x/y")).unwrap();
        assert_eq!(listing::resolve(&d.join("x\\x2Fy")), d.join("x\\x2Fy"));
        // rename: a UTF-8 name's new name is taken as typed; a decoded `..` is refused
        std::fs::write(d.join("plain.txt"), b"p").unwrap();
        assert!(fileops::rename(&d.join("plain.txt"), "regex\\x41.txt").unwrap());
        assert!(std::fs::symlink_metadata(d.join("regex\\x41.txt")).is_ok());
        assert!(fileops::rename(&d.join(&sd), "\\x2E\\x2E").is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_vanished_utf8_name_with_escape_text_never_reaches_another_file() {
        // M1: the UTF-8 file `a\x41` (the text) was shown, then deleted by another program; acting on
        // the stale entry decoded it to `aA`, which exists, and deleted, moved or stat'ed that one
        let d = scratch("vanished");
        std::fs::write(d.join("aA"), b"keep").unwrap();
        let stale = d.join("a\\x41");
        assert_eq!(listing::resolve(&stale), stale);
        assert!(listing::stat_entry(&d, "a\\x41").map(|e| e.is_none()).unwrap_or(true));
        let out = d.join("out");
        std::fs::create_dir(&out).unwrap();
        let _ = fileops::transfer(fileops::Transfer::Copy, &[stale.clone()], &out);
        assert!(std::fs::symlink_metadata(out.join("aA")).is_err(), "copied the other file");
        let _ = fileops::transfer(fileops::Transfer::Move, &[stale.clone()], &out);
        let _ = fileops::delete(&[stale.clone()], true);
        assert_eq!(std::fs::read(d.join("aA")).unwrap(), b"keep", "the other file is untouched");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn list_stat_rename_delete_copy_with_names_that_are_not_utf8() {
        let d = scratch("names");
        let ff = OsStr::from_bytes(b"\xff\xfe");
        let latin = OsStr::from_bytes(b"caf\xe9.txt");
        let latin2 = OsStr::from_bytes(b"caf\xe8.txt"); // lossily both were "caf\u{FFFD}.txt"
        std::fs::write(d.join(ff), b"ff").unwrap();
        std::fs::write(d.join(latin), b"e9").unwrap();
        std::fs::write(d.join(latin2), b"e8").unwrap();
        std::fs::create_dir(d.join(OsStr::from_bytes(b"dir\xff"))).unwrap();
        std::fs::write(d.join(OsStr::from_bytes(b"dir\xff/inner.txt")), b"in").unwrap();

        let shown = names(&d);
        assert_eq!(shown, vec!["\\xFF\\xFE", "caf\\xE8.txt", "caf\\xE9.txt", "dir\\xFF"]);

        // stat from the shown name finds the real file
        assert_eq!(listing::stat_entry(&d, "caf\\xE9.txt").unwrap().unwrap().size, 2);
        // a folder entered by its shown name lists
        assert_eq!(names(&d.join("dir\\xFF")), vec!["inner.txt"]);

        // copy: the copy keeps the real bytes
        let out = d.join("out");
        std::fs::create_dir(&out).unwrap();
        assert!(fileops::transfer(fileops::Transfer::Copy, &[d.join("caf\\xE9.txt")], &out).unwrap());
        assert_eq!(std::fs::read(out.join(latin)).unwrap(), b"e9");

        // rename keeps the other bytes of the shown form
        assert!(fileops::rename(&d.join("caf\\xE9.txt"), "caf\\xE9 2.txt").unwrap());
        assert_eq!(std::fs::read(d.join(OsStr::from_bytes(b"caf\xe9 2.txt"))).unwrap(), b"e9");
        assert_eq!(std::fs::read(d.join(latin2)).unwrap(), b"e8", "the other name is untouched");
        // an escape cannot smuggle a slash in
        assert!(fileops::rename(&d.join("\\xFF\\xFE"), "x\\x2Fy").is_err());

        // delete the shown name: only that file goes
        assert!(fileops::delete(&[d.join("\\xFF\\xFE")], true).unwrap());
        assert!(std::fs::symlink_metadata(d.join(ff)).is_err());
        assert!(std::fs::symlink_metadata(d.join(latin2)).is_ok());

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn every_path_taking_call_finds_a_folder_by_its_shown_name() {
        // these got the shown `\xNN` name and failed (ENOENT) or handed it to other programs
        let d = scratch("real-paths");
        let real = d.join(OsStr::from_bytes(b"dir\xff"));
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("a.txt"), b"abc").unwrap();
        let shown = d.join("dir\\xFF");
        assert!(std::fs::symlink_metadata(&shown).is_err(), "the shown name itself is not on disk");

        // watching
        let _w = crate::inotify::watch(&shown, std::time::Duration::from_millis(50), |_| {}).expect("watch by shown name");
        let _t = tree_watch::watch_tree(&shown, std::time::Duration::from_millis(50), |_| {}).expect("tree watch by shown name");
        // new folder, new file, a free name: made inside the real folder
        let nf = new_folder(&shown, "n").unwrap();
        assert_eq!(nf.parent().unwrap(), real.as_path());
        let nt = new_text_file(&shown, "t.txt").unwrap();
        assert!(std::fs::symlink_metadata(real.join("t.txt")).is_ok(), "{nt:?}");
        assert_eq!(unique_name(&shown, "a", "txt"), real.join("a (2).txt"));
        // size of the folder
        let size = folder_size(&shown, &|| false, &mut |_| {}).expect("folder size by shown name");
        assert!(size.bytes >= 3, "{size:?}");
        // a thumbnail decodes the real file
        image::RgbaImage::new(2, 2).save(real.join("p.png")).unwrap();
        assert!(crate::thumbnails::open_oriented(&shown.join("p.png")).is_ok());
        // clipboard, drag and "open with" get the real bytes, percent-encoded in the URI
        let rp = listing::real_paths(&[shown.join("a.txt")]);
        assert_eq!(rp, vec![real.join("a.txt")]);
        assert!(crate::uris::uri(&rp[0]).ends_with("/dir%FF/a.txt"), "{}", crate::uris::uri(&rp[0]));
        // a URL is not a path: it comes back unchanged
        assert_eq!(listing::resolve(Path::new("https://x/a\\x41")), PathBuf::from("https://x/a\\x41"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn entries_without_metadata_are_listed_not_dropped() {
        if unsafe { libc::geteuid() } == 0 {
            return; // root reads anything
        }
        use std::os::unix::fs::PermissionsExt;
        let d = scratch("nometa");
        let locked = d.join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::write(locked.join("one"), b"1").unwrap();
        std::fs::create_dir(locked.join("sub")).unwrap();
        // read without search: the names can be read, the stat of each fails
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o444)).unwrap();
        let mut got = Vec::new();
        let r = listing::list_dir(&locked, 64, &|| false, &mut |b| got.extend(b));
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(r.unwrap(), 2);
        // and the person is told, not only the log
        let notes = crate::notices::take_for(&locked);
        assert!(notes.iter().any(|n| n.contains("rf-odd-nometa") && n.contains("2 shown without size")), "{notes:?}");
        got.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(got[0].name.as_ref(), "one");
        assert_eq!(got[1].name.as_ref(), "sub");
        assert!(got[1].is_dir());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_note_of_a_drive_mounted_on_opening_waits_under_the_folder_opened() {
        // L4: the listing of a drive mounted when opened told its note under the mount point, and
        // the view asked for it under the folder it opened: it stayed in the queue for ever
        let (at, asked) = (Path::new("/run/media/u/rf-rekey-at"), Path::new("/rf-rekey-asked"));
        crate::notices::push(at, "n".into());
        crate::notices::rekey(at, asked);
        assert!(crate::notices::take_for(at).is_empty());
        assert_eq!(crate::notices::take_for(asked), vec!["n".to_string()]);
    }
}
