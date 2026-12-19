//! A pane's images (card #288): inline images (OSC 1337, OSC 7879, image
//! paths printed as text) and Kitty graphics, and where they sit on screen.
//!
//! Like Go suzuri (tab.ingestImages, kittyGfxState):
//! - an inline image goes under the latest output on the main screen, as a
//!   block of rows plus a caption row, at most 8 per pane; full-screen apps
//!   get none;
//! - a Kitty image shows at the cursor, at most 16 per pane.
//!
//! On the main screen an image is anchored by a mark in its top-left cell
//! (Engine::mark_cursor), so it scrolls and clears with the text around it.
//! In a full-screen app it is anchored to the screen row and dropped when
//! the app leaves the alternate screen.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use crate::input;
use crate::protocols::{KittyPlace, MAX_IMAGE_BYTES};

const MAX_INLINE: usize = 8;
const MAX_KITTY: usize = 16;
/// Rows above the view still scanned for marks: an image's top may be above
/// the view while its lower part shows (Go caps a block at 40 rows).
pub const MARK_REACH: usize = 64;

/// Image bytes for the UI, sent once per image.
#[derive(Debug, Clone, PartialEq)]
pub struct ImageData {
    pub id: u32,
    /// The file name or path shown in the caption and the large view.
    pub name: String,
    /// The file it came from, when known (open on click).
    pub path: Option<String>,
    /// 100: an encoded file (PNG, JPEG, GIF, WebP); 24 or 32: raw RGB/RGBA.
    pub format: u32,
    pub width: u32,
    pub height: u32,
    /// zlib (Kitty o=z).
    pub compressed: bool,
    pub data: Vec<u8>,
}

/// One image on screen, for the UI to draw over the cells.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placement {
    pub image: u32,
    /// Top-left cell; row is relative to the view's top and may be negative.
    pub row: i32,
    pub col: u16,
    pub cols: u32,
    pub rows: u32,
    pub z: i32,
    /// Source crop in pixels (w/h 0: all of it).
    pub crop: (u32, u32, u32, u32),
    /// An inline image (caption below, click to enlarge).
    pub inline: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Anchor {
    /// A mark in the grid, with this tag.
    Mark(u32),
    /// A screen row and column in the alternate screen.
    Screen(u16, u16),
}

#[derive(Debug)]
struct Shown {
    image: u32,
    anchor: Anchor,
    cols: u32,
    rows: u32,
    z: i32,
    crop: (u32, u32, u32, u32),
    inline: bool,
}

#[derive(Default)]
pub struct Images {
    next: u32,
    /// Inline images, oldest first: (image id, canonical key).
    inline: Vec<(u32, String)>,
    /// Kitty image id -> our image id, oldest first.
    kitty: Vec<(u32, u32, u32, u32)>,
    shown: Vec<Shown>,
    last: Vec<Placement>,
}

/// What a change to the store asks the pane to send.
#[derive(Debug, Default, PartialEq)]
pub struct Changes {
    pub data: Vec<ImageData>,
    pub dropped: Vec<u32>,
}

impl Images {
    pub fn is_empty(&self) -> bool {
        self.shown.is_empty()
    }

    fn id(&mut self) -> u32 {
        self.next += 1;
        self.next
    }

    /// An inline image placed at a new mark; returns its id. Same file again
    /// moves it to the newest place (Go imageStore.addAt).
    pub fn add_inline(
        &mut self,
        key: &str,
        mark: u32,
        cols: u32,
        rows: u32,
        out: &mut Changes,
    ) -> u32 {
        let canon = canon_key(key);
        if let Some(at) = self.inline.iter().position(|(_, k)| *k == canon) {
            let (old, _) = self.inline.remove(at);
            self.forget(old, out);
        }
        let id = self.id();
        self.inline.push((id, canon));
        self.shown.push(Shown {
            image: id,
            anchor: Anchor::Mark(mark),
            cols,
            rows,
            z: 0,
            crop: (0, 0, 0, 0),
            inline: true,
        });
        while self.inline.len() > MAX_INLINE {
            let (old, _) = self.inline.remove(0);
            self.forget(old, out);
        }
        id
    }

