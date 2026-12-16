#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod doc;
mod editor;
mod search;
mod split;
mod tools;
mod update;
mod updater;

use editor::{Editor, PaneView, Theme, View};
use eframe::egui::{self, Align2, Color32, FontFamily, FontId, Frame, Key, Modifiers, Rect, RichText, Sense, TextEdit, Vec2, pos2, vec2};
use eframe::egui_wgpu;
use search::{Query, Search, Target};
use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

const THEMES: &[(&str, &str, &str)] = &[
    ("Sharingan", "#0c0404", "#f0dada"),
    ("Midnight", "#1b1d23", "#d7dae0"),
    ("Paper", "#f7f4ec", "#2b2a27"),
    ("Nord", "#2e3440", "#d8dee9"),
    ("Dracula", "#282a36", "#f8f8f2"),
    ("Solar", "#002b36", "#93a1a1"),
    ("Matrix", "#050805", "#3cff6b"),
    ("Amber", "#120c02", "#ffb000"),
    ("Rose", "#1f1418", "#f5c2d0"),
];
const LAYOUTS: &[(&str, usize)] = &[("Single", 1), ("Two side by side", 2), ("Three side by side", 3), ("Grid of four", 4)];
const RECENT_MAX: usize = 12;
/// Off only in the headless UI test: no native dialogs, no Explorer, no real clipboard.
static DIALOGS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub(crate) fn dialogs() -> bool {
    DIALOGS.load(Ordering::Relaxed)
}

/// Itachi's Mangekyou Sharingan, rendered from assets/logo/itachi.svg by build.rs (128x128 RGBA).
const LOGO: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/logo_128.rgba"));

/// A preset theme. Sharingan (the default) gets crimson accents; the others derive everything
/// from their background and text colours.
fn preset(i: usize) -> Theme {
    let t = Theme::from_pair(Color32::from_hex(THEMES[i].1).unwrap(), Color32::from_hex(THEMES[i].2).unwrap());
    if THEMES[i].0 != "Sharingan" {
        return t;
    }
    let red = |hex: &str, a: u8| {
        let c = Color32::from_hex(hex).unwrap();
        Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
    };
    Theme {
        cursor: red("#ff2b2b", 255),
        selection: red("#c30000", 110),
        line: red("#ff1a1a", 14),
        numbers: red("#a04848", 255),
        matches: red("#ff3b3b", 200),
        bars: red("#170505", 255),
        ..t
    }
}

struct Settings {
    font: String,
    font_path: String,
    size: f32,
    t: Theme,
    gutter: bool,
    spacing: f32,
    wrap: bool,
    whitespace: bool,
    recent: Vec<String>,
    custom: [u32; 16],
}

impl Settings {
    fn path() -> PathBuf {
        // Portable: settings live next to the exe.
        std::env::current_exe().unwrap_or_default().with_file_name("te.cfg")
    }

    fn default() -> Settings {
        Settings {
            font: "Built-in mono".into(),
            font_path: String::new(),
            size: 15.0,
            t: preset(0),
            gutter: true,
            spacing: 1.25,
            wrap: false,
            whitespace: false,
            recent: Vec::new(),
            custom: [0xFFFFFF; 16],
        }
    }

    fn load() -> Settings {
        let mut s = Settings::default();
        s.apply(&std::fs::read_to_string(Self::path()).unwrap_or_default());
        s
    }

    /// Applies `key=value` lines (te.cfg or a saved profile). Colours missing from older files
    /// are derived from the background and text colours.
    fn apply(&mut self, text: &str) {
        let (mut colors, mut recent) = (HashMap::new(), Vec::new());
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            match k {
                "font" => self.font = v.into(),
                "font_path" => self.font_path = v.into(),
                // Profiles are shared files: a size of 100000 would build a giant font atlas, and
                // a spacing of 0 makes every line 0 points tall. Keep the sliders' ranges.
                "size" => self.size = in_range(v, 6.0, 96.0).unwrap_or(self.size),
                "gutter" => self.gutter = v == "1",
                "wrap" => self.wrap = v == "1",
                "whitespace" => self.whitespace = v == "1",
                "spacing" => self.spacing = in_range(v, 1.0, 2.5).unwrap_or(self.spacing),
                "recent" if recent.len() < RECENT_MAX => recent.push(v.to_string()),
                "custom" => {
                    for (slot, hex) in self.custom.iter_mut().zip(v.split(',')) {
                        *slot = u32::from_str_radix(hex, 16).unwrap_or(*slot);
                    }
                }
                k => {
                    if let Ok(c) = Color32::from_hex(v) {
                        colors.insert(k.to_string(), c);
                    }
                }
            }
        }
        if colors.contains_key("bg") || colors.contains_key("fg") {
            self.t = Theme::from_pair(*colors.get("bg").unwrap_or(&self.t.bg), *colors.get("fg").unwrap_or(&self.t.fg));
        }
        for (_, key, c) in self.t.slots() {
            if let Some(v) = colors.get(key) {
                *c = *v;
            }
        }
        if !recent.is_empty() {
            self.recent = recent;
        }
    }

    /// Everything a profile holds: font, sizes and every colour (not the recent-files list).
    fn style(&self) -> String {
        let mut out = format!(
            "font={}\nfont_path={}\nsize={}\ngutter={}\nspacing={}\nwrap={}\nwhitespace={}\n",
            self.font, self.font_path, self.size, self.gutter as u8, self.spacing, self.wrap as u8, self.whitespace as u8
        );
        let mut t = self.t;
        for (_, key, c) in t.slots() {
            out += &format!("{key}={}\n", c.to_hex());
        }
        out
    }

    fn serialize(&self) -> String {
        let mut out = self.style();
        out += &format!("custom={}\n", self.custom.map(|c| format!("{c:06x}")).join(","));
        for r in &self.recent {
            out += &format!("recent={r}\n");
        }
        out
    }
}

/// Only the first te window keeps the session (two would delete each other's unsaved-tab text);
/// it holds `session\lock` open, unshared, until it exits. Windows opened meanwhile (a file
/// double-clicked in Explorer) leave the session alone. None: another window owns it, or the
/// folder can't be written (te then asks about unsaved new tabs on close, as before).
fn lock_session(dir: &Path) -> Option<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::create_dir_all(dir).ok()?;
    std::fs::OpenOptions::new().write(true).create(true).truncate(false).share_mode(0).open(dir.join("lock")).ok()
}

/// Writes the session: each new tab's text, then the tab list, then removes text files of tabs
/// closed or saved since. Each file is written beside its old copy and then swapped in, so a
/// crash mid-write never leaves a half-written one.
fn write_session(dir: &Path, files: &[(String, doc::Doc)], json: &str, keep: &[String]) -> std::io::Result<()> {
    let write = |name: &str, f: &dyn Fn(&Path) -> std::io::Result<()>| {
        let tmp = dir.join(format!("{name}.tmp"));
        f(&tmp).and_then(|()| std::fs::rename(&tmp, dir.join(name)))
    };
    std::fs::create_dir_all(dir)?;
    for (name, doc) in files {
        write(name, &|p| doc.write_to(p))?;
    }
    write("tabs.json", &|p| std::fs::write(p, json))?;
    for f in std::fs::read_dir(dir)?.flatten() {
        let n = f.file_name().to_string_lossy().into_owned();
        if n.ends_with(".txt") && !keep.contains(&n) {
            let _ = std::fs::remove_file(f.path());
        }
    }
    Ok(())
}

/// `v` as a number clamped to `lo..=hi`; None if it isn't a finite number.
fn in_range(v: &str, lo: f32, hi: f32) -> Option<f32> {
    v.trim().parse::<f32>().ok().filter(|x| x.is_finite()).map(|x| x.clamp(lo, hi))
}

/// Saved appearance profiles, one `<name>.cfg` each, next to the exe.
fn profiles_dir() -> PathBuf {
    std::env::current_exe().unwrap_or_default().with_file_name("profiles")
}

fn list_profiles() -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(profiles_dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_string_lossy().strip_suffix(".cfg").map(String::from))
        .collect();
    v.sort_by_key(|n| n.to_lowercase());
    v
}

/// The standard Windows colour dialog, fully open. Keeps `current`'s transparency; `custom` holds
/// the dialog's 16 custom colours (remembered in te.cfg).
fn pick_color(current: Color32, custom: &mut [u32; 16]) -> Option<Color32> {
    #[repr(C)]
    struct ChooseColor {
        size: u32,
        owner: isize,
        instance: isize,
        result: u32,
        custom: *mut u32,
        flags: u32,
        data: isize,
        hook: usize,
        template: *const u16,
    }
    #[link(name = "comdlg32")]
    unsafe extern "system" {
        fn ChooseColorW(cc: *mut ChooseColor) -> i32;
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetActiveWindow() -> isize;
    }
    let [r, g, b, a] = current.to_srgba_unmultiplied();
    let mut cc = ChooseColor {
        size: std::mem::size_of::<ChooseColor>() as u32,
        // SAFETY: plain Win32 call with no arguments.
        owner: unsafe { GetActiveWindow() },
        instance: 0,
        result: r as u32 | (g as u32) << 8 | (b as u32) << 16,
        custom: custom.as_mut_ptr(),
        flags: 0x1 | 0x2, // CC_RGBINIT | CC_FULLOPEN
        data: 0,
        hook: 0,
        template: std::ptr::null(),
    };
    // SAFETY: `cc` is a valid CHOOSECOLORW and `custom` (16 COLORREFs) outlives the call.
    if unsafe { ChooseColorW(&mut cc) } == 0 {
        return None;
    }
    let c = cc.result;
    Some(Color32::from_rgba_unmultiplied(c as u8, (c >> 8) as u8, (c >> 16) as u8, a))
}

/// Where the mouse is in this window right now, asked of Windows directly: winit reports
/// dropped files without a position, and the pointer isn't tracked during a drag.
fn os_cursor(ctx: &egui::Context) -> Option<egui::Pos2> {
    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetCursorPos(p: *mut Point) -> i32;
    }
    let mut p = Point { x: 0, y: 0 };
    // SAFETY: GetCursorPos only writes the POINT we pass.
    if unsafe { GetCursorPos(&mut p) } == 0 {
        return None;
    }
    let (rect, ppp) = ctx.input(|i| (i.viewport().inner_rect, i.viewport().native_pixels_per_point.unwrap_or(1.0)));
    Some(pos2(p.x as f32 / ppp, p.y as f32 / ppp) - rect?.min.to_vec2())
}

/// Fonts compiled into the exe (all SIL OFL / Apache, licenses in assets/fonts): (group, name, bytes).
macro_rules! bundled {
    ($($group:literal $name:literal $file:literal),* $(,)?) => {
        &[$(($group, $name, include_bytes!(concat!("../assets/fonts/", $file)))),*]
    };
}
const BUNDLED: &[(&str, &str, &[u8])] = bundled![
    "Game & pixel" "Press Start 2P" "PressStart2P-Regular.ttf",
    "Game & pixel" "VT323" "VT323-Regular.ttf",
    "Game & pixel" "Silkscreen" "Silkscreen-Regular.ttf",
    "Game & pixel" "Pixelify Sans" "PixelifySans-VF.ttf",
    "Game & pixel" "Jersey 10" "Jersey10-Regular.ttf",
    "Sci-fi" "Orbitron" "Orbitron-VF.ttf",
    "Sci-fi" "Audiowide" "Audiowide-Regular.ttf",
    "Sci-fi" "Share Tech Mono" "ShareTechMono-Regular.ttf",
    "Sci-fi" "Major Mono Display" "MajorMonoDisplay-Regular.ttf",
    "Sci-fi" "Michroma" "Michroma-Regular.ttf",
    "Display" "Bungee" "Bungee-Regular.ttf",
    "Display" "Monoton" "Monoton-Regular.ttf",
    "Display" "Black Ops One" "BlackOpsOne-Regular.ttf",
    "Display" "Rubik Glitch" "RubikGlitch-Regular.ttf",
    "Display" "Creepster" "Creepster-Regular.ttf",
    "Display" "Bangers" "Bangers-Regular.ttf",
    "Typewriter & hand" "Special Elite" "SpecialElite-Regular.ttf",
    "Typewriter & hand" "Courier Prime" "CourierPrime-Regular.ttf",
    "Typewriter & hand" "Caveat" "Caveat-VF.ttf",
    "Coding" "JetBrains Mono" "JetBrainsMono-VF.ttf",
    "Coding" "Fira Code" "FiraCode-VF.ttf",
    "Coding" "IBM Plex Mono" "IBMPlexMono-Regular.ttf",
    "Coding" "Space Mono" "SpaceMono-Regular.ttf",
    "Coding" "Victor Mono" "VictorMono-VF.ttf",
];

/// Drop any .ttf/.otf/.ttc in here and it shows up in the picker.
fn user_fonts_dir() -> PathBuf {
    std::env::current_exe().unwrap_or_default().with_file_name("fonts")
}

fn is_font_file(name: &str) -> bool {
    let lower = name.to_lowercase();
    [".ttf", ".otf", ".ttc"].iter().any(|e| lower.ends_with(e))
}

/// Every font the picker offers: (group, display name, source). Source is "bundled:<name>",
/// a file path, or "" for egui's built-in mono.
fn all_fonts() -> Vec<(&'static str, String, String)> {
    let mut out = vec![("Built-in", "Built-in mono".to_string(), String::new())];
    out.extend(BUNDLED.iter().map(|(g, n, _)| (*g, n.to_string(), format!("bundled:{n}"))));
    let mut mine: Vec<_> = std::fs::read_dir(user_fonts_dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| is_font_file(&e.file_name().to_string_lossy()))
        .map(|e| {
            let p = e.path();
            let name = p.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            ("Your fonts", name, p.to_string_lossy().into_owned())
        })
        .collect();
    mine.sort();
    out.extend(mine);
    out.extend(system_fonts().into_iter().map(|(n, p)| ("Installed", n, p)));
    out
}

/// Installed fonts from the Windows registry: (display name, file path).
fn system_fonts() -> Vec<(String, String)> {
    use std::os::windows::process::CommandExt;
    let fonts_dir = Path::new(&std::env::var("WINDIR").unwrap_or("C:\\Windows".into())).join("Fonts");
    let mut out = Vec::new();
    for key in ["HKLM", "HKCU"] {
        let key = format!(r"{key}\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Fonts");
        let Ok(o) = std::process::Command::new("reg")
            .args(["query", &key])
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .output()
        else {
            continue;
        };
        for line in String::from_utf8_lossy(&o.stdout).lines() {
            let Some((name, file)) = line.trim().split_once("    REG_SZ    ") else { continue };
            if is_font_file(file) {
                let name = name.trim_end_matches(" (TrueType)").trim_end_matches(" (OpenType)");
                out.push((name.to_string(), fonts_dir.join(file.trim()).to_string_lossy().into_owned()));
            }
        }
    }
    out.sort();
    out.dedup_by(|a, b| a.0 == b.0);
    out
}

