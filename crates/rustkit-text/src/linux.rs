// SPDX-License-Identifier: MPL-2.0
// Contains code contributed under MPL-2.0 by an outside contributor; see NOTICE.
//! Linux Text Backend using Fontconfig + FreeType
//!
//! This module provides text shaping and font access on Linux using
//! Fontconfig for font enumeration/matching and FreeType for rendering.
//!
//! ## Features
//!
//! - Font enumeration and matching (Fontconfig)
//! - Glyph rendering (FreeType)
//! - Font fallback for missing glyphs
//! - Text metrics

#![cfg(target_os = "linux")]

use crate::{
    FontDescriptor, FontStyle, FontWeight, GlyphInfo, ShapedGlyph, ShapedText,
    TextBackend, TextError, TextMetrics,
};
use fontconfig::Fontconfig;
use freetype::Library;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use tracing::{debug, error, info, trace, warn};

/// Linux text backend using Fontconfig + FreeType.
pub struct LinuxTextBackend {
    /// FreeType library handle
    ft_library: Library,
    /// Fontconfig handle
    fontconfig: Fontconfig,
    /// Cache of loaded faces, keyed by family name (`&str` lookup with zero heap allocation)
    /// and a small per-family list of `(weight, style)` entries.
    face_cache: HashMap<String, Vec<CachedFace>>,
    /// Default font size
    default_size: f32,
    /// Candidate name -> installed family (None = not installed).
    family_cache: HashMap<String, Option<String>>,
    /// `webfonts::generation()` the caches were filled under; a change means a
    /// family name may now resolve to a different face.
    webfont_generation: u64,
    /// (char, emoji presentation) -> installed family that covers it, for chars the requested
    /// face lacks (None = nothing installed covers it).
    fallback_cache: HashMap<(char, bool), Option<String>>,
    /// Reusable char scratch buffer for `advance_widths_with_fallbacks`.
    chars_scratch: Vec<char>,
}

/// Cached FreeType face, variable-axis pin, last applied size, and lazy HarfBuzz face.
struct CachedFace {
    weight: u32,
    style: u8,
    face: freetype::Face,
    pin: Option<AxisPin>,
    /// Last `size.to_bits()` applied via `FT_Set_Char_Size` / `FT_Select_Size` / `opsz`,
    /// or `None` before first sizing.
    sized_bits: Option<u32>,
    /// Lazily constructed HarfBuzz face (`None` = not yet attempted, `Some(None)` = unparsable).
    hb: Option<Option<Rc<HbFace>>>,
}

#[inline(always)]
fn style_tag(style: FontStyle) -> u8 {
    match style {
        FontStyle::Normal => 0,
        FontStyle::Italic => 1,
        FontStyle::Oblique => 2,
    }
}

/// A variable face's pinned axes: the full FreeType design-coordinate vector
/// plus the `wght` value used and, when the font has an `opsz` axis, where it
/// sits and its range (Chrome sets `opsz` to the font size in CSS px).
#[derive(Clone)]
struct AxisPin {
    coords: Vec<freetype::ffi::FT_Fixed>,
    wght: Option<f32>,
    opsz: Option<(usize, freetype::ffi::FT_Fixed, freetype::ffi::FT_Fixed)>,
}

impl AxisPin {
    fn opsz_value(&self, size: f32) -> Option<f32> {
        self.opsz
            .map(|(_, lo, hi)| ((size * 65536.0) as freetype::ffi::FT_Fixed).clamp(lo, hi) as f32 / 65536.0)
    }
}

/// Reusable shaping scratch buffers and cached OpenType shape plans for one [`HbFace`].
struct HbScratch {
    starts: Vec<u32>,
    text: String,
    buffer: Option<rustybuzz::UnicodeBuffer>,
    plans: HashMap<(rustybuzz::Direction, Option<rustybuzz::Script>), rustybuzz::ShapePlan>,
    posed_opsz_bits: Option<u32>,
}

impl Default for HbScratch {
    fn default() -> Self {
        Self {
            starts: Vec::new(),
            text: String::new(),
            buffer: None,
            plans: HashMap::new(),
            posed_opsz_bits: None,
        }
    }
}

/// A HarfBuzz face together with the font bytes it borrows.
struct HbFace {
    // Declared first so it drops before the bytes it points into.
    face: RefCell<rustybuzz::Face<'static>>,
    scratch: RefCell<HbScratch>,
    pin: Option<AxisPin>,
    _data: Arc<Vec<u8>>,
}

impl HbFace {
    fn new(data: Arc<Vec<u8>>, pin: Option<AxisPin>) -> Option<Self> {
        // SAFETY: `data` is a heap allocation owned by this struct and never
        // mutated, so the slice outlives `face`.
        let slice: &'static [u8] = unsafe { std::mem::transmute::<&[u8], &'static [u8]>(data.as_slice()) };
        let mut face = rustybuzz::Face::from_slice(slice, 0)?;
        if let Some(pin) = &pin {
            if pin.opsz.is_none() {
                if let Some(w) = pin.wght {
                    let vars = [rustybuzz::Variation {
                        tag: rustybuzz::ttf_parser::Tag::from_bytes(b"wght"),
                        value: w,
                    }];
                    face.set_variations(&vars);
                }
            }
        }
        Some(Self {
            face: RefCell::new(face),
            scratch: RefCell::new(HbScratch::default()),
            pin,
            _data: data,
        })
    }

    fn pose(&self, size: f32, scratch: &mut HbScratch) {
        let Some(pin) = &self.pin else { return };
        let Some(o) = pin.opsz_value(size) else { return };
        let bits = o.to_bits();
        if scratch.posed_opsz_bits == Some(bits) {
            return;
        }
        let mut vars = Vec::with_capacity(2);
        if let Some(w) = pin.wght {
            vars.push(rustybuzz::Variation { tag: rustybuzz::ttf_parser::Tag::from_bytes(b"wght"), value: w });
        }
        vars.push(rustybuzz::Variation { tag: rustybuzz::ttf_parser::Tag::from_bytes(b"opsz"), value: o });
        self.face.borrow_mut().set_variations(&vars);
        scratch.posed_opsz_bits = Some(bits);
        scratch.plans.clear();
    }
}

/// HarfBuzz parses sfnt only; web fonts arrive WOFF/WOFF2-compressed.
fn sfnt_bytes(data: &[u8]) -> Vec<u8> {
    let decoded = match data.get(..4) {
        Some(b"wOF2") => wuff::decompress_woff2(data).ok(),
        Some(b"wOFF") => wuff::decompress_woff1(data).ok(),
        _ => None,
    };
    decoded.unwrap_or_else(|| data.to_vec())
}

impl LinuxTextBackend {
    /// Create a new Linux text backend.
    pub fn new() -> Result<Self, TextError> {
        info!("Initializing Linux text backend (Fontconfig + FreeType)");

        let ft_library = Library::init().map_err(|e| {
            TextError::InitializationFailed(format!("Failed to initialize FreeType: {:?}", e))
        })?;

        let fontconfig = Fontconfig::new().ok_or_else(|| {
            TextError::InitializationFailed("Failed to initialize Fontconfig".into())
        })?;

        Ok(Self {
            ft_library,
            fontconfig,
            face_cache: HashMap::new(),
            default_size: 16.0,
            family_cache: HashMap::new(),
            webfont_generation: crate::webfonts::generation(),
            fallback_cache: HashMap::new(),
            chars_scratch: Vec::new(),
        })
    }

    fn sync_webfonts(&mut self) {
        let generation = crate::webfonts::generation();
        if generation != self.webfont_generation {
            self.face_cache.clear();
            self.family_cache.clear();
            self.fallback_cache.clear();
            self.webfont_generation = generation;
        }
    }

    /// Find a font file matching the descriptor.
    fn find_font(&self, descriptor: &FontDescriptor) -> Result<PathBuf, TextError> {
        // The fontconfig style name for the requested weight/slant. The old
        // code built a pattern string and then discarded it, so bold and
        // italic text resolved to the regular face.
        let bold = descriptor.weight.0 >= 600;
        let style = match (bold, descriptor.style) {
            (true, FontStyle::Normal) => "Bold",
            (true, _) => "Bold Italic",
            (false, FontStyle::Normal) => "Regular",
            (false, _) => "Italic",
        };

        self.fontconfig
            .find(&descriptor.family, Some(style))
            .map(|font| font.path)
            .ok_or_else(|| {
                TextError::FontNotFound(format!("Font '{}' not found", descriptor.family))
            })
    }

