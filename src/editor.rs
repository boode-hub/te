//! One open document (a tab): its text, cursor, scroll position and undo history, plus drawing it.

use crate::doc::{self, Doc, Loading, Piece};
use eframe::egui::{self, Align2, Color32, CornerRadius, Event, FontId, Galley, Key, Modifiers, Rect, Sense, Vec2, pos2, vec2};
use eframe::egui::text::{CCursor, CharIndex};
use regex::bytes::{NoExpand, Regex};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

// ponytail: lines longer than this are drawn truncated; window the horizontal range if it matters.
pub const MAX_LINE: usize = 20_000;
const UNDO_LIMIT: usize = 1000;
/// Undo also stops growing once its snapshots hold this many pieces in total (~64 MB), so
/// thousands of scattered edits can't eat memory.
const UNDO_PIECES: usize = 2_000_000;
/// Find-next in documents bigger than this runs on a background thread (Esc cancels).
const FIND_IN_BACKGROUND: usize = 16 << 20;
/// Background finds work in slices this big, so a cancel takes effect within one slice.
const FIND_SLICE: usize = 64 << 20;
/// Whole-document tools (format, replace all, line ops) need the text in memory; cap it.
pub const TRANSFORM_LIMIT: usize = 256 << 20;
/// Replaced text stays in memory while undo can bring it back. Once the typed-text buffer is
/// bigger than this and mostly replaced text, undo history is dropped to free it.
const COMPACT_AT: usize = 512 << 20;

/// Every colour the user can map. `from_pair` derives a whole theme from background + text.
#[derive(Clone, Copy, PartialEq)]
pub struct Theme {
    pub bg: Color32,
    pub fg: Color32,
    pub cursor: Color32,
    pub selection: Color32,
    pub line: Color32,
    pub numbers: Color32,
    pub matches: Color32,
    pub bars: Color32,
}

impl Theme {
    pub fn from_pair(bg: Color32, fg: Color32) -> Theme {
        Theme {
            bg,
            fg,
            cursor: fg,
            selection: fg.gamma_multiply(0.22),
            line: fg.gamma_multiply(0.05),
            numbers: fg.gamma_multiply(0.3),
            matches: fg.gamma_multiply(0.45),
            bars: bg,
        }
    }

    /// (label, config key, colour) for each slot, in display order.
    pub fn slots(&mut self) -> [(&'static str, &'static str, &mut Color32); 8] {
        [
            ("Background", "bg", &mut self.bg),
            ("Text", "fg", &mut self.fg),
            ("Cursor", "cursor", &mut self.cursor),
            ("Selection", "selection", &mut self.selection),
            ("Current line", "line", &mut self.line),
            ("Line numbers", "numbers", &mut self.numbers),
            ("Search matches", "matches", &mut self.matches),
            ("Bars and panels", "bars", &mut self.bars),
        ]
    }
}

/// How to draw, shared by every pane.
pub struct View<'a> {
    pub font: FontId,
    pub theme: Theme,
    pub gutter: bool,
    pub spacing: f32,
    /// Wrap long lines at the pane's width instead of scrolling sideways.
    pub wrap: bool,
    pub highlight: Option<&'a Regex>,
    /// Mark spaces, tabs and line ends.
    pub whitespace: bool,
}

/// Where one pane is scrolled to. Each pane keeps its own per tab, so two panes on the same file
/// scroll independently.
#[derive(Clone, Copy, Default)]
pub struct PaneView {
    pub top: f64, // first visible line; fractional for smooth scrolling
    pub scroll_x: f32,
}

/// A background find: its thread (whose result is None if cancelled) and its cancel flag.
type Finding = (JoinHandle<Option<Option<Range<usize>>>>, Arc<AtomicBool>);

pub struct Editor {
    pub id: u64,
    pub doc: Doc,
    pub path: Option<PathBuf>,
    /// A name given to the tab (double-click it); shown instead of the file name and offered as
    /// the file name by Save As.
    pub title: Option<String>,
    /// Counts edits, so the session knows when an unsaved new tab's text needs backing up again.
    pub edits: u64,
    pub loading: Option<Loading>,
    /// Selection and scroll to apply once loading finishes.
    restore: Option<(Range<usize>, f64)>,
    pub modified: bool,
    pub cursor: usize,
    pub anchor: Option<usize>,
    goal_x: Option<f32>,
    /// Scroll position last seen in the active pane: used when saving/reloading and when the tab
    /// is first shown in another pane. Each pane scrolls on its own via `PaneView`.
    pub top: f64,
    pub scroll_x: f32,
    /// Scroll the active pane here on its next draw (Go to line, Page Up/Down, reopen).
    pending_top: Option<f64>,
    follow: bool,
    undo: Vec<(Vec<Piece>, usize)>,
    redo: Vec<(Vec<Piece>, usize)>,
    typing: bool,
    rows: usize,
    /// Wrap width of the active pane (infinite when not wrapping), for Up/Down.
    wrap_w: f32,
    /// Message for the status bar, taken by the app each frame.
    pub msg: Option<String>,
    /// A find-next running in the background: its result (None = cancelled) and its cancel flag.
    finding: Option<Finding>,
    /// The file's modified time and size when last loaded, to notice other programs changing it.
    stamp: Option<(std::time::SystemTime, u64)>,
    /// Another program changed the file while this tab has unsaved edits: ask what to do.
    pub disk_changed: bool,
    /// Encoding to keep after a save reloads the file (ASCII-only ANSI text reads back as UTF-8).
    keep_enc: Option<doc::Enc>,
    /// The bracket pair at the cursor, and the (cursor, edits) it was found for.
    pair: Option<(usize, usize)>,
    pair_for: Option<(usize, u64)>,
}

/// 0 = space or tab, 1 = word (letters, digits, _ and anything non-ASCII), 2 = other.
fn class(c: u8) -> u8 {
    match c {
        b' ' | b'\t' => 0,
        b'_' | b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' | 0x80.. => 1,
        _ => 2,
    }
}

fn stamp(p: &std::path::Path) -> Option<(std::time::SystemTime, u64)> {
    std::fs::metadata(p).ok().and_then(|m| Some((m.modified().ok()?, m.len())))
}

/// Tabs aren't handled by egui's layout, so draw each as 4 spaces.
fn display(b: &[u8]) -> String {
    String::from_utf8_lossy(b).replace('\t', "    ")
}

/// Byte offset in `b` of display-char index `ci` (inverse of `display`).
fn byte_of_display(b: &[u8], ci: usize) -> usize {
    let s = String::from_utf8_lossy(b);
    let mut acc = 0;
    for (i, c) in s.char_indices() {
        acc += if c == '\t' { 4 } else { 1 };
        if acc > ci {
            return i.min(b.len());
        }
    }
    b.len()
}

/// Display-char index of byte offset `bi` in `b` (inverse of `byte_of_display`).
fn char_of(b: &[u8], bi: usize) -> usize {
    display(&b[..bi.min(b.len())]).chars().count()
}

/// Rects (relative to the galley) covering display chars `a..z`, one per wrapped row they touch.
fn spans(g: &Galley, a: usize, z: usize) -> Vec<Rect> {
    let mut out = Vec::new();
    let mut r0 = 0;
    for (i, row) in g.rows.iter().enumerate() {
        let r1 = r0 + row.char_count_excluding_newline().0;
        // A range starting right at a wrap point belongs to the next row, not this one's end.
        if a <= r1 && z >= r0 && (a < r1 || a == z || i + 1 == g.rows.len()) {
            let x = |c: usize| row.pos.x + row.x_offset(CharIndex(c.clamp(r0, r1) - r0));
            out.push(Rect::from_min_max(pos2(x(a), row.min_y()), pos2(x(z), row.max_y())));
        }
        r0 += row.char_count_including_newline().0;
    }
    out
}

/// What laying out a line depends on: the font, wrap width (infinite = no wrap) and row metrics.
struct Lay<'a> {
    ctx: &'a egui::Context,
    font: &'a FontId,
    wrap: f32,
    row_h: f32,
    /// Extra height per line from line spacing.
    extra: f32,
}

/// One find-next: from `from` to the end (or start), then wrapped around. `None` if cancelled.
fn find_wrapping(doc: &Doc, re: &Regex, from: usize, forward: bool, cursor: usize, cancel: &AtomicBool) -> Option<Option<Range<usize>>> {
    let len = doc.len();
    let mut hit = find_sliced(doc, re, if forward { from..len } else { 0..from }, forward, cancel, FIND_SLICE)?;
    // An empty match (e.g. `^`) right at the cursor would be found again forever; step past it.
    if hit.as_ref().is_some_and(|r| r.is_empty() && r.start == cursor) {
        hit = find_sliced(doc, re, if forward { (from + 1).min(len)..len } else { 0..from.saturating_sub(1) }, forward, cancel, FIND_SLICE)?;
    }
    if hit.is_none() {
        hit = find_sliced(doc, re, if forward { 0..from } else { from..len }, forward, cancel, FIND_SLICE)?;
    }
    Some(hit)
}

/// `Doc::find_in` over `r` in FIND_SLICE pieces, checking `cancel` between them. Exact: a match
/// only has to start inside a slice, and the scan reads past the slice end to finish it.
fn find_sliced(doc: &Doc, re: &Regex, r: Range<usize>, forward: bool, cancel: &AtomicBool, slice: usize) -> Option<Option<Range<usize>>> {
    let mut slices: Vec<Range<usize>> = (r.start..r.end).step_by(slice).map(|a| a..(a + slice).min(r.end)).collect();
    if !forward {
        slices.reverse();
    }
    for s in slices {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        if let Some(m) = doc.find_in(re, s, forward) {
            return Some(Some(m));
        }
    }
    Some(None)
}

/// Scrollbar thumb height for a track `track` points tall showing `rows` of `lines`: at least 28
/// points when there's room, never taller than the track. A tiny or zero-height pane (a small
/// window, big panels) must not panic, which `clamp(28.0, track)` did when track < 28.
fn thumb_height(track: f32, rows: usize, lines: usize) -> f32 {
    let track = track.max(0.0);
    (track * rows as f32 / (lines + rows).max(1) as f32).max(28.0).min(track)
}

pub fn width(ctx: &egui::Context, font: &FontId, b: &[u8]) -> f32 {
    ctx.fonts_mut(|f| f.layout_no_wrap(display(b), font.clone(), Color32::WHITE).size().x)
}