/// The editor always draws with the "user" family: the chosen font first, built-ins as fallback.
/// Each bundled font also gets its own family so the picker can show names in their own face.
/// Returns false if the font file couldn't be used (built-in mono is used instead).
fn apply_font(ctx: &egui::Context, path: &str) -> bool {
    let mut defs = egui::FontDefinitions::default();
    let mut family = defs.families[&FontFamily::Monospace].clone();
    for (_, name, bytes) in BUNDLED {
        defs.font_data.insert(name.to_string(), Arc::new(egui::FontData::from_static(bytes)));
        defs.families.insert(FontFamily::Name((*name).into()), [vec![name.to_string()], family.clone()].concat());
    }
    if let Some(name) = path.strip_prefix("bundled:") {
        family.insert(0, name.into());
    } else if let Ok(bytes) = std::fs::read(path)
        // egui panics on fonts it cannot parse, so check with the same parser first.
        && skrifa::FontRef::from_index(&bytes, 0).is_ok()
    {
        defs.font_data.insert("user".into(), Arc::new(egui::FontData::from_owned(bytes)));
        family.insert(0, "user".into());
    }
    let ok = path.is_empty() || family.len() > defs.families[&FontFamily::Monospace].len();
    defs.families.insert(FontFamily::Name("user".into()), family);
    ctx.set_fonts(defs);
    ok
}

fn human_size(n: usize) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut f = n as f64;
    let mut u = 0;
    while f >= 1024.0 && u < units.len() - 1 {
        f /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{n} B") } else { format!("{f:.2} {}", units[u]) }
}

/// A menu entry with its shortcut shown on the right.
fn item(ui: &mut egui::Ui, label: &str, keys: &str) -> bool {
    ui.add(egui::Button::new(label).shortcut_text(keys)).clicked()
}

/// Where the dividers sit, as fractions of the editor area: column edges (n-1 of them; the grid
/// uses one), and the grid's row edge.
fn equal_splits(n: usize) -> Vec<f32> {
    if n == 4 { vec![0.5] } else { (1..n).map(|i| i as f32 / n as f32).collect() }
}

/// Splits `r` into `n` panes: side by side for 2–3, a 2×2 grid for 4.
fn pane_rects(r: Rect, n: usize, xs: &[f32], y: f32) -> Vec<Rect> {
    let x = |f: f32| r.left() + r.width() * f;
    if n == 4 {
        let c = pos2(x(xs[0]), r.top() + r.height() * y);
        return vec![
            Rect::from_min_max(r.min, c),
            Rect::from_min_max(pos2(c.x, r.top()), pos2(r.right(), c.y)),
            Rect::from_min_max(pos2(r.left(), c.y), pos2(c.x, r.bottom())),
            Rect::from_min_max(c, r.max),
        ];
    }
    let mut edges = vec![r.left()];
    edges.extend(xs.iter().take(n - 1).map(|&f| x(f)));
    edges.push(r.right());
    edges.windows(2).map(|w| Rect::from_min_max(pos2(w[0], r.top()), pos2(w[1], r.bottom()))).collect()
}

fn pane_name(n: usize, p: usize) -> &'static str {
    match n {
        2 => ["Left pane", "Right pane"][p],
        3 => ["Left pane", "Middle pane", "Right pane"][p],
        4 => ["Top-left pane", "Top-right pane", "Bottom-left pane", "Bottom-right pane"][p],
        _ => "This pane",
    }
}

type SessionJob = (std::thread::JoinHandle<std::io::Result<()>>, String, Vec<(u64, u64)>);

#[derive(PartialEq, Clone, Copy)]
enum Scope {
    File,
    Tabs,
    Folder,
}

struct App {
    tabs: Vec<Editor>,
    next_id: u64,
    /// Which tab each pane shows (1–4 panes); `active` is the pane that gets the keyboard.
    panes: Vec<usize>,
    active: usize,
    /// Scroll position of each (pane, tab id), so panes scroll independently, even on one file.
    views: HashMap<(usize, u64), PaneView>,
    splits: Vec<f32>,
    split_y: f32,
    folder: Option<PathBuf>,
    tree_open: bool,
    dir_cache: HashMap<PathBuf, Vec<(String, PathBuf, bool)>>,
    query: Query,
    highlight: Option<(Query, regex::bytes::Regex)>,
    find_open: bool,
    replace_open: bool,
    replace: String,
    focus_find: bool,
    scope: Scope,
    goto: Option<String>,
    search: Option<Search>,
    results_open: bool,
    settings_open: bool,
    split_open: bool,
    split_size: f64,
    split_unit: usize,
    split_lines: bool,
    split_dir: Option<PathBuf>,
    split_job: Option<split::Job>,
    /// Last finished split: how many files, and where (for the "Open folder" button).
    split_done: Option<(usize, PathBuf)>,
    /// Help > Check for updates: the running check / download, if any.
    updater: Option<updater::Updater>,
    update_open: bool,
    fonts: Vec<(&'static str, String, String)>,
    font_filter: String,
    s: Settings,
    saved_cfg: String,
    visuals_for: Option<Theme>,
    /// Last frame's pane rectangles, to find which pane a file was dropped on.
    pane_rects: Vec<Rect>,
    look_tab: usize,
    disk_checked: std::time::Instant,
    /// Each split pane's own quick search text, and the regex last built from it.
    pane_find: Vec<String>,
    pane_re: Vec<(String, Option<regex::bytes::Regex>)>,
    profiles: Option<Vec<String>>,
    profile_name: String,
    status: String,
    title: String,
    logo: egui::TextureHandle,
    /// Where the open tabs are remembered (session\ next to te.exe); None in tests.
    session: Option<PathBuf>,
    session_saved: String,
    session_at: std::time::Instant,
    /// Edit count of each new tab's text as last written to the session folder.
    backed_up: HashMap<u64, u64>,
    /// A session write in progress: its thread, the tab list it writes, and (tab id, edit count)
    /// of each text it backs up.
    session_job: Option<SessionJob>,
    /// Held open while this window owns the session folder.
    _session_lock: Option<std::fs::File>,
    /// The tab being renamed: its id, the name typed so far, and whether to focus the box.
    renaming: Option<(u64, String, bool)>,
}

impl App {
    fn new(cc: &eframe::CreationContext) -> App {
        updater::clean_up_after_update();
        let mut app = App::with_ctx(&cc.egui_ctx);
        let dir = std::env::current_exe().unwrap_or_default().with_file_name("session");
        if let Some(lock) = lock_session(&dir) {
            app._session_lock = Some(lock);
            app.session = Some(dir);
            app.restore_session();
        }
        for p in std::env::args_os().skip(1) {
            let p = PathBuf::from(p);
            if p.is_dir() { app.set_folder(p) } else { app.open_path(p) }
        }
        app
    }

    fn with_ctx(ctx: &egui::Context) -> App {
        let s = Settings::load();
        apply_font(ctx, &s.font_path);
        ctx.options_mut(|o| o.zoom_with_keyboard = false);
        let logo = ctx.load_texture(
            "logo",
            egui::ColorImage::from_rgba_unmultiplied([128, 128], LOGO),
            egui::TextureOptions { mipmap_mode: Some(egui::TextureFilter::Linear), ..egui::TextureOptions::LINEAR },
        );
        App {
            tabs: vec![Editor::new(0)],
            next_id: 1,
            panes: vec![0],
            active: 0,
            views: HashMap::new(),
            splits: Vec::new(),
            split_y: 0.5,
            folder: None,
            tree_open: false,
            dir_cache: HashMap::new(),
            query: Query::default(),
            highlight: None,
            find_open: false,
            replace_open: false,
            replace: String::new(),
            focus_find: false,
            scope: Scope::File,
            goto: None,
            search: None,
            results_open: false,
            settings_open: false,
            split_open: false,
            split_size: 50.0,
            split_unit: 2,
            split_lines: true,
            split_dir: None,
            split_job: None,
            split_done: None,
            updater: None,
            update_open: false,
            fonts: Vec::new(),
            font_filter: String::new(),
            saved_cfg: s.serialize(),
            s,
            visuals_for: None,
            pane_rects: Vec::new(),
            look_tab: 0,
            disk_checked: std::time::Instant::now(),
            pane_find: Vec::new(),
            pane_re: Vec::new(),
            profiles: None,
            profile_name: String::new(),
            status: String::new(),
            title: String::new(),
            logo,
            session: None,
            session_saved: String::new(),
            session_at: std::time::Instant::now(),
            backed_up: HashMap::new(),
            session_job: None,
            _session_lock: None,
            renaming: None,
        }
    }

    // ---------- tabs and panes ----------

    fn cur(&self) -> usize {
        self.panes[self.active]
    }

    fn ed(&mut self) -> &mut Editor {
        let i = self.cur();
        &mut self.tabs[i]
    }

    fn show_tab(&mut self, i: usize) {
        self.panes[self.active] = i;
    }

    fn new_tab(&mut self) {
        self.tabs.push(Editor::new(self.next_id));
        self.next_id += 1;
        self.show_tab(self.tabs.len() - 1);
    }

    /// Shows the file if it's already open; otherwise opens it, reusing an untouched empty tab.
    fn open_path(&mut self, p: PathBuf) {
        let same = |e: &Editor| e.path.as_ref().or(e.loading.as_ref().map(|l| &l.path)) == Some(&p);
        if let Some(i) = self.tabs.iter().position(same) {
            self.show_tab(i);
            return;
        }
        let id = self.next_id;
        self.next_id += 1;
        let cur = self.cur();
        if self.tabs[cur].is_pristine() && self.panes.iter().filter(|&&p| p == cur).count() == 1 {
            self.tabs[cur] = Editor::open(id, p);
        } else {
            self.tabs.push(Editor::open(id, p));
            self.show_tab(self.tabs.len() - 1);
        }
    }

    /// Moves tab `from` to position `to`; panes keep showing the same tabs.
    fn move_tab(&mut self, from: usize, to: usize) {
        if from == to || from >= self.tabs.len() || to >= self.tabs.len() {
            return;
        }
        let t = self.tabs.remove(from);
        self.tabs.insert(to, t);
        for p in &mut self.panes {
            *p = match *p {
                x if x == from => to,
                x if from < to && x > from && x <= to => x - 1,
                x if to < from && x >= to && x < from => x + 1,
                x => x,
            };
        }
    }

    fn close_tab(&mut self, i: usize) {
        self.stop_search();
        if !self.tabs[i].confirm_discard() {
            return;
        }
        let id = self.tabs.remove(i).id;
        self.views.retain(|(_, t), _| *t != id);
        if self.renaming.as_ref().is_some_and(|r| r.0 == id) {
            self.renaming = None;
        }
        let showed: Vec<usize> = (0..self.panes.len()).filter(|&p| self.panes[p] == i).collect();
        for p in &mut self.panes {
            if *p > i {
                *p -= 1;
            }
        }
        // Panes that showed the closed tab get a tab not on screen yet, else a fresh empty one.
        for p in showed {
            let others: Vec<usize> = (0..self.panes.len()).filter(|&q| q != p).map(|q| self.panes[q]).collect();
            self.panes[p] = match (0..self.tabs.len()).find(|t| !others.contains(t)) {
                Some(t) => t,
                None => {
                    self.tabs.push(Editor::new(self.next_id));
                    self.next_id += 1;
                    self.tabs.len() - 1
                }
            };
        }
    }

    fn set_layout(&mut self, n: usize) {
        while self.panes.len() < n {
            // Fill new panes with tabs not on screen yet, else a fresh empty tab, so one file
            // never lands in two panes unless you put it there.
            let next = match (0..self.tabs.len()).find(|t| !self.panes.contains(t)) {
                Some(t) => t,
                None => {
                    self.tabs.push(Editor::new(self.next_id));
                    self.next_id += 1;
                    self.tabs.len() - 1
                }
            };
            self.panes.push(next);
        }
        self.panes.truncate(n);
        self.active = self.active.min(n - 1);
        self.splits = equal_splits(n);
        self.split_y = 0.5;
    }

    fn cycle_tab(&mut self, back: bool) {
        let n = self.tabs.len();
        self.show_tab((self.cur() + if back { n - 1 } else { 1 }) % n);
    }

    // ---------- files ----------

    fn open_dialog(&mut self) {
        if !dialogs() {
            return;
        }
        let mut d = rfd::FileDialog::new();
        if let Some(dir) = self.tabs[self.cur()].path.as_ref().and_then(|p| p.parent()).or(self.folder.as_deref()) {
            d = d.set_directory(dir);
        }
        for p in d.pick_files().unwrap_or_default() {
            self.open_path(p);
        }
    }

    fn set_folder(&mut self, p: PathBuf) {
        self.folder = Some(p);
        self.tree_open = true;
        self.dir_cache.clear();
    }

    fn open_folder(&mut self) {
        if dialogs()
            && let Some(p) = rfd::FileDialog::new().pick_folder()
        {
            self.set_folder(p);
        }
    }

    fn save(&mut self, save_as: bool) {
        if self.split_job.is_some() {
            self.status = "Wait for the split to finish (or cancel it) before saving".into();
            return;
        }
        self.stop_search(); // a running search may still map this file, which blocks replacing it
        self.ed().save(save_as);
    }

    fn save_all(&mut self) {
        if self.split_job.is_some() {
            self.status = "Wait for the split to finish (or cancel it) before saving".into();
            return;
        }
        self.stop_search();
        for e in self.tabs.iter_mut().filter(|e| e.modified && e.path.is_some()) {
            e.save(false);
        }
    }

