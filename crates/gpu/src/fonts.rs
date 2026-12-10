//! The painter's faces, and drawing one cell's glyph into a bitmap.
//!
//! The bundled Gohu is drawn with ab_glyph, pixel for pixel as before.
//! Everything else goes through CoreText, as WebKit's canvas does: the face
//! picked in Settings and its bold, italic and bold-italic faces, glyphs no
//! face here has (CoreText's own cascade picks the fallback), grapheme
//! clusters (shaped as one line: ZWJ sequences, flags, skin tones, keycaps)
//! and colour emoji (Apple Color Emoji, drawn in colour).
//!
//! Which face draws a single character follows the page's font list
//! (`ui/appearance.js` family()): the picked face, then Gohu, then the
//! system's fallback. With Gohu picked: Gohu, then Menlo (ui-monospace's
//! stand-in), then the system's fallback.
//!
//! Cell size and baseline are never taken from a face: they are the page's
//! (Style cw, ch, base), so the page's cursor and selection line up.

pub(crate) use crate::ink::{BOLD, Cell, ITALIC, Ink, SLANT, Text, is_emoji, pad};
use crate::ink::{classify, gohu_glyph, gohu_has, load_gohu};
use ab_glyph::FontVec;
use objc2_core_foundation::{
    CFAttributedString, CFBoolean, CFDictionary, CFRetained, CFString, CFType, CGAffineTransform,
    CGFloat,
};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGColorSpace, CGContext, CGImageAlphaInfo, CGImageByteOrderInfo,
};
use objc2_core_text::{
    CTFont, CTFontSymbolicTraits, CTLine, kCTFontAttributeName,
    kCTForegroundColorFromContextAttributeName,
};

/// A face as one style of it is drawn: the CoreText font (an italic made
/// by shearing has the shear in its matrix) and whether bold is a second
/// strike, for a family with no bold face.
struct Variant {
    font: CFRetained<CTFont>,
    strike: bool,
}

/// A family's four styles: regular, bold, italic, bold italic (indexed by
/// the BOLD | ITALIC bits).
struct Family {
    styles: [Variant; 4],
}

impl Family {
    /// The family's faces at size, real where it has them, made from
    /// another where it lacks them (bold by a second strike, italic by a
    /// shear).
    fn new(regular: CFRetained<CTFont>, size: CGFloat) -> Family {
        let with = |f: &CTFont, t: CTFontSymbolicTraits| unsafe {
            f.copy_with_symbolic_traits(size, std::ptr::null(), t, t)
        };
        let shear = |f: &CTFont| {
            let m = CGAffineTransform {
                a: 1.0,
                b: 0.0,
                c: SLANT as CGFloat,
                d: 1.0,
                tx: 0.0,
                ty: 0.0,
            };
            unsafe { f.copy_with_attributes(size, &m, None) }
        };
        let b = CTFontSymbolicTraits::TraitBold;
        let i = CTFontSymbolicTraits::TraitItalic;
        let bold = with(&regular, b);
        let italic = with(&regular, i);
        let bold_italic = with(&regular, b | i);
        let v = |font, strike| Variant { font, strike };
        let bold_v = match &bold {
            Some(f) => v(f.clone(), false),
            None => v(regular.clone(), true),
        };
        let italic_v = match &italic {
            Some(f) => v(f.clone(), false),
            None => v(shear(&regular), false),
        };
        let bold_italic_v = match (bold_italic, &bold, &italic) {
            (Some(f), _, _) => v(f, false),
            (None, Some(b), _) => v(shear(b), false),
            (None, None, Some(i)) => v(i.clone(), true),
            (None, None, None) => v(shear(&regular), true),
        };
        Family {
            styles: [v(regular, false), bold_v, italic_v, bold_italic_v],
        }
    }

    fn style(&self, attrs: u8) -> &Variant {
        &self.styles[(attrs & (BOLD | ITALIC)) as usize]
    }
}

