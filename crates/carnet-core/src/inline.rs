//! Inline styles: `**bold**`, `*italic*`, `~~struck~~`, `` `code` ``,
//! `<u>underlined</u>` (Markdown has no underline: HTML's tag, which
//! Obsidian, GitHub and most viewers show; `<ins>` read as one too, and
//! kept as written), `[links](url)` and colour — `==highlighted==` as Obsidian writes it,
//! `<mark style="background: …">` for another highlighter and
//! `<span style="color: …; background: …">` for coloured words, as HTML any
//! Markdown viewer shows — kept in the text as the Markdown they are. A
//! backslash before a mark makes it a letter (`\*`), as in CommonMark.
//!
//! The page never draws a mark: it draws the words, styled. So every edit
//! here is made in terms of the words. A range is first cut out with
//! [`cut`] — each pair of marks it crosses closed at its edge and opened
//! again past it — so the part between holds only whole pairs; that part
//! is then restyled, copied or taken out, and pairs left touching, `**a**`
//! and `**b**`, are joined again ([`merge`]). The caret sits after a word's
//! last letter and before its closing marks ([`Visible::at`]), so what is
//! typed takes the style of what is before it, as in a word processor.
//!
//! A paragraph's dropped first letter is written as other apps show a
//! plain one, `<span class="initial">T</span>he…`, but is no style of the
//! words: [`take_initial`] reads it off as the paragraph is read, and
//! [`put_initial`] puts it back as it is written (`doc`).
//!
//! In a table's cell a picture stands among the words (`![alt|260](a.png)`,
//! `![[a.png]]`): read so only while a [`CellText`] lives, as the cell's
//! editor and its drawing read it. Its `!` is its one word, drawn as the
//! picture, and the rest its marks, so the caret steps over it whole and
//! an edit takes it whole. Elsewhere a picture is a block of its own
//! (`doc::Kind::Image`), and the same marks are the `!` and link they
//! look like.
//!
//! A paragraph's (or a list item's) words that are links to files the
//! note keeps and nothing else (`[a.pdf](attachments/a.pdf) [b.zip](…)`,
//! [`doc::file_line`]) are drawn as a tile each: read so only while a
//! [`file_text`] lives, as the page reads such a block. Each link's `[`
//! is then its one word, drawn as the tile, and the rest its marks, as a
//! cell's picture is; any other line, or a file link among other words,
//! is the link it looks like.

use std::cell::Cell;
use std::collections::{BTreeMap, BinaryHeap, HashMap};

use crate::doc::{self, CellPicture, FileLink};

thread_local! {
    /// Whether the text being read is a table cell's: see [`CellText`].
    static IN_CELL: Cell<bool> = const { Cell::new(false) };
    /// Whether a line of file links alone is read as tiles: see
    /// [`file_text`].
    static FILES: Cell<bool> = const { Cell::new(false) };
}

/// While it lives, text is read as a table's cell has it, a picture among
/// its words read as one (or, made with `false`, as any other text: a
/// paragraph in the same edit); or (made by [`file_text`]) as a block
/// whose line of file links is tiles. Dropped, reading is as it was.
#[must_use]
pub struct CellText {
    was: (bool, bool),
}

/// Text read as a table's cell (`true`) or as any other text has it,
/// until what this gives is dropped.
pub fn cell_text(on: bool) -> CellText {
    CellText { was: (IN_CELL.replace(on), FILES.replace(false)) }
}

/// Text read as a paragraph's or a list item's: a line of links to files
/// the note keeps, and nothing else, a tile for each ([`doc::file_line`]),
/// its `[` the one word and the rest marks, so the caret steps over it
/// whole and an edit takes it whole. Until what this gives is dropped.
pub fn file_text() -> CellText {
    CellText { was: (IN_CELL.replace(false), FILES.replace(true)) }
}

impl Drop for CellText {
    fn drop(&mut self) {
        IN_CELL.set(self.was.0);
        FILES.set(self.was.1);
    }
}

/// The file links of a line drawn as tiles, as the text is read now
/// (under a [`file_text`]): each its place, its words and its address.
/// Empty for any other line, or read otherwise.
pub fn tiles(text: &str) -> Vec<FileLink> {
    if !FILES.get() || !could_be_tiles(text) {
        return Vec::new();
    }
    read(text).files
}

/// The pictures among a cell's words, as the cell's editor reads them: not
/// in code, nor after a backslash (`\![…](…)`).
pub fn cell_pictures(text: &str) -> Vec<CellPicture> {
    if !text.contains("![") {
        return Vec::new();
    }
    let _cell = cell_text(true);
    read(text).pictures
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Style {
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
    pub underline: bool,
    pub code: bool,
    pub link: bool,
    /// A highlighter behind the words, 0xRRGGBBAA; `HIGHLIGHT` for the
    /// plain one (`==…==`), 0 none.
    pub mark: u32,
    /// The words' own colour, 0xRRGGBBAA; 0 none.
    pub ink: u32,
    /// A marker itself: `**`, `` ` ``, `[`, `](url)`, `<mark …>`.
    pub marker: bool,
    /// A picture among a cell's words: its `!`, the one word it has,
    /// drawn as the picture ([`cell_pictures`] says which).
    pub picture: bool,
    /// A link to a file on a line of them alone, read as tiles: its `[`,
    /// the one word it has, drawn as the tile ([`tiles`] says which).
    pub file: bool,
}

impl Style {
    pub(crate) fn color(self, ink: bool) -> u32 {
        if ink { self.ink } else { self.mark }
    }

    /// What both stretches of words have, within a line or across lines.
    pub(crate) fn common(self, other: Self) -> Self {
        Self {
            bold: self.bold && other.bold,
            italic: self.italic && other.italic,
            strike: self.strike && other.strike,
            underline: self.underline && other.underline,
            code: self.code && other.code,
            link: self.link && other.link,
            mark: if self.mark == other.mark { self.mark } else { 0 },
            ink: if self.ink == other.ink { self.ink } else { 0 },
            marker: false,
            picture: self.picture && other.picture,
            file: self.file && other.file,
        }
    }
}

/// Pictures and file tiles can sit among the words but don't take
/// inline code. Only the words decide the selection's shared style.
pub(crate) fn range_style(text: &str, a: usize, b: usize) -> Option<Style> {
    read(text).letters(text, a, b)
        .map(|(_, s)| s)
        .filter(|s| !s.picture && !s.file)
        .reduce(Style::common)
}

/// The plain highlighter, `==…==` or a `<mark>` with no colour: the
/// theme's own yellow wash. (A real colour always has alpha, so is never 1.)
pub const HIGHLIGHT: u32 = 1;
/// The plain highlighter spelled out, where it shares a tag with a colour.
const HIGHLIGHT_VALUE: u32 = 0xFFF3A3A6;

/// What a pair of marks does to the words between them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Bold,
    Italic,
    Strike,
    /// `<u>…</u>`, or `<ins>…</ins>` as another app wrote it.
    Underline,
    Code,
    Link,
    Tint,
    /// A picture among a cell's words: nothing opens it, its `!` is its
    /// word, and the rest its closing marks.
    Picture,
    /// A link to a file drawn as a tile ([`file_text`]): its `[` is its
    /// word, and the rest its closing marks, as a cell's picture.
    File,
    /// A line break written as Markdown's hard one: two spaces or more, or
    /// a backslash, at the end of a line that goes on. They are its
    /// opening marks, its `\n` its one word, and nothing closes it; so the
    /// line ends at its last letter, and an edit that takes the break
    /// takes its marks with it.
    Break,
}

impl Kind {
    /// The mark a style is opened with (and, but for underline's tag,
    /// closed with too).
    pub fn marker(self) -> &'static str {
        self.marks().0
    }

    /// The marks a style is written with: the opening one, the closing.
    pub fn marks(self) -> (&'static str, &'static str) {
        match self {
            Kind::Bold => ("**", "**"),
            Kind::Italic => ("*", "*"),
            Kind::Strike => ("~~", "~~"),
            Kind::Underline => ("<u>", "</u>"),
            Kind::Code => ("`", "`"),
            Kind::Link | Kind::Tint | Kind::Picture | Kind::File | Kind::Break => ("", ""),
        }
    }

    /// Whether words of style s have it.
    pub fn on(self, s: &Style) -> bool {
        match self {
            Kind::Bold => s.bold,
            Kind::Italic => s.italic,
            Kind::Strike => s.strike,
            Kind::Underline => s.underline,
            Kind::Code => s.code,
            Kind::Link => s.link,
            Kind::Tint => s.ink != 0 || s.mark != 0,
            Kind::Picture => s.picture,
            Kind::File => s.file,
            Kind::Break => false,
        }
    }
}

/// A pair of marks: what it does, and where its opening and closing marks
/// are. The words are between `open.1` and `close.0`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pair {
    pub kind: Kind,
    pub open: (usize, usize),
    pub close: (usize, usize),
}

/// A coloured run: the words' colour and the highlighter's (either may be
/// missing), and where its marks are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tint {
    pub ink: Option<u32>,
    pub mark: Option<u32>,
    pub open: (usize, usize),
    pub close: (usize, usize),
}

#[derive(Default)]
pub(crate) struct Read {
    styles: Vec<Style>,
    tints: Vec<Tint>,
    pairs: Vec<Pair>,
    pictures: Vec<CellPicture>,
    /// A line of file links read as tiles: each link ([`tiles`]).
    files: Vec<FileLink>,
    /// Each `--` drawn as an em dash ([`dashes`]).
    dashes: Vec<(usize, usize)>,
}

/// The line as runs of one style each: `(start, end, style)`, in order,
/// covering every byte.
pub fn runs(text: &str) -> Vec<(usize, usize, Style)> {
    if unmarked(text) {
        return plain_run(text);
    }
    runs_of(&styles(text))
}

// Conservative rejection only. Include the starts of autolinks (scheme
// colon, www dot and mail @), escapes, breaks, pictures and drawn dashes.
fn unmarked(text: &str) -> bool {
    !text.bytes().any(|b| matches!(b, b'\\' | b'`' | b'[' | b'<' | b'*' | b'_' | b'~' | b'=' | b'@' | b':' | b'.' | b'-' | b'\n'))
}

fn plain_run(text: &str) -> Vec<(usize, usize, Style)> {
    if text.is_empty() { Vec::new() } else { vec![(0, text.len(), Style::default())] }
}

fn runs_of(styles: &[Style]) -> Vec<(usize, usize, Style)> {
    let mut out: Vec<(usize, usize, Style)> = Vec::new();
    for (i, s) in styles.iter().enumerate() {
        match out.last_mut() {
            Some(last) if last.2 == *s => last.1 = i + 1,
            _ => out.push((i, i + 1, *s)),
        }
    }
    out
}

/// The style of every byte of `text`.
pub fn styles(text: &str) -> Vec<Style> {
    read(text).styles
}

/// Every coloured run of `text`, in order.
pub fn tints(text: &str) -> Vec<Tint> {
    read(text).tints
}

/// Every pair of marks in `text`, in no particular order.
pub fn pairs(text: &str) -> Vec<Pair> {
    read(text).pairs
}

pub(crate) fn read(text: &str) -> Read {
    read_counting(text, Count::Whole)
}

/// How the rule of three counts a run of stars: as written, as CommonMark
/// does; or by what is left of it once it has closed a pair, which reads
/// a run where pairs meet (`**b*****old**`) as the pieces put together
/// meant it — what `join` checks its joints against.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Count {
    Whole,
    Left,
}

// Hard breaks need to know which bytes are in code or escaped, even
// when the caller doesn't need the styles and pairs themselves.
fn code_and_escapes(b: &[u8], quiet: &mut [bool], mut style: Option<(&mut [Style], &mut Vec<Pair>)>) {
    // Code spans: a run of backticks, closed by a run as long; and,
    // outside them, a backslash before a mark (any ASCII punctuation, as
    // CommonMark has it): the backslash a marker, the mark a letter.
    // Every whole run is listed once, by length, so a run's closer is
    // looked up rather than searched for along the rest of the line.
    let mut ticks: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut j = 0;
    while j < b.len() {
        if b[j] == b'`' {
            let n = run_len(b, j, b'`');
            ticks.entry(n).or_default().push(j);
            j += n;
        } else {
            j += 1;
        }
    }
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && b.get(i + 1).is_some_and(u8::is_ascii_punctuation) {
            if let Some((st, _)) = &mut style {
                st[i].marker = true;
            }
            quiet[i] = true;
            quiet[i + 1] = true;
            i += 2;
            continue;
        }
        if b[i] != b'`' {
            i += 1;
            continue;
        }
        let n = run_len(b, i, b'`');
        let close = ticks.get(&n).and_then(|at| at.get(at.partition_point(|&j| j < i + n)).copied());
        match close {
            Some(j) => {
                quiet[i..j + n].fill(true);
                if let Some((st, pairs)) = &mut style {
                    // A space inside each end, with more than spaces between,
                    // is the marks' (CommonMark's): ``` `` `a ``` holds `` `a ``.
                    let pad = b[i + n] == b' ' && b[j - 1] == b' ' && b[i + n..j].iter().any(|&c| c != b' ');
                    let (o, c) = if pad { (i + n + 1, j - 1) } else { (i + n, j) };
                    let marker = Style { marker: true, ..Style::default() };
                    st[i..o].fill(marker);
                    st[o..c].fill(Style { code: true, ..Style::default() });
                    st[c..j + n].fill(marker);
                    pairs.push(Pair { kind: Kind::Code, open: (i, o), close: (c, j + n) });
                }
                i = j + n;
            }
            None => i += n,
        }
    }
}

fn read_counting(text: &str, count: Count) -> Read {
    let b = text.as_bytes();
    let mut st = vec![Style::default(); b.len()];
    if unmarked(text) {
        return Read { styles: st, ..Read::default() };
    }
    if let Some((from, to)) = doc::anchor_range(text) {
        st.fill(Style { marker: true, ..Style::default() });
        st[from..to].fill(Style::default());
        return Read { styles: st, ..Read::default() };
    }
    let mut pairs: Vec<Pair> = Vec::new();
    // Bytes a later pass leaves alone: code, and a link's address.
    let mut quiet = vec![false; b.len()];

    code_and_escapes(b, &mut quiet, Some((&mut st, &mut pairs)));

    // Line breaks as Markdown writes a hard one, outside code: marks,
    // hidden as any other, so the line ends at its last letter. The `\n`
    // after them is the break's word ([`Kind::Break`]). Spaces at the very
    // end have no newline after them, so they are ordinary words.
    for (s, e) in line_breaks(text, Some(&quiet)) {
        for k in s..e {
            st[k].marker = true;
            quiet[k] = true;
        }
        pairs.push(Pair { kind: Kind::Break, open: (s, e), close: (e + 1, e + 1) });
    }

    // A cell's pictures, outside code: the `!` the word, the rest marks.
    let mut pictures = Vec::new();
    if IN_CELL.get() && text.contains("![") {
        // The pairs so far are code's, in order along the line: those
        // ended before a picture starts are passed for good.
        let code = pairs.len();
        let mut past = 0;
        let mut reader = doc::Pictures::new(text);
        let mut i = 0;
        while let Some(k) = text[i..].find("![") {
            let at = i + k;
            let p = (!quiet[at] && !quiet[at + 1]).then(|| reader.at(at)).flatten();
            while past < code && pairs[past].close.1 <= at {
                past += 1;
            }
            let Some(p) = p.filter(|p| !pairs[past..code].first().is_some_and(|c| c.open.0 < p.at.1)) else {
                i = at + 2;
                continue;
            };
            st[at] = Style { picture: true, ..Style::default() };
            st[at + 1..p.at.1].fill(Style { marker: true, ..Style::default() });
            quiet[at..p.at.1].fill(true);
            pairs.push(Pair { kind: Kind::Picture, open: (at, at), close: (at + 1, p.at.1) });
            i = p.at.1;
            pictures.push(p);
        }
    }

    // Autolinks, as CommonMark has them: `<https://…>`, `<mailto:…>`, the
    // address its own words and the brackets its marks. Only one a page
    // may follow (`export::safe_href`); any other stays as written.
    let mut i = 0;
    while let Some(k) = text[i..].find('<') {
        let at = i + k;
        i = at + 1;
        let Some(end) = (!quiet[at]).then(|| autolink_end(text, at)).flatten() else { continue };
        quiet[at..=end].fill(true);
        st[at].marker = true;
        st[end].marker = true;
        for s in &mut st[at + 1..end] {
            s.link = true;
        }
        pairs.push(Pair { kind: Kind::Link, open: (at, at + 1), close: (end, end + 1) });
        i = end + 1;
    }

    // Links: `[text](url)`, the text to read and the rest marks. The
    // address may hold brackets of its own, in pairs, as CommonMark has
    // it (`[x](a_(b))`): each `(` is matched to its `)` in one pass along
    // the line, and a link whose `(` has none is no link.
    let mut paren: HashMap<usize, usize> = HashMap::new();
    let mut opened: Vec<usize> = Vec::new();
    let mut title_end = 0;
    for k in 0..b.len() {
        if k < title_end { continue; }
        match b[k] {
            b'"' | b'\'' if !quiet[k] && opened.last().is_some_and(|&o| o > 0 && b[o - 1] == b']') => {
                if let Some(end) = quoted_title_end(text, k) { title_end = end; }
            }
            b'(' if !quiet[k] => opened.push(k),
            b')' if !quiet[k] => {
                if let Some(o) = opened.pop() {
                    paren.insert(o, k);
                }
            }
            _ => {}
        }
    }
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'[' || quiet[i] {
            i += 1;
            continue;
        }
        let close = (i + 1..b.len()).find(|&j| b[j] == b']' && !quiet[j]);
        let Some(j) = close else { break };
        // No words: no link, its marks shown as written, so nothing hides
        // the caret (or a link) where there's nothing to read.
        if b.get(j + 1) != Some(&b'(') || j == i + 1 {
            i = j + 1;
            continue;
        }
        let Some(&k) = paren.get(&(j + 1)) else {
            i = j + 1;
            continue;
        };
        st[i].marker = true;
        quiet[i] = true;
        for s in &mut st[i + 1..j] {
            s.link = true;
        }
        // A link's words are drawn without bidi controls: an override in
        // them would turn the words round, and those after the link, so
        // `abc\u{202E}txt.exe` read `abcexe.txt`. Kept in the file as marks.
        for (k, ch) in text[i + 1..j].char_indices() {
            if is_bidi_control(ch) {
                st[i + 1 + k..i + 1 + k + ch.len_utf8()].iter_mut().for_each(|s| s.marker = true);
            }
        }
        for x in j..=k {
            st[x].marker = true;
            quiet[x] = true;
        }
        pairs.push(Pair { kind: Kind::Link, open: (i, i + 1), close: (j, k + 1) });
        i = k + 1;
    }

    // Bare addresses, as GitHub's Markdown links them (GFM's autolinks,
    // extended): `https://…`, `www.…`, `me@example.com`, `mailto:…`,
    // outside code and other links. Their words are the address, with no
    // marks: a pair of empty ones ([`is_bare`]).
    for (s, e) in bare_links(text) {
        if (s..e).any(|k| quiet[k] || st[k].link || st[k].marker) {
            continue;
        }
        for k in s..e {
            st[k].link = true;
            quiet[k] = true;
        }
        pairs.push(Pair { kind: Kind::Link, open: (s, s), close: (e, e) });
    }

    // Colour: `<mark …>…</mark>` and `<span style="…">…</span>`, nested
    // as HTML nests, and underline's `<u>…</u>` (`<ins>…</ins>`) among
    // them; then `==…==`.
    let mut found = Vec::new();
    if text.contains("</") {
        read_tags(text, &mut st, &mut quiet, &mut found, &mut pairs);
    }
    let mut open: Option<usize> = None;
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'=' || quiet[i] {
            i += 1;
            continue;
        }
        let len = run_len(b, i, b'=');
        if len == 2 {
            let before = text[..i].chars().next_back();
            let after = text[i + 2..].chars().next();
            let space = |c: Option<char>| c.is_none_or(char::is_whitespace);
            match open {
                Some(o) if !space(before) => {
                    for k in (o..o + 2).chain(i..i + 2) {
                        st[k].marker = true;
                        quiet[k] = true;
                    }
                    found.push(Tint { ink: None, mark: Some(HIGHLIGHT), open: (o, o + 2), close: (i, i + 2) });
                    open = None;
                }
                _ if !space(after) => open = Some(i),
                _ => {}
            }
        }
        i += len;
    }
    // The run opened last wins, so an inner one's colour shows over an
    // outer one's. Walked once along the line, the runs open at each
    // byte kept by where they open: runs nested deep are not painted
    // over each other, once per level.
    found.sort_by_key(|t| t.open.0);
    for (which, colour) in [(0, (|t: &Tint| t.ink) as fn(&Tint) -> Option<u32>), (1, |t: &Tint| t.mark)] {
        let mut by_start: Vec<_> = found.iter().filter_map(|t| colour(t).map(|c| (t.open.1, t.open.0, t.close.0, c))).collect();
        by_start.sort_unstable();
        let mut next = by_start.into_iter().peekable();
        let mut open: BinaryHeap<(usize, usize, u32)> = BinaryHeap::new();
        for (k, s) in st.iter_mut().enumerate() {
            while let Some(&(_, o, e, c)) = next.peek().filter(|t| t.0 <= k) {
                open.push((o, e, c));
                next.next();
            }
            while open.peek().is_some_and(|&(_, e, _)| e <= k) {
                open.pop();
            }
            if let Some(&(_, _, c)) = open.peek() {
                if which == 0 {
                    s.ink = c;
                } else {
                    s.mark = c;
                }
            }
        }
    }
    for t in &found {
        pairs.push(Pair { kind: Kind::Tint, open: t.open, close: t.close });
    }

    // Emphasis: delimiter runs of `*`, `_` and `~~`, matched closer to the
    // nearest opener of the same character, as CommonMark does it in the
    // common cases. A run opens only before a word and closes only after
    // one, and one between a mark and a word only on the word's side:
    // the `*` of `~~*b*` opens and cannot close. Marks count as such, as
    // CommonMark's punctuation: any of ASCII's (other scripts' punctuation
    // and symbols, which CommonMark counts too, are letters here), and the
    // marks of code, links and colour. And a run that could open or close is not paired
    // with one whose length makes a multiple of three with its own
    // (CommonMark's rule of three): the `**` of `*w**o**rd` pair with each
    // other, and the lone `*` stays a star.
    struct Run {
        at: usize,
        ch: u8,
        len: usize,
        /// The run's length as written, before any of it was paired.
        whole: usize,
        both: bool,
    }
    let punct: Vec<bool> = (0..b.len()).map(|k| b[k].is_ascii_punctuation() || st[k].marker).collect();
    let mut stack: Vec<Run> = Vec::new();
    let mut floor = [0usize; 18];
    let mut i = 0;
    while i < b.len() {
        let ch = b[i];
        if quiet[i] || !matches!(ch, b'*' | b'_' | b'~') {
            i += 1;
            continue;
        }
        let len = run_len(b, i, ch);
        if ch == b'~' && len < 2 {
            i += len;
            continue;
        }
        let before = text[..i].chars().next_back();
        let after = text[i + len..].chars().next();
        let space = |c: Option<char>| c.is_none_or(char::is_whitespace);
        let word = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
        let mark_before = i > 0 && punct[i - 1];
        let mark_after = i + len < b.len() && punct[i + len];
        let mut can_open = !space(after) && (!mark_after || space(before) || mark_before);
        let mut can_close = !space(before) && (!mark_before || space(after) || mark_after);
        if ch == b'_' {
            // Inside a word an underscore is just an underscore.
            can_open &= !word(before);
            can_close &= !word(after);
        }
        let both = can_open && can_close;
        let threes = |r: &Run, left: usize| {
            let (o, c) = if count == Count::Whole { (r.whole, len) } else { (r.len, left) };
            ch != b'~' && (r.both || both) && (o + c).is_multiple_of(3) && !(o.is_multiple_of(3) && c.is_multiple_of(3))
        };
        let c_len = |left: usize| if count == Count::Whole { len } else { left };
        let mut left = len;
        let mut at = i;
        if can_close {
            while left > 0 {
                // Below `floor`, nothing closes a run like this one: a
                // search that found nothing is not made again past what
                // it read (CommonMark's `openers_bottom`).
                let key = (ch == b'_') as usize * 6 + (ch == b'~') as usize * 12 + both as usize * 3 + c_len(left) % 3;
                let lo = floor[key].min(stack.len());
                let Some(pos) = stack[lo..].iter().rposition(|r| r.ch == ch && !threes(r, left)).map(|p| p + lo) else {
                    floor[key] = stack.len();
                    break;
                };
                for f in &mut floor {
                    *f = (*f).min(pos);
                }
                let opener = &mut stack[pos];
                let mut used = if opener.len >= 2 && left >= 2 { 2 } else { 1 };
                if ch == b'~' {
                    if opener.len < 2 || left < 2 {
                        break;
                    }
                    used = 2;
                }
                let o_end = opener.at + opener.len;
                let (o_start, c_start) = (o_end - used, at);
                for s in &mut st[o_start..o_end] {
                    s.marker = true;
                }
                for s in &mut st[c_start..c_start + used] {
                    s.marker = true;
                }
                let kind = match (ch, used) {
                    (b'~', _) => Kind::Strike,
                    (_, 2) => Kind::Bold,
                    _ => Kind::Italic,
                };
                for s in &mut st[o_end..c_start] {
                    match kind {
                        Kind::Strike => s.strike = true,
                        Kind::Bold => s.bold = true,
                        _ => s.italic = true,
                    }
                }
                pairs.push(Pair { kind, open: (o_start, o_end), close: (c_start, c_start + used) });
                opener.len -= used;
                left -= used;
                at += used;
                // Openers between are closed by nothing now.
                stack.truncate(pos + 1);
                if stack[pos].len == 0 {
                    stack.pop();
                }
            }
        }
        if left > 0 && can_open {
            stack.push(Run { at, ch, len: left, whole: len, both });
        }
        i += len;
    }
    // A marker's own byte is only ever a marker.
    for s in &mut st {
        if s.marker {
            *s = Style {
                marker: true,
                ..Style::default()
            };
        }
    }
    let dashes = dashes_of(text, &st, &quiet);
    let mut r = Read { styles: st, tints: found, pairs, pictures, files: Vec::new(), dashes };
    if FILES.get() && !IN_CELL.get() && could_be_tiles(text) {
        tile_files(text, &mut r);
    }
    r
}

