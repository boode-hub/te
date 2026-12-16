//! Document model. The file is memory-mapped, never read into RAM. Edits live in a piece table
//! on top of the mapping. A sparse newline index (one count per 64 KiB chunk) means any line
//! lookup scans at most 64 KiB, no matter how big the file is.

use memchr::memchr_iter;
use memmap2::Mmap;
use regex::bytes::Regex;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::JoinHandle;

const CHUNK: usize = 64 * 1024;
const BLOCK: usize = 8 << 20;
const OVERLAP: usize = 64 << 10;
const CONTEXT: usize = 256;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Src {
    Orig,
    Add,
}

#[derive(Clone, Copy, Debug)]
pub struct Piece {
    src: Src,
    start: usize,
    len: usize,
    nl: usize,
    /// For original-file pieces: newlines in the file before `start`, so finding a line inside
    /// the piece scans one 64 KiB chunk instead of two.
    base: usize,
}

/// Files smaller than this are read into memory and the file is closed at once, so te never
/// locks them. Bigger ones are memory-mapped: Windows then blocks other programs from
/// truncating or replacing that file until its tab is closed (appending still works).
const READ_LIMIT: u64 = 64 << 20;

/// The file's original bytes.
enum Orig {
    Mem(Vec<u8>),
    Map(Mmap),
}

impl std::ops::Deref for Orig {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Orig::Mem(v) => v,
            Orig::Map(m) => m,
        }
    }
}

/// Cloning is cheap: the original bytes, index and typed-text buffer are shared (the buffer is
/// copied only if it is typed into while a clone is alive). That is how a background search
/// gets its own snapshot.
#[derive(Clone)]
pub struct Doc {
    orig: Option<Arc<Orig>>,
    /// index[i] = number of '\n' in orig before byte i*CHUNK; last entry = total.
    index: Arc<Vec<usize>>,
    add: Arc<Vec<u8>>,
    pieces: Vec<Piece>,
    /// Totals over `pieces`, kept up to date so length and line count are O(1) (asked many
    /// times a frame).
    len: usize,
    nl: usize,
    /// (byte offset, newlines before) at the start of each piece, plus a final (len, nl), so
    /// lookups binary-search instead of walking every piece. Rebuilt lazily after an edit.
    starts: std::cell::OnceCell<Vec<(usize, usize)>>,
    pub crlf: bool,
    /// How the file is stored on disk. The text itself is always held as UTF-8.
    pub enc: Enc,
}

/// A file's text encoding. Only files read into memory (under READ_LIMIT) are converted; bigger
/// ones are shown as UTF-8.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Enc {
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
    /// Windows-1252, what Windows calls "ANSI" on Western systems.
    Ansi,
}

impl Enc {
    pub const ALL: [Enc; 5] = [Enc::Utf8, Enc::Utf8Bom, Enc::Utf16Le, Enc::Utf16Be, Enc::Ansi];

    pub fn name(self) -> &'static str {
        match self {
            Enc::Utf8 => "UTF-8",
            Enc::Utf8Bom => "UTF-8 BOM",
            Enc::Utf16Le => "UTF-16 LE",
            Enc::Utf16Be => "UTF-16 BE",
            Enc::Ansi => "ANSI",
        }
    }
}

/// Windows-1252 bytes 0x80..=0x9F. The five bytes it leaves undefined map to the same code
/// point (as Windows does), so every byte survives a round trip.
const CP1252: [char; 32] = [
    '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8D}', 'Ž', '\u{8F}', //
    '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9D}', 'ž', 'Ÿ',
];

