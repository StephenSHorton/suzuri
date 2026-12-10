//! The painter's faces on Windows, and drawing one cell's glyph into a
//! bitmap: what `fonts.rs` does with CoreText on macOS.
//!
//! The bundled Gohu is drawn with ab_glyph, pixel for pixel as before
//! (`ink.rs`). Everything else goes through DirectWrite, as WebView2's
//! canvas does: the face picked in Settings and its bold, italic and
//! bold-italic faces (DirectWrite makes the ones a family lacks: a bolder
//! outline, an oblique), glyphs no face here has (DirectWrite's system
//! fallback picks the face, as CoreText's cascade does on the Mac),
//! grapheme clusters (laid out as one line: ZWJ sequences, skin tones,
//! keycaps) and colour emoji (Segoe UI Emoji, drawn in colour by Direct2D).
//!
//! Which face draws a single character follows the page's font list
//! (`ui/appearance.js` family()): the picked face, then Gohu, then the
//! system's fallback. With Gohu picked: Gohu, then Consolas (the first
//! face of the page's list that Windows has), then the system's fallback.
//!
//! Glyphs are drawn by Direct2D into a WIC bitmap in memory (grey
//! antialiasing, so coverage stays one value a pixel), then read back.
//!
//! Cell size and baseline are never taken from a face: they are the page's
//! (Style cw, ch, base), so the page's cursor and selection line up.

pub(crate) use crate::ink::{BOLD, Cell, ITALIC, Ink, Text, is_emoji, pad};
use crate::ink::{classify, gohu_glyph, gohu_has, load_gohu};
use ab_glyph::FontVec;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT, D2D1_FACTORY_TYPE_SINGLE_THREADED,
    D2D1_FEATURE_LEVEL_DEFAULT, D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT,
    D2D1_RENDER_TARGET_USAGE_NONE, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateFactory,
    ID2D1Factory, ID2D1RenderTarget, ID2D1SolidColorBrush,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE,
    DWRITE_FONT_STYLE_ITALIC, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT,
    DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_LINE_METRICS, DWRITE_TEXT_METRICS,
    DWRITE_WORD_WRAPPING_NO_WRAP, DWriteCreateFactory, IDWriteFactory, IDWriteFont,
    IDWriteFontCollection, IDWriteTextFormat, IDWriteTextLayout,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICBitmap, IWICImagingFactory,
    WICBitmapCacheOnDemand,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance};
use windows::core::{BOOL, HSTRING, w};
use windows_numerics::{Matrix3x2, Vector2};

/// The face Gohu's missing glyphs come from: the first face of the page's
/// list (`"Gohu", ui-monospace, Menlo, Consolas, monospace`) that Windows
/// has.
const FALLBACK: &str = "Consolas";
const EMOJI: &str = "Segoe UI Emoji";

/// The system's font collection.
fn system(dw: &IDWriteFactory) -> Option<IDWriteFontCollection> {
    let mut c = None;
    unsafe { dw.GetSystemFontCollection(&mut c, false) }.ok()?;
    c
}

/// The regular face of the family named `name`, only when Windows has that
/// family: DirectWrite would otherwise draw some other face.
fn installed(dw: &IDWriteFactory, name: &str) -> Option<IDWriteFont> {
    let fonts = system(dw)?;
    let (mut index, mut exists) = (0u32, BOOL(0));
    unsafe { fonts.FindFamilyName(&HSTRING::from(name.trim()), &mut index, &mut exists) }.ok()?;
    if !exists.as_bool() {
        return None;
    }
    let family = unsafe { fonts.GetFontFamily(index) }.ok()?;
    unsafe {
        family.GetFirstMatchingFont(
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            DWRITE_FONT_STYLE_NORMAL,
        )
    }
    .ok()
}

/// Whether font has its own glyph for c.
fn has(font: &IDWriteFont, c: char) -> bool {
    unsafe { font.HasCharacter(c as u32) }.is_ok_and(|b| b.as_bool())
}