    /// Remembers the open tabs in `session\tabs.json`, and the text of new tabs not saved yet as
    /// `session\<id>.txt`, so te reopens as it was left. At most every 2 seconds, written on a
    /// thread of its own (a big unsaved tab must not stall typing); `now` (at exit) writes at
    /// once. Returns true when the session on disk holds the open tabs as they are.
    fn save_session(&mut self, ctx: &egui::Context, now: bool) -> bool {
        let Some(dir) = self.session.clone() else { return false };
        if let Some((job, ..)) = &self.session_job
            && !now
            && !job.is_finished()
        {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
            return false;
        }
        if let Some((job, json, done)) = self.session_job.take() {
            let result = job.join().unwrap_or_else(|_| Err(std::io::Error::other("the writer crashed")));
            self.session_written(result, json, done);
        }
        let (mut tabs, mut index, mut backups) = (Vec::new(), vec![None; self.tabs.len()], Vec::new());
        for (i, e) in self.tabs.iter().enumerate() {
            let (cursor, top) = e.view();
            let mut t = serde_json::json!({ "name": e.title, "cursor": cursor, "top": top });
            if let Some(p) = e.file() {
                t["path"] = p.to_string_lossy().into_owned().into();
            } else if e.doc.len() > 0 {
                if self.backed_up.get(&e.id) != Some(&e.edits) {
                    backups.push(i);
                }
                t["text"] = format!("{}.txt", e.id).into();
            } else if e.title.is_none() {
                continue; // an empty new tab: nothing to keep
            }
            index[i] = Some(tabs.len());
            tabs.push(t);
        }
        let panes: Vec<usize> = self.panes.iter().filter_map(|&p| index[p]).collect();
        let json = serde_json::json!({ "tabs": tabs, "panes": panes, "active": self.active, "splits": self.splits, "split_y": self.split_y }).to_string();
        if json == self.session_saved && backups.is_empty() {
            return true;
        }
        let wait = std::time::Duration::from_secs(2).saturating_sub(self.session_at.elapsed());
        if !now && !wait.is_zero() {
            ctx.request_repaint_after(wait);
            return false;
        }
        self.session_at = std::time::Instant::now();
        // Snapshots are cheap (shared buffers), so the writer works on its own copy.
        let files: Vec<(String, doc::Doc)> = backups.iter().map(|&i| (format!("{}.txt", self.tabs[i].id), self.tabs[i].doc.clone())).collect();
        let done: Vec<(u64, u64)> = backups.iter().map(|&i| (self.tabs[i].id, self.tabs[i].edits)).collect();
        let keep: Vec<String> = self.tabs.iter().filter(|e| e.file().is_none()).map(|e| format!("{}.txt", e.id)).collect();
        let text = json.clone();
        let write = move || write_session(&dir, &files, &text, &keep);
        if now {
            return self.session_written(write(), json, done);
        }
        self.session_job = Some((std::thread::spawn(write), json, done));
        ctx.request_repaint_after(std::time::Duration::from_millis(100));
        false
    }

    /// Takes in a finished session write. Returns whether it worked.
    fn session_written(&mut self, result: std::io::Result<()>, json: String, done: Vec<(u64, u64)>) -> bool {
        match result {
            Ok(()) => {
                self.backed_up.extend(done);
                self.session_saved = json;
                true
            }
            Err(e) => {
                let dir = self.session.as_deref().unwrap_or(Path::new("session"));
                self.status = format!("Couldn't remember the open tabs in {}: {e}", dir.display());
                false
            }
        }
    }

    /// Reopens the tabs open when te last closed (files that still exist, and new tabs' text).
    fn restore_session(&mut self) {
        let Some(dir) = self.session.clone() else { return };
        let Some(v) = std::fs::read(dir.join("tabs.json")).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()) else { return };
        let saved = v["tabs"].as_array().cloned().unwrap_or_default();
        // New tabs keep their id, which names their text file; everything else gets a fresh one.
        let old_id = |t: &serde_json::Value| t["text"].as_str().and_then(|f| f.strip_suffix(".txt")?.parse::<u64>().ok());
        self.next_id = self.next_id.max(saved.iter().filter_map(old_id).max().map_or(0, |m| m + 1));
        let (mut tabs, mut index) = (Vec::new(), Vec::new());
        for t in &saved {
            let (cursor, top) = (t["cursor"].as_u64().unwrap_or(0) as usize, t["top"].as_f64().unwrap_or(0.0));
            let mut e = if let Some(p) = t["path"].as_str().map(PathBuf::from) {
                if !p.is_file() {
                    index.push(None); // moved or deleted since
                    continue;
                }
                self.next_id += 1;
                Editor::open_at(self.next_id - 1, p, cursor, top)
            } else if let Some(id) = old_id(t) {
                let Ok(text) = std::fs::read(dir.join(format!("{id}.txt"))) else {
                    index.push(None);
                    continue;
                };
                self.backed_up.insert(id, 0);
                Editor::untitled(id, &text, cursor, top)
            } else {
                self.next_id += 1;
                Editor::new(self.next_id - 1)
            };
            e.title = t["name"].as_str().map(String::from);
            index.push(Some(tabs.len()));
            tabs.push(e);
        }
        if tabs.is_empty() {
            return;
        }
        self.tabs = tabs;
        let panes: Vec<usize> = v["panes"].as_array().into_iter().flatten().filter_map(|p| *index.get(p.as_u64()? as usize)?).take(4).collect();
        self.panes = if panes.is_empty() { vec![0] } else { panes };
        let n = self.panes.len();
        let splits: Vec<f32> = v["splits"].as_array().into_iter().flatten().filter_map(|s| Some((s.as_f64()? as f32).clamp(0.05, 0.95))).collect();
        self.splits = if splits.len() == equal_splits(n).len() { splits } else { equal_splits(n) };
        self.split_y = v["split_y"].as_f64().map_or(0.5, |y| (y as f32).clamp(0.05, 0.95));
        self.active = (v["active"].as_u64().unwrap_or(0) as usize).min(n - 1);
    }