/// File bytes to UTF-8 text plus the encoding they were in: a BOM decides, else text that isn't
/// valid UTF-8 (and has no NUL bytes, so isn't binary) is taken as Windows-1252.
pub fn decode(v: Vec<u8>) -> (Vec<u8>, Enc) {
    let utf16 = |b: &[u8], le: bool| {
        let units: Vec<u16> = b.chunks(2).map(|c| if c.len() < 2 { 0xFFFD } else if le { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) }).collect();
        String::from_utf16_lossy(&units).into_bytes()
    };
    if v.starts_with(b"\xEF\xBB\xBF") {
        (v[3..].to_vec(), Enc::Utf8Bom)
    } else if v.starts_with(b"\xFF\xFE") {
        (utf16(&v[2..], true), Enc::Utf16Le)
    } else if v.starts_with(b"\xFE\xFF") {
        (utf16(&v[2..], false), Enc::Utf16Be)
    } else if std::str::from_utf8(&v).is_err() && !v.contains(&0) {
        let s: String = v.iter().map(|&b| if (0x80..0xA0).contains(&b) { CP1252[b as usize - 0x80] } else { b as char }).collect();
        (s.into_bytes(), Enc::Ansi)
    } else {
        (v, Enc::Utf8)
    }
}

/// UTF-8 text to file bytes in `enc`. Fails, naming the character, if ANSI can't hold it.
pub fn encode(text: &[u8], enc: Enc) -> Result<Vec<u8>, String> {
    let s = String::from_utf8_lossy(text);
    let utf16 = |le: bool| {
        let mut out = if le { vec![0xFF, 0xFE] } else { vec![0xFE, 0xFF] };
        for u in s.encode_utf16() {
            out.extend(if le { u.to_le_bytes() } else { u.to_be_bytes() });
        }
        out
    };
    Ok(match enc {
        Enc::Utf8 => text.to_vec(),
        Enc::Utf8Bom => [b"\xEF\xBB\xBF", text].concat(),
        Enc::Utf16Le => utf16(true),
        Enc::Utf16Be => utf16(false),
        Enc::Ansi => s
            .chars()
            .map(|c| match c as u32 {
                0..0x80 | 0xA0..0x100 => Ok(c as u8),
                _ => CP1252.iter().position(|&x| x == c).map(|i| 0x80 + i as u8).ok_or(format!("\"{c}\" can't be saved as ANSI; pick UTF-8 under Edit > Encoding")),
            })
            .collect::<Result<_, _>>()?,
    })
}

pub struct Loading {
    pub path: PathBuf,
    pub done: Arc<AtomicUsize>,
    pub total: usize,
    handle: JoinHandle<io::Result<Doc>>,
}

impl Loading {
    pub fn is_finished(&self) -> bool {
        self.handle.is_finished()
    }
    pub fn join(self) -> io::Result<Doc> {
        self.handle.join().unwrap_or_else(|_| Err(io::Error::other("loader panicked")))
    }
}

fn count_nl(b: &[u8]) -> usize {
    // Plain filter-count auto-vectorizes and beats memchr on dense newlines.
    b.iter().filter(|&&c| c == b'\n').count()
}

/// Opens in the background; the UI polls `Loading`.
pub fn open(path: PathBuf) -> Loading {
    let total = std::fs::metadata(&path).map(|m| m.len() as usize).unwrap_or(0);
    let done = Arc::new(AtomicUsize::new(0));
    let (p, d) = (path.clone(), done.clone());
    let handle = std::thread::spawn(move || load(&p, &d));
    Loading { path, done, total, handle }
}

/// Reads or maps the file and builds the newline index. `done` counts bytes indexed, for progress bars.
pub fn load(path: &Path, done: &AtomicUsize) -> io::Result<Doc> {
    use std::io::Read;
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    if len == 0 {
        return Ok(Doc::new());
    }
    let mut enc = Enc::Utf8;
    let map = if len < READ_LIMIT {
        let mut v = Vec::with_capacity(len as usize);
        file.read_to_end(&mut v)?;
        let (text, e) = decode(v);
        if text.is_empty() {
            // Just a BOM: an empty document that keeps its encoding.
            return Ok(Doc { enc: e, ..Doc::new() });
        }
        enc = e;
        Orig::Mem(text)
    } else {
        // SAFETY: the mapping locks the file against truncation on Windows, so it can't shrink under us.
        Orig::Map(unsafe { Mmap::map(&file)? })
    };
    drop(file);
    // Count newlines per chunk on all cores (page faults dominate, so threads help), then
    // prefix-sum. Each thread takes at least 4 MiB, so small files use one.
    let mut counts = vec![0; map.len().div_ceil(CHUNK)];
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).min(counts.len().div_ceil(64));
    let per = counts.len().div_ceil(threads);
    std::thread::scope(|s| {
        for (t, out) in counts.chunks_mut(per).enumerate() {
            let map = &map;
            s.spawn(move || {
                for (j, c) in out.iter_mut().enumerate() {
                    let st = (t * per + j) * CHUNK;
                    *c = count_nl(&map[st..(st + CHUNK).min(map.len())]);
                    if j % 256 == 255 {
                        done.fetch_add(256 * CHUNK, Ordering::Relaxed);
                    }
                }
            });
        }
    });
    let mut index = Vec::with_capacity(counts.len() + 1);
    index.push(0);
    for c in counts {
        index.push(index.last().unwrap() + c);
    }
    let mut doc = Doc::from_map(map, index);
    doc.enc = enc;
    Ok(doc)
}