    /// A Kitty image arrived: (our id, whether it replaced one).
    pub fn kitty_image(&mut self, kid: u32, width: u32, height: u32, out: &mut Changes) -> u32 {
        if let Some(at) = self.kitty.iter().position(|k| k.0 == kid) {
            let (_, old, _, _) = self.kitty.remove(at);
            self.forget(old, out);
        }
        let id = self.id();
        self.kitty.push((kid, id, width, height));
        while self.kitty.len() > MAX_KITTY {
            let (_, old, _, _) = self.kitty.remove(0);
            self.forget(old, out);
        }
        id
    }

    /// Show Kitty image `kid` (a=T or a=p), replacing its other placement.
    /// `mark` on the main screen, else the screen cell.
    pub fn kitty_place(
        &mut self,
        kid: u32,
        place: KittyPlace,
        mark: Option<u32>,
        cell: (u16, u16),
    ) {
        let Some(&(_, id, _, _)) = self.kitty.iter().find(|k| k.0 == kid) else {
            return;
        };
        self.shown.retain(|s| s.image != id);
        let anchor = match mark {
            Some(t) => Anchor::Mark(t),
            None => Anchor::Screen(cell.1, cell.0),
        };
        self.shown.push(Shown {
            image: id,
            anchor,
            cols: place.cols,
            rows: place.rows,
            z: place.z,
            crop: (place.x, place.y, place.w, place.h),
            inline: false,
        });
    }

    /// Remove only the placement so a later a=p can reuse the same bitmap.
    pub fn kitty_unplace(&mut self, kid: u32) {
        if let Some(&(_, id, _, _)) = self.kitty.iter().find(|k| k.0 == kid) {
            self.shown.retain(|s| s.image != id);
        }
    }

    /// Kitty a=d: one image (by Kitty id) or all of them.
    pub fn kitty_delete(&mut self, kid: Option<u32>, out: &mut Changes) {
        let gone: Vec<u32> = self
            .kitty
            .iter()
            .filter(|k| kid.is_none_or(|kid| k.0 == kid))
            .map(|k| k.1)
            .collect();
        self.kitty.retain(|k| !gone.contains(&k.1));
        for id in gone {
            self.forget(id, out);
        }
    }

    fn forget(&mut self, id: u32, out: &mut Changes) {
        self.shown.retain(|s| s.image != id);
        out.data.retain(|d| d.id != id);
        out.dropped.push(id);
    }

    /// The images on screen now, from the engine's marks. Screen-anchored
    /// ones go once the alternate screen is left. Some only when it changed
    /// since the last call.
    pub fn placements(&mut self, marks: &[(u32, i32, u16)], alt: bool) -> Option<Vec<Placement>> {
        if !alt {
            self.shown
                .retain(|s| !matches!(s.anchor, Anchor::Screen(..)));
        }
        let mut now = Vec::new();
        for s in &self.shown {
            let (row, col) = match s.anchor {
                Anchor::Mark(tag) => match marks.iter().find(|m| m.0 == tag) {
                    Some(&(_, row, col)) => (row, col),
                    None => continue,
                },
                Anchor::Screen(row, col) => (row as i32, col),
            };
            if row + (s.rows as i32) <= 0 {
                continue;
            }
            now.push(Placement {
                image: s.image,
                row,
                col,
                cols: s.cols,
                rows: s.rows,
                z: s.z,
                crop: s.crop,
                inline: s.inline,
            });
        }
        if now == self.last {
            return None;
        }
        self.last = now.clone();
        Some(now)
    }

    /// The next mark tag (shares the id counter, so tags never repeat).
    pub fn tag(&mut self) -> u32 {
        self.id()
    }
}

fn canon_key(key: &str) -> String {
    let p = Path::new(key);
    let clean: PathBuf = p.components().collect();
    clean.to_string_lossy().to_lowercase()
}