fn read_tags(text: &str, st: &mut [Style], quiet: &mut [bool], found: &mut Vec<Tint>, pairs: &mut Vec<Pair>) {
    // A tag is checked against what is quiet in a count kept beside the
    // line, and against the closing tags already taken, so a long tag
    // that fails is not walked again for every `<` inside it.
    let b = text.as_bytes();
    let mut unders: Vec<Pair> = Vec::new();
    let tags = Tags::of(text);
    let mut was_quiet = vec![0usize; b.len() + 1];
    for k in 0..b.len() {
        was_quiet[k + 1] = was_quiet[k] + usize::from(quiet[k]);
    }
    let any_quiet = |(x, y): (usize, usize)| was_quiet[y] > was_quiet[x];
    let mut taken: BTreeMap<usize, usize> = BTreeMap::new();
    let any_taken = |taken: &BTreeMap<usize, usize>, (x, y): (usize, usize)| taken.range(..y).next_back().is_some_and(|(_, &e)| e > x);
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'<' || quiet[i] {
            i += 1;
            continue;
        }
        let Some((name, open_end, close)) = tags.closed(text, i) else {
            i += 1;
            continue;
        };
        let open = (i, open_end);
        if any_quiet(open) || any_quiet(close) || any_taken(&taken, open) || any_taken(&taken, close) {
            i += 1;
            continue;
        }
        for k in (i..open_end).chain(close.0..close.1) {
            st[k].marker = true;
            quiet[k] = true;
        }
        taken.insert(close.0, close.1);
        if matches!(name, "u" | "ins") {
            unders.push(Pair { kind: Kind::Underline, open, close });
        } else {
            let (ink, mark) = tag_colors(&text[i..open_end]);
            found.push(Tint { ink, mark, open, close });
        }
        i = open_end;
    }
    // Underlined: the words inside any pair of the tags, however deep, in
    // one pass along the line.
    if !unders.is_empty() {
        let mut depth = vec![0i32; b.len() + 1];
        for p in &unders {
            depth[p.open.1] += 1;
            depth[p.close.0] -= 1;
        }
        let mut level = 0;
        for (k, s) in st.iter_mut().enumerate() {
            level += depth[k];
            if level > 0 {
                s.underline = true;
            }
        }
        pairs.extend(unders);
    }
}

// A preceding hard break may start with a backslash. Leave that uncommon
// case to the full reader, which checks exactly what the gaps contain.
fn could_be_tiles(text: &str) -> bool {
    text.trim_start().starts_with(['[', '\\']) && text.contains("](")
}

/// The file links of a line that is nothing else ([`doc::file_line`]),
/// as `r` read it as any other text: `None` for any other line. Only
/// links written `[words](address)`, each to a file the note keeps
/// ([`doc::is_file_target`]), its words plain (a backslash before a mark
/// aside: the mark is a letter) and on one line, with nothing but
/// whitespace (and the line breaks it makes) before, between and after.
fn file_links_of(text: &str, r: &Read) -> Option<Vec<FileLink>> {
    if text.trim().is_empty() {
        return None;
    }
    let b = text.as_bytes();
    let mut links: Vec<&Pair> = Vec::new();
    for p in &r.pairs {
        match p.kind {
            Kind::Link if p.open.1 == p.open.0 + 1 && b[p.open.0] == b'[' => links.push(p),
            Kind::Break => {}
            _ => return None,
        }
    }
    links.sort_by_key(|p| p.open.0);
    let gap = |g: &str| g.replace("\\\n", "\n").chars().all(char::is_whitespace);
    let plain = Style { link: true, ..Style::default() };
    let mut out = Vec::new();
    let mut last = 0;
    for p in links {
        if !gap(&text[last..p.open.0]) {
            return None;
        }
        let words = &text[p.open.1..p.close.0];
        if words.contains('\n') {
            return None;
        }
        let mut name = String::new();
        for (k, ch) in words.char_indices() {
            let s = r.styles[p.open.1 + k];
            match (s.marker, ch) {
                (true, '\\') => {}
                (false, _) if s == plain => name.push(ch),
                _ => return None,
            }
        }
        let target = &text[destination_range(text, p)];
        let path = doc::percent_decoded(target);
        if name.trim().is_empty() || !doc::is_file_target(&path) {
            return None;
        }
        out.push(FileLink { at: (p.open.0, p.close.1), name, target: target.to_string(), path });
        last = p.close.1;
    }
    (!out.is_empty() && gap(&text[last..])).then_some(out)
}

/// A line of file links read as tiles: each link's `[` its one word (a
/// [`Style::file`]), the rest its marks, its pair a [`Kind::File`]'s.
fn tile_files(text: &str, r: &mut Read) {
    let Some(files) = file_links_of(text, r) else { return };
    r.pairs.retain(|p| p.kind != Kind::Link);
    for f in &files {
        let (a, e) = f.at;
        r.styles[a] = Style { file: true, ..Style::default() };
        r.styles[a + 1..e].fill(Style { marker: true, ..Style::default() });
        r.pairs.push(Pair { kind: Kind::File, open: (a, a), close: (a + 1, e) });
    }
    // A name's `--` is no dash drawn: the tile is drawn, not its words.
    r.dashes.retain(|d| !files.iter().any(|f| f.at.0 <= d.0 && d.1 <= f.at.1));
    r.files = files;
}

/// The file links of `text` if it is a line of them alone, read as any
/// other text ([`doc::file_line`]).
pub(crate) fn file_line(text: &str) -> Option<Vec<FileLink>> {
    if !could_be_tiles(text) {
        return None;
    }
    let _plain = cell_text(false);
    file_links_of(text, &read(text))
}

/// What a `--` is drawn as.
pub const EM_DASH: &str = "\u{2014}";

/// Each `--` of `text` drawn as an em dash (`—`), `(start, end)` in the
/// source, in order. Only drawn: the file keeps the two dashes, as a
/// divider is drawn as an ornament and kept as `---`. A run of exactly two
/// among the words: none in code, an address, a mark or an HTML tag or
/// comment the page shows as written (`<div class="a--b">`, `<!-- … -->`),
/// nor where either dash is escaped (`\--`, `-\-`, both kept as written);
/// a run of three or more is kept as written too (`---`, `----`), as it
/// reads as neither a dash nor a divider in a line, and so is an arrow
/// (`-->`, `<--`).
pub fn dashes(text: &str) -> Vec<(usize, usize)> {
    if !text.contains("--") {
        return Vec::new();
    }
    read(text).dashes
}

fn dashes_of(text: &str, st: &[Style], quiet: &[bool]) -> Vec<(usize, usize)> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    if !text.contains("--") {
        return out;
    }
    let tags = shown_tags(text, quiet);
    let mut t = 0;
    let mut i = 0;
    while let Some(k) = text[i..].find('-') {
        let at = i + k;
        let n = run_len(b, at, b'-');
        i = at + n;
        // An arrow, `-->` or `<--`, is kept as written.
        let arrow = (at > 0 && b[at - 1] == b'<') || b.get(at + 2) == Some(&b'>');
        if n != 2 || arrow || (at..at + 2).any(|j| quiet[j] || st[j].marker) {
            continue;
        }
        while t < tags.len() && tags[t].1 <= at {
            t += 1;
        }
        if tags.get(t).is_some_and(|&(s, _)| s <= at) {
            continue;
        }
        out.push((at, at + 2));
    }
    out
}

/// HTML the page shows as written, as `(start, end)` in order: a tag of no
/// style Carnet reads (`<div …>`, `</p>`), from its `<` to its `>`, and a
/// comment, `<!--` to `-->`. Outside code and the marks already read.
fn shown_tags(text: &str, quiet: &[bool]) -> Vec<(usize, usize)> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    // Where the next `>` is, from each byte: one walk back along the line.
    let mut next_gt = vec![usize::MAX; b.len() + 1];
    for k in (0..b.len()).rev() {
        next_gt[k] = if b[k] == b'>' { k } else { next_gt[k + 1] };
    }
    let mut comments = true;
    let mut i = 0;
    while let Some(k) = text[i..].find('<') {
        let at = i + k;
        i = at + 1;
        if quiet[at] {
            continue;
        }
        if comments && text[at..].starts_with("<!--") {
            match text[at + 4..].find("-->") {
                Some(e) => {
                    let end = at + 4 + e + 3;
                    out.push((at, end));
                    i = end;
                }
                // None closes: nor will any after it.
                None => comments = false,
            }
            continue;
        }
        let opens = b.get(at + 1).is_some_and(|&c| c.is_ascii_alphabetic() || c == b'/' || c == b'!' || c == b'?');
        let end = next_gt[at + 1];
        if opens && end != usize::MAX {
            out.push((at, end + 1));
            i = end + 1;
        }
    }
    out
}

/// Words `a..b` of `text` as they are drawn: each of `dashes` wholly in
/// them an em dash ([`dashes`]).
pub fn dashed(text: &str, (a, b): (usize, usize), dashes: &[(usize, usize)]) -> String {
    let mut out = String::with_capacity(b - a);
    let mut at = a;
    for &(s, e) in dashes.iter().filter(|&&(s, e)| a <= s && e <= b) {
        out.push_str(&text[at..s]);
        out.push_str(EM_DASH);
        at = e;
    }
    out.push_str(&text[at..b]);
    out
}

/// The marks of each hard line break in `text`, outside code (`quiet`):
/// a line's last two spaces or more before its `\n`, or its last `\`
/// (not itself escaped), each after a letter on its line — a line of
/// spaces alone, or of one backslash, is what it says, as the writer
/// writes them (`doc::escape_line`). Spaces at the end of the text, with
/// no `\n` after them, are ordinary words. Each `(start, end)`, `end` the
/// `\n`'s place.
fn line_breaks(text: &str, quiet: Option<&[bool]>) -> Vec<(usize, usize)> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut start = 0;
    for (e, _) in text.match_indices('\n') {
        let line = &b[start..e];
        start = e + 1;
        if quiet.is_some_and(|q| q[e]) {
            continue;
        }
        let spaces = line.iter().rev().take_while(|&&c| c == b' ').count();
        let lettered = |n: usize| line[..line.len() - n].iter().any(|c| !c.is_ascii_whitespace());
        let calm = |n: usize| quiet.is_none_or(|q| !q[e - n..e].contains(&true));
        if spaces >= 2 && lettered(spaces) && calm(spaces) {
            out.push((e - spaces, e));
        } else if line.last() == Some(&b'\\') && lettered(1) && calm(1) {
            out.push((e - 1, e));
        }
    }
    out
}

/// The marks of each line break of `text` ([`Kind::Break`]):
/// `(start, end)`, in order.
pub fn breaks(text: &str) -> Vec<(usize, usize)> {
    if !text.contains('\n') || doc::anchor_range(text).is_some() {
        return Vec::new();
    }
    let b = text.as_bytes();
    if !b.contains(&b'`') && !b.contains(&b'\\') {
        return line_breaks(text, None);
    }
    let mut quiet = vec![false; b.len()];
    code_and_escapes(b, &mut quiet, None);
    line_breaks(text, Some(&quiet))
}

/// The lines of `text`, each without the marks of the break that ends it
/// ([`breaks`]): what a line is once it stands alone — an item, a
/// heading, a line of a page exported.
pub fn lines(text: &str) -> Vec<&str> {
    let mut breaks = breaks(text).into_iter().peekable();
    let mut out = Vec::new();
    let mut start = 0;
    for e in text.match_indices('\n').map(|(k, _)| k).chain(std::iter::once(text.len())) {
        let end = breaks.next_if(|r| r.1 == e).map_or(e, |r| r.0);
        out.push(&text[start..end]);
        start = e + 1;
    }
    out
}

/// The `>` of a CommonMark autolink opening at `at` (`<scheme:…>`, no
/// space, control or `<` inside, or a mail's address alone, `<me@x.com>`),
/// when its address is one a page may follow: the web's or a mail's.
fn autolink_end(text: &str, at: usize) -> Option<usize> {
    let rest = &text[at + 1..];
    let end = rest.find(['>', '<', ' '])?;
    let url = &rest[..end];
    if !rest[end..].starts_with('>') {
        return None;
    }
    if is_mail_address(url) {
        return crate::export::safe_href(&autolink_href(url)).is_some().then_some(at + 1 + end);
    }
    let (scheme, _) = url.split_once(':')?;
    let ok = (2..=32).contains(&scheme.len())
        && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
        && !url.chars().any(|c| c.is_control() || is_bidi_control(c));
    (ok && crate::export::safe_href(url).is_some()).then_some(at + 1 + end)
}

/// Whether `s` is a plain mail address, as CommonMark's email autolink
/// has one: a name of letters, digits and a few marks, `@`, and a host's
/// labels of letters, digits and inner hyphens, `.` between. Nothing that
/// would be read as more than an address once `mailto:` is before it: no
/// `?` (a mail's fields), `%` or `/`.
fn is_mail_address(s: &str) -> bool {
    let Some((name, host)) = s.split_once('@') else { return false };
    let label = |l: &str| {
        (1..=63).contains(&l.len())
            && l.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            && !l.starts_with('-')
            && !l.ends_with('-')
    };
    !name.is_empty() && name.bytes().all(|c| c.is_ascii_alphanumeric() || b".!#$&'*+=^_{|}~-".contains(&c)) && host.split('.').all(label)
}

/// The bare addresses in `text`, as GFM's autolink extension finds them:
/// `http://` or `https://` and a domain, or `www.` and one (a domain:
/// labels of letters, digits, `_` and `-`, a `.` between, two at least,
/// no `_` in the last two), each starting the text or after a space, `*`,
/// `_`, `~`, `(` or a quote, and running to a space or `<` — less what ends it as
/// punctuation (`?!.,:*_~'"`), a `)` with no `(` for it, or an entity
/// (`&amp;`); and mail addresses (`me@example.com`, `mailto:` before one
/// or not). Only those a page may follow ([`crate::export::safe_href`]).
/// Each `(start, end)`, in order.
fn bare_links(text: &str) -> Vec<(usize, usize)> {
    let b = text.as_bytes();
    let mut out: Vec<(usize, usize)> = Vec::new();
    // GFM's, and quotes, as other apps link an address in quotes too.
    let starts_here = |i: usize| i == 0 || text[..i].chars().next_back().is_some_and(|c| c.is_whitespace() || "*_~(\"'«“‘„".contains(c));
    let lower = |i: usize, p: &str| b.len() >= i + p.len() && b[i..i + p.len()].eq_ignore_ascii_case(p.as_bytes());
    let mut i = 0;
    while i < b.len() {
        let head = ["https://", "http://", "www."].into_iter().find(|p| lower(i, p));
        let Some(head) = head.filter(|_| starts_here(i)) else {
            i += text[i..].chars().next().map_or(1, char::len_utf8);
            continue;
        };
        let from = if head == "www." { i } else { i + head.len() };
        match web_link_end(text, from) {
            Some(end) if crate::export::safe_href(&bare_href(&text[i..end])).is_some() => {
                out.push((i, end));
                i = end;
            }
            _ => i += head.len(),
        }
    }
    // Mail: around each `@`, outside the addresses found.
    let mut taken = out;
    for (at, _) in text.match_indices('@') {
        if taken.iter().any(|&(s, e)| s <= at && at < e) {
            continue;
        }
        let local = |c: u8| c.is_ascii_alphanumeric() || b".+-_".contains(&c);
        let mut s = at;
        while s > 0 && local(b[s - 1]) {
            s -= 1;
        }
        if s == at {
            continue;
        }
        // `mailto:` before it: part of the link.
        if s >= 7 && lower(s - 7, "mailto:") {
            s -= 7;
        }
        if !starts_here(s) {
            continue;
        }
        let host = |c: u8| c.is_ascii_alphanumeric() || b"-_.".contains(&c);
        let mut e = at + 1;
        while e < b.len() && host(b[e]) {
            e += 1;
        }
        while e > at + 1 && b[e - 1] == b'.' {
            e -= 1;
        }
        let domain = &text[at + 1..e];
        let ok = domain.contains('.')
            && domain.split('.').all(|l| !l.is_empty() && !l.starts_with('-') && !l.ends_with('-'))
            && !domain.ends_with(['-', '_'])
            && !text[s..at].ends_with('.');
        if ok && crate::export::safe_href(&bare_href(&text[s..e])).is_some() {
            taken.push((s, e));
        }
    }
    taken.sort_unstable();
    taken
}