impl Doc {
    pub fn new() -> Doc {
        Doc { orig: None, index: Arc::new(vec![0]), add: Arc::default(), pieces: Vec::new(), len: 0, nl: 0, starts: Default::default(), crlf: cfg!(windows), enc: Enc::Utf8 }
    }

    fn from_map(map: Orig, index: Vec<usize>) -> Doc {
        let crlf = memchr::memmem::find(&map[..map.len().min(CHUNK)], b"\r\n").is_some();
        let (len, nl) = (map.len(), *index.last().unwrap());
        let pieces = vec![Piece { src: Src::Orig, start: 0, len, nl, base: 0 }];
        Doc { orig: Some(Arc::new(map)), index: Arc::new(index), add: Arc::default(), pieces, len, nl, starts: Default::default(), crlf, enc: Enc::Utf8 }
    }

    fn orig(&self) -> &[u8] {
        self.orig.as_deref().map_or(&[], |m| &m[..])
    }

    /// True if the file is memory-mapped (and so locked against being replaced while open).
    pub fn is_mapped(&self) -> bool {
        matches!(self.orig.as_deref(), Some(Orig::Map(_)))
    }

    fn slice(&self, p: &Piece) -> &[u8] {
        let buf = if p.src == Src::Orig { self.orig() } else { &self.add };
        &buf[p.start..p.start + p.len]
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn line_count(&self) -> usize {
        self.nl + 1
    }

    /// Newlines in orig before byte `off`.
    fn orig_nl_before(&self, off: usize) -> usize {
        let c = off / CHUNK;
        self.index[c] + count_nl(&self.orig()[c * CHUNK..off])
    }

    /// Byte offset of the k-th (1-based) newline in orig.
    ///
    /// A mapped file can still be overwritten in place by another program (Windows blocks only
    /// truncating it), so the bytes may no longer match the index built at load. Lookups here
    /// then return a nearby position instead of panicking; File > Reload brings it back in step.
    fn orig_nth_nl(&self, k: usize) -> usize {
        let c = self.index.partition_point(|&x| x < k).saturating_sub(1);
        let start = c * CHUNK;
        let end = (start + CHUNK).min(self.orig().len());
        memchr_iter(b'\n', &self.orig()[start..end]).nth(k.saturating_sub(self.index[c] + 1)).map_or(end.saturating_sub(1), |i| start + i)
    }

    /// Newlines in the first `k` bytes of piece `p`.
    fn nl_in(&self, p: &Piece, k: usize) -> usize {
        match p.src {
            Src::Orig => self.orig_nl_before(p.start + k).saturating_sub(p.base).min(p.nl),
            Src::Add => count_nl(&self.add[p.start..p.start + k]),
        }
    }

    fn starts(&self) -> &[(usize, usize)] {
        self.starts.get_or_init(|| {
            let mut v = Vec::with_capacity(self.pieces.len() + 1);
            let (mut pos, mut nl) = (0, 0);
            for p in &self.pieces {
                v.push((pos, nl));
                pos += p.len;
                nl += p.nl;
            }
            v.push((pos, nl));
            v
        })
    }

    /// Index of the piece containing byte `off` (pieces.len() if `off` is at or past the end).
    fn piece_at(&self, off: usize) -> usize {
        self.starts().partition_point(|&(o, _)| o <= off).saturating_sub(1).min(self.pieces.len())
    }

    pub fn bytes(&self, r: Range<usize>) -> Vec<u8> {
        if r.start >= r.end {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(r.len().min(self.len.saturating_sub(r.start)));
        let first = self.piece_at(r.start);
        let mut pos = self.starts()[first].0;
        for p in &self.pieces[first..] {
            let (ps, pe) = (pos, pos + p.len);
            pos = pe;
            if pe <= r.start {
                continue;
            }
            if ps >= r.end {
                break;
            }
            out.extend_from_slice(&self.slice(p)[r.start.max(ps) - ps..r.end.min(pe) - ps]);
        }
        out
    }

    pub fn line_start(&self, n: usize) -> usize {
        if n == 0 {
            return 0;
        }
        if n > self.nl {
            return self.len;
        }
        // The piece holding the n-th newline: the last one with fewer than n newlines before it.
        let i = self.starts().partition_point(|&(_, nl)| nl < n) - 1;
        let (pos, before) = self.starts()[i];
        let (p, rem) = (&self.pieces[i], n - before);
        let k = match p.src {
            Src::Orig => self.orig_nth_nl(p.base + rem).saturating_sub(p.start),
            Src::Add => memchr_iter(b'\n', self.slice(p)).nth(rem - 1).unwrap_or(p.len.saturating_sub(1)),
        };
        (pos + k.min(p.len.saturating_sub(1)) + 1).min(self.len)
    }

    /// End of line n, before its "\n" or "\r\n".
    pub fn line_end(&self, n: usize) -> usize {
        if n + 1 >= self.line_count() {
            return self.len();
        }
        let e = self.line_start(n + 1) - 1;
        if e > 0 && self.bytes(e - 1..e) == b"\r" && e > self.line_start(n) { e - 1 } else { e }
    }

    pub fn line_of(&self, off: usize) -> usize {
        if off >= self.len {
            return self.nl;
        }
        let i = self.piece_at(off);
        let (pos, line) = self.starts()[i];
        let p = &self.pieces[i];
        line + self.nl_in(p, off - pos)
    }

    pub fn next_char(&self, at: usize) -> usize {
        let b = self.bytes(at..(at + 4).min(self.len()));
        let w = match b.first() {
            None => 0,
            Some(_) if b.starts_with(b"\r\n") => 2,
            Some(0xC0..=0xDF) => 2,
            Some(0xE0..=0xEF) => 3,
            Some(0xF0..=0xF7) => 4,
            Some(_) => 1,
        };
        (at + w).min(self.len())
    }

    pub fn prev_char(&self, at: usize) -> usize {
        if at == 0 {
            return 0;
        }
        let s = at.saturating_sub(4);
        let b = self.bytes(s..at);
        if b.ends_with(b"\r\n") {
            return at - 2;
        }
        let mut i = b.len() - 1;
        while i > 0 && b[i] & 0xC0 == 0x80 {
            i -= 1;
        }
        s + i
    }

    /// Make sure a piece boundary exists at `at`; returns the index of the piece starting there.
    fn split(&mut self, at: usize) -> usize {
        self.starts.take();
        let mut pos = 0;
        for i in 0..self.pieces.len() {
            let p = self.pieces[i];
            if pos == at {
                return i;
            }
            if at < pos + p.len {
                let k = at - pos;
                let nl = self.nl_in(&p, k);
                self.pieces[i] = Piece { len: k, nl, ..p };
                self.pieces.insert(i + 1, Piece { start: p.start + k, len: p.len - k, nl: p.nl.saturating_sub(nl), base: p.base + nl, ..p });
                return i + 1;
            }
            pos += p.len;
        }
        self.pieces.len()
    }

    pub fn insert(&mut self, at: usize, text: &[u8]) {
        if text.is_empty() {
            return;
        }
        let i = self.split(at);
        let add = Arc::make_mut(&mut self.add);
        let start = add.len();
        add.extend_from_slice(text);
        let nl = count_nl(text);
        self.starts.take();
        self.len += text.len();
        self.nl += nl;
        // Typing appends to the add buffer contiguously; grow the last piece instead of adding one.
        if i > 0 {
            let q = &mut self.pieces[i - 1];
            if q.src == Src::Add && q.start + q.len == start {
                q.len += text.len();
                q.nl += nl;
                return;
            }
        }
        self.pieces.insert(i, Piece { src: Src::Add, start, len: text.len(), nl, base: 0 });
    }

    pub fn delete(&mut self, r: Range<usize>) {
        if r.is_empty() {
            return;
        }
        let i = self.split(r.start);
        let j = self.split(r.end);
        for p in self.pieces.drain(i..j) {
            self.len -= p.len;
            self.nl -= p.nl;
        }
    }

    /// Bytes held by the typed-text buffer, including text no longer in the document (kept for undo).
    pub fn add_len(&self) -> usize {
        self.add.len()
    }

    /// Bytes of the typed-text buffer the document still shows.
    pub fn add_live(&self) -> usize {
        self.pieces.iter().filter(|p| p.src == Src::Add).map(|p| p.len).sum()
    }

    /// Rebuilds the typed-text buffer with only the bytes the document still shows, so text
    /// replaced long ago stops taking memory. Undo snapshots made before this no longer fit it.
    pub fn compact(&mut self) {
        let mut add = Vec::with_capacity(self.add_live());
        for i in 0..self.pieces.len() {
            let p = self.pieces[i];
            if p.src == Src::Add {
                self.pieces[i].start = add.len();
                add.extend_from_slice(&self.add[p.start..p.start + p.len]);
            }
        }
        self.add = Arc::new(add);
    }

    pub fn snapshot(&self) -> Vec<Piece> {
        self.pieces.clone()
    }

    pub fn restore(&mut self, pieces: Vec<Piece>) {
        self.starts.take();
        self.len = pieces.iter().map(|p| p.len).sum();
        self.nl = pieces.iter().map(|p| p.nl).sum();
        self.pieces = pieces;
    }

    /// Calls `f` for each regex match starting inside `r`, in order, until it returns false.
    /// Reads 8 MiB blocks, so memory stays flat on any file size. Each block also sees a little
    /// text before it, so `^`, `\b` and look-behind behave as if the whole file were searched.
    // ponytail: one match longer than OVERLAP straddling a block edge is cut short; raise OVERLAP if it bites.
    pub fn scan(&self, re: &Regex, r: Range<usize>, mut f: impl FnMut(Range<usize>) -> bool) {
        let len = self.len();
        let end = r.end.min(len);
        let (mut s, mut next) = (r.start.min(end), r.start.min(end));
        loop {
            let e = (s + BLOCK).min(end);
            let b0 = s.saturating_sub(CONTEXT);
            let buf = self.bytes(b0..(e + OVERLAP).min(len));
            let mut at = next.max(s) - b0;
            while at <= buf.len() {
                let Some(m) = re.find_at(&buf, at) else { break };
                let (ms, me) = (b0 + m.start(), b0 + m.end());
                if ms >= e {
                    if e < end {
                        break; // the next block owns it
                    }
                    return;
                }
                if !f(ms..me) {
                    return;
                }
                next = if me > ms { me } else { me + 1 };
                at = next - b0;
            }
            if e >= end {
                return;
            }
            s = e;
        }
    }

    /// First match at or after `from` (forward) or the last one starting before `from` (backward).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn find(&self, re: &Regex, from: usize, forward: bool) -> Option<Range<usize>> {
        if forward { self.find_in(re, from..self.len(), true) } else { self.find_in(re, 0..from, false) }
    }

    /// First (forward) or last (backward) match starting inside `r`.
    pub fn find_in(&self, re: &Regex, r: Range<usize>, forward: bool) -> Option<Range<usize>> {
        if forward {
            let mut hit = None;
            self.scan(re, r, |m| {
                hit = Some(m);
                false
            });
            return hit;
        }
        let len = self.len();
        let lo = r.start.min(len);
        let mut e = r.end.min(len);
        while e > lo {
            let s = e.saturating_sub(BLOCK).max(lo);
            let b0 = s.saturating_sub(CONTEXT);
            let buf = self.bytes(b0..(e + OVERLAP).min(len));
            let (mut last, mut at) = (None, s - b0);
            while at <= buf.len() {
                let Some(m) = re.find_at(&buf, at) else { break };
                if b0 + m.start() >= e {
                    break;
                }
                last = Some(b0 + m.start()..b0 + m.end());
                at = if m.end() > m.start() { m.end() } else { m.end() + 1 };
            }
            if last.is_some() {
                return last;
            }
            e = s;
        }
        None
    }

    /// Writes the text in the document's own encoding (`write_to` writes plain UTF-8).
    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        if self.enc == Enc::Utf8 {
            return self.write_to(path);
        }
        let out = encode(&self.bytes(0..self.len), self.enc).map_err(io::Error::other)?;
        let mut f = File::create(path)?;
        f.write_all(&out)?;
        f.sync_all()
    }