/// Rows and columns an inline image takes (Go tab.ingestImages and
/// scrollback.pushImage): shown at its own size when it fits the pane's
/// width (at most 2400 px) and 39 rows, else scaled down; at least 2 rows.
/// The caption row comes on top of `rows`.
pub fn inline_cells(px: (u32, u32), cell: (u32, u32), pane_cols: u32) -> (u32, u32) {
    let (cw, ch) = (cell.0.max(1), cell.1.max(1));
    let cols = if pane_cols < 20 { 80 } else { pane_cols };
    let max_w = (cols * cw).min(2400);
    // Go caps the height at 64 rows, then the block (with its caption) at
    // 40: scale to 39 so the image keeps its shape.
    let max_h = 39 * ch;
    let (dw, dh) = fit(px.0, px.1, max_w, max_h);
    let rows = dh.div_ceil(ch).clamp(2, 39);
    let cols = dw.div_ceil(cw).clamp(1, cols);
    (cols, rows)
}

fn fit(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if w == 0 || h == 0 {
        return (max_w.min(320), max_h.min(240));
    }
    if w <= max_w && h <= max_h {
        return (w, h);
    }
    let s = (max_w as f64 / w as f64).min(max_h as f64 / h as f64);
    (
        ((w as f64 * s) as u32).max(1),
        ((h as f64 * s) as u32).max(1),
    )
}

/// The pixel size of an encoded image, from its header.
pub fn pixel_size(data: &[u8]) -> Option<(u32, u32)> {
    let s = imagesize::blob_size(data).ok()?;
    Some((s.width as u32, s.height as u32))
}

/// Find an image path printed by a program (Go resolveImagePath): as given,
/// under the pane's folder, under ~/.grok, and Grok's session folders.
pub fn resolve_path(cwd: Option<&Path>, home: Option<&Path>, reference: &str) -> Option<PathBuf> {
    let mut r = reference.trim().to_string();
    if r.is_empty() {
        return None;
    }
    if r.to_ascii_lowercase().starts_with("file:") {
        r = file_uri_path(&r)?;
    }
    let r = fix_grok_session_path(&r);
    let mut tries = vec![PathBuf::from(&r)];
    let rp = Path::new(&r);
    if let Some(cwd) = cwd.filter(|_| !rp.is_absolute()) {
        tries.push(cwd.join(rp));
    }
    if let Some(home) = home {
        tries.push(home.join(".grok").join(rp));
    }
    if let Some(hit) = tries.into_iter().find(|p| p.is_file()) {
        return Some(hit);
    }
    let sessions = home?.join(".grok").join("sessions");
    if let Some((uuid, base)) = session_image(&r) {
        let hit = std::fs::read_dir(&sessions)
            .ok()?
            .flatten()
            .map(|e| e.path().join(&uuid).join("images").join(&base))
            .find(|p| p.is_file());
        if hit.is_some() {
            return hit;
        }
    }
    let base = rp.file_name()?.to_string_lossy().into_owned();
    is_image_name(&base)
        .then(|| find_under(&sessions, &base, 5))
        .flatten()
}

fn file_uri_path(u: &str) -> Option<String> {
    let rest = &u[5..];
    let rest = rest
        .strip_prefix("//")
        .map(|r| r.find('/').map_or("", |i| &r[i..]))
        .unwrap_or(rest);
    let mut out = Vec::new();
    let b = rest.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) = u8::from_str_radix(&rest[i + 1..i + 3], 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    let s = String::from_utf8(out).ok()?;
    // file:///C:/x -> C:/x
    let s = match s.as_bytes() {
        [b'/', d, b':', ..] if d.is_ascii_alphabetic() => s[1..].to_string(),
        _ => s,
    };
    (!s.is_empty()).then_some(s)
}

fn uuid_at(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let shape = [8, 4, 4, 4, 12];
    'outer: for start in 0..b.len() {
        let mut i = start;
        for (n, len) in shape.iter().enumerate() {
            for _ in 0..*len {
                if !b.get(i).is_some_and(|c| c.is_ascii_hexdigit()) {
                    continue 'outer;
                }
                i += 1;
            }
            if n < 4 {
                if b.get(i) != Some(&b'-') {
                    continue 'outer;
                }
                i += 1;
            }
        }
        return Some(start);
    }
    None
}