    /// The window is closing: nothing unsaved may be lost on the way out.
    fn close_requested(&mut self, ctx: &egui::Context) {
        let cancel = || ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        // A split still holds the file open (so saving it can't replace it), and stopping one
        // throws its parts away: ask first.
        if let Some(job) = self.split_job.take() {
            let stop = !dialogs()
                || rfd::MessageDialog::new()
                    .set_title("te")
                    .set_description("A split into parts is still running. Stop it (its parts are deleted) and close te?")
                    .set_buttons(rfd::MessageButtons::YesNo)
                    .show()
                    == rfd::MessageDialogResult::Yes;
            if !stop {
                self.split_job = Some(job);
                return cancel();
            }
            job.cancel();
            let _ = job.join(); // deletes the parts it wrote
        }
        self.stop_search(); // a search may map a file that saving below must replace
        // New tabs not saved yet come back with the session, if it could be written; edited
        // files are always asked about.
        let kept = self.save_session(ctx, true);
        for i in 0..self.tabs.len() {
            if self.tabs[i].modified && (self.tabs[i].file().is_some() || !kept) {
                self.show_tab(i);
                if !self.tabs[i].confirm_discard() {
                    return cancel();
                }
            }
        }
        if kept {
            self.save_session(ctx, true); // files just saved or reopened
        }
        // Closing for real: everything is on disk. If tearing down the window or the GPU hangs
        // (seen on DirectX 12), a windowless te would hold the session lock, so the next te
        // couldn't reopen the tabs. Don't wait for it.
        if !cfg!(test) {
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_secs(5));
                quit_now();
            });
        }
    }

    fn add_recent(&mut self, p: &Path) {
        let p = p.to_string_lossy().into_owned();
        if p.ends_with(".te-tmp") {
            return;
        }
        self.s.recent.retain(|r| *r != p);
        self.s.recent.insert(0, p);
        self.s.recent.truncate(RECENT_MAX);
    }

    // ---------- search ----------

    fn stop_search(&mut self) {
        if let Some(s) = &mut self.search {
            s.stop();
        }
    }

    fn open_find(&mut self, scope: Scope, replace: bool) {
        if let Some(t) = self.tabs[self.cur()].selected_text(500).filter(|t| !t.contains('\n')) {
            self.query.text = t;
        }
        self.find_open = true;
        self.replace_open = replace;
        self.scope = scope;
        self.focus_find = true;
        self.goto = None;
    }

    fn regex(&mut self) -> Option<regex::bytes::Regex> {
        match self.query.build() {
            Ok(re) => Some(re),
            Err(e) => {
                self.status = e;
                None
            }
        }
    }

    fn find_next(&mut self, forward: bool) {
        if let Some(re) = self.regex() {
            self.ed().find_next(&re, forward);
        }
    }

    fn run_search(&mut self) {
        let Some(re) = self.regex() else { return };
        self.stop_search();
        let snap = |e: &Editor| (e.id, e.name(), e.doc.clone());
        let ready = |e: &&Editor| e.loading.is_none();
        let (label, tabs, folder, skip) = match self.scope {
            Scope::File => ("this file".to_string(), vec![snap(&self.tabs[self.cur()])], None, vec![]),
            Scope::Tabs => ("open tabs".to_string(), self.tabs.iter().filter(ready).map(snap).collect(), None, vec![]),
            Scope::Folder => {
                let Some(root) = self.folder.clone() else {
                    self.status = "Open a folder first (File > Open folder…)".into();
                    return;
                };
                let inside: Vec<&Editor> = self.tabs.iter().filter(ready).filter(|e| e.path.as_ref().is_some_and(|p| p.starts_with(&root))).collect();
                let skip = inside.iter().filter_map(|e| e.path.clone()).collect();
                let name = root.file_name().map_or(root.to_string_lossy(), |n| n.to_string_lossy()).into_owned();
                (name, inside.into_iter().map(snap).collect(), Some(root), skip)
            }
        };
        self.search = Some(search::start(format!("\"{}\" in {label}", self.query.text), re, tabs, folder, skip));
        self.results_open = true;
    }

    fn jump(&mut self, target: Target, r: Range<usize>) {
        let i = match target {
            Target::Tab(id) => self.tabs.iter().position(|e| e.id == id),
            Target::File(p) => {
                self.open_path(p.clone());
                self.tabs.iter().position(|e| e.path.as_ref().or(e.loading.as_ref().map(|l| &l.path)) == Some(&p))
            }
        };
        match i {
            Some(i) => {
                self.show_tab(i);
                self.tabs[i].jump(r);
            }
            None => self.status = "That tab was closed".into(),
        }
    }

    // ---------- input ----------

    fn shortcuts(&mut self, ctx: &egui::Context) {
        let (cmd, none, shift) = (Modifiers::COMMAND, Modifiers::NONE, Modifiers::SHIFT);
        let cs = Modifiers::COMMAND | Modifiers::SHIFT;
        let k = |m, key| ctx.input_mut(|i| i.consume_key(m, key));
        if k(cs, Key::S) {
            self.save(true);
        } else if k(cmd, Key::S) {
            self.save(false);
        }
        if k(cs, Key::O) {
            self.open_folder();
        } else if k(cmd, Key::O) {
            self.open_dialog();
        }
        if k(cmd, Key::N) || k(cmd, Key::T) {
            self.new_tab();
        }
        if k(cmd, Key::W) {
            self.close_tab(self.cur());
        }
        if k(cs, Key::Tab) {
            self.cycle_tab(true);
        } else if k(cmd, Key::Tab) {
            self.cycle_tab(false);
        }
        if k(cs, Key::F) {
            self.open_find(if self.folder.is_some() { Scope::Folder } else { Scope::Tabs }, false);
        } else if k(cmd, Key::F) {
            self.open_find(Scope::File, false);
        }
        if k(cmd, Key::H) {
            self.open_find(Scope::File, true);
        }
        if k(cmd, Key::G) {
            self.goto = Some(String::new());
            self.focus_find = true;
        }
        if k(shift, Key::F3) {
            self.find_next(false);
        } else if k(none, Key::F3) {
            self.find_next(true);
        }
        if k(Modifiers::ALT, Key::Z) {
            self.s.wrap = !self.s.wrap;
        }
        if k(cmd, Key::B) {
            self.tree_open = !self.tree_open;
        }
        if k(cmd, Key::Backslash) {
            self.set_layout(if self.panes.len() == 1 { 2 } else { 1 });
        }
        if k(cmd, Key::Equals) || k(cmd, Key::Plus) {
            self.s.size = (self.s.size + 1.0).min(96.0);
        }
        if k(cmd, Key::Minus) {
            self.s.size = (self.s.size - 1.0).max(6.0);
        }
        if k(cmd, Key::Num0) {
            self.s.size = 15.0;
        }
        if k(cmd, Key::Comma) {
            self.settings_open = !self.settings_open;
        }
        // With a menu open, leave Esc to egui so it closes the menu.
        if !egui::Popup::is_any_open(ctx) && k(none, Key::Escape) {
            if self.renaming.is_some() {
                self.renaming = None;
            } else if self.tabs[self.cur()].is_finding() {
                self.ed().cancel_find(false);
            } else if self.goto.take().is_none() && !std::mem::take(&mut self.find_open) {
                self.settings_open = false;
            }
        }
        let zoom = ctx.input(|i| i.zoom_delta());
        if zoom != 1.0 {
            self.s.size = (self.s.size * zoom).clamp(6.0, 96.0);
        }
    }

    // ---------- panels ----------

    fn menu_bar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        egui::MenuBar::new().ui(ui, |ui| {
            ui.add(egui::Image::new(&self.logo).fit_to_exact_size(vec2(20.0, 20.0)));
            ui.add_space(4.0);
            ui.menu_button("File", |ui| {
                if item(ui, "New tab", "Ctrl+N") {
                    self.new_tab();
                }
                if item(ui, "Open…", "Ctrl+O") {
                    self.open_dialog();
                }
                if item(ui, "Open folder…", "Ctrl+Shift+O") {
                    self.open_folder();
                }
                ui.menu_button("Open recent", |ui| {
                    if self.s.recent.is_empty() {
                        ui.weak("Nothing yet");
                    }
                    for r in self.s.recent.clone() {
                        if ui.button(&r).clicked() {
                            self.open_path(r.into());
                        }
                    }
                });
                if item(ui, "Reload from disk", "") {
                    self.stop_search();
                    if self.ed().confirm_discard() {
                        self.ed().reload();
                    }
                }
                ui.separator();
                if item(ui, "Save", "Ctrl+S") {
                    self.save(false);
                }
                if item(ui, "Save as…", "Ctrl+Shift+S") {
                    self.save(true);
                }
                if item(ui, "Save a copy as…", "") {
                    self.ed().save_copy();
                }
                if item(ui, "Save all", "") {
                    self.save_all();
                }
                ui.separator();
                if item(ui, "Split into parts…", "") {
                    self.split_open = true;
                    self.split_done = None;
                }
                ui.separator();
                if item(ui, "Close tab", "Ctrl+W") {
                    self.close_tab(self.cur());
                }
                if ui.add_enabled(self.folder.is_some(), egui::Button::new("Close folder")).clicked() {
                    self.folder = None;
                    self.tree_open = false;
                }
                ui.separator();
                if item(ui, "Exit", "Alt+F4") {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
            ui.menu_button("Edit", |ui| {
                if item(ui, "Undo", "Ctrl+Z") {
                    self.ed().undo_redo(false);
                }
                if item(ui, "Redo", "Ctrl+Y") {
                    self.ed().undo_redo(true);
                }
                ui.separator();
                if item(ui, "Cut", "Ctrl+X") {
                    self.ed().copy(&ctx, true);
                }
                if item(ui, "Copy", "Ctrl+C") {
                    self.ed().copy(&ctx, false);
                }
                if item(ui, "Paste", "Ctrl+V") {
                    self.paste();
                }
                if item(ui, "Delete", "Del")
                    && let Some(r) = self.tabs[self.cur()].selection()
                {
                    self.ed().delete(r);
                }
                if item(ui, "Select all", "Ctrl+A") {
                    self.ed().select_all();
                }
                ui.separator();
                if item(ui, "Duplicate line", "Ctrl+D") {
                    self.ed().duplicate_line();
                }
                if item(ui, "Delete line", "Ctrl+Shift+K") {
                    self.ed().delete_line();
                }
                if item(ui, "Select line", "Ctrl+L") {
                    self.ed().select_line();
                }
                if item(ui, "Move line up", "Alt+Up") {
                    self.ed().move_lines(true);
                }
                if item(ui, "Move line down", "Alt+Down") {
                    self.ed().move_lines(false);
                }
                if item(ui, "Indent", "Tab") {
                    self.ed().indent(true);
                }
                if item(ui, "Unindent", "Shift+Tab") {
                    self.ed().indent(false);
                }
                ui.separator();
                ui.menu_button("Change case", |ui| self.tool_items(ui, tools::CASE));
                ui.menu_button("Lines", |ui| self.tool_items(ui, tools::LINES));
                ui.menu_button("Line endings", |ui| {
                    let crlf = self.tabs[self.cur()].doc.crlf;
                    if ui.radio(crlf, "Windows (CRLF)").clicked() {
                        self.ed().set_line_endings(true);
                    }
                    if ui.radio(!crlf, "Unix (LF)").clicked() {
                        self.ed().set_line_endings(false);
                    }
                });
                ui.menu_button("Encoding", |ui| {
                    ui.weak("Used when the file is saved");
                    for enc in doc::Enc::ALL {
                        let e = self.ed();
                        if ui.radio(e.doc.enc == enc, enc.name()).clicked() && e.doc.enc != enc {
                            e.doc.enc = enc;
                            e.modified = true;
                        }
                    }
                });
            });
            ui.menu_button("Search", |ui| {
                if item(ui, "Find…", "Ctrl+F") {
                    self.open_find(Scope::File, false);
                }
                if item(ui, "Find next", "F3") {
                    self.find_next(true);
                }
                if item(ui, "Find previous", "Shift+F3") {
                    self.find_next(false);
                }
                if item(ui, "Replace…", "Ctrl+H") {
                    self.open_find(Scope::File, true);
                }
                if item(ui, "Search open tabs…", "") {
                    self.open_find(Scope::Tabs, false);
                }
                if item(ui, "Search folder…", "Ctrl+Shift+F") {
                    if self.folder.is_none() {
                        self.open_folder();
                    }
                    self.open_find(Scope::Folder, false);
                }
                if item(ui, "Go to line…", "Ctrl+G") {
                    self.goto = Some(String::new());
                    self.focus_find = true;
                }
                ui.separator();
                ui.checkbox(&mut self.query.case, "Match case");
                ui.checkbox(&mut self.query.word, "Whole word");
                ui.checkbox(&mut self.query.regex, "Regular expression");
            });
            ui.menu_button("View", |ui| {
                if item(ui, "Appearance…", "Ctrl+,") {
                    self.settings_open = true;
                }
                ui.menu_button("Theme", |ui| {
                    for (i, (name, _, _)) in THEMES.iter().enumerate() {
                        if ui.button(*name).clicked() {
                            self.s.t = preset(i);
                        }
                    }
                });
                ui.separator();
                for (name, n) in LAYOUTS {
                    if ui.radio(self.panes.len() == *n, *name).clicked() {
                        self.set_layout(*n);
                    }
                }
                ui.separator();
                ui.add(egui::Checkbox::new(&mut self.tree_open, "Folder panel     Ctrl+B"));
                ui.checkbox(&mut self.results_open, "Search results");
                ui.checkbox(&mut self.s.gutter, "Line numbers");
                ui.add(egui::Checkbox::new(&mut self.s.wrap, "Word wrap        Alt+Z"));
                ui.checkbox(&mut self.s.whitespace, "Show whitespace");
                ui.separator();
                if item(ui, "Zoom in", "Ctrl+=") {
                    self.s.size = (self.s.size + 1.0).min(96.0);
                }
                if item(ui, "Zoom out", "Ctrl+-") {
                    self.s.size = (self.s.size - 1.0).max(6.0);
                }
                if item(ui, "Reset zoom", "Ctrl+0") {
                    self.s.size = 15.0;
                }
            });
            ui.menu_button("Encode", |ui| {
                ui.weak("Works on the selection, or the whole file");
                self.encode_items(ui);
            });
            ui.menu_button("Format", |ui| {
                ui.weak("Works on the selection, or the whole file");
                self.format_items(ui);
            });
            ui.menu_button("Help", |ui| {
                if item(ui, "Check for updates…", "") {
                    self.updater = Some(updater::Updater::check(&ctx));
                    self.update_open = true;
                }
                if item(ui, "te on GitHub", "") {
                    open_url("https://github.com/boode-hub/te");
                }
                if item(ui, "Buy me a coffee", "") {
                    open_url("https://buymeacoffee.com/boode");
                }
                ui.separator();
                ui.weak(format!("te {}", env!("CARGO_PKG_VERSION")));
            });
        });
    }

    fn encode_items(&mut self, ui: &mut egui::Ui) {
        ui.menu_button("Encode", |ui| self.tool_items(ui, tools::ENCODE));
        ui.menu_button("Decode", |ui| self.tool_items(ui, tools::DECODE));
        ui.menu_button("Hash (copies to clipboard)", |ui| {
            for (name, f) in tools::HASH {
                if ui.button(*name).clicked() {
                    match self.tabs[self.cur()].input() {
                        Ok(b) => {
                            let h = f(&b);
                            ui.ctx().copy_text(h.clone());
                            self.status = format!("{name} copied: {h}");
                        }
                        Err(e) => self.status = format!("{name}: {e}"),
                    }
                }
            }
        });
    }

    fn format_items(&mut self, ui: &mut egui::Ui) {
        for (lang, items) in tools::FORMAT {
            ui.menu_button(*lang, |ui| {
                for (name, f) in *items {
                    if ui.button(*name).clicked() {
                        // Formatters write LF; a CRLF file keeps its own line ends.
                        let crlf = self.ed().doc.crlf;
                        self.ed().transform(name, |b| f(b).map(|o| if crlf { tools::crlf(o) } else { o }));
                    }
                }
            });
        }
    }

    /// Reads the clipboard directly, so menu Paste works no matter where keyboard focus is.
    fn paste(&mut self) {
        if !dialogs() {
            self.ed().paste("pasted\ntext");
            return;
        }
        match arboard::Clipboard::new().and_then(|mut c| c.get_text()) {
            Ok(t) => self.ed().paste(&t),
            Err(_) => self.status = "The clipboard has no text".into(),
        }
    }

    /// Right-click menu in the editor. Tools act on the selection, or the whole file without one.
    fn editor_menu(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let sel = self.tabs[self.cur()].selection().is_some();
        if ui.add_enabled(sel, egui::Button::new("Cut").shortcut_text("Ctrl+X")).clicked() {
            self.ed().copy(&ctx, true);
        }
        if ui.add_enabled(sel, egui::Button::new("Copy").shortcut_text("Ctrl+C")).clicked() {
            self.ed().copy(&ctx, false);
        }
        if item(ui, "Paste", "Ctrl+V") {
            self.paste();
        }
        if ui.add_enabled(sel, egui::Button::new("Delete").shortcut_text("Del")).clicked()
            && let Some(r) = self.tabs[self.cur()].selection()
        {
            self.ed().delete(r);
        }
        if item(ui, "Select all", "Ctrl+A") {
            self.ed().select_all();
        }
        if sel {
            ui.separator();
            if item(ui, "Find this in the file", "") {
                self.open_find(Scope::File, false);
                self.find_next(true);
            }
            if item(ui, "Search all open tabs for this", "") {
                self.open_find(Scope::Tabs, false);
                self.run_search();
            }
        }
        ui.separator();
        ui.weak(if sel { "On the selection" } else { "On the whole file" });
        ui.menu_button("Change case", |ui| self.tool_items(ui, tools::CASE));
        ui.menu_button("Lines", |ui| self.tool_items(ui, tools::LINES));
        ui.menu_button("Encode / Decode / Hash", |ui| self.encode_items(ui));
        ui.menu_button("Format", |ui| self.format_items(ui));
        ui.separator();
        if item(ui, "Duplicate line", "Ctrl+D") {
            self.ed().duplicate_line();
        }
        if item(ui, "Delete line", "Ctrl+Shift+K") {
            self.ed().delete_line();
        }
    }

    fn tool_items(&mut self, ui: &mut egui::Ui, items: &[(&str, tools::Tool)]) {
        for (name, f) in items {
            if ui.button(*name).clicked() {
                self.ed().transform(name, f);
            }
        }
    }

    fn tab_bar(&mut self, ui: &mut egui::Ui) {
        let (fg, cur) = (self.s.t.fg, self.cur());
        let (mut show, mut close, mut add, mut to_pane, mut rename, mut renamed, mut moved) = (None, None, false, None, None, false, None);
        egui::ScrollArea::horizontal().scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                for (i, t) in self.tabs.iter().enumerate() {
                    if let Some((id, text, focus)) = &mut self.renaming
                        && *id == t.id
                    {
                        let out = TextEdit::singleline(text).desired_width(150.0).font(FontId::proportional(13.0)).show(ui);
                        if std::mem::take(focus) {
                            out.response.request_focus();
                            let mut state = out.state;
                            let all = egui::text::CCursorRange::two(egui::text::CCursor::new(0), egui::text::CCursor::new(text.chars().count()));
                            state.cursor.set_char_range(Some(all));
                            state.store(ui.ctx(), out.response.id);
                        }
                        // Enter or clicking elsewhere keeps the name; Esc (in `shortcuts`) drops it.
                        renamed = out.response.lost_focus();
                        ui.add_space(6.0);
                        continue;
                    }
                    let on_screen = self.panes.contains(&i);
                    let label = format!("{}{}", t.name(), if t.modified { " •" } else { "" });
                    let color = if i == cur { fg } else if on_screen { fg.gamma_multiply(0.75) } else { fg.gamma_multiply(0.5) };
                    let r = ui.selectable_label(i == cur, RichText::new(label).color(color).size(13.0)).interact(Sense::click_and_drag());
                    // Drag a tab onto another to move it there.
                    if r.dragged() {
                        r.dnd_set_drag_payload(i);
                    }
                    if let Some(from) = r.dnd_hover_payload::<usize>()
                        && *from != i
                    {
                        let x = if *from > i { r.rect.left() - 2.0 } else { r.rect.right() + 2.0 };
                        ui.painter().vline(x, r.rect.y_range(), (2.0, fg));
                    }
                    if let Some(from) = r.dnd_release_payload::<usize>() {
                        moved = Some((*from, i));
                    }
                    let where_ = t.file().map_or("not saved yet".into(), |p| p.display().to_string());
                    let r = r.on_hover_text(format!("{where_}\nDouble-click to rename"));
                    if r.clicked() {
                        show = Some(i);
                    }
                    if r.double_clicked() {
                        rename = Some(i);
                    }
                    if r.middle_clicked() {
                        close = Some(i);
                    }
                    r.context_menu(|ui| {
                        if ui.button("Rename tab").clicked() {
                            rename = Some(i);
                        }
                        if self.panes.len() > 1 {
                            ui.separator();
                            ui.weak("Show in");
                            for p in 0..self.panes.len() {
                                if ui.button(pane_name(self.panes.len(), p)).clicked() {
                                    to_pane = Some((i, p));
                                }
                            }
                        }
                    });
                    if ui.add(egui::Button::new(RichText::new("×").size(13.0).color(fg.gamma_multiply(0.4))).frame(false)).clicked() {
                        close = Some(i);
                    }
                    ui.add_space(6.0);
                }
                if ui.add(egui::Button::new(RichText::new("+").size(14.0).color(fg.gamma_multiply(0.5))).frame(false)).on_hover_text("New tab (Ctrl+N)").clicked() {
                    add = true;
                }
            });
        });
        if let Some(i) = show {
            self.show_tab(i);
        }
        if let Some((from, to)) = moved {
            self.move_tab(from, to);
        }
        if renamed && let Some((id, text, _)) = self.renaming.take()
            && let Some(e) = self.tabs.iter_mut().find(|e| e.id == id)
        {
            // Empty, or the file's own name, goes back to following the file name.
            e.title = None;
            let text = text.trim();
            if !text.is_empty() && text != e.name() {
                e.title = Some(text.to_string());
            }
        }
        if let Some(i) = rename {
            self.show_tab(i);
            self.renaming = Some((self.tabs[i].id, self.tabs[i].name(), true));
        }
        if let Some((i, p)) = to_pane {
            self.panes[p] = i;
            self.active = p;
        }
        if let Some(i) = close {
            self.close_tab(i);
        }
        if add {
            self.new_tab();
        }
    }

    /// Another program changed the file of a tab with unsaved edits.
    fn disk_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let e = &self.tabs[self.cur()];
            ui.label(format!("{} was changed by another program.", e.name()));
            if ui.button(if e.modified { "Reload (lose my edits)" } else { "Reload" }).clicked() {
                self.ed().reload();
            }
            if ui.button("Ignore").on_hover_text("Stop watching this file until it's opened again. Saving overwrites the other program's changes.").clicked() {
                self.ed().ignore_disk();
            }
        });
    }

    fn find_bar(&mut self, ui: &mut egui::Ui) {
        let focus = std::mem::take(&mut self.focus_find);
        let (mut next, mut search, mut rep_one, mut rep_all) = (None, false, false, false);
        ui.horizontal(|ui| {
            let r = ui.add(TextEdit::singleline(&mut self.query.text).hint_text("Find").desired_width(240.0));
            if focus && self.goto.is_none() {
                r.request_focus();
            }
            if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                if self.scope == Scope::File {
                    next = Some(!ui.input(|i| i.modifiers.shift));
                } else {
                    search = true;
                }
                r.request_focus();
            }
            ui.toggle_value(&mut self.query.case, "Aa").on_hover_text("Match case");
            ui.toggle_value(&mut self.query.word, "W").on_hover_text("Whole word");
            ui.toggle_value(&mut self.query.regex, ".*").on_hover_text("Regular expression");
            if ui.button("Prev").on_hover_text("Previous match (Shift+F3)").clicked() {
                next = Some(false);
            }
            if ui.button("Next").on_hover_text("Next match (F3)").clicked() {
                next = Some(true);
            }
            ui.separator();
            ui.label("In");
            ui.selectable_value(&mut self.scope, Scope::File, "This file");
            ui.selectable_value(&mut self.scope, Scope::Tabs, "Open tabs");
            ui.selectable_value(&mut self.scope, Scope::Folder, "Folder").on_hover_text(self.folder.as_ref().map_or("No folder open".into(), |p| p.display().to_string()));
            if ui.button("Search all").on_hover_text("List every match in the results panel").clicked() {
                search = true;
            }
            if let Err(e) = self.query.build()
                && !self.query.text.is_empty()
            {
                ui.colored_label(Color32::from_rgb(0xff, 0x6b, 0x6b), e);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add(egui::Button::new("×").frame(false)).on_hover_text("Close (Esc)").clicked() {
                    self.find_open = false;
                }
                ui.toggle_value(&mut self.replace_open, "Replace");
            });
        });
        if self.replace_open {
            ui.horizontal(|ui| {
                ui.add(TextEdit::singleline(&mut self.replace).hint_text(if self.query.regex { "Replace with ($1 = group 1)" } else { "Replace with" }).desired_width(240.0));
                rep_one = ui.button("Replace").clicked();
                rep_all = ui.button("Replace all in file").clicked();
            });
        }
        if let Some(fwd) = next {
            self.find_next(fwd);
        }
        if search {
            self.run_search();
        }
        if (rep_one || rep_all)
            && let Some(re) = self.regex()
        {
            let (rep, expand) = (self.replace.clone(), self.query.regex);
            if rep_all { self.ed().replace_all(&re, &rep, expand) } else { self.ed().replace_one(&re, &rep, expand) }
        }
    }

    fn results(&mut self, ui: &mut egui::Ui) {
        let Some(s) = &self.search else {
            ui.weak("No search yet. Ctrl+Shift+F searches open tabs or the open folder.");
            return;
        };
        let fg = self.s.t.fg;
        let mut clicked = None;
        let mut close = false;
        {
            let res = s.results.lock().unwrap();
            let hits = res.iter().map(|f| f.hits.len()).sum::<usize>();
            ui.horizontal(|ui| {
                let mut head = format!("{}: {hits} matches in {} files", s.label, res.len());
                if s.running() {
                    head += &format!("  ·  searching… {} files", s.files_done.load(Ordering::Relaxed));
                }
                if s.truncated() {
                    head += &format!("  ·  stopped at {} matches", search::MAX_HITS);
                }
                ui.label(RichText::new(head).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    close = ui.add(egui::Button::new("×").frame(false)).on_hover_text("Close results").clicked();
                });
            });
            // One flat list of rows (file headers and hits) so only the visible ones are drawn.
            let rows: Vec<(usize, Option<usize>)> = res.iter().enumerate().flat_map(|(f, fh)| std::iter::once((f, None)).chain((0..fh.hits.len()).map(move |h| (f, Some(h))))).collect();
            let row_h = ui.text_style_height(&egui::TextStyle::Body) + 4.0;
            egui::ScrollArea::vertical().auto_shrink(false).show_rows(ui, row_h, rows.len(), |ui, range| {
                for &(f, h) in &rows[range] {
                    let fh = &res[f];
                    match h {
                        None => {
                            let more = if fh.hits.len() >= search::FILE_HITS { ", showing the first" } else { "" };
                            ui.label(RichText::new(format!("{}   ({}{more})", fh.name, fh.hits.len())).strong().color(fg.gamma_multiply(0.85)));
                        }
                        Some(h) => {
                            let hit = &fh.hits[h];
                            let mut job = egui::text::LayoutJob::default();
                            let mono = |c: Color32| egui::TextFormat { font_id: FontId::monospace(12.5), color: c, ..Default::default() };
                            job.append(&format!("{:>8}  ", hit.line + 1), 0.0, mono(fg.gamma_multiply(0.4)));
                            job.append(&hit.preview[0], 0.0, mono(fg.gamma_multiply(0.75)));
                            job.append(&hit.preview[1], 0.0, egui::TextFormat { background: self.s.t.matches, ..mono(fg) });
                            job.append(&hit.preview[2], 0.0, mono(fg.gamma_multiply(0.75)));
                            if ui.add(egui::Label::new(job).truncate().sense(Sense::click())).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                                clicked = Some((fh.target.clone(), hit.range.clone()));
                            }
                        }
                    }
                }
            });
        }
        if s.running() {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
        }
        if close {
            self.results_open = false;
        }
        if let Some((t, r)) = clicked {
            self.jump(t, r);
        }
    }

    fn tree(&mut self, ui: &mut egui::Ui) {
        let Some(root) = self.folder.clone() else {
            ui.weak("No folder open");
            if ui.button("Open folder…").clicked() {
                self.open_folder();
            }
            return;
        };
        ui.horizontal(|ui| {
            ui.label(RichText::new(root.file_name().map_or(root.to_string_lossy(), |n| n.to_string_lossy())).strong()).on_hover_text(root.display().to_string());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("Refresh").on_hover_text("Refresh").clicked() {
                    self.dir_cache.clear();
                }
            });
        });
        ui.separator();
        let mut open = None;
        egui::ScrollArea::both().auto_shrink(false).show(ui, |ui| self.dir_ui(ui, &root, &mut open));
        if let Some(p) = open {
            self.open_path(p);
        }
    }

    fn dir_ui(&mut self, ui: &mut egui::Ui, dir: &Path, open: &mut Option<PathBuf>) {
        let entries = self
            .dir_cache
            .entry(dir.to_path_buf())
            .or_insert_with(|| {
                let mut v: Vec<(String, PathBuf, bool)> = std::fs::read_dir(dir)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path(), e.file_type().is_ok_and(|t| t.is_dir())))
                    .collect();
                v.sort_by_key(|(n, _, d)| (!d, n.to_lowercase()));
                v
            })
            .clone();
        let current = self.tabs[self.cur()].path.clone();
        for (name, path, is_dir) in entries {
            if is_dir {
                egui::CollapsingHeader::new(&name).id_salt(&path).show(ui, |ui| self.dir_ui(ui, &path, open));
            } else if ui.selectable_label(current.as_ref() == Some(&path), &name).clicked() {
                *open = Some(path);
            }
        }
    }

    /// Help > Check for updates: what the check found, and the way to install it safely.
    fn update_window(&mut self, ctx: &egui::Context) {
        let Some(u) = self.updater.clone() else { return };
        let state = u.state();
        let mut open = self.update_open;
        let (mut install, mut again, mut restart) = (None, false, false);
        let unsaved = self.tabs.iter().any(|t| t.modified);
        egui::Window::new("Updates").open(&mut open).collapsible(false).resizable(false).anchor(Align2::CENTER_TOP, [0.0, 80.0]).show(ctx, |ui| {
            ui.set_width(380.0);
            ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
            let current = update::Version::current();
            match &state {
                updater::State::Checking => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Checking GitHub for a newer te…");
                    });
                }
                updater::State::UpToDate(v) => {
                    ui.label(format!("te {v} is the latest version."));
                }
                updater::State::Available(r) => {
                    ui.label(RichText::new(format!("te {} is available", r.version)).strong());
                    ui.weak(format!("You have {current}. The download is checked against te's signature before anything changes."));
                    if !r.notes.trim().is_empty() {
                        egui::ScrollArea::vertical().max_height(180.0).show(ui, |ui| {
                            ui.label(r.notes.trim());
                        });
                    }
                    ui.horizontal(|ui| {
                        if ui.button("Download and install").clicked() {
                            install = Some(r.clone());
                        }
                        if ui.button("Release page").clicked() {
                            open_url(&r.page);
                        }
                    });
                }
                updater::State::NoBuild(r) => {
                    ui.label(format!("te {} is out, but without a download te can install itself.", r.version));
                    if ui.button("Release page").clicked() {
                        open_url(&r.page);
                    }
                }
                updater::State::Downloading { version, done, total } => {
                    ui.label(format!("Downloading te {version}…"));
                    let p = if *total > 0 { *done as f32 / *total as f32 } else { 0.0 };
                    ui.add(egui::ProgressBar::new(p.min(1.0)).show_percentage());
                }
                updater::State::Testing(v) => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(format!("Signature and checksum OK. Testing te {v} before installing it…"));
                    });
                }
                updater::State::Installed(v) => {
                    ui.label(RichText::new(format!("te {v} is installed.")).strong());
                    ui.weak("It starts the next time you open te. The previous version is kept as te.old.exe until then.");
                    if unsaved {
                        ui.weak("Save your work, then restart.");
                    }
                    restart = ui.add_enabled(!unsaved, egui::Button::new("Restart te now")).clicked();
                }
                updater::State::Failed(e) => {
                    ui.label(format!("Couldn't update: {e}"));
                    ui.weak("Nothing was changed.");
                    ui.horizontal(|ui| {
                        again = ui.button("Try again").clicked();
                        if ui.button("Release page").clicked() {
                            open_url(update::RELEASES_PAGE);
                        }
                    });
                }
            }
        });
        self.update_open = open;
        if matches!(state, updater::State::Checking | updater::State::Downloading { .. } | updater::State::Testing(_)) {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
        if let Some(r) = install {
            u.install(ctx, r);
        }
        if again {
            self.updater = Some(updater::Updater::check(ctx));
        }
        if restart
            && dialogs()
            && let Ok(exe) = std::env::current_exe().map(|e| e.with_file_name(update::PROGRAM))
            && std::process::Command::new(exe).spawn().is_ok()
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    /// File > Split into parts: cut the current document into numbered files of at most N bytes.
    fn split_window(&mut self, ctx: &egui::Context) {
        let mut open = self.split_open;
        let (mut go, mut pick_dir, mut open_dir) = (false, false, None);
        let e = &self.tabs[self.cur()];
        let (len, name) = (e.doc.len(), e.name());
        let dir = self.split_dir.clone().or_else(|| e.path.as_ref().and_then(|p| p.parent()).map(Path::to_path_buf));
        let max = (self.split_size * split::UNITS[self.split_unit].1).round().max(1.0) as usize;
        egui::Window::new("Split into parts").open(&mut open).collapsible(false).resizable(false).anchor(Align2::CENTER_TOP, [0.0, 80.0]).show(ctx, |ui| {
            ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
            if let Some(job) = &self.split_job {
                let done = job.done.load(Ordering::Relaxed);
                ui.label(format!("Writing parts… {} of {}", human_size(done), human_size(job.total)));
                ui.add(egui::ProgressBar::new(done as f32 / job.total.max(1) as f32).desired_width(340.0).show_percentage());
                if ui.button("Cancel").on_hover_text("Stops and deletes the parts written so far").clicked() {
                    job.cancel();
                }
                return;
            }
            ui.label(RichText::new(format!("{name}  ·  {}", human_size(len))).strong());
            ui.horizontal(|ui| {
                ui.label("Each part at most");
                ui.add(egui::DragValue::new(&mut self.split_size).range(1.0..=1e12).speed(1.0).max_decimals(3));
                egui::ComboBox::from_id_salt("split_unit").width(70.0).selected_text(split::UNITS[self.split_unit].0).show_ui(ui, |ui| {
                    for (i, (unit, _)) in split::UNITS.iter().enumerate() {
                        ui.selectable_value(&mut self.split_unit, i, *unit);
                    }
                });
            });
            ui.checkbox(&mut self.split_lines, "Cut after a full line (no line is broken between two files)");
            ui.weak("1 KB = 1,000 bytes and 1 MB = 1,000,000 bytes, so parts fit upload limits either way.");
            ui.horizontal(|ui| {
                ui.label("Save to");
                ui.add(egui::Label::new(dir.as_ref().map_or("choose a folder".into(), |d| d.display().to_string())).truncate());
                pick_dir = ui.small_button("Change…").clicked();
            });
            let est = split::estimate(len, max);
            if est > split::MAX_PARTS {
                ui.colored_label(Color32::from_rgb(0xff, 0x6b, 0x6b), format!("That would be {est} files; the most is {}. Choose a bigger size.", split::MAX_PARTS));
            } else if len > 0 {
                let names = if est > 1 { format!("{} … {}", split::part_name(&name, 1, est), split::part_name(&name, est, est)) } else { split::part_name(&name, 1, est) };
                ui.label(format!("About {est} file{}: {names}", if est == 1 { "" } else { "s" }));
            } else {
                ui.weak("This document is empty (or still opening).");
            }
            if let Some((n, d)) = &self.split_done {
                ui.horizontal(|ui| {
                    ui.label(format!("Done: {n} files written."));
                    if ui.small_button("Open folder").clicked() {
                        open_dir = Some(d.clone());
                    }
                });
            }
            go = ui.add_enabled(len > 0 && dir.is_some() && est <= split::MAX_PARTS, egui::Button::new("Split")).clicked();
        });
        self.split_open = open;
        if pick_dir && dialogs() && let Some(d) = rfd::FileDialog::new().pick_folder() {
            self.split_dir = Some(d);
        }
        if let Some(d) = open_dir.filter(|_| dialogs()) {
            let _ = std::process::Command::new("explorer").arg(d).spawn();
        }
        let Some(dir) = dir.filter(|_| go) else { return };
        let est = split::estimate(len, max);
        if (1..=est).any(|i| dir.join(split::part_name(&name, i, est)).exists()) {
            if !dialogs() {
                return;
            }
            let replace = rfd::MessageDialog::new()
                .set_title("te")
                .set_description("Part files with these names already exist in that folder. Replace them?")
                .set_buttons(rfd::MessageButtons::YesNo)
                .show();
            if replace != rfd::MessageDialogResult::Yes {
                return;
            }
        }
        self.split_done = None;
        self.split_job = Some(split::start(self.tabs[self.cur()].doc.clone(), dir, name, max, self.split_lines));
    }

    fn goto_window(&mut self, ctx: &egui::Context) {
        let focus = self.focus_find;
        let mut go = None;
        if let Some(q) = &mut self.goto {
            egui::Window::new("goto").title_bar(false).resizable(false).anchor(Align2::CENTER_TOP, [0.0, 60.0]).show(ctx, |ui| {
                let r = ui.add(TextEdit::singleline(q).hint_text("Go to line").desired_width(180.0));
                if focus {
                    r.request_focus();
                }
                if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                    go = Some(q.trim().parse::<usize>().ok());
                }
            });
        }
        if let Some(n) = go {
            if let Some(n) = n {
                self.ed().goto_line(n);
            }
            self.goto = None;
        }
    }

    fn panes(&mut self, ui: &mut egui::Ui) {
        let (fg, theme) = (self.s.t.fg, self.s.t);
        let hl = if self.find_open && !self.query.text.is_empty() {
            if self.highlight.as_ref().is_none_or(|(q, _)| q.text != self.query.text || q.case != self.query.case || q.word != self.query.word || q.regex != self.query.regex) {
                self.highlight = self.query.build().ok().map(|re| (self.query.clone(), re));
            }
            self.highlight.as_ref().map(|(_, re)| re.clone())
        } else {
            None
        };
        let font = FontId::new(self.s.size, FontFamily::Name("user".into()));
        let n = self.panes.len();
        self.pane_find.resize(n, String::new());
        self.pane_re.resize(n, (String::new(), None));
        let area = ui.max_rect();
        if self.splits.len() != equal_splits(n).len() {
            self.splits = equal_splits(n);
        }
        let rects = pane_rects(area, n, &self.splits, self.split_y);
        self.pane_rects = rects.clone();
        let dragging = ui.ctx().input(|i| !i.raw.hovered_files.is_empty());
        let drop_pane = if dragging && n > 1 { os_cursor(ui.ctx()).and_then(|c| rects.iter().position(|r| r.contains(c))) } else { None };
        if dragging {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(30));
        }
        for (p, r) in rects.into_iter().enumerate() {
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(r.shrink(if n > 1 { 1.0 } else { 0.0 })).id_salt(("pane", p)));
            let tab = self.panes[p];
            if n > 1 && self.pane_header(&mut child, p, tab) {
                self.active = p;
            }
            // A pane's own quick search wins over the main find bar's highlight. Compiled only
            // when its text changes, not every frame.
            if self.pane_re[p].0 != self.pane_find[p] {
                self.pane_re[p] = (self.pane_find[p].clone(), Query { text: self.pane_find[p].clone(), ..Default::default() }.build().ok());
            }
            let pane_re = self.pane_re[p].1.clone();
            let view = View { font: font.clone(), theme, gutter: self.s.gutter, spacing: self.s.spacing, wrap: self.s.wrap, highlight: pane_re.as_ref().or(hl.as_ref()), whitespace: self.s.whitespace };
            let ed = &mut self.tabs[tab];
            let vs = self.views.entry((p, ed.id)).or_insert(PaneView { top: ed.top, scroll_x: ed.scroll_x });
            let resp = ed.draw(&mut child, &view, p == self.active, vs);
            if resp.secondary_clicked() {
                self.active = p;
            }
            resp.context_menu(|ui| self.editor_menu(ui));
            // `clicked` too: a fast click can press and release within one frame.
            if (resp.is_pointer_button_down_on() || resp.clicked()) && self.active != p {
                self.active = p;
            }
            if n > 1 {
                ui.painter().rect_stroke(r, 0.0, (1.0, fg.gamma_multiply(0.12)), egui::StrokeKind::Inside);
            }
            if drop_pane == Some(p) {
                ui.painter().rect_filled(r.shrink(2.0), 6.0, theme.selection);
                ui.painter().rect_stroke(r.shrink(2.0), 6.0, (2.0, fg), egui::StrokeKind::Inside);
                ui.painter().text(r.center(), Align2::CENTER_CENTER, format!("Drop into {}", pane_name(n, p).to_lowercase()), FontId::proportional(18.0), fg);
            }
        }
        self.dividers(ui, area, n);
    }

    /// A split pane's header: its file name and its own quick search (separate from the main find
    /// bar; case-insensitive, Enter / Shift+Enter or the arrows step through matches).
    /// Returns true when the pane should become the active one.
    fn pane_header(&mut self, ui: &mut egui::Ui, p: usize, tab: usize) -> bool {
        let (fg, active) = (self.s.t.fg, p == self.active);
        let (mut step, mut activate) = (None, false);
        let w = ui.available_width();
        let head = ui
            .allocate_ui_with_layout(vec2(w, 26.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.add_space(8.0);
                let t = &self.tabs[tab];
                let name = format!("{}{}", t.name(), if t.modified { " •" } else { "" });
                ui.label(RichText::new(name).size(12.0).color(if active { fg } else { fg.gamma_multiply(0.5) }));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add_space(6.0);
                    if ui.small_button(">").on_hover_text("Next match in this pane (Enter)").clicked() {
                        step = Some(true);
                    }
                    if ui.small_button("<").on_hover_text("Previous match in this pane (Shift+Enter)").clicked() {
                        step = Some(false);
                    }
                    let r = ui.add(TextEdit::singleline(&mut self.pane_find[p]).hint_text("Search this pane").desired_width((w * 0.4).clamp(80.0, 240.0)));
                    if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                        step = Some(!ui.input(|i| i.modifiers.shift));
                        r.request_focus();
                    }
                    activate |= r.has_focus();
                });
            })
            .response
            .rect;
        if active {
            ui.painter().rect_filled(Rect::from_min_max(pos2(head.left(), head.bottom() - 2.0), head.right_bottom()), 0.0, fg.gamma_multiply(0.6));
        }
        if let Some(forward) = step {
            match (Query { text: self.pane_find[p].clone(), ..Default::default() }).build() {
                Ok(re) => {
                    self.tabs[tab].find_next(&re, forward);
                }
                Err(e) => self.status = e,
            }
            activate = true;
        }
        activate
    }

    /// Drag a divider to resize the panes beside it; double-click one to make them equal again.
    fn dividers(&mut self, ui: &mut egui::Ui, area: Rect, n: usize) {
        if n < 2 {
            return;
        }
        let fg = self.s.t.fg;
        let mut reset = false;
        let mut drag = |ui: &mut egui::Ui, id: &str, handle: Rect, line: [egui::Pos2; 2], horizontal: bool| -> Option<f32> {
            let resp = ui.interact(handle, ui.scope_id().with(id), Sense::click_and_drag());
            if resp.hovered() || resp.dragged() {
                ui.ctx().set_cursor_icon(if horizontal { egui::CursorIcon::ResizeHorizontal } else { egui::CursorIcon::ResizeVertical });
                ui.painter().line_segment(line, (2.0, fg.gamma_multiply(0.55)));
            }
            reset |= resp.double_clicked();
            resp.dragged().then(|| resp.interact_pointer_pos()).flatten().map(|p| if horizontal { (p.x - area.left()) / area.width() } else { (p.y - area.top()) / area.height() })
        };
        let k_max = self.splits.len();
        for k in 0..k_max {
            let x = area.left() + area.width() * self.splits[k];
            let handle = Rect::from_center_size(pos2(x, area.center().y), vec2(8.0, area.height()));
            if let Some(f) = drag(ui, &format!("vsplit{k}"), handle, [pos2(x, area.top()), pos2(x, area.bottom())], true) {
                // Keep every pane at least 120 points wide.
                let m = 120.0 / area.width();
                let lo = if k == 0 { 0.0 } else { self.splits[k - 1] } + m;
                let hi = if k + 1 < k_max { self.splits[k + 1] } else { 1.0 } - m;
                if lo < hi {
                    self.splits[k] = f.clamp(lo, hi);
                }
            }
        }
        if n == 4 {
            let y = area.top() + area.height() * self.split_y;
            let handle = Rect::from_center_size(pos2(area.center().x, y), vec2(area.width(), 8.0));
            if let Some(f) = drag(ui, "hsplit", handle, [pos2(area.left(), y), pos2(area.right(), y)], false) {
                let m = 80.0 / area.height();
                if m < 0.5 {
                    self.split_y = f.clamp(m, 1.0 - m);
                }
            }
        }
        if reset {
            self.splits = equal_splits(n);
            self.split_y = 0.5;
        }
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        let fg = self.s.t.fg;
        ui.horizontal_centered(|ui| {
            let dim = |t: String| RichText::new(t).size(12.0).color(fg.gamma_multiply(0.55));
            let e = &self.tabs[self.cur()];
            let left = if let Some(j) = &self.split_job {
                format!("Splitting… {}%", j.done.load(Ordering::Relaxed) * 100 / j.total.max(1))
            } else if e.is_finding() {
                "Searching… (Esc to cancel)".to_string()
            } else if self.status.is_empty() {
                e.path.as_ref().map_or(e.name(), |p| p.display().to_string())
            } else {
                self.status.clone()
            };
            ui.add(egui::Label::new(dim(left)).truncate());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let (line, col) = e.line_col();
                ui.label(dim(format!(
                    "Ln {line}, Col {col}   ·   {} lines   ·   {}   ·   {}   ·   {}   ·   {} tabs",
                    e.doc.line_count(),
                    human_size(e.doc.len()),
                    if e.doc.crlf { "CRLF" } else { "LF" },
                    e.doc.enc.name(),
                    self.tabs.len()
                )));
            });
        });
    }

    fn settings(&mut self, ctx: &egui::Context) {
        let mut open = self.settings_open;
        egui::Window::new("Appearance").open(&mut open).collapsible(false).resizable(false).anchor(Align2::RIGHT_TOP, [-16.0, 70.0]).show(ctx, |ui| {
            ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
            ui.horizontal(|ui| {
                for (i, name) in ["Colours", "Font & size", "Profiles"].into_iter().enumerate() {
                    ui.selectable_value(&mut self.look_tab, i, name);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Reset to defaults").on_hover_text("Default colours, font and sizes (recent files are kept)").clicked() {
                        let recent = std::mem::take(&mut self.s.recent);
                        self.s = Settings::default();
                        self.s.recent = recent;
                        apply_font(ctx, "");
                        self.status = "Appearance reset to defaults".into();
                    }
                });
            });
            ui.separator();
            match self.look_tab {
                0 => self.colours_tab(ui),
                1 => self.font_tab(ui, ctx),
                _ => self.profiles_tab(ui, ctx),
            }
        });
        self.settings_open = open;
    }

    fn colours_tab(&mut self, ui: &mut egui::Ui) {
        let dim = self.s.t.fg.gamma_multiply(0.5);
        ui.label(RichText::new("Presets").size(11.0).color(dim));
        ui.horizontal_wrapped(|ui| {
            for (i, (name, _, _)) in THEMES.iter().enumerate() {
                let t = preset(i);
                let b = egui::Button::new(RichText::new(*name).color(if *name == "Sharingan" { t.cursor } else { t.fg }).size(12.0)).fill(t.bg).corner_radius(6);
                if ui.add(b).clicked() {
                    self.s.t = t;
                }
            }
        });
        ui.add_space(4.0);
        ui.label(RichText::new("Click a colour to change it").size(11.0).color(dim));
        let (bg, fg) = (self.s.t.bg, self.s.t.fg);
        let mut pick = None;
        egui::Grid::new("slots").num_columns(4).spacing([10.0, 8.0]).show(ui, |ui| {
            for (i, (label, _, c)) in self.s.t.slots().into_iter().enumerate() {
                let (r, resp) = ui.allocate_exact_size(vec2(44.0, 20.0), Sense::click());
                // Painted over the background so see-through parts look as they will in the editor.
                ui.painter().rect_filled(r, 4.0, bg);
                ui.painter().rect_filled(r, 4.0, *c);
                ui.painter().rect_stroke(r, 4.0, (1.0, fg.gamma_multiply(if resp.hovered() { 0.9 } else { 0.35 })), egui::StrokeKind::Inside);
                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    pick = Some(i);
                }
                ui.label(label);
                if i % 2 == 1 {
                    ui.end_row();
                }
            }
        });
        if let Some(i) = pick
            && let Some((_, _, c)) = self.s.t.slots().into_iter().nth(i)
            && dialogs()
            && let Some(new) = pick_color(*c, &mut self.s.custom)
        {
            *c = new;
        }
    }

    fn font_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        egui::Grid::new("sizes").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
            ui.label("Size");
            ui.add(egui::Slider::new(&mut self.s.size, 6.0..=96.0).step_by(0.5));
            ui.end_row();
            ui.label("Line spacing");
            ui.add(egui::Slider::new(&mut self.s.spacing, 1.0..=2.5).step_by(0.05));
            ui.end_row();
            ui.label("Line numbers");
            ui.checkbox(&mut self.s.gutter, "");
            ui.end_row();
        });
        ui.separator();
        ui.label(format!("Font — {}", self.s.font));
        if self.fonts.is_empty() {
            self.fonts = all_fonts();
        }
        ui.horizontal(|ui| {
            ui.add(TextEdit::singleline(&mut self.font_filter).hint_text("Search fonts…").desired_width(180.0));
            if ui.small_button("Fonts folder").on_hover_text("Drop .ttf / .otf files here, then Refresh").clicked() {
                let dir = user_fonts_dir();
                let _ = std::fs::create_dir_all(&dir);
                if dialogs() {
                    let _ = std::process::Command::new("explorer").arg(dir).spawn();
                }
            }
            if ui.small_button("Refresh").clicked() {
                self.fonts.clear();
            }
        });
        let filter = self.font_filter.to_lowercase();
        let mut pick = None;
        egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
            let mut group = "";
            for (g, name, path) in self.fonts.iter().filter(|f| f.1.to_lowercase().contains(&filter)) {
                if *g != group {
                    group = g;
                    ui.add_space(4.0);
                    ui.label(RichText::new(*g).size(11.0).color(self.s.t.fg.gamma_multiply(0.45)));
                }
                let mut text = RichText::new(name);
                if path.starts_with("bundled:") {
                    text = text.family(FontFamily::Name(name.as_str().into())).size(16.0);
                }
                if ui.selectable_label(*name == self.s.font, text).clicked() {
                    pick = Some((name.clone(), path.clone()));
                }
            }
        });
        if let Some((name, path)) = pick {
            if !apply_font(ctx, &path) {
                self.status = format!("Can't read font \"{name}\", using built-in");
            }
            self.s.font = name;
            self.s.font_path = path;
        }
    }

    fn profiles_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.label(RichText::new("Save the current colours, font and sizes under a name, and load them back any time. Profiles are files in the profiles folder next to te.exe, so they travel with it.").size(11.0).color(self.s.t.fg.gamma_multiply(0.5)));
        ui.horizontal(|ui| {
            let r = ui.add(TextEdit::singleline(&mut self.profile_name).hint_text("Profile name").desired_width(220.0));
            let name: String = self.profile_name.trim().chars().filter(|c| c.is_alphanumeric() || " -_".contains(*c)).collect();
            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            if (ui.add_enabled(!name.is_empty(), egui::Button::new("Save")).clicked() || enter) && !name.is_empty() {
                let _ = std::fs::create_dir_all(profiles_dir());
                self.status = match std::fs::write(profiles_dir().join(format!("{name}.cfg")), self.s.style()) {
                    Ok(()) => format!("Profile \"{name}\" saved"),
                    Err(e) => format!("Couldn't save profile: {e}"),
                };
                self.profiles = None;
            }
        });
        let list = self.profiles.get_or_insert_with(list_profiles).clone();
        if list.is_empty() {
            ui.weak("No saved profiles yet");
        }
        let (mut load, mut delete) = (None, None);
        egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
            for name in &list {
                ui.horizontal(|ui| {
                    ui.label(name);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Delete").clicked() {
                            delete = Some(name.clone());
                        }
                        if ui.small_button("Load").clicked() {
                            load = Some(name.clone());
                        }
                    });
                });
            }
        });
        if let Some(name) = load {
            match std::fs::read_to_string(profiles_dir().join(format!("{name}.cfg"))) {
                Ok(text) => {
                    self.s.apply(&text);
                    self.status = if apply_font(ctx, &self.s.font_path) { format!("Profile \"{name}\" loaded") } else { format!("Profile \"{name}\" loaded, but its font is missing; using built-in") };
                    self.profile_name = name;
                }
                Err(e) => self.status = format!("Couldn't load profile: {e}"),
            }
        }
        if let Some(name) = delete.filter(|_| dialogs()) {
            let sure = rfd::MessageDialog::new()
                .set_title("te")
                .set_description(format!("Delete the profile \"{name}\"?"))
                .set_buttons(rfd::MessageButtons::YesNo)
                .show();
            if sure == rfd::MessageDialogResult::Yes {
                let _ = std::fs::remove_file(profiles_dir().join(format!("{name}.cfg")));
                self.profiles = None;
            }
        }
    }

    fn sync_visuals(&mut self, ctx: &egui::Context) {
        let t = self.s.t;
        if self.visuals_for == Some(t) {
            return;
        }
        self.visuals_for = Some(t);
        let (bg, fg) = (t.bars, t.fg);
        let dark = (0.299 * bg.r() as f32 + 0.587 * bg.g() as f32 + 0.114 * bg.b() as f32) < 128.0;
        let lift = |t: f32| {
            let to = if dark { 255.0 } else { 0.0 };
            let m = |c: u8| (c as f32 + (to - c as f32) * t) as u8;
            Color32::from_rgb(m(bg.r()), m(bg.g()), m(bg.b()))
        };
        let mut v = if dark { egui::Visuals::dark() } else { egui::Visuals::light() };
        v.panel_fill = bg;
        v.window_fill = lift(0.06);
        v.extreme_bg_color = lift(0.10);
        v.faint_bg_color = lift(0.04);
        v.override_text_color = Some(fg);
        v.window_stroke = egui::Stroke::new(1.0, lift(0.15));
        v.selection.bg_fill = t.selection;
        v.widgets.inactive.weak_bg_fill = lift(0.07);
        v.widgets.hovered.weak_bg_fill = lift(0.13);
        v.widgets.active.weak_bg_fill = lift(0.18);
        ctx.set_visuals(v);
    }
}