impl Editor {
    pub fn new(id: u64) -> Editor {
        Editor {
            id,
            doc: Doc::new(),
            path: None,
            title: None,
            edits: 0,
            loading: None,
            restore: None,
            modified: false,
            cursor: 0,
            anchor: None,
            goal_x: None,
            top: 0.0,
            scroll_x: 0.0,
            pending_top: None,
            follow: false,
            undo: Vec::new(),
            redo: Vec::new(),
            typing: false,
            rows: 30,
            wrap_w: f32::INFINITY,
            msg: None,
            finding: None,
            stamp: None,
            disk_changed: false,
            keep_enc: None,
            pair: None,
            pair_for: None,
        }
    }

    pub fn open(id: u64, path: PathBuf) -> Editor {
        Editor::open_at(id, path, 0, 0.0)
    }

    /// Opens `path` with the cursor at `cursor`, scrolled to line `top` (a restored session).
    pub fn open_at(id: u64, path: PathBuf, cursor: usize, top: f64) -> Editor {
        let mut e = Editor::new(id);
        e.start_load(path, Some((cursor..cursor, top)));
        e
    }

    /// A new, not yet saved tab holding `text` (a restored session).
    pub fn untitled(id: u64, text: &[u8], cursor: usize, top: f64) -> Editor {
        let mut e = Editor::new(id);
        e.doc.insert(0, text);
        e.modified = !text.is_empty();
        e.cursor = cursor.min(text.len());
        e.top = top;
        e.pending_top = Some(top);
        e
    }

    /// The file this tab shows, or is opening.
    pub fn file(&self) -> Option<&PathBuf> {
        self.loading.as_ref().map(|l| &l.path).or(self.path.as_ref())
    }

    /// Cursor and scroll line, including those still waiting for the file to open.
    pub fn view(&self) -> (usize, f64) {
        match &self.restore {
            Some((sel, top)) if self.loading.is_some() => (sel.end, *top),
            _ => (self.cursor, self.top),
        }
    }

    pub fn name(&self) -> String {
        if let Some(t) = &self.title {
            return t.clone();
        }
        self.file().and_then(|p| p.file_name()).map_or("untitled".into(), |n| n.to_string_lossy().into_owned())
    }

    /// An empty untitled tab nobody has touched; opening a file reuses it.
    pub fn is_pristine(&self) -> bool {
        self.path.is_none() && self.loading.is_none() && !self.modified && self.doc.len() == 0 && self.title.is_none()
    }

    fn start_load(&mut self, path: PathBuf, restore: Option<(Range<usize>, f64)>) {
        self.cancel_find(true);
        self.doc = Doc::new();
        self.undo.clear();
        self.redo.clear();
        self.modified = false;
        self.pair_for = None;
        self.restore = restore;
        self.loading = Some(doc::open(path));
    }

    /// Finishes a background load. Returns the path when a file just opened successfully.
    pub fn poll(&mut self) -> Option<PathBuf> {
        if !self.loading.as_ref().is_some_and(|l| l.is_finished()) {
            return None;
        }
        let l = self.loading.take().unwrap();
        let path = l.path.clone();
        match l.join() {
            Ok(doc) => {
                self.doc = doc;
                if let Some(e) = self.keep_enc.take()
                    && self.doc.enc == doc::Enc::Utf8
                {
                    self.doc.enc = e;
                }
                self.stamp = stamp(&path);
                self.disk_changed = false;
                self.path = Some(path.clone());
                let (sel, top) = self.restore.take().unwrap_or((0..0, 0.0));
                let len = self.doc.len();
                self.anchor = (sel.start != sel.end).then_some(sel.start.min(len));
                self.cursor = sel.end.min(len);
                self.top = top;
                self.pending_top = Some(top);
                self.follow = top == 0.0 && self.cursor > 0;
                Some(path)
            }
            Err(e) => {
                self.msg = Some(format!("Can't open {}: {e}", path.display()));
                None
            }
        }
    }

    /// Notices another program changing the file. Unedited tabs of files read into memory just
    /// reload; otherwise `disk_changed` asks. Says so once per change.
    pub fn check_disk(&mut self) {
        let Some(p) = self.path.clone().filter(|_| self.loading.is_none() && self.stamp.is_some()) else { return };
        let now = stamp(&p);
        if now.is_none() || now == self.stamp {
            return; // deleted or unreadable: nothing to reload from
        }
        self.stamp = now;
        if !self.modified && !self.doc.is_mapped() {
            self.reload();
            self.msg = Some(format!("{} was changed by another program; reloaded", self.name()));
        } else {
            self.disk_changed = true;
        }
    }

    /// Stops watching the file for changes until it's loaded again.
    pub fn ignore_disk(&mut self) {
        self.disk_changed = false;
        self.stamp = None;
    }

    pub fn reload(&mut self) {
        if let Some(p) = self.path.clone() {
            self.start_load(p, Some((self.cursor..self.cursor, self.top)));
        }
    }

    /// Asks before throwing away edits. Returns false if the user cancelled.
    pub fn confirm_discard(&mut self) -> bool {
        if !self.modified {
            return true;
        }
        if !crate::dialogs() {
            return true;
        }
        use rfd::{MessageButtons, MessageDialogResult};
        match rfd::MessageDialog::new()
            .set_title("te")
            .set_description(format!("Save changes to {}?", self.name()))
            .set_buttons(MessageButtons::YesNoCancel)
            .show()
        {
            MessageDialogResult::Yes => self.save(false),
            MessageDialogResult::No => true,
            _ => false,
        }
    }

    fn save_dialog(&self) -> Option<PathBuf> {
        if !crate::dialogs() {
            return None;
        }
        let mut d = rfd::FileDialog::new().set_file_name(self.name());
        if let Some(dir) = self.path.as_ref().and_then(|p| p.parent()) {
            d = d.set_directory(dir);
        }
        d.save_file()
    }

    /// Writes to a temp file, then swaps it in, so a failed save never damages the original.
    pub fn save(&mut self, save_as: bool) -> bool {
        if self.loading.is_some() {
            self.msg = Some("Still opening the file; save again in a moment".into());
            return false;
        }
        let (path, picked) = match (&self.path, save_as) {
            (Some(p), false) => (p.clone(), false),
            _ => match self.save_dialog() {
                Some(p) => (p, true),
                None => return false,
            },
        };
        let mut tmp = path.clone().into_os_string();
        tmp.push(".te-tmp");
        let tmp = PathBuf::from(tmp);
        if let Err(e) = self.doc.save_to(&tmp) {
            let _ = std::fs::remove_file(&tmp);
            self.msg = Some(format!("Save failed: {e}"));
            return false;
        }
        // A background find holds a snapshot that may map this file; it must let go before the swap.
        self.cancel_find(true);
        self.keep_enc = Some(self.doc.enc);
        let restore = Some((self.anchor.unwrap_or(self.cursor)..self.cursor, self.top));
        self.doc = Doc::new(); // release the mapping so Windows lets us replace the file
        match std::fs::rename(&tmp, &path) {
            Ok(()) => {
                // The tab name was offered as the file name; from now on the tab shows the name chosen.
                if picked {
                    self.title = None;
                }
                self.start_load(path, restore);
                self.msg = Some("Saved".into());
            }
            Err(e) => {
                self.start_load(tmp.clone(), restore);
                self.msg = Some(format!("Couldn't replace file ({e}); your text is safe in {}", tmp.display()));
            }
        }
        true
    }

    /// Writes the text elsewhere and keeps editing this file.
    pub fn save_copy(&mut self) {
        if self.loading.is_some() {
            self.msg = Some("Still opening the file; try again in a moment".into());
            return;
        }
        if let Some(p) = self.save_dialog() {
            self.msg = Some(match self.doc.save_to(&p) {
                Ok(()) => format!("Copy saved to {}", p.display()),
                Err(e) => format!("Save failed: {e}"),
            });
        }
    }

    // ---------- editing ----------

    pub fn selection(&self) -> Option<Range<usize>> {
        self.anchor.filter(|&a| a != self.cursor).map(|a| a.min(self.cursor)..a.max(self.cursor))
    }

    fn begin_edit(&mut self, typing: bool) {
        self.cancel_find(false);
        if !(typing && self.typing) {
            self.undo.push((self.doc.snapshot(), self.cursor));
            let mut pieces: usize = self.undo.iter().map(|(p, _)| p.len()).sum();
            while self.undo.len() > UNDO_LIMIT || (pieces > UNDO_PIECES && self.undo.len() > 1) {
                pieces -= self.undo.remove(0).0.len();
            }
        }
        self.typing = typing;
        self.redo.clear();
        self.modified = true;
        self.edits += 1;
        self.goal_x = None;
        self.follow = true;
    }

    pub fn insert(&mut self, text: &[u8], typing: bool) {
        if self.loading.is_some() {
            return;
        }
        let sel = self.selection();
        self.begin_edit(typing && sel.is_none() && !text.contains(&b'\n'));
        if let Some(r) = sel {
            self.doc.delete(r.clone());
            self.cursor = r.start;
        }
        self.anchor = None;
        self.doc.insert(self.cursor, text);
        self.cursor += text.len();
        self.trim_memory();
    }

    /// Repeated big pastes, formats or replace-alls would otherwise pile up replaced text forever.
    fn trim_memory(&mut self) {
        let held = self.doc.add_len();
        if held <= COMPACT_AT {
            return;
        }
        let live = self.doc.add_live();
        if live < held / 2 {
            self.undo.clear();
            self.redo.clear();
            self.doc.compact();
            self.msg = Some(format!("Freed {} MB of replaced text (undo history cleared)", (held - live) >> 20));
        }
    }

    pub fn delete(&mut self, r: Range<usize>) {
        if r.is_empty() || self.loading.is_some() {
            return;
        }
        self.begin_edit(false);
        self.doc.delete(r.clone());
        self.cursor = r.start;
        self.anchor = None;
    }

    pub fn undo_redo(&mut self, redo: bool) {
        self.cancel_find(false);
        let (from, to) = if redo { (&mut self.redo, &mut self.undo) } else { (&mut self.undo, &mut self.redo) };
        if let Some((pieces, cursor)) = from.pop() {
            to.push((self.doc.snapshot(), self.cursor));
            self.doc.restore(pieces);
            self.cursor = cursor.min(self.doc.len());
            self.anchor = None;
            self.typing = false;
            self.modified = true;
            self.edits += 1;
            self.follow = true;
        }
    }

