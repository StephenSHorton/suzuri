//! Input the UI hands the core besides keys: mouse reports for apps that
//! asked for them (xterm 1000/1002/1003, SGR 1006, UTF-8 1005), pasted text,
//! and URLs found in a row of text. Pure functions, so they can be tested
//! without a PTY. Go suzuri's equivalents: mouse_pty.go,
//! pty_keys_common.go, bracketed_paste.go and links.go.

/// A pointer event in cell coordinates (0-based) of the visible screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MouseEvent {
    pub kind: MouseKind,
    /// 0 left, 1 middle, 2 right; ignored for wheel and plain motion.
    pub button: u8,
    pub col: u16,
    pub row: u16,
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseKind {
    Press,
    Release,
    /// Motion with `button` held (Some) or with no button down (None).
    Motion(Option<u8>),
    WheelUp,
    WheelDown,
}

/// The mouse modes an app turned on: xterm 1000 (click), 1002 (drag), 1003
/// (motion), and the encodings 1006 (SGR) and 1005 (UTF-8).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MouseModes {
    pub click: bool,
    pub drag: bool,
    pub motion: bool,
    pub sgr: bool,
    pub utf8: bool,
}

/// The bytes that report `ev` to the app, or None when the app's mouse
/// modes don't ask for this event.
pub fn mouse_report(mode: MouseModes, ev: MouseEvent) -> Option<Vec<u8>> {
    if !(mode.click || mode.drag || mode.motion) {
        return None;
    }
    let mut code: u32 = match ev.kind {
        MouseKind::Press | MouseKind::Release => ev.button.min(2) as u32,
        MouseKind::Motion(held) => {
            match held {
                // 1002 reports drags, 1003 every move.
                Some(b) if mode.drag || mode.motion => 32 + b.min(2) as u32,
                None if mode.motion => 32 + 3,
                _ => return None,
            }
        }
        MouseKind::WheelUp => 64,
        MouseKind::WheelDown => 65,
    };
    if ev.shift {
        code += 4;
    }
    if ev.alt {
        code += 8;
    }
    if ev.ctrl {
        code += 16;
    }
    let (col, row) = (ev.col as u32 + 1, ev.row as u32 + 1);
    if mode.sgr {
        let end = if ev.kind == MouseKind::Release {
            'm'
        } else {
            'M'
        };
        return Some(format!("\x1b[<{code};{col};{row}{end}").into_bytes());
    }
    // Normal (X10) encoding: a release has no button, only "3".
    if ev.kind == MouseKind::Release {
        code = 3 + (code & !3);
    }
    let mut out = b"\x1b[M".to_vec();
    out.push((32 + code) as u8);
    if mode.utf8 {
        for v in [col, row] {
            let c = char::from_u32(32 + v.min(2015)).unwrap_or(' ');
            let mut buf = [0u8; 4];
            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
        }
    } else {
        // One byte each: positions past 223 can't be expressed.
        out.push((32 + col.min(223)) as u8);
        out.push((32 + row.min(223)) as u8);
    }
    Some(out)
}

/// Pasted text as the bytes to write: newlines become CR as host terminals
/// send them, and with bracketed paste (DECSET 2004) the text is framed.
/// An end marker inside the text is dropped so a paste can't break out of
/// its brackets and run as typed input.
pub fn paste_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    let body = text.replace("\r\n", "\r").replace('\n', "\r");
    if !bracketed {
        return body.into_bytes();
    }
    let body = body.replace("\x1b[201~", "").replace("\x1b[200~", "");
    format!("\x1b[200~{body}\x1b[201~").into_bytes()
}

/// A URL found in a row: columns x0..x1 (end exclusive).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrlSpan {
    pub x0: usize,
    pub x1: usize,
    pub url: String,
}

/// '\0' marks the right half of a wide character: part of the URL, but
/// not a char of it.
fn url_char(c: char) -> bool {
    c == '\0' || !(c.is_whitespace() || c.is_control() || "<>\"'{}|\\^`[]()".contains(c))
}

fn trail_punct(c: char) -> bool {
    matches!(
        c,
        '.' | ',' | ';' | ':' | '!' | '?' | ']' | '}' | '\'' | '"' | '»' | '›'
    ) || c.is_whitespace()
}

/// http(s):// and www. URLs in `line` (one char per cell, '\0' for the
/// right half of a wide char), the way Go
/// suzuri's findLinksInGrid finds them: trailing prose punctuation and an
/// unbalanced closing paren are left off, www. gets https:// in front.
pub fn find_urls(line: &[char]) -> Vec<UrlSpan> {
    let lower: Vec<char> = line.iter().map(|c| c.to_ascii_lowercase()).collect();
    let starts_at = |i: usize, pat: &str| {
        pat.chars()
            .enumerate()
            .all(|(k, p)| lower.get(i + k) == Some(&p))
    };
    let mut out = Vec::new();
    let mut i = 0;
    while i < line.len() {
        // \b: the scheme can't continue a word.
        let boundary = i == 0 || !(line[i - 1].is_alphanumeric() || line[i - 1] == '_');
        let prefix = if !boundary {
            0
        } else if starts_at(i, "https://") {
            8
        } else if starts_at(i, "http://") {
            7
        } else if starts_at(i, "www.") {
            4
        } else {
            0
        };
        if prefix == 0 {
            i += 1;
            continue;
        }
        let mut j = i + prefix;
        // Parens are excluded in Go's pattern, so a URL stops at one.
        while j < line.len() && url_char(line[j]) {
            j += 1;
        }
        let mut end = j;
        while end > i && trail_punct(line[end - 1]) {
            end -= 1;
        }
        let raw: String = line[i..end].iter().filter(|&&c| c != '\0').collect();
        let rest = &raw[if prefix == 4 { 0 } else { prefix }..];
        let ok = end - i > prefix && !rest.starts_with('/') && !rest.is_empty();
        if ok {
            let url = if prefix == 4 {
                format!("https://{raw}")
            } else {
                raw
            };
            out.push(UrlSpan {
                x0: i,
                x1: end,
                url,
            });
        }
        i = j.max(i + 1);
    }
    out
}

/// Schemes a click may open: web pages, mail and local files (an OSC 8
/// `file://` link, as Go suzuri's safeLink allowed). Anything else an app
/// puts in a link (javascript:, custom handlers) is not launched.
pub fn openable(url: &str) -> bool {
    let l = url.to_ascii_lowercase();
    let after = |p: &str| l.starts_with(p) && url.len() > p.len();
    after("https://") || after("http://") || after("mailto:") || after("file://")
}