    pub fn write_to(&self, path: &Path) -> io::Result<()> {
        let mut w = BufWriter::with_capacity(1 << 20, File::create(path)?);
        for p in &self.pieces {
            w.write_all(self.slice(p))?;
        }
        w.into_inner()?.sync_all()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use memchr::memmem;

    #[test]
    fn edits_match_model() {
        let mut model = Vec::new();
        let mut seed = 12345u64;
        let mut rnd = |m: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as usize % m.max(1)
        };
        // > 8 MiB so block edges are exercised by scan/find.
        for i in 0..300_000 {
            model.extend(std::iter::repeat_n(b'a' + (i % 26) as u8, rnd(if i % 500 == 0 { 3000 } else { 40 })));
            model.extend_from_slice(if i % 3 == 0 { b"\r\n" } else { b"\n" });
        }
        let path = std::env::temp_dir().join("te_test.txt");
        std::fs::write(&path, &model).unwrap();
        let model_len_before_edits = model.len();
        let mut doc = open(path.clone()).join().unwrap();
        let re = Regex::new("zzQ").unwrap();

        let check = |doc: &Doc, model: &[u8], rnd: &mut dyn FnMut(usize) -> usize| {
            assert_eq!(doc.len(), model.len());
            assert_eq!(doc.bytes(0..model.len()), model);
            let starts: Vec<usize> = std::iter::once(0).chain(memchr_iter(b'\n', model).map(|i| i + 1)).collect();
            assert_eq!(doc.line_count(), starts.len());
            for _ in 0..50 {
                let n = rnd(starts.len());
                assert_eq!(doc.line_start(n), starts[n]);
                let end = if n + 1 < starts.len() {
                    let e = starts[n + 1] - 1;
                    if e > starts[n] && model[e - 1] == b'\r' { e - 1 } else { e }
                } else {
                    model.len()
                };
                assert_eq!(doc.line_end(n), end);
                let off = rnd(model.len());
                assert_eq!(doc.line_of(off), starts.partition_point(|&s| s <= off) - 1);
            }
            let from = rnd(model.len());
            assert_eq!(doc.find(&re, from, true).map(|r| r.start), memmem::find(&model[from..], b"zzQ").map(|i| i + from));
            assert_eq!(doc.find(&re, from, false).map(|r| r.start), memmem::rfind(&model[..(from + 2).min(model.len())], b"zzQ"));
        };
        check(&doc, &model, &mut rnd);
        for round in 0..200 {
            let at = rnd(model.len());
            if rnd(2) == 0 {
                let text: &[u8] = [&b"zzQ"[..], b"\n", b"hello\nworld", b"x"][rnd(4)];
                doc.insert(at, text);
                model.splice(at..at, text.iter().copied());
            } else {
                let end = (at + rnd(5000)).min(model.len());
                doc.delete(at..end);
                model.drain(at..end);
            }
            check(&doc, &model, &mut rnd);
            if round % 50 == 0 {
                let mut all = Vec::new();
                doc.scan(&re, 0..doc.len(), |r| {
                    all.push(r.start);
                    true
                });
                assert_eq!(all, memmem::find_iter(&model, b"zzQ").collect::<Vec<_>>());
            }
        }

        // Anchors and word boundaries see the text before a block edge.
        let line = Regex::new(r"(?m)^hello").unwrap();
        let mut n = 0;
        doc.scan(&line, 0..doc.len(), |_| {
            n += 1;
            true
        });
        assert_eq!(n, model.split(|&c| c == b'\n').filter(|l| l.starts_with(b"hello")).count());

        // Empty matches advance instead of looping forever.
        let small = load(&path, &AtomicUsize::new(0)).unwrap();
        let mut empties = 0;
        small.scan(&Regex::new("").unwrap(), small.len() - 3..small.len(), |_| {
            empties += 1;
            true
        });
        assert_eq!(empties, 3);
        // Bounded searches stay inside their range.
        let z = Regex::new("zzQ").unwrap();
        let all: Vec<usize> = memmem::find_iter(&model, b"zzQ").collect();
        if all.len() >= 3 {
            let (a, b) = (all[0], all[all.len() - 1]);
            assert_eq!(doc.find_in(&z, a + 1..b, true).map(|m| m.start), Some(all[1]));
            assert_eq!(doc.find_in(&z, a + 1..b, false).map(|m| m.start), Some(all[all.len() - 2]));
            assert_eq!(doc.find_in(&z, a + 1..a + 2, true), None);
        }

        // Small files are read, not mapped, so other programs can still replace them while open.
        assert!(!small.is_mapped() && !doc.is_mapped());
        std::fs::write(&path, b"replaced while open").unwrap();
        let tmp = path.with_extension("new");
        std::fs::write(&tmp, b"renamed over").unwrap();
        std::fs::rename(&tmp, &path).unwrap();
        assert_eq!(small.len(), model_len_before_edits);

        // A snapshot keeps its text when the original is typed into afterwards.
        let mut a = Doc::new();
        a.insert(0, b"abc");
        let b = a.clone();
        a.insert(3, b"d");
        assert_eq!((a.bytes(0..a.len()), b.bytes(0..b.len())), (b"abcd".to_vec(), b"abc".to_vec()));

        // Compacting drops replaced text but keeps the document (and other snapshots) intact.
        a.delete(0..4);
        a.insert(0, b"xyz");
        a.insert(1, b"--");
        let before = (a.bytes(0..a.len()), a.line_count());
        a.compact();
        assert_eq!((a.bytes(0..a.len()), a.line_count(), a.add_len()), (before.0, before.1, 5));
        assert_eq!(b.bytes(0..b.len()), b"abc");

        // Reversed or empty ranges read as nothing instead of panicking.
        let (hi, lo) = (3, 1);
        assert!(a.bytes(hi..lo).is_empty() && a.bytes(9..20).is_empty());

        // A mapped file overwritten in place by another program: lookups stay in bounds.
        let mut stale = Doc::from_map(Orig::Mem(b"a\nb\nc\n".to_vec()), vec![0, 3]);
        stale.orig = Some(Arc::new(Orig::Mem(b"abcdef".to_vec()))); // newlines gone, index says 3
        for n in 0..5 {
            assert!(stale.line_start(n) <= stale.len() && stale.line_end(n) <= stale.len());
        }
        let _ = (stale.line_of(4), stale.bytes(0..6));
        stale.insert(3, b"x");
        stale.delete(1..2);
        let _ = std::fs::remove_file(&path);
    }