    fn move_to(&mut self, pos: usize, shift: bool) {
        if shift {
            self.anchor.get_or_insert(self.cursor);
        } else {
            self.anchor = None;
        }
        self.cursor = pos;
        self.typing = false;
        self.follow = true;
    }

    /// Selects `r` and scrolls to it (after loading, if the file is still opening).
    pub fn jump(&mut self, r: Range<usize>) {
        if self.loading.is_some() {
            self.restore = Some((r, 0.0));
            return;
        }
        let len = self.doc.len();
        self.anchor = Some(r.start.min(len));
        self.cursor = r.end.min(len);
        self.typing = false;
        self.follow = true;
    }

    pub fn select_all(&mut self) {
        self.anchor = Some(0);
        self.cursor = self.doc.len();
    }

    pub fn selected_text(&self, max: usize) -> Option<String> {
        self.selection().filter(|r| r.len() <= max).map(|r| String::from_utf8_lossy(&self.doc.bytes(r)).into_owned())
    }

    pub fn copy(&mut self, ctx: &egui::Context, cut: bool) {
        if let Some(r) = self.selection() {
            if r.len() > TRANSFORM_LIMIT {
                self.msg = Some("Selection too large for the clipboard".into());
                return;
            }
            ctx.copy_text(String::from_utf8_lossy(&self.doc.bytes(r.clone())).into_owned());
            if cut {
                self.delete(r);
            }
        }
    }

    /// Inserts clipboard text with this document's line endings (whatever the source used).
    pub fn paste(&mut self, text: &str) {
        let lf = text.replace("\r\n", "\n");
        let t = if self.doc.crlf { lf.replace('\n', "\r\n") } else { lf };
        self.insert(t.as_bytes(), false);
    }

    pub fn goto_line(&mut self, n: usize) {
        let n = n.clamp(1, self.doc.line_count()) - 1;
        self.move_to(self.doc.line_start(n), false);
        self.pending_top = Some((n as f64 - self.rows as f64 / 2.0).max(0.0));
    }

    pub fn duplicate_line(&mut self) {
        let line = self.doc.line_of(self.cursor);
        let s = self.doc.line_start(line);
        let e = if line + 1 < self.doc.line_count() { self.doc.line_start(line + 1) } else { self.doc.len() };
        if e.saturating_sub(s) > TRANSFORM_LIMIT {
            self.msg = Some("Duplicate line: that line is over 256 MB".into());
            return;
        }
        let mut text = self.doc.bytes(s..e);
        if !text.ends_with(b"\n") {
            text.extend_from_slice(if self.doc.crlf { b"\r\n" } else { b"\n" });
        }
        let (c, a) = (self.cursor, self.anchor);
        self.anchor = None;
        self.cursor = s;
        self.insert(&text, false);
        self.cursor = c + text.len();
        self.anchor = a.map(|a| a + text.len());
    }

    pub fn delete_line(&mut self) {
        let line = self.doc.line_of(self.cursor);
        let r = if line + 1 < self.doc.line_count() {
            self.doc.line_start(line)..self.doc.line_start(line + 1)
        } else if line > 0 {
            self.doc.line_end(line - 1)..self.doc.len()
        } else {
            0..self.doc.len()
        };
        self.delete(r);
    }

    /// Line `n` from its start to the start of the next line (or the end of the document).
    fn whole_line(&self, n: usize) -> Range<usize> {
        let d = &self.doc;
        d.line_start(n)..if n + 1 < d.line_count() { d.line_start(n + 1) } else { d.len() }
    }

    /// Ctrl+L: selects the cursor's line; again, adds the next line too.
    pub fn select_line(&mut self) {
        let d = &self.doc;
        let at_start = |p: usize| d.line_start(d.line_of(p)) == p;
        let r = match self.selection() {
            Some(r) if self.cursor == r.end && at_start(r.start) && at_start(r.end) && r.end < d.len() => r.start..self.whole_line(d.line_of(r.end)).end,
            _ => self.whole_line(d.line_of(self.cursor)),
        };
        (self.anchor, self.cursor) = (Some(r.start), r.end);
        self.typing = false;
        self.follow = true;
    }

    /// The word (or run of spaces, or of punctuation) at `pos`, for double-click.
    pub fn word_at(&self, pos: usize) -> Range<usize> {
        let (s, b) = self.line_bytes(self.doc.line_of(pos));
        let i = pos - s;
        if b.is_empty() || i > b.len() {
            return pos..pos;
        }
        // Just after a word (clicked on its right half or the line end) counts as on it.
        let c = if i > 0 && class(b[i - 1]) == 1 && b.get(i).is_none_or(|&x| class(x) != 1) { 1 } else { class(b[i.min(b.len() - 1)]) };
        let (mut a, mut z) = (i, i);
        while a > 0 && class(b[a - 1]) == c {
            a -= 1;
        }
        while z < b.len() && class(b[z]) == c {
            z += 1;
        }
        s + a..s + z
    }

    /// Where Ctrl+Right (start of the next word) or Ctrl+Left (start of this or the previous
    /// word) goes from the cursor, crossing to the next or previous line at a line's end or start.
    fn word_step(&self, forward: bool) -> usize {
        let d = &self.doc;
        let (s, b) = self.line_bytes(d.line_of(self.cursor));
        let mut i = self.cursor - s;
        if i > b.len() || (forward && i == b.len()) || (!forward && i == 0) {
            return if forward { d.next_char(self.cursor) } else { d.prev_char(self.cursor) };
        }
        if forward {
            let c = class(b[i]);
            while c != 0 && i < b.len() && class(b[i]) == c {
                i += 1;
            }
            while i < b.len() && class(b[i]) == 0 {
                i += 1;
            }
        } else {
            while i > 0 && class(b[i - 1]) == 0 {
                i -= 1;
            }
            if i > 0 {
                let c = class(b[i - 1]);
                while i > 0 && class(b[i - 1]) == c {
                    i -= 1;
                }
            }
        }
        s + i
    }

    /// First and last line the selection touches (one ending right at a line start leaves that
    /// line out), or the cursor's line.
    fn sel_lines(&self) -> (usize, usize) {
        let d = &self.doc;
        let r = self.selection().unwrap_or(self.cursor..self.cursor);
        let (a, z) = (d.line_of(r.start), d.line_of(r.end));
        (a, if z > a && d.line_start(z) == r.end { z - 1 } else { z })
    }

    /// Replaces `r` with `text` as one undo step, without touching cursor or selection.
    fn splice(&mut self, r: Range<usize>, text: &[u8]) {
        self.begin_edit(false);
        self.doc.delete(r.clone());
        self.doc.insert(r.start, text);
    }

    /// Tab / Shift+Tab on the selected lines: adds a tab to each non-empty line, or takes one
    /// tab (or up to 4 spaces) off each.
    pub fn indent(&mut self, add: bool) {
        if self.loading.is_some() {
            return;
        }
        let (a, z) = self.sel_lines();
        let r = self.doc.line_start(a)..self.doc.line_end(z);
        if r.len() > TRANSFORM_LIMIT {
            self.msg = Some("Indent: that's over 256 MB; select a smaller part".into());
            return;
        }
        let old = self.doc.bytes(r.clone());
        let mut out = Vec::with_capacity(old.len() + 64);
        for (k, line) in old.split(|&c| c == b'\n').enumerate() {
            if k > 0 {
                out.push(b'\n');
            }
            let skip = if add {
                if !line.is_empty() && line != b"\r" {
                    out.push(b'\t');
                }
                0
            } else if line.first() == Some(&b'\t') {
                1
            } else {
                line.iter().take(4).take_while(|&&c| c == b' ').count()
            };
            out.extend_from_slice(&line[skip..]);
        }
        if out == old {
            return;
        }
        let first_delta = out.iter().position(|&c| c == b'\n').unwrap_or(out.len()) as isize - old.iter().position(|&c| c == b'\n').unwrap_or(old.len()) as isize;
        let had_sel = self.selection().is_some();
        self.splice(r.clone(), &out);
        if had_sel {
            (self.anchor, self.cursor) = (Some(r.start), r.start + out.len());
        } else {
            self.cursor = (self.cursor as isize + first_delta).max(r.start as isize) as usize;
        }
    }

    /// Alt+Up / Alt+Down: moves the selected lines (or the cursor's line) past the line above
    /// or below, keeping them selected.
    pub fn move_lines(&mut self, up: bool) {
        let (a, z) = self.sel_lines();
        if self.loading.is_some() || (up && a == 0) || (!up && z + 1 >= self.doc.line_count()) {
            return;
        }
        let d = &self.doc;
        let r = d.line_start(if up { a - 1 } else { a })..d.line_end(if up { z } else { z + 1 });
        if r.len() > TRANSFORM_LIMIT {
            self.msg = Some("Move lines: that's over 256 MB".into());
            return;
        }
        let text = d.bytes(r.clone());
        let eol: &[u8] = if text.split(|&c| c == b'\n').next().is_some_and(|l| l.ends_with(b"\r")) { b"\r\n" } else { b"\n" };
        let mut lines: Vec<&[u8]> = text.split(|&c| c == b'\n').map(|l| l.strip_suffix(b"\r").unwrap_or(l)).collect();
        let other = if up { lines.remove(0) } else { lines.pop().unwrap() };
        let shift = (other.len() + eol.len()) as isize * if up { -1 } else { 1 };
        if up { lines.push(other) } else { lines.insert(0, other) }
        let out = lines.join(eol);
        let (c, an) = (self.cursor, self.anchor);
        self.splice(r, &out);
        let len = self.doc.len();
        let at = |p: usize| ((p as isize + shift).max(0) as usize).min(len);
        (self.cursor, self.anchor) = (at(c), an.map(at));
    }