/// …<uuid>/images/<file> -> (uuid, file) (Go reSessionImage).
fn session_image(r: &str) -> Option<(String, String)> {
    let start = uuid_at(r)?;
    let uuid = &r[start..start + 36];
    let rest = r[start + 36..].trim_start_matches(['\\', '/']);
    let rest = rest
        .strip_prefix("images")
        .or_else(|| rest.strip_prefix("IMAGES"))?;
    let file = rest.trim_start_matches(['\\', '/']);
    (!file.is_empty() && !file.contains(['\\', '/'])).then(|| (uuid.to_string(), file.to_string()))
}

/// Grok prints `…\.grok\sessions\C:\Users\…\proj\<uuid>\images\1.jpg`; the
/// folder is the workspace path encoded (Go fixGrokSessionDisplayPath).
fn fix_grok_session_path(p: &str) -> String {
    let q = p.replace('/', "\\");
    let marker = ".grok\\sessions\\";
    let Some(i) = q.to_lowercase().find(marker) else {
        return p.to_string();
    };
    let (prefix, rest) = q.split_at(i + marker.len());
    let Some((uuid, file)) = session_image(rest) else {
        return p.to_string();
    };
    let Some(j) = rest.to_lowercase().find(&uuid.to_lowercase()) else {
        return p.to_string();
    };
    let ws = rest[..j].trim_end_matches('\\');
    if ws.is_empty() {
        return p.to_string();
    }
    let enc = ws.replace('\\', "%5C").replace(':', "%3A");
    format!("{prefix}{enc}\\{uuid}\\images\\{file}")
}

fn is_image_name(n: &str) -> bool {
    let n = n.to_ascii_lowercase();
    [".png", ".jpg", ".jpeg", ".gif", ".webp"]
        .iter()
        .any(|e| n.ends_with(e))
}

fn find_under(root: &Path, base: &str, depth: usize) -> Option<PathBuf> {
    let mut stack = vec![(root.to_path_buf(), 0)];
    while let Some((dir, d)) = stack.pop() {
        for e in std::fs::read_dir(&dir).ok()?.flatten() {
            let p = e.path();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                if d + 1 < depth {
                    stack.push((p, d + 1));
                }
            } else if e.file_name().to_string_lossy().eq_ignore_ascii_case(base) {
                return Some(p);
            }
        }
    }
    None
}

/// Read an image file, at most Go's 12 MiB.
pub fn read_image(path: &Path) -> Option<Vec<u8>> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() as usize > MAX_IMAGE_BYTES {
        return None;
    }
    std::fs::read(path).ok()
}

/// Why an image file named by a link is not shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFileError {
    /// Not an image's name, or a link to a file that is none.
    NotImage,
    /// A network or device path, or a link that leads to one. Never opened.
    NotLocal,
    /// On a share of another computer's that has a drive letter or is mounted
    /// in a folder. Never opened here.
    NetworkDrive,
    /// No such file, not a regular file, or not readable.
    Missing,
    /// Over 12 MiB.
    TooLarge,
}

/// The real path of the image file `path` names: absolute, on this computer,
/// a regular file with an image's extension. A network or device path is
/// refused before any file call, and links are followed one step at a time so
/// that one leading to a share is refused before the share is reached.
pub fn local_image(path: &str) -> Result<PathBuf, ImageFileError> {
    use ImageFileError::*;
    let slash = |c: Option<&u8>| matches!(c, Some(b'/' | b'\\'));
    let b = path.as_bytes();
    if slash(b.first()) && slash(b.get(1)) {
        return Err(NotLocal);
    }
    if !input::local_path(path, cfg!(windows)) || !has_image_ext(Path::new(path)) {
        return Err(NotImage);
    }
    let shares = Shares::now().ok_or(NotLocal)?;
    let linkless = follow_links(Path::new(path), &shares)?;
    // No link is left in it, so this reaches nothing new: it gives the name
    // as the disk has it (case, 8.3 names).
    let real = std::fs::canonicalize(&linkless).map_err(|_| Missing)?;
    split_local(&real, &shares)?;
    if !has_image_ext(&real) {
        return Err(NotImage);
    }
    match std::fs::symlink_metadata(&real) {
        Ok(m) if m.is_file() => Ok(real),
        _ => Err(Missing),
    }
}