/// An error from a step, named.
fn e(what: &'static str) -> impl Fn(windows::core::Error) -> String {
    move |err| format!("{what}: {err}")
}

/// The weight and style of the BOLD and ITALIC bits.
fn look(attrs: u8) -> (DWRITE_FONT_WEIGHT, DWRITE_FONT_STYLE) {
    (
        if attrs & BOLD != 0 {
            DWRITE_FONT_WEIGHT_BOLD
        } else {
            DWRITE_FONT_WEIGHT_NORMAL
        },
        if attrs & ITALIC != 0 {
            DWRITE_FONT_STYLE_ITALIC
        } else {
            DWRITE_FONT_STYLE_NORMAL
        },
    )
}

/// The painter's faces for one look (font, size and pixel ratio): rebuilt
/// when the style's generation changes. Direct2D's objects may not leave
/// the render thread, so this is made there.
pub(crate) struct Fonts {
    /// The bundled face.
    gohu: FontVec,
    /// Whether the picked face is Gohu (or a family Windows lacks).
    bundled: bool,
    dw: IDWriteFactory,
    /// The regular face DirectWrite draws text with (the picked face, or
    /// Consolas when Gohu is picked), to ask which characters it has.
    regular: Option<IDWriteFont>,
    /// Its four styles (indexed by the BOLD | ITALIC bits), and the emoji
    /// face, at the cell's device size.
    styles: [IDWriteTextFormat; 4],
    emoji: IDWriteTextFormat,
    /// What glyphs are drawn on: a slot pair's bitmap, a render target on
    /// it and white ink.
    bitmap: IWICBitmap,
    target: ID2D1RenderTarget,
    white: ID2D1SolidColorBrush,
    size: (u32, u32),
}