    /// The bracket at (or else just before) the cursor and its partner, if one is within 1 MB.
    fn bracket_pair(&self) -> Option<(usize, usize)> {
        let d = &self.doc;
        let at = |p: usize| d.bytes(p..(p + 1).min(d.len())).first().copied();
        let (pos, c) = [Some(self.cursor), self.cursor.checked_sub(1)].into_iter().flatten().find_map(|p| at(p).filter(|c| b"()[]{}".contains(c)).map(|c| (p, c)))?;
        let (other, fwd) = match c {
            b'(' => (b')', true),
            b'[' => (b']', true),
            b'{' => (b'}', true),
            b')' => (b'(', false),
            b']' => (b'[', false),
            _ => (b'{', false),
        };
        const REACH: usize = 1 << 20;
        let r = if fwd { pos..(pos + REACH).min(d.len()) } else { pos.saturating_sub(REACH)..pos + 1 };
        let b = d.bytes(r.clone());
        let mut depth = 0;
        let mut visit = |i: usize| {
            depth += (b[i] == c) as i32 - (b[i] == other) as i32;
            (depth == 0).then_some((pos, r.start + i))
        };
        if fwd { (0..b.len()).find_map(&mut visit) } else { (0..b.len()).rev().find_map(&mut visit) }
    }

    /// `bracket_pair`, worked out again only when the cursor moved or the text changed.
    fn brackets(&mut self) -> Option<(usize, usize)> {
        if self.pair_for != Some((self.cursor, self.edits)) {
            self.pair = self.bracket_pair();
            self.pair_for = Some((self.cursor, self.edits));
        }
        self.pair
    }

    /// Runs `f` over the selection (or the whole document) and puts the result in its place,
    /// selected, as one undo step.
    pub fn transform(&mut self, name: &str, f: impl FnOnce(&[u8]) -> Result<Vec<u8>, String>) {
        let r = self.selection().unwrap_or(0..self.doc.len());
        self.transform_range(r, name, f);
    }

    pub fn transform_range(&mut self, r: Range<usize>, name: &str, f: impl FnOnce(&[u8]) -> Result<Vec<u8>, String>) {
        if self.loading.is_some() {
            return;
        }
        if r.len() > TRANSFORM_LIMIT {
            self.msg = Some(format!("{name}: that's over 256 MB; select a smaller part"));
            return;
        }
        let input = self.doc.bytes(r.clone());
        // A bug in a formatter library must not take the unsaved text down with it.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&input))).unwrap_or_else(|_| Err("crashed on this input (nothing was changed)".into()));
        match result {
            Ok(out) if out == input => self.msg = Some(format!("{name}: nothing to change")),
            Ok(out) => {
                self.begin_edit(false);
                self.doc.delete(r.clone());
                self.doc.insert(r.start, &out);
                self.anchor = Some(r.start);
                self.cursor = r.start + out.len();
                self.msg = Some(name.to_string());
                self.trim_memory();
            }
            Err(e) => self.msg = Some(format!("{name}: {e}")),
        }
    }

    /// The bytes a hash or similar read-only tool should look at.
    pub fn input(&self) -> Result<Vec<u8>, String> {
        let r = self.selection().unwrap_or(0..self.doc.len());
        if r.len() > TRANSFORM_LIMIT {
            return Err("that's over 256 MB; select a smaller part".into());
        }
        Ok(self.doc.bytes(r))
    }

    pub fn set_line_endings(&mut self, crlf: bool) {
        // transform_range refuses these (and says why); the style must then stay as it is.
        let will_run = self.loading.is_none() && self.doc.len() <= TRANSFORM_LIMIT;
        self.transform_range(0..self.doc.len(), if crlf { "Line endings: CRLF" } else { "Line endings: LF" }, |b| {
            let lf = regex::bytes::Regex::new("\r\n").unwrap().replace_all(b, NoExpand(b"\n")).into_owned();
            Ok(if crlf { regex::bytes::Regex::new("\n").unwrap().replace_all(&lf, NoExpand(b"\r\n")).into_owned() } else { lf })
        });
        if will_run {
            self.doc.crlf = crlf;
        }
    }

    // ---------- find / replace ----------

    /// Selects the next (or previous) match, wrapping around. Big documents are searched in the
    /// background; the result arrives through `poll_find`. Returns false only for a definite miss.
    pub fn find_next(&mut self, re: &Regex, forward: bool) -> bool {
        self.cancel_find(false);
        let sel = self.selection().unwrap_or(self.cursor..self.cursor);
        let from = if forward { sel.end } else { sel.start };
        if self.doc.len() < FIND_IN_BACKGROUND {
            let hit = find_wrapping(&self.doc, re, from, forward, self.cursor, &AtomicBool::new(false)).flatten();
            return self.found(hit);
        }
        let (doc, re, cursor) = (self.doc.clone(), re.clone(), self.cursor);
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let handle = std::thread::spawn(move || find_wrapping(&doc, &re, from, forward, cursor, &flag));
        self.finding = Some((handle, cancel));
        true
    }

    fn found(&mut self, hit: Option<Range<usize>>) -> bool {
        match hit {
            Some(r) => {
                self.jump(r);
                true
            }
            None => {
                self.msg = Some("No matches".into());
                false
            }
        }
    }

    pub fn is_finding(&self) -> bool {
        self.finding.is_some()
    }

    /// Stops a background find. `wait` also joins it, releasing its snapshot of the document.
    pub fn cancel_find(&mut self, wait: bool) {
        if let Some((handle, cancel)) = self.finding.take() {
            cancel.store(true, Ordering::Relaxed);
            if wait {
                let _ = handle.join();
            }
            self.msg = Some("Search cancelled".into());
        }
    }

    /// Applies a finished background find.
    pub fn poll_find(&mut self) {
        if !self.finding.as_ref().is_some_and(|(h, _)| h.is_finished()) {
            return;
        }
        let (handle, _) = self.finding.take().unwrap();
        match handle.join() {
            Ok(Some(hit)) => {
                self.found(hit);
            }
            Ok(None) => self.msg = Some("Search cancelled".into()),
            Err(_) => self.msg = Some("Search failed".into()),
        }
    }

    /// Replaces the selection if it is a match, then moves to the next match.
    pub fn replace_one(&mut self, re: &Regex, rep: &str, expand: bool) {
        if let Some(r) = self.selection() {
            let sel = self.doc.bytes(r.clone());
            if re.find(&sel).is_some_and(|m| m.start() == 0 && m.end() == sel.len()) {
                let new = if expand { re.replace(&sel, rep.as_bytes()).into_owned() } else { rep.as_bytes().to_vec() };
                self.insert(&new, false);
            }
        }
        self.find_next(re, true);
    }

    pub fn replace_all(&mut self, re: &Regex, rep: &str, expand: bool) {
        let mut count = 0;
        self.transform_range(0..self.doc.len(), "Replace all", |b| {
            count = re.find_iter(b).count();
            Ok(if expand { re.replace_all(b, rep.as_bytes()).into_owned() } else { re.replace_all(b, NoExpand(rep.as_bytes())).into_owned() })
        });
        if count > 0 {
            self.msg = Some(format!("Replaced {count}"));
        }
    }

    // ---------- layout helpers ----------

    fn line_bytes(&self, n: usize) -> (usize, Vec<u8>) {
        let s = self.doc.line_start(n);
        let e = self.doc.line_end(n).min(s + MAX_LINE);
        (s, self.doc.bytes(s..e))
    }

    /// Line `n` laid out (wrapped at `l.wrap`): its start offset, its bytes and the galley.
    fn galley(&self, l: &Lay, n: usize) -> (usize, Vec<u8>, Arc<Galley>) {
        let (s, b) = self.line_bytes(n.min(self.doc.line_count() - 1));
        let g = l.ctx.fonts_mut(|f| f.layout(display(&b), l.font.clone(), Color32::PLACEHOLDER, l.wrap));
        (s, b, g)
    }

    /// Height line `n` takes on screen: one row per wrapped row, plus the line spacing.
    fn height(&self, l: &Lay, n: usize) -> f32 {
        self.galley(l, n).2.size().y.max(l.row_h) + l.extra
    }

    /// Byte offset nearest to point `p` (relative to the line's galley) on line `n`.
    fn pos_at(&self, l: &Lay, n: usize, p: Vec2) -> usize {
        let (s, b, g) = self.galley(l, n);
        s + byte_of_display(&b, g.cursor_from_pos(p).index.0)
    }

    /// The cursor's line, its galley and the caret's (zero-width) rect within that galley.
    fn caret(&self, l: &Lay) -> (usize, Arc<Galley>, Rect) {
        let n = self.doc.line_of(self.cursor);
        let (s, b, g) = self.galley(l, n);
        let r = g.pos_from_cursor(CCursor { index: CharIndex(char_of(&b, self.cursor.saturating_sub(s))), prefer_next_row: true });
        (n, g, r)
    }

    /// Byte offset under screen point `p`, for a pane scrolled to `vs` whose text starts at `origin`.
    fn hit(&self, l: &Lay, vs: &PaneView, origin: egui::Pos2, p: egui::Pos2) -> usize {
        let lines = self.doc.line_count();
        let mut n = (vs.top.floor() as usize).min(lines - 1);
        let mut y = origin.y - (vs.top - n as f64) as f32 * self.height(l, n);
        while n + 1 < lines && p.y >= y + self.height(l, n) {
            y += self.height(l, n);
            n += 1;
        }
        self.pos_at(l, n, vec2(p.x - origin.x + vs.scroll_x, p.y - y - l.extra / 2.0))
    }

    /// Scroll position `top` moved by `px` points (down if positive), across lines of any height.
    fn scroll_by(&self, l: &Lay, top: f64, px: f32) -> f64 {
        let last = self.doc.line_count() - 1;
        let mut n = (top.floor() as usize).min(last);
        let mut y = (top - n as f64) as f32 * self.height(l, n) + px;
        while y >= self.height(l, n) && n < last {
            y -= self.height(l, n);
            n += 1;
        }
        while y < 0.0 && n > 0 {
            n -= 1;
            y += self.height(l, n);
        }
        n as f64 + (y.max(0.0) / self.height(l, n)).min(0.999) as f64
    }

    pub fn line_col(&self) -> (usize, usize) {
        let line = self.doc.line_of(self.cursor);
        let ls = self.doc.line_start(line);
        let col = self.doc.bytes(ls..self.cursor.min(ls + MAX_LINE)).iter().filter(|&&c| c & 0xC0 != 0x80).count();
        (line + 1, col + 1)
    }

    // ---------- input ----------

    fn keys(&mut self, ctx: &egui::Context, font: &FontId) {
        for ev in ctx.input(|i| i.events.clone()) {
            match ev {
                Event::Text(t) => self.insert(t.as_bytes(), true),
                // egui hands pasted text over with LF line ends; keep the document's own style.
                Event::Paste(t) => self.paste(&t),
                Event::Copy => self.copy(ctx, false),
                Event::Cut => self.copy(ctx, true),
                Event::Key { key, pressed: true, modifiers: m, .. } => self.key(ctx, font, key, m),
                _ => {}
            }
        }
    }