/// The font named `name` at size, only when this Mac has that family:
/// CoreText answers a missing name with some other face.
fn installed(name: &str, size: CGFloat) -> Option<CFRetained<CTFont>> {
    let font = unsafe { CTFont::with_name(&CFString::from_str(name), size, std::ptr::null()) };
    let family = unsafe { font.family_name() }.to_string();
    let want = name.trim().to_lowercase();
    let full = unsafe { font.full_name() }.to_string().to_lowercase();
    (family.to_lowercase() == want || full == want).then_some(font)
}

/// Whether font has its own glyph for every UTF-16 unit of c.
fn has(font: &CTFont, c: char) -> bool {
    let mut units = [0u16; 2];
    let units = c.encode_utf16(&mut units);
    let mut glyphs = [0u16; 2];
    unsafe {
        font.glyphs_for_characters(
            std::ptr::NonNull::new_unchecked(units.as_mut_ptr()),
            std::ptr::NonNull::new_unchecked(glyphs.as_mut_ptr()),
            units.len() as isize,
        )
    }
}

/// The painter's faces for one look (font, size and pixel ratio): rebuilt
/// when the style's generation changes. CoreText fonts may not leave the
/// render thread, so this is made there.
pub(crate) struct Fonts {
    /// The bundled face.
    gohu: FontVec,
    /// Whether the picked face is Gohu (or a family this Mac lacks).
    bundled: bool,
    /// The family CoreText draws with: the picked face, or Menlo when Gohu
    /// is picked.
    text: Family,
    emoji: CFRetained<CTFont>,
    rgb: CFRetained<CGColorSpace>,
}

impl Fonts {
    /// The faces for face (None: Gohu) at the cell's device size.
    pub(crate) fn new(gohu: &[u8], face: Option<&str>, cell: &Cell) -> Result<Fonts, String> {
        let gohu = load_gohu(gohu)?;
        let size = cell.px as CGFloat;
        let picked = face.and_then(|f| installed(f, size).or_else(|| sf_mono(f, size)));
        let bundled = picked.is_none();
        let text = picked
            .or_else(|| installed("Menlo", size))
            .unwrap_or_else(|| unsafe {
                CTFont::with_name(&CFString::from_str("Menlo"), size, std::ptr::null())
            });
        let emoji = unsafe {
            CTFont::with_name(
                &CFString::from_str("Apple Color Emoji"),
                size,
                std::ptr::null(),
            )
        };
        let rgb = CGColorSpace::new_device_rgb().ok_or("no RGB colour space")?;
        Ok(Fonts {
            gohu,
            bundled,
            text: Family::new(text, size),
            emoji,
            rgb,
        })
    }

    /// Draw t with attrs into a pair of slots: narrow from cell.pad into the
    /// left one (what overhangs its cell, as an italic's top does, goes on
    /// into the right one, and its tail into the pad, as the page's
    /// fillText does), wide across both.
    pub(crate) fn draw(&self, t: Text<'_>, attrs: u8, wide: bool, cell: &Cell) -> Ink {
        if is_emoji(t, wide) {
            return self.core_text(&t.string(), &self.emoji, false, true, wide, cell);
        }
        match t {
            Text::Char(c) => {
                let gohu = if self.bundled {
                    gohu_has(&self.gohu, c)
                } else {
                    !has(&self.text.style(0).font, c) && gohu_has(&self.gohu, c)
                };
                if gohu {
                    return Ink::Mono(gohu_glyph(&self.gohu, c, attrs, wide, cell));
                }
                let v = self.text.style(attrs);
                let mut b = [0u8; 4];
                self.core_text(c.encode_utf8(&mut b), &v.font, v.strike, false, wide, cell)
            }
            Text::Cluster(s) => {
                let v = self.text.style(attrs);
                self.core_text(s, &v.font, v.strike, false, wide, cell)
            }
        }
    }