impl Fonts {
    /// The faces for face (None: Gohu) at the cell's device size.
    pub(crate) fn new(gohu: &[u8], face: Option<&str>, cell: &Cell) -> Result<Fonts, String> {
        let gohu = load_gohu(gohu)?;
        let dw: IDWriteFactory =
            unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }.map_err(e("DirectWrite"))?;
        let picked = face.and_then(|f| installed(&dw, f).map(|font| (f.trim().to_string(), font)));
        let bundled = picked.is_none();
        let (family, regular) = match picked {
            Some((name, font)) => (name, Some(font)),
            None => (FALLBACK.to_string(), installed(&dw, FALLBACK)),
        };
        let size = cell.px.max(1.0);
        let format = |name: &str, attrs: u8| {
            let (weight, style) = look(attrs);
            unsafe {
                dw.CreateTextFormat(
                    &HSTRING::from(name),
                    None,
                    weight,
                    style,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size,
                    w!("en-us"),
                )
            }
            .map_err(e("a text format"))
        };
        let styles = [
            format(&family, 0)?,
            format(&family, BOLD)?,
            format(&family, ITALIC)?,
            format(&family, BOLD | ITALIC)?,
        ];
        let emoji = format(EMOJI, 0)?;
        for f in styles.iter().chain([&emoji]) {
            unsafe { f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP) }.map_err(e("no wrap"))?;
        }
        // WIC is a COM class: COM must be up on this (the render) thread.
        // Already up in another mode is fine for an in-process class.
        let _ = unsafe { windows::Win32::System::Com::CoInitializeEx(None, COINIT_MULTITHREADED) };
        let wic: IWICImagingFactory =
            unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
                .map_err(e("WIC"))?;
        let (sw, sh) = cell.slot;
        let size = (2 * sw, sh);
        let bitmap = unsafe {
            wic.CreateBitmap(
                size.0,
                size.1,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapCacheOnDemand,
            )
        }
        .map_err(e("a glyph bitmap"))?;
        let d2: ID2D1Factory =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }
                .map_err(e("Direct2D"))?;
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            // One DIP a pixel: sizes here are device pixels.
            dpiX: 96.0,
            dpiY: 96.0,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
        };
        let target = unsafe { d2.CreateWicBitmapRenderTarget(&bitmap, &props) }
            .map_err(e("a glyph render target"))?;
        // Grey edges, not ClearType's coloured ones: coverage stays
        // r = g = b = a.
        unsafe { target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE) };
        let white = unsafe {
            target.CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: 1.0,
                    g: 1.0,
                    b: 1.0,
                    a: 1.0,
                },
                None,
            )
        }
        .map_err(e("a brush"))?;
        Ok(Fonts {
            gohu,
            bundled,
            dw,
            regular,
            styles,
            emoji,
            bitmap,
            target,
            white,
            size,
        })
    }

    /// Draw t with attrs into a pair of slots: narrow from cell.pad into the
    /// left one (what overhangs its cell, as an italic's top does, goes on
    /// into the right one, and its tail into the pad, as the page's
    /// fillText does), wide across both.
    pub(crate) fn draw(&self, t: Text<'_>, attrs: u8, wide: bool, cell: &Cell) -> Ink {
        if is_emoji(t, wide) {
            return self.direct_write(&t.string(), &self.emoji, true, wide, cell);
        }
        let format = &self.styles[(attrs & (BOLD | ITALIC)) as usize];
        match t {
            Text::Char(c) => {
                let gohu = if self.bundled {
                    gohu_has(&self.gohu, c)
                } else {
                    !self.regular.as_ref().is_some_and(|f| has(f, c)) && gohu_has(&self.gohu, c)
                };
                if gohu {
                    return Ink::Mono(gohu_glyph(&self.gohu, c, attrs, wide, cell));
                }
                self.direct_write(&t.string(), format, false, wide, cell)
            }
            Text::Cluster(s) => self.direct_write(s, format, false, wide, cell),
        }
    }

    /// s laid out by DirectWrite in format, falling back through the
    /// system's fallback for what its face lacks, and drawn by Direct2D.
    /// Text sits at the cell's left on the page's baseline, as the page's
    /// fillText puts it; an emoji is centred in its cells and shrunk only
    /// when it overflows them (the page's drawCluster). The result is
    /// colour when any pixel is. A failure draws nothing.
    fn direct_write(
        &self,
        s: &str,
        format: &IDWriteTextFormat,
        emoji: bool,
        wide: bool,
        cell: &Cell,
    ) -> Ink {
        let (w, h) = self.size;
        self.try_draw(s, format, emoji, wide, cell)
            .unwrap_or_else(|| Ink::Mono(vec![0; (w * h) as usize]))
    }

    fn try_draw(
        &self,
        s: &str,
        format: &IDWriteTextFormat,
        emoji: bool,
        wide: bool,
        cell: &Cell,
    ) -> Option<Ink> {
        let (w, h) = self.size;
        let text: Vec<u16> = s.encode_utf16().collect();
        // A box much bigger than the cell, so nothing is clipped or wrapped
        // before it is measured.
        let (bw, bh) = (4.0 * w as f32, 4.0 * h as f32);
        let layout: IDWriteTextLayout =
            unsafe { self.dw.CreateTextLayout(&text, format, bw, bh) }.ok()?;
        let mut line = [DWRITE_LINE_METRICS::default()];
        let mut lines = 0u32;
        unsafe { layout.GetLineMetrics(Some(&mut line), &mut lines) }.ok()?;
        // DirectWrite's baseline, down from the layout's top.
        let ascent = line[0].baseline;
        let base = cell.base.round();
        let t = &self.target;
        unsafe {
            t.BeginDraw();
            t.Clear(Some(&D2D1_COLOR_F::default()));
        }
        if emoji {
            let mut m = DWRITE_TEXT_METRICS::default();
            unsafe { layout.GetMetrics(&mut m) }.ok()?;
            let over = unsafe { layout.GetOverhangMetrics() }.ok()?;
            let width = if m.width > 0.0 { m.width } else { cell.px };
            // The ink's height: the box, and how far ink passes its top and
            // bottom (negative: short of them).
            let tall = bh + over.top + over.bottom;
            let tall = if tall > 0.0 { tall } else { cell.px };
            let room = if wide { 2.0 } else { 1.0 } * cell.cw;
            let sc = 1f32.min(room / width).min(cell.ch / tall);
            let m = Matrix3x2 {
                M11: sc,
                M12: 0.0,
                M21: 0.0,
                M22: sc,
                M31: room / 2.0,
                M32: base,
            };
            unsafe {
                t.SetTransform(&m);
                t.DrawTextLayout(
                    Vector2 {
                        X: -width / 2.0,
                        Y: -ascent,
                    },
                    &layout,
                    &self.white,
                    D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                );
            }
        } else {
            // A narrow glyph's cell starts pad pixels in, so a negative
            // left bearing (an italic j's tail) has room.
            let x0 = if wide { 0.0 } else { cell.pad as f32 };
            unsafe {
                t.SetTransform(&Matrix3x2::identity());
                t.DrawTextLayout(
                    Vector2 {
                        X: x0,
                        Y: base - ascent,
                    },
                    &layout,
                    &self.white,
                    D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                );
            }
        }
        unsafe { t.EndDraw(None, None) }.ok()?;
        let mut px = vec![0u8; (w * h * 4) as usize];
        unsafe { self.bitmap.CopyPixels(std::ptr::null(), w * 4, &mut px) }.ok()?;
        // BGRA to RGBA.
        for p in px.chunks_exact_mut(4) {
            p.swap(0, 2);
        }
        Some(classify(px))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ink::tests::{cell, gohu, mono};

    fn factory() -> IDWriteFactory {
        unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }.unwrap()
    }

    #[test]
    fn a_missing_family_is_refused() {
        let dw = factory();
        assert!(installed(&dw, "Consolas").is_some());
        assert!(installed(&dw, "No Such Family 1234").is_none());
        // An uninstalled face draws as Gohu, as the page's list does.
        let f = Fonts::new(&gohu(), Some("No Such Family 1234"), &cell()).unwrap();
        assert!(f.bundled);
        let f = Fonts::new(&gohu(), Some("Consolas"), &cell()).unwrap();
        assert!(!f.bundled);
    }

    #[test]
    fn consolas_has_real_bold_and_italic() {
        let dw = factory();
        let fonts = system(&dw).unwrap();
        let (mut i, mut ok) = (0u32, BOOL(0));
        unsafe { fonts.FindFamilyName(w!("Consolas"), &mut i, &mut ok) }.unwrap();
        let family = unsafe { fonts.GetFontFamily(i) }.unwrap();
        for a in [BOLD, ITALIC, BOLD | ITALIC] {
            let (weight, style) = look(a);
            let f =
                unsafe { family.GetFirstMatchingFont(weight, DWRITE_FONT_STRETCH_NORMAL, style) }
                    .unwrap();
            // A real face, not one DirectWrite made up.
            assert_eq!(unsafe { f.GetSimulations() }.0, 0, "attrs {a}");
            assert_eq!(unsafe { f.GetWeight() }, weight, "attrs {a}");
            assert_eq!(unsafe { f.GetStyle() }, style, "attrs {a}");
        }
    }

    #[test]
    fn styles_draw_differently() {
        for face in [None, Some("Consolas"), Some("Courier New")] {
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
    fn a_face_without_a_glyph_falls_back() {
        // Consolas has no CJK: the system's fallback draws it.
        let f = Fonts::new(&gohu(), Some("Consolas"), &cell()).unwrap();
        let han = mono(f.draw(Text::Char('漢'), 0, true, &cell()));
        assert!(han.iter().filter(|&&v| v > 128).count() > 40);
    }

    #[test]
    fn emoji_are_colour_and_text_is_not() {
        let f = Fonts::new(&gohu(), None, &cell()).unwrap();
        for s in ["😀", "👍🏽", "👨‍👩‍👧", "❤️", "1️⃣", "🔥"] {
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