/// The bytes of the image file `path` names ([`local_image`]).
pub fn read_local_image(path: &str) -> Result<Vec<u8>, ImageFileError> {
    use std::io::Read;
    let real = local_image(path)?;
    let file = std::fs::File::open(&real).map_err(|_| ImageFileError::Missing)?;
    let mut data = Vec::new();
    // One byte past the limit tells a file that is too large, also one that
    // grows while it is read.
    file.take(MAX_IMAGE_BYTES as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|_| ImageFileError::Missing)?;
    if data.len() > MAX_IMAGE_BYTES {
        return Err(ImageFileError::TooLarge);
    }
    Ok(data)
}

fn has_image_ext(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| input::IMAGE_EXTS.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

/// An absolute path's root and the names under it; an error when it is not on
/// a local disk.
fn split_local<'a>(
    p: &'a Path,
    shares: &Shares,
) -> Result<(PathBuf, Vec<Component<'a>>), ImageFileError> {
    let mut parts = p.components();
    #[cfg(windows)]
    let root = {
        use std::path::Prefix;
        let Some(Component::Prefix(pre)) = parts.next() else {
            return Err(ImageFileError::NotLocal);
        };
        let (Prefix::Disk(d) | Prefix::VerbatimDisk(d)) = pre.kind() else {
            return Err(ImageFileError::NotLocal);
        };
        let root = format!("{}:\\", d as char);
        shares.drive(&root)?;
        PathBuf::from(root)
    };
    #[cfg(not(windows))]
    let root = PathBuf::from("/");
    if parts.next() != Some(Component::RootDir) {
        return Err(ImageFileError::NotLocal);
    }
    let names: Vec<_> = parts.collect();
    // The automounter's folders: a name in them is another computer.
    #[cfg(not(windows))]
    if let Some(Component::Normal(n)) = names.first()
        && (n.eq_ignore_ascii_case("net") || n.eq_ignore_ascii_case("Network"))
    {
        return Err(ImageFileError::NotLocal);
    }
    #[cfg(not(windows))]
    if shares.0.iter().any(|s| under(p, s)) {
        return Err(ImageFileError::NetworkDrive);
    }
    Ok((root, names))
}

/// Where other computers' disks are on this one, as the system lists them:
/// no share is asked. Windows is asked by drive letter, the others once for
/// the folders they are mounted in.
#[cfg(windows)]
struct Shares;

#[cfg(windows)]
impl Shares {
    fn now() -> Option<Shares> {
        Some(Shares)
    }

    /// Whether a drive (`C:\`) is a disk of this computer.
    fn drive(&self, root: &str) -> Result<(), ImageFileError> {
        use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
        let wide: Vec<u16> = root.encode_utf16().chain([0]).collect();
        // SAFETY: a NUL-terminated string that outlives the call.
        match unsafe { GetDriveTypeW(wide.as_ptr()) } {
            // DRIVE_REMOVABLE, DRIVE_FIXED, DRIVE_CDROM, DRIVE_RAMDISK (winbase.h).
            2 | 3 | 5 | 6 => Ok(()),
            // DRIVE_NO_ROOT_DIR: a drive that was taken out.
            1 => Err(ImageFileError::Missing),
            // DRIVE_REMOTE, or one it can't tell.
            _ => Err(ImageFileError::NetworkDrive),
        }
    }
}

#[cfg(not(windows))]
struct Shares(Vec<PathBuf>);