impl eframe::App for App {
    /// A bug in one frame must not take unsaved work down with it: the panic is written to
    /// te-crash.log (by the hook in `main`), that frame is dropped, and te keeps running.
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.guarded_frame(ui);
    }

    /// Called after the close was accepted and before the GPU teardown, which can hang: settings
    /// and the session are already written, so leave now.
    fn on_exit(&mut self) {
        self.stop_search();
        quit_now();
    }
}

impl App {
    /// One frame, with any panic caught inside egui's frame so egui itself stays consistent.
    fn guarded_frame(&mut self, ui: &mut egui::Ui) {
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.frame(ui))).is_err() {
            self.status = "te hit an internal error (details in te-crash.log next to te.exe). Your text is safe: save your work.".into();
        }
    }

    fn frame(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        self.sync_visuals(&ctx);
        // Every 2 s, look for files other programs changed (te repaints to check while idle).
        let check_disk = self.disk_checked.elapsed() >= std::time::Duration::from_secs(2);
        if check_disk {
            self.disk_checked = std::time::Instant::now();
        }
        if self.tabs.iter().any(|t| t.path.is_some()) {
            ctx.request_repaint_after(std::time::Duration::from_secs(2));
        }
        for i in 0..self.tabs.len() {
            if let Some(p) = self.tabs[i].poll() {
                self.add_recent(&p);
            }
            self.tabs[i].poll_find();
            if check_disk {
                self.tabs[i].check_disk();
            }
            if let Some(m) = self.tabs[i].msg.take() {
                self.status = m;
            }
        }

        if ctx.input(|i| i.viewport().close_requested()) {
            self.close_requested(&ctx);
        }
        let dropped = ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect::<Vec<_>>());
        if !dropped.is_empty()
            && let Some(p) = os_cursor(&ctx).and_then(|c| self.pane_rects.iter().position(|r| r.contains(c)))
        {
            self.active = p;
        }
        for p in dropped {
            if p.is_dir() { self.set_folder(p) } else { self.open_path(p) }
        }
        self.shortcuts(&ctx);
        if self.split_job.as_ref().is_some_and(|j| j.is_finished()) {
            let job = self.split_job.take().unwrap();
            let dir = job.dir.clone();
            self.status = match job.join() {
                Ok(parts) => {
                    let msg = format!("Split into {} files in {}", parts.len(), dir.display());
                    self.split_done = Some((parts.len(), dir));
                    msg
                }
                Err(e) if e == "cancelled" => "Split cancelled; no part files left behind".into(),
                Err(e) => format!("Split failed: {e}; no part files left behind"),
            };
        }
        if self.tabs.iter().any(|t| t.is_finding()) || self.split_job.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }

        let title = { let e = &self.tabs[self.cur()]; format!("{}{} — te", if e.modified { "• " } else { "" }, e.name()) };
        if title != self.title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }

        let (bg, bars) = (self.s.t.bg, self.s.t.bars);
        let bar = |m: i8| Frame::NONE.fill(bars).inner_margin(egui::Margin::symmetric(m, 3));
        egui::Panel::top("menu").frame(bar(8)).show(ui, |ui| self.menu_bar(ui));
        egui::Panel::top("tabs").frame(bar(8)).show(ui, |ui| self.tab_bar(ui));
        if self.find_open {
            egui::Panel::top("find").frame(bar(10)).show(ui, |ui| self.find_bar(ui));
        }
        if self.tabs[self.cur()].disk_changed {
            egui::Panel::top("disk").frame(bar(10)).show(ui, |ui| self.disk_bar(ui));
        }
        egui::Panel::bottom("status").exact_size(24.0).frame(bar(12)).show(ui, |ui| self.status_bar(ui));
        if self.results_open {
            egui::Panel::bottom("results").resizable(true).default_size(220.0).frame(bar(10)).show(ui, |ui| self.results(ui));
        }
        if self.tree_open {
            egui::Panel::left("tree").resizable(true).default_size(240.0).frame(bar(8)).show(ui, |ui| self.tree(ui));
        }
        egui::CentralPanel::no_frame().frame(Frame::NONE.fill(bg)).show(ui, |ui| self.panes(ui));
        self.goto_window(&ctx);
        if self.split_open {
            self.split_window(&ctx);
        }
        if self.update_open {
            self.update_window(&ctx);
        }
        if self.settings_open {
            self.settings(&ctx);
        }
        self.focus_find = false;

        let cfg = self.s.serialize();
        if cfg != self.saved_cfg {
            let _ = std::fs::write(Settings::path(), &cfg);
            self.saved_cfg = cfg;
        }
        self.save_session(&ctx, false);
    }
}

