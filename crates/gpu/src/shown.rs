//! Whether the painter's frames reach the screen (horton#1927).
//!
//! A painter can start, take every frame and present it, and still show
//! nothing: its view hidden behind something, a drawable the display never
//! hands out, a visual the system never composes. None of that is an error
//! wgpu reports, so without a look at what the window shows the page would
//! stay see-through over nothing: black terminals that seem to take no
//! typing. [`Watch`] is the render thread's watch for that, apart from wgpu
//! so it can be tested with a stand-in painter:
//!
//! - **No first frame.** The painter has had something to draw (the window
//!   can be seen, the page has sent a style and a size, and at least one
//!   pane is placed) for [`FIRST_FRAME`] without ever getting a frame on
//!   screen: it fails. Time while it has nothing to draw, or the window is
//!   hidden or covered, does not count, so a minimized window is never a
//!   failure (the drawable timeouts of [`crate::render`] stay harmless).
//! - **Frames drawn but not seen** (where the system lets the painter read
//!   its own window back: Windows). Once frames are presented, the painter
//!   compares what it drew with what the window shows ([`compare`]).
//!   [`MISSING_LOOKS`] looks that find the bare window in place of its
//!   pixels, or solid black over them (an opaque canvas of the page's,
//!   horton#1929), with none that found them, fail it. Nothing else
//!   counts: a dialog dimming the page, or another web view over a hidden
//!   one, hides the painter's pixels on a healthy computer too. A look that
//!   cannot tell (that, or the terminal has no text yet to tell its dark
//!   ground from a black cover, the window is minimized, the read-back
//!   failed) tries again later; after [`MAX_LOOKS`] it stops looking.
//!
//! Either failure goes the usual way: the window hands painting back to the
//! page (host's `gpu-failed`). With checks off ([`Watch::new`]), as when
//! native painting was forced by hand, it never fails the painter.

use std::time::{Duration, Instant};

/// How long the painter may have something to draw without one frame on
/// screen. Generous: a discrete GPU's first drawable took 1.3 s, and once
/// 8 s, on a busy PC (horton#1927).
pub(crate) const FIRST_FRAME: Duration = Duration::from_secs(12);

/// The first look at the window, after the first frame is on screen: long
/// enough for the system to compose it.
#[cfg_attr(not(all(painter, windows)), allow(dead_code))]
pub(crate) const FIRST_LOOK: Duration = Duration::from_millis(400);

/// Between looks that could not tell, or found the pixels missing once.
pub(crate) const LOOK_AGAIN: Duration = Duration::from_millis(1500);

/// Looks that could not tell before the painter stops looking.
pub(crate) const MAX_LOOKS: u32 = 12;

/// Looks that found the painter's pixels missing, or covered, before it
/// fails.
pub(crate) const MISSING_LOOKS: u32 = 3;

/// What one look at the window found.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(not(all(painter, windows)), allow(dead_code))]
pub(crate) enum Look {
    /// The window shows the painter's pixels.
    Shown,
    /// It shows the bare window under the painter instead (the share of
    /// the painter's own pixels it does show, 0 to 1).
    Missing(f32),
    /// It shows solid black where the painter drew something brighter, and
    /// that black is not the bare window's.
    Covered,
    /// It cannot tell.
    Unknown,
}

#[derive(Debug)]
pub(crate) struct Watch {
    checks: bool,
    /// Time with something to draw and no frame on screen yet.
    owed: Duration,
    /// Since when it has had something to draw, while it has.
    wanting: Option<Instant>,
    first: Option<Instant>,
    next_look: Option<Instant>,
    looks: u32,
    missing: u32,
    /// A look found the painter's pixels: nothing more to check.
    proven: bool,
}

impl Watch {
    pub(crate) fn new(checks: bool) -> Watch {
        Watch {
            checks,
            owed: Duration::ZERO,
            wanting: None,
            first: None,
            next_look: None,
            looks: 0,
            missing: 0,
            proven: false,
        }
    }