#[cfg(target_os = "macos")]
impl Shares {
    fn now() -> Option<Shares> {
        use std::os::unix::ffi::OsStrExt;
        // MNT_NOWAIT: from the system's own table, asking no disk.
        // SAFETY: a null buffer asks for the count alone.
        let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
        // Room for a few mounted since the count.
        let room = usize::try_from(count).ok()? + 8;
        // SAFETY: statfs is plain numbers and byte arrays; zero is a value.
        let mut table: Vec<libc::statfs> = vec![unsafe { std::mem::zeroed() }; room];
        let bytes = libc::c_int::try_from(room * std::mem::size_of::<libc::statfs>()).ok()?;
        // SAFETY: the buffer is `bytes` long.
        let got = unsafe { libc::getfsstat(table.as_mut_ptr(), bytes, libc::MNT_NOWAIT) };
        let remote = table
            .iter()
            .take(usize::try_from(got).ok()?)
            .filter(|m| m.f_flags & (libc::MNT_LOCAL as u32) == 0);
        Some(Shares(
            remote
                .map(|m| {
                    // SAFETY: the system ends the name with a NUL.
                    let name = unsafe { std::ffi::CStr::from_ptr(m.f_mntonname.as_ptr()) };
                    PathBuf::from(std::ffi::OsStr::from_bytes(name.to_bytes()))
                })
                .collect(),
        ))
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
impl Shares {
    fn now() -> Option<Shares> {
        const REMOTE: [&str; 8] = [
            "nfs",
            "cifs",
            "smb",
            "afs",
            "9p",
            "ceph",
            "autofs",
            "fuse.sshfs",
        ];
        let table = std::fs::read_to_string("/proc/self/mounts").ok()?;
        let mounts = table.lines().filter_map(|line| {
            let mut part = line.split(' ').skip(1);
            let (place, kind) = (part.next()?, part.next()?);
            let remote = REMOTE.iter().any(|r| kind.starts_with(r));
            remote.then(|| PathBuf::from(place.replace("\\040", " ")))
        });
        Some(Shares(mounts.collect()))
    }
}

/// Whether `path` is `mount` or in it, in any letter case: a Mac's disk takes
/// `/volumes/share` for `/Volumes/Share`.
#[cfg(any(not(windows), test))]
fn under(path: &Path, mount: &Path) -> bool {
    let names = |p: &Path| {
        p.components()
            .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
            .collect::<Vec<_>>()
    };
    names(path).starts_with(&names(mount))
}

/// `path` with every link in it followed, looking at one name at a time and
/// never through a link: each target is checked before it is touched.
fn follow_links(path: &Path, shares: &Shares) -> Result<PathBuf, ImageFileError> {
    use ImageFileError::{Missing, NotLocal};
    // Windows takes `..` out of a path before it looks at the disk, and may
    // turn a device's name (NUL) into a device path.
    #[cfg(windows)]
    let path = &std::path::absolute(path).map_err(|_| Missing)?;
    let (mut at, names) = split_local(path, shares)?;
    // Names still to walk, the next one last.
    let mut todo: Vec<OsString> = Vec::new();
    let push = |todo: &mut Vec<OsString>, names: Vec<Component>| {
        todo.extend(names.iter().rev().map(|c| c.as_os_str().to_os_string()))
    };
    push(&mut todo, names);
    let mut links = 0;
    while let Some(name) = todo.pop() {
        if name == "." {
            continue;
        }
        if name == ".." {
            at.pop();
            continue;
        }
        let next = at.join(&name);
        // Again for a name reached by `..` or a relative link.
        #[cfg(not(windows))]
        split_local(&next, shares)?;
        let meta = std::fs::symlink_metadata(&next).map_err(|_| Missing)?;
        // On Windows junctions are links here too.
        if !meta.file_type().is_symlink() {
            at = next;
            continue;
        }
        links += 1;
        if links > 32 {
            return Err(Missing);
        }
        let to = std::fs::read_link(&next).map_err(|_| Missing)?;
        let parts: Vec<_> = to.components().collect();
        match parts.first() {
            // `\x` on Windows: from the root of the same drive.
            Some(Component::RootDir) if cfg!(windows) => {
                at = at.ancestors().last().unwrap_or(&at).to_path_buf();
                push(&mut todo, parts[1..].to_vec());
            }
            Some(Component::Prefix(_) | Component::RootDir) => {
                let (root, names) = split_local(&to, shares).map_err(|_| NotLocal)?;
                at = root;
                push(&mut todo, names);
            }
            _ => push(&mut todo, parts),
        }
    }
    Ok(at)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An empty folder of this test's own, gone after it.
    struct Folder(PathBuf);
    impl Folder {
        fn new(tag: &str) -> Folder {
            let p = std::env::temp_dir().join(format!("rsz-img-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Folder(p)
        }
        fn path(&self, name: &str) -> String {
            self.0.join(name).to_str().unwrap().to_string()
        }
        fn file(&self, name: &str, data: &[u8]) -> String {
            std::fs::write(self.path(name), data).unwrap();
            self.path(name)
        }
    }
    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn local_images_are_read() {
        use ImageFileError::*;
        let d = Folder::new("read");
        let a = d.file("a b.PNG", b"data");
        assert_eq!(read_local_image(&a).unwrap(), b"data");
        assert_eq!(read_local_image(&d.path("none.png")), Err(Missing));
        std::fs::create_dir(d.path("dir.png")).unwrap();
        assert_eq!(read_local_image(&d.path("dir.png")), Err(Missing));
        assert_eq!(
            read_local_image(&d.path("dir.png/../a b.PNG")).unwrap(),
            b"data"
        );
        assert_eq!(read_local_image(&d.file("a.txt", b"x")), Err(NotImage));
        assert_eq!(read_local_image("a.png"), Err(NotImage));
        let max = d.file("max.png", &vec![0; MAX_IMAGE_BYTES]);
        assert_eq!(read_local_image(&max).unwrap().len(), MAX_IMAGE_BYTES);
        let big = d.file("big.png", &vec![0; MAX_IMAGE_BYTES + 1]);
        assert_eq!(read_local_image(&big), Err(TooLarge));
        // It is still a link: the click says why it does not show.
        assert!(local_image(&big).is_ok());
    }

    #[test]
    fn network_images_are_refused() {
        for p in [
            r"\\127.0.0.1\c$\a.png",
            "//127.0.0.1/c$/a.png",
            r"\/127.0.0.1\c$\a.png",
            r"\\?\C:\a.png",
            r"\\.\C:\a.png",
        ] {
            assert_eq!(local_image(p), Err(ImageFileError::NotLocal), "{p}");
            assert_eq!(read_local_image(p), Err(ImageFileError::NotLocal), "{p}");
        }
        // What a link's target is put through.
        #[cfg(windows)]
        let targets = [
            r"\\server\share\x",
            r"\\?\UNC\server\share\x",
            r"\\?\Volume{0}\x",
            r"C:x",
        ];
        #[cfg(not(windows))]
        let targets = ["/net/server/x", "/Network/server/x"];
        for p in targets {
            assert_eq!(
                split_local(Path::new(p), &Shares::now().unwrap()),
                Err(ImageFileError::NotLocal),
                "{p}"
            );
        }
    }

    #[test]
    fn a_share_is_known_in_any_letter_case() {
        let share = Path::new("/Volumes/Share");
        for p in [
            "/Volumes/Share",
            "/Volumes/Share/a.png",
            "/volumes/share/a.png",
        ] {
            assert!(under(Path::new(p), share), "{p}");
        }
        for p in ["/Volumes/Shared/a.png", "/Volumes/a.png", "/Share/a.png"] {
            assert!(!under(Path::new(p), share), "{p}");
        }
        #[cfg(not(windows))]
        assert_eq!(
            split_local(
                Path::new("/volumes/share/a.png"),
                &Shares(vec![share.into()])
            ),
            Err(ImageFileError::NetworkDrive)
        );
    }

    /// Windows: a junction needs no special right.
    #[cfg(windows)]
    #[test]
    fn links_to_images_are_followed() {
        let d = Folder::new("junction");
        std::fs::create_dir(d.path("real")).unwrap();
        d.file(r"real\a.png", b"data");
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .args([d.path("link"), d.path("real")])
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
        assert_eq!(read_local_image(&d.path(r"link\a.png")).unwrap(), b"data");
        let real = local_image(&d.path(r"link\a.png")).unwrap();
        assert!(real.ends_with(r"real\a.png"), "{real:?}");
        // A symlink to a share, where this account may make one.
        let share = r"\\127.0.0.1\none\a.png";
        match std::os::windows::fs::symlink_file(share, d.path("s.png")) {
            Ok(()) => {
                assert_eq!(local_image(&d.path("s.png")), Err(ImageFileError::NotLocal))
            }
            Err(e) => eprintln!("a link to a share was not tried: {e}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn links_to_images_are_followed() {
        use ImageFileError::*;
        use std::os::unix::fs::symlink;
        let d = Folder::new("links");
        let a = d.file("a.png", b"data");
        let t = d.file("a.txt", b"text");
        symlink(&a, d.path("abs.png")).unwrap();
        symlink("a.png", d.path("rel.png")).unwrap();
        symlink(&t, d.path("text.png")).unwrap();
        symlink("loop.png", d.path("loop.png")).unwrap();
        symlink("/net/server/a.png", d.path("net.png")).unwrap();
        assert_eq!(read_local_image(&d.path("abs.png")).unwrap(), b"data");
        assert_eq!(read_local_image(&d.path("rel.png")).unwrap(), b"data");
        assert_eq!(read_local_image(&d.path("text.png")), Err(NotImage));
        assert_eq!(read_local_image(&d.path("loop.png")), Err(Missing));
        assert_eq!(read_local_image(&d.path("net.png")), Err(NotLocal));
    }

    #[test]
    fn sizes_like_go() {
        // 9x18 cells, 100 columns: a 300x100 image keeps its size.
        assert_eq!(inline_cells((300, 100), (9, 18), 100), (34, 6));
        // A 4000x4000 image scales to the 39-row cap, keeping its shape.
        assert_eq!(inline_cells((4000, 4000), (9, 18), 100), (78, 39));
        // A tiny one still takes two rows.
        assert_eq!(inline_cells((10, 10), (9, 18), 100).1, 2);
    }

    #[test]
    fn same_file_moves_and_caps() {
        let mut im = Images::default();
        let mut ch = Changes::default();
        let a = im.add_inline("/tmp/a.png", 100, 4, 2, &mut ch);
        let b = im.add_inline("/tmp/./A.png", 101, 4, 2, &mut ch);
        assert_eq!(ch.dropped, vec![a]);
        assert_ne!(a, b);
        for i in 0..10 {
            im.add_inline(&format!("/tmp/{i}.png"), 200 + i, 4, 2, &mut ch);
        }
        assert_eq!(im.inline.len(), MAX_INLINE);
        assert!(ch.dropped.contains(&b));
    }

    #[test]
    fn placements_follow_marks_and_alt_screen() {
        let mut im = Images::default();
        let mut ch = Changes::default();
        let a = im.add_inline("/a.png", 7, 4, 3, &mut ch);
        let p = im.placements(&[(7, 5, 0)], false).unwrap();
        assert_eq!((p[0].image, p[0].row), (a, 5));
        assert!(im.placements(&[(7, 5, 0)], false).is_none());
        // Scrolled so its bottom row is just off the top: gone.
        assert!(im.placements(&[(7, -3, 0)], false).unwrap().is_empty());
        let k = im.kitty_image(9, 10, 10, &mut ch);
        im.kitty_place(
            9,
            KittyPlace {
                cols: 2,
                rows: 2,
                ..Default::default()
            },
            None,
            (3, 4),
        );
        let p = im.placements(&[], true).unwrap();
        assert_eq!((p[0].image, p[0].row, p[0].col), (k, 4, 3));
        assert!(im.placements(&[], false).unwrap().is_empty());
    }

    #[test]
    fn grok_paths() {
        assert_eq!(
            fix_grok_session_path(
                r"C:\Users\me\.grok\sessions\C:\Users\me\proj\0123abcd-0000-1111-2222-333344445555\images\1.jpg"
            ),
            r"C:\Users\me\.grok\sessions\C%3A%5CUsers%5Cme%5Cproj\0123abcd-0000-1111-2222-333344445555\images\1.jpg"
        );
        assert_eq!(
            file_uri_path("file:///tmp/a%20b.png").as_deref(),
            Some("/tmp/a b.png")
        );
        assert_eq!(
            file_uri_path("file:///C:/x.png").as_deref(),
            Some("C:/x.png")
        );
    }
}