/// Panics are otherwise silent (no console in the release build): append each one, with the
/// source line it came from, to te-crash.log next to te.exe.
fn log_panics() {
    use std::sync::atomic::AtomicUsize;
    static LOGGED: AtomicUsize = AtomicUsize::new(0);
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // A bug that fires every frame would fill the disk; the first few say everything.
        if LOGGED.fetch_add(1, Ordering::Relaxed) < 20 {
            let payload = info.payload();
            let msg = payload.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| payload.downcast_ref::<String>().cloned()).unwrap_or_default();
            let at = info.location().map_or(String::new(), |l| format!("{}:{}", l.file(), l.line()));
            let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
            crash_log(&format!("[unix {secs}] te {} panicked at {at}: {msg}", env!("CARGO_PKG_VERSION")));
        }
        default_hook(info);
    }));
}

/// Appends one line to te-crash.log next to te.exe.
fn crash_log(line: &str) {
    let path = std::env::current_exe().unwrap_or_default().with_file_name("te-crash.log");
    let _ = std::fs::OpenOptions::new().create(true).append(true).open(path).and_then(|mut f| std::io::Write::write_all(&mut f, format!("{line}\n").as_bytes()));
}

/// Opens a web page in the default browser.
fn open_url(url: &str) {
    if dialogs() {
        let _ = std::process::Command::new("explorer").arg(url).spawn();
    }
}