    /// TE_BENCH=path cargo test --release bench -- --ignored --nocapture
    #[test]
    #[ignore]
    fn bench() {
        let t = std::time::Instant::now();
        let doc = open(std::env::var("TE_BENCH").unwrap().into()).join().unwrap();
        println!("indexed {} bytes, {} lines in {:?}", doc.len(), doc.line_count(), t.elapsed());
        let t = std::time::Instant::now();
        let mid = doc.line_start(doc.line_count() / 2);
        println!("line_start(mid)={mid} in {:?}", t.elapsed());
        let t = std::time::Instant::now();
        let last = doc.line_of(doc.len());
        for n in last.saturating_sub(40)..=last {
            let s = doc.line_start(n);
            let _ = doc.bytes(s..doc.line_end(n));
        }
        println!("render last 40 lines in {:?}", t.elapsed());
        for pat in ["user_id=4821 sit INFO lorem", r"(?i)error\s+\{", r"\b2026-10-27T21:00:00Z\b"] {
            let re = Regex::new(pat).unwrap();
            let t = std::time::Instant::now();
            let mut n = 0usize;
            doc.scan(&re, 0..doc.len(), |_| {
                n += 1;
                true
            });
            println!("scan {pat:?}: {n} matches in {:?}", t.elapsed());
        }

        // Worst case for the piece table: thousands of scattered edits, then draw a screenful.
        let mut d = doc.clone();
        let t = std::time::Instant::now();
        for i in 0..20_000usize {
            d.insert(i.wrapping_mul(7_919_993) % d.len(), b"x");
        }
        println!("20k scattered inserts: {:?} ({} pieces)", t.elapsed(), d.pieces.len());
        let t = std::time::Instant::now();
        let top = d.line_count() / 2;
        for n in top..top + 60 {
            let s = d.line_start(n);
            let _ = d.bytes(s..d.line_end(n));
            let _ = d.line_of(s);
        }
        println!("one screen (60 lines) with {} pieces: {:?}", d.pieces.len(), t.elapsed());

        // A 100 MB file that is one single line (minified JSON style).
        let one = std::env::temp_dir().join("te_one_line.txt");
        std::fs::write(&one, vec![b'a'; 100 << 20]).unwrap();
        let t = std::time::Instant::now();
        let o = load(&one, &AtomicUsize::new(0)).unwrap();
        println!("one-line 100 MB: open {:?}, mapped={}", t.elapsed(), o.is_mapped());
        let t = std::time::Instant::now();
        let (s, e) = (o.line_start(0), o.line_end(0));
        let _ = o.bytes(s..e.min(s + 20_000));
        let _ = (o.line_of(o.len() - 1), o.next_char(o.len() / 2), o.prev_char(o.len() / 2));
        println!("one-line: draw-path calls {:?}", t.elapsed());
        let t = std::time::Instant::now();
        let miss = o.find(&Regex::new("aab").unwrap(), 0, true);
        println!("one-line: search miss over 100 MB {:?} ({miss:?})", t.elapsed());
        drop(o);
        let _ = std::fs::remove_file(&one);
    }