/// Where a bare web address whose domain starts at `from` ends, as GFM
/// has it ([`bare_links`]); `None` when it has no domain.
fn web_link_end(text: &str, from: usize) -> Option<usize> {
    let rest = &text[from..];
    let dlen = rest.find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-' || c == '.')).unwrap_or(rest.len());
    let domain = rest[..dlen].trim_end_matches('.');
    let labels: Vec<&str> = domain.split('.').collect();
    if labels.len() < 2 || labels.iter().any(|l| l.is_empty()) || labels[labels.len() - 2..].iter().any(|l| l.contains('_')) {
        return None;
    }
    let all = rest.find(|c: char| c.is_whitespace() || c == '<').unwrap_or(rest.len());
    let mut end = all;
    loop {
        let link = &rest[..end];
        let Some(last) = link.chars().next_back() else { break };
        let unpaired = last == ')' && link.matches(')').count() > link.matches('(').count();
        if "?!.,:*_~'\"".contains(last) || unpaired {
            end -= 1;
        } else if last == ';'
            && let Some(amp) = link.rfind('&')
            && link[amp + 1..end - 1].bytes().all(|c| c.is_ascii_alphanumeric())
            && end - 1 > amp + 1
        {
            end = amp;
        } else {
            break;
        }
    }
    (end >= domain.len()).then_some(from + end)
}

/// Whether a link's pair is a bare address's: no marks at all, its words
/// the address.
fn is_bare(p: &Pair) -> bool {
    p.kind == Kind::Link && p.open.0 == p.open.1 && p.close.0 == p.close.1
}

/// What a bare address opens: `www.` on the web (`https://`), a mail's
/// with `mailto:`, any other as written.
fn bare_href(words: &str) -> String {
    if words.len() >= 4 && words[..4].eq_ignore_ascii_case("www.") {
        format!("https://{words}")
    } else if is_mail_address(words) {
        format!("mailto:{words}")
    } else {
        words.to_string()
    }
}

/// What an autolink's words open: the address as written, or a mail's
/// given its `mailto:`.
fn autolink_href(words: &str) -> String {
    if is_mail_address(words) { format!("mailto:{words}") } else { words.to_string() }
}

/// Whether a pair is an autolink's (`<https://…>`): its address its words.
fn is_autolink(text: &str, p: &Pair) -> bool {
    p.kind == Kind::Link && &text[p.open.0..p.open.1] == "<"
}

/// Code spans and autolinks, marks and all: where they open, where their
/// words start, and where they end. Nothing can be put inside one — it
/// would be read as their words, a tag shown as written in code.
pub fn sealed(text: &str) -> Vec<(usize, usize, usize)> {
    pairs(text)
        .into_iter()
        .filter(|p| p.kind == Kind::Code || is_autolink(text, p))
        .map(|p| (p.open.0, p.open.1, p.close.1))
        .collect()
}

/// The controls that set which way text runs: embeddings, overrides and
/// isolates (U+202A–U+202E, U+2066–U+2069).
pub fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// `s` without bidi controls ([`is_bidi_control`]): a link's address as
/// it is shown, which none can turn round.
pub fn without_bidi(s: &str) -> String {
    s.chars().filter(|&c| !is_bidi_control(c)).collect()
}

/// Where a line's tags open and close: every `<mark`, `</mark>`,
/// `<span`, `</span>`, `<u`, `</u>`, `<ins` and `</ins>`, and every `>`,
/// found once, so each opening tag finds the tag that closes it without
/// reading the line again.
struct Tags {
    gts: Vec<usize>,
    /// By name: `mark`, `span`, `u`, `ins`.
    names: [(&'static str, Nesting); 4],
}

/// One tag name's opening and closing tags, in order, and for each place
/// among them the first later one where more have closed than opened.
#[derive(Default)]
struct Nesting {
    /// Where each tag starts, and whether it closes.
    at: Vec<(usize, bool)>,
    /// `up[t]`: the first `u > t` where, of the tags before `u`, closing
    /// ones less opening ones is more than of those before `t`.
    up: Vec<Option<usize>>,
}

impl Nesting {
    fn of(text: &str, opener: &str, closer: &str) -> Nesting {
        if !text.contains(closer) {
            return Self::default();
        }
        // Only the tag itself, its name ended: `<ul>` is no `<u>`.
        let named = |k: usize| text.as_bytes().get(k + opener.len()).is_some_and(|&c| c == b'>' || c.is_ascii_whitespace());
        let mut at: Vec<(usize, bool)> = text.match_indices(opener).filter(|&(k, _)| named(k)).map(|(k, _)| (k, false)).collect();
        at.extend(text.match_indices(closer).map(|(k, _)| (k, true)));
        at.sort_unstable();
        // Closing tags less opening ones before each place, and for each
        // place the next that is higher: a stack walked from the end.
        let mut level = vec![0isize; at.len() + 1];
        for (t, &(_, closes)) in at.iter().enumerate() {
            level[t + 1] = level[t] + if closes { 1 } else { -1 };
        }
        let mut up = vec![None; at.len() + 1];
        let mut higher: Vec<usize> = Vec::new();
        for t in (0..level.len()).rev() {
            while higher.last().is_some_and(|&u| level[u] <= level[t]) {
                higher.pop();
            }
            up[t] = higher.last().copied();
            higher.push(t);
        }
        Nesting { at, up }
    }

    /// The closing tag of one opened before `from`, nesting counted from
    /// there: the first that closes more than have opened since.
    fn close(&self, from: usize) -> Option<usize> {
        let t = self.at.partition_point(|&(k, _)| k < from);
        self.up.get(t)?.map(|u| self.at[u - 1].0)
    }
}

impl Tags {
    fn of(text: &str) -> Tags {
        let gts = text.match_indices('>').map(|(k, _)| k).collect();
        let names = [
            ("mark", Nesting::of(text, "<mark", "</mark>")),
            ("span", Nesting::of(text, "<span", "</span>")),
            ("u", Nesting::of(text, "<u", "</u>")),
            ("ins", Nesting::of(text, "<ins", "</ins>")),
        ];
        Tags { gts, names }
    }

    /// An HTML tag opening at `at` — `<mark>`, `<mark style="…">`,
    /// `<span style="…">`, `<u>` or `<ins>` — and the tag that closes it,
    /// nesting counted: its name, where the opening tag ends, and where
    /// the closing one is.
    fn closed(&self, text: &str, at: usize) -> Option<(&'static str, usize, (usize, usize))> {
        let (name, nesting) = self.names.iter().find(|(_, n)| n.at.binary_search(&(at, false)).is_ok()).map(|(name, n)| (*name, n))?;
        let gt = *self.gts.get(self.gts.partition_point(|&k| k < at))?;
        // Past the name, a space or the tag's end: `<marker>` is no mark.
        let after = at + 1 + name.len();
        if gt != after && !text[after..].starts_with(char::is_whitespace) {
            return None;
        }
        let close = nesting.close(gt + 1)?;
        Some((name, gt + 1, (close, close + name.len() + 3)))
    }
}

/// The words' colour and the highlighter's that an opening colour tag's
/// style gives; a `<mark>` with none is the plain highlighter.
fn tag_colors(tag: &str) -> (Option<u32>, Option<u32>) {
    let attrs = &tag[5..tag.len() - 1];
    let (mut ink, mut mark) = (None, None);
    for (prop, value) in style_props(attrs) {
        match prop.as_str() {
            "color" => ink = parse_color(&value),
            "background" | "background-color" => mark = parse_color(&value),
            _ => {}
        }
    }
    // A plain highlight shares a span with ink as its explicit CSS colour.
    if mark == Some(HIGHLIGHT_VALUE) || (tag.starts_with("<mark") && mark.is_none()) {
        mark = Some(HIGHLIGHT);
    }
    (ink, mark)
}

/// Whether a tag's `class` attribute names `initial`.
fn has_initial_class(tag: &str) -> bool {
    let lower = tag.to_ascii_lowercase();
    let Some(k) = lower.find("class") else { return false };
    let after = lower[k + 5..].trim_start();
    let Some(after) = after.strip_prefix('=') else { return false };
    let after = after.trim_start();
    let Some(q) = after.chars().next().filter(|c| matches!(c, '"' | '\'')) else {
        return false;
    };
    let body = &after[1..];
    body[..body.find(q).unwrap_or(body.len())].split_whitespace().any(|w| w == "initial")
}

/// The `prop: value` pairs of a tag's `style` attribute, props lowercased.
fn style_props(attrs: &str) -> Vec<(String, String)> {
    let lower = attrs.to_ascii_lowercase();
    let Some(s) = lower.find("style") else { return Vec::new() };
    let after = attrs[s + 5..].trim_start();
    let Some(after) = after.strip_prefix('=') else { return Vec::new() };
    let after = after.trim_start();
    let Some(q) = after.chars().next().filter(|c| matches!(c, '"' | '\'')) else {
        return Vec::new();
    };
    let body = &after[1..];
    let body = &body[..body.find(q).unwrap_or(body.len())];
    body.split(';')
        .filter_map(|d| d.split_once(':'))
        .map(|(p, v)| (p.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect()
}

/// A CSS colour: `#rgb`, `#rrggbb`, `#rrggbbaa`, or a common name.
pub fn parse_color(v: &str) -> Option<u32> {
    let v = v.trim().to_ascii_lowercase();
    if let Some(h) = v.strip_prefix('#') {
        let n = u32::from_str_radix(h, 16).ok()?;
        return match h.len() {
            3 => {
                let x = |s: u32| ((n >> s) & 0xf) * 0x11;
                Some((x(8) << 24) | (x(4) << 16) | (x(0) << 8) | 0xff)
            }
            6 => Some((n << 8) | 0xff),
            8 => Some(n),
            _ => None,
        };
    }
    let rgb = match v.as_str() {
        "black" => 0x000000,
        "white" => 0xffffff,
        "red" => 0xff0000,
        "orange" => 0xffa500,
        "yellow" => 0xffff00,
        "green" => 0x008000,
        "lime" => 0x00ff00,
        "blue" => 0x0000ff,
        "navy" => 0x000080,
        "purple" => 0x800080,
        "pink" => 0xffc0cb,
        "brown" => 0xa52a2a,
        "gray" | "grey" => 0x808080,
        "teal" => 0x008080,
        "cyan" | "aqua" => 0x00ffff,
        "magenta" | "fuchsia" => 0xff00ff,
        _ => return None,
    };
    Some((rgb << 8) | 0xff)
}

/// A colour as CSS writes it: `#RRGGBB`, with alpha only when it has some.
pub fn css_color(c: u32) -> String {
    if c & 0xff == 0xff { format!("#{:06X}", c >> 8) } else { format!("#{c:08X}") }
}

/// The marks a run of these colours is written with; none for no colour.
/// A highlighter alone is `==` (the plain one) or a `<mark>`; a colour, a
/// `<span>`, which also carries a highlighter beside it.
pub fn tint_tags(ink: Option<u32>, mark: Option<u32>) -> Option<(String, String)> {
    let mark_value = |m: u32| css_color(if m == HIGHLIGHT { HIGHLIGHT_VALUE } else { m });
    Some(match (ink, mark) {
        (None, None) => return None,
        (None, Some(HIGHLIGHT)) => ("==".into(), "==".into()),
        (None, Some(m)) => (format!("<mark style=\"background: {}\">", mark_value(m)), "</mark>".into()),
        (Some(i), None) => (format!("<span style=\"color: {}\">", css_color(i)), "</span>".into()),
        (Some(i), Some(m)) => (
            format!("<span style=\"color: {}; background: {}\">", css_color(i), mark_value(m)),
            "</span>".into(),
        ),
    })
}

/// The marks for these colours around `words`: the plain highlighter's
/// `==` only where it pairs, and a `<mark>` where it would not — around
/// nothing, or words that start or end with a space.
fn tags_around(ink: Option<u32>, mark: Option<u32>, words: &str) -> (String, String) {
    match tint_tags(ink, mark) {
        Some((o, _)) if o == "==" && (words.trim() != words || words.is_empty()) => ("<mark>".into(), "</mark>".into()),
        tags => tags.unwrap_or_default(),
    }
}

/// The marks of a code span around `words`: a run of backticks as long
/// as none in them, and a space inside each end where they start or end
/// with a backtick, or with a space at both (which the reader takes away).
fn code_marks(words: &str) -> (String, String) {
    let b = words.as_bytes();
    let mut runs = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let n = if b[i] == b'`' { run_len(b, i, b'`') } else { 1 };
        if b[i] == b'`' {
            runs.push(n);
        }
        i += n;
    }
    let ticks = "`".repeat((1..).find(|n| !runs.contains(n)).unwrap_or(1));
    let spaced = words.starts_with(' ') && words.ends_with(' ') && words.bytes().any(|c| c != b' ');
    if words.starts_with('`') || words.ends_with('`') || spaced {
        (format!("{ticks} "), format!(" {ticks}"))
    } else {
        (ticks.clone(), ticks)
    }
}

fn run_len(b: &[u8], i: usize, ch: u8) -> usize {
    b[i..].iter().take_while(|&&c| c == ch).count()
}

/// The line as it reads, markers left out: what a preview shows.
pub fn plain(text: &str) -> String {
    if unmarked(text) {
        return text.to_owned();
    }
    let styles = styles(text);
    let mut out = String::with_capacity(text.len());
    for (a, b) in visible_ranges(&styles) {
        out.push_str(&text[a..b]);
    }
    out
}

// ------------------------------------------------------------ the first letter

/// What may stand before a dropped first letter and drop with it: an
/// opening quote or bracket, as kui's `TextStyle::initial_letter` takes.
const OPENERS: [char; 13] = [
    '"', '\'', '(', '[', '{', '¿', '¡', '\u{201c}', '\u{2018}', '\u{201e}', '\u{201a}', '\u{ab}', '\u{2039}',
];

/// The first letter of a paragraph's words: where it starts with any
/// openers before it, where the letter itself starts, and where it ends,
/// in the source, marks left out. None where the words start with no
/// letter or digit, or in code.
fn initial_parts(text: &str) -> Option<(usize, usize, usize)> {
    let v = Visible::of(text);
    let words = v.text(text);
    let mut chars = words.char_indices().skip_while(|(_, c)| c.is_whitespace()).peekable();
    let (start, _) = *chars.peek()?;
    let (at, ch) = chars.find(|(_, c)| !OPENERS.contains(c))?;
    if !ch.is_alphanumeric() {
        return None;
    }
    let (s, l) = (v.source(start), v.source(at));
    let e = l + ch.len_utf8();
    let st = styles(text);
    if st[l..e].iter().any(|s| s.code) {
        return None;
    }
    Some((s, l, e))
}

/// The first letter of a paragraph's words, with any opening quote or
/// bracket before it: its range in the source, marks left out — the
/// letter that drops.
pub fn initial_letter(text: &str) -> Option<(usize, usize)> {
    initial_parts(text).map(|(s, _, e)| (s, e))
}

/// A paragraph's words with its first letter marked to drop, as the file
/// keeps it: `<span class="initial">T</span>he…`, which any Markdown
/// viewer shows as a plain T. A letter given a colour of its own carries
/// the class in its colour's tag: `<span class="initial" style="color:
/// #C0553F">T</span>`. As it was where there is no letter to drop.
pub fn put_initial(text: &str) -> String {
    let Some((s, l, e)) = initial_parts(text) else { return text.to_string() };
    let st = styles(text);
    // The openers drop with the letter, inside the tag, unless a mark
    // stands between them: then the letter alone.
    let s = if (s..e).any(|i| st[i].marker) { l } else { s };
    let own = tints(text)
        .into_iter()
        .find(|t| t.open.1 == s && t.close.0 == e && text[t.open.0..t.open.1].starts_with("<span"));
    match own {
        Some(t) => format!("{}<span class=\"initial\"{}", &text[..t.open.0], &text[t.open.0 + 5..]),
        None => format!("{}<span class=\"initial\">{}</span>{}", &text[..s], &text[s..e], &text[e..]),
    }
}

/// A paragraph's words with the mark of a dropped first letter taken off,
/// a colour it had kept: what `put_initial` writes, read back. None when
/// there is no such mark at the paragraph's start.
pub fn take_initial(text: &str) -> Option<String> {
    let t = tints(text)
        .into_iter()
        .find(|t| text[t.open.0..t.open.1].starts_with("<span") && has_initial_class(&text[t.open.0..t.open.1]))?;
    let v = Visible::of(text);
    let words = v.text(text);
    let (a, b) = (v.drawn(t.open.1), v.drawn(t.close.0));
    let lead = words.get(..a)?;
    if a >= b || !lead.chars().all(|c| c.is_whitespace() || OPENERS.contains(&c)) {
        return None;
    }
    let (o, c) = tags_around(t.ink, t.mark, &text[t.open.1..t.close.0]);
    let mut out = text.to_string();
    out.replace_range(t.close.0..t.close.1, &c);
    out.replace_range(t.open.0..t.open.1, &o);
    Some(out)
}

// ------------------------------------------------------------ the words

/// The words of a line without its marks — what the page draws — and how
/// a place in one is a place in the other.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Visible {
    /// Where a place past the words is: the source's length (a code
    /// block's: the end of its lines, `page::drawn`).
    pub len: usize,
    /// The source's ranges that are words, in order.
    pub runs: Vec<(usize, usize)>,
    /// A cell's pictures, in the source: each one word, its `!`, and
    /// the caret after it past all of it. A line's tiles too ([`tiles`]),
    /// each one word, its `[`.
    pub atoms: Vec<(usize, usize)>,
    /// Each `--` drawn as one letter, an em dash ([`dashes`]), in the
    /// source: the caret steps over it whole, never between its dashes,
    /// and an edit takes both. Only in [`Visible::page`]'s.
    pub dashes: Vec<(usize, usize)>,
}

/// A stretch of the words: where it is in the source, and whether it is a
/// `--` drawn as an em dash.
#[derive(Clone, Copy)]
struct Piece {
    from: usize,
    to: usize,
    dash: bool,
}

impl Piece {
    /// How long it is drawn.
    fn len(&self) -> usize {
        if self.dash { EM_DASH.len() } else { self.to - self.from }
    }
}

/// [`Visible`]'s words stretch by stretch ([`Piece`]).
struct Pieces<'a> {
    runs: &'a [(usize, usize)],
    dashes: &'a [(usize, usize)],
    /// The run under way, and where in the source it has got to.
    r: usize,
    at: usize,
    /// The first dash not yet passed.
    k: usize,
}

impl Iterator for Pieces<'_> {
    type Item = Piece;

    fn next(&mut self) -> Option<Piece> {
        loop {
            let &(f, to) = self.runs.get(self.r)?;
            let at = self.at.max(f);
            if at >= to {
                self.r += 1;
                continue;
            }
            while self.dashes.get(self.k).is_some_and(|d| d.0 < at) {
                self.k += 1;
            }
            let piece = match self.dashes.get(self.k) {
                Some(&(s, e)) if e <= to && s == at => {
                    self.k += 1;
                    Piece { from: s, to: e, dash: true }
                }
                Some(&(s, e)) if e <= to => Piece { from: at, to: s, dash: false },
                _ => Piece { from: at, to, dash: false },
            };
            self.at = piece.to;
            return Some(piece);
        }
    }
}

// Marker boundaries are byte offsets in the original UTF-8. Changes
// between two visible styles need no extra range or temporary run list.
fn visible_ranges(styles: &[Style]) -> impl Iterator<Item = (usize, usize)> + '_ {
    let mut at = 0;
    styles.chunk_by(|a, b| a.marker == b.marker).filter_map(move |chunk| {
        let start = at;
        at += chunk.len();
        (!chunk[0].marker).then_some((start, at))
    })
}