    /// Checks on or off (off: native painting was forced; never fail).
    pub(crate) fn set_checks(&mut self, on: bool) {
        self.checks = on;
    }

    /// Whether it has something to draw now (see the module's notes). Err
    /// with why, once a first frame is overdue.
    pub(crate) fn wants(&mut self, now: Instant, wants: bool) -> Result<(), String> {
        if self.first.is_some() {
            return Ok(());
        }
        match (self.wanting, wants) {
            (None, true) => self.wanting = Some(now),
            (Some(since), false) => {
                self.owed += now.saturating_duration_since(since);
                self.wanting = None;
            }
            _ => {}
        }
        if self.checks && self.overdue(now) {
            return Err(format!(
                "no frame reached the screen in {} s",
                FIRST_FRAME.as_secs()
            ));
        }
        Ok(())
    }

    fn owed_at(&self, now: Instant) -> Duration {
        self.owed
            + self
                .wanting
                .map_or(Duration::ZERO, |s| now.saturating_duration_since(s))
    }

    fn overdue(&self, now: Instant) -> bool {
        self.first.is_none() && self.owed_at(now) >= FIRST_FRAME
    }

    /// When the first frame is due, while one is owed and the clock runs:
    /// the render thread wakes then to check.
    pub(crate) fn due(&self, now: Instant) -> Option<Instant> {
        if !self.checks || self.first.is_some() {
            return None;
        }
        self.wanting?;
        Some(now + FIRST_FRAME.saturating_sub(self.owed_at(now)))
    }

    /// A frame is on screen (presented). The first: since when.
    pub(crate) fn presented(&mut self, now: Instant) -> Option<Duration> {
        if self.first.is_some() {
            return None;
        }
        self.first = Some(now);
        self.next_look = Some(now + FIRST_LOOK);
        let took = self.owed_at(now);
        self.wanting = None;
        Some(took)
    }

    /// When the next look falls due, while looks are still to come: the
    /// render thread draws a frame then to look with, so an idle pane is
    /// looked at too.
    pub(crate) fn next_look(&self) -> Option<Instant> {
        (self.checks && !self.proven && self.looks < MAX_LOOKS)
            .then_some(self.next_look)
            .flatten()
    }

    /// Whether to look at the window with this frame.
    pub(crate) fn look_due(&self, now: Instant) -> bool {
        self.checks
            && !self.proven
            && self.looks < MAX_LOOKS
            && self.next_look.is_some_and(|t| now >= t)
    }

    /// What a look found. Err with why when the painter has failed.
    pub(crate) fn looked(&mut self, now: Instant, look: Look) -> Result<(), String> {
        self.looks += 1;
        self.next_look = Some(now + LOOK_AGAIN);
        let why = match look {
            Look::Shown => {
                self.proven = true;
                return Ok(());
            }
            Look::Unknown => return Ok(()),
            Look::Missing(share) => format!(
                "its frames are drawn but not on screen (the window shows {:.0}% of them)",
                share * 100.0
            ),
            Look::Covered => {
                "its frames are drawn but not on screen (solid black covers them)".to_string()
            }
        };
        self.missing += 1;
        if self.checks && self.missing >= MISSING_LOOKS {
            return Err(why);
        }
        Ok(())
    }

    /// A look found the painter's pixels on screen.
    #[cfg(test)]
    pub(crate) fn proven(&self) -> bool {
        self.proven
    }
}

/// An image to compare: `w` × `h` pixels, 4 bytes each, rows `stride`
/// bytes apart, `bgra` when blue comes first.
#[derive(Clone, Copy)]
#[cfg_attr(not(all(painter, windows)), allow(dead_code))]
pub(crate) struct Image<'a> {
    pub px: &'a [u8],
    pub w: u32,
    pub h: u32,
    pub stride: usize,
    pub bgra: bool,
}