/// `te --self-test`: what an update runs on the new program before it replaces the old one.
/// Exercises the parts a broken build would trip over, without opening a window.
fn self_test() -> Result<(), String> {
    for (_, name, bytes) in BUNDLED {
        skrifa::FontRef::from_index(bytes, 0).map_err(|e| format!("built-in font {name} is damaged: {e}"))?;
    }
    if LOGO.len() != 128 * 128 * 4 {
        return Err("the logo is damaged".into());
    }
    let dir = std::env::temp_dir().join(format!("te-self-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let file = dir.join("check.json");
    let result = (|| {
        std::fs::write(&file, br#"{"a":[1,2,{"b":"c"}]}"#).map_err(|e| e.to_string())?;
        let mut e = Editor::open(0, file.clone());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while e.poll().is_none() {
            if std::time::Instant::now() > deadline || e.msg.is_some() {
                return Err(format!("opening a file failed: {:?}", e.msg));
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        e.select_all();
        e.transform("pretty", tools::FORMAT[0].1[0].1);
        let re = Query { text: "\"b\"".into(), case: true, ..Default::default() }.build()?;
        if !e.find_next(&re, true) || !e.save(false) {
            return Err(format!("editing failed: {:?}", e.msg));
        }
        while e.poll().is_none() {
            if std::time::Instant::now() > deadline {
                return Err("reopening after save failed".into());
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let saved = std::fs::read_to_string(&file).map_err(|e| e.to_string())?;
        if !saved.contains("\n    \"a\": [") {
            return Err("save wrote the wrong text".into());
        }
        // One frame of the real UI, headless.
        DIALOGS.store(false, Ordering::Relaxed);
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        app.open_path(file.clone());
        for _ in 0..3 {
            let _ = ctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1200.0, 760.0))), ..Default::default() }, |ui| app.frame(ui));
        }
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&dir);
    result
}

/// Command-line modes that run without a window. Returns the exit code, or None to start the GUI.
fn command_line() -> Option<i32> {
    // args() would panic on a file name that isn't valid Unicode (possible on Windows).
    let arg = std::env::args_os().nth(1)?;
    let say = |line: String| {
        use std::io::Write;
        let _ = writeln!(std::io::stdout(), "{line}");
    };
    match arg.to_str()? {
        "--self-test" => Some(match self_test() {
            Ok(()) => {
                say(format!("te {} self-test ok", env!("CARGO_PKG_VERSION")));
                0
            }
            Err(e) => {
                eprintln!("self-test failed: {e}");
                1
            }
        }),
        "--install-update" => {
            attach_console();
            Some(match updater::install_from_command_line() {
                Ok(msg) => {
                    say(msg);
                    0
                }
                Err(e) => {
                    eprintln!("update failed: {e}");
                    1
                }
            })
        }
        "--version" => {
            attach_console();
            say(format!("te {}", env!("CARGO_PKG_VERSION")));
            Some(0)
        }
        _ => None,
    }
}

/// Ends te at once. `std::process::exit` runs Windows' exit cleanup, which can deadlock in the
/// graphics driver and leave a windowless te running (holding the session); terminating skips it.
/// Only for after settings and the session are written: nothing else is flushed.
fn quit_now() -> ! {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn TerminateProcess(process: isize, code: u32) -> i32;
    }
    // SAFETY: plain Win32 calls on our own process.
    unsafe { TerminateProcess(GetCurrentProcess(), 0) };
    std::process::exit(0) // not reached
}

/// te is a window program, so it has no console of its own; borrow the one it was started from,
/// if any, so command-line modes can be read.
fn attach_console() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn AttachConsole(pid: u32) -> i32;
    }
    // SAFETY: plain Win32 call; ATTACH_PARENT_PROCESS.
    unsafe { AttachConsole(u32::MAX) };
}