impl Read {
    fn visible(&self, dashes: Vec<(usize, usize)>) -> Visible {
        let runs = visible_ranges(&self.styles).collect();
        let atoms = self.pictures.iter().map(|p| p.at).chain(self.files.iter().map(|f| f.at)).collect();
        Visible { len: self.styles.len(), runs, atoms, dashes }
    }

    /// Selected letters and their source ranges, ignoring hidden
    /// marks and whitespace, including the gaps between styled runs.
    fn letters<'a>(&'a self, text: &'a str, a: usize, b: usize) -> impl DoubleEndedIterator<Item = (std::ops::Range<usize>, Style)> {
        let (a, b) = (a.min(b), a.max(b).min(text.len()));
        text.get(a..b).unwrap_or_default().char_indices().filter_map(move |(i, ch)| {
            let i = a + i;
            let s = self.styles[i];
            (!ch.is_whitespace() && !s.marker).then(|| (i..i + ch.len_utf8(), s))
        })
    }

    fn tighten(&self, a: usize, b: usize) -> (usize, usize) {
        let (mut a, mut b) = (a.min(b), a.max(b).min(self.styles.len()));
        while a < b && self.styles[a].marker {
            a += 1;
        }
        while b > a && self.styles[b - 1].marker {
            b -= 1;
        }
        (a, b)
    }

    /// A collapsed caret reads the preceding visible byte. A selection
    /// starts at the next visible byte. Both ignore formatting marks.
    pub(crate) fn letter_style(&self, byte: usize, collapsed: bool) -> Style {
        let (before, after) = self.styles.split_at(byte.min(self.styles.len()));
        let letter = if collapsed {
            before.iter().rev().find(|s| !s.marker)
        } else {
            after.iter().find(|s| !s.marker)
        };
        letter.copied().unwrap_or_default()
    }

    /// End of a link when no visible letters separate the caret from
    /// its closing mark. As for Visible::of, dashes count as two letters.
    pub(crate) fn past_link(&self, byte: usize) -> Option<usize> {
        self.pairs.iter().find(|p| {
            p.kind == Kind::Link && p.open.1 <= byte && byte <= p.close.0
                && self.styles[byte..p.close.0].iter().all(|s| s.marker)
        }).map(|p| p.close.1)
    }
}

/// The drawing data for one paragraph or cell, derived in a single pass
/// through the inline reader. Plain runs need no separate source map.
#[derive(Default)]
pub struct Layout {
    pub runs: Vec<(usize, usize, Style)>,
    pub hidden: Vec<(usize, usize)>,
    pub dashes: Vec<(usize, usize)>,
    pub pictures: Vec<CellPicture>,
    pub visible: Option<Visible>,
}

/// Read a paragraph or cell for drawing. A cell reads pictures as atoms.
/// A paragraph keeps ordinary link styles alongside its picture metadata.
pub fn layout(text: &str, cell: bool) -> Layout {
    if unmarked(text) {
        return Layout { runs: plain_run(text), ..Layout::default() };
    }
    let _mode = cell_text(cell);
    let r = read(text);
    let runs = runs_of(&r.styles);
    let hidden: Vec<_> = runs.iter().filter(|r| r.2.marker).map(|r| (r.0, r.1)).collect();
    let visible = (!hidden.is_empty() || !r.dashes.is_empty()).then(|| r.visible(r.dashes.clone()));
    // Outside a cell the same syntax is styled as a link, but the page
    // still asks which pictures it would contain as a cell.
    let pictures = if cell { r.pictures } else { cell_pictures(text) };
    Layout { runs, hidden, dashes: r.dashes, pictures, visible }
}

impl Visible {
    /// The words, marks left out. Each `--` as its two dashes: what an
    /// edit reads the words as ([`Visible::page`] for what is drawn).
    pub fn of(text: &str) -> Self {
        Self::read(text, false)
    }

    /// The words as the page draws them: [`Visible::of`], each `--` an em
    /// dash ([`dashes`]).
    pub fn page(text: &str) -> Self {
        Self::read(text, true)
    }

    fn read(text: &str, dashed: bool) -> Self {
        if unmarked(text) {
            return Self::all(text);
        }
        let mut r = read(text);
        let dashes = if dashed { std::mem::take(&mut r.dashes) } else { Vec::new() };
        r.visible(dashes)
    }

    /// Every byte a word: code, kept as written.
    pub fn all(text: &str) -> Self {
        let runs = if text.is_empty() { Vec::new() } else { vec![(0, text.len())] };
        Self { len: text.len(), runs, atoms: Vec::new(), dashes: Vec::new() }
    }

    /// The words in stretches, in order: each run of them, cut round the
    /// dashes in it, each dash a stretch of its own.
    fn pieces(&self) -> Pieces<'_> {
        Pieces { runs: &self.runs, dashes: &self.dashes, r: 0, at: 0, k: 0 }
    }

    /// How long the words are.
    pub fn drawn_len(&self) -> usize {
        self.pieces().map(|p| p.len()).sum()
    }

    /// The words alone.
    pub fn text(&self, source: &str) -> String {
        self.pieces().map(|p| if p.dash { EM_DASH } else { &source[p.from..p.to] }).collect()
    }

    /// The words stretch by stretch, in order: `(from, to, dash)` in the
    /// source, each `--` drawn as an em dash one of its own (`dash`),
    /// drawn [`EM_DASH`]`.len()` bytes long.
    pub fn stretches(&self) -> Vec<(usize, usize, bool)> {
        self.pieces().map(|p| (p.from, p.to, p.dash)).collect()
    }

    /// Where source byte `b` is in the words: past the marks before it.
    /// Between a dash's two dashes is past it.
    pub fn drawn(&self, b: usize) -> usize {
        let mut out = 0;
        for p in self.pieces() {
            if b <= p.from {
                break;
            }
            out += if p.dash { p.len() } else { b.min(p.to) - p.from };
        }
        out
    }

    /// The source byte of word byte `d` itself (the end, past them all);
    /// in a dash, its first.
    pub fn source(&self, d: usize) -> usize {
        let mut left = d;
        for p in self.pieces() {
            if left < p.len() {
                return if p.dash { p.from } else { p.from + left };
            }
            left -= p.len();
        }
        self.len
    }

    /// The source ranges that hold words `a..b`, one per stretch of
    /// words between marks: each can be wrapped in a new pair of tags
    /// that nests inside whatever marks are around it. A dash is held
    /// whole.
    pub fn spans(&self, a: usize, b: usize) -> Vec<(usize, usize)> {
        let mut out: Vec<(usize, usize)> = Vec::new();
        let mut d = 0;
        for p in self.pieces() {
            let (lo, hi) = (a.max(d), b.min(d + p.len()));
            if lo < hi {
                let r = if p.dash { (p.from, p.to) } else { (p.from + lo - d, p.from + hi - d) };
                match out.last_mut() {
                    Some(last) if last.1 == r.0 => last.1 = r.1,
                    _ => out.push(r),
                }
            }
            d += p.len();
        }
        out
    }

    /// Byte `b` of the source, out from between a dash's two dashes to
    /// past it: where the caret drawn after the dash is.
    pub fn settle(&self, b: usize) -> usize {
        self.dashes.iter().find(|&&(s, e)| s < b && b < e).map_or(b, |d| d.1)
    }

    /// Where the caret goes for place `d` in the words: right after the
    /// letter before it, inside that letter's marks, so typing carries its
    /// style on; at the very start, before the first letter, inside its.
    /// In a dash, after it.
    pub fn at(&self, d: usize) -> usize {
        if d == 0 {
            return self.runs.first().map_or(0, |r| r.0);
        }
        let mut left = d;
        for p in self.pieces() {
            if left <= p.len() {
                if p.dash {
                    return p.to;
                }
                // After a picture's `!`: past the rest of it.
                let b = p.from + left;
                return self.atoms.iter().find(|a| a.0 + 1 == b).map_or(b, |a| a.1);
            }
            left -= p.len();
        }
        self.len
    }
}

/// `a..b` held in from the marks at its ends, so it starts and ends on a
/// word's letters.
pub fn tighten(text: &str, a: usize, b: usize) -> (usize, usize) {
    read(text).tighten(a, b)
}

// ------------------------------------------------------------ edits

/// The line cut at `a` and `b` (`a <= b`): every pair of marks crossing
/// either is closed there and opened again past it, and a pair that would
/// be left holding no words is dropped, so what lies between holds whole
/// pairs only. Returns the new text and where `a` and `b` are in it.
pub fn cut(text: &str, a: usize, b: usize) -> (String, usize, usize) {
    cut_keeping(text, a, b, Cut::All)
}

#[derive(Clone, Copy)]
enum Cut { All, Change(Kind), ClearStyles }

/// Remove presentation marks only inside the selection. Links, pictures and
/// hard breaks retain their original source. Code contents become literal text.
pub fn clear_styles(text: &str, a: usize, b: usize) -> Option<(String, usize, usize)> {
    let (a, b) = tighten(text, a, b);
    if a >= b { return None; }
    let edit = cut_keeping(text, a, b, Cut::ClearStyles);
    if edit.0 == text { return None; }
    let words = plain(text);
    if plain(&edit.0) == words { return Some(edit); }
    // As in edit_range, an adjacent stray delimiter can form a new pair
    // when its neighbour loses a mark. Preserve the original visible words.
    let (escaped, at) = escape_strays(text);
    let edit = cut_keeping(&escaped, at[a], at[b], Cut::ClearStyles);
    (plain(&edit.0) == words).then_some(edit)
}

fn literal_mark(b: u8) -> bool {
    matches!(b, b'*' | b'_' | b'~' | b'=' | b'`' | b'[' | b']' | b'<' | b'\\')
}

fn stray_mark(src: &[u8], st: &[Style], i: usize) -> bool {
    let escaped = i > 0 && src[i - 1] == b'\\' && st[i - 1].marker;
    literal_mark(src[i]) && !st[i].marker && !st[i].code && !st[i].file && !escaped
}

pub(crate) fn literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_ascii() && literal_mark(ch as u8) { out.push('\\'); }
        out.push(ch);
    }
    out
}

/// Split pairs at the boundaries. A style change keeps enclosing styles of
/// other kinds, while clearing removes only the selected pieces of presentation pairs.
fn cut_keeping(text: &str, a: usize, b: usize, mode: Cut) -> (String, usize, usize) {
    let r = read(text);
    let len = text.len();
    let (a, b) = (a.min(len), b.min(len));
    let words = |s: usize, e: usize| (s..e).any(|i| !r.styles[i].marker);
    let mut drop = vec![false; len];
    let clear = matches!(mode, Cut::ClearStyles);
    // Marks put in at a place: closing ones before the cut there, opening
    // ones after it; each with its pair's start, for the nesting order.
    let mut closing: Vec<Vec<(usize, String)>> = vec![Vec::new(); len + 1];
    let mut opening: Vec<Vec<(usize, String)>> = vec![Vec::new(); len + 1];
    let changing = |p: &Pair| matches!(mode, Cut::Change(k) if k == p.kind)
        && matches!(p.kind, Kind::Bold | Kind::Italic | Kind::Strike | Kind::Underline);
    let split: Vec<_> = r.pairs.iter().filter(|p| {
        let inside = p.open.1..=p.close.0;
        changing(p) && (inside.contains(&a) || inside.contains(&b))
    }).collect();
    for p in &r.pairs {
        let (o0, o1) = p.open;
        let (c0, c1) = p.close;
        // Drop redundant emphasis inside a pair we split, even if only
        // the outer one crosses the selection. Reopening it against an
        // inner italic pair would turn two italics into bold.
        if changing(p) && split.iter().any(|q| q.open.1 <= o0 && c1 <= q.close.0) {
            drop[o0..o1].fill(true);
            drop[c0..c1].fill(true);
            continue;
        }
        let crosses = |x: usize| o1 <= x && x <= c0;
        if clear {
            if matches!(p.kind, Kind::Link | Kind::Picture | Kind::File | Kind::Break) || a >= c0 || b <= o1 {
                continue;
            }
        } else if !crosses(a) && !crosses(b) {
            continue;
        }
        // An autolink's words are its address: a cut in them is a cut in
        // the address, its brackets left where they are.
        if is_autolink(text, p) {
            continue;
        }
        // A line break's marks are its line's: cut at it, they stay where
        // they are, before the cut or after it. Only an edit taking its
        // `\n` takes them.
        if p.kind == Kind::Break && a == b {
            continue;
        }
        // Code is never kept whole around a change: its words are literal,
        // so a style goes outside it, not as marks inside; nor a picture,
        // whose one word is never parted from its marks.
        if matches!(mode, Cut::Change(k) if k != p.kind) && !matches!(p.kind, Kind::Code | Kind::Picture | Kind::File) && o1 <= a && b <= c0 {
            continue;
        }
        // Where two styles wrap the same words, split the changing
        // one inside the other. Removing strike from "fo" in ~~**foo**~~
        // leaves **fo~~o~~**, with the bold pair still whole.
        let (start, end) = if changing(p) && o1 <= a && b <= c0 {
            innermost(&r.pairs, (o1, c0))
        } else {
            (o1, c0)
        };
        let mut at = vec![start, end];
        at.extend([a, b].into_iter().filter(|&x| start <= x && x <= end));
        at.sort_unstable();
        at.dedup();
        drop[o0..o1].fill(true);
        drop[c0..c1].fill(true);
        // Emphasis written with `*`, `_`, `~` or `=` opens only before a
        // word and closes only after one: a piece's marks go on its
        // words, the spaces at its ends left outside, and a piece of
        // spaces alone gets none. They also go past the marks of pairs
        // ending where the piece starts (and before those of pairs
        // starting where it ends): `*b* **c**`, not `*b*** c**`, whose
        // run of stars reads as other pairs. (Tags and code take spaces
        // and neighbours as they are.)
        let delimited = text[o0..o1].starts_with(['*', '_', '~', '=']);
        let space = |i: usize| !r.styles[i].marker && text.as_bytes()[i].is_ascii_whitespace();
        let closer = |i: usize| r.pairs.iter().any(|q| q.close.0 <= i && i < q.close.1);
        let opener = |i: usize| r.pairs.iter().any(|q| q.open.0 <= i && i < q.open.1);
        for w in at.windows(2) {
            let (mut s, mut e) = (w[0], w[1]);
            if clear && a <= s && e <= b { continue; }
            if delimited {
                while s < e && (space(s) || closer(s)) {
                    s += 1;
                }
                while e > s && (space(e - 1) || opener(e - 1)) {
                    e -= 1;
                }
            }
            if s < e && words(s, e) {
                // A piece of code takes the marks its own words need.
                let (o, c) = if p.kind == Kind::Code {
                    code_marks(&text[s..e])
                } else if matches!(mode, Cut::Change(k) if k == p.kind) && text[o0..o1].starts_with('_')
                    && ((s == b && text[..s].chars().next_back().is_some_and(char::is_alphanumeric))
                        || (e == a && text[e..].chars().next().is_some_and(char::is_alphanumeric)))
                {
                    // An underscore can't open or close inside a word.
                    // The piece outside the selection needs stars there.
                    let stars = p.kind.marker();
                    (stars.to_string(), stars.to_string())
                } else {
                    (text[o0..o1].to_string(), text[c0..c1].to_string())
                };
                opening[s].push((o0, o));
                closing[e].push((o0, c));
            }
        }
    }
    let src = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(len + 16);
    let (mut na, mut nb) = (0, 0);
    for i in 0..=len {
        // Inner pairs close first; outer ones open first.
        closing[i].sort_by_key(|&(o, _)| std::cmp::Reverse(o));
        for (_, m) in &closing[i] {
            out.extend_from_slice(m.as_bytes());
        }
        if i == a {
            na = out.len();
        }
        if i == b {
            nb = out.len();
        }
        opening[i].sort_by_key(|&(o, _)| o);
        for (_, m) in &opening[i] {
            out.extend_from_slice(m.as_bytes());
        }
        if i < len && !drop[i] {
            if a <= i && i < b {
                // A literal underscore in _name_suffix can become italic
                // when _name_ is cut out. Protect each literal according
                // to the whole line before as_code reads the pieces.
                let escape = match mode {
                    Cut::ClearStyles => r.styles[i].code && !r.styles[i].marker && literal_mark(src[i]),
                    Cut::Change(Kind::Code) => stray_mark(src, &r.styles, i),
                    _ => false,
                };
                if escape {
                    out.push(b'\\');
                }
            }
            out.push(src[i]);
        }
    }
    (String::from_utf8(out).unwrap_or_else(|_| text.to_string()), na, nb)
}

/// The line split at `at`, each side whole: what Enter makes of it.
pub fn split(text: &str, at: usize) -> (String, String) {
    let (t, a, _) = cut(text, at, at);
    (merge(&t[..a]), merge(&t[a..]))
}

/// `a..b` of the line, its marks made whole: what a copy takes.
pub fn slice(text: &str, a: usize, b: usize) -> String {
    let (a, b) = tighten(text, a, b);
    let (t, a, b) = cut(text, a, b);
    t[a..b].to_string()
}

/// Pairs of the same marks left touching — `~~a~~~~b~~` — made one, where
/// that keeps every word and its style: a stray mark beside them can read
/// otherwise once the marks between are gone.
pub fn merge(text: &str) -> String {
    let mut text = text.to_string();
    'joints: loop {
        let ps = pairs(&text);
        let look = look(&text);
        // The pairs by where they open, so a pair finds those opening at
        // its end without looking through every other.
        let mut opening: HashMap<usize, Vec<&Pair>> = HashMap::new();
        for q in &ps {
            opening.entry(q.open.0).or_default().push(q);
        }
        for p in &ps {
            if matches!(p.kind, Kind::Link | Kind::Code | Kind::Picture | Kind::File | Kind::Break) {
                continue;
            }
            let same = |q: &&Pair| {
                q.kind == p.kind
                    && q.open.0 == p.close.1
                    && text[q.open.0..q.open.1] == text[p.open.0..p.open.1]
                    && text[q.close.0..q.close.1] == text[p.close.0..p.close.1]
            };
            for &q in opening.get(&p.close.1).into_iter().flatten().filter(|q| same(q)) {
                let mut t = text.clone();
                t.replace_range(q.open.0..q.open.1, "");
                t.replace_range(p.close.0..p.close.1, "");
                // Shorter each time round, so it ends.
                if t.len() < text.len() && self::look(&t) == look {
                    text = t;
                    continue 'joints;
                }
            }
        }
        return text;
    }
}

/// `left` and `right` put end to end, pairs of the same marks meeting at
/// the joint — `**a**` and `**b**` — made one. Which marks meet is read
/// from each side alone, not from the two together: read together,
/// `*a**b*` is one pair holding a literal `**` (as in CommonMark),
/// `==a====b==` no pair at all, and nor are two code spans meeting,
/// `` `a``b` ``.
pub fn join(left: &str, right: &str) -> String {
    let (lp, rp) = (pairs(left), pairs(right));
    // From the joint out: the last closing marks of `left` and the first
    // opening ones of `right`, while they are the same. Those met are all
    // of `left` past `end` and all of `right` before `start`.
    let (mut end, mut start) = (left.len(), 0);
    // Each pair met has a closing mark, so `end` moves back and it ends.
    while let Some(p) = lp.iter().find(|p| p.close.1 == end && p.close.0 < end && !matches!(p.kind, Kind::Link | Kind::Picture | Kind::File | Kind::Break)) {
        // Two code spans: one, its marks made for the words of both.
        if p.kind == Kind::Code {
            let Some(q) = rp.iter().find(|q| q.open.0 == start && q.kind == Kind::Code) else { break };
            let words = format!("{}{}", &left[p.open.1..p.close.0], &right[q.open.1..q.close.0]);
            let (o, c) = code_marks(&words);
            return format!("{}{o}{words}{c}{}", &left[..p.open.0], &right[q.close.1..]);
        }
        let Some(q) = rp.iter().find(|q| {
            q.open.0 == start
                && q.kind == p.kind
                && right[q.open.0..q.open.1] == left[p.open.0..p.open.1]
                && right[q.close.0..q.close.1] == left[p.close.0..p.close.1]
        }) else {
            break;
        };
        (end, start) = (p.close.0, q.open.1);
    }
    respell_joint(format!("{}{}", &left[..end], &right[start..]), end)
}