#[cfg_attr(not(all(painter, windows)), allow(dead_code))]
impl Image<'_> {
    fn rgb(&self, x: u32, y: u32) -> Option<[i32; 3]> {
        if x >= self.w || y >= self.h {
            return None;
        }
        let i = y as usize * self.stride + x as usize * 4;
        let p = self.px.get(i..i + 4)?;
        let (r, b) = if self.bgra {
            (p[2], p[0])
        } else {
            (p[0], p[2])
        };
        Some([r as i32, p[1] as i32, b as i32])
    }
}

/// Channels further apart than this differ.
#[cfg_attr(not(all(painter, windows)), allow(dead_code))]
const DIFFER: i32 = 48;
/// Channels this close match.
#[cfg_attr(not(all(painter, windows)), allow(dead_code))]
const MATCH: i32 = 24;
/// Pixels of the painter's that differ from what is under it, at least,
/// for a look to tell.
#[cfg_attr(not(all(painter, windows)), allow(dead_code))]
const TELLING: usize = 200;
/// The share of those the window must show for Shown, and at most shows
/// for Missing; between, it cannot tell (the page's own drawing over the
/// panes, such as the rain, covers some).
#[cfg_attr(not(all(painter, windows)), allow(dead_code))]
const SHOWN_AT: f32 = 0.6;
#[cfg_attr(not(all(painter, windows)), allow(dead_code))]
const MISSING_AT: f32 = 0.15;
/// And the share of them that must show the bare window for Missing.
#[cfg_attr(not(all(painter, windows)), allow(dead_code))]
const BARE_AT: f32 = 0.85;
/// Pixels of the painter's that stand out from a flat sheet (its text, from
/// its ground), at least, to tell its frames from a sheet over them. Low: a
/// short prompt has few.
#[cfg_attr(not(all(painter, windows)), allow(dead_code))]
const INK: usize = 40;
const BLACK: [i32; 3] = [0, 0, 0];
/// Channels this close to black are a black cover's. Tight: a terminal's own
/// dark ground, or its text under a dialog's scrim, is not black.
#[cfg_attr(not(all(painter, windows)), allow(dead_code))]
const SOLID: i32 = 4;

#[cfg_attr(not(all(painter, windows)), allow(dead_code))]
fn near(a: [i32; 3], b: [i32; 3], by: i32) -> bool {
    a.iter().zip(b).all(|(x, y)| (x - y).abs() <= by)
}

/// The commonest colour of `px`, to about 16 levels a channel: the ground,
/// or the sheet, that most of it is.
#[cfg_attr(not(all(painter, windows)), allow(dead_code))]
fn ground(px: &[[i32; 3]]) -> [i32; 3] {
    let mut bins = vec![(0usize, [0usize; 3]); 16 * 16 * 16];
    for p in px {
        let bin = &mut bins[p.iter().fold(0, |i, c| i * 16 + (*c as usize >> 4))];
        bin.0 += 1;
        for (sum, c) in bin.1.iter_mut().zip(p) {
            *sum += *c as usize;
        }
    }
    let (n, sum) = bins.into_iter().max_by_key(|b| b.0).unwrap_or_default();
    sum.map(|c| (c / n.max(1)) as i32)
}

/// Whether the window shows anything but black, anywhere: a read-back that
/// is black all over (a locked session) says nothing about a cover.
#[cfg_attr(not(all(painter, windows)), allow(dead_code))]
fn lit(shown: &Image, step: u32) -> bool {
    (0..shown.h)
        .step_by(step as usize)
        .flat_map(|y| (0..shown.w).step_by(step as usize).map(move |x| (x, y)))
        .filter_map(|(x, y)| shown.rgb(x, y))
        .filter(|s| !near(*s, BLACK, SOLID))
        .nth(INK - 1)
        .is_some()
}