    fn key(&mut self, ctx: &egui::Context, font: &FontId, key: Key, m: Modifiers) {
        let d = &self.doc;
        let line = d.line_of(self.cursor);
        let vertical = |rows: isize| (line as isize + rows).clamp(0, d.line_count() as isize - 1) as usize;
        let page = self.rows.saturating_sub(1).max(1) as isize;
        match key {
            Key::ArrowUp | Key::ArrowDown if m.alt => {
                self.move_lines(key == Key::ArrowUp);
                return;
            }
            // Ctrl+Up/Down scroll by a line and leave the cursor where it is.
            Key::ArrowUp | Key::ArrowDown if m.command => {
                self.pending_top = Some((self.top + if key == Key::ArrowUp { -1.0 } else { 1.0 }).max(0.0));
                return;
            }
            Key::ArrowLeft | Key::ArrowRight if m.command => self.move_to(self.word_step(key == Key::ArrowRight), m.shift),
            Key::Backspace | Key::Delete if m.command => match self.selection() {
                Some(r) => self.delete(r),
                None if key == Key::Backspace => self.delete(self.word_step(false)..self.cursor),
                None => self.delete(self.cursor..self.word_step(true)),
            },
            Key::L if m.command => self.select_line(),
            Key::Tab if m.shift => self.indent(false),
            Key::Tab if self.sel_lines().0 != self.sel_lines().1 => self.indent(true),
            Key::ArrowLeft => self.move_to(d.prev_char(self.cursor), m.shift),
            Key::ArrowRight => self.move_to(d.next_char(self.cursor), m.shift),
            Key::ArrowUp | Key::ArrowDown | Key::PageUp | Key::PageDown => {
                let delta = match key {
                    Key::ArrowUp => -1,
                    Key::ArrowDown => 1,
                    Key::PageUp => -page,
                    _ => page,
                };
                let l = Lay { ctx, font, wrap: self.wrap_w, row_h: 0.0, extra: 0.0 };
                let (_, g, here) = self.caret(&l);
                let x = self.goal_x.unwrap_or(here.min.x);
                // Up/Down first move between the wrapped rows of a long line.
                let y = here.center().y + delta as f32 * here.height();
                let pos = if delta.abs() == 1 && y > 0.0 && y < g.size().y {
                    self.pos_at(&l, line, vec2(x, y))
                } else {
                    let target = vertical(delta);
                    let y = if delta < 0 && target < line { self.galley(&l, target).2.size().y - 1.0 } else { 0.0 };
                    self.pos_at(&l, target, vec2(x, y))
                };
                if matches!(key, Key::PageUp | Key::PageDown) {
                    self.pending_top = Some((self.top + delta as f64).max(0.0));
                }
                self.move_to(pos, m.shift);
                self.goal_x = Some(x);
                return;
            }
            Key::Home => self.move_to(if m.command { 0 } else { d.line_start(line) }, m.shift),
            Key::End => self.move_to(if m.command { d.len() } else { d.line_end(line) }, m.shift),
            // A new line starts with the same indentation as the one it was split from.
            Key::Enter => {
                let from = self.selection().map_or(self.cursor, |r| r.start);
                let ls = d.line_start(d.line_of(from));
                let mut t = if d.crlf { b"\r\n".to_vec() } else { b"\n".to_vec() };
                t.extend(d.bytes(ls..from.min(ls + MAX_LINE)).into_iter().take_while(|&c| c == b' ' || c == b'\t'));
                self.insert(&t, false);
            }
            Key::Tab => self.insert(b"\t", true),
            Key::Backspace => match self.selection() {
                Some(r) => self.delete(r),
                None => self.delete(d.prev_char(self.cursor)..self.cursor),
            },
            Key::Delete => match self.selection() {
                Some(r) => self.delete(r),
                None => self.delete(self.cursor..d.next_char(self.cursor)),
            },
            Key::A if m.command => self.select_all(),
            Key::Z if m.command => self.undo_redo(m.shift),
            Key::Y if m.command => self.undo_redo(true),
            Key::D if m.command => self.duplicate_line(),
            Key::K if m.command && m.shift => self.delete_line(),
            _ => return,
        }
        self.goal_x = None;
    }

    // ---------- drawing ----------

    /// Draws into the whole of `ui`, scrolled to `vs` (each pane has its own). Keyboard input is
    /// handled only when `active`.
    pub fn draw(&mut self, ui: &mut egui::Ui, v: &View, active: bool, vs: &mut PaneView) -> egui::Response {
        let ctx = ui.ctx().clone();
        let (fg, t) = (v.theme.fg, v.theme);
        let (rect, resp) = ui.allocate_exact_size(ui.available_size(), Sense::click_and_drag());
        if let Some(l) = &self.loading {
            let p = if l.total == 0 { 0.0 } else { l.done.load(std::sync::atomic::Ordering::Relaxed) as f32 / l.total as f32 };
            let painter = ui.painter_at(rect);
            painter.text(rect.center() - vec2(0.0, 14.0), Align2::CENTER_CENTER, format!("Opening {}", self.name()), FontId::proportional(14.0), fg.gamma_multiply(0.7));
            let track = Rect::from_center_size(rect.center() + vec2(0.0, 10.0), vec2(240.0, 3.0));
            painter.rect_filled(track, 2.0, fg.gamma_multiply(0.12));
            painter.rect_filled(Rect::from_min_size(track.min, vec2(240.0 * p.min(1.0), 3.0)), 2.0, fg);
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
            return resp;
        }

        let font = &v.font;
        let row_h = ctx.fonts_mut(|f| f.row_height(font));
        let line_h = row_h * v.spacing;
        let pad = (line_h - row_h) / 2.0;
        let id = resp.id;

        if active && ctx.memory(|m| m.focused().is_none()) {
            resp.request_focus();
        }
        if active && resp.has_focus() {
            ctx.memory_mut(|m| {
                m.set_focus_lock_filter(id, egui::EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: false })
            });
            self.top = vs.top; // so Page Up/Down start from this pane's position
            self.keys(&ctx, font);
        }
        if active && let Some(t) = self.pending_top.take() {
            vs.top = t;
        }

        let lines = self.doc.line_count();
        let digits = lines.to_string().len().max(3);
        let gutter_w = if v.gutter { width(&ctx, font, &b"0".repeat(digits)) + 24.0 } else { 12.0 };
        let bar_w = 10.0;
        let text_rect = Rect::from_min_max(pos2(rect.left() + gutter_w, rect.top()), pos2(rect.right() - bar_w, rect.bottom()));
        let rows = (rect.height() / line_h).floor().max(1.0) as usize;
        if active {
            self.rows = rows;
        }
        let max_top = (lines - 1) as f64;
        let wrap = if v.wrap { (text_rect.width() - 8.0).max(width(&ctx, font, b"00")) } else { f32::INFINITY };
        if active {
            self.wrap_w = wrap;
        }
        let l = Lay { ctx: &ctx, font, wrap, row_h, extra: line_h - row_h };
        let origin = pos2(text_rect.left(), rect.top());

        // Mouse
        if resp.hovered() {
            let d = ctx.input(|i| i.smooth_scroll_delta);
            if d.y != 0.0 {
                vs.top = self.scroll_by(&l, vs.top, -d.y);
            }
            if !v.wrap {
                vs.scroll_x -= d.x;
            }
        }
        // Only the left button places the cursor and selects; the right button opens the menu.
        let primary = ctx.input(|i| {
            use egui::PointerButton::Primary;
            i.pointer.button_down(Primary) || i.pointer.button_pressed(Primary) || i.pointer.button_released(Primary)
        });
        // Right-clicking inside the selection keeps it (for the menu); outside, moves the cursor there.
        if resp.secondary_clicked()
            && let Some(p) = ctx.input(|i| i.pointer.interact_pos())
        {
            let pos = self.hit(&l, vs, origin, p);
            if !self.selection().is_some_and(|r| r.contains(&pos) || r.end == pos) {
                (self.cursor, self.anchor) = (pos, None);
            }
            resp.request_focus();
        }
        let mut edge_scroll = false;
        if let Some(p) = resp.interact_pointer_pos().filter(|_| primary) {
            let pos = self.hit(&l, vs, origin, p);
            let (pressed, shift) = ctx.input(|i| (i.pointer.primary_pressed(), i.modifiers.shift));
            if pressed && !shift {
                self.anchor = Some(pos);
            } else if pressed {
                self.anchor.get_or_insert(self.cursor);
            }
            self.cursor = pos;
            self.goal_x = None;
            self.typing = false;
            resp.request_focus();
            // Dragging past the top or bottom edge keeps selecting.
            if p.y < rect.top() || p.y > rect.bottom() {
                vs.top += if p.y < rect.top() { -1.0 } else { 1.0 };
                ctx.request_repaint();
            }
            // And near the left or right edge, sideways: within EDGE points of it (a maximised
            // window's edge is the screen's, which the mouse can't pass), faster the further in.
            const EDGE: f32 = 24.0;
            let (into_right, into_left) = (p.x - (text_rect.right() - EDGE), (text_rect.left() + EDGE) - p.x);
            if !v.wrap && resp.dragged() && !pressed && (into_right > 0.0 || (into_left > 0.0 && vs.scroll_x > 0.0)) {
                let step = |d: f32| (d * 0.6).clamp(2.0, 80.0);
                vs.scroll_x += if into_right > 0.0 { step(into_right) } else { -step(into_left) };
                edge_scroll = true;
                ctx.request_repaint();
            }
        }
        // Double-click selects a word, triple-click the whole line.
        if resp.triple_clicked() {
            let r = self.whole_line(self.doc.line_of(self.cursor));
            (self.anchor, self.cursor) = (Some(r.start), r.end);
        } else if resp.double_clicked() {
            let r = self.word_at(self.cursor);
            (self.anchor, self.cursor) = (Some(r.start), r.end);
        }