/// Stars left meeting at a joint, where pairs close and others open —
/// `*a **b***` and `**c**` make `*a **b*****c**` — are one run to
/// CommonMark, which counts it whole and leaves stars showing. There one
/// or two of the pairs that meet are written with `_` (`*a **b***__c__`),
/// the first way that reads as the pieces meant.
fn respell_joint(text: String, joint: usize) -> String {
    let meant = look_counting(&text, Count::Left);
    if look(&text) == meant {
        return text;
    }
    let b = text.as_bytes();
    let star = |i: usize| b.get(i).is_some_and(|c| matches!(c, b'*' | b'_'));
    let (mut lo, mut hi) = (joint, joint);
    while lo > 0 && star(lo - 1) {
        lo -= 1;
    }
    while star(hi) {
        hi += 1;
    }
    let at_joint = |r: (usize, usize)| r.0 < hi && lo < r.1;
    let ps: Vec<Pair> = read_counting(&text, Count::Left)
        .pairs
        .into_iter()
        .filter(|p| matches!(p.kind, Kind::Bold | Kind::Italic) && (at_joint(p.open) || at_joint(p.close)))
        .collect();
    let respelled = |which: &[&Pair]| {
        let mut out = text.clone().into_bytes();
        for p in which {
            for i in (p.open.0..p.open.1).chain(p.close.0..p.close.1) {
                out[i] = if out[i] == b'*' { b'_' } else { b'*' };
            }
        }
        String::from_utf8(out).unwrap_or_default()
    };
    let ones = ps.iter().map(|p| vec![p]);
    let twos = ps.iter().enumerate().flat_map(|(i, p)| ps[i + 1..].iter().map(move |q| vec![p, q]));
    ones.chain(twos).map(|w| respelled(&w)).find(|t| look(t) == meant).unwrap_or(text)
}

/// The words of a line and the style of each byte of them: what an edit
/// that only moves marks must keep.
fn look(text: &str) -> Vec<(u8, Style)> {
    look_counting(text, Count::Whole)
}

fn look_counting(text: &str, count: Count) -> Vec<(u8, Style)> {
    let st = read_counting(text, count).styles;
    text.bytes().zip(st).filter(|(_, s)| !s.marker).collect()
}

/// The words in `a..b` taken out, the marks around them kept whole (and
/// dropped with the last of their words). Returns the text and the caret.
pub fn delete(text: &str, a: usize, b: usize) -> (String, usize) {
    let (a, b) = tighten(text, a, b);
    let d = Visible::of(text).drawn(a);
    if a >= b {
        return (text.to_string(), Visible::of(text).at(d));
    }
    let (t, na, nb) = cut(text, a, b);
    let out = merge(&join(&t[..na], &t[nb..]));
    let caret = Visible::of(&out).at(d);
    (out, caret)
}

/// What a range edit makes of the cut-out part, and where the selection
/// goes: the same words, held in from the marks. Where a stray mark took
/// one put in for one of a pair (a lone `*` and the `*` of a letter made
/// italic, in `*w*o*rd`), the edit is made again with the strays escaped;
/// where that changes the words too, there are no marks that say it
/// (bold on the `*` of `a*b`: `a**\***b` does not open), and it is `None`.
///
/// A link's words are drawn without bidi controls ([`styles`]): words
/// with one in, made a link, are the same words less it, as drawn; the
/// file keeps it.
fn edit_range(text: &str, a: usize, b: usize, kind: Kind, f: impl Fn(&str) -> String) -> Option<(String, usize, usize)> {
    let words = |t: &str| if kind == Kind::Link { without_bidi(&plain(t)) } else { plain(t) };
    let was = words(text);
    // Backticks inside <address> would become part of the address.
    // Give selected autolinks a separate label that can take the code.
    let expanded;
    let (text, a, b) = if kind == Kind::Code && text.contains('<')
        && let Some(line) = expand_autolinks(text, a.min(b), a.max(b))
    {
        expanded = line;
        let (old, new) = (Visible::of(text), Visible::of(&expanded));
        (expanded.as_str(), new.at(old.drawn(a)), new.at(old.drawn(b)))
    } else {
        (text, a, b)
    };
    let once = edit_once(text, a, b, kind, &f)?;
    if words(&once.0) == was {
        return Some(once);
    }
    let (escaped, at) = escape_strays(text);
    let again = edit_once(&escaped, at[a.min(text.len())], at[b.min(text.len())], kind, &f)?;
    (words(&again.0) == was).then_some(again)
}

fn expand_autolinks(text: &str, a: usize, b: usize) -> Option<String> {
    let r = read(text);
    // A bracketed destination in [words](<address>) is hidden, even
    // when the selection spans its source. Only expand visible labels.
    let mut links: Vec<_> = r.pairs.into_iter().filter(|p| {
        let (from, to) = (a.max(p.open.1), b.min(p.close.0));
        from < to && is_autolink(text, p) && r.styles[from..to].iter().any(|s| !s.marker)
    }).collect();
    if links.is_empty() {
        return None;
    }
    links.sort_by_key(|p| std::cmp::Reverse(p.open.0));
    let mut line = text.to_string();
    for p in links {
        let address = &text[p.open.1..p.close.0];
        let target = escape_target(&autolink_href(address));
        line.replace_range(p.open.0..p.close.1, &format!("[{}]({target})", literal(address)));
    }
    Some(line)
}

/// Marks that are no pair's — a stray `*`, `_`, `~`, `=`, `` ` ``, `[`,
/// `]`, `<` or `\` — each given a backslash, so marks put beside them
/// cannot take them for one of a pair, nor a backslash take them for a
/// mark to escape. Returns the text and where each byte of
/// the old one is in it (a stray's place, its backslash's).
fn escape_strays(text: &str) -> (String, Vec<usize>) {
    let st = styles(text);
    let b = text.as_bytes();
    let mut out = Vec::with_capacity(b.len() + 8);
    let mut at = Vec::with_capacity(b.len() + 1);
    for (i, &c) in b.iter().enumerate() {
        at.push(out.len());
        if stray_mark(b, &st, i) {
            out.push(b'\\');
        }
        out.push(c);
    }
    at.push(out.len());
    // Only ASCII went in, between whole characters.
    (String::from_utf8(out).unwrap_or_else(|_| text.to_string()), at)
}

fn edit_once(text: &str, a: usize, b: usize, kind: Kind, f: &impl Fn(&str) -> String) -> Option<(String, usize, usize)> {
    let r = read(text);
    let (a, b) = r.tighten(a, b);
    if a >= b {
        return None;
    }
    let v = r.visible(Vec::new());
    let (da, db) = (v.drawn(a), v.drawn(b));
    // Keep the selection's original extent, even where the marks must
    // sit inside its spaces (`**word **` won't close). Spaces selected
    // alone can still be made code.
    let (a, b) = match kind {
        Kind::Link | Kind::Tint => (a, b),
        _ => {
            let mut words = r.letters(text, a, b);
            match words.next() {
                Some((first, _)) => (first.start, words.next_back().map_or(first.end, |(last, _)| last.end)),
                None if kind == Kind::Code => (a, b),
                None => return None,
            }
        }
    };
    // The escape belongs to its letter. Left before the opening marks,
    // it would escape the new style instead.
    let escaped = a > 0 && text.as_bytes()[a - 1] == b'\\' && r.styles[a - 1].marker && text.as_bytes()[a].is_ascii_punctuation();
    let (t, na, nb) = cut_keeping(text, a - usize::from(escaped), b, Cut::Change(kind));
    let mid = f(&t[na..nb]);
    let out = merge(&join(&join(&t[..na], &mid), &t[nb..]));
    let w = Visible::of(&out);
    let start = if da == 0 { w.at(0) } else { w.source(da) };
    // Drawn shorter by what the edit hides in the range: a link's words'
    // bidi controls.
    let hidden = v.text(text).len().saturating_sub(w.text(&out).len());
    Some((out.clone(), start.min(out.len()), w.at(db.saturating_sub(hidden)).max(start)))
}

/// Take off code marks, keeping backticks inside link destinations.
/// Prefer the original spelling so bare links stay clickable. Escape
/// literal marks only if Markdown would otherwise change the words.
fn remove_code(text: &str, escape: bool) -> String {
    let mut out = text.to_string();
    let r = read(text);
    let mut spans: Vec<_> = r.pairs.into_iter().filter(|p| {
        p.kind == Kind::Code && r.styles[p.open.1..p.close.0].iter().any(|s| !s.marker)
    }).collect();
    spans.sort_by_key(|p| std::cmp::Reverse(p.open.0));
    for p in spans {
        let words = &text[p.open.1..p.close.0];
        if escape {
            out.replace_range(p.open.0..p.close.1, &literal(words));
        } else {
            out.replace_range(p.open.0..p.close.1, words);
        }
    }
    out
}

/// The marks of every pair of `kind` in `text` taken out.
fn unwrap_all(text: &str, kind: Kind) -> String {
    let mut drop: Vec<(usize, usize)> = pairs(text)
        .into_iter()
        .filter(|p| p.kind == kind)
        .flat_map(|p| [p.open, p.close])
        .collect();
    drop.sort_by_key(|r| std::cmp::Reverse(r.0));
    let mut out = text.to_string();
    for (s, e) in drop {
        out.replace_range(s..e, "");
    }
    out
}

/// Where to wrap a range in a new pair: inside the pairs that
/// already wrap all of it (not inside code), so new marks sit next to the
/// words and runs on either side can join theirs.
fn innermost(ps: &[Pair], range: (usize, usize)) -> (usize, usize) {
    wrapping(ps, range).last().map_or(range, |p| (p.open.1, p.close.0))
}

/// The pairs of `ps` that wrap all of a range, outermost first,
/// each just inside the one before: those a new pair over all of it goes
/// inside. Not code, a picture or a break, whose insides are not words to
/// wrap; nor a pair with no marks (a bare address), whose inside is its
/// outside. Each step takes off marks, so it ends.
fn wrapping(ps: &[Pair], (mut s, mut e): (usize, usize)) -> Vec<&Pair> {
    let mut out = Vec::new();
    while let Some(p) = ps.iter().find(|p| {
        p.open.0 == s
            && p.close.1 == e
            && (p.open.1 > p.open.0 || p.close.1 > p.close.0)
            && !matches!(p.kind, Kind::Code | Kind::Picture | Kind::File | Kind::Break)
    }) {
        (s, e) = (p.open.1, p.close.0);
        out.push(p);
    }
    out
}

fn wrap(text: &str, at: (usize, usize), open: &str, close: &str) -> String {
    format!("{}{open}{}{close}{}", &text[..at.0], &text[at.0..at.1], &text[at.1..])
}

/// Code can't contain other marks. Put it inside each styled run, leaving
/// the surrounding marks (in particular a link's address) in place.
fn as_code(text: &str) -> String {
    let r = read(text);
    let mut keep = Vec::new();
    for p in &r.pairs {
        match p.kind {
            Kind::Code => {}
            Kind::Picture | Kind::File | Kind::Break => keep.push((p.open.0, p.close.1)),
            _ => keep.extend([p.open, p.close].into_iter().filter(|(a, b)| a < b)),
        }
    }
    keep.sort_unstable();
    let mut out = String::new();
    let mut from = 0;
    for (a, b) in keep.into_iter().chain([(text.len(), text.len())]) {
        if a < from {
            continue;
        }
        // Bidi controls in a link label are hidden, but stay in the file.
        let words: String = text[from..a].char_indices().filter_map(|(i, ch)| {
            (!r.styles[from + i].marker || is_bidi_control(ch)).then_some(ch)
        }).collect();
        // Spaces next to a delimiter must remain outside the code
        // so the delimiter still opens or closes on the same side.
        let (s, e) = if from == 0 && a == text.len() {
            (0, words.len())
        } else {
            (words.len() - words.trim_start().len(), words.trim_end().len())
        };
        if s >= e {
            out.push_str(&words);
        } else {
            let (o, c) = code_marks(&words[s..e]);
            out.push_str(&wrap(&words, (s, e), &o, &c));
        }
        out.push_str(&text[a..b]);
        from = b;
    }
    out
}

/// Bold, italic, struck, underlined or code on `a..b`: off where all of it has it
/// already, else on for all of it. `None` when there are no words there,
/// or no marks that say it (see `edit_range`).
pub fn emphasis(text: &str, a: usize, b: usize, kind: Kind) -> Option<(String, usize, usize)> {
    let style = range_style(text, a, b).unwrap_or_else(|| read(text).letter_style(a.min(b), false));
    set_emphasis(text, a, b, kind, !kind.on(&style))
}

/// The selection has one target style, even across paragraphs and cells.
pub(crate) fn set_emphasis(text: &str, a: usize, b: usize, kind: Kind, on: bool) -> Option<(String, usize, usize)> {
    if on && range_style(text, a, b).is_some_and(|s| kind.on(&s)) {
        return None;
    }
    if !on && kind == Kind::Code {
        let remove = |escape| edit_range(text, a, b, kind, |mid| remove_code(mid, escape));
        return remove(false).or_else(|| remove(true));
    }
    edit_range(text, a, b, kind, |mid| {
        if !on {
            return unwrap_all(mid, kind);
        }
        if kind == Kind::Code {
            return as_code(mid);
        }
        let m = unwrap_all(mid, kind);
        let (open, close) = kind.marks();
        wrap(&m, innermost(&pairs(&m), (0, m.len())), open, close)
    })
}

/// Colour on `a..b`: the words' own when `ink`, else a highlighter's;
/// colour 0 takes it away, and so does the colour all of it has already.
/// A run of colour the range is all of takes the new one beside its own,
/// in its one tag; a range across runs is cut from them first.
pub fn tint(text: &str, a: usize, b: usize, ink: bool, color: u32) -> Option<(String, usize, usize)> {
    let style = range_style(text, a, b).unwrap_or_else(|| read(text).letter_style(a.min(b), false));
    set_tint(text, a, b, ink, if style.color(ink) == color { 0 } else { color })
}

/// Apply the colour chosen for the whole selection. Zero clears even
/// a mixture of several colours.
pub(crate) fn set_tint(text: &str, a: usize, b: usize, ink: bool, color: u32) -> Option<(String, usize, usize)> {
    if color != 0 && range_style(text, a, b).is_some_and(|s| s.color(ink) == color) {
        return None;
    }
    edit_range(text, a, b, Kind::Tint, |mid| {
        // That colour out of every run in it, the last first, each found
        // again in the text as it is by then: one run can hold another
        // (`<mark>…==…==…</mark>`), and its tags move when the inner's are
        // written again.
        let mut m = mid.to_string();
        for k in (0..tints(&m).len()).rev() {
            let mut runs = tints(&m);
            runs.sort_by_key(|t| t.open.0);
            let Some(t) = runs.get(k) else { continue };
            let (i, kk) = if ink { (None, t.mark) } else { (t.ink, None) };
            let t = Tint { ink: t.ink, mark: t.mark, open: t.open, close: t.close };
            retag(&mut m, &t, i, kk);
        }
        if color == 0 {
            return m;
        }
        // …then given to the run that is all of it, beside its other
        // colour in its one tag, or to a new run.
        let ps = pairs(&m);
        let around = wrapping(&ps, (0, m.len()));
        let (s, e) = around.last().map_or((0, m.len()), |p| (p.open.1, p.close.0));
        let whole = around.iter().rev().find(|p| p.kind == Kind::Tint).map(|p| p.open.0);
        match whole.and_then(|o| tints(&m).into_iter().find(|t| t.open.0 == o)) {
            Some(t) => {
                let (i, k) = if ink { (Some(color), t.mark) } else { (t.ink, Some(color)) };
                retag(&mut m, &t, i, k);
                m
            }
            None => {
                // `==` opens only before a word and closes only after one:
                // spaces at the ends of the words stay outside (spaces
                // alone take a `<mark>`).
                let (ink, mark) = (ink.then_some(color), (!ink).then_some(color));
                let (mut s, mut e) = (s, e);
                if tint_tags(ink, mark).is_some_and(|(o, _)| o == "==") && !m[s..e].trim().is_empty() {
                    s += m[s..e].len() - m[s..e].trim_start().len();
                    e = s + m[s..e].trim_end().len();
                }
                let (o, cl) = tags_around(ink, mark, &m[s..e]);
                wrap(&m, (s, e), &o, &cl)
            }
        }
    })
}

/// A coloured run's tags written again for these colours (none: gone).
fn retag(text: &mut String, t: &Tint, ink: Option<u32>, mark: Option<u32>) {
    let (o, c) = tags_around(ink, mark, &text[t.open.1..t.close.0]);
    text.replace_range(t.close.0..t.close.1, &c);
    text.replace_range(t.open.0..t.open.1, &o);
}

/// Only the address in an inline Markdown link, leaving its optional
/// title, surrounding whitespace and angle brackets in the document.
pub(crate) fn destination_range(text: &str, p: &Pair) -> std::ops::Range<usize> {
    let start = p.close.0 + 2;
    let inner = &text[start..p.close.1 - 1];
    let raw = inner.trim();
    let start = start + inner.len() - inner.trim_start().len();
    if let Some(rest) = raw.strip_prefix('<') && let Some(end) = rest.find('>') {
        return start + 1..start + 1 + end;
    }
    start..start + without_title(raw).len()
}

/// Backslash escapes can themselves be escaped.
pub(crate) fn escaped(text: &str, at: usize) -> bool {
    text.as_bytes()[..at].iter().rev().take_while(|&&b| b == b'\\').count() % 2 == 1
}

/// Parentheses in a quoted title, such as "Use :)", are not delimiters.
pub(crate) fn quoted_title_end(text: &str, at: usize) -> Option<usize> {
    if !text[..at].ends_with(char::is_whitespace) { return None; }
    let quote = text.as_bytes()[at] as char;
    let start = at + 1;
    let (i, ch) = text[start..].match_indices([quote, '\n']).find(|(i, _)| !escaped(text, start + i))?;
    let end = start + i + 1;
    (ch != "\n" && text[end..].trim_start().starts_with(')')).then_some(end)
}

/// Exports can leave spaces in file names. Only split at whitespace
/// immediately before a delimited title, even after a multi-word path.
pub(crate) fn without_title(raw: &str) -> &str {
    let Some(last @ ('"' | '\'' | ')')) = raw.chars().next_back() else { return raw };
    if escaped(raw, raw.len() - 1) { return raw; }
    let mut depth = 1;
    for (i, c) in raw.char_indices().rev().skip(1) {
        if c != last && !(last == ')' && c == '(') { continue; }
        if escaped(raw, i) { continue; }
        if last == ')' {
            if c == ')' { depth += 1; }
            if c == '(' { depth -= 1; }
            if depth != 0 { continue; }
        }
        if raw[..i].ends_with(char::is_whitespace) { return raw[..i].trim_end(); }
        break;
    }
    raw
}

/// The link the caret at `at` is in: its pair and its address.
pub fn link_at(text: &str, at: usize) -> Option<(Pair, String)> {
    // A tile, the caret beside it or the tile chosen: its link, as any
    // other text reads it, so it is followed, changed or taken off its
    // words as a link is.
    if FILES.get()
        && !IN_CELL.get()
        && let Some(f) = tiles(text).into_iter().find(|f| f.at.0 <= at && at <= f.at.1)
    {
        let _plain = cell_text(false);
        return link_at(text, f.at.0 + 1);
    }
    pairs(text)
        .into_iter()
        .find(|p| p.kind == Kind::Link && p.open.1 <= at && at <= p.close.0)
        .map(|p| {
            let url = if is_bare(&p) {
                bare_href(&text[p.open.1..p.close.0])
            } else if is_autolink(text, &p) {
                autolink_href(&text[p.open.1..p.close.0])
            } else {
                text[destination_range(text, &p)].to_string()
            };
            (p, url)
        })
}

/// An address given the scheme it was written without: `example.com` is
/// taken for the web (`https://`), `me@example.com` for a mail. One that
/// names its scheme, or is a path (`/`, `./`, `#`, `~`), stays as it is;
/// `localhost:8080` is a host and its port, not a scheme.
pub fn with_scheme(url: &str) -> String {
    let url = url.trim();
    let scheme = url.split_once(':').filter(|(s, rest)| {
        let mut cs = s.chars();
        cs.next().is_some_and(|c| c.is_ascii_alphabetic())
            && cs.all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
            && !rest.starts_with(|c: char| c.is_ascii_digit())
    });
    if url.is_empty() || scheme.is_some() || url.starts_with(['/', '.', '#', '~', '\\']) || doc::is_note_link(url) || doc::is_attachment_path(&doc::percent_decoded(url)) {
        url.to_string()
    } else if url.contains('@') && !url.contains('/') {
        format!("mailto:{url}")
    } else {
        format!("https://{url}")
    }
}

/// An address as a link holds it: a scheme if it was written without one,
/// and no space nor bracket to end it early. Brackets in pairs are kept,
/// as a link reads them (`wiki/Mercury_(planet)`); one without its pair
/// is written `%28` or `%29`.
pub fn link_target(url: &str) -> String {
    escape_target(&with_scheme(url))
}

/// Escape an address whose scheme is already known.
fn escape_target(url: &str) -> String {
    let url = url.replace(' ', "%20");
    let b = url.as_bytes();
    let mut lone = vec![false; b.len()];
    let mut opened = Vec::new();
    for (k, &c) in b.iter().enumerate() {
        match c {
            b'(' => opened.push(k),
            b')' => lone[k] = opened.pop().is_none(),
            _ => {}
        }
    }
    for o in opened {
        lone[o] = true;
    }
    let mut out = String::with_capacity(url.len());
    for (k, ch) in url.char_indices() {
        match ch {
            '(' if lone[k] => out.push_str("%28"),
            ')' if lone[k] => out.push_str("%29"),
            _ => out.push(ch),
        }
    }
    out
}