    #[test]
    fn encodings() {
        let text = "héllo €\r\nwörld";
        for enc in Enc::ALL {
            let bytes = encode(text.as_bytes(), enc).unwrap();
            assert_eq!(decode(bytes.clone()), (text.as_bytes().to_vec(), enc), "{enc:?}");
            // through a real file, as te opens it
            let p = std::env::temp_dir().join(format!("te-enc-{}-{enc:?}.txt", std::process::id()));
            std::fs::write(&p, &bytes).unwrap();
            let d = load(&p, &AtomicUsize::new(0)).unwrap();
            assert_eq!((d.bytes(0..d.len()), d.enc, d.line_count()), (text.as_bytes().to_vec(), enc, 2));
            d.save_to(&p).unwrap();
            assert_eq!(std::fs::read(&p).unwrap(), bytes);
            let _ = std::fs::remove_file(&p);
        }
        assert_eq!(decode(vec![0x93, b'q', 0x94, 0x81]).0, "“q”\u{81}".as_bytes());
        assert!(encode("日本".as_bytes(), Enc::Ansi).unwrap_err().contains('日'));
        // binary (has NULs) stays as it is; a BOM-only file is an empty document
        assert_eq!(decode(vec![0xFF, 0xFE, b'a', 0]), (b"a".to_vec(), Enc::Utf16Le));
        assert_eq!(decode(vec![0x80, 0, 1]), (vec![0x80, 0, 1], Enc::Utf8));
        let p = std::env::temp_dir().join(format!("te-enc-{}-bom.txt", std::process::id()));
        std::fs::write(&p, b"\xFF\xFE").unwrap();
        let d = load(&p, &AtomicUsize::new(0)).unwrap();
        assert_eq!((d.len(), d.enc), (0, Enc::Utf16Le));
        let _ = std::fs::remove_file(&p);
    }
}