        // Keep the cursor on screen after keyboard moves (in the pane being typed in)
        if active && std::mem::take(&mut self.follow) {
            let (cl, _, caret) = self.caret(&l);
            if v.wrap {
                // Lines have different heights: measure down to the cursor's row.
                let first = vs.top.floor() as usize;
                let hidden = (vs.top - first as f64) as f32 * self.height(&l, first);
                if cl < first || (cl == first && caret.min.y < hidden) {
                    vs.top = cl as f64 + (caret.min.y / self.height(&l, cl)) as f64;
                } else {
                    if cl > first + rows {
                        vs.top = cl as f64;
                    }
                    let first = vs.top.floor() as usize;
                    let mut y = -(vs.top - first as f64) as f32 * self.height(&l, first);
                    for n in first..cl {
                        y += self.height(&l, n);
                    }
                    let below = y + caret.max.y + l.extra - rect.height();
                    if below > 0.0 {
                        vs.top = self.scroll_by(&l, vs.top, below);
                    }
                }
            } else {
                let (cl, rows) = (cl as f64, rows as f64);
                if cl < vs.top {
                    vs.top = (cl - rows / 3.0).max(0.0).min(cl);
                } else if cl > vs.top + rows - 1.0 {
                    vs.top = cl - rows + 1.0;
                }
            }
            let cx = caret.min.x;
            let w = text_rect.width();
            if cx < vs.scroll_x {
                vs.scroll_x = (cx - w * 0.25).max(0.0);
            } else if cx > vs.scroll_x + w - 20.0 {
                vs.scroll_x = cx - w * 0.75;
            }
        }

        // Scrollbar
        let track = Rect::from_min_max(pos2(rect.right() - bar_w, rect.top()), rect.right_bottom());
        let thumb_h = thumb_height(rect.height(), rows, lines);
        let bar = ui.interact(track, id.with("vbar"), Sense::click_and_drag());
        if let Some(p) = bar.interact_pointer_pos() {
            let t = ((p.y - rect.top() - thumb_h / 2.0) / (rect.height() - thumb_h).max(1.0)).clamp(0.0, 1.0);
            vs.top = t as f64 * max_top;
        }
        vs.top = vs.top.clamp(0.0, max_top);
        vs.scroll_x = if v.wrap { 0.0 } else { vs.scroll_x.max(0.0) };

        // Text
        let gutter = ui.painter_at(Rect::from_min_max(rect.min, pos2(text_rect.left(), rect.bottom())));
        let text = ui.painter_at(text_rect);
        let first = vs.top.floor() as usize;
        let x0 = text_rect.left() - vs.scroll_x;
        let sel = self.selection();
        let cur_line = self.doc.line_of(self.cursor);
        let space = width(&ctx, font, b" ");
        // Bracket pairs only show for a plain cursor: a selection (a search hit, say) ending
        // next to a bracket would otherwise light up that bracket and its far-away partner.
        let pair = if sel.is_none() { self.brackets() } else { None };
        // A selected word (within one line) is highlighted wherever else it appears on screen.
        let word = sel.clone().filter(|r| r.len() <= 100).map(|r| self.doc.bytes(r)).filter(|w| w.iter().all(|&c| class(c) == 1));
        let mut widest = 0.0f32;
        let mut y = rect.top() - (vs.top - first as f64) as f32 * self.height(&l, first);
        let mut n = first;
        while n < lines && y < rect.bottom() {
            let (s, b, g) = self.galley(&l, n);
            let h = g.size().y.max(row_h) + l.extra;
            let le = s + b.len();
            let o = pos2(x0, y + pad); // where the galley is drawn
            // A galley rect on screen, stretched over the line spacing at the line's top and bottom.
            let place = |r: Rect| {
                let top = if r.top() < 0.5 { y } else { o.y + r.top() };
                let bottom = if r.bottom() > g.size().y - 0.5 { y + h } else { o.y + r.bottom() };
                Rect::from_min_max(pos2(o.x + r.left(), top), pos2(o.x + r.right(), bottom))
            };
            let span = |a: usize, z: usize| spans(&g, char_of(&b, a), char_of(&b, z)).into_iter().map(place);
            if n == cur_line && active {
                let r = Rect::from_min_size(pos2(rect.left(), y), vec2(rect.width() - bar_w, h));
                ui.painter_at(rect).rect_filled(r, 0.0, t.line);
            }
            if let Some(re) = v.highlight {
                for m in re.find_iter(&b).take(200) {
                    for r in span(m.start(), m.end()) {
                        let r = Rect::from_min_max(pos2(r.left(), r.top() + 1.0), pos2(r.right().max(r.left() + 2.0), r.bottom() - 1.0));
                        text.rect_stroke(r, 2.0, (1.0, t.matches), egui::StrokeKind::Inside);
                    }
                }
            }
            if let Some(w) = &word {
                for i in memchr::memmem::find_iter(&b, w).take(200) {
                    let j = i + w.len();
                    if (i == 0 || class(b[i - 1]) != 1) && b.get(j).is_none_or(|&c| class(c) != 1) {
                        for r in span(i, j) {
                            text.rect_filled(r, 2.0, t.matches.gamma_multiply(0.35));
                        }
                    }
                }
            }
            if let Some((p, q)) = pair {
                for at in [p, q].into_iter().filter(|&x| x >= s && x < le) {
                    for r in span(at - s, at - s + 1) {
                        text.rect_filled(r, 2.0, t.matches.gamma_multiply(0.6));
                    }
                }
            }
            if let Some(r) = &sel
                && r.start <= le
                && r.end > s
            {
                let mut rs: Vec<Rect> = span(r.start.max(s) - s, r.end.min(le) - s).collect();
                if r.end > le
                    && let Some(last) = rs.last_mut()
                {
                    last.max.x += space;
                }
                for r in rs {
                    text.rect_filled(r, 2.0, t.selection);
                }
            }
            widest = widest.max(g.size().x);
            if n == cur_line {
                let c = g.pos_from_cursor(CCursor { index: CharIndex(char_of(&b, self.cursor.saturating_sub(s))), prefer_next_row: true });
                let c = place(c);
                let colour = if active { t.cursor } else { t.cursor.gamma_multiply(0.35) };
                text.rect_filled(Rect::from_min_max(pos2(c.left() - 1.0, c.top()), pos2(c.left() + 1.0, c.bottom())), 1.0, colour);
            }
            if v.whitespace {
                // One display char per glyph; a tab is drawn as 4 spaces.
                let mut kinds = Vec::with_capacity(b.len());
                for c in String::from_utf8_lossy(&b).chars() {
                    match c {
                        '\t' => kinds.extend([2u8, 3, 3, 3]),
                        ' ' => kinds.push(1),
                        _ => kinds.push(0),
                    }
                }
                let mark = (1.0, t.numbers);
                let mut k = 0;
                for row in &g.rows {
                    let cy = o.y + (row.min_y() + row.max_y()) / 2.0;
                    for gl in &row.glyphs {
                        let x = o.x + row.pos.x + gl.pos.x;
                        match kinds.get(k) {
                            Some(1) => {
                                text.circle_filled(pos2(x + gl.advance_width / 2.0, cy), 1.2, t.numbers);
                            }
                            Some(2) => {
                                let (a, z) = (x + 2.0, x + gl.advance_width * 4.0 - 3.0);
                                text.line_segment([pos2(a, cy), pos2(z, cy)], mark);
                                text.line_segment([pos2(z - 3.0, cy - 3.0), pos2(z, cy)], mark);
                                text.line_segment([pos2(z - 3.0, cy + 3.0), pos2(z, cy)], mark);
                            }
                            _ => {}
                        }
                        k += 1;
                    }
                }
                if n + 1 < lines
                    && let Some(row) = g.rows.last()
                {
                    let end = pos2(o.x + row.pos.x + row.size.x + 2.0, o.y + row.min_y());
                    text.text(end, Align2::LEFT_TOP, "¶", font.clone(), t.numbers);
                }
            }
            text.galley(o, g.clone(), fg);
            if v.gutter {
                let c = if n == cur_line { fg.gamma_multiply(0.7) } else { t.numbers };
                gutter.text(pos2(text_rect.left() - 14.0, y + pad), Align2::RIGHT_TOP, (n + 1).to_string(), font.clone(), c);
            }
            y += h;
            n += 1;
        }

        // Selecting sideways stops a little past the end of the longest line on screen, not
        // in endless empty space.
        if edge_scroll {
            vs.scroll_x = vs.scroll_x.min((widest + 4.0 * space - text_rect.width()).max(0.0));
        }

        // Sideways scrollbar along the bottom, when the lines on screen are wider than the pane.
        let content_w = widest + 4.0 * space;
        let mut hbar = None;
        if !v.wrap && (content_w > text_rect.width() || vs.scroll_x > 0.0) {
            let content_w = content_w.max(vs.scroll_x + text_rect.width());
            let htrack = Rect::from_min_max(pos2(text_rect.left(), rect.bottom() - bar_w), pos2(text_rect.right(), rect.bottom()));
            let thumb_w = (htrack.width() * text_rect.width() / content_w).max(28.0).min(htrack.width());
            let room = (htrack.width() - thumb_w).max(1.0);
            let max_x = content_w - text_rect.width();
            let b = ui.interact(htrack, id.with("hbar"), Sense::click_and_drag());
            if let Some(p) = b.interact_pointer_pos() {
                let t = ((p.x - htrack.left() - thumb_w / 2.0) / room).clamp(0.0, 1.0);
                vs.scroll_x = t * max_x;
                ctx.request_repaint();
            }
            let x = htrack.left() + (vs.scroll_x / max_x).clamp(0.0, 1.0) * room;
            let alpha = if b.hovered() || b.dragged() { 0.35 } else { 0.14 };
            let thumb = Rect::from_min_size(pos2(x, htrack.top() + 2.0), vec2(thumb_w, bar_w - 4.0));
            ui.painter().rect_filled(thumb, CornerRadius::same(4), fg.gamma_multiply(alpha));
            hbar = Some(b);
        }