    /// Ensure a FreeType face is loaded in `face_cache` without applying char size.
    /// Zero heap allocation on cache hit (`&str` family lookup).
    fn ensure_face(&mut self, descriptor: &FontDescriptor) -> Result<&mut CachedFace, TextError> {
        self.sync_webfonts();
        let weight = descriptor.weight.0;
        let stag = style_tag(descriptor.style);
        let found_idx = self
            .face_cache
            .get(descriptor.family.as_str())
            .and_then(|list| list.iter().position(|e| e.weight == weight && e.style == stag));
        let idx = match found_idx {
            Some(idx) => idx,
            None => {
                let italic = !matches!(descriptor.style, FontStyle::Normal);
                let web = crate::webfonts::lookup_data(&descriptor.family, weight as u16, italic);
                let is_web = web.is_some();
                let face = match web {
                    Some(data) => self
                        .ft_library
                        .new_memory_face((*data).clone(), 0)
                        .map_err(|e| TextError::FontNotFound(format!("Failed to load web font: {:?}", e)))?,
                    None => {
                        let path = self.find_font(descriptor)?;
                        self.ft_library
                            .new_face(&path, 0)
                            .map_err(|e| TextError::FontNotFound(format!("Failed to load font: {:?}", e)))?
                    }
                };
                let pin = apply_weight_axis(&face, weight as f32, descriptor.size, !is_web);
                let list = self.face_cache.entry(descriptor.family.clone()).or_default();
                let idx = list.len();
                list.push(CachedFace {
                    weight,
                    style: stag,
                    face,
                    pin,
                    sized_bits: None,
                    hb: None,
                });
                idx
            }
        };
        Ok(&mut self.face_cache.get_mut(descriptor.family.as_str()).unwrap()[idx])
    }

    /// Get or load a FreeType face sized to `descriptor.size`, skipping redundant
    /// `FT_Set_Char_Size` / `FT_Select_Size` / `opsz` calls when the cached size already matches.
    fn get_face(&mut self, descriptor: &FontDescriptor) -> Result<&freetype::Face, TextError> {
        let size = descriptor.size;
        let size_bits = size.to_bits();
        let entry = self.ensure_face(descriptor)?;
        if entry.sized_bits != Some(size_bits) {
            if let Some(pin) = &entry.pin {
                if let Some((idx, lo, hi)) = pin.opsz {
                    let mut coords = pin.coords.clone();
                    coords[idx] = ((size * 65536.0) as freetype::ffi::FT_Fixed).clamp(lo, hi);
                    let raw = entry.face.raw() as *const freetype::ffi::FT_FaceRec as freetype::ffi::FT_Face;
                    unsafe { freetype::ffi::FT_Set_Var_Design_Coordinates(raw, coords.len() as u32, coords.as_ptr()) };
                }
            }
            if entry.face.has_fixed_sizes() && !entry.face.is_scalable() {
                // Bitmap-strike fonts (Noto Color Emoji) cannot be sized: pick the
                // strike and let callers scale by `fixed_strike_scale`.
                let raw = entry.face.raw() as *const freetype::ffi::FT_FaceRec as freetype::ffi::FT_Face;
                unsafe { freetype::ffi::FT_Select_Size(raw, 0) };
            } else {
                entry
                    .face
                    .set_char_size(
                        (size * 64.0) as isize, // width in 1/64 points
                        (size * 64.0) as isize, // height in 1/64 points
                        72,                     // horizontal DPI
                        72,                     // vertical DPI
                    )
                    .map_err(|e| TextError::ShapingFailed(format!("Failed to set char size: {:?}", e)))?;
            }
            entry.sized_bits = Some(size_bits);
        }
        Ok(&entry.face)
    }
}

/// A face's ascent and descent in pixels as Blink rounds them on Linux
/// (FontMetrics::AscentDescentWithHacks): each rounded, then, when the descent was rounded DOWN,
/// one pixel moved from the ascent to the descent so the glyph's descent is not clipped. Measured
/// against Chrome 148's canvas fontBoundingBox: Liberation Sans 16px 14.48 / 3.39 -> 13 / 4,
/// Noto Color Emoji 14px 12.99 / 3.42 -> 12 / 4.
fn blink_ascent_descent(ascent: f32, descent: f32) -> (f32, f32) {
    let (mut a, mut d) = (ascent.round(), descent.round());
    if d < descent && a >= 1.0 {
        a -= 1.0;
        d += 1.0;
    }
    (a, d)
}

extern "C" {
    fn FT_Load_Sfnt_Table(
        face: freetype::ffi::FT_Face,
        tag: freetype::ffi::FT_ULong,
        offset: freetype::ffi::FT_Long,
        buffer: *mut u8,
        length: *mut freetype::ffi::FT_ULong,
    ) -> freetype::ffi::FT_Error;
}

/// The raw bytes of `face`'s sfnt table `tag`, if it has one.
fn sfnt_table(face: &freetype::Face, tag: &[u8; 4]) -> Option<Vec<u8>> {
    let raw = face.raw() as *const freetype::ffi::FT_FaceRec as freetype::ffi::FT_Face;
    let tag = u32::from_be_bytes(*tag) as freetype::ffi::FT_ULong;
    let mut len: freetype::ffi::FT_ULong = 0;
    // SAFETY: the face is live for the call; a null buffer asks for the table's length only.
    if unsafe { FT_Load_Sfnt_Table(raw, tag, 0, std::ptr::null_mut(), &mut len) } != 0 || len == 0 {
        return None;
    }
    let mut buf = vec![0u8; len as usize];
    // SAFETY: `buf` holds `len` bytes, the length FreeType reported for this table.
    if unsafe { FT_Load_Sfnt_Table(raw, tag, 0, buf.as_mut_ptr(), &mut len) } != 0 {
        return None;
    }
    Some(buf)
}

/// (units per em, hhea ascender, hhea descender, hhea line gap), in font units.
fn hhea_metrics(face: &freetype::Face) -> Option<(f32, f32, f32, f32)> {
    let head = sfnt_table(face, b"head")?;
    let hhea = sfnt_table(face, b"hhea")?;
    let be16 = |b: &[u8], at: usize| -> Option<i16> { Some(i16::from_be_bytes([*b.get(at)?, *b.get(at + 1)?])) };
    let upem = u16::from_be_bytes([*head.get(18)?, *head.get(19)?]) as f32;
    if upem <= 0.0 {
        return None;
    }
    Some((upem, be16(&hhea, 4)? as f32, be16(&hhea, 6)? as f32, be16(&hhea, 8)? as f32))
}

/// Shape `run` and write each cluster's advance onto its first char.
/// Ligatures are off so the one-glyph-per-char painting stays consistent.
/// Reuses `HbFace`'s cached `ShapePlan` and `UnicodeBuffer` across calls.
fn shape_run(hb: &HbFace, run: &[char], size: f32, out: &mut [f32]) {
    use rustybuzz::ttf_parser::Tag;
    let mut scratch_guard = hb.scratch.borrow_mut();
    let scratch = &mut *scratch_guard;
    scratch.starts.clear();
    scratch.text.clear();
    scratch.starts.reserve(run.len());
    scratch.text.reserve(run.len());
    for &c in run {
        scratch.starts.push(scratch.text.len() as u32);
        scratch.text.push(c);
    }
    let mut buf = scratch.buffer.take().unwrap_or_else(rustybuzz::UnicodeBuffer::new);
    buf.push_str(&scratch.text);
    buf.guess_segment_properties();
    hb.pose(size, scratch);
    let direction = buf.direction();
    let raw_script = buf.script();
    let script_opt = (raw_script != rustybuzz::script::UNKNOWN).then_some(raw_script);
    let face = hb.face.borrow();
    let plan = scratch.plans.entry((direction, script_opt)).or_insert_with(|| {
        let features = [
            rustybuzz::Feature::new(Tag::from_bytes(b"liga"), 0, ..),
            rustybuzz::Feature::new(Tag::from_bytes(b"clig"), 0, ..),
        ];
        rustybuzz::ShapePlan::new(&face, direction, script_opt, None, &features)
    });
    let shaped = rustybuzz::shape_with_plan(&face, plan, buf);
    let scale = size / face.units_per_em() as f32;
    let starts = &scratch.starts;
    for (info, pos) in shaped.glyph_infos().iter().zip(shaped.glyph_positions()) {
        if let Ok(k) = starts.binary_search(&info.cluster) {
            out[k] += pos.x_advance as f32 * scale;
        }
    }
    scratch.buffer = Some(shaped.clear());
}

/// Zero-width format characters that must not take a glyph or an advance.
fn is_zero_width(ch: char) -> bool {
    matches!(ch as u32, 0x200B..=0x200D | 0xFE00..=0xFE0F | 0x2060)
}

/// Whether a char is painted from the color-emoji font. Same blocks as the
/// macOS path; text symbols with monochrome outlines stay on the gray path.
pub fn is_emoji(ch: char) -> bool {
    matches!(ch as u32,
        0x1F300..=0x1FAFF | 0x1F000..=0x1F0FF | 0x2600..=0x27BF | 0x2B00..=0x2BFF | 0x1F1E6..=0x1F1FF)
}

/// Unicode's Emoji_Presentation property (emoji-data.txt): the character is drawn as an emoji by
/// default. Chrome's fallback reads the same property (ICU); a symbol without it is text first.
pub fn has_emoji_presentation(ch: char) -> bool {
    use unicode_properties::{EmojiStatus, UnicodeEmoji};
    matches!(
        ch.emoji_status(),
        EmojiStatus::EmojiPresentation
            | EmojiStatus::EmojiPresentationAndModifierBase
            | EmojiStatus::EmojiPresentationAndEmojiComponent
            | EmojiStatus::EmojiPresentationAndModifierAndEmojiComponent
    )
}