/// Preview an edit with the same destination as saving. An unchanged
/// relative path in existing Markdown may point at a local file.
pub fn link_preview(address: &str, original: Option<&str>) -> Option<String> {
    let address = address.trim();
    if address.is_empty() { return None; }
    if original == Some(address) { return crate::export::safe_href(address); }
    crate::export::safe_href(&link_target(address))
}

/// The link at `at` given another address.
pub fn set_link(text: &str, at: usize, url: &str) -> Option<String> {
    let (p, old) = link_at(text, at)?;
    // Confirming an unchanged link keeps relative paths and the visible
    // spelling of automatic links such as www.example.org and <me@x.org>.
    if old == url.trim() { return None; }
    let mut out = text.to_string();
    let target = link_target(url);
    if is_bare(&p) {
        // Its words are its address: the new one, bare still where it
        // reads so, else as an autolink, else as words and address.
        let link = if bare_links(&target) == [(0, target.len())] {
            target.clone()
        } else if autolink_end(&format!("<{target}>"), 0).is_some() {
            format!("<{target}>")
        } else {
            format!("[{}]({target})", literal(&target))
        };
        out.replace_range(p.open.0..p.close.1, &link);
        return Some(out);
    }
    if is_autolink(text, &p) {
        // Its words are its address: the new one, as an autolink still
        // where it can be one, else as words and address both.
        let link = format!("<{target}>");
        let link = if autolink_end(&link, 0).is_some() { link } else { format!("[{}]({target})", literal(&target)) };
        out.replace_range(p.open.0..p.close.1, &link);
        return Some(out);
    }
    out.replace_range(destination_range(text, &p), &target);
    Some(out)
}

/// The link at `at` taken off its words.
pub fn unlink(text: &str, at: usize) -> Option<String> {
    let (p, _) = link_at(text, at)?;
    let mut out = text.to_string();
    let label = if is_bare(&p) || is_autolink(text, &p) {
        literal(&plain(&text[p.open.0..p.close.1])).replace("--", r"\--")
    } else {
        text[p.open.1..p.close.0].to_string()
    };
    out.replace_range(p.open.0..p.close.1, &label);
    // Unwrapping a URL can expose another one inside it, for example
    // https://example.org/(www.other.org). Escape both in one pass.
    let end = p.open.0 + label.len();
    let mut escapes = Vec::new();
    for q in pairs(&out).into_iter().filter(is_bare) {
        let start = q.open.0;
        if !(p.open.0..end).contains(&start) { continue; }
        let address = out[start..q.close.0.min(end)].to_ascii_lowercase();
        for (i, mark) in address.match_indices([':', '.', '@']) {
            if mark == "@" || address[i..].starts_with("://") || (mark == "." && address[..i].ends_with("www")) {
                escapes.push(start + i);
            }
        }
    }
    escapes.sort_unstable();
    for at in escapes.into_iter().rev() {
        out.insert(at, '\\');
    }
    Some(out)
}

/// `a..b` made a link to `url`.
pub fn make_link(text: &str, a: usize, b: usize, url: &str) -> Option<(String, usize, usize)> {
    let url = link_target(url);
    edit_range(text, a, b, Kind::Link, |mid| format!("[{}]({url})", unwrap_all(mid, Kind::Link)))
}

/// `s` typed at `at` inside `pre` and `post` — a style switched on (or
/// off, `pre` a closing mark) with nothing selected. Returns the text and
/// the caret, after what was typed.
pub fn insert_styled(text: &str, at: usize, s: &str, pre: &str, post: &str) -> (String, usize) {
    // A style switched off at a run's very end (or start) is the run left:
    // typed just past its closing marks (or before its opening ones), not
    // closed and opened again around nothing.
    let same = |p: &Pair| text[p.close.0..p.close.1] == *pre && text[p.open.0..p.open.1] == *post;
    let ps = pairs(text);
    let past = ps.iter().find(|p| p.close.0 == at && same(p)).map(|p| p.close.1);
    let before = ps.iter().find(|p| p.open.1 == at && same(p)).map(|p| p.open.0);
    if let Some(at) = past.or(before) {
        let out = format!("{}{s}{}", &text[..at], &text[at..]);
        return (out, at + s.len());
    }
    let d = Visible::of(text).drawn(at) + s.len();
    let out = merge(&join(&join(&text[..at], &format!("{pre}{s}{post}")), &text[at..]));
    let caret = Visible::of(&out).at(d);
    (out, caret)
}

/// The marks that would switch `kind` on at `at`, or off when the caret
/// is in a run of it: the run's closing mark and its opening one, typed
/// around what comes next.
pub fn switch_at(text: &str, at: usize, kind: Kind) -> (String, String) {
    let inside = pairs(text)
        .into_iter()
        .filter(|p| p.kind == kind && p.open.1 <= at && at <= p.close.0)
        .max_by_key(|p| p.open.0);
    match inside {
        Some(p) => (text[p.close.0..p.close.1].to_string(), text[p.open.0..p.open.1].to_string()),
        None => (kind.marks().0.to_string(), kind.marks().1.to_string()),
    }
}

// ------------------------------------------------------------ case

/// What a change of case makes of the words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Case {
    /// lowercase
    Lower,
    /// UPPERCASE
    Upper,
    /// Capitalize Each Word: a word's first letter up, the rest down.
    Title,
    /// Sentence case: a sentence's first letter up, the rest down.
    Sentence,
}

impl Case {
    /// After `now`, as Word's Shift+F3 goes: lowercase, UPPERCASE,
    /// Capitalize Each Word, and round again; words of any other mix go
    /// lowercase first.
    pub fn after(now: &str) -> Option<Case> {
        if !now.chars().any(|c| c.is_lowercase() || c.is_uppercase()) {
            return None;
        }
        Some(if now == now.to_lowercase() {
            Case::Upper
        } else if now == now.to_uppercase() {
            Case::Title
        } else {
            Case::Lower
        })
    }
}