        // Scrollbar thumb, drawn last so it sits on top
        if lines > 1 {
            let y = rect.top() + (vs.top / max_top) as f32 * (rect.height() - thumb_h);
            let alpha = if bar.hovered() || bar.dragged() { 0.35 } else { 0.14 };
            let thumb = Rect::from_min_size(pos2(track.left() + 2.0, y), vec2(bar_w - 4.0, thumb_h));
            ui.painter().rect_filled(thumb, CornerRadius::same(4), fg.gamma_multiply(alpha));
        }
        if active {
            (self.top, self.scroll_x) = (vs.top, vs.scroll_x);
        }
        let resp = resp.union(bar);
        match hbar {
            Some(h) => resp.union(h),
            None => resp,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::Query;

    fn text(e: &Editor) -> String {
        String::from_utf8(e.doc.bytes(0..e.doc.len())).unwrap()
    }

    fn re(text: &str, regex: bool) -> Regex {
        Query { text: text.into(), case: true, word: false, regex }.build().unwrap()
    }

    #[test]
    fn edit_find_replace_tools_undo_save() {
        let mut e = Editor::new(0);
        e.doc.crlf = false;
        e.insert(b"alpha beta\ngamma alpha\nalpha", false);

        // find wraps around, and an empty regex match doesn't get stuck
        e.cursor = 0;
        e.anchor = None;
        assert!(e.find_next(&re("alpha", false), true));
        assert_eq!(e.selection(), Some(0..5));
        assert!(e.find_next(&re("alpha", false), true));
        assert_eq!(e.selection(), Some(17..22));
        assert!(e.find_next(&re("^", true), true));
        let first = e.cursor;
        assert!(e.find_next(&re("^", true), true));
        assert_ne!(e.cursor, first);

        // replace one (only when the selection is a match), regex groups, replace all
        e.jump(0..5);
        e.replace_one(&re(r"(al)pha", true), "[$1]", true);
        assert!(text(&e).starts_with("[al] beta"));
        e.replace_all(&re("alpha", false), "$X", false);
        assert_eq!(text(&e), "[al] beta\ngamma $X\n$X");
        assert_eq!(e.msg.take().as_deref(), Some("Replaced 2"));

        // tools run on the selection only, and each is one undo step
        e.jump(0..4);
        e.transform("b64", |b| Ok(b.iter().rev().copied().collect()));
        assert_eq!(text(&e), "]la[ beta\ngamma $X\n$X");
        e.undo_redo(false);
        assert_eq!(text(&e), "[al] beta\ngamma $X\n$X");
        e.undo_redo(true);
        assert_eq!(text(&e), "]la[ beta\ngamma $X\n$X");
        e.transform("fail", |_| Err("nope".into()));
        assert_eq!(e.msg.take().as_deref(), Some("fail: nope"));

        // line tools
        e.anchor = None;
        e.cursor = 12; // inside "gamma"
        e.duplicate_line();
        assert_eq!(text(&e), "]la[ beta\ngamma $X\ngamma $X\n$X");
        e.delete_line();
        e.delete_line();
        assert_eq!(text(&e), "]la[ beta\ngamma $X"); // the second delete took the last line
        e.set_line_endings(true);
        assert_eq!(text(&e), "]la[ beta\r\ngamma $X");
        assert!(e.doc.crlf);

        // save goes through a temp file, reopens, and keeps the selection
        let path = std::env::temp_dir().join("te_editor_test.txt");
        std::fs::write(&path, "old").unwrap();
        e.path = Some(path.clone());
        e.jump(0..4);
        assert!(e.save(false));
        while e.poll().is_none() {
            std::thread::yield_now();
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "]la[ beta\r\ngamma $X");
        assert!(!e.modified && !path.with_extension("txt.te-tmp").exists());
        assert_eq!(e.selection(), Some(0..4));
        assert_eq!(text(&e), "]la[ beta\r\ngamma $X");
        let _ = std::fs::remove_file(&path);
    }

    /// Drag-selecting to the right edge of a long line scrolls sideways and keeps extending the
    /// selection; it stops a little past the end of the line.
    #[test]
    fn drag_select_scrolls_sideways() {
        use egui::{PointerButton, RawInput};
        let mut e = Editor::new(0);
        e.insert(&[b"start ".as_slice(), &b"x".repeat(3000), b" end\nshort"].concat(), false);
        (e.cursor, e.anchor) = (0, None);
        let ctx = egui::Context::default();
        let view = View { font: FontId::monospace(14.0), theme: Theme::from_pair(Color32::BLACK, Color32::WHITE), gutter: true, spacing: 1.25, wrap: false, highlight: None, whitespace: false };
        let mut vs = PaneView::default();
        let screen = Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 400.0));
        let frame = |events: Vec<Event>, vs: &mut PaneView, e: &mut Editor| {
            let input = RawInput { screen_rect: Some(screen), events, ..Default::default() };
            let _ = ctx.run_ui(input, |ui| {
                e.draw(ui, &view, true, vs);
            });
        };
        let button = |p, pressed| Event::PointerButton { pos: p, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
        let start = pos2(100.0, 10.0);
        frame(vec![Event::PointerMoved(start)], &mut vs, &mut e);
        frame(vec![button(start, true)], &mut vs, &mut e);
        let edge = pos2(785.0, 12.0); // inside the right edge zone, just left of the scrollbar
        frame(vec![Event::PointerMoved(pos2(400.0, 11.0))], &mut vs, &mut e);
        frame(vec![Event::PointerMoved(edge)], &mut vs, &mut e);
        for _ in 0..400 {
            frame(vec![], &mut vs, &mut e); // mouse held still at the edge
        }
        assert!(vs.scroll_x > 1000.0, "scrolled only {}", vs.scroll_x);
        let sel = e.selection().unwrap();
        assert!(sel.start < 20 && sel.end > 300, "selection {sel:?}");
        // Held long enough, it reaches the end of the line and stops there.
        for _ in 0..5000 {
            frame(vec![], &mut vs, &mut e);
        }
        let line_w = width(&ctx, &view.font, &e.doc.bytes(0..e.doc.line_end(0)));
        assert!(vs.scroll_x < line_w, "{} past a {line_w} line", vs.scroll_x);
        assert_eq!(e.selection().unwrap().end, e.doc.line_end(0));
        frame(vec![button(edge, false)], &mut vs, &mut e);

        // The sideways scrollbar along the bottom: dragging its thumb to the left scrolls back.
        let bar = pos2(400.0, 395.0);
        frame(vec![Event::PointerMoved(bar)], &mut vs, &mut e);
        frame(vec![button(bar, true)], &mut vs, &mut e);
        frame(vec![Event::PointerMoved(pos2(0.0, 395.0))], &mut vs, &mut e);
        frame(vec![button(pos2(0.0, 395.0), false)], &mut vs, &mut e);
        assert_eq!(vs.scroll_x, 0.0);
    }