/// Compare what the painter drew (`drawn`, the surface) with what the
/// window shows there (`shown`) and what it shows without the painter
/// (`under`), both window read-backs with the surface's (0, 0) at `at`,
/// in `areas` (the placed panes' fills, surface pixels), sampled every
/// `step` pixels.
///
/// - **Shown:** the pixels that differ from what is under the painter are
///   there, and so is what stands out from the window's commonest colour
///   there: a sheet near the terminal's ground matches the ground, never
///   the text. With nothing standing out, only a ground far from black
///   proves anything.
/// - **Missing:** the bare window is there instead.
/// - **Covered:** black is there instead, with nothing of anyone else's on
///   it (another web view has text of its own; a dialog's dimming leaves
///   some of the painter's).
#[cfg_attr(not(all(painter, windows)), allow(dead_code))]
pub(crate) fn compare(
    drawn: Image,
    shown: Image,
    under: Image,
    at: (i32, i32),
    areas: &[(u32, u32, u32, u32)],
    step: u32,
) -> Look {
    let step = step.max(1);
    // What the painter drew, and what the window shows there.
    let (mut drew, mut shows) = (Vec::new(), Vec::new());
    let (mut telling, mut seen, mut bare) = (0usize, 0usize, 0usize);
    for &(x0, y0, w, h) in areas {
        for y in (y0..y0 + h).step_by(step as usize) {
            for x in (x0..x0 + w).step_by(step as usize) {
                let (sx, sy) = (x as i32 + at.0, y as i32 + at.1);
                if sx < 0 || sy < 0 {
                    continue;
                }
                let (sx, sy) = (sx as u32, sy as u32);
                let (Some(d), Some(s), Some(u)) =
                    (drawn.rgb(x, y), shown.rgb(sx, sy), under.rgb(sx, sy))
                else {
                    continue;
                };
                drew.push(d);
                shows.push(s);
                if !near(d, u, DIFFER) {
                    telling += 1;
                    seen += usize::from(near(d, s, MATCH));
                    bare += usize::from(near(u, s, MATCH));
                }
            }
        }
    }
    let of = |n: usize, all: usize| n as f32 / all.max(1) as f32;
    let pairs = || drew.iter().copied().zip(shows.iter().copied());

    if telling >= TELLING {
        let share = of(seen, telling);
        if share >= SHOWN_AT {
            let sheet = ground(&shows);
            let (mut ink, mut ink_seen) = (0usize, 0usize);
            for (d, s) in pairs().filter(|(d, _)| !near(*d, sheet, DIFFER)) {
                ink += 1;
                ink_seen += usize::from(near(d, s, MATCH));
            }
            let proof = if ink == 0 {
                !near(sheet, BLACK, DIFFER)
            } else {
                ink >= INK && of(ink_seen, ink) >= SHOWN_AT
            };
            if proof {
                return Look::Shown;
            }
        } else if share <= MISSING_AT && of(bare, telling) >= BARE_AT {
            return Look::Missing(share);
        }
    }

    let (mut bright, mut hidden, mut strange) = (0usize, 0usize, 0usize);
    for (d, s) in pairs() {
        let black = near(s, BLACK, SOLID);
        if !near(d, BLACK, DIFFER) {
            bright += 1;
            hidden += usize::from(black);
        }
        // Not the cover's, nor the painter's own (its padding beside it).
        strange += usize::from(!black && !near(d, s, MATCH));
    }
    if bright >= INK && of(hidden, bright) >= BARE_AT && strange < INK && lit(&shown, step) {
        Look::Covered
    } else {
        Look::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    #[test]
    fn a_painter_that_never_presents_fails_once_a_frame_is_overdue() {
        let t0 = Instant::now();
        let mut w = Watch::new(true);
        assert!(w.wants(t0, true).is_ok());
        assert_eq!(w.due(t0), Some(t0 + FIRST_FRAME));
        assert!(w.wants(at(t0, 5_000), true).is_ok());
        let why = w.wants(t0 + FIRST_FRAME, true).unwrap_err();
        assert!(why.contains("no frame reached the screen"), "{why}");
    }

    #[test]
    fn time_with_nothing_to_draw_does_not_count() {
        let t0 = Instant::now();
        let mut w = Watch::new(true);
        w.wants(t0, true).unwrap();
        // Hidden after 8 s, for a minute: the clock stops.
        w.wants(at(t0, 8_000), false).unwrap();
        assert_eq!(w.due(at(t0, 30_000)), None);
        w.wants(at(t0, 68_000), false).unwrap();
        // Shown again: 4 s more is still short of FIRST_FRAME.
        w.wants(at(t0, 68_000), true).unwrap();
        assert!(w.wants(at(t0, 71_000), true).is_ok());
        assert!(w.wants(at(t0, 68_000 + 4_000), true).is_err());
    }

    #[test]
    fn a_first_frame_in_time_stops_the_clock_and_says_how_long() {
        let t0 = Instant::now();
        let mut w = Watch::new(true);
        w.wants(t0, true).unwrap();
        assert_eq!(
            w.presented(at(t0, 1_300)),
            Some(Duration::from_millis(1_300))
        );
        assert_eq!(w.presented(at(t0, 1_400)), None);
        assert!(w.wants(at(t0, 60_000), true).is_ok());
        assert_eq!(w.due(at(t0, 60_000)), None);
    }

    #[test]
    fn forced_never_fails() {
        let t0 = Instant::now();
        let mut w = Watch::new(false);
        w.wants(t0, true).unwrap();
        assert!(w.wants(at(t0, 600_000), true).is_ok());
        assert_eq!(w.due(t0), None);
        w.presented(at(t0, 600_000));
        assert!(!w.look_due(at(t0, 700_000)));
        assert!(w.looked(t0, Look::Missing(0.0)).is_ok());
        assert!(w.looked(t0, Look::Missing(0.0)).is_ok());
    }

    #[test]
    fn frames_not_seen_again_and_again_fail_and_one_sighting_ends_the_looks() {
        let t0 = Instant::now();
        let mut w = Watch::new(true);
        w.wants(t0, true).unwrap();
        w.presented(at(t0, 100));
        assert!(!w.look_due(at(t0, 200)));
        assert!(w.look_due(at(t0, 100) + FIRST_LOOK));
        assert!(w.looked(at(t0, 600), Look::Missing(0.02)).is_ok());
        assert!(w.looked(at(t0, 650), Look::Missing(0.02)).is_ok());
        assert!(!w.look_due(at(t0, 700)));
        let why = w.looked(at(t0, 2_200), Look::Missing(0.0)).unwrap_err();
        assert!(why.contains("not on screen"), "{why}");

        let mut w = Watch::new(true);
        w.presented(t0);
        w.looked(at(t0, 500), Look::Unknown).unwrap();
        w.looked(at(t0, 2_000), Look::Shown).unwrap();
        assert!(w.proven());
        assert!(!w.look_due(at(t0, 60_000)));
    }

    #[test]
    fn looks_that_cannot_tell_stop_after_max_looks() {
        let t0 = Instant::now();
        let mut w = Watch::new(true);
        w.presented(t0);
        let mut t = t0 + FIRST_LOOK;
        for _ in 0..MAX_LOOKS {
            assert!(w.look_due(t));
            w.looked(t, Look::Unknown).unwrap();
            t += LOOK_AGAIN;
        }
        assert!(!w.look_due(t));
    }

    /// A block of ink: its colour, and x, y, w, h.
    type Block = ([u8; 3], (u32, u32, u32, u32));

    /// A w × h image of one colour, with a "glyph" block of another.
    fn img(w: u32, h: u32, bg: [u8; 3], ink: Option<Block>, bgra: bool) -> Vec<u8> {
        let mut px = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let c = match ink {
                    Some((c, (x0, y0, iw, ih)))
                        if x >= x0 && x < x0 + iw && y >= y0 && y < y0 + ih =>
                    {
                        c
                    }
                    _ => bg,
                };
                if bgra {
                    px.extend_from_slice(&[c[2], c[1], c[0], 255]);
                } else {
                    px.extend_from_slice(&[c[0], c[1], c[2], 255]);
                }
            }
        }
        px
    }

    fn image(px: &[u8], w: u32, h: u32, bgra: bool) -> Image<'_> {
        Image {
            px,
            w,
            h,
            stride: w as usize * 4,
            bgra,
        }
    }

    const VOID: [u8; 3] = [12, 12, 16];
    const TEXT: [u8; 3] = [200, 200, 208];
    const BLACK: [u8; 3] = [0, 0, 0];

    #[test]
    fn a_window_showing_the_painter_is_shown() {
        // The surface sits 10, 30 into the window.
        let drawn = img(200, 100, VOID, Some((TEXT, (20, 20, 80, 30))), false);
        let shown = img(220, 140, BLACK, None, true);
        // The window: the painter's pixels where the surface is.
        let mut shown = shown;
        for y in 0..100u32 {
            for x in 0..200u32 {
                let s = ((y as usize) * 200 + x as usize) * 4;
                let d = (((y + 30) as usize) * 220 + (x + 10) as usize) * 4;
                shown[d] = drawn[s + 2];
                shown[d + 1] = drawn[s + 1];
                shown[d + 2] = drawn[s];
            }
        }
        let under = img(220, 140, BLACK, None, true);
        let look = compare(
            image(&drawn, 200, 100, false),
            image(&shown, 220, 140, true),
            image(&under, 220, 140, true),
            (10, 30),
            &[(0, 0, 200, 100)],
            1,
        );
        assert_eq!(look, Look::Shown);
    }

    /// The stand-in painter that presents nothing: the window shows what is
    /// under it, black, wherever the painter drew.
    #[test]
    fn a_window_showing_what_is_under_the_painter_is_missing() {
        let drawn = img(200, 100, VOID, Some((TEXT, (20, 20, 80, 30))), false);
        let shown = img(220, 140, BLACK, None, true);
        let under = img(220, 140, BLACK, None, true);
        // The void is near black: only the text tells, and it is missing.
        let look = compare(
            image(&drawn, 200, 100, false),
            image(&shown, 220, 140, true),
            image(&under, 220, 140, true),
            (10, 30),
            &[(0, 0, 200, 100)],
            1,
        );
        assert_eq!(look, Look::Missing(0.0));
    }

    #[test]
    fn something_over_the_painter_cannot_tell() {
        // A dialog's dimming, or another web view, over a light theme's
        // panes: its pixels are not seen, but nor is the bare window.
        let drawn = img(
            100,
            100,
            [240, 240, 240],
            Some((BLACK, (10, 10, 50, 20))),
            true,
        );
        let shown = img(100, 100, [27, 27, 27], None, true);
        let under = img(100, 100, BLACK, None, true);
        let look = compare(
            image(&drawn, 100, 100, true),
            image(&shown, 100, 100, true),
            image(&under, 100, 100, true),
            (0, 0),
            &[(0, 0, 100, 100)],
            2,
        );
        assert_eq!(look, Look::Unknown);
    }

    #[test]
    fn nothing_of_the_painter_s_that_differs_from_under_it_cannot_tell() {
        // An empty pane in a black theme over a black window.
        let drawn = img(100, 100, BLACK, None, false);
        let shown = img(100, 100, BLACK, None, true);
        let look = compare(
            image(&drawn, 100, 100, false),
            image(&shown, 100, 100, true),
            image(&shown, 100, 100, true),
            (0, 0),
            &[(0, 0, 100, 100)],
            1,
        );
        assert_eq!(look, Look::Unknown);
    }

    #[test]
    fn only_the_placed_panes_count() {
        // The painter's text is outside every pane: nothing tells.
        let drawn = img(100, 100, BLACK, Some((TEXT, (60, 60, 30, 30))), false);
        let shown = img(100, 100, BLACK, None, true);
        let look = compare(
            image(&drawn, 100, 100, false),
            image(&shown, 100, 100, true),
            image(&shown, 100, 100, true),
            (0, 0),
            &[(0, 0, 50, 50)],
            1,
        );
        assert_eq!(look, Look::Unknown);
    }

    const LIGHT: [u8; 3] = [240, 240, 240];
    const PANE: (u32, u32, u32, u32) = (10, 30, 300, 160);

    /// A pane of `bg` with a short prompt: a few thin strokes of text, no
    /// more ink than `~ % ls` has.
    fn prompt(bg: [u8; 3], ink: [u8; 3]) -> Vec<u8> {
        let mut px = img(320, 200, bg, None, false);
        for glyph in 0..6u32 {
            for y in 36..48u32 {
                for x in [0, 1, 6, 7] {
                    let i = ((y * 320 + 14 + glyph * 9 + x) * 4) as usize;
                    px[i..i + 3].copy_from_slice(&ink);
                }
            }
        }
        px
    }

    /// The window: light (the page's own) around the pane, and in the pane
    /// what `at` gives for the painter's pixel there.
    fn window(drawn: &[u8], at: impl Fn(u32, u32, [u8; 3]) -> [u8; 3]) -> Vec<u8> {
        let mut px = img(320, 200, LIGHT, None, false);
        let (x0, y0, w, h) = PANE;
        for y in y0..y0 + h {
            for x in x0..x0 + w {
                let i = ((y * 320 + x) * 4) as usize;
                let c = at(x, y, [drawn[i], drawn[i + 1], drawn[i + 2]]);
                px[i..i + 3].copy_from_slice(&c);
            }
        }
        px
    }

    /// A look at `shown` over a bare window of `under`, every other pixel
    /// as on Windows.
    fn look_at(drawn: &[u8], shown: &[u8], under: [u8; 3]) -> Look {
        let under = img(320, 200, under, None, false);
        compare(
            image(drawn, 320, 200, false),
            image(shown, 320, 200, false),
            image(&under, 320, 200, false),
            (0, 0),
            &[PANE],
            2,
        )
    }

    /// horton#1929: an opaque black canvas over every pane, on a light
    /// window. The terminal's ground is near black, so it alone matched.
    #[test]
    fn a_solid_black_cover_over_a_near_black_terminal_is_covered() {
        let drawn = prompt(VOID, TEXT);
        let shown = window(&drawn, |_, _, _| BLACK);
        assert_eq!(look_at(&drawn, &shown, LIGHT), Look::Covered);
        // Over a light terminal too.
        let drawn = prompt(LIGHT, BLACK);
        let shown = window(&drawn, |_, _, _| BLACK);
        assert_eq!(look_at(&drawn, &shown, LIGHT), Look::Covered);
        // And a cover that leaves the painter's padding to be seen.
        let drawn = prompt(VOID, TEXT);
        let shown = window(&drawn, |x, _, d| if x < 14 { d } else { BLACK });
        assert_eq!(look_at(&drawn, &shown, LIGHT), Look::Covered);
    }

    #[test]
    fn a_healthy_terminal_with_a_short_prompt_is_shown() {
        for (bg, ink) in [(VOID, TEXT), (BLACK, TEXT)] {
            let drawn = prompt(bg, ink);
            let shown = window(&drawn, |_, _, d| d);
            assert_eq!(look_at(&drawn, &shown, LIGHT), Look::Shown);
        }
        let drawn = prompt(LIGHT, BLACK);
        let shown = window(&drawn, |_, _, d| d);
        assert_eq!(look_at(&drawn, &shown, BLACK), Look::Shown);
    }

    /// Before the prompt there is only the ground, as good as black: one
    /// false Shown then would end the looks for good.
    #[test]
    fn a_near_black_terminal_with_no_text_yet_cannot_tell() {
        let drawn = img(320, 200, VOID, None, false);
        for shown in [window(&drawn, |_, _, _| BLACK), window(&drawn, |_, _, d| d)] {
            assert_eq!(look_at(&drawn, &shown, LIGHT), Look::Unknown);
        }
    }

    /// A sheet of the terminal's own colour over it hides its text: not
    /// proof, but not black either.
    #[test]
    fn a_cover_in_the_terminal_s_own_colour_cannot_tell() {
        for (bg, ink, under) in [(VOID, TEXT, LIGHT), (LIGHT, BLACK, BLACK)] {
            let drawn = prompt(bg, ink);
            let shown = window(&drawn, |_, _, _| bg);
            assert_eq!(look_at(&drawn, &shown, under), Look::Unknown);
        }
    }

    /// A dialog's scrim leaves some of the text's light.
    #[test]
    fn a_dialog_dimming_a_dark_terminal_cannot_tell() {
        let drawn = prompt(VOID, TEXT);
        for pct in [10, 30, 50, 70] {
            let dim = |c: u8| (c as u32 * pct / 100) as u8;
            let shown = window(&drawn, |_, _, d| d.map(dim));
            assert_eq!(look_at(&drawn, &shown, LIGHT), Look::Unknown, "{pct}%");
        }
    }

    /// Another web view, in a black theme, over the panes: a line of its
    /// own text tells it from a bare cover.
    #[test]
    fn a_black_web_view_on_top_cannot_tell() {
        let drawn = prompt(VOID, TEXT);
        let shown = window(&drawn, |x, y, _| {
            if (100..160).contains(&x) && (100..112).contains(&y) && x % 8 < 3 {
                LIGHT
            } else {
                BLACK
            }
        });
        assert_eq!(look_at(&drawn, &shown, LIGHT), Look::Unknown);
    }

    /// A read-back that is black everywhere says nothing about a cover.
    #[test]
    fn a_window_read_back_all_black_is_not_a_cover() {
        let drawn = prompt(VOID, TEXT);
        let shown = img(320, 200, BLACK, None, false);
        assert_eq!(look_at(&drawn, &shown, LIGHT), Look::Unknown);
    }

    /// Windows often reads a new window back black all over the first time
    /// (horton#1949). That one look neither proves the painter nor fails it,
    /// over a light window or a black one: the looks after it decide.
    #[test]
    fn one_all_black_first_look_decides_nothing() {
        let black = img(320, 200, BLACK, None, false);
        for (bg, ink, under, first) in [
            (VOID, TEXT, LIGHT, Look::Unknown),
            // Black is what a black window shows bare: one strike.
            (LIGHT, BLACK, BLACK, Look::Missing(0.0)),
        ] {
            let drawn = prompt(bg, ink);
            let start = || {
                let t0 = Instant::now();
                let mut w = Watch::new(true);
                w.presented(t0);
                let t = t0 + FIRST_LOOK;
                let look = look_at(&drawn, &black, under);
                assert_eq!(look, first);
                w.looked(t, look).unwrap();
                assert!(!w.proven());
                assert!(w.look_due(t + LOOK_AGAIN));
                (w, t + LOOK_AGAIN)
            };
            // Healthy: the next look proves it.
            let (mut w, t) = start();
            let healthy = window(&drawn, |_, _, d| d);
            w.looked(t, look_at(&drawn, &healthy, under)).unwrap();
            assert!(w.proven());
            // Covered: it still fails, within the looks it has.
            let (mut w, mut t) = start();
            let covered = window(&drawn, |_, _, _| BLACK);
            let failed = (0..MISSING_LOOKS).any(|_| {
                t += LOOK_AGAIN;
                w.looked(t, look_at(&drawn, &covered, under)).is_err()
            });
            assert!(failed);
        }
    }

    /// The card's whole case: what the window shows, look after look, up to
    /// the reason the host logs.
    #[test]
    fn a_covered_painter_fails_its_check_and_says_why() {
        let drawn = prompt(VOID, TEXT);
        let shown = window(&drawn, |_, _, _| BLACK);
        let t0 = Instant::now();
        let mut w = Watch::new(true);
        w.presented(t0);
        let mut t = t0 + FIRST_LOOK;
        for _ in 1..MISSING_LOOKS {
            assert!(w.look_due(t));
            w.looked(t, look_at(&drawn, &shown, LIGHT)).unwrap();
            t += LOOK_AGAIN;
        }
        assert!(!w.proven());
        let why = w.looked(t, look_at(&drawn, &shown, LIGHT)).unwrap_err();
        assert!(why.contains("solid black covers them"), "{why}");
        // Forced by hand: never fails.
        let mut w = Watch::new(false);
        for _ in 0..MAX_LOOKS {
            assert!(w.looked(t, Look::Covered).is_ok());
        }
    }
}