fn main() -> eframe::Result {
    updater::remember_program();
    log_panics();
    if let Some(code) = command_line() {
        std::process::exit(code);
    }
    // Set on the second try, after DirectX 12 could not open the window.
    const FALLBACK: &str = "TE_RENDER_FALLBACK";
    let fallback = std::env::var_os(FALLBACK).is_some();
    let icon = egui::IconData { rgba: LOGO.to_vec(), width: 128, height: 128 };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("te")
            .with_inner_size(Vec2::new(1200.0, 760.0))
            .with_drag_and_drop(true)
            .with_icon(Arc::new(icon)),
        renderer: eframe::Renderer::Wgpu,
        // DX12 only, on the integrated GPU: a text editor shouldn't wake the discrete GPU or load every driver.
        wgpu_options: egui_wgpu::WgpuConfiguration {
            wgpu_setup: egui_wgpu::WgpuSetup::CreateNew(egui_wgpu::WgpuSetupCreateNew {
                instance_descriptor: egui_wgpu::wgpu::InstanceDescriptor {
                    backends: if fallback { egui_wgpu::wgpu::Backends::all() } else { egui_wgpu::wgpu::Backends::DX12 },
                    ..egui_wgpu::WgpuSetupCreateNew::without_display_handle().instance_descriptor
                },
                power_preference: if fallback { egui_wgpu::wgpu::PowerPreference::None } else { egui_wgpu::wgpu::PowerPreference::LowPower },
                // A text editor needs little GPU memory: don't reserve big blocks up front.
                device_descriptor: Arc::new(|_| egui_wgpu::wgpu::DeviceDescriptor {
                    label: Some("te"),
                    required_limits: egui_wgpu::wgpu::Limits { max_texture_dimension_2d: 8192, ..Default::default() },
                    memory_hints: egui_wgpu::wgpu::MemoryHints::MemoryUsage,
                    ..Default::default()
                }),
                ..egui_wgpu::WgpuSetupCreateNew::without_display_handle()
            }),
            ..Default::default()
        },
        ..Default::default()
    };
    let result = eframe::run_native("te", options, Box::new(|cc| Ok(Box::new(App::new(cc)))));
    // Without this, a graphics failure is a window that silently never appears.
    if let Err(e) = &result {
        crash_log(&format!("te {} could not open its window ({}): {e}", env!("CARGO_PKG_VERSION"), if fallback { "any graphics backend" } else { "DirectX 12" }));
        // A process can start its window system only once, so the retry is a fresh te.
        if !fallback
            && let Ok(exe) = std::env::current_exe()
            && std::process::Command::new(exe).args(std::env::args_os().skip(1)).env(FALLBACK, "1").spawn().is_ok()
        {
            return Ok(());
        }
        rfd::MessageDialog::new()
            .set_title("te")
            .set_level(rfd::MessageLevel::Error)
            .set_description(format!("te could not open its window: {e}\n\nDetails are in te-crash.log next to te.exe."))
            .show();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Without eframe's `clipboard` feature, copy/cut/paste silently do nothing (it is a default
    /// feature, and we turn defaults off to pick the renderer).
    #[test]
    fn clipboard_is_compiled_in() {
        let manifest = include_str!("../Cargo.toml");
        let eframe = manifest.lines().find(|l| l.starts_with("eframe")).unwrap();
        assert!(eframe.contains("\"clipboard\""), "eframe must keep the clipboard feature: {eframe}");
    }

    /// Closing te and starting it again brings back the same tabs: files, new tabs' unsaved text,
    /// names given to tabs, cursors and the split layout.
    #[test]
    fn dragging_a_tab_keeps_panes_on_their_tabs() {
        let ctx = egui::Context::default();
        let mut a = App::with_ctx(&ctx);
        for _ in 0..3 {
            a.new_tab();
        }
        let ids: Vec<u64> = a.tabs.iter().map(|t| t.id).collect();
        a.panes = vec![0, 2, 3];
        a.move_tab(0, 2);
        assert_eq!(a.tabs.iter().map(|t| t.id).collect::<Vec<_>>(), [ids[1], ids[2], ids[0], ids[3]]);
        assert_eq!(a.panes, [2, 1, 3]);
        a.move_tab(3, 0);
        assert_eq!(a.tabs[0].id, ids[3]);
        assert_eq!(a.panes.iter().map(|&p| a.tabs[p].id).collect::<Vec<_>>(), [ids[0], ids[2], ids[3]]);
    }

    #[test]
    fn session_round_trip() {
        let dir = std::env::temp_dir().join(format!("te-session-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("notes.txt");
        std::fs::write(&file, "line one\nline two\n").unwrap();
        let ctx = egui::Context::default();
        let session = dir.join("session");

        let mut a = App::with_ctx(&ctx);
        a.session = Some(session.clone());
        a.ed().insert(b"draft text", false); // tab 0: new, never saved
        a.tabs[0].title = Some("ideas".into());
        a.open_path(file.clone()); // tab 1
        a.new_tab(); // tab 2: empty and unnamed, not worth keeping
        a.set_layout(2);
        a.panes = vec![1, 0];
        assert!(a.save_session(&ctx, true));
        assert!(session.join(format!("{}.txt", a.tabs[0].id)).is_file());
        assert!(a.save_session(&ctx, true), "nothing changed: still kept");

        let mut b = App::with_ctx(&ctx);
        b.session = Some(session.clone());
        b.restore_session();
        let names: Vec<String> = b.tabs.iter().map(|e| e.name()).collect();
        assert_eq!(names, ["ideas", "notes.txt"]);
        assert_eq!(b.tabs[0].doc.bytes(0..b.tabs[0].doc.len()), b"draft text");
        assert!(b.tabs[0].modified && b.tabs[0].cursor == 10);
        assert_eq!(b.tabs[1].file(), Some(&file));
        assert_eq!(b.panes, [1, 0]);
        // Fresh ids never reuse a kept tab's, whose text file would be overwritten.
        assert!(b.next_id > b.tabs[0].id && b.tabs[1].id != b.tabs[0].id);

        // Saving a new tab to a file: its kept text goes; nothing stale is left behind.
        b.tabs[0].path = Some(dir.join("ideas.txt"));
        b.save_session(&ctx, true);
        let left: Vec<_> = std::fs::read_dir(&session).unwrap().flatten().map(|f| f.file_name()).collect();
        assert_eq!(left, ["tabs.json"]);

        // Only one window owns the session; a second one leaves it alone.
        let lock = lock_session(&session).unwrap();
        assert!(lock_session(&session).is_none());
        drop(lock);
        assert!(lock_session(&session).is_some());

        // A session folder that can't be written reports it, so closing asks about new tabs.
        let mut c = App::with_ctx(&ctx);
        c.session = Some(file.clone()); // a file, not a folder
        c.ed().insert(b"unsaved", false);
        assert!(!c.save_session(&ctx, true));
        assert!(c.status.contains("Couldn't remember"));

        // The background writer: a periodic save hands off to a thread and is taken in later.
        b.tabs[0].path = None;
        b.tabs[0].insert(b" more", false);
        b.session_at = std::time::Instant::now() - std::time::Duration::from_secs(5);
        assert!(!b.save_session(&ctx, false) && b.session_job.is_some());
        assert!(b.save_session(&ctx, true)); // waits for it
        assert!(b.session_job.is_none() && session.join(format!("{}.txt", b.tabs[0].id)).is_file());

        // A renamed tab offers its name to Save As; clearing the name follows the file again.
        let mut e = Editor::new(9);
        assert_eq!(e.name(), "untitled");
        e.title = Some("report.md".into());
        assert!(e.name() == "report.md" && !e.is_pristine());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_and_profiles() {
        // An old te.cfg with only bg/fg gets the other colours derived from them.
        let mut s = Settings::default();
        s.apply("bg=#102030ff\nfg=#e0e0e0ff\nsize=18\nrecent=C:/a.txt\n");
        let (bg, fg) = (Color32::from_hex("#102030ff").unwrap(), Color32::from_hex("#e0e0e0ff").unwrap());
        assert!(s.t == Theme::from_pair(bg, fg) && s.size == 18.0 && s.recent == ["C:/a.txt"]);
        // Out-of-range or garbage numbers from a hand-edited file or a shared profile are tamed.
        let mut wild = Settings::default();
        wild.apply("size=100000\nspacing=0\n");
        assert_eq!((wild.size, wild.spacing), (96.0, 1.0));
        wild.apply("size=NaN\nspacing=inf\n");
        assert_eq!((wild.size, wild.spacing), (96.0, 1.0));

        // A profile round-trips every colour, but leaves recent files alone.
        s.t.cursor = Color32::from_rgb(255, 0, 0);
        s.t.selection = Color32::from_rgba_unmultiplied(0, 128, 255, 60);
        s.font = "Orbitron".into();
        let profile = s.style();
        assert!(!profile.contains("recent="));
        let mut other = Settings::default();
        other.recent = vec!["keep".into()];
        other.apply(&profile);
        assert!(other.t == s.t && other.font == "Orbitron" && other.recent == ["keep"]);

        // The colour dialog's custom colours survive a save and reload of te.cfg.
        s.custom[3] = 0x00ff8800;
        let mut back = Settings::default();
        back.apply(&s.serialize());
        assert_eq!(back.custom[3], 0x00ff8800);

        assert_eq!(pane_name(4, 3), "Bottom-right pane");

        // Dividers: dragged fractions set each pane's width; the grid splits both ways.
        let area = Rect::from_min_size(pos2(0.0, 0.0), vec2(1000.0, 600.0));
        let w: Vec<f32> = pane_rects(area, 3, &[0.2, 0.9], 0.5).iter().map(|r| r.width()).collect();
        assert_eq!(w, [200.0, 700.0, 100.0]);
        let g = pane_rects(area, 4, &[0.25], 0.75);
        assert_eq!((g[0].size(), g[3].size()), (vec2(250.0, 450.0), vec2(750.0, 150.0)));
        assert_eq!(equal_splits(3), [1.0 / 3.0, 2.0 / 3.0]);
        assert!(equal_splits(1).is_empty() && equal_splits(4) == [0.5]);
    }

    /// Monkey test: thousands of frames of random keys, typing, clicks, drags, wheel, clipboard
    /// and window sizes (down to 0x0) through the real UI, headless. Any panic anywhere in te
    /// fails the test with where it happened.
    #[test]
    fn monkey() {
        use egui::{Event, Key as K, Modifiers as M, PointerButton, Pos2, RawInput};
        DIALOGS.store(false, Ordering::Relaxed);
        let panics = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = panics.clone();
        std::panic::set_hook(Box::new(move |info| {
            // Only this test's thread and te's own unnamed worker threads (other tests panic on purpose).
            let name = std::thread::current().name().map(String::from);
            if name.as_deref().is_none_or(|n| n.contains("monkey")) {
                let payload = info.payload();
                let msg = payload.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| payload.downcast_ref::<String>().cloned()).unwrap_or_default();
                let at = info.location().map_or(String::new(), |l| format!("{}:{}", l.file(), l.line()));
                seen.lock().unwrap().push(format!("{at}: {msg}"));
            }
        }));

        let dir = std::env::temp_dir().join("te_monkey");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let mut log = String::new();
        for i in 0..40_000 {
            log += &format!("{i:06}\tINFO [svc] héllo wörld ✓ 😀 request id={} ms={}\r\n", i * 7, i % 900);
            if i == 777 {
                log += &"x".repeat(30_000);
                log += "\r\n";
            }
        }
        let files = [("a.log", log.into_bytes()), ("b.json", br#"{"a":[1,{"b":"c"}],"d":{}}"#.to_vec()), ("empty.txt", Vec::new()), ("sub/c.txt", b"one\ntwo\n".to_vec())];
        for (name, body) in &files {
            std::fs::write(dir.join(name), body).unwrap();
        }

        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let open_all = |app: &mut App| {
            for (name, _) in &files {
                app.open_path(dir.join(name));
            }
            app.set_folder(dir.clone());
        };
        open_all(&mut app);

        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut rnd = move |m: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % m.max(1) as u64) as usize
        };
        let keys = [
            K::ArrowLeft, K::ArrowRight, K::ArrowUp, K::ArrowDown, K::PageUp, K::PageDown, K::Home, K::End, K::Enter, K::Tab,
            K::Backspace, K::Delete, K::Escape, K::F3, K::A, K::Z, K::Y, K::D, K::K, K::F, K::H, K::G, K::B, K::N, K::T, K::W,
            K::Backslash, K::Equals, K::Minus, K::Num0, K::Comma, K::S, K::C, K::V, K::X,
        ];
        let mods = [M::NONE, M::NONE, M::NONE, M::COMMAND, M::SHIFT, M::COMMAND | M::SHIFT];
        let texts = ["a", "Z", "é", "😀", "\t", "ERROR", "  ", "(", "\\d+", "{\"x\":1}", "<a><b/></a>", "line\nbreak"];
        let (mut size, mut time, mut down) = (egui::vec2(1200.0, 760.0), 0.0, false);
        let frames: usize = std::env::var("TE_MONKEY_FRAMES").ok().and_then(|v| v.parse().ok()).unwrap_or(6000);
        for frame in 0..frames {
            if frame % 97 == 0 {
                size = match rnd(6) {
                    0 => egui::vec2(rnd(60) as f32, rnd(60) as f32),
                    1 => egui::vec2(rnd(400) as f32, rnd(200) as f32),
                    2 => egui::vec2(2400.0, 1400.0),
                    _ => egui::vec2(1200.0, 760.0),
                };
            }
            if frame % 600 == 599 {
                open_all(&mut app);
            }
            let pos = Pos2::new(rnd(size.x as usize + 1) as f32, rnd(size.y as usize + 1) as f32);
            let mut events = Vec::new();
            for _ in 0..rnd(4) {
                let m = mods[rnd(mods.len())];
                match rnd(12) {
                    0..=3 => {
                        let key = keys[rnd(keys.len())];
                        events.push(Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: m });
                        events.push(Event::Key { key, physical_key: None, pressed: false, repeat: false, modifiers: m });
                    }
                    4 => events.push(Event::Text(texts[rnd(texts.len())].into())),
                    5 => events.push(Event::PointerMoved(pos)),
                    6 | 7 => {
                        let button = if rnd(4) == 0 { PointerButton::Secondary } else { PointerButton::Primary };
                        events.push(Event::PointerMoved(pos));
                        down = !down || button == PointerButton::Secondary;
                        events.push(Event::PointerButton { pos, button, pressed: true, modifiers: m });
                        if rnd(2) == 0 {
                            events.push(Event::PointerButton { pos, button, pressed: false, modifiers: m });
                            down = false;
                        }
                    }
                    8 => events.push(Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: egui::vec2(rnd(200) as f32 - 100.0, rnd(2000) as f32 - 1000.0),
                        phase: egui::TouchPhase::Move,
                        source: egui::MouseWheelSource::Unknown,
                        modifiers: m,
                    }),
                    9 => events.push([Event::Copy, Event::Cut, Event::Paste("p1\np2".into())][rnd(3)].clone()),
                    10 if down => {
                        events.push(Event::PointerMoved(pos));
                        events.push(Event::PointerButton { pos, button: PointerButton::Primary, pressed: false, modifiers: M::NONE });
                        down = false;
                    }
                    _ => events.push(Event::PointerMoved(pos)),
                }
            }
            time += 1.0 / 60.0;
            let raw = RawInput { screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, size)), time: Some(time), events, focused: true, ..Default::default() };
            // The same path as the real app: a panicking frame is caught and te carries on.
            let _ = ctx.run_ui(raw, |ui| app.guarded_frame(ui));
            if panics.lock().unwrap().len() > 30 {
                break;
            }
            if frame % 50 == 0 {
                std::thread::sleep(std::time::Duration::from_millis(2)); // let background loads finish
            }
        }
        let _ = std::panic::take_hook();
        let found = panics.lock().unwrap().clone();
        let _ = std::fs::remove_dir_all(&dir);
        let mut unique = found.clone();
        unique.sort();
        unique.dedup();
        assert!(found.is_empty(), "{} panics, {} distinct:\n{}", found.len(), unique.len(), unique.join("\n"));
    }
}