/// Pixels per strike pixel: how much a bitmap-strike font's glyphs shrink to
/// reach `size`.
fn fixed_strike_scale(face: &freetype::Face, size: f32) -> f32 {
    let raw = face.raw();
    if raw.num_fixed_sizes <= 0 || raw.available_sizes.is_null() {
        return 1.0;
    }
    let ppem = unsafe { (*raw.available_sizes).y_ppem } as f32 / 64.0;
    if ppem > 0.0 { size / ppem } else { 1.0 }
}

/// CSS font-weight matching over the weights a family actually offers
/// (CSS Fonts 4 §5.2): the desired weight if present, else the nearest in the
/// direction the spec prefers.
fn css_match_weight(desired: f32, available: &[f32]) -> Option<f32> {
    let pick = |it: Vec<f32>| it.into_iter().next();
    let mut asc: Vec<f32> = available.to_vec();
    asc.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let mut desc = asc.clone();
    desc.reverse();
    if let Some(&w) = asc.iter().find(|&&w| (w - desired).abs() < 0.5) {
        return Some(w);
    }
    if (400.0..=500.0).contains(&desired) {
        pick(asc.iter().copied().filter(|&w| w > desired && w <= 500.0).collect())
            .or_else(|| pick(desc.iter().copied().filter(|&w| w < desired).collect()))
            .or_else(|| pick(asc.iter().copied().filter(|&w| w > 500.0).collect()))
    } else if desired < 400.0 {
        pick(desc.iter().copied().filter(|&w| w < desired).collect())
            .or_else(|| pick(asc.iter().copied().filter(|&w| w > desired).collect()))
    } else {
        pick(asc.iter().copied().filter(|&w| w > desired).collect())
            .or_else(|| pick(desc.iter().copied().filter(|&w| w < desired).collect()))
    }
}

/// Pin a variable font's axes for the requested weight and size. A system
/// font resolves a CSS weight to one of the family's NAMED instances (Chrome
/// via fontconfig: 200 and 300 both land on Light, 600 on Bold when there is
/// no SemiBold); a web font (`snap_named` false) takes the exact weight,
/// clamped to the axis. Either way `opsz`, when present, follows the font
/// size (`font-optical-sizing: auto`). Static faces are untouched.
fn apply_weight_axis(face: &freetype::Face, weight: f32, size: f32, snap_named: bool) -> Option<AxisPin> {
    use freetype::ffi;
    const WGHT: u64 = 0x7767_6874;
    const OPSZ: u64 = 0x6f70_737a;
    let raw = face.raw() as *const ffi::FT_FaceRec as ffi::FT_Face;
    let mut pin = None;
    unsafe {
        let mut mm: *mut ffi::FT_MM_Var = std::ptr::null_mut();
        if ffi::FT_Get_MM_Var(raw, &mut mm) != 0 || mm.is_null() {
            return None;
        }
        let n = (*mm).num_axis as usize;
        let axes: Vec<ffi::FT_Var_Axis> = (0..n).map(|i| *(*mm).axis.add(i)).collect();
        let wi = axes.iter().position(|a| a.tag as u64 == WGHT);
        let oi = axes.iter().position(|a| a.tag as u64 == OPSZ);
        if wi.is_some() || oi.is_some() {
            let mut target = None;
            if let Some(wi) = wi {
                let mut named = Vec::new();
                if snap_named {
                    for k in 0..(*mm).num_namedstyles as usize {
                        let style = &*(*mm).namedstyle.add(k);
                        let at_defaults = (0..n)
                            .filter(|&i| i != wi)
                            .all(|i| *style.coords.add(i) == axes[i].def);
                        if at_defaults {
                            named.push(*style.coords.add(wi) as f32 / 65536.0);
                        }
                    }
                }
                target = Some(css_match_weight(weight, &named).unwrap_or(weight));
            }
            let coords: Vec<ffi::FT_Fixed> = axes
                .iter()
                .enumerate()
                .map(|(i, a)| {
                    if Some(i) == wi {
                        ((target.unwrap() * 65536.0) as ffi::FT_Fixed).clamp(a.minimum, a.maximum)
                    } else if Some(i) == oi {
                        ((size * 65536.0) as ffi::FT_Fixed).clamp(a.minimum, a.maximum)
                    } else {
                        a.def
                    }
                })
                .collect();
            ffi::FT_Set_Var_Design_Coordinates(raw, n as u32, coords.as_ptr());
            pin = Some(AxisPin {
                wght: wi.map(|i| coords[i] as f32 / 65536.0),
                opsz: oi.map(|i| (i, axes[i].minimum, axes[i].maximum)),
                coords,
            });
        }
        ffi::FT_Done_MM_Var((*(*raw).glyph).library, mm);
    }
    pin
}

/// A CPU-rasterized glyph: 8-bit coverage bitmap plus placement metrics.
///
/// Exists so the GPU renderer can draw REAL glyphs on Linux. Until this API
/// existed, rustkit-text could measure and shape text here (Fontconfig +
/// FreeType were fully wired) but exposed no way to get pixels out — so the
/// renderer's non-Windows path drew a filled rectangle per character, which is
/// exactly what the first native screenshot showed: white blocks where words
/// belong. The capability existed one crate away from its only consumer.
#[derive(Debug, Clone)]
pub struct RasterizedGlyph {
    /// 8-bit alpha coverage, row-major, `width * height` bytes.
    pub bitmap: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// Horizontal offset from pen position to bitmap left edge.
    pub bearing_x: i32,
    /// Vertical offset from BASELINE up to bitmap top edge.
    pub bearing_y: i32,
    /// Pen advance to the next glyph, in pixels.
    pub advance: f32,
    /// Typographic ascent of the face at this size, in pixels. Callers that
    /// receive a TOP-anchored y (as the display list does) place the baseline
    /// at `y + ascent`, then the bitmap top at `baseline - bearing_y`.
    pub ascent: f32,
}

impl LinuxTextBackend {
    /// Rasterize one character to an alpha coverage bitmap.
    pub fn rasterize_glyph(
        &mut self,
        ch: char,
        descriptor: &FontDescriptor,
    ) -> Result<RasterizedGlyph, TextError> {
        self.rasterize_glyph_at_phase(ch, descriptor, 0, 1)
    }

    /// Rasterize with the pen `phase / phases` of a pixel right of an integer
    /// column, so the bitmap carries the fractional position the way Skia's
    /// subpixel text does. `bearing_x` is relative to that integer column.
    pub fn rasterize_glyph_at_phase(
        &mut self,
        ch: char,
        descriptor: &FontDescriptor,
        phase: u8,
        phases: u8,
    ) -> Result<RasterizedGlyph, TextError> {
        self.rasterize_glyph_at_phase_varied(ch, crate::Variation::None, descriptor, phase, phases)
    }

    /// `rasterize_glyph_at_phase` from the face the selector after `ch` asks for, as layout
    /// measured it (`source_descriptor_varied`).
    pub fn rasterize_glyph_at_phase_varied(
        &mut self,
        ch: char,
        variation: crate::Variation,
        descriptor: &FontDescriptor,
        phase: u8,
        phases: u8,
    ) -> Result<RasterizedGlyph, TextError> {
        if is_zero_width(ch) {
            return Ok(RasterizedGlyph {
                bitmap: Vec::new(),
                width: 0,
                height: 0,
                bearing_x: 0,
                bearing_y: 0,
                advance: 0.0,
                ascent: 0.0,
            });
        }
        let descriptor = &self.source_descriptor_varied(ch, variation, descriptor);
        let face = self.get_face(descriptor)?;
        if face.has_fixed_sizes() && !face.is_scalable() {
            return Err(TextError::ShapingFailed(format!("{ch:?} is color-bitmap only")));
        }

        // The face is shared with measurement, so the shift must not outlive
        // this render.
        let shifted = phase != 0 && phases != 0;
        if shifted {
            let mut matrix = freetype::ffi::FT_Matrix { xx: 0x10000, xy: 0, yx: 0, yy: 0x10000 };
            let mut delta =
                freetype::ffi::FT_Vector { x: (phase as i64 * 64) / phases as i64, y: 0 };
            face.set_transform(&mut matrix, &mut delta);
        }
        let loaded = face.load_char(ch as usize, freetype::face::LoadFlag::RENDER);
        if shifted {
            let mut matrix = freetype::ffi::FT_Matrix { xx: 0x10000, xy: 0, yx: 0, yy: 0x10000 };
            let mut delta = freetype::ffi::FT_Vector { x: 0, y: 0 };
            face.set_transform(&mut matrix, &mut delta);
        }
        loaded.map_err(|e| TextError::ShapingFailed(format!("load_char {ch:?}: {e:?}")))?;

        let glyph = face.glyph();
        let bmp = glyph.bitmap();
        let width = bmp.width() as u32;
        let height = bmp.rows() as u32;

        // FreeType rows may be padded; copy row-by-row honoring pitch.
        let pitch = bmp.pitch();
        let src = bmp.buffer();
        let mut bitmap = vec![0u8; (width * height) as usize];
        for row in 0..height as usize {
            let start = row * pitch.unsigned_abs() as usize;
            let end = start + width as usize;
            if end <= src.len() {
                bitmap[row * width as usize..(row + 1) * width as usize]
                    .copy_from_slice(&src[start..end]);
            }
        }

        let ascent = face
            .size_metrics()
            .map(|m| (m.ascender >> 6) as f32)
            .unwrap_or(descriptor.size * 0.8);

        Ok(RasterizedGlyph {
            bitmap,
            width,
            height,
            bearing_x: glyph.bitmap_left(),
            bearing_y: glyph.bitmap_top(),
            advance: glyph.linear_hori_advance() as f32 / 65536.0,
            ascent,
        })
    }
}