    /// With word wrap a long line takes several rows: no sideways scrolling, clicks below the
    /// first row land further along the same line, and Up/Down move between its rows.
    #[test]
    fn word_wrap() {
        use egui::{PointerButton, RawInput};
        let mut e = Editor::new(0);
        e.insert(&[b"word ".repeat(400).as_slice(), b"\nshort"].concat(), false);
        (e.cursor, e.anchor) = (0, None);
        let ctx = egui::Context::default();
        let view = View { font: FontId::monospace(14.0), theme: Theme::from_pair(Color32::BLACK, Color32::WHITE), gutter: true, spacing: 1.25, wrap: true, highlight: None, whitespace: false };
        let mut vs = PaneView { top: 0.0, scroll_x: 50.0 };
        let screen = Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0));
        let frame = |events: Vec<Event>, vs: &mut PaneView, e: &mut Editor| {
            let input = RawInput { screen_rect: Some(screen), events, ..Default::default() };
            let _ = ctx.run_ui(input, |ui| {
                e.draw(ui, &view, true, vs);
            });
        };
        let click = |p| {
            let b = |pressed| Event::PointerButton { pos: p, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
            vec![Event::PointerMoved(p), b(true), b(false)]
        };
        let key = |key| vec![Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE }];
        frame(vec![], &mut vs, &mut e);
        frame(vec![], &mut vs, &mut e);
        assert_eq!(vs.scroll_x, 0.0);
        let first_end = e.doc.line_end(0);
        // Third row of the long line.
        frame(click(pos2(200.0, 50.0)), &mut vs, &mut e);
        assert!(e.cursor > 100 && e.cursor < first_end, "clicked to {}", e.cursor);
        // Down from the start stays on the long line, one row on.
        e.cursor = 0;
        frame(key(Key::ArrowDown), &mut vs, &mut e);
        assert!(e.cursor > 50 && e.cursor < 150, "down went to {}", e.cursor);
        frame(key(Key::ArrowUp), &mut vs, &mut e);
        assert_eq!(e.cursor, 0);
        // The short line sits below all the rows of the long one.
        frame(click(pos2(100.0, 590.0)), &mut vs, &mut e);
        assert!(e.cursor > first_end, "clicked to {}", e.cursor);
        // Up from it lands on the long line's last row, not its first.
        frame(key(Key::ArrowUp), &mut vs, &mut e);
        assert!(e.cursor > first_end - 150 && e.cursor < first_end, "up went to {}", e.cursor);
    }

    #[test]
    fn edge_cases_and_failed_saves() {
        // Every operation on an empty document is a harmless no-op.
        let mut e = Editor::new(1);
        e.doc.crlf = false;
        e.delete_line();
        e.duplicate_line(); // duplicating the one empty line adds a newline
        assert_eq!(e.doc.len(), 1);
        e.undo_redo(false);
        e.undo_redo(true);
        e.undo_redo(false);
        e.undo_redo(false); // nothing left to undo
        assert!(!e.find_next(&re("x", false), true));
        assert!(!e.find_next(&re("x", false), false));
        e.transform("t", |b| Ok(b.to_vec()));
        e.replace_all(&re("x", false), "y", false);
        e.set_line_endings(false);
        e.delete(0..0);
        assert_eq!(e.doc.len(), 0);

        // A tool that panics leaves the text alone and reports it.
        e.insert(b"keep me", false);
        e.select_all();
        e.transform("boom", |_| panic!("library bug"));
        assert_eq!(text(&e), "keep me");
        assert!(e.msg.take().unwrap().contains("crashed"));

        let dir = std::env::temp_dir().join("te_save_tests");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Saving while the file is (re)opening is refused, so the empty placeholder can't overwrite it.
        let file = dir.join("opening.txt");
        std::fs::write(&file, "original").unwrap();
        let mut opening = Editor::open(2, file.clone());
        assert!(!opening.save(false));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "original");

        // Saving into a folder that doesn't exist fails cleanly and leaves no temp file behind.
        e.path = Some(dir.join("missing").join("x.txt"));
        assert!(!e.save(false));
        assert!(e.msg.take().unwrap().starts_with("Save failed"));
        assert_eq!(text(&e), "keep me");

        // A read-only target can't be replaced: the original stays, the text is kept in the temp file.
        let ro = dir.join("readonly.txt");
        std::fs::write(&ro, "old").unwrap();
        let mut perm = std::fs::metadata(&ro).unwrap().permissions();
        perm.set_readonly(true);
        std::fs::set_permissions(&ro, perm.clone()).unwrap();
        e.path = Some(ro.clone());
        e.save(false);
        while e.poll().is_none() && e.loading.is_some() {
            std::thread::yield_now();
        }
        assert_eq!(std::fs::read_to_string(&ro).unwrap(), "old");
        assert_eq!(std::fs::read_to_string(dir.join("readonly.txt.te-tmp")).unwrap(), "keep me");
        assert_eq!(text(&e), "keep me");
        #[allow(clippy::permissions_set_readonly_false)] // Windows: clears the read-only attribute
        perm.set_readonly(false);
        std::fs::set_permissions(&ro, perm).unwrap();
        drop(e);
        drop(opening);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_memory_is_bounded() {
        let mut e = Editor::new(3);
        e.insert(&b"line of text\n".repeat(20_000), false);
        // Thousands of scattered single edits: each adds pieces, and each is its own undo step.
        for i in 0..3000usize {
            e.anchor = None;
            e.cursor = (i * 7919) % e.doc.len();
            e.insert(b"x\n", false);
        }
        let held: usize = e.undo.iter().map(|(p, _)| p.len()).sum();
        let last = e.undo.last().map_or(0, |(p, _)| p.len());
        assert!(held <= UNDO_PIECES + last, "undo holds {held} pieces");
        assert!(e.undo.len() <= UNDO_LIMIT);
        // Undo still works after trimming.
        let before = e.doc.len();
        e.undo_redo(false);
        assert_eq!(e.doc.len(), before - 2);
    }

    #[test]
    fn background_find_and_cancel() {
        // Tiny slices give the same answers as one big search, including matches across slice edges.
        let mut small = Editor::new(5);
        small.insert(b"abcabcXYZabcXYZab", false);
        let xyz = re("cXYZa", false);
        let never = AtomicBool::new(false);
        for (r, fwd) in [(0..17, true), (0..17, false), (3..12, true), (3..12, false), (9..10, true)] {
            assert_eq!(find_sliced(&small.doc, &xyz, r.clone(), fwd, &never, 2).flatten(), small.doc.find_in(&xyz, r, fwd));
        }

        // A document over the threshold is searched in the background.
        let mut e = Editor::new(4);
        e.doc.crlf = false;
        e.insert(&b"lorem ipsum
".repeat(2_000_000), false);
        let at = e.doc.len();
        e.insert(b"NEEDLE", false);
        let wait = |e: &mut Editor| {
            while e.is_finding() {
                e.poll_find();
                std::thread::yield_now();
            }
        };
        for forward in [true, false] {
            (e.cursor, e.anchor) = (0, None);
            assert!(e.find_next(&re("NEEDLE", false), forward));
            assert!(e.is_finding());
            wait(&mut e);
            assert_eq!(e.selection(), Some(at..at + 6));
        }

        // Esc (cancel) stops it and says so; typing cancels a running find too.
        assert!(e.find_next(&re("MISSING", false), true));
        e.cancel_find(true);
        assert!(!e.is_finding());
        assert_eq!(e.msg.take().as_deref(), Some("Search cancelled"));
        e.find_next(&re("MISSING", false), true);
        e.insert(b"x", false);
        assert!(!e.is_finding());
        // A miss over the whole document reports it.
        e.find_next(&re("MISSING", false), true);
        wait(&mut e);
        assert_eq!(e.msg.take().as_deref(), Some("No matches"));
    }

    #[test]
    fn paste_uses_the_documents_line_endings() {
        for (doc_crlf, want) in [(true, "a\r\nb\r\nc"), (false, "a\nb\nc")] {
            for clip in ["a\nb\nc", "a\r\nb\r\nc", "a\r\nb\nc"] {
                let mut e = Editor::new(9);
                e.doc.crlf = doc_crlf;
                e.paste(clip);
                assert_eq!(text(&e), want, "pasting {clip:?} into a {} document", if doc_crlf { "CRLF" } else { "LF" });
            }
        }
        // Paste replaces the selection, as typing does.
        let mut e = Editor::new(10);
        e.doc.crlf = false;
        e.insert(b"hello world", false);
        e.jump(0..5);
        e.paste("bye");
        assert_eq!(text(&e), "bye world");
    }

    #[test]
    fn scrollbar_survives_tiny_panes() {
        // The crash: a pane under 28 points tall (small window, big panels) panicked here.
        for track in [0.0, 0.5, 1.0, 12.0, 27.9, 28.0, 29.0, 300.0, f32::MIN] {
            for (rows, lines) in [(1, 1), (1, 12_000_000), (40, 40), (0, 0)] {
                let h = thumb_height(track, rows, lines);
                assert!(h >= 0.0 && h <= track.max(0.0), "track {track}, rows {rows}, lines {lines}: {h}");
                if track >= 28.0 {
                    assert!(h >= 28.0);
                }
            }
        }
    }

    #[test]
    fn word_line_and_bracket_editing() {
        let mut e = Editor::new(0);
        e.doc.crlf = false;
        e.insert(b"    foo_bar(x, y) + z\nnext line", false);
        let ctx = egui::Context::default();
        let font = FontId::monospace(14.0);
        let key = |e: &mut Editor, k: Key, m: Modifiers| e.key(&ctx, &font, k, m);

        // Ctrl+Left/Right stop at word starts and cross lines at the ends
        e.cursor = 0;
        let mut stops = Vec::new();
        for _ in 0..9 {
            key(&mut e, Key::ArrowRight, Modifiers::COMMAND);
            stops.push(e.cursor);
        }
        assert_eq!(stops, [4, 11, 12, 13, 15, 16, 18, 20, 21]);
        key(&mut e, Key::ArrowRight, Modifiers::COMMAND);
        assert_eq!(e.cursor, 22, "line end crosses to the next line");
        key(&mut e, Key::ArrowLeft, Modifiers::COMMAND);
        assert_eq!(e.cursor, 21);
        key(&mut e, Key::ArrowLeft, Modifiers::COMMAND);
        assert_eq!(e.cursor, 20);

        // double-click word, including just after it; a run of spaces; a lone bracket
        assert_eq!(e.word_at(6), 4..11);
        assert_eq!(e.word_at(11), 4..11);
        assert_eq!(e.word_at(1), 0..4);
        assert_eq!(e.word_at(16), 15..16);

        // Ctrl+Backspace deletes back to the word start
        e.cursor = 11;
        key(&mut e, Key::Backspace, Modifiers::COMMAND);
        assert!(text(&e).starts_with("    (x, y)"));
        e.undo_redo(false);

        // brackets pair up both ways
        e.cursor = 11;
        assert_eq!(e.bracket_pair(), Some((11, 16)));
        e.cursor = 17;
        assert_eq!(e.bracket_pair(), Some((16, 11)));

        // Ctrl+L selects the line, again adds the next
        e.cursor = 3;
        e.select_line();
        assert_eq!(e.selection(), Some(0..22));
        e.select_line();
        assert_eq!(e.selection(), Some(0..31));

        // Enter keeps the indentation
        e.anchor = None;
        e.cursor = 15;
        key(&mut e, Key::Enter, Modifiers::NONE);
        assert!(text(&e).starts_with("    foo_bar(x, \n    y)"), "{}", text(&e));
        e.undo_redo(false);

        // Tab on several lines indents them, Shift+Tab takes it back off
        (e.anchor, e.cursor) = (Some(2), 25);
        key(&mut e, Key::Tab, Modifiers::NONE);
        assert_eq!(text(&e), "\t    foo_bar(x, y) + z\n\tnext line");
        key(&mut e, Key::Tab, Modifiers::SHIFT);
        key(&mut e, Key::Tab, Modifiers::SHIFT);
        assert_eq!(text(&e), "foo_bar(x, y) + z\nnext line");

        // Alt+Down / Alt+Up move the line and the cursor with it
        e.anchor = None;
        e.cursor = 2;
        key(&mut e, Key::ArrowDown, Modifiers::ALT);
        assert_eq!(text(&e), "next line\nfoo_bar(x, y) + z");
        assert_eq!(e.cursor, 12);
        key(&mut e, Key::ArrowUp, Modifiers::ALT);
        assert_eq!(text(&e), "foo_bar(x, y) + z\nnext line");
        assert_eq!(e.cursor, 2);
        key(&mut e, Key::ArrowUp, Modifiers::ALT); // already at the top: nothing
        assert_eq!(text(&e), "foo_bar(x, y) + z\nnext line");
    }

    #[test]
    fn move_lines_keeps_crlf() {
        let mut e = Editor::new(0);
        e.insert(b"a\r\nb\r\nc", false);
        e.cursor = 0;
        e.move_lines(false);
        assert_eq!(text(&e), "b\r\na\r\nc");
        assert_eq!(e.cursor, 3);
    }

    #[test]
    fn notices_other_programs_changing_the_file() {
        let p = std::env::temp_dir().join(format!("te-disk-{}.txt", std::process::id()));
        std::fs::write(&p, "one").unwrap();
        let wait = |e: &mut Editor| while e.loading.is_some() {
            e.poll();
        };
        let mut e = Editor::open(0, p.clone());
        wait(&mut e);
        e.check_disk();
        assert!(e.loading.is_none() && !e.disk_changed, "unchanged: nothing happens");
        // unedited: reloads by itself
        std::fs::write(&p, "two!").unwrap();
        e.check_disk();
        wait(&mut e);
        assert_eq!(text(&e), "two!");
        // edited: asks instead, once
        e.insert(b"mine ", false);
        std::fs::write(&p, "three").unwrap();
        e.check_disk();
        assert!(e.disk_changed && e.loading.is_none());
        std::fs::write(&p, "three, again").unwrap();
        e.check_disk();
        assert!(e.disk_changed, "asks again after another change");
        e.ignore_disk();
        std::fs::write(&p, "four").unwrap();
        e.check_disk();
        assert!(!e.disk_changed, "ignored until reopened");
        assert_eq!(text(&e), "mine two!");
        let _ = std::fs::remove_file(&p);
    }
}