    /// s shaped and drawn by CoreText in font, falling back through
    /// CoreText's cascade for what font lacks. Text sits at the cell's left
    /// on the page's baseline, as the page's fillText puts it; an emoji is
    /// centred in its cells and shrunk only when it overflows them (the
    /// page's drawCluster). The result is colour when any pixel is.
    fn core_text(
        &self,
        s: &str,
        font: &CTFont,
        strike: bool,
        emoji: bool,
        wide: bool,
        cell: &Cell,
    ) -> Ink {
        let (sw, sh) = cell.slot;
        let (w, h) = (2 * sw as usize, sh as usize);
        let mut px = vec![0u8; w * h * 4];
        let info = CGImageByteOrderInfo::Order32Big.0 | CGImageAlphaInfo::PremultipliedLast.0;
        let Some(ctx) = (unsafe {
            CGBitmapContextCreate(
                px.as_mut_ptr().cast(),
                w,
                h,
                8,
                w * 4,
                Some(&self.rgb),
                info,
            )
        }) else {
            return Ink::Mono(vec![0; w * h]);
        };
        let c = Some(&*ctx);
        CGContext::set_should_antialias(c, true);
        // Grey edges, not LCD-coloured ones: coverage stays r = g = b = a.
        CGContext::set_allows_font_smoothing(c, false);
        CGContext::set_should_smooth_fonts(c, false);
        CGContext::set_rgb_fill_color(c, 1.0, 1.0, 1.0, 1.0);
        let line = line(s, font);
        // CoreGraphics counts y up from the bottom.
        let baseline = h as CGFloat - cell.base.round() as CGFloat;
        if emoji {
            let width = unsafe {
                line.typographic_bounds(
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            let ink = unsafe { line.image_bounds(c) };
            let width = if width > 0.0 {
                width
            } else {
                cell.px as CGFloat
            };
            let tall = if ink.size.height > 0.0 {
                ink.size.height
            } else {
                cell.px as CGFloat
            };
            let bw = if wide { 2.0 } else { 1.0 } * cell.cw as CGFloat;
            let sc = 1f64.min(bw / width).min(cell.ch as CGFloat / tall);
            CGContext::translate_ctm(c, bw / 2.0, baseline);
            CGContext::scale_ctm(c, sc, sc);
            CGContext::set_text_position(c, -width / 2.0, 0.0);
            unsafe { line.draw(&ctx) };
        } else {
            // A narrow glyph's cell starts pad pixels in, so a negative
            // left bearing (an italic j's tail) has room.
            let x0 = if wide { 0.0 } else { cell.pad as CGFloat };
            CGContext::set_text_position(c, x0, baseline);
            unsafe { line.draw(&ctx) };
            if strike {
                let dx = cell.dpr.round().max(1.0) as CGFloat;
                CGContext::set_text_position(c, x0 + dx, baseline);
                unsafe { line.draw(&ctx) };
            }
        }
        drop(ctx);
        classify(px)
    }
}

/// SF Mono by the page's rule ("SF Mono", ui-monospace): the system's
/// monospaced face when the family is not installed by that name.
fn sf_mono(face: &str, size: CGFloat) -> Option<CFRetained<CTFont>> {
    if !face.eq_ignore_ascii_case("SF Mono") {
        return None;
    }
    installed(".AppleSystemUIFontMonospaced", size).or_else(|| {
        let f = unsafe {
            CTFont::with_name(
                &CFString::from_str(".AppleSystemUIFontMonospaced-Regular"),
                size,
                std::ptr::null(),
            )
        };
        let fam = unsafe { f.family_name() }.to_string();
        fam.contains("Mono").then_some(f)
    })
}

/// A CTLine of s in font, inked with the context's fill colour.
fn line(s: &str, font: &CTFont) -> CFRetained<CTLine> {
    let font_key: &CFString = unsafe { kCTFontAttributeName };
    let from_ctx: &CFString = unsafe { kCTForegroundColorFromContextAttributeName };
    let keys: [&CFString; 2] = [font_key, from_ctx];
    let values: [&CFType; 2] = [font.as_ref(), CFBoolean::new(true).as_ref()];
    let attrs = CFDictionary::<CFString, CFType>::from_slices(&keys, &values);
    let text = CFString::from_str(s);
    let attributed = unsafe { CFAttributedString::new(None, Some(&text), Some(attrs.as_opaque())) }
        .expect("an attributed string");
    unsafe { CTLine::with_attributed_string(&attributed) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ink::tests::{cell, gohu, mono};

    #[test]
    fn a_missing_family_is_refused() {
        assert!(installed("Menlo", 14.0).is_some());
        assert!(installed("No Such Family 1234", 14.0).is_none());
        // An uninstalled face draws as Gohu, as the page's list does.
        let f = Fonts::new(&gohu(), Some("No Such Family 1234"), &cell()).unwrap();
        assert!(f.bundled);
        let f = Fonts::new(&gohu(), Some("Menlo"), &cell()).unwrap();
        assert!(!f.bundled);
    }

    #[test]
    fn sf_mono_is_the_system_mono() {
        // The page's "SF Mono", ui-monospace: by name, else the system's.
        let f = installed("SF Mono", 14.0).or_else(|| sf_mono("SF Mono", 14.0));
        let name = f.map(|f| unsafe { f.full_name() }.to_string());
        assert!(
            name.as_deref().is_some_and(|n| n.contains("Mono")),
            "{name:?}"
        );
    }

    #[test]
    fn a_family_without_bold_or_italic_gets_them_made() {
        // Monaco has one face: bold strikes twice, italic is sheared.
        let Some(m) = installed("Monaco", 14.0) else {
            return;
        };
        let f = Family::new(m, 14.0);
        assert!(f.style(BOLD).strike && !f.style(ITALIC).strike);
        assert!(f.style(BOLD | ITALIC).strike);
    }

    #[test]
    fn menlo_has_real_bold_and_italic() {
        let f = Fonts::new(&gohu(), Some("Menlo"), &cell()).unwrap();
        for a in [BOLD, ITALIC, BOLD | ITALIC] {
            assert!(!f.text.style(a).strike, "attrs {a}");
        }
        let name = |a| unsafe { f.text.style(a).font.full_name() }.to_string();
        assert!(name(BOLD).contains("Bold"), "{}", name(BOLD));
        assert!(name(ITALIC).contains("Italic"), "{}", name(ITALIC));
    }

    #[test]
    fn styles_draw_differently() {
        for face in [None, Some("Menlo")] {
            let f = Fonts::new(&gohu(), face, &cell()).unwrap();
            let up = mono(f.draw(Text::Char('H'), 0, false, &cell()));
            assert!(up.iter().any(|&v| v > 200), "{face:?}: H has no ink");
            let it = mono(f.draw(Text::Char('H'), ITALIC, false, &cell()));
            let bo = mono(f.draw(Text::Char('H'), BOLD, false, &cell()));
            assert_ne!(up, it, "{face:?}: italic is upright");
            assert_ne!(up, bo, "{face:?}: bold is regular");
            let ink = |v: &[u8]| v.iter().map(|&x| x as u32).sum::<u32>();
            assert!(ink(&bo) > ink(&up), "{face:?}: bold is not heavier");
        }
    }

    #[test]
    fn emoji_are_colour_and_text_is_not() {
        let f = Fonts::new(&gohu(), None, &cell()).unwrap();
        for s in ["😀", "👍🏽", "👨‍👩‍👧", "🇯🇵", "❤️", "1️⃣", "🔥"]
        {
            let ink = f.draw(Text::Cluster(s), 0, true, &cell());
            assert!(matches!(ink, Ink::Color(_)), "{s} is not colour");
        }
        // CJK, wide but not emoji, is coverage.
        assert!(matches!(
            f.draw(Text::Char('漢'), 0, true, &cell()),
            Ink::Mono(_)
        ));
    }
}