/// The letters of `a..b` in `case`: only the words drawn, never a mark or
/// a link's address, which are as written. What begins a word or a
/// sentence is read across the marks, from the line's start, so
/// `**hello** world` capitalizes as the words read. The new text and the
/// range now holding the same words; `None` when nothing changes.
pub fn change_case(text: &str, a: usize, b: usize, case: Case) -> Option<(String, usize, usize)> {
    let st = styles(text);
    let mut out = String::with_capacity(text.len());
    // The two letters drawn before this one, and whether a sentence's end
    // (`.`, `!` or `?`, then a space) has come since the last word.
    let (mut prev, mut prev2): (Option<char>, Option<char>) = (None, None);
    let (mut stop, mut start) = (false, true);
    let mut end = b;
    for (i, ch) in text.char_indices() {
        let drawn = st.get(i).is_some_and(|s| !s.marker && !s.picture && !s.file);
        if !drawn {
            out.push(ch);
            continue;
        }
        // A word starts after anything but a letter, or an apostrophe
        // inside a word ("don't").
        let word_start = !prev.is_some_and(char::is_alphanumeric) && !(matches!(prev, Some('\'' | '\u{2019}')) && prev2.is_some_and(char::is_alphanumeric));
        let first = match case {
            Case::Title => word_start,
            Case::Sentence => start,
            _ => false,
        };
        if (a..b).contains(&i) {
            let up = case == Case::Upper || (first && ch.is_alphanumeric());
            let n = out.len();
            if up { out.extend(ch.to_uppercase()) } else { out.extend(ch.to_lowercase()) }
            // A letter whose other case is longer or shorter (ß, İ).
            end = end + (out.len() - n) - ch.len_utf8();
        } else {
            out.push(ch);
        }
        if ch.is_alphanumeric() {
            start = false;
            stop = false;
        } else if matches!(ch, '.' | '!' | '?') {
            stop = true;
        } else if ch.is_whitespace() && stop {
            start = true;
        } else if !ch.is_whitespace() && !matches!(ch, '"' | '\'' | ')' | '\u{201d}' | '\u{2019}') {
            stop = false;
        }
        (prev2, prev) = (prev, Some(ch));
    }
    (out != text).then_some((out, a, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clearing_styles_preserves_links_literals_and_unselected_words() {
        let text = "**keep [colour](https://example.com) <u>ред</u>**";
        let a = text.find('[').unwrap();
        let (out, a, b) = clear_styles(text, a, text.len()).unwrap();
        assert_eq!(out, "**keep** [colour](https://example.com) ред");
        assert_eq!(plain(&slice(&out, a, b)), "colour ред");
        let code = "`**literal**`";
        let (out, _, _) = clear_styles(code, 0, code.len()).unwrap();
        assert_eq!(plain(&out), "**literal**");
        assert!(styles(&out).iter().all(|s| !s.bold && !s.code));
        assert!(clear_styles("plain", 1, 3).is_none());
    }

    /// Each case on plain words, marks kept as written and read across,
    /// a link's address untouched, and letters whose other case is longer.
    #[test]
    fn a_change_of_case_changes_the_words_and_not_the_marks() {
        let all = |t: &str, c: Case| change_case(t, 0, t.len(), c).map(|r| r.0);
        assert_eq!(all("Hello World", Case::Lower).as_deref(), Some("hello world"));
        assert_eq!(all("Hello World", Case::Upper).as_deref(), Some("HELLO WORLD"));
        assert_eq!(all("hello wORLD, don't 'quote' it", Case::Title).as_deref(), Some("Hello World, Don't 'Quote' It"));
        assert_eq!(all("ONE. two! three? 3.5 four", Case::Sentence).as_deref(), Some("One. Two! Three? 3.5 four"));
        assert_eq!(all("**hello** world", Case::Title).as_deref(), Some("**Hello** World"));
        assert_eq!(all("see [the Docs](https://Ex.com/A) now", Case::Upper).as_deref(), Some("SEE [THE DOCS](https://Ex.com/A) NOW"));
        assert_eq!(all("<mark style=\"color: #c0504d\">Red</mark>", Case::Lower).as_deref(), Some("<mark style=\"color: #c0504d\">red</mark>"));
        assert_eq!(all("already", Case::Lower), None, "nothing to change");
        // Part of a line: what begins a word is read from before it.
        assert_eq!(change_case("one tWO", 1, 7, Case::Title), Some(("one Two".to_string(), 1, 7)));
        // ß goes up as SS; a dotless ı up is a letter a byte shorter, and
        // the range shrinks with it.
        assert_eq!(change_case("straße", 0, 7, Case::Upper), Some(("STRASSE".to_string(), 0, 7)));
        assert_eq!(change_case("ı x", 0, 2, Case::Upper), Some(("I x".to_string(), 0, 1)));
        // Shift+F3's round.
        assert_eq!(Case::after("word"), Some(Case::Upper));
        assert_eq!(Case::after("WORD"), Some(Case::Title));
        assert_eq!(Case::after("Word Two"), Some(Case::Lower));
        assert_eq!(Case::after("3.5 —"), None);
    }

    /// A dropped first letter is written as a tag around the letter and
    /// read back off it, the words as they were — styled, coloured, after
    /// a quote — and a tag anywhere but the start is left alone.
    #[test]
    fn a_dropped_first_letter_is_written_and_read_back() {
        for (words, file) in [
            ("The rest", "<span class=\"initial\">T</span>he rest"),
            ("**Bold** start", "**<span class=\"initial\">B</span>old** start"),
            ("\u{201c}Quoted,\u{201d} she said", "<span class=\"initial\">\u{201c}Q</span>uoted,\u{201d} she said"),
            (
                "<span style=\"color: #C0553F\">T</span>he rest",
                "<span class=\"initial\" style=\"color: #C0553F\">T</span>he rest",
            ),
            (
                "<span style=\"color: #C0553F\">The rest</span>",
                "<span style=\"color: #C0553F\"><span class=\"initial\">T</span>he rest</span>",
            ),
            ("==Lit== up", "==<span class=\"initial\">L</span>it== up"),
            ("Ёлка", "<span class=\"initial\">Ё</span>лка"),
        ] {
            assert_eq!(put_initial(words), file, "{words}");
            assert_eq!(take_initial(file).as_deref(), Some(words), "{file}");
            assert_eq!(plain(file), plain(words), "other apps show the letter plain");
        }
        // Nothing to drop: no letter first, or code.
        for words in ["— a dash", "`code` first", ""] {
            assert_eq!(put_initial(words), words);
        }
        // Not at the start: a tag like any other.
        assert_eq!(take_initial("Some <span class=\"initial\">x</span> here"), None);
        assert_eq!(take_initial("<span class=\"other\">T</span>he"), None);
        // Another app's way of writing it, in single quotes, among others.
        assert_eq!(take_initial("<span class='lead initial'>O</span>nce").as_deref(), Some("Once"));
    }

    /// Found by the property tests: a run of colour inside another
    /// (`<mark>…==…==…</mark>`) had its tags written again first, and the
    /// outer run's were then cut where they no longer were.
    #[test]
    fn a_colour_inside_another_is_taken_off_whole() {
        let text = "e\u{301}<mark>wordé==word==word</mark>";
        let (out, _, _) = tint(text, 0, text.len(), false, HIGHLIGHT).unwrap();
        assert_eq!(plain(&out), plain(text));
    }

    /// Found by the property tests: bold cut where a space follows wrote
    /// its `**` before the space, where it cannot open.
    #[test]
    fn a_cut_keeps_emphasis_off_the_spaces() {
        let text = "x **a *b* c** y";
        let vis = Visible::of(text);
        let (a, b) = (vis.at(0), vis.at(3));
        let (out, _, _) = emphasis(text, a, b, Kind::Bold).unwrap();
        assert_eq!(plain(&out), plain(text), "{out}");
    }

    /// Found by the property tests: a `*` between a mark and a word was
    /// taken to close a pair, so in `~~*b*` it closed the bold around it,
    /// and code put just before one (`` `a `*b* ``) let it do the same.
    #[test]
    fn a_mark_between_a_mark_and_a_word_only_opens() {
        let text = "x **a ~~*b* c~~** y";
        assert_eq!(show(text), "..mmbbmmmBmbbmmmm..");
        let vis = Visible::of(text);
        let (out, _, _) = emphasis(text, vis.at(3), vis.at(7), Kind::Strike).unwrap();
        assert_eq!(out, "x **a *b* c** y");
        let text = "x **a *b* c** y";
        let vis = Visible::of(text);
        // (A space chosen alone is code still, so code can still end
        // just before the `*`.)
        let (out, _, _) = emphasis(text, vis.at(3), vis.at(4), Kind::Code).unwrap();
        assert_eq!(out, "x **a` `*b* c** y");
        assert_eq!(plain(&out), plain(text));
        // With a word, the space at its end stays out of the code.
        let (out, _, _) = emphasis(text, vis.at(2), vis.at(4), Kind::Code).unwrap();
        assert_eq!(out, "x **`a` *b* c** y");
        assert_eq!(plain(&out), plain(text));
    }

    /// A word chosen with the space after it is the word: a second ⌘⇧H
    /// or ⌘E on the same choice takes the style off again.
    #[test]
    fn a_style_given_with_a_space_beside_comes_off_again() {
        let text = "some words here";
        for (a, b) in [(0, 5), (4, 10), (3, 7), (0, 15)] {
            let (once, x, y) = tint(text, a, b, false, HIGHLIGHT).unwrap();
            assert!(once.contains("=="), "{once}");
            let (twice, _, _) = tint(&once, x, y, false, HIGHLIGHT).unwrap();
            assert_eq!(twice, text, "highlight {a}..{b}: {once}");
            let (once, x, y) = emphasis(text, a, b, Kind::Code).unwrap();
            let inner = once.split('`').nth(1).unwrap_or_default();
            assert_eq!(inner, inner.trim(), "no space inside the code: {once}");
            let (twice, _, _) = emphasis(&once, x, y, Kind::Code).unwrap();
            assert_eq!(twice, text, "code {a}..{b}: {once}");
        }
    }

    /// Found by the property tests: a lone `*` took the `**` of a letter
    /// made bold for its pair. By CommonMark's rule of three it cannot.
    #[test]
    fn a_stray_star_is_not_paired_with_new_bold() {
        let (out, _, _) = emphasis("*wordword", 2, 3, Kind::Bold).unwrap();
        assert_eq!(out, "*w**o**rdword");
        assert_eq!(show(&out), "..mmbmm......");
    }

    /// Stars where pairs meet, closing two and opening a third, are one
    /// run to CommonMark, which counts it whole and leaves some showing;
    /// one of the pairs is written with `_` instead.
    #[test]
    fn where_pairs_meet_one_is_written_with_underscores() {
        let text = "word word **bold**";
        let vis = Visible::of(text);
        let (out, _, _) = emphasis(text, vis.at(0), vis.at(11), Kind::Italic).unwrap();
        assert_eq!(out, "_word word **b**_**old**");
        assert_eq!(plain(&out), plain(text));
        assert_eq!(plain("*word word **b*****old**"), "*word word b*old", "stars, as one run");
    }

    /// Found by the property tests: the plain highlighter on words ending
    /// in a space wrote its `==` after the space, where it cannot close.
    #[test]
    fn the_plain_highlighter_stays_off_spaces() {
        let text = "  word ~~gone~~ x";
        let vis = Visible::of(text);
        let (out, ..) = tint(text, vis.at(0), vis.at(7), false, HIGHLIGHT).unwrap();
        assert_eq!(out, "  ==word== ~~gone~~ x");
        // Spaces alone, or a run that starts with one, take a `<mark>`.
        assert_eq!(tint("a  b", 1, 3, false, HIGHLIGHT).unwrap().0, "a<mark>  </mark>b");
        // A highlighted run losing its colour keeps the plain highlighter.
        let text = "<mark style=\"color: red\"> hi</mark>";
        assert_eq!(tint(text, 0, text.len(), true, 0).unwrap().0, "<mark> hi</mark>");
    }

    /// Found by the property tests: code put on words running into a code
    /// span left the two meeting, `` `a``b` ``, which reads as neither.
    #[test]
    fn code_meeting_code_is_joined() {
        let text = "Ünï `code`";
        let vis = Visible::of(text);
        let (out, ..) = emphasis(text, vis.at(0), vis.at(7), Kind::Code).unwrap();
        assert_eq!(out, "`Ünï code`");
    }

    /// Found by the property tests: two runs joined where a stray mark
    /// beside them then read otherwise: `~~**~~~~*a**~~` is left as it is.
    #[test]
    fn joining_keeps_the_words_or_does_not_join() {
        let text = "~~**~~~~*a**~~";
        assert_eq!(merge(text), text);
        assert_eq!(merge("*~~**word~~**"), "*~~**word~~**");
    }

    /// A backslash before a mark makes it a letter, as in CommonMark; one
    /// before anything else is a backslash.
    #[test]
    fn a_backslash_escapes_a_mark() {
        assert_eq!(plain("\\*not it\\* \\[x\\](u) C:\\path \\\\"), "*not it* [x](u) C:\\path \\");
        assert_eq!(show("\\*a*"), "m...", "the other star has no pair");
        assert_eq!(plain("`a\\`"), "a\\", "not in code");
    }

    /// A stray mark a new one would pair with is escaped, and only then:
    /// italic on the `o` of `*wordword` cannot be written otherwise.
    #[test]
    fn a_stray_is_escaped_where_a_new_mark_would_take_it() {
        let (out, ..) = emphasis("*wordword", 2, 3, Kind::Italic).unwrap();
        assert_eq!(out, "\\*w*o*rdword");
        assert_eq!(emphasis("2 * 3 * 4", 0, 1, Kind::Bold).unwrap().0, "**2** * 3 * 4");
        // A backslash of the line's own would escape a mark put after it.
        let (out, ..) = emphasis("a\\ b", 0, 2, Kind::Bold).unwrap();
        assert_eq!(out, "**a\\\\** b");
    }

    /// Where no marks can say it, the line is left as it is: emphasis
    /// cannot open between a letter and a mark (`a**\***b`).
    #[test]
    fn what_no_marks_can_say_is_not_done() {
        assert_eq!(emphasis("a*b", 1, 2, Kind::Bold), None);
        // Punctuation is ASCII's, as CommonMark has it.
        assert_eq!(show("a**\"b\"**c"), ".........");
        assert_eq!(show("**\"b\"** c"), "mmbbbmm..");
    }

    /// Code takes as many backticks as no run in it, and a space inside
    /// each end where it starts or ends with one (CommonMark takes it away).
    #[test]
    fn code_marks_hold_their_backticks() {
        assert_eq!(plain("`` `b ``"), "`b");
        assert_eq!(plain("` a `"), "a");
        assert_eq!(plain("`  `"), "  ", "all spaces stay");
        assert_eq!(emphasis("a`b", 0, 3, Kind::Code).unwrap().0, "``a`b``");
        assert_eq!(emphasis("`b", 0, 2, Kind::Code).unwrap().0, "`` `b ``");
        assert_eq!(join("`a`", "`` `b ``"), "``a`b``");
        // A span cut takes the marks each piece needs.
        let (out, ..) = emphasis("``a`b``", 2, 3, Kind::Bold).unwrap();
        assert_eq!(plain(&out), "a`b", "{out}");
    }

    /// The line with each byte's style as one letter: m marker, b bold,
    /// i italic, s struck, c code, l link, . plain.
    fn show(text: &str) -> String {
        styles(text)
            .iter()
            .map(|s| match s {
                s if s.marker => 'm',
                s if s.code => 'c',
                s if s.link => 'l',
                s if s.bold && s.italic => 'B',
                s if s.bold => 'b',
                s if s.italic => 'i',
                s if s.strike => 's',
                _ => '.',
            })
            .collect()
    }

    #[test]
    fn reads_the_common_cases() {
        assert_eq!(show("a **bold** b"), "..mmbbbbmm..");
        assert_eq!(show("*it*"), "miim");
        assert_eq!(show("_it_ snake_case"), "miim...........");
        assert_eq!(show("~~x~~"), "mmsmm");
        assert_eq!(show("`*no*`"), "mccccm");
        assert_eq!(show("[a](u)"), "mlmmmm");
        assert_eq!(show("***both***"), "mmmBBBBmmm");
        assert_eq!(show("2 * 3 * 4"), ".........");
        assert_eq!(show("**open"), "......");
    }

    #[test]
    fn plain_reads_without_the_marks() {
        assert_eq!(plain("Ship **folders** and [docs](http://x) `now`"), "Ship folders and docs now");
        assert_eq!(plain("2 * 3 = 6"), "2 * 3 = 6");
    }

    #[test]
    fn reads_colour() {
        let st = styles("a ==hi== b");
        assert!(st[4].mark == HIGHLIGHT && st[2].marker && st[6].marker && st[0].mark == 0);
        let t = "<mark style=\"background: #FF5582A6\">x</mark> <span style=\"color: red; background: #fff\">y</span> <mark>z</mark>";
        let runs = tints(t);
        assert_eq!(runs.len(), 3);
        assert_eq!((runs[0].ink, runs[0].mark), (None, Some(0xFF5582A6)));
        assert_eq!((runs[1].ink, runs[1].mark), (Some(0xff0000ff), Some(0xffffffff)));
        assert_eq!(runs[2].mark, Some(HIGHLIGHT));
        assert_eq!(plain(t), "x y z");
        assert_eq!(plain("a == b and c==d"), "a == b and c==d", "no pair, no highlight");
        assert_eq!(plain("`<mark>x</mark>`"), "<mark>x</mark>", "code is code");
        // Nested like HTML: the outer run closes at its own tag.
        let t = "<span style=\"color: red\">a <span style=\"color: blue\">b</span> c</span>";
        assert_eq!(plain(t), "a b c");
        let st = styles(t);
        let at = |w: &str| st[t.find(w).unwrap()].ink;
        assert_eq!((at("a "), at("b<"), at(" c")), (0xff0000ff, 0x0000ffff, 0xff0000ff));
        assert_eq!(parse_color("#abc"), Some(0xaabbccff));
        assert_eq!(css_color(0x1f497dff), "#1F497D");
    }

    #[test]
    fn the_words_and_the_source_map_both_ways() {
        let t = "a **bold** c";
        let v = Visible::of(t);
        assert_eq!(v.text(t), "a bold c");
        assert_eq!(v.drawn(4), 2);
        assert_eq!(v.drawn(8), 6, "the closing marks are where the word ends");
        assert_eq!(v.source(2), 4, "b itself");
        assert_eq!(v.at(6), 8, "after d, inside the bold");
        assert_eq!(v.at(2), 2, "after the space, before the marks");
        assert_eq!(v.at(8), t.len());
        assert_eq!(v.at(0), 0);
        assert_eq!(Visible::of("**b**").at(0), 2, "a line that opens with a mark: inside it");
    }

    #[test]
    fn cutting_keeps_every_pair_whole() {
        let (t, a, b) = cut("**abcd**", 3, 5);
        assert_eq!(t, "**a****bc****d**");
        assert_eq!(&t[a..b], "**bc**");
        // A pair the range holds whole is left alone; one it starts
        // exactly at goes inside it.
        let (t, a, b) = cut("x **ab** y", 2, 8);
        assert_eq!(&t[a..b], "**ab**");
        let (h, tl) = split("a **bold** b", 6);
        assert_eq!((h.as_str(), tl.as_str()), ("a **bo**", "**ld** b"));
        let (h, tl) = split("**bold**", 2);
        assert_eq!((h.as_str(), tl.as_str()), ("", "**bold**"), "nothing bold is left behind");
        assert_eq!(slice("a **bold** [link](u) b", 6, 13), "**ld** [l](u)");
        assert_eq!(merge("~~a~~~~b~~ <mark>x</mark><mark>y</mark>"), "~~ab~~ <mark>xy</mark>");
        // Bold put end to end is joined where it meets; read together,
        // `**a****b**` is one bold run holding four stars, and stays so.
        assert_eq!(join("x **a**", "**b** y"), "x **ab** y");
        assert_eq!(merge("**a****b**"), "**a****b**");
    }

    #[test]
    fn deleting_takes_words_and_keeps_marks_whole() {
        // Backspace after the last letter of a bold word.
        let (t, c) = delete("a **b** c", 4, 5);
        assert_eq!((t.as_str(), c), ("a  c", 2));
        let (t, c) = delete("**ab** c", 3, 4);
        assert_eq!((t.as_str(), c), ("**a** c", 3));
        // Across a style's edge: what is left of each stays styled.
        let (t, _) = delete("**ab**cd", 3, 7);
        assert_eq!(t, "**a**d");
        // Only marks in the range: nothing to take.
        assert_eq!(delete("a**b**", 1, 3).0, "a**b**");
    }

    #[test]
    fn emphasis_goes_on_and_off_by_the_words() {
        let (t, a, b) = emphasis("make bold", 5, 9, Kind::Bold).unwrap();
        assert_eq!((t.as_str(), &t[a..b]), ("make **bold**", "bold"));
        let (t, a, b) = emphasis(&t, a, b, Kind::Bold).unwrap();
        assert_eq!((t.as_str(), &t[a..b]), ("make bold", "bold"));
        // Part of a bold run: that part only, the rest stays bold.
        let (t, ..) = emphasis("**abcd**", 3, 5, Kind::Bold).unwrap();
        assert_eq!(t, "**a**bc**d**");
        // Italic inside bold sits inside its marks.
        let (t, ..) = emphasis("**abcd**", 3, 5, Kind::Italic).unwrap();
        assert_eq!(t, "**a*bc*d**");
        // Some of it bold: all of it bold, one run.
        let (t, ..) = emphasis("x **y** z", 0, 9, Kind::Bold).unwrap();
        assert_eq!(t, "**x y z**");
        // A selection that runs over hidden marks is held to the words.
        let (t, ..) = emphasis("**ab** cd", 0, 6, Kind::Italic).unwrap();
        assert_eq!(t, "***ab*** cd");
        // Spaces at its ends stay out, so the marks close.
        let (t, ..) = emphasis("a bc d", 1, 5, Kind::Strike).unwrap();
        assert_eq!(t, "a ~~bc~~ d");
        // Inside code, a style goes around the code, never into it.
        let (t, ..) = emphasis("x `code` y", 3, 7, Kind::Bold).unwrap();
        assert_eq!(t, "x **`code`** y");
        let (t, ..) = tint("`code`", 1, 5, true, 0xff0000ff).unwrap();
        assert_eq!(t, "<span style=\"color: #FF0000\">`code`</span>");
    }

    #[test]
    fn colours_combine_in_one_tag_and_come_off() {
        let red = 0xff0000ff;
        let (t, a, b) = tint("make red", 5, 8, true, red).unwrap();
        assert_eq!(t, "make <span style=\"color: #FF0000\">red</span>");
        assert_eq!(&t[a..b], "red");
        // A highlighter on the same words joins the colour in its tag.
        let (t, ..) = tint(&t, a, b, false, 0xffff00ff).unwrap();
        assert_eq!(t, "make <span style=\"color: #FF0000; background: #FFFF00\">red</span>");
        // Selected by the words alone (the caret lands past the tag's
        // close), the same.
        let (t2, ..) = tint(&t, 5, t.len(), false, 0).unwrap();
        assert_eq!(t2, "make <span style=\"color: #FF0000\">red</span>", "the highlighter off");
        let (t3, ..) = tint(&t2, 0, t2.len(), true, red).unwrap();
        assert_eq!(t3, "<span style=\"color: #FF0000\">make red</span>", "all of it red, one run");
        let (t4, ..) = tint(&t3, 0, t3.len(), true, red).unwrap();
        assert_eq!(t4, "make red", "the same colour again takes it off");
        // The plain highlighter is Obsidian's `==`; a colour, a <mark>.
        let (t, a, b) = tint("hi", 0, 2, false, HIGHLIGHT).unwrap();
        assert_eq!(t, "==hi==");
        let (t, ..) = tint(&t, a, b, false, 0xc0504dff).unwrap();
        assert_eq!(t, "<mark style=\"background: #C0504D\">hi</mark>");
        // Part of a run: that part recoloured, the rest as it was.
        let (t, ..) = tint("<span style=\"color: red\">abc</span>", 26, 27, true, 0x0000ffff).unwrap();
        assert_eq!(
            t,
            "<span style=\"color: red\">a</span><span style=\"color: #0000FF\">b</span><span style=\"color: red\">c</span>"
        );
    }

    /// A link with no words is none: its marks shown as written, so no
    /// stretch of hidden marks holds the caret where nothing can be seen.
    #[test]
    fn a_link_without_words_is_its_marks() {
        let t = "![](../attachments/coast.jpg)";
        assert_eq!(link_at(t, 3), None);
        assert_eq!(Visible::of(t).text(t), t);
        let t = "a [](u) b";
        assert_eq!(Visible::of(t).text(t), t);
    }

    /// An address holds brackets in pairs, as CommonMark reads it: the
    /// link ends at the `)` that closes its `(`, no stray one shown; a `(`
    /// that nothing closes makes no link. Given an address, a link keeps
    /// its pairs and writes a lone bracket so it can't end the link early.
    #[test]
    fn an_address_holds_brackets_in_pairs() {
        let t = "[x](javascript:alert(1)) after";
        assert_eq!(Visible::of(t).text(t), "x after");
        assert_eq!(link_at(t, 1).map(|l| l.1).as_deref(), Some("javascript:alert(1)"));
        let t = "(see [Mercury](https://en.wikipedia.org/wiki/Mercury_(planet)).)";
        assert_eq!(Visible::of(t).text(t), "(see Mercury.)");
        let t = "[x](a(b) and [y](c)";
        assert_eq!(Visible::of(t).text(t), "[x](a(b) and y", "no link for the open one");
        let t = "[go](u)";
        assert_eq!(set_link(t, 1, "https://x.org/a_(b)").unwrap(), "[go](https://x.org/a_(b))");
        assert_eq!(set_link(t, 1, "https://x.org/a)b(").unwrap(), "[go](https://x.org/a%29b%28)");
        let (t, ..) = make_link("go here", 3, 7, "x.org/(a)").unwrap();
        assert_eq!(t, "go [here](https://x.org/(a))");
        assert_eq!(link_at(&t, 5).map(|l| l.1).as_deref(), Some("https://x.org/(a)"));
    }

    #[test]
    fn editing_the_address_keeps_a_markdown_title() {
        for (link, address) in [
            (r#"[Docs](https://example.org "A title")"#, "https://example.org"),
            ("[Docs]( <https://example.org/a b> 'A title' )", "https://example.org/a b"),
            ("[Docs](https://example.org (A title))", "https://example.org"),
            ("[Report](attachments/My report.pdf)", "attachments/My report.pdf"),
            (r#"[Report](attachments/a.pdf "Use :)")"#, "attachments/a.pdf"),
            (r#"[Report](attachments/My report.pdf "v2")"#, "attachments/My report.pdf"),
            ("[Report](attachments/Plan (final).pdf (May))", "attachments/Plan (final).pdf"),
        ] {
            assert_eq!(link_at(link, 2).unwrap().1, address);
            if address.starts_with("attachments/") {
                assert_eq!(file_line(link).unwrap()[0].target, address);
            }
            assert_eq!(set_link(link, 2, "https://new.org").unwrap(), link.replace(address, "https://new.org"));
        }
    }

    #[test]
    fn removing_a_link_does_not_link_its_words_again() {
        for text in [
            "[https://example.com](https://example.com)",
            "<https://example.com>", "<me@x.com>", "first.last@x.com",
            "https://example.org/a*b*c", "<https://example.org/a*b*c>",
            "<https://example.org/hello--world>",
            r"<https://example.org/a\*>", "<https://example.org/path/(www.another.com)>",
            "[www.example.com](#top) and [stay](#here)",
        ] {
            let removed = unlink(text, 2).unwrap();
            assert_eq!(plain(&removed), plain(text));
            assert_eq!(Visible::page(&removed).text(&removed), Visible::page(text).text(text));
            assert!(!pairs(&removed).iter().any(is_bare), "{removed}");
            if text.contains("stay") {
                assert_eq!(link_at(&removed, removed.find("stay").unwrap()).unwrap().1, "#here");
            }
        }
    }

    #[test]
    fn links_are_edited_by_their_words() {
        let t = "see [docs](http://a) now";
        let at = t.find("docs").unwrap() + 2;
        assert_eq!(link_at(t, at).map(|l| l.1), Some("http://a".into()));
        assert_eq!(set_link(t, at, "http://b c").unwrap(), "see [docs](http://b%20c) now");
        assert_eq!(unlink(t, at).unwrap(), "see docs now");
        let (t, a, b) = make_link("go here", 3, 7, "http://x").unwrap();
        assert_eq!((t.as_str(), &t[a..b]), ("go [here](http://x)", "here"));
    }

    #[test]
    fn an_address_without_a_scheme_is_given_one() {
        assert_eq!(with_scheme(" example.com/a "), "https://example.com/a");
        assert_eq!(with_scheme("www.x.test"), "https://www.x.test");
        assert_eq!(with_scheme("localhost:8080/a"), "https://localhost:8080/a");
        assert_eq!(with_scheme("me@x.test"), "mailto:me@x.test");
        // A scheme of its own, or a path, is kept.
        for kept in ["http://x", "HTTPS://x", "mailto:me@x.test", "ftp://x", "/a/b", "./a.md", "attachments/plan.pdf", "#top", ""] {
            assert_eq!(with_scheme(kept), kept);
        }
        let (t, _, _) = make_link("go here", 3, 7, "x.test").unwrap();
        assert_eq!(t, "go [here](https://x.test)");
        assert_eq!(set_link(&t, 5, "y.test").unwrap(), "go [here](https://y.test)");
    }

    #[test]
    fn a_style_switched_on_with_nothing_selected_wraps_what_is_typed() {
        assert_eq!(switch_at("ab", 1, Kind::Bold), ("**".into(), "**".into()));
        let (t, c) = insert_styled("ab", 1, "X", "**", "**");
        assert_eq!((t.as_str(), c), ("a**X**b", 4));
        // Inside bold, off: the run closed and opened around it.
        let (pre, post) = switch_at("**abcd**", 4, Kind::Bold);
        let (t, _) = insert_styled("**abcd**", 4, "X", &pre, &post);
        assert_eq!(t, "**ab**X**cd**");
        // Off at the end of a run: typed past its marks.
        let (pre, post) = switch_at("**ab** c", 4, Kind::Bold);
        assert_eq!(insert_styled("**ab** c", 4, "X", &pre, &post), ("**ab**X c".to_string(), 7));
        // Right after a bold run, on: it joins the run.
        let (t, _) = insert_styled("**ab** c", 6, "X", "**", "**");
        assert_eq!(t, "**abX** c");
    }

    /// A long line built to make a reader rescan it — tags nested deep,
    /// tags never closed, backtick runs that close nothing, openers a
    /// closer has to look past — is read in one pass, not one per mark:
    /// 60 KB well inside the time allowed, where nested tags once took
    /// seconds at 12 KB (and would take minutes here). The allowance is
    /// wide so a busy machine running other tests doesn't fail it.
    #[test]
    fn a_long_pathological_line_is_read_quickly() {
        let n = 60_000;
        let lines = [
            format!("{}a{}", "<mark>".repeat(n / 14), "</mark>".repeat(n / 14)),
            format!("{}a{}", "<span style=\"color: red\">".repeat(n / 34), "</span>".repeat(n / 34)),
            "<mark ".repeat(n / 6) + ">",
            "<mark".repeat(n / 5),
            format!("{}`>`", "<mark ".repeat(n / 6)),
            (1..600).map(|k| "`".repeat(k) + " ").collect::<String>(),
            "` ".repeat(n / 2),
            "_a ".repeat(n / 6) + &"a* ".repeat(n / 6),
            "*a ".repeat(n / 6) + &"a_ ".repeat(n / 6),
            " **a".repeat(n / 8) + &"a*b".repeat(n / 6),
            "[".repeat(n / 2) + &"](".repeat(n / 4),
            "== a".repeat(n / 4),
            "**a ".repeat(n / 4),
            "~~a ".repeat(n / 4),
        ];
        for line in &lines {
            // An unoptimised build, the whole way a note's line goes: read,
            // drawn, made a note, written and its marks joined.
            let t0 = std::time::Instant::now();
            let _ = (read(line), Visible::of(line), merge(line));
            let (_, d) = crate::doc::from_markdown(line);
            let _ = crate::doc::to_markdown(None, &d);
            let took = t0.elapsed();
            assert!(took.as_millis() < 3000, "{took:?} for {}…", &line[..40]);
        }
    }

    /// The finding: `<https://…>` showed as written. A CommonMark
    /// autolink to the web or a mail is a link, its address its words,
    /// edited and opened as any link is; any other scheme stays as written.
    #[test]
    fn an_autolink_is_a_link_when_a_page_may_follow_it() {
        let t = "see <https://example.com/a_b_c> or <mailto:me@example.com>.";
        let v = Visible::of(t);
        assert_eq!(v.text(t), "see https://example.com/a_b_c or mailto:me@example.com.");
        assert!(styles(t)[6].link && !styles(t)[6].italic, "its words a link, no `_` read as marks");
        assert_eq!(link_at(t, 10).map(|l| l.1).as_deref(), Some("https://example.com/a_b_c"));
        assert_eq!(link_at(t, 40).map(|l| l.1).as_deref(), Some("mailto:me@example.com"));
        for not in ["<javascript:alert(1)>", "<file:///etc/passwd>", "<https://a b>", "<notalink>", "<x:y>", "<mark>a</mark>"] {
            assert!(!styles(not).iter().any(|s| s.link), "{not}");
        }
        // Given another address: an autolink to it, its words the new
        // address; one that can't be, words and address both. Taken off:
        // the address as words.
        assert_eq!(set_link(t, 10, "example.org").unwrap(), "see <https://example.org> or <mailto:me@example.com>.");
        assert_eq!(set_link("<https://a.com>", 3, "#top").unwrap(), "[#top](#top)");
        assert_eq!(unlink("<https://a.com>", 3).unwrap(), r"https\://a.com");
        // A letter taken out of its words is taken out of its address.
        assert_eq!(delete("<https://ab.com>", 10, 11).0, "<https://a.com>");
    }

    /// The finding: `<me@x.com>` showed as written. A mail's address
    /// alone, as CommonMark has it, is a link too: its words the address,
    /// opening `mailto:` it. Only a plain address: one with a mail's
    /// fields, a path or no host stays as written.
    #[test]
    fn a_mail_address_in_brackets_is_a_link_to_it() {
        let t = "write to <me.too+notes@mail-1.example.com> today";
        assert_eq!(Visible::of(t).text(t), "write to me.too+notes@mail-1.example.com today");
        assert!(styles(t)[12].link);
        assert_eq!(link_at(t, 12).map(|l| l.1).as_deref(), Some("mailto:me.too+notes@mail-1.example.com"));
        assert_eq!(link_at("<a_b@x>", 2).map(|l| l.1).as_deref(), Some("mailto:a_b@x"), "no `_` read as a mark");
        for not in ["<me@>", "<@x.com>", "<me@x..com>", "<me@-x.com>", "<me@x.com?attach=/etc/passwd>", "<me%40x@y.com>", "<a/b@x.com>", "<me @x.com>", "<me@x.com", "<me@x\u{202E}.com>"] {
            assert!(!styles(not).iter().any(|s| s.link), "{not}");
        }
        // Given another address, it's an autolink to that.
        assert_eq!(set_link(t, 12, "you@example.org").unwrap(), "write to <mailto:you@example.org> today");
        assert_eq!(unlink("<me@x.com>", 3).unwrap(), r"me\@x.com");
    }

    /// The finding: words with a bidi control in, selected and given an
    /// address, silently made no link: drawn without the control as a
    /// link's words are, they didn't read as the same words. They are a
    /// link now, the control kept in the file.
    #[test]
    fn words_with_a_bidi_control_in_are_made_a_link() {
        let t = "see abc\u{202E}txt here";
        let (a, b) = (4, 4 + "abc\u{202E}txt".len());
        let (out, x, y) = make_link(t, a, b, "https://example.com").expect("made");
        assert_eq!(out, "see [abc\u{202E}txt](https://example.com) here");
        assert_eq!(Visible::of(&out).text(&out), "see abctxt here");
        assert_eq!(&out[x..y], "abc\u{202E}txt");
        // Bold the same as ever: the control drawn, and kept.
        let (out, ..) = emphasis(t, a, b, Kind::Bold).expect("bold");
        assert_eq!(out, "see **abc\u{202E}txt** here");
    }

    /// The finding: `[abc\u{202E}txt.exe](…) end.` read `abc.dne exe.txt`.
    /// A link's words are drawn without bidi controls — the file keeps
    /// them — and an address is shown without them.
    #[test]
    fn a_links_words_are_drawn_without_bidi_controls() {
        let t = "Bidi [abc\u{202E}txt.exe](https://example.com/y) end.";
        let v = Visible::of(t);
        assert_eq!(v.text(t), "Bidi abctxt.exe end.");
        assert_eq!(plain(t), "Bidi abctxt.exe end.");
        assert!(styles(t)[6].link);
        for c in ['\u{202A}', '\u{202B}', '\u{202C}', '\u{202D}', '\u{202E}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}'] {
            let t = format!("[a{c}b](x)");
            assert_eq!(Visible::of(&t).text(&t), "ab", "{c:?}");
        }
        assert_eq!(without_bidi("https://x\u{202E}.com\u{2066}"), "https://x.com");
        // Elsewhere the words are as written.
        let t = "plain \u{202B}words";
        assert_eq!(Visible::of(t).text(t), t);
    }

    /// Each byte as underline sees it: `m` a mark, `u` underlined words,
    /// `.` the rest.
    fn under(text: &str) -> String {
        styles(text).iter().map(|s| if s.marker { 'm' } else if s.underline { 'u' } else { '.' }).collect()
    }

    /// Underline is HTML's `<u>` (Markdown has none), read wherever it
    /// pairs, inside or around the other styles, and `<ins>` as another
    /// app writes it; an unclosed tag, or one in code, is words.
    #[test]
    fn underline_is_read_from_its_tags() {
        assert_eq!(under("a <u>b</u> c"), "..mmmummmm..");
        assert_eq!(under("<ins>x</ins>"), "mmmmmummmmmm");
        assert_eq!(under("<u>a <u>b</u> c</u>!"), "mmmuummmummmmuummmm.");
        // With the other styles, either way round.
        for (text, word) in [
            ("**<u>w</u>**", 5),
            ("<u>**w**</u>", 5),
            ("*<u>w</u>*", 4),
            ("<u>*w*</u>", 4),
            ("~~<u>w</u>~~", 5),
            ("<u>~~w~~</u>", 5),
            ("==<u>w</u>==", 5),
            ("<u>==w==</u>", 5),
            ("<span style=\"color: #C0553F\"><u>w</u></span>", 32),
            ("<u><span style=\"color: #C0553F\">w</span></u>", 32),
            ("<mark style=\"background: #A3D9FF\"><u>w</u></mark>", 37),
            ("[<u>w</u>](http://x)", 4),
            ("<u>[w](http://x)</u>", 4),
        ] {
            let s = styles(text)[word];
            assert!(!s.marker && s.underline, "{text}: {s:?}");
            assert_eq!(plain(text), "w", "{text}");
            let other = s.bold || s.italic || s.strike || s.mark != 0 || s.ink != 0 || s.link;
            assert!(other, "{text}: the other style too");
        }
        // Over a line break inside a paragraph.
        assert_eq!(under("a <u>b\nc</u> d"), "..mmmuuummmm..");
        // Not a pair: words, as written.
        for text in ["a <u>b", "a</u> b", "<ul>x</u>", "<uu>x</uu>", "`<u>x</u>`", "\\<u>x</u>"] {
            assert!(styles(text).iter().all(|s| !s.underline), "{text}");
        }
        assert_eq!(plain("a <u>b"), "a <u>b");
        assert_eq!(plain("`<u>x</u>`"), "<u>x</u>");
        // With attributes, as an app might write it.
        assert_eq!(plain("<u class=\"x\">w</u>"), "w");
    }

    /// Words underlined by the selection, whole or in part, across other
    /// styles, and the same again taking it off; `<ins>` is left as it was
    /// written, and taken off as `<u>` is.
    #[test]
    fn underline_goes_on_and_off_the_selection() {
        let on = |t: &str, a: usize, b: usize| {
            let v = Visible::of(t);
            emphasis(t, v.at(a), v.source(b - 1) + 1, Kind::Underline).map(|r| r.0)
        };
        assert_eq!(on("make this loud", 10, 14).unwrap(), "make this <u>loud</u>");
        assert_eq!(on("make this <u>loud</u>", 10, 14).unwrap(), "make this loud");
        // Part of a run: the rest stays underlined.
        assert_eq!(on("<u>loud words</u>", 0, 4).unwrap(), "loud<u> words</u>");
        assert_eq!(on("<u>loud words</u>", 5, 10).unwrap(), "<u>loud </u>words");
        // Part underlined already: all of it on.
        assert_eq!(on("one <u>two</u> three", 0, 13).unwrap(), "<u>one two three</u>");
        // Across styles: nested in them, each kept.
        let out = on("plain **bold** *it*", 0, 14).unwrap();
        assert_eq!(plain(&out), "plain bold it");
        assert!(styles(&out).iter().zip(out.bytes()).filter(|(s, c)| !s.marker && *c != b' ').all(|(s, _)| s.underline), "{out}");
        assert_eq!(out, "<u>plain **bold** *it*</u>");
        assert_eq!(on(&out, 0, 14).unwrap(), "plain **bold** *it*");
        // Inside a bold run: nested in it.
        assert_eq!(on("**all of it**", 4, 6).unwrap(), "**all <u>of</u> it**");
        // A link's words, and a coloured run's.
        assert_eq!(on("see [docs](http://a)", 4, 8).unwrap(), "see [<u>docs</u>](http://a)");
        assert_eq!(on("<span style=\"color: #C0553F\">red</span>", 0, 3).unwrap(), "<span style=\"color: #C0553F\"><u>red</u></span>");
        // Bold on underlined words, and over part of them.
        let t = "<u>under</u>";
        let v = Visible::of(t);
        assert_eq!(emphasis(t, v.at(0), v.at(5), Kind::Bold).unwrap().0, "<u>**under**</u>");
        assert_eq!(emphasis(t, v.at(0), v.at(2), Kind::Bold).unwrap().0, "<u>**un**der</u>");
        // Another app's `<ins>`: kept, and taken off.
        assert_eq!(on("<ins>kept</ins> new", 5, 8).unwrap(), "<ins>kept</ins> <u>new</u>");
        assert_eq!(on("<ins>kept</ins>", 0, 4).unwrap(), "kept");
        assert_eq!(on("<ins>kept words</ins>", 0, 4).unwrap(), "kept<ins> words</ins>");
        // Spaces chosen at the ends stay outside, as with the others.
        assert_eq!(emphasis("a word ", 2, 7, Kind::Underline).unwrap().0, "a <u>word</u> ");
    }

    /// Underline switched on with nothing selected is typed inside its
    /// tags; inside a run, off for what is typed.
    #[test]
    fn underline_switches_for_what_is_typed() {
        assert_eq!(switch_at("plain", 5, Kind::Underline), ("<u>".into(), "</u>".into()));
        let t = "<u>under</u>";
        assert_eq!(switch_at(t, 8, Kind::Underline), ("</u>".into(), "<u>".into()));
        assert_eq!(insert_styled("plain", 5, "x", "<u>", "</u>"), ("plain<u>x</u>".into(), 9));
        // At the run's end, off: past its closing tag.
        assert_eq!(insert_styled(t, 8, "x", "</u>", "<u>").0, "<u>under</u>x");
        // Typed next to a run of it: joined to it.
        assert_eq!(insert_styled("<u>a</u>b", 8, "c", "<u>", "</u>").0, "<u>ac</u>b");
    }

    /// A line cut, joined and split keeps underline's tags whole.
    #[test]
    fn underline_survives_cuts_and_joins() {
        assert_eq!(split("<u>one two</u>", 6), ("<u>one</u>".into(), "<u> two</u>".into()));
        assert_eq!(join("<u>one</u>", "<u> two</u>"), "<u>one two</u>");
        assert_eq!(slice("x <u>one two</u>", 5, 8), "<u>one</u>");
        let (out, _) = delete("<u>one</u> mid <u>two</u>", 10, 18);
        assert_eq!(out, "<u>onetwo</u>");
        assert_eq!(merge("<u>a</u><u>b</u>"), "<u>ab</u>");
    }

    #[test]
    fn terminal_spaces_are_words() {
        let text = "**stay**  ";
        let visible = Visible::page(text);
        assert_eq!(visible.text(text), "stay  ", "the emphasis marks stay hidden");
        assert_eq!(visible.drawn(10), 6);
        assert_eq!(visible.source(5), 9);
        assert_eq!(visible.at(6), 10);
    }

    /// Markdown's hard line break — two spaces or more, or a backslash,
    /// at the end of a line that goes on — is marks, hidden; in code, or
    /// a backslash escaped, or a line of nothing else, it is what it says.
    #[test]
    fn a_hard_line_break_is_marks() {
        let words = |t: &str| Visible::of(t).text(t);
        assert_eq!(words("stay  \napart"), "stay\napart");
        assert_eq!(words("stay     \napart"), "stay\napart");
        assert_eq!(words("stay\\\napart"), "stay\napart");
        assert_eq!(words("**stay**  \napart"), "stay\napart");
        assert_eq!(words("stay \napart"), "stay \napart", "one space is a space");
        assert_eq!(words("stay\\\\\napart"), "stay\\\napart", "an escaped backslash");
        assert_eq!(words("`a  \nb`  \nc"), "a  \nb\nc", "in code");
        assert_eq!(words("a\n\\\nb"), "a\n\\\nb", "a line of one backslash");
        assert_eq!(words("a\n   \nb"), "a\n   \nb", "a line of spaces");
        assert_eq!(words("ends  "), "ends  ", "without a newline, spaces are words");
        assert_eq!(words("ends\\"), "ends\\", "a backslash at the end is one");
        assert_eq!(breaks("one  \ntwo\\\nthree  "), [(3, 5), (9, 10)]);
        assert_eq!(lines("one  \ntwo\\\nthree  "), ["one", "two", "three  "]);
        assert_eq!(lines("soft\n`a  \nb`  \n\\\\\né\\\n"), ["soft", "`a  ", "b`", "\\\\", "é", ""]);
        assert!(breaks("<a  \nid=\"here\"></a>").is_empty());
        // The break is a pair: its marks open it, its `\n` its word.
        let p: Vec<Pair> = pairs("a  \nb").into_iter().filter(|p| p.kind == Kind::Break).collect();
        assert_eq!(p, [Pair { kind: Kind::Break, open: (1, 3), close: (4, 4) }]);
        // Taken out with the `\n`; cut at it, left where they are.
        assert_eq!(delete("a  \nb", 3, 4).0, "ab");
        assert_eq!(split("a  \nb", 1), ("a".to_string(), "  \nb".to_string()));
        assert_eq!(split("a  \nb", 3), ("a  ".to_string(), "\nb".to_string()));
        // Bold across it: one pair round both lines.
        assert_eq!(emphasis("a  \nb", 0, 5, Kind::Bold).map(|r| r.0), Some("**a  \nb**".to_string()));
    }

    /// GFM's extended autolinks: a bare `https://…`, `www.…` or mail
    /// address is a link, its words its address, no mark hidden, the file
    /// as it was. Where one ends follows GitHub's rules.
    #[test]
    fn a_bare_address_is_a_link() {
        let linked = |t: &str| -> Vec<(String, String)> {
            pairs(t)
                .into_iter()
                .filter(|p| p.kind == Kind::Link)
                .map(|p| (t[p.open.1..p.close.0].to_string(), link_at(t, p.open.1).unwrap().1))
                .collect()
        };
        let one = |t: &str, words: &str, href: &str| assert_eq!(linked(t), [(words.to_string(), href.to_string())], "{t}");
        one("see https://x.y/a", "https://x.y/a", "https://x.y/a");
        one("(https://x.y/a)", "https://x.y/a", "https://x.y/a");
        one("https://x.y/a_(b)", "https://x.y/a_(b)", "https://x.y/a_(b)");
        one("go to https://x.y.", "https://x.y", "https://x.y");
        one("https://x.y/?q=1, then", "https://x.y/?q=1", "https://x.y/?q=1");
        one("is it https://x.y/a?", "https://x.y/a", "https://x.y/a");
        one("\"https://x.y/a\"", "https://x.y/a", "https://x.y/a");
        one("'www.x.y'", "www.x.y", "https://www.x.y");
        one("https://x.y/a&amp;", "https://x.y/a", "https://x.y/a");
        one("смотри https://пример.рф/путь, потом", "https://пример.рф/путь", "https://пример.рф/путь");
        one("на www.пример.рф!", "www.пример.рф", "https://www.пример.рф");
        one("write me@x.example.", "me@x.example", "mailto:me@x.example");
        one("mailto:me@x.y", "mailto:me@x.y", "mailto:me@x.y");
        one("*https://x.y*", "https://x.y", "https://x.y");
        one("https://x.y:8080/a#b", "https://x.y:8080/a#b", "https://x.y:8080/a#b");
        // Not links: no domain, inside a word, in code, in a link's words,
        // an autolink already, an underscore near the end of the domain.
        for none in ["http://localhost/a", "xhttps://x.y", "`https://x.y`", "www. later", "https://a.b_c.d", "me@x", "кme@x.y", "a/me@x.y", "me@-x.y"] {
            assert_eq!(linked(none), [], "{none}");
        }
        assert_eq!(linked("[https://x.y](https://z.w)"), [("https://x.y".to_string(), "https://z.w".to_string())]);
        assert_eq!(linked("<https://x.y>"), [("https://x.y".to_string(), "https://x.y".to_string())]);
        // No mark hidden: the words are all of it; nothing in the URL is
        // emphasis.
        let t = "at https://x.y/a_b_c.";
        assert_eq!(Visible::of(t).text(t), t);
        assert!(styles(t).iter().all(|s| !s.italic));
        // Unlinked: a backslash keeps it words, the letters drawn the same.
        let u = unlink(t, 6).unwrap();
        assert_eq!(linked(&u), []);
        assert_eq!(Visible::of(&u).text(&u), t);
        // Given another address: it, bare.
        assert_eq!(set_link("a https://x.y b", 4, "https://z.w").as_deref(), Some("a https://z.w b"));
    }

    /// Styling all of a bare address and no more ends. Its pair has no
    /// marks, so stepping inside it to wrap the words went nowhere, for
    /// ever: the property tests found it on `http://e.c` chosen whole.
    #[test]
    fn styling_all_of_a_bare_address_ends() {
        let t = "http://e.c";
        for kind in [Kind::Bold, Kind::Italic, Kind::Strike, Kind::Code, Kind::Underline] {
            let (out, _, _) = emphasis(t, 0, t.len(), kind).unwrap();
            assert_eq!(plain(&out), t, "{kind:?}");
        }
        assert_eq!(emphasis(t, 0, t.len(), Kind::Bold).unwrap().0, "**http://e.c**");
        assert_eq!(emphasis("a https://x.y b", 2, 13, Kind::Italic).unwrap().0, "a *https://x.y* b");
        for ink in [true, false] {
            for color in [HIGHLIGHT, crate::compare::ADDED, crate::compare::REMOVED, 0] {
                let _ = tint(t, 0, t.len(), ink, color);
            }
        }
        assert_eq!(tint(t, 0, t.len(), false, HIGHLIGHT).unwrap().0, "==http://e.c==");
        // As the property test found it, among stray marks.
        let t = "](https://example.com)|ё<u>!<mark>!</u>>  <mark style=\"background: #D8EAC0CC\"></u>Ünï<span style=\"color: #C0553F; background: #F8EBA6CC\">";
        assert!(emphasis(t, 2, 25, Kind::Italic).is_some());
    }

    /// The words of `t` as the page draws them.
    fn drawn(t: &str) -> String {
        Visible::page(t).text(t)
    }

    /// Two dashes among the words are drawn as an em dash; the text keeps
    /// them, and an edit reads them as two ([`Visible::of`]).
    #[test]
    fn two_dashes_are_drawn_as_an_em_dash() {
        assert_eq!(dashes("a -- b"), [(2, 4)]);
        assert_eq!(drawn("a -- b"), "a — b");
        assert_eq!(drawn("word--word and--"), "word—word and—");
        assert_eq!(drawn("--"), "—");
        assert_eq!(Visible::of("a -- b").text("a -- b"), "a -- b", "read for an edit, two dashes");
        assert_eq!(plain("a -- b"), "a -- b", "the words as a preview has them");
        // Styled, the dash wears the style of its words.
        assert_eq!(drawn("**a -- b**"), "a — b");
        assert_eq!(drawn("*--*"), "—");
        assert_eq!(drawn("[a -- b](https://x.y)"), "a — b", "a link's words");
        assert_eq!(drawn("<u>a -- b</u> ==c--d=="), "a — b c—d");
    }

    /// Never in code, an address, a mark or HTML shown as written.
    #[test]
    fn no_dash_in_code_links_or_tags() {
        for t in [
            "`a -- b`",
            "``x--y``",
            "[x](https://a--b.example/c--d)",
            "<https://a--b.example>",
            "see https://a--b.example/x--y here",
            "me--you@mail.example",
            "<div class=\"a--b\">",
            "<!-- a -- b -->",
            "</x--y>",
        ] {
            assert_eq!(dashes(t), [], "{t}");
        }
        assert_eq!(drawn("[x](https://a--b.example) -- `c--d`"), "x — c--d");
        assert_eq!(drawn("<mark style=\"background: #F8EBA6CC\">a -- b</mark>"), "a — b", "inside the tag's words, not its marks");
        assert_eq!(drawn("<!-- x --> y -- z"), "<!-- x --> y — z", "after a comment");
        assert_eq!(drawn("a < b -- c > d"), "a < b — c > d", "not a tag");
    }

    /// A run of three or more dashes, an arrow and an escaped dash are
    /// kept as written.
    #[test]
    fn runs_arrows_and_escapes_keep_their_dashes() {
        for t in ["a --- b", "a ---- b", "x---", "a --> b", "a <-- b", "<-->", "a \\-- b", "a -\\- b", "a \\-\\- b", "a \\--- b"] {
            assert_eq!(dashes(t), [], "{t}");
        }
        assert_eq!(drawn("a \\-- b"), "a -- b", "the backslash hidden, both dashes shown");
        assert_eq!(drawn("a -\\- b"), "a -- b");
        assert_eq!(drawn("a \\\\-- b"), "a \\— b", "an escaped backslash escapes no dash");
        assert_eq!(drawn("- -- -"), "- — -", "runs apart");
        assert_eq!(drawn("a--b---c--d"), "a—b---c—d");
    }

    /// The dash is one letter for its two bytes: the words map past it
    /// whole, never between its dashes.
    #[test]
    fn a_dash_is_one_letter_to_the_caret() {
        let t = "a -- b";
        let v = Visible::page(t);
        let em = EM_DASH.len();
        assert_eq!(v.drawn_len(), 2 + em + 2);
        assert_eq!((v.drawn(2), v.drawn(4), v.drawn(5)), (2, 2 + em, 3 + em));
        assert_eq!(v.drawn(3), 2 + em, "between the dashes is past the dash");
        assert_eq!((v.at(2), v.at(2 + em), v.at(3 + em)), (2, 4, 5));
        assert_eq!(v.at(3), 4, "inside the letter: after it");
        assert_eq!((v.source(2), v.source(3), v.source(2 + em)), (2, 2, 4));
        assert_eq!(v.spans(2, 2 + em), [(2, 4)]);
        assert_eq!(v.spans(0, 3 + em), [(0, 5)], "one stretch of words");
        assert_eq!((v.settle(3), v.settle(2), v.settle(4)), (4, 2, 4));
        // Among marks: `**a**--` puts the caret after `a` inside its marks.
        let t = "**a**--b";
        let v = Visible::page(t);
        assert_eq!(v.text(t), "a—b");
        assert_eq!((v.at(1), v.at(1 + em), v.source(1)), (3, 7, 5));
        // A cut keeps the dashes as written.
        assert_eq!(slice("x -- y", 0, 6), "x -- y");
        assert_eq!(delete("a -- b", 2, 4), ("a  b".to_string(), 2), "both dashes go");
    }
}