impl LinuxTextBackend {
    /// First candidate that names an installed family (or a CSS generic that
    /// fontconfig resolves itself), else `sans-serif`. Layout and the renderer
    /// both resolve through this so the face that is measured is the face that
    /// is painted.
    pub fn resolve_family<'a>(&mut self, candidates: impl IntoIterator<Item = &'a str>) -> String {
        self.sync_webfonts();
        for raw in candidates {
            let name = raw.trim().trim_matches(|c| c == '"' || c == '\'');
            if name.is_empty() {
                continue;
            }
            // A face the document registered via @font-face outranks every
            // platform lookup — the family may exist nowhere else.
            if crate::webfonts::is_installed(name) {
                return name.to_string();
            }
            if let Some(hit) = self.family_cache.get(name) {
                if let Some(hit) = hit {
                    return hit.clone();
                }
                continue;
            }
            let lower = name.to_ascii_lowercase();
            let resolved = if matches!(lower.as_str(), "sans-serif" | "serif" | "monospace") {
                Some(lower.clone())
            } else if lower == "system-ui" {
                // Chrome asks fontconfig for its default sans; the generic
                // "sans-serif" pattern is that lookup here.
                Some("sans-serif".to_string())
            } else if matches!(lower.as_str(), "cursive" | "fantasy") {
                // Chrome on Linux draws a bare cursive / fantasy (its named picks absent) in its
                // standard font, Times New Roman: the metric-compatible Liberation Serif, as
                // `serif` is. Not the sans-serif default a fontconfig miss would give.
                Some(
                    self.fontconfig
                        .find("Times New Roman", None)
                        .map(|_| "Times New Roman".to_string())
                        .unwrap_or_else(|| "serif".to_string()),
                )
            } else if lower == "helvetica" {
                // Chrome resolves Helvetica to the same metric-compatible
                // face as Arial (Liberation Sans), where a bare fontconfig
                // match picks Nimbus Sans.
                self.fontconfig.find("Arial", None).map(|_| "Arial".to_string())
            } else {
                // Metric-compatible substitutes (Arial -> Liberation Sans ...)
                // are real matches: fontconfig aliases them on purpose and
                // Chrome on Linux resolves them the same way.
                let metric_alias = matches!(
                    lower.as_str(),
                    "arial" | "helvetica" | "times new roman" | "times" | "courier new" | "courier"
                );
                let mut pat = fontconfig::Pattern::new(&self.fontconfig);
                match std::ffi::CString::new(name) {
                    Ok(c) => {
                        pat.add_string(c"family", &c);
                        let matched = pat.font_match();
                        let installed = matched
                            .get_string(c"family")
                            .is_some_and(|f| f.eq_ignore_ascii_case(name));
                        (metric_alias || installed).then(|| name.to_string())
                    }
                    Err(_) => None,
                }
            };
            self.family_cache.insert(name.to_string(), resolved.clone());
            if let Some(r) = resolved {
                return r;
            }
        }
        "sans-serif".to_string()
    }

    /// (ascent, descent, line gap) in pixels, each rounded the way Blink
    /// rounds them before summing into a line box.
    pub fn line_metrics(&mut self, descriptor: &FontDescriptor) -> Result<(f32, f32, f32), TextError> {
        let face = self.get_face(descriptor)?;
        if face.has_fixed_sizes() && !face.is_scalable() {
            // A bitmap-strike face (Noto Color Emoji): FreeType reports it no design units, but
            // Chrome measures it from its hhea table like any face (Noto Color Emoji: 1900 / -500
            // per 2048 em). Read hhea and head directly; the strike's size metrics only if they
            // cannot be read.
            if let Some((upem, hhea_ascent, hhea_descent, hhea_gap)) = hhea_metrics(face) {
                let scale = descriptor.size / upem;
                let (ascent, descent) = blink_ascent_descent(hhea_ascent * scale, hhea_descent.abs() * scale);
                return Ok((ascent, descent, (hhea_gap * scale).max(0.0).round()));
            }
            let m = face
                .size_metrics()
                .ok_or_else(|| TextError::ShapingFailed("strike face has no size metrics".into()))?;
            let scale = fixed_strike_scale(face, descriptor.size);
            let (ascent, descent) = blink_ascent_descent(m.ascender as f32 / 64.0 * scale, (m.descender as f32 / 64.0 * scale).abs());
            let gap = (((m.height - (m.ascender - m.descender)) as f32) / 64.0 * scale).max(0.0).round();
            return Ok((ascent, descent, gap));
        }
        let upem = face.em_size() as f32;
        if upem <= 0.0 {
            return Err(TextError::ShapingFailed("face reports no units_per_EM".into()));
        }
        let scale = descriptor.size / upem;
        let (ascent, descent) = blink_ascent_descent(face.ascender() as f32 * scale, (face.descender() as f32 * scale).abs());
        let gap = ((face.height() as f32 - (face.ascender() as f32 - face.descender() as f32)) * scale)
            .max(0.0)
            .round();
        Ok((ascent, descent, gap))
    }

    /// HarfBuzz face for a descriptor, built from the same bytes FreeType loads.
    fn hb_face(&mut self, descriptor: &FontDescriptor) -> Option<Rc<HbFace>> {
        let pin = {
            let entry = self.ensure_face(descriptor).ok()?;
            if let Some(cached) = &entry.hb {
                return cached.clone();
            }
            entry.pin.clone()
        };
        let italic = !matches!(descriptor.style, FontStyle::Normal);
        let data = match crate::webfonts::lookup_data(&descriptor.family, descriptor.weight.0 as u16, italic) {
            Some(d) => Some(Arc::new(sfnt_bytes(&d))),
            None => self
                .find_font(descriptor)
                .ok()
                .and_then(|p| std::fs::read(p).ok())
                .map(Arc::new),
        };
        let built = data.and_then(|d| HbFace::new(d, pin)).map(Rc::new);
        if let Ok(entry) = self.ensure_face(descriptor) {
            entry.hb = Some(built.clone());
        }
        built
    }

    /// Horizontal advance of each char, in pixels, at the descriptor's size
    /// (subpixel positioning, as Chrome lays out). Runs of text in one face are
    /// shaped with HarfBuzz so pair kerning applies; a cluster's advance is
    /// carried by its first char. A char the requested face lacks is measured
    /// in the fallback face that will paint it.
    pub fn advance_widths(
        &mut self,
        text: &str,
        descriptor: &FontDescriptor,
    ) -> Result<Vec<f32>, TextError> {
        self.advance_widths_with_fallbacks(text, descriptor).map(|(adv, _)| adv)
    }

    /// Like [`Self::advance_widths`], and also returns the distinct fallback family names
    /// (different from `descriptor.family`) actually used by non-whitespace, non-zero-width
    /// characters so layout can compute fallback line metrics in a single pass.
    pub fn advance_widths_with_fallbacks(
        &mut self,
        text: &str,
        descriptor: &FontDescriptor,
    ) -> Result<(Vec<f32>, Vec<String>), TextError> {
        if text.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let mut chars = std::mem::take(&mut self.chars_scratch);
        chars.clear();
        chars.extend(text.chars());
        let res = self.advance_widths_chars(&chars, descriptor);
        self.chars_scratch = chars;
        res
    }

    fn advance_widths_chars(
        &mut self,
        chars: &[char],
        descriptor: &FontDescriptor,
    ) -> Result<(Vec<f32>, Vec<String>), TextError> {
        let mut out = vec![0.0f32; chars.len()];
        let mut used_fallbacks: Vec<String> = Vec::new();
        let mut primary_ready: Option<(bool, Option<Rc<HbFace>>)> = None;
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            if is_zero_width(c) {
                i += 1;
                continue;
            }
            let (primary_fixed, primary_hb) = match &primary_ready {
                Some(pair) => (pair.0, pair.1.clone()),
                None => {
                    let fixed = {
                        let entry = self.ensure_face(descriptor)?;
                        entry.face.has_fixed_sizes() && !entry.face.is_scalable()
                    };
                    let hb = if fixed { None } else { self.hb_face(descriptor) };
                    primary_ready = Some((fixed, hb.clone()));
                    (fixed, hb)
                }
            };

            // Fast path: check primary face cmap directly without per-char HashMap/format!/FT_Set_Char_Size.
            let primary_run_end = {
                let entry = self.ensure_face(descriptor)?;
                if entry.face.get_char_index(c as usize).is_ok() {
                    if primary_fixed {
                        Some(i + 1)
                    } else {
                        let mut j = i + 1;
                        while j < chars.len()
                            && !is_zero_width(chars[j])
                            && entry.face.get_char_index(chars[j] as usize).is_ok()
                        {
                            j += 1;
                        }
                        Some(j)
                    }
                } else {
                    None
                }
            };

            if let Some(j) = primary_run_end {
                if primary_fixed {
                    let face = self.get_face(descriptor)?;
                    face.load_char(c as usize, freetype::face::LoadFlag::DEFAULT)
                        .map_err(|e| TextError::ShapingFailed(format!("load_char {c:?}: {e:?}")))?;
                    let g = face.glyph();
                    let adv = g.advance().x as f32 / 64.0;
                    out[i] = adv * fixed_strike_scale(face, descriptor.size);
                } else if let Some(hb) = primary_hb {
                    shape_run(&hb, &chars[i..j], descriptor.size, &mut out[i..j]);
                } else {
                    let face = self.get_face(descriptor)?;
                    for k in i..j {
                        face.load_char(
                            chars[k] as usize,
                            freetype::face::LoadFlag::NO_HINTING | freetype::face::LoadFlag::NO_BITMAP,
                        )
                        .map_err(|e| TextError::ShapingFailed(format!("load_char {:?}: {e:?}", chars[k])))?;
                        out[k] = face.glyph().linear_hori_advance() as f32 / 65536.0;
                    }
                }
                i = j;
                continue;
            }

            // Fallback / .notdef path: primary face lacks `c`.
            let src = self.source_descriptor_varied(c, crate::Variation::after(chars.get(i + 1).copied()), descriptor);
            let fixed = {
                let entry = self.ensure_face(&src)?;
                entry.face.has_fixed_sizes() && !entry.face.is_scalable()
            };
            if fixed {
                if !c.is_whitespace()
                    && src.family != descriptor.family
                    && !used_fallbacks.iter().any(|f| f == &src.family)
                {
                    used_fallbacks.push(src.family.clone());
                }
                let face = self.get_face(&src)?;
                face.load_char(c as usize, freetype::face::LoadFlag::DEFAULT)
                    .map_err(|e| TextError::ShapingFailed(format!("load_char {c:?}: {e:?}")))?;
                let g = face.glyph();
                // Bitmap strikes report no linear advance; the strike's own
                // 26.6 advance is what gets scaled.
                let adv = g.advance().x as f32 / 64.0;
                out[i] = adv * fixed_strike_scale(face, src.size);
                i += 1;
                continue;
            }
            let mut j = i + 1;
            let mut saw_non_ws = !c.is_whitespace();
            while j < chars.len()
                && !is_zero_width(chars[j])
                && self.source_descriptor_varied(chars[j], crate::Variation::after(chars.get(j + 1).copied()), descriptor).family == src.family
            {
                if !chars[j].is_whitespace() {
                    saw_non_ws = true;
                }
                j += 1;
            }
            if saw_non_ws
                && src.family != descriptor.family
                && !used_fallbacks.iter().any(|f| f == &src.family)
            {
                used_fallbacks.push(src.family.clone());
            }
            match self.hb_face(&src) {
                Some(hb) => shape_run(&hb, &chars[i..j], src.size, &mut out[i..j]),
                None => {
                    let face = self.get_face(&src)?;
                    for k in i..j {
                        face.load_char(
                            chars[k] as usize,
                            freetype::face::LoadFlag::NO_HINTING | freetype::face::LoadFlag::NO_BITMAP,
                        )
                        .map_err(|e| TextError::ShapingFailed(format!("load_char {:?}: {e:?}", chars[k])))?;
                        out[k] = face.glyph().linear_hori_advance() as f32 / 65536.0;
                    }
                }
            }
            i = j;
        }
        Ok((out, used_fallbacks))
    }

    fn has_glyph(&mut self, descriptor: &FontDescriptor, ch: char) -> bool {
        self.ensure_face(descriptor)
            .map(|e| e.face.get_char_index(ch as usize).is_ok())
            .unwrap_or(false)
    }

    /// `source_descriptor` for `ch` followed by the variation selector `variation` asks for
    /// (`Variation::after(next char)`): U+FE0F asks for emoji presentation, U+FE0E for text.
    pub fn source_descriptor_varied(
        &mut self,
        ch: char,
        variation: crate::Variation,
        descriptor: &FontDescriptor,
    ) -> FontDescriptor {
        if self.has_glyph(descriptor, ch) {
            // The primary face keeps a character it has, whatever the selector asks (not measured
            // against Chrome for a primary face that has the glyph; left as it was).
            return descriptor.clone();
        }
        // Emoji presentation: asked for by U+FE0F, refused by U+FE0E, else the character's own
        // Emoji_Presentation, as Chrome (U+23F1 + U+FE0F: Noto Color Emoji; bare: Symbols2).
        let emoji = match variation {
            crate::Variation::Emoji => true,
            crate::Variation::Text => false,
            crate::Variation::None => is_emoji(ch) && has_emoji_presentation(ch),
        };
        if let Some(hit) = self.fallback_cache.get(&(ch, emoji)) {
            return match hit {
                Some(family) => FontDescriptor { family: family.clone(), ..descriptor.clone() },
                None => descriptor.clone(),
            };
        }
        // fontconfig's family name is "Noto Sans Symbols2" (no space): spelt with one, it never
        // resolved. A symbol in an emoji block that defaults to TEXT presentation (U+1F6E1
        // shield, U+2699 gear) tries the text faces first and the colour face last.
        let candidates: &[&str] = if emoji {
            &["Noto Color Emoji", "Noto Sans Symbols2", "Noto Sans Symbols", "DejaVu Sans"]
        } else if is_emoji(ch) {
            &["DejaVu Sans", "Noto Sans Symbols2", "Noto Sans Symbols", "Noto Color Emoji"]
        } else {
            &["Noto Sans", "DejaVu Sans", "Noto Sans Symbols", "Noto Sans Symbols2", "Noto Sans Math", "Noto Sans CJK SC"]
        };
        let mut found = None;
        for name in candidates {
            let family = self.resolve_family([*name]);
            if family == "sans-serif" {
                continue;
            }
            let d = FontDescriptor { family: family.clone(), ..descriptor.clone() };
            if self.has_glyph(&d, ch) {
                found = Some(family);
                break;
            }
        }
        self.fallback_cache.insert((ch, emoji), found.clone());
        match found {
            Some(family) => FontDescriptor { family, ..descriptor.clone() },
            None => descriptor.clone(),
        }
    }

    /// The descriptor whose face paints `ch`: the requested one when it has the
    /// glyph, else the first installed fallback family that does (emoji go to
    /// Noto Color Emoji), else the requested one (its .notdef).
    pub fn source_descriptor(&mut self, ch: char, descriptor: &FontDescriptor) -> FontDescriptor {
        self.source_descriptor_varied(ch, crate::Variation::None, descriptor)
    }

    /// Rasterize a color-bitmap glyph (emoji) to premultiplied RGBA, scaled
    /// from the font's fixed strike to the descriptor's size. Returns
    /// (rgba, width, height, advance, bearing_x, bearing_y) with the bearings
    /// measured from the pen/baseline, y up. None when the char has no color
    /// artwork.
    pub fn rasterize_color_glyph(
        &mut self,
        ch: char,
        descriptor: &FontDescriptor,
    ) -> Option<(Vec<u8>, u32, u32, f32, f32, f32)> {
        self.rasterize_color_glyph_varied(ch, crate::Variation::None, descriptor)
    }

    /// `rasterize_color_glyph` from the face the selector after `ch` asks for.
    pub fn rasterize_color_glyph_varied(
        &mut self,
        ch: char,
        variation: crate::Variation,
        descriptor: &FontDescriptor,
    ) -> Option<(Vec<u8>, u32, u32, f32, f32, f32)> {
        let src = self.source_descriptor_varied(ch, variation, descriptor);
        let face = self.get_face(&src).ok()?;
        if !face.has_color() {
            return None;
        }
        face.load_char(
            ch as usize,
            freetype::face::LoadFlag::COLOR | freetype::face::LoadFlag::RENDER,
        )
        .ok()?;
        let scale = fixed_strike_scale(face, src.size);
        let advance = face.glyph().advance().x as f32 / 64.0 * scale;
        let glyph = face.glyph();
        let bmp = glyph.bitmap();
        if !matches!(bmp.pixel_mode(), Ok(freetype::bitmap::PixelMode::Bgra)) {
            return None;
        }
        let (sw, sh) = (bmp.width() as usize, bmp.rows() as usize);
        let pitch = bmp.pitch().unsigned_abs() as usize;
        let buf = bmp.buffer();
        if sw == 0 || sh == 0 || buf.len() < pitch * (sh - 1) + sw * 4 {
            return None;
        }

        let left = glyph.bitmap_left() as f32 * scale;
        let top = glyph.bitmap_top() as f32 * scale;
        let right = left + sw as f32 * scale;
        let bottom = top - sh as f32 * scale;
        let (x0, x1) = (left.floor() as i32, right.ceil() as i32);
        let (y_top, y_bot) = (top.ceil() as i32, bottom.floor() as i32);
        let (dw, dh) = ((x1 - x0).max(1) as usize, (y_top - y_bot).max(1) as usize);

        // Area-average the strike into the destination grid (premultiplied
        // BGRA in, premultiplied RGBA out).
        let mut out = vec![0u8; dw * dh * 4];
        for dy in 0..dh {
            let wy0 = (y_top - dy as i32) as f32; // dest row spans [wy0-1, wy0] in y-up
            let sy_a = (top - wy0) / scale;
            let sy_b = (top - (wy0 - 1.0)) / scale;
            for dx in 0..dw {
                let wx0 = (x0 + dx as i32) as f32;
                let sx_a = (wx0 - left) / scale;
                let sx_b = (wx0 + 1.0 - left) / scale;
                let mut acc = [0f32; 4];
                let (ya, yb) = (sy_a.max(0.0).floor() as usize, (sy_b.min(sh as f32).ceil() as usize).min(sh));
                let (xa, xb) = (sx_a.max(0.0).floor() as usize, (sx_b.min(sw as f32).ceil() as usize).min(sw));
                for sy in ya..yb {
                    let oy = (sy_b.min(sy as f32 + 1.0) - sy_a.max(sy as f32)).max(0.0);
                    for sx in xa..xb {
                        let ox = (sx_b.min(sx as f32 + 1.0) - sx_a.max(sx as f32)).max(0.0);
                        let w = ox * oy;
                        let i = sy * pitch + sx * 4;
                        acc[0] += buf[i + 2] as f32 * w;
                        acc[1] += buf[i + 1] as f32 * w;
                        acc[2] += buf[i] as f32 * w;
                        acc[3] += buf[i + 3] as f32 * w;
                    }
                }
                // Weights are in source-pixel area; a fully covered destination
                // pixel spans 1/scale^2 of them. Area outside the strike is
                // transparent and contributes nothing.
                let o = (dy * dw + dx) * 4;
                for k in 0..4 {
                    out[o + k] = (acc[k] * scale * scale).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        Some((out, dw as u32, dh as u32, advance, x0 as f32, y_top as f32))
    }
}

impl Default for LinuxTextBackend {
    fn default() -> Self {
        Self::new().expect("Failed to create Linux text backend")
    }
}

impl TextBackend for LinuxTextBackend {
    fn shape_text(&mut self, text: &str, descriptor: &FontDescriptor) -> Result<ShapedText, TextError> {
        if text.is_empty() {
            return Ok(ShapedText {
                glyphs: vec![],
                width: 0.0,
                metrics: TextMetrics::default(),
            });
        }

        let metrics = self.get_metrics(descriptor)?;
        let face = self.get_face(descriptor)?;

        let mut glyphs = Vec::new();
        let mut x_offset = 0.0f32;

        for (cluster, c) in text.chars().enumerate() {
            // get_char_index now returns Result<NonZeroU32, freetype::Error>
            let glyph_index = face
                .get_char_index(c as usize)
                .map(|nz| nz.get())
                .map_err(|e| TextError::ShapingFailed(format!("Failed to get glyph index: {:?}", e)))?;

            face.load_glyph(glyph_index, freetype::face::LoadFlag::DEFAULT)
                .map_err(|e| TextError::ShapingFailed(format!("Failed to load glyph: {:?}", e)))?;

            let glyph = face.glyph();
            let advance = glyph.advance().x as f32 / 64.0;

            glyphs.push(ShapedGlyph {
                glyph_id: glyph_index as u32,
                x_offset,
                y_offset: 0.0,
                advance,
                cluster: cluster as u32,
            });

            x_offset += advance;
        }

        trace!(
            text_len = text.len(),
            glyph_count = glyphs.len(),
            width = x_offset,
            "Shaped text with FreeType"
        );

        Ok(ShapedText {
            glyphs,
            width: x_offset,
            metrics,
        })
    }

    fn get_font_families(&self) -> Result<Vec<String>, TextError> {
        // Fontconfig can enumerate everything; the common-family list is all
        // any caller has ever needed (currently: none outside tests).
        Ok(vec![
            "DejaVu Sans".to_string(),
            "Liberation Sans".to_string(),
            "Noto Sans".to_string(),
            "Ubuntu".to_string(),
            "FreeSans".to_string(),
        ])
    }

    fn get_metrics(&mut self, descriptor: &FontDescriptor) -> Result<TextMetrics, TextError> {
        let face = self.get_face(descriptor)?;

        let size_metrics = face.size_metrics().ok_or_else(|| {
            TextError::ShapingFailed("Failed to get font metrics".into())
        })?;

        let ascent = size_metrics.ascender as f32 / 64.0;
        let descent = (size_metrics.descender as f32 / 64.0).abs();
        let height = size_metrics.height as f32 / 64.0;

        Ok(TextMetrics {
            ascent,
            descent,
            line_height: height,
            em_size: descriptor.size,
            x_height: ascent * 0.5, // Approximate
            cap_height: ascent * 0.7, // Approximate
        })
    }

    fn get_fallback_fonts(&self, text: &str) -> Vec<String> {
        let mut fallbacks = vec![];

        // Check if text contains CJK characters
        let has_cjk = text.chars().any(|c| {
            let cp = c as u32;
            (0x4E00..=0x9FFF).contains(&cp)
                || (0x3040..=0x309F).contains(&cp)
                || (0x30A0..=0x30FF).contains(&cp)
                || (0xAC00..=0xD7AF).contains(&cp)
        });

        if has_cjk {
            fallbacks.push("Noto Sans CJK SC".to_string());
            fallbacks.push("Noto Sans CJK JP".to_string());
            fallbacks.push("Noto Sans CJK KR".to_string());
        }

        // Check for emoji
        let has_emoji = text.chars().any(|c| {
            let cp = c as u32;
            (0x1F300..=0x1F9FF).contains(&cp)
        });

        if has_emoji {
            fallbacks.push("Noto Color Emoji".to_string());
        }

        // Standard fallbacks
        fallbacks.push("DejaVu Sans".to_string());
        fallbacks.push("Liberation Sans".to_string());
        fallbacks.push("Noto Sans".to_string());

        fallbacks
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desc(family: &str, size: f32, weight: u32) -> FontDescriptor {
        FontDescriptor {
            family: family.to_string(),
            weight: crate::FontWeight(weight),
            style: FontStyle::Normal,
            size,
        }
    }

    #[test]
    fn advances_follow_the_requested_size_not_the_first_one() {
        let mut b = LinuxTextBackend::new().unwrap();
        let small: f32 = b.advance_widths("Hello", &desc("sans-serif", 10.0, 400)).unwrap().iter().sum();
        let large: f32 = b.advance_widths("Hello", &desc("sans-serif", 20.0, 400)).unwrap().iter().sum();
        let back: f32 = b.advance_widths("Hello", &desc("sans-serif", 10.0, 400)).unwrap().iter().sum();
        assert!((large / small - 2.0).abs() < 0.01, "20px must be twice 10px, got {small} vs {large}");
        assert!((back - small).abs() < 0.001, "returning to 10px must restore 10px widths");
    }

    #[test]
    fn a_registered_web_font_is_measured_from_its_own_bytes() {
        let _slot = crate::webfonts::slot_test_guard();
        const AHEM: &[u8] = include_bytes!("../tests/fixtures/Ahem.ttf");
        let mut backend = LinuxTextBackend::new().expect("backend");
        let family = "WebfontsLinuxAhemProbe";
        assert_eq!(backend.resolve_family([family]), "sans-serif", "not installed yet");

        crate::webfonts::install(
            "linux-probe",
            &[crate::webfonts::WebFontFace {
                family: family.to_string(),
                weight: 400,
                weights: None,
                stretches: None,
                variations: Vec::new(),
                italic: false,
                data: std::sync::Arc::new(AHEM.to_vec()),
                unicode_range: Vec::new(),
            }],
        );
        // Second call after the install: the stale "not installed" entry must
        // not be served from the family cache.
        assert_eq!(backend.resolve_family([family]), family);
        let descriptor = FontDescriptor {
            family: family.to_string(),
            weight: FontWeight(400),
            style: FontStyle::Normal,
            size: 20.0,
        };
        let adv = backend.advance_widths("XX", &descriptor).expect("web face measures");
        assert!(
            adv.len() == 2 && adv.iter().all(|a| (a - 20.0).abs() < 0.01),
            "Ahem advances are 1em (16.16 fixed): {adv:?}"
        );
        crate::webfonts::clear();
        assert_eq!(backend.resolve_family([family]), "sans-serif", "cleared set is forgotten");
    }

    #[test]
    fn a_phased_raster_differs_and_leaves_the_shared_face_unshifted() {
        let mut b = LinuxTextBackend::new().unwrap();
        let d = FontDescriptor {
            family: b.resolve_family(["sans-serif"]),
            weight: FontWeight(400),
            style: FontStyle::Normal,
            size: 14.0,
        };
        let at0 = b.rasterize_glyph('l', &d).unwrap();
        let at2 = b.rasterize_glyph_at_phase('l', &d, 2, 4).unwrap();
        assert_ne!(at0.bitmap, at2.bitmap, "a half-pixel shift must change the coverage");
        let again = b.rasterize_glyph('l', &d).unwrap();
        assert_eq!(at0.bitmap, again.bitmap, "the shift must not outlive its render");
        assert_eq!(at0.advance, at2.advance, "the advance is the layout's, not the phase's");
    }

    #[test]
    fn resolve_family_skips_uninstalled_names_and_keeps_generics() {
        let mut b = LinuxTextBackend::new().unwrap();
        assert_eq!(b.resolve_family(["No Such Family Zzz", "monospace"]), "monospace");
        assert_eq!(b.resolve_family(["No Such Family Zzz"]), "sans-serif");
        assert_eq!(b.resolve_family([" \"serif\" "]), "serif");
    }

    /// Chrome 148 on Linux draws a bare `cursive` or `fantasy` (none of its named picks installed)
    /// with its standard font, Times New Roman, i.e. Liberation Serif: the same face as `serif`
    /// (measured 2026-11-19 with CSS.getPlatformFontsForNode). Not the sans-serif default.
    #[test]
    fn cursive_and_fantasy_fall_back_to_the_standard_serif_font() {
        let mut b = LinuxTextBackend::new().unwrap();
        let standard = b.resolve_family(["Times New Roman"]);
        assert_eq!(b.resolve_family(["cursive"]), standard);
        assert_eq!(b.resolve_family(["fantasy"]), standard);
        assert_eq!(b.resolve_family(["No Such Script Zzz", "cursive"]), standard);
    }

    #[test]
    fn system_ui_is_the_fontconfig_default_and_helvetica_is_arial() {
        let mut b = LinuxTextBackend::new().unwrap();
        assert_eq!(b.resolve_family(["system-ui"]), "sans-serif");
        assert_eq!(b.resolve_family(["-apple-system", "BlinkMacSystemFont", "monospace"]), "monospace");
        assert_eq!(b.resolve_family(["Helvetica"]), "Arial");
    }
}


#[cfg(test)]
mod weight_tests {
    use super::*;

    fn desc(family: &str, size: f32, weight: u32) -> FontDescriptor {
        FontDescriptor {
            family: family.to_string(),
            weight: crate::FontWeight(weight),
            style: FontStyle::Normal,
            size,
        }
    }

    #[test]
    fn css_weight_matching_follows_the_spec_direction() {
        let ubuntu = [300.0, 400.0, 500.0, 700.0];
        assert_eq!(css_match_weight(200.0, &ubuntu), Some(300.0));
        assert_eq!(css_match_weight(300.0, &ubuntu), Some(300.0));
        assert_eq!(css_match_weight(600.0, &ubuntu), Some(700.0));
        assert_eq!(css_match_weight(500.0, &ubuntu), Some(500.0));
        assert_eq!(css_match_weight(400.0, &[300.0, 700.0]), Some(300.0));
        assert_eq!(css_match_weight(900.0, &ubuntu), Some(700.0));
    }

    #[test]
    fn an_installed_family_resolves_by_its_family_name_not_its_full_name() {
        let mut b = LinuxTextBackend::new().unwrap();
        assert_eq!(b.resolve_family(["Zzz Not A Font", "DejaVu Sans"]), "DejaVu Sans");
    }

    #[test]
    fn pair_kerning_narrows_text_below_the_sum_of_its_glyphs() {
        let mut b = LinuxTextBackend::new().unwrap();
        let fam = b.resolve_family(["system-ui"]);
        let run = "The quick brown fox";
        let measure = |b: &mut LinuxTextBackend, fam: &str| {
            let d = desc(fam, 16.0, 400);
            let whole: f32 = b.advance_widths(run, &d).unwrap().iter().sum();
            let singles: f32 = run
                .chars()
                .map(|c| b.advance_widths(&c.to_string(), &d).unwrap()[0])
                .sum();
            (whole, singles)
        };
        let (whole, singles) = measure(&mut b, "DejaVu Sans");
        assert!(whole < singles - 0.5, "kerned {whole} vs unkerned {singles}");
        // Chrome measures this run at 151.65625 after rounding up to 1/64, but only
        // with the Noto Sans that system-ui resolves to on the capture machine.
        if fam == "Noto Sans" {
            let (whole, _) = measure(&mut b, &fam);
            assert!((whole - 151.656).abs() < 0.02, "{whole}");
        }
    }

    #[test]
    fn a_variable_web_font_takes_the_exact_weight_not_the_nearest_named_instance() {
        let _slot = crate::webfonts::slot_test_guard();
        let path = "/usr/share/fonts/truetype/ubuntu/Ubuntu[wdth,wght].ttf";
        let Ok(bytes) = std::fs::read(path) else { return };
        crate::webfonts::install(
            "weight-test",
            &[crate::webfonts::WebFontFace {
                family: "WeightTestVF".into(),
                weight: 400,
                weights: None,
                stretches: None,
                variations: Vec::new(),
                italic: false,
                data: Arc::new(bytes),
                unicode_range: Vec::new(),
            }],
        );
        let mut b = LinuxTextBackend::new().unwrap();
        let width = |b: &mut LinuxTextBackend, w: u32| -> f32 {
            b.advance_widths("Hamburgefonstiv", &desc("WeightTestVF", 32.0, w)).unwrap().iter().sum()
        };
        let (w400, w425, w500) = (width(&mut b, 400), width(&mut b, 425), width(&mut b, 500));
        crate::webfonts::clear();
        assert!(w400 < w425 && w425 < w500, "{w400} {w425} {w500}");
    }

    #[test]
    fn woff_containers_are_unwrapped_for_shaping_and_sfnt_passes_through() {
        let sfnt = vec![0u8, 1, 0, 0, 9, 9, 9, 9];
        assert_eq!(sfnt_bytes(&sfnt), sfnt);
        assert_eq!(sfnt_bytes(b"wOF2junk"), b"wOF2junk".to_vec());
    }

    /// Chrome 148 on Linux picks a fallback face by Emoji_Presentation, not by block: the shield
    /// (U+1F6E1), the wastebasket (U+1F5D1) and the gear (U+2699) default to TEXT presentation and
    /// take a text face (Noto Sans Symbols2, Noto Sans Symbols2, DejaVu Sans; measured with
    /// CSS.getPlatformFontsForNode 2026-11-19), while the no-entry sign (U+1F6AB) is emoji.
    #[test]
    fn a_text_presentation_symbol_takes_a_text_face_not_the_color_emoji_one() {
        let mut b = LinuxTextBackend::new().unwrap();
        let missing: Vec<&str> = ["Noto Color Emoji", "Noto Sans Symbols2", "DejaVu Sans"]
            .into_iter()
            .filter(|f| b.resolve_family([*f]) != *f)
            .collect();
        if !missing.is_empty() {
            eprintln!("skipped: fonts not installed: {missing:?}");
            return;
        }
        let primary = b.resolve_family(["Liberation Sans"]);
        let d = desc(&primary, 14.0, 400);
        assert_eq!(b.source_descriptor('\u{1F6E1}', &d).family, "Noto Sans Symbols2", "shield");
        assert_eq!(b.source_descriptor('\u{1F5D1}', &d).family, "Noto Sans Symbols2", "wastebasket");
        assert_eq!(b.source_descriptor('\u{2699}', &d).family, "DejaVu Sans", "gear");
        assert_eq!(b.source_descriptor('\u{1F6AB}', &d).family, "Noto Color Emoji", "no-entry is emoji");
    }

    /// A variation selector after the character decides its presentation, as in Chrome 148 on
    /// Linux (CSS.getPlatformFontsForNode, 2026-11-20): U+23F1 STOPWATCH (text by default) with
    /// U+FE0F is drawn from Noto Color Emoji; bare or with U+FE0E from Noto Sans Symbols2.
    #[test]
    fn a_variation_selector_decides_the_presentation() {
        use crate::Variation;
        let mut b = LinuxTextBackend::new().unwrap();
        let missing: Vec<&str> = ["Noto Color Emoji", "Noto Sans Symbols2"]
            .into_iter()
            .filter(|f| b.resolve_family([*f]) != *f)
            .collect();
        if !missing.is_empty() {
            eprintln!("skipped: fonts not installed: {missing:?}");
            return;
        }
        let primary = b.resolve_family(["Liberation Sans"]);
        let d = desc(&primary, 12.0, 600);
        assert_eq!(b.source_descriptor_varied('\u{23F1}', Variation::Emoji, &d).family, "Noto Color Emoji", "stopwatch + VS16");
        assert_eq!(b.source_descriptor_varied('\u{23F1}', Variation::None, &d).family, "Noto Sans Symbols2", "bare stopwatch");
        assert_eq!(b.source_descriptor_varied('\u{23F1}', Variation::Text, &d).family, "Noto Sans Symbols2", "stopwatch + VS15");
        // An emoji-presentation character asked for text keeps the text face when one has it.
        assert_eq!(b.source_descriptor_varied('\u{1F4E6}', Variation::None, &d).family, "Noto Color Emoji", "package");
    }

    /// advance_widths reads the selector after each character: U+23F1 + U+FE0F advances like any
    /// other colour emoji (the package, U+1F4E6, an emoji by default), not like the text glyph.
    #[test]
    fn advance_widths_follow_the_variation_selector() {
        let mut b = LinuxTextBackend::new().unwrap();
        if b.resolve_family(["Noto Color Emoji"]) != "Noto Color Emoji" || b.resolve_family(["Noto Sans Symbols2"]) != "Noto Sans Symbols2" {
            eprintln!("skipped: Noto Color Emoji or Noto Sans Symbols2 not installed");
            return;
        }
        let primary = b.resolve_family(["Liberation Sans"]);
        let d = desc(&primary, 12.0, 600);
        let vs16: f32 = b.advance_widths("\u{23F1}\u{FE0F}", &d).unwrap().iter().sum();
        let package: f32 = b.advance_widths("\u{1F4E6}", &d).unwrap().iter().sum();
        let bare: f32 = b.advance_widths("\u{23F1}", &d).unwrap().iter().sum();
        assert!((vs16 - package).abs() < 0.01, "stopwatch+VS16 {vs16} vs package {package}");
        assert!((bare - package).abs() > 1.0, "the bare stopwatch is the text glyph: {bare} vs {package}");
    }

    /// Chrome 148 on Linux's font ascent / descent (canvas fontBoundingBox, 2026-11-20): hhea
    /// scaled to the size and rounded, then Blink's AscentDescentWithHacks borrow: a descent rounded
    /// DOWN takes one pixel from the ascent. Liberation Sans (hhea 1854 / -434, upem 2048).
    #[test]
    fn line_metrics_round_as_blink_and_borrow_for_a_rounded_down_descent() {
        let mut b = LinuxTextBackend::new().unwrap();
        let family = b.resolve_family(["Liberation Sans"]);
        if family != "Liberation Sans" {
            eprintln!("skipped: Liberation Sans not installed");
            return;
        }
        let chrome = [(10.0, 8.0, 3.0), (12.0, 11.0, 3.0), (13.0, 12.0, 3.0), (14.0, 13.0, 3.0), (16.0, 13.0, 4.0),
            (18.0, 16.0, 4.0), (20.0, 17.0, 5.0), (24.0, 21.0, 6.0), (32.0, 29.0, 7.0), (48.0, 42.0, 11.0)];
        for (size, ascent, descent) in chrome {
            let (a, d, _) = b.line_metrics(&desc(&family, size, 400)).unwrap();
            assert_eq!((a, d), (ascent, descent), "Liberation Sans {size}px");
        }
    }

    /// The same for the bitmap-strike emoji face: its hhea (1900 / -500, upem 2048), not the
    /// strike's size metrics, as Chrome 148 measures it (canvas fontBoundingBox, 2026-11-20).
    #[test]
    fn a_bitmap_emoji_face_takes_its_hhea_metrics() {
        let mut b = LinuxTextBackend::new().unwrap();
        let family = b.resolve_family(["Noto Color Emoji"]);
        if family != "Noto Color Emoji" {
            eprintln!("skipped: Noto Color Emoji not installed");
            return;
        }
        let chrome = [(10.0, 8.0, 3.0), (12.0, 11.0, 3.0), (13.0, 11.0, 4.0), (14.0, 12.0, 4.0), (16.0, 15.0, 4.0),
            (18.0, 16.0, 5.0), (20.0, 19.0, 5.0), (24.0, 22.0, 6.0), (32.0, 30.0, 8.0), (48.0, 45.0, 12.0)];
        for (size, ascent, descent) in chrome {
            let (a, d, _) = b.line_metrics(&desc(&family, size, 400)).unwrap();
            assert_eq!((a, d), (ascent, descent), "Noto Color Emoji {size}px");
        }
    }

    #[test]
    fn an_emoji_has_an_advance_and_color_artwork_when_the_font_is_installed() {
        let mut b = LinuxTextBackend::new().unwrap();
        if !b.resolve_family(["Noto Color Emoji"]).contains("Emoji") {
            return;
        }
        // A primary face without the glyph, so the color fallback is what's
        // under test. (DejaVu Sans carries a monochrome U+1F600.)
        let primary = b.resolve_family(["Liberation Sans"]);
        let d = desc(&primary, 16.0, 400);
        if b.has_glyph(&d, '\u{1F600}') {
            return;
        }
        let adv = b.advance_widths("\u{1F600}", &d).unwrap();
        assert!(adv[0] > 4.0, "{adv:?}");
        let (rgba, w, h, ..) = b.rasterize_color_glyph('\u{1F600}', &d).expect("color glyph");
        assert_eq!(rgba.len(), (w * h * 4) as usize);
        assert!(rgba.chunks(4).any(|p| p[3] > 0));
    }

    #[test]
    fn cached_plan_and_single_pass_fallbacks_match_uncached_shaping() {
        let mut b = LinuxTextBackend::new().unwrap();
        let primary = b.resolve_family(["Liberation Sans", "sans-serif"]);
        let d16 = desc(&primary, 16.0, 400);
        let d24 = desc(&primary, 24.0, 400);
        let d16_bold = desc(&primary, 16.0, 700);

        // 1. Pure Latin prose (zero fallbacks) across multiple sizes, scripts, and punctuation-only runs
        //    must produce identical widths on repeated cached-plan / reused-buffer calls.
        let samples = [
            "AVATAR WA To Tr Ly ffl quick brown fox jumps over the lazy dog 0123456789.",
            "1234567890 !@#$%^&*()",
            "Привет мир — кириллица",
            "Hello\u{200B}World",
            "",
        ];
        for text in samples {
            let (first, fb1) = b.advance_widths_with_fallbacks(text, &d16).unwrap();
            let (second, fb2) = b.advance_widths_with_fallbacks(text, &d16).unwrap();
            assert_eq!(first, second, "cached ShapePlan/buffer diverged on {text:?}");
            assert_eq!(fb1, fb2, "fallback list diverged on {text:?}");
            if text.is_ascii() {
                assert!(fb1.is_empty(), "ASCII prose should have no fallbacks: {fb1:?}");
            }
            // Cross-check against fresh backend instance.
            let mut fresh = LinuxTextBackend::new().unwrap();
            let (fresh_adv, fresh_fb) = fresh.advance_widths_with_fallbacks(text, &d16).unwrap();
            assert_eq!(first, fresh_adv, "cached backend diverged from fresh backend on {text:?}");
            assert_eq!(fb1, fresh_fb);
        }

        // 2. Interleaved sizes and weights reuse faces cleanly without stale FT_Set_Char_Size state.
        let w16_a: f32 = b.advance_widths("TipTap Editor", &d16).unwrap().iter().sum();
        let w24: f32 = b.advance_widths("TipTap Editor", &d24).unwrap().iter().sum();
        let w16_bold: f32 = b.advance_widths("TipTap Editor", &d16_bold).unwrap().iter().sum();
        let w16_b: f32 = b.advance_widths("TipTap Editor", &d16).unwrap().iter().sum();
        assert!((w16_a - w16_b).abs() < 1e-4, "size switch corrupted 16px width: {w16_a} vs {w16_b}");
        assert!((w24 / w16_a - 1.5).abs() < 0.02, "24px/16px ratio unexpected: {w24} / {w16_a}");
        assert!(w16_bold > 0.0);

        // 3. Mixed primary + fallback emoji + variation selector records the exact fallback family set.
        if !b.has_glyph(&d16, '\u{1F600}') && b.resolve_family(["Noto Color Emoji"]).contains("Emoji") {
            let text = "Hi \u{1F600} there \u{23F1}\u{FE0F}!";
            let (adv, fbs) = b.advance_widths_with_fallbacks(text, &d16).unwrap();
            assert_eq!(adv.len(), text.chars().count());
            assert!(
                fbs.iter().any(|f| f.contains("Emoji")),
                "expected emoji fallback family in {fbs:?}"
            );
            // Verify fallback set matches per-char `source_descriptor_varied`.
            let chars: Vec<char> = text.chars().collect();
            let mut expected = Vec::new();
            for (i, &c) in chars.iter().enumerate() {
                if c.is_whitespace() || is_zero_width(c) {
                    continue;
                }
                let src = b.source_descriptor_varied(c, crate::Variation::after(chars.get(i + 1).copied()), &d16);
                if src.family != d16.family && !expected.contains(&src.family) {
                    expected.push(src.family);
                }
            }
            assert_eq!(fbs, expected);
        }
    }
}