/// The local path a `file://` link names, percent-decoded. None for other
/// schemes, other hosts, or a path that does not decode.
pub fn file_url_path(url: &str) -> Option<String> {
    if !url.get(..7)?.eq_ignore_ascii_case("file://") {
        return None;
    }
    let rest = &url[7..];
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let slash = rest.find('/')?;
    let host = &rest[..slash];
    if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
        return None;
    }
    let raw = &rest.as_bytes()[slash..];
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' {
            let hex = std::str::from_utf8(raw.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(raw[i]);
            i += 1;
        }
    }
    let path = String::from_utf8(out).ok()?;
    if path.contains('\0') {
        return None;
    }
    // file:///C:/x on Windows: drop the slash before the drive letter.
    let b = path.as_bytes();
    if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
        return Some(path[1..].to_string());
    }
    Some(path)
}

/// The `file://` URL of an absolute local path, percent-encoded so that
/// [`file_url_path`] gives the same path back (on Windows with `/` for `\`).
pub fn file_url(path: &str, windows: bool) -> String {
    let mut out = String::from(if windows { "file:///" } else { "file://" });
    for b in path.bytes() {
        match b {
            b'\\' if windows => out.push('/'),
            b'/' | b':' | b'-' | b'.' | b'_' | b'~' => out.push(b as char),
            _ if b.is_ascii_alphanumeric() => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// How many rows above and below the pointed one a URL is followed over.
const URL_REACH: usize = 40;

/// One row's text, or that of one table cell or box on it: the columns
/// lo..hi it may fill, and from..to where its text is.
struct Run {
    line: Vec<char>,
    lo: usize,
    hi: usize,
    from: usize,
    to: usize,
    /// The terminal has it that the row above wrapped onto this one. Through
    /// ConPTY it says so of rows a full-screen program drew, too.
    soft: bool,
}

impl Run {
    /// The run of a row at columns lo..hi; None when it is blank, or when the
    /// borders there are not the same.
    fn new((line, soft): (Vec<char>, bool), lo: usize, hi: usize) -> Option<Run> {
        let border = |x: usize| line.get(x).is_some_and(|&c| is_border(c));
        let bounded = (lo == 0 || border(lo - 1))
            && (hi >= line.len() || border(hi))
            && !(lo..hi).any(border);
        let text = |x: &usize| {
            line.get(*x)
                .is_some_and(|&c| c == '\0' || !c.is_whitespace())
        };
        let from = (lo..hi).find(text).filter(|_| bounded)?;
        let to = (lo..hi).rev().find(text)? + 1;
        Some(Run {
            line,
            lo,
            hi,
            from,
            to,
            soft,
        })
    }

    /// Whether this run is between borders.
    fn boxed(&self) -> bool {
        self.lo > 0 || self.hi < self.line.len()
    }

    /// The other cells of a table's row: whether each has text, left to right.
    fn others(&self) -> Vec<bool> {
        let borders: Vec<usize> = (0..self.line.len())
            .filter(|&x| is_border(self.line[x]))
            .collect();
        borders
            .windows(2)
            .filter(|w| w[0] + 1 != self.lo)
            .map(|w| self.line[w[0] + 1..w[1]].iter().any(|c| !c.is_whitespace()))
            .collect()
    }

    /// Whether `next` can be more of the same table row: another of its cells
    /// is empty. A table's widest cell is always full, so being full says
    /// nothing there. True outside a table.
    fn same_row(&self, next: &Run) -> bool {
        !self.boxed() || next.others().contains(&false)
    }

    /// Where the last word starts.
    fn last_word(&self) -> usize {
        let blank = |x: &usize| self.line[*x] != '\0' && self.line[*x].is_whitespace();
        (self.from..self.to)
            .rev()
            .find(blank)
            .map_or(self.from, |x| x + 1)
    }

    /// Whether a URL at the end of this run may go on in `next`, the run
    /// under it. The terminal fills a row to its last column and goes on at
    /// the first. A program that breaks its lines (Claude Code) may stop up
    /// to two columns short, but then it indents the next row, and no
    /// further than the word it broke.
    fn goes_on_in(&self, next: &Run) -> bool {
        if !url_char(self.line[self.to - 1]) || !url_char(next.line[next.from]) {
            return false;
        }
        let word: String = next.line[next.from..next.to]
            .iter()
            .take_while(|c| !c.is_whitespace())
            .collect();
        // A list's number, unless it can be the end of one in the URL.
        let number = word.trim_end_matches(['.', ')']);
        let above = &self.line[self.last_word()..self.to];
        let open = above.iter().filter(|c| **c == '(').count()
            > above.iter().filter(|c| **c == ')').count();
        let listed = number.len() < word.len()
            && number.chars().all(|c| c.is_ascii_digit())
            && next.from + word.chars().count() < next.to
            && !open
            && !self.line[self.to - 1].is_ascii_digit();
        let bullet = matches!(word.as_str(), "-" | "*" | "+" | "•") || listed;
        let first = next.line[next.from];
        let rule = ('\u{2500}'..='\u{259f}').contains(&first)
            || ("-=_*~#".contains(first) && word.chars().take_while(|c| *c == first).count() >= 3);
        let lower = word.to_ascii_lowercase();
        let another = ["http://", "https://", "www."]
            .iter()
            .any(|s| lower.starts_with(s));
        if another || rule {
            return false;
        }
        if self.wraps_to(next) {
            return true;
        }
        // Only the terminal goes on at the first column, and it marks that.
        if next.from == 0 || !self.same_row(next) {
            return false;
        }
        self.to + 2 >= self.hi && next.from <= self.last_word() && !bullet
    }

    /// Whether the terminal itself wrapped this run's text onto `next`.
    fn wraps_to(&self, next: &Run) -> bool {
        next.soft && next.from == 0 && self.to == self.line.len()
    }
}

fn is_border(c: char) -> bool {
    matches!(c, '│' | '┃' | '║')
}

/// The URL at (`row`, `col`), whole when it is wrapped over several rows, with
/// its columns on that row. `rows` is how many there are; `get` reads one: a
/// char per cell, as [`find_urls`] takes it, and whether the terminal wrapped
/// the row above onto it.
pub fn find_url_at(
    rows: usize,
    col: usize,
    row: usize,
    get: &mut dyn FnMut(usize) -> (Vec<char>, bool),
) -> Option<UrlSpan> {
    let (line, soft) = get(row);
    if col >= line.len() {
        return None;
    }
    if is_border(line[col]) {
        return None;
    }
    let lo = (0..col)
        .rev()
        .find(|&x| is_border(line[x]))
        .map_or(0, |x| x + 1);
    let hi = (col..line.len())
        .find(|&x| is_border(line[x]))
        .unwrap_or(line.len());
    let run = |row: (Vec<char>, bool)| Run::new(row, lo, hi);
    let mut runs = vec![(row, run((line, soft))?)];
    let mut below = (row + 1 < rows).then(|| get(row + 1));
    while let Some(y) = runs[0].0.checked_sub(1).filter(|y| row - y <= URL_REACH) {
        let Some(up) = run(get(y)).filter(|up| up.goes_on_in(&runs[0].1)) else {
            break;
        };
        runs.insert(0, (y, up));
    }
    while let Some(next) = below.take().and_then(run) {
        let (y, last) = runs.last().unwrap();
        if !last.goes_on_in(&next) {
            break;
        }
        let y = y + 1;
        runs.push((y, next));
        below = (y + 1 < rows && y - row < URL_REACH).then(|| get(y + 1));
    }
    // Every row of a broken word is filled as far as the one before it: a
    // shorter one is its end, and what is under that is other text.
    let ends = |runs: &[(usize, Run)], i: usize| {
        let (up, r) = (&runs[i - 1].1, &runs[i].1);
        r.last_word() == r.from && r.to < up.to && !runs[i].1.wraps_to(&runs[i + 1].1)
    };
    while let Some(i) = (1..runs.len().saturating_sub(1)).find(|&i| ends(&runs, i)) {
        if row <= runs[i].0 {
            runs.truncate(i + 1);
        } else {
            runs.drain(..=i);
        }
    }
    let hit = |runs: &[(usize, Run)]| {
        let mut text = Vec::new();
        let mut cells = Vec::new();
        // Where each row after the first begins, with the room the row above
        // gave a word, and whether the terminal wrapped it.
        let mut seams = Vec::new();
        for (i, (y, r)) in runs.iter().enumerate() {
            if i > 0 {
                let up = &runs[i - 1].1;
                seams.push((i, text.len(), up.to.saturating_sub(r.from), up.wraps_to(r)));
            }
            text.extend_from_slice(&r.line[r.from..r.to]);
            cells.extend((r.from..r.to).map(|x| (*y, x)));
        }
        let at = cells.iter().position(|&c| c == (row, col))?;
        let u = find_urls(&text)
            .into_iter()
            .find(|u| (u.x0..u.x1).contains(&at))?;
        // A program breaks only a word too long for a row of its own; one
        // that would fit just ends here, and the next row is other text.
        let blank = |c: &char| *c != '\0' && c.is_whitespace();
        let start = text[..u.x0].iter().rposition(blank).map_or(0, |i| i + 1);
        let end = text[u.x1..]
            .iter()
            .position(blank)
            .map_or(text.len(), |i| u.x1 + i);
        seams.retain(|s| u.x0 < s.1 && s.1 < u.x1);
        if !seams
            .iter()
            .all(|&(_, _, room, soft)| soft || end - start > room)
        {
            return None;
        }
        // In a table the rows under the first have a cell empty that it has text in.
        if let (Some(first), Some(last)) = (seams.first(), seams.last()) {
            let top = &runs[first.0 - 1].1;
            let mut kept = top.others();
            for (_, r) in &runs[first.0..=last.0] {
                for (k, more) in kept.iter_mut().zip(r.others()) {
                    *k &= !more;
                }
            }
            if top.boxed() && !kept.contains(&true) {
                return None;
            }
        }
        let here = || cells[u.x0..u.x1].iter().filter(|c| c.0 == row);
        Some(UrlSpan {
            x0: here().next()?.1,
            x1: here().next_back()?.1 + 1,
            url: u.url,
        })
    };
    let only = runs.iter().position(|r| r.0 == row)?;
    hit(&runs).or_else(|| hit(&runs[only..=only]))
}

/// The image files a path in the text may name.
pub const IMAGE_EXTS: [&str; 5] = ["png", "jpg", "jpeg", "gif", "webp"];

/// Whether `path` reads as an absolute path on this computer: `C:\` or `C:/`
/// on Windows, `/` elsewhere. Never `\\server`, `//server`, `\\?\` or
/// `\\.\`: only asking whether such a file exists can send the person's
/// sign-in to another computer, so this is asked before any file call.
pub fn local_path(path: &str, windows: bool) -> bool {
    let b = path.as_bytes();
    if path.chars().any(char::is_control) {
        return false;
    }
    if !windows {
        return b.first() == Some(&b'/') && b.get(1) != Some(&b'/');
    }
    b.len() > 3
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && matches!(b[2], b'\\' | b'/')
        // No file name holds these; a second ':' is an alternate stream.
        && !path[3..].contains(['<', '>', ':', '"', '|', '?', '*'])
}

/// An image path found at the pointer: its columns x0..x1 (end exclusive) on
/// the pointed row, which may be one of several the path is wrapped over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathSpan {
    pub x0: usize,
    pub x1: usize,
    pub path: String,
}

/// How many rows above and below the pointed one [`find_image_path`] reads:
/// a path may be wrapped over three rows.
pub const PATH_REACH: usize = 2;

/// The most `exists` calls one [`find_image_path`] makes.
pub const PATH_CHECKS: usize = 16;

/// The absolute local path of an image file at (`row`, `col`). `rows` has one
/// string per cell: its text, "" for the right half of a wide character.
///
/// The text alone can't say where a path with spaces ends or whether a
/// program wrapped it onto the next row, so `exists` settles it: it is asked
/// about at most [`PATH_CHECKS`] paths, and only ever about a [`local_path`]
/// with an image's extension.
pub fn find_image_path(
    rows: &[Vec<String>],
    row: usize,
    col: usize,
    windows: bool,
    exists: &mut dyn FnMut(&str) -> bool,
) -> Option<PathSpan> {
    // What joins each pair of rows: nothing (cut mid-word) or the space the
    // wrap took.
    const ONE: &[&[&str]] = &[&[]];
    const TWO: &[&[&str]] = &[&[""], &[" "]];
    const THREE: &[&[&str]] = &[&["", ""], &[" ", ""], &["", " "], &[" ", " "]];
    // (rows above the pointed one, joins), the fewest rows first.
    let tries = [
        (0, ONE),
        (0, TWO),
        (1, TWO),
        (1, THREE),
        (0, THREE),
        (2, THREE),
    ];
    let mut left = PATH_CHECKS;
    for (up, joins) in tries {
        let Some(top) = row.checked_sub(up) else {
            continue;
        };
        for seams in joins {
            let last = top + seams.len();
            if last >= rows.len() {
                continue;
            }
            let text = joined(&rows[top..=last], top, seams);
            if let Some(hit) = path_in(&text, (top, last), (row, col), windows, &mut left, exists) {
                return Some(hit);
            }
            if left == 0 {
                return None;
            }
        }
    }
    None
}

/// A char of the joined rows and its cell: row, first column, end column.
/// None for a seam's space.
type At = (char, Option<(usize, usize, usize)>);

/// `rows` as one line, without the blanks and box borders around each.
fn joined(rows: &[Vec<String>], top: usize, seams: &[&str]) -> Vec<At> {
    let edge = |c: &String| c.trim().is_empty() || matches!(c.as_str(), "│" | "┃" | "║");
    let mut out: Vec<At> = Vec::new();
    for (i, cells) in rows.iter().enumerate() {
        if i > 0 {
            out.extend(seams[i - 1].chars().map(|c| (c, None)));
        }
        let from = cells.iter().position(|c| !edge(c)).unwrap_or(cells.len());
        let to = cells.iter().rposition(|c| !edge(c)).map_or(from, |n| n + 1);
        for x in from..to {
            let wide = cells.get(x + 1).is_some_and(|c| c.is_empty());
            let cell = (top + i, x, x + 1 + wide as usize);
            out.extend(cells[x].chars().map(|c| (c, Some(cell))));
        }
    }
    out
}

/// Where a path may start: after a blank, a quote, an opening bracket or the
/// like. Not after a word, a dot or a slash: `a/b.png`, `./b.png`, `//b.png`
/// and `\\?\C:\b.png` hold no absolute local path, and `host:/b.png` is
/// another computer's.
fn path_boundary(before: Option<char>) -> bool {
    before.is_none_or(|c| c.is_whitespace() || !c.is_ascii() || "\"'`([{<>=,;|*@+".contains(c))
}

/// The length of an image extension, with its dot, that ends a name at
/// `text[i..]`.
fn ext_at(text: &[At], i: usize) -> Option<usize> {
    if text[i].0 != '.' {
        return None;
    }
    let len = text[i + 1..]
        .iter()
        .take_while(|t| t.0.is_ascii_alphanumeric())
        .count();
    let ext: String = text[i + 1..i + 1 + len].iter().map(|t| t.0).collect();
    let ends = match text.get(i + 1 + len).map(|t| t.0) {
        Some('_' | '-' | '/' | '\\') => false,
        // x.png.bak, but not a full stop.
        Some('.') => !text
            .get(i + 2 + len)
            .is_some_and(|t| t.0.is_ascii_alphanumeric()),
        _ => true,
    };
    let image = IMAGE_EXTS.iter().any(|e| ext.eq_ignore_ascii_case(e));
    (ends && image).then_some(len + 1)
}

/// The path in `text` that covers the cell `at`, starts on row `span.0` and
/// ends on row `span.1`: the nearest start and end that name a file.
fn path_in(
    text: &[At],
    span: (usize, usize),
    at: (usize, usize),
    windows: bool,
    left: &mut usize,
    exists: &mut dyn FnMut(&str) -> bool,
) -> Option<PathSpan> {
    let on_row = |t: &At, row: usize| t.1.is_some_and(|c| c.0 == row);
    let begins = |i: usize| {
        let ch = |k: usize| text.get(i + k).map(|t| t.0);
        let shape = if windows {
            ch(0).is_some_and(|c| c.is_ascii_alphabetic())
                && ch(1) == Some(':')
                && matches!(ch(2), Some('\\' | '/'))
        } else {
            ch(0) == Some('/') && ch(1) != Some('/')
        };
        shape && on_row(&text[i], span.0) && path_boundary(i.checked_sub(1).map(|p| text[p].0))
    };
    let ends: Vec<usize> = (0..text.len())
        .filter_map(|i| ext_at(text, i).map(|n| i + n))
        .filter(|&end| on_row(&text[end - 1], span.1))
        .collect();
    if ends.is_empty() {
        return None;
    }
    for start in (0..text.len()).rev().filter(|&i| begins(i)) {
        for &end in ends.iter().filter(|&&e| e > start) {
            let cells = || {
                text[start..end]
                    .iter()
                    .filter_map(|t| t.1)
                    .filter(|c| c.0 == at.0)
            };
            let (Some(first), Some(last)) = (cells().next(), cells().next_back()) else {
                continue;
            };
            let (x0, x1) = (first.1, last.2);
            if !(x0..x1).contains(&at.1) {
                continue;
            }
            let path: String = text[start..end].iter().map(|t| t.0).collect();
            if !local_path(&path, windows) {
                continue;
            }
            if *left == 0 {
                return None;
            }
            *left -= 1;
            if exists(&path) {
                return Some(PathSpan { x0, x1, path });
            }
        }
    }
    None
}

/// Extensions the system opener would run rather than show: apps, scripts,
/// installers and shortcuts on Mac and Windows. A link to one is revealed
/// in the file manager instead, since its visible text can say anything.
const LAUNCHES: &[&str] = &[
    // Mac
    "app",
    "command",
    "tool",
    "terminal",
    "webloc",
    "inetloc",
    "fileloc",
    "workflow",
    "action",
    "scpt",
    "scptd",
    "applescript",
    "shortcut",
    "pkg",
    "mpkg",
    "prefpane",
    "saver",
    "osax",
    "kext",
    "plugin",
    "bundle",
    "jar",
    "sh",
    "zsh",
    "bash",
    "csh",
    "ksh",
    "py",
    "pl",
    "rb",
    // Windows
    "exe",
    "bat",
    "cmd",
    "com",
    "lnk",
    "msi",
    "msp",
    "ps1",
    "psm1",
    "vbs",
    "vbe",
    "js",
    "jse",
    "wsf",
    "wsh",
    "scr",
    "pif",
    "hta",
    "cpl",
    "reg",
    "url",
    "appref-ms",
    "msc",
    "inf",
    "gadget",
];

/// Whether a file name ends in one of LAUNCHES (case-insensitive).
pub fn launches(name: &str) -> bool {
    let base = name.trim_end_matches(['/', '\\']);
    let base = base.rsplit(['/', '\\']).next().unwrap_or(base);
    match base.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => {
            LAUNCHES.iter().any(|e| e.eq_ignore_ascii_case(ext))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLICK: MouseModes = MouseModes {
        click: true,
        drag: false,
        motion: false,
        sgr: false,
        utf8: false,
    };
    const SGR: MouseModes = MouseModes { sgr: true, ..CLICK };

    fn ev(kind: MouseKind, button: u8, col: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            button,
            col,
            row,
            shift: false,
            alt: false,
            ctrl: false,
        }
    }

    #[test]
    fn no_report_without_mouse_mode() {
        assert_eq!(
            mouse_report(
                MouseModes {
                    click: false,
                    ..SGR
                },
                ev(MouseKind::Press, 0, 1, 1)
            ),
            None
        );
    }

    #[test]
    fn sgr_press_release_wheel() {
        let m = SGR;
        assert_eq!(
            mouse_report(m, ev(MouseKind::Press, 0, 4, 9)).unwrap(),
            b"\x1b[<0;5;10M"
        );
        assert_eq!(
            mouse_report(m, ev(MouseKind::Release, 0, 4, 9)).unwrap(),
            b"\x1b[<0;5;10m"
        );
        assert_eq!(
            mouse_report(m, ev(MouseKind::Press, 2, 0, 0)).unwrap(),
            b"\x1b[<2;1;1M"
        );
        assert_eq!(
            mouse_report(m, ev(MouseKind::WheelUp, 0, 0, 0)).unwrap(),
            b"\x1b[<64;1;1M"
        );
        assert_eq!(
            mouse_report(m, ev(MouseKind::WheelDown, 0, 0, 0)).unwrap(),
            b"\x1b[<65;1;1M"
        );
        let mut e = ev(MouseKind::Press, 0, 0, 0);
        e.ctrl = true;
        e.shift = true;
        assert_eq!(mouse_report(m, e).unwrap(), b"\x1b[<20;1;1M");
    }

    #[test]
    fn motion_follows_1000_1002_1003() {
        let click = SGR;
        assert_eq!(
            mouse_report(click, ev(MouseKind::Motion(Some(0)), 0, 1, 1)),
            None
        );
        let drag = MouseModes {
            drag: true,
            ..click
        };
        assert_eq!(
            mouse_report(drag, ev(MouseKind::Motion(Some(0)), 0, 1, 1)).unwrap(),
            b"\x1b[<32;2;2M"
        );
        assert_eq!(
            mouse_report(drag, ev(MouseKind::Motion(None), 0, 1, 1)),
            None
        );
        let any = MouseModes {
            motion: true,
            ..click
        };
        assert_eq!(
            mouse_report(any, ev(MouseKind::Motion(None), 0, 1, 1)).unwrap(),
            b"\x1b[<35;2;2M"
        );
    }

    #[test]
    fn x10_and_utf8_encodings() {
        let m = CLICK;
        assert_eq!(
            mouse_report(m, ev(MouseKind::Press, 0, 0, 0)).unwrap(),
            b"\x1b[M !!"
        );
        // Release has no button in X10: 3.
        assert_eq!(
            mouse_report(m, ev(MouseKind::Release, 0, 0, 0)).unwrap(),
            b"\x1b[M#!!"
        );
        // Past 223 columns X10 clamps; UTF-8 mode goes further.
        assert_eq!(
            mouse_report(m, ev(MouseKind::Press, 0, 300, 0)).unwrap(),
            [0x1b, b'[', b'M', 32, 255, 33]
        );
        let u = mouse_report(
            MouseModes { utf8: true, ..m },
            ev(MouseKind::Press, 0, 300, 0),
        )
        .unwrap();
        assert_eq!(&u[..4], b"\x1b[M ");
        assert_eq!(std::str::from_utf8(&u[4..]).unwrap(), "\u{14d}!");
    }

    #[test]
    fn paste_framing() {
        assert_eq!(paste_bytes("a\nb\r\nc", false), b"a\rb\rc");
        assert_eq!(paste_bytes("a\nb", true), b"\x1b[200~a\rb\x1b[201~");
        // An embedded end marker can't end the paste early.
        assert_eq!(
            paste_bytes("x\x1b[201~rm -rf\n", true),
            b"\x1b[200~xrm -rf\r\x1b[201~"
        );
    }

    fn urls(s: &str) -> Vec<(usize, usize, String)> {
        let v: Vec<char> = s.chars().collect();
        find_urls(&v)
            .into_iter()
            .map(|u| (u.x0, u.x1, u.url))
            .collect()
    }

    #[test]
    fn finds_urls_like_go_suzuri() {
        assert_eq!(
            urls("see https://example.com/a?b=1."),
            vec![(4, 29, "https://example.com/a?b=1".into())]
        );
        assert_eq!(
            urls("(see https://x.com/y)"),
            vec![(5, 20, "https://x.com/y".into())]
        );
        assert_eq!(
            urls("go to www.rust-lang.org, now"),
            vec![(6, 23, "https://www.rust-lang.org".into())]
        );
        assert_eq!(
            urls("HTTP://A.B and http:// and xhttps://no"),
            vec![(0, 10, "HTTP://A.B".into())]
        );
        assert_eq!(
            urls("硯\0 https://例\0え\0.jp/パ\0ス\0 end"),
            vec![(3, 23, "https://例え.jp/パス".into())]
        );
        assert_eq!(
            urls("two: http://a.io http://b.io"),
            vec![
                (5, 16, "http://a.io".into()),
                (17, 28, "http://b.io".into())
            ]
        );
        assert!(urls("https:///nohost").is_empty());
    }

    #[test]
    fn only_web_mail_and_files_open() {
        assert!(openable("https://a.b"));
        assert!(openable("http://a.b"));
        assert!(openable("mailto:x@y.z"));
        assert!(openable("file:///Users/me/notes.txt"));
        assert!(openable("FILE:///tmp/x"));
        assert!(!openable("javascript:alert(1)"));
        assert!(!openable("https://"));
        assert!(!openable("file://"));
        assert!(!openable("mailto:"));
        assert!(!openable("x-man-page://ls"));
    }

    #[test]
    fn file_url_paths() {
        assert_eq!(
            file_url_path("file:///Users/me/a%20b.txt").as_deref(),
            Some("/Users/me/a b.txt")
        );
        assert_eq!(
            file_url_path("FILE://localhost/tmp/x?q#f").as_deref(),
            Some("/tmp/x")
        );
        assert_eq!(
            file_url_path("file:///C:/Users/x.exe").as_deref(),
            Some("C:/Users/x.exe")
        );
        assert_eq!(file_url_path("file://other/tmp/x"), None);
        assert_eq!(file_url_path("file:///tmp/%zz"), None);
        assert_eq!(file_url_path("file:///tmp/%00x"), None);
        assert_eq!(file_url_path("https://a.b/x"), None);
    }

    /// Text as rows of cells: a wide character takes two.
    fn cells(lines: &[&str]) -> Vec<Vec<String>> {
        let mut rows = Vec::new();
        for l in lines {
            let mut row = Vec::new();
            for c in l.chars() {
                row.push(c.to_string());
                if unicode_width::UnicodeWidthChar::width(c) == Some(2) {
                    row.push(String::new());
                }
            }
            rows.push(row);
        }
        rows
    }

    type Found = Option<(usize, usize, String)>;

    /// The path at (row, column) when only `files` exist, and what was asked.
    fn find(
        lines: &[&str],
        at: (usize, usize),
        windows: bool,
        files: &[&str],
    ) -> (Found, Vec<String>) {
        let mut asked = Vec::new();
        let hit = find_image_path(&cells(lines), at.0, at.1, windows, &mut |p| {
            asked.push(p.to_string());
            files.contains(&p)
        });
        assert!(asked.len() <= PATH_CHECKS, "{asked:?}");
        (hit.map(|h| (h.x0, h.x1, h.path)), asked)
    }

    #[test]
    fn image_paths_in_prose() {
        let p = r"C:\Users\me\_ref\dock-wide.jpg";
        for (line, x0) in [
            (p.to_string(), 0),
            (format!("see {p}."), 4),
            (format!("`{p}`:"), 1),
            (format!("(\"{p}\")"), 2),
            (format!("[{p}], and"), 1),
            (format!("- {p}:12 is it"), 2),
            (format!("● Read({p})"), 7),
            (format!("@{p}"), 1),
        ] {
            let want = Some((x0, x0 + p.len(), p.to_string()));
            for x in [x0, x0 + 9, x0 + p.len() - 1] {
                assert_eq!(find(&[&line], (0, x), true, &[p]).0, want, "{line} at {x}");
            }
            assert_eq!(find(&[&line], (0, x0 + p.len()), true, &[p]).0, None);
            if x0 > 0 {
                assert_eq!(find(&[&line], (0, x0 - 1), true, &[p]).0, None);
            }
            // No such file: no link.
            assert_eq!(find(&[&line], (0, x0), true, &[]).0, None);
        }
        // Mixed slashes and any case.
        let p = r"d:/shots\A.WebP";
        assert_eq!(find(&[p], (0, 3), true, &[p]).0.unwrap().2, p);
        // Mac and Linux.
        let p = "/Users/me/a b.png";
        let line = "open '/Users/me/a b.png', then";
        assert_eq!(
            find(&[line], (0, 16), false, &[p]).0,
            Some((6, 23, p.into()))
        );
        // Not images, and names that only begin like one: nothing is asked.
        for line in [
            r"C:\a\notes.txt",
            r"C:\a\x.png.bak",
            r"C:\a\x.pngs",
            r"C:\a.png\x",
            r"C:\a\x.png-old",
        ] {
            assert!(find(&[line], (0, 4), true, &[]).1.is_empty(), "{line}");
        }
    }

    #[test]
    fn image_path_spaces_are_settled_by_the_file() {
        let line = r"C:\my shots\a.png copy.png and C:\b.png";
        let long = r"C:\my shots\a.png copy.png";
        let short = r"C:\my shots\a.png";
        let b = r"C:\b.png";
        let hit = |x, files: &[&str]| find(&[line], (0, x), true, files).0;
        assert_eq!(hit(4, &[long]), Some((0, 26, long.into())));
        // The nearest end that exists wins.
        assert_eq!(hit(4, &[short, long]), Some((0, 17, short.into())));
        assert_eq!(hit(33, &[long, b]), Some((31, 39, b.into())));
        assert_eq!(hit(28, &[long, b]), None);
    }

    #[test]
    fn image_path_columns_are_cells() {
        // Each kana is two cells, in front of the path and in it.
        let p = r"C:\パス\絵.png";
        let line = format!("画像は{p}を見て");
        let want = Some((6, 20, p.to_string()));
        for x in [6, 9, 10, 14, 19] {
            assert_eq!(find(&[&line], (0, x), true, &[p]).0, want, "at {x}");
        }
        assert_eq!(find(&[&line], (0, 5), true, &[p]).0, None);
        assert_eq!(find(&[&line], (0, 20), true, &[p]).0, None);
        // A row that ends in the middle of the path, on a wide character.
        let rows = [r"C:\パ", r"  ス\絵.png"];
        let hit = |at| find(&rows, at, true, &[p]).0;
        assert_eq!(hit((0, 4)), Some((0, 5, p.to_string())));
        assert_eq!(hit((1, 2)), Some((2, 11, p.to_string())));
    }

    /// The URL at `at` (row, col) of `rows`, in a pane `cols` wide; `soft` are
    /// the rows the terminal wrapped the one above onto.
    fn url_at(rows: &[&str], cols: usize, soft: &[usize], at: (usize, usize)) -> Option<UrlSpan> {
        let mut get = |y: usize| {
            let mut line: Vec<char> = rows[y].chars().collect();
            assert!(line.len() <= cols, "{}", rows[y]);
            line.resize(cols, ' ');
            (line, soft.contains(&y))
        };
        find_url_at(rows.len(), at.1, at.0, &mut get)
    }

    /// Every row of a wrapped URL gives all of it, with that row's columns.
    #[track_caller]
    fn whole(
        rows: &[&str],
        cols: usize,
        soft: &[usize],
        url: &str,
        spans: &[(usize, usize, usize)],
    ) {
        for &(row, x0, x1) in spans {
            let want = Some(UrlSpan {
                x0,
                x1,
                url: url.into(),
            });
            assert_eq!(
                url_at(rows, cols, soft, (row, x0)),
                want,
                "row {row}, first"
            );
            assert_eq!(
                url_at(rows, cols, soft, (row, x1 - 1)),
                want,
                "row {row}, last"
            );
            assert_ne!(
                url_at(rows, cols, soft, (row, x1)),
                want,
                "row {row}, after"
            );
        }
    }

    /// As Claude Code 2.1.353 printed it at 60 columns.
    #[test]
    fn a_url_a_program_broke_is_whole_on_every_row() {
        let rows = [
            "● 1. See https://example.com/some/really/long/path/that-goes",
            "     -on/and-on/with/many/segments/index.html?alpha=12345678",
            "     90&beta=abcdefghij#frag and more words after it.",
            "  - https://example.com/another/long/path/which-should/wrap/",
            "    over/two/rows/in/a/narrow/pane/abcdefghijklmnopqrstuvwxy",
            "    z",
            "    the sentence: short link https://example.com/short then",
            "    words that wrap along here",
        ];
        whole(
            &rows,
            60,
            &[],
            "https://example.com/some/really/long/path/that-goes-on/and-on/with/many/segments/index.html?alpha=1234567890&beta=abcdefghij#frag",
            &[(0, 9, 60), (1, 5, 60), (2, 5, 28)],
        );
        whole(
            &rows,
            60,
            &[],
            "https://example.com/another/long/path/which-should/wrap/over/two/rows/in/a/narrow/pane/abcdefghijklmnopqrstuvwxyz",
            &[(3, 4, 60), (4, 4, 60), (5, 4, 5)],
        );
        whole(&rows, 60, &[], "https://example.com/short", &[(6, 29, 54)]);
        assert_eq!(url_at(&rows, 60, &[], (2, 32)), None);
        assert_eq!(url_at(&rows, 60, &[], (7, 5)), None);
        // The person's own message stops one column short.
        let rows = [
            "  code block, no tools: 1) See https://example.com/some/rea",
            "  lly/long/path/that-goes-on/and-on/with/many/segments/inde",
            "  x.html?alpha=1234567890&beta=abcdefghij#frag and more",
        ];
        whole(
            &rows,
            60,
            &[],
            "https://example.com/some/really/long/path/that-goes-on/and-on/with/many/segments/index.html?alpha=1234567890&beta=abcdefghij#frag",
            &[(0, 31, 59), (1, 2, 59), (2, 2, 46)],
        );
    }

    /// Two columns short, when another word is on the row before it (at 70).
    #[test]
    fn a_url_a_program_broke_two_columns_short_is_whole() {
        let rows = [
            "  many/segments/index.html?alpha=1234567890&beta=abcdefghij#frag then",
            "  (https://github.com/StephenSHorton/suzuri/releases/download/view-v",
            "  0.4.0/suzuri-view-0.4.0.tgz) and words",
        ];
        let url = "https://github.com/StephenSHorton/suzuri/releases/download/view-v0.4.0/suzuri-view-0.4.0.tgz";
        whole(&rows, 70, &[], url, &[(1, 3, 68), (2, 2, 29)]);
    }

    /// A URL that only ends at the edge is not joined to what is under it.
    #[test]
    fn a_url_that_ends_at_the_edge_stays_its_own() {
        let url = "https://example.com/a";
        for next in ["and more words", "https://example.com/b", "  b", ""] {
            whole(
                &["see https://example.com/a", next],
                25,
                &[],
                url,
                &[(0, 4, 25)],
            );
            assert_eq!(
                url_at(&["see https://example.com/a", next], 25, &[], (1, 3))
                    .map(|u| u.url)
                    .as_deref(),
                next.starts_with("http").then_some("https://example.com/b")
            );
        }
        let long = "https://example.com/a/b/c";
        for next in [
            "- next",
            "2. next",
            "* next",
            "www.example.com",
            "       x",
            "(x)",
        ] {
            whole(&[long, next], 25, &[], long, &[(0, 0, 25)]);
        }
        // Two columns short: the program had room for more.
        whole(&[long, "more"], 27, &[], long, &[(0, 0, 25)]);
    }

    /// The terminal's own wraps are followed however short the URL is.
    #[test]
    fn a_url_the_terminal_wrapped_is_whole_on_every_row() {
        let rows = ["$ open https://a.io", "/b/c now", "next"];
        whole(
            &rows,
            19,
            &[1],
            "https://a.io/b/c",
            &[(0, 7, 19), (1, 0, 4)],
        );
        // Not marked as wrapped: two lines.
        whole(&rows, 19, &[], "https://a.io", &[(0, 7, 19)]);
        // A blank at the edge ends it.
        let rows = ["$ open https://a.io/longer", "now"];
        whole(&rows, 27, &[1], "https://a.io/longer", &[(0, 7, 26)]);
        // A mark on a row a program drew changes nothing.
        let rows = ["  see https://example.com/a", "  bcd/efghijklmnop and"];
        whole(
            &rows,
            28,
            &[1],
            "https://example.com/abcd/efghijklmnop",
            &[(0, 6, 27), (1, 2, 18)],
        );
    }

    #[test]
    fn a_url_wrapped_in_a_table_cell_stays_in_its_column() {
        let rows = [
            "┌───────┬────────────────────┬──────┐",
            "│ Alpha │ https://example.co │ note │",
            "│       │ m/a/long/path?x=1  │ more │",
            "├───────┼────────────────────┼──────┤",
        ];
        whole(
            &rows,
            37,
            &[],
            "https://example.com/a/long/path?x=1",
            &[(1, 10, 28), (2, 10, 27)],
        );
        assert_eq!(url_at(&rows, 37, &[], (1, 8)), None);
        assert_eq!(url_at(&rows, 37, &[], (2, 32)), None);
    }

    /// What is under a URL that ends at the edge, or fills its cell, is not
    /// taken for more of it.
    #[test]
    fn what_is_under_a_url_is_not_part_of_it() {
        let rows = [
            "│ name     │ nushell                            │",
            "│ homepage │ https://github.com/nushell/nushell │",
            "│ license  │ MIT                                │",
        ];
        let url = "https://github.com/nushell/nushell";
        whole(&rows, 49, &[], url, &[(1, 13, 47)]);
        // A column that is empty all the way down says nothing.
        let rows = ["│   │ https://a.io/b │", "│   │ c              │"];
        whole(&rows, 22, &[], "https://a.io/b", &[(0, 6, 20)]);
        let rule = "─".repeat(50);
        let url = "https://example.com/guide";
        for next in [
            rule.as_str(),
            "  ------",
            "  =====  3 passed",
            "done",
            "  ████",
        ] {
            let rows = ["  Read more at the docs: https://example.com/guide", next];
            whole(&rows, 50, &[], url, &[(0, 25, 50)]);
        }
        // Two URLs on two rows, though the terminal has it as a wrap.
        let rows = ["https://example.com/a", "https://example.com/b"];
        whole(&rows, 21, &[1], "https://example.com/a", &[(0, 0, 21)]);
    }

    /// The last piece of a wrapped URL is often only letters.
    #[test]
    fn a_url_ending_in_letters_is_whole() {
        let url = "https://github.com/StephenSHorton/suzuri";
        let rows = ["  https://github.com/StephenSHorton/suz", "  uri and more"];
        whole(&rows, 39, &[], url, &[(0, 2, 39), (1, 2, 5)]);
        let rows = ["https://github.com/StephenSHorton/suz", "uri"];
        whole(&rows, 37, &[1], url, &[(0, 0, 37), (1, 0, 3)]);
    }

    /// The last row of a broken one ends a column short of the rows above.
    #[test]
    fn a_word_under_a_wrapped_url_is_not_part_of_it() {
        let url = "https://example.com/abcdefghij/klmnopqrst/uvwxyz0123456789/abcdef";
        // Broken by a program, which indents, and by the terminal.
        for (pad, soft) in [(2, &[][..]), (0, &[1][..])] {
            let cols = pad + 33;
            let indent = " ".repeat(pad);
            let rows = [&url[..33], &url[33..], "more words"].map(|t| format!("{indent}{t}"));
            let rows = [rows[0].as_str(), rows[1].as_str(), rows[2].as_str()];
            for (row, end) in [(0, cols), (1, cols - 1)] {
                for x in pad..end {
                    let want = UrlSpan {
                        x0: pad,
                        x1: end,
                        url: url.into(),
                    };
                    assert_eq!(url_at(&rows, cols, soft, (row, x)), Some(want));
                }
            }
            for x in 0..cols {
                assert_eq!(url_at(&rows, cols, soft, (2, x)), None, "{x}");
            }
        }
    }

    /// The end of a number is not a list's number.
    #[test]
    fn a_number_at_the_end_of_a_wrapped_url_is_part_of_it() {
        let url = "https://github.com/StephenSHorton/suzuri/pull/2058";
        for next in ["  58) and it is green.", "  58."] {
            let rows = [
                "  a (https://github.com/StephenSHorton/suzuri/pull/20",
                next,
            ];
            whole(&rows, 53, &[], url, &[(0, 5, 53), (1, 2, 4)]);
        }
        let long = "  https://example.com/a/b/c";
        whole(&[long, "  2. next"], 27, &[], long.trim(), &[(0, 2, 27)]);
    }

    /// Only so many rows are read, whatever is on the screen.
    #[test]
    fn a_url_is_followed_over_a_bounded_number_of_rows() {
        let mut read = 0;
        let hit = find_url_at(5000, 3, 2500, &mut |_| {
            read += 1;
            (vec!['a'; 20], true)
        });
        assert_eq!(hit, None);
        assert!(read <= 2 * URL_REACH + 2, "{read}");
    }

    #[test]
    fn image_path_wrapped_over_rows() {
        let p = r"C:\Users\me\projects\_ref\shots\dock-wide.jpg";
        let two = [
            r"  see C:\Users\me\projects\_re",
            r"    f\shots\dock-wide.jpg. Then",
        ];
        let hit = |at| find(&two, at, true, &[p]).0;
        assert_eq!(hit((0, 10)), Some((6, 30, p.to_string())));
        assert_eq!(hit((1, 4)), Some((4, 25, p.to_string())));
        // Not the indent, nor the text after it.
        assert_eq!(hit((1, 2)), None);
        assert_eq!(hit((1, 26)), None);
        // Three rows, in a box, from each of them.
        let three = [
            r"│ C:\Users\me\               │",
            r"│   projects\_               │",
            r"│   ref\shots\dock-wide.jpg  │",
        ];
        for (row, x0, x1) in [(0, 2, 14), (1, 4, 14), (2, 4, 27)] {
            let want = Some((x0, x1, p.to_string()));
            assert_eq!(find(&three, (row, x0), true, &[p]).0, want, "row {row}");
        }
        // Wrapped at a space in the name; Mac and Linux too.
        let p = "/tmp/my shots/a b.png";
        let rows = ["● /tmp/my     ", "  shots/a", "  b.png"];
        let hit = |at, files: &[&str]| find(&rows, at, false, files).0;
        assert_eq!(hit((0, 3), &[p]), Some((2, 9, p.into())));
        assert_eq!(hit((1, 3), &[p]), Some((2, 9, p.into())));
        assert_eq!(hit((2, 3), &[p]), Some((2, 7, p.into())));
        // Rows that join to no file stay text.
        assert_eq!(hit((1, 3), &[]), None);
    }

    #[test]
    fn network_and_device_paths_are_never_asked_about() {
        for path in [
            r"\\server\share\a.png",
            r"//server/share/a.png",
            r"\\?\C:\a.png",
            r"\\.\C:\a.png",
            r"//?/C:/a.png",
            r"\\?\UNC\server\share\a.png",
            r"\\server\C:\a.png",
            "file://server/share/a.png",
        ] {
            for windows in [true, false] {
                assert!(!local_path(path, windows), "{path}");
                for line in [path.to_string(), format!("see `{path}`")] {
                    for x in 0..line.len() {
                        let (hit, asked) = find(&[&line], (0, x), windows, &[]);
                        assert!(hit.is_none() && asked.is_empty(), "{line}: {asked:?}");
                    }
                }
            }
        }
        // Relative paths, streams, patterns and URLs are not asked about.
        for (path, windows) in [
            (r"C:a.png", true),
            (r"C:\a.txt:b.png", true),
            (r"C:\*.png", true),
            (r".\shots\a.png", true),
            ("./shots/a.png", false),
            ("~/shots/a.png", false),
            ("shots/a.png", false),
            ("host:/shots/a.png", false),
            ("https://x.y/a.png", false),
        ] {
            for x in 0..path.len() {
                assert!(find(&[path], (0, x), windows, &[]).1.is_empty(), "{path}");
            }
        }
    }

    #[test]
    fn image_path_checks_are_bounded() {
        let line = format!("C:\\a{}", " b.png".repeat(100));
        let (hit, asked) = find(&[&line, &line, &line], (1, 5), true, &[]);
        assert_eq!((hit, asked.len()), (None, PATH_CHECKS));
    }

    #[test]
    fn file_urls_round_trip() {
        assert_eq!(
            file_url(r"C:\my shots\100%#1.png", true),
            "file:///C:/my%20shots/100%25%231.png"
        );
        for (p, windows) in [
            (r"C:\my shots\絵 & (1)+%20;#.png", true),
            ("/tmp/a b/絵?#%41\\x.png", false),
        ] {
            let want = if windows {
                p.replace('\\', "/")
            } else {
                p.to_string()
            };
            let url = file_url(p, windows);
            assert!(url.is_ascii() && openable(&url));
            assert_eq!(file_url_path(&url), Some(want));
        }
    }

    #[test]
    fn launchable_names() {
        assert!(launches("/tmp/x.command"));
        assert!(launches("/Applications/Calculator.app/"));
        assert!(launches("C:\\Users\\me\\setup.EXE"));
        assert!(launches("/tmp/go.webloc"));
        assert!(!launches("/Users/me/notes.txt"));
        assert!(!launches("/tmp/README"));
        assert!(!launches("/tmp/.bash"));
        assert!(!launches("/tmp/dir.d/readme"));
    }
}
