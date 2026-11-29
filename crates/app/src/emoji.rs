//! Colour emoji for the terminal. egui only draws single-colour outlines, so emoji are rasterised here from
//! the system colour font (COLR v0/v1 layers, or sbix/CBDT bitmaps) into textures and painted as images.
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use ab_glyph_rasterizer::{point, Point as RPoint, Rasterizer};
use eframe::egui::{self, Color32, ColorImage, TextureHandle, TextureOptions};
use ttf_parser::colr::{ClipBox, CompositeMode, Paint, Painter};
use ttf_parser::{Face, GlyphId, OutlineBuilder, RasterImageFormat, RgbaColor, Transform};

struct Font {
    data: &'static [u8],
    index: u32,
}

#[derive(Default)]
struct Cache {
    font: Option<Option<Font>>,
    textures: HashMap<(String, u32, u32), Option<TextureHandle>>,
}

static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();

fn font_candidates() -> Vec<(std::path::PathBuf, u32)> {
    let mut out: Vec<(std::path::PathBuf, u32)> = Vec::new();
    #[cfg(windows)]
    {
        let dir = std::path::PathBuf::from(std::env::var_os("WINDIR").unwrap_or_else(|| "C:\\Windows".into())).join("Fonts");
        out.push((dir.join("seguiemj.ttf"), 0));
    }
    #[cfg(target_os = "macos")]
    out.push(("/System/Library/Fonts/Apple Color Emoji.ttc".into(), 0));
    #[cfg(all(unix, not(target_os = "macos")))]
    for f in [
        "/usr/share/fonts/truetype/noto/NotoColorEmoji.ttf",
        "/usr/share/fonts/noto/NotoColorEmoji.ttf",
        "/usr/share/fonts/google-noto-emoji/NotoColorEmoji.ttf",
        "/usr/share/fonts/noto-emoji/NotoColorEmoji.ttf",
        "/usr/share/fonts/TTF/NotoColorEmoji.ttf",
    ] {
        out.push((f.into(), 0));
    }
    out
}

/// Whether a cell's text should be drawn as a colour emoji: emoji-presentation code points, or anything
/// followed by VS16 (U+FE0F). VS15 (U+FE0E) asks for the plain text form.
pub fn wants_color(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(c) = chars.next() else { return false };
    if s.contains('\u{FE0E}') {
        return false;
    }
    s.contains('\u{FE0F}') || is_emoji_presentation(c)
}

fn is_emoji_presentation(c: char) -> bool {
    let u = c as u32;
    matches!(u,
        0x1F004 | 0x1F0CF | 0x1F18E | 0x1F191..=0x1F19A | 0x1F1E6..=0x1F1FF
        | 0x1F300..=0x1F320 | 0x1F32D..=0x1F335 | 0x1F337..=0x1F37C | 0x1F37E..=0x1F393
        | 0x1F3A0..=0x1F3CA | 0x1F3CF..=0x1F3D3 | 0x1F3E0..=0x1F3F0 | 0x1F3F4 | 0x1F3F8..=0x1F43E
        | 0x1F440 | 0x1F442..=0x1F4FC | 0x1F4FF..=0x1F53D | 0x1F54B..=0x1F54E | 0x1F550..=0x1F567
        | 0x1F57A | 0x1F595 | 0x1F596 | 0x1F5A4 | 0x1F5FB..=0x1F64F | 0x1F680..=0x1F6C5 | 0x1F6CC
        | 0x1F6D0..=0x1F6D2 | 0x1F6D5..=0x1F6D7 | 0x1F6DC..=0x1F6DF | 0x1F6EB | 0x1F6EC | 0x1F6F4..=0x1F6FC
        | 0x1F7E0..=0x1F7EB | 0x1F7F0 | 0x1F90C..=0x1F93A | 0x1F93C..=0x1F945 | 0x1F947..=0x1F9FF
        | 0x1FA70..=0x1FAFF
        | 0x231A | 0x231B | 0x23E9..=0x23EC | 0x23F0 | 0x23F3 | 0x25FD | 0x25FE | 0x2614 | 0x2615
        | 0x2648..=0x2653 | 0x267F | 0x2693 | 0x26A1 | 0x26AA | 0x26AB | 0x26BD | 0x26BE | 0x26C4 | 0x26C5
        | 0x26CE | 0x26D4 | 0x26EA | 0x26F2 | 0x26F3 | 0x26F5 | 0x26FA | 0x26FD | 0x2705 | 0x270A | 0x270B
        | 0x2728 | 0x274C | 0x274E | 0x2753..=0x2755 | 0x2757 | 0x2795..=0x2797 | 0x27B0 | 0x27BF
        | 0x2B1B | 0x2B1C | 0x2B50 | 0x2B55)
}

/// A texture with the colour emoji for `s`, rasterised for a `w`×`h` pixel box, or None when the colour font
/// has no colour glyph for it (the caller then draws it as text).
pub fn texture(ctx: &egui::Context, s: &str, w: u32, h: u32) -> Option<TextureHandle> {
    if w == 0 || h == 0 {
        return None;
    }
    let mut cache = CACHE.get_or_init(Default::default).lock().ok()?;
    let key = (s.to_owned(), w, h);
    if let Some(t) = cache.textures.get(&key) {
        return t.clone();
    }
    if cache.textures.len() > 1024 {
        cache.textures.clear(); // e.g. after many font size changes
    }
    let font = cache
        .font
        .get_or_insert_with(|| font_candidates().into_iter().find_map(|(p, index)| Some(Font { data: crate::fonts::load(&p)?, index })))
        .as_ref()?;
    let tex = render(font, s, w, h).map(|img| ctx.load_texture(format!("emoji:{s}:{w}x{h}"), img, TextureOptions::LINEAR));
    cache.textures.insert(key, tex.clone());
    tex
}

fn render(font: &Font, s: &str, w: u32, h: u32) -> Option<ColorImage> {
    let face = Face::parse(font.data, font.index).ok()?;
    let glyphs = shape(&face, s)?;
    if glyphs.iter().all(|g| face.is_color_glyph(*g)) {
        return render_colr(&face, &glyphs, w, h);
    }
    let [gid] = glyphs[..] else { return None };
    let ppem = w.max(h).min(u16::MAX as u32) as u16;
    let img = face.glyph_raster_image(gid, ppem)?;
    if img.format != RasterImageFormat::PNG {
        return None;
    }
    decode_png(img.data)
}

/// The glyphs the font draws for `s`. Multi-part sequences (ZWJ families and professions, skin tones,
/// keycaps, flags) come out of GSUB as one ligature glyph, or (Segoe UI Emoji) as component glyphs meant to
/// be drawn side by side. None unless every glyph is a colour one.
fn shape(face: &Face, s: &str) -> Option<Vec<GlyphId>> {
    let stripped: String = s.chars().filter(|c| !matches!(c, '\u{FE0E}' | '\u{FE0F}')).collect();
    for text in [s, stripped.as_str()] {
        let Some(mut glyphs) = text.chars().map(|c| face.glyph_index(c)).collect::<Option<Vec<_>>>() else { continue };
        if glyphs.len() > 1 {
            ligate(face, &mut glyphs);
        }
        let colour = |g: &GlyphId| face.is_color_glyph(*g) || face.glyph_raster_image(*g, 64).is_some();
        if !glyphs.is_empty() && glyphs.iter().all(colour) {
            return Some(glyphs);
        }
    }
    None
}

/// Runs the `ccmp`, `liga` and `rlig` lookups over `glyphs`. A small GSUB engine: single, multiple, ligature
/// and chained-context substitution, no lookup flags or mark skipping. That is what emoji fonts use to join
/// their sequences; real text shaping (scripts, positioning) isn't needed here.
fn ligate(face: &Face, glyphs: &mut Vec<GlyphId>) {
    let Some(gsub) = face.tables().gsub else { return };
    let wanted = [ttf_parser::Tag::from_bytes(b"ccmp"), ttf_parser::Tag::from_bytes(b"liga"), ttf_parser::Tag::from_bytes(b"rlig")];
    let mut lookups: Vec<u16> = gsub.features.into_iter().filter(|f| wanted.contains(&f.tag)).flat_map(|f| f.lookup_indices).collect();
    lookups.sort_unstable();
    lookups.dedup();
    for li in lookups {
        let mut pos = 0;
        while pos < glyphs.len() {
            apply_lookup(&gsub, li, glyphs, pos, 0);
            pos += 1;
        }
    }
}

/// Applies lookup `li` at `pos` (first matching subtable). Returns whether anything was substituted.
fn apply_lookup(gsub: &ttf_parser::opentype_layout::LayoutTable, li: u16, g: &mut Vec<GlyphId>, pos: usize, depth: u8) -> bool {
    use ttf_parser::gsub::{SingleSubstitution, SubstitutionSubtable as S};
    use ttf_parser::opentype_layout::ChainedContextLookup as C;
    let Some(lookup) = gsub.lookups.get(li) else { return false };
    if pos >= g.len() || depth > 8 {
        return false;
    }
    let cur = g[pos];
    for si in 0..lookup.subtables.len() {
        match lookup.subtables.get::<S>(si) {
            Some(S::Single(SingleSubstitution::Format1 { coverage, delta })) => {
                if coverage.get(cur).is_some() {
                    g[pos] = GlyphId((cur.0 as i32 + delta as i32) as u16);
                    return true;
                }
            }
            Some(S::Single(SingleSubstitution::Format2 { coverage, substitutes })) => {
                if let Some(s) = coverage.get(cur).and_then(|ci| substitutes.get(ci)) {
                    g[pos] = s;
                    return true;
                }
            }
            Some(S::Multiple(sub)) => {
                if let Some(seq) = sub.coverage.get(cur).and_then(|ci| sub.sequences.get(ci)) {
                    g.splice(pos..=pos, seq.substitutes);
                    return true;
                }
            }
            Some(S::Ligature(sub)) => {
                let Some(set) = sub.coverage.get(cur).and_then(|ci| sub.ligature_sets.get(ci)) else { continue };
                for lig in set {
                    let n = lig.components.len() as usize;
                    if pos + n < g.len() && lig.components.into_iter().enumerate().all(|(k, c)| g[pos + 1 + k] == c) {
                        g.splice(pos..=pos + n, [lig.glyph]);
                        return true;
                    }
                }
            }
            Some(S::ChainContext(ctx)) => {
                // Each format matches backtrack (before pos, nearest first), input (from pos) and lookahead
                // (after the input); on a match its records apply nested lookups inside the input.
                let at = |i: isize| -> Option<GlyphId> { usize::try_from(pos as isize + i).ok().and_then(|i| g.get(i).copied()) };
                let records: Option<Vec<ttf_parser::opentype_layout::SequenceLookupRecord>> = match ctx {
                    C::Format1 { coverage, sets } => coverage.get(cur).and_then(|ci| sets.get(ci)).and_then(|set| {
                        set.into_iter().find_map(|r| {
                            let n = r.input.len() as isize;
                            let ok = r.backtrack.into_iter().enumerate().all(|(i, v)| at(-1 - i as isize) == Some(GlyphId(v)))
                                && r.input.into_iter().enumerate().all(|(i, v)| at(1 + i as isize) == Some(GlyphId(v)))
                                && r.lookahead.into_iter().enumerate().all(|(i, v)| at(1 + n + i as isize) == Some(GlyphId(v)));
                            ok.then(|| r.lookups.into_iter().collect())
                        })
                    }),
                    C::Format2 { coverage, backtrack_classes, input_classes, lookahead_classes, sets } => {
                        coverage.get(cur).and_then(|_| sets.get(input_classes.get(cur))).and_then(|set| {
                            set.into_iter().find_map(|r| {
                                let n = r.input.len() as isize;
                                let ok = r.backtrack.into_iter().enumerate().all(|(i, v)| at(-1 - i as isize).is_some_and(|x| backtrack_classes.get(x) == v))
                                    && r.input.into_iter().enumerate().all(|(i, v)| at(1 + i as isize).is_some_and(|x| input_classes.get(x) == v))
                                    && r.lookahead.into_iter().enumerate().all(|(i, v)| at(1 + n + i as isize).is_some_and(|x| lookahead_classes.get(x) == v));
                                ok.then(|| r.lookups.into_iter().collect())
                            })
                        })
                    }
                    C::Format3 { coverage, backtrack_coverages, input_coverages, lookahead_coverages, lookups } => {
                        let n = 1 + input_coverages.len() as isize; // `coverage` is the first input glyph
                        let ok = coverage.get(cur).is_some()
                            && backtrack_coverages.into_iter().enumerate().all(|(i, c)| at(-1 - i as isize).is_some_and(|x| c.get(x).is_some()))
                            && input_coverages.into_iter().enumerate().all(|(i, c)| at(1 + i as isize).is_some_and(|x| c.get(x).is_some()))
                            && lookahead_coverages.into_iter().enumerate().all(|(i, c)| at(n + i as isize).is_some_and(|x| c.get(x).is_some()));
                        ok.then(|| lookups.into_iter().collect())
                    }
                };
                let Some(records) = records else { continue };
                // Indices refer to the input as matched; shift later ones when a nested lookup changes the length.
                let mut shift: isize = 0;
                for r in records {
                    let before = g.len() as isize;
                    let p = pos as isize + r.sequence_index as isize + shift;
                    if p >= 0 {
                        apply_lookup(gsub, r.lookup_list_index, g, p as usize, depth + 1);
                    }
                    shift += g.len() as isize - before;
                }
                return true;
            }
            _ => {}
        }
    }
    false
}

fn decode_png(data: &[u8]) -> Option<ColorImage> {
    let mut dec = png::Decoder::new(std::io::Cursor::new(data));
    dec.set_transformations(png::Transformations::normalize_to_color8() | png::Transformations::ALPHA);
    let mut reader = dec.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    let (w, h) = (info.width as usize, info.height as usize);
    let px: Vec<u8> = match info.color_type {
        png::ColorType::Rgba => buf[..w * h * 4].to_vec(),
        png::ColorType::GrayscaleAlpha => buf[..w * h * 2].chunks(2).flat_map(|p| [p[0], p[0], p[0], p[1]]).collect(),
        _ => return None,
    };
    Some(ColorImage::from_rgba_unmultiplied([w, h], &px))
}

/// 2×3 affine matrix, same layout as ttf-parser's `Transform` (x' = a·x + c·y + e, y' = b·x + d·y + f).
#[derive(Clone, Copy)]
struct Mat([f32; 6]);

impl Mat {
    fn from(t: Transform) -> Self {
        Mat([t.a, t.b, t.c, t.d, t.e, t.f])
    }
    /// self ∘ o: apply `o` first.
    fn then(self, o: Mat) -> Mat {
        let [a, b, c, d, e, f] = self.0;
        let [a2, b2, c2, d2, e2, f2] = o.0;
        Mat([a * a2 + c * b2, b * a2 + d * b2, a * c2 + c * d2, b * c2 + d * d2, a * e2 + c * f2 + e, b * e2 + d * f2 + f])
    }
    fn apply(&self, x: f32, y: f32) -> (f32, f32) {
        let [a, b, c, d, e, f] = self.0;
        (a * x + c * y + e, b * x + d * y + f)
    }
    fn invert(&self) -> Option<Mat> {
        let [a, b, c, d, e, f] = self.0;
        let det = a * d - b * c;
        if det.abs() < 1e-12 {
            return None;
        }
        let (ia, ib, ic, id) = (d / det, -b / det, -c / det, a / det);
        Some(Mat([ia, ib, ic, id, -(ia * e + ic * f), -(ib * e + id * f)]))
    }
}

/// Rasterises outlines (in glyph space) to a coverage mask in pixel space.
struct Outline<'r> {
    m: Mat,
    w: f32,
    h: f32,
    r: &'r mut Rasterizer,
    start: RPoint,
    last: RPoint,
}

impl Outline<'_> {
    fn p(&self, x: f32, y: f32) -> RPoint {
        let (x, y) = self.m.apply(x, y);
        // Off-canvas parts only shift coverage horizontally, so clamping keeps the result and stops the
        // rasterizer from indexing (and overflowing) outside its buffer.
        point(x.clamp(0.0, self.w), y.clamp(0.0, self.h))
    }
}

impl OutlineBuilder for Outline<'_> {
    fn move_to(&mut self, x: f32, y: f32) {
        self.start = self.p(x, y);
        self.last = self.start;
    }
    fn line_to(&mut self, x: f32, y: f32) {
        let p = self.p(x, y);
        self.r.draw_line(self.last, p);
        self.last = p;
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        let (c, p) = (self.p(x1, y1), self.p(x, y));
        self.r.draw_quad(self.last, c, p);
        self.last = p;
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        let (c1, c2, p) = (self.p(x1, y1), self.p(x2, y2), self.p(x, y));
        self.r.draw_cubic(self.last, c1, c2, p);
        self.last = p;
    }
    fn close(&mut self) {
        if self.last != self.start {
            self.r.draw_line(self.last, self.start);
        }
        self.last = self.start;
    }
}

struct Canvas<'a, 'f> {
    face: &'f Face<'a>,
    w: usize,
    h: usize,
    /// Glyph space → pixels (scale, y flip, centring).
    base: Mat,
    transforms: Vec<Mat>,
    clips: Vec<Vec<f32>>,
    /// The last outlined glyph not yet turned into a clip (COLR v0 paints it directly).
    outline: Option<Vec<f32>>,
    /// Premultiplied RGBA in 0..1.
    px: Vec<[f32; 4]>,
}

impl<'a> Canvas<'a, '_> {
    fn ctm(&self) -> Mat {
        self.transforms.last().map_or(self.base, |t| self.base.then(*t))
    }

    fn mask(&self, draw: impl FnOnce(&mut Outline)) -> Vec<f32> {
        let mut r = Rasterizer::new(self.w, self.h);
        let mut o = Outline { m: self.ctm(), w: self.w as f32, h: self.h as f32, r: &mut r, start: point(0.0, 0.0), last: point(0.0, 0.0) };
        draw(&mut o);
        let mut mask = vec![0.0; self.w * self.h];
        r.for_each_pixel(|i, a| mask[i] = a.min(1.0));
        mask
    }

    fn intersect(&self, mut m: Vec<f32>) -> Vec<f32> {
        if let Some(top) = self.clips.last() {
            m.iter_mut().zip(top).for_each(|(a, b)| *a *= b);
        }
        m
    }

    fn fill(&mut self, color_at: impl Fn(f32, f32) -> [f32; 4]) {
        let cover = match self.outline.as_ref() {
            Some(o) => self.intersect(o.clone()),
            None => self.intersect(vec![1.0; self.w * self.h]),
        };
        let Some(inv) = self.ctm().invert() else { return };
        for (i, cov) in cover.iter().enumerate() {
            if *cov <= 0.0 {
                continue;
            }
            let (x, y) = ((i % self.w) as f32 + 0.5, (i / self.w) as f32 + 0.5);
            let (gx, gy) = inv.apply(x, y);
            let c = color_at(gx, gy);
            let a = c[3] * cov;
            let d = &mut self.px[i];
            for k in 0..3 {
                d[k] = c[k] * a + d[k] * (1.0 - a);
            }
            d[3] = a + d[3] * (1.0 - a);
        }
    }
}

fn rgba(c: RgbaColor) -> [f32; 4] {
    [c.red as f32 / 255.0, c.green as f32 / 255.0, c.blue as f32 / 255.0, c.alpha as f32 / 255.0]
}

/// Colour at `t` along sorted stops (pad/repeat/reflect applied by the caller).
fn color_line(stops: &[(f32, [f32; 4])], t: f32) -> [f32; 4] {
    let Some(first) = stops.first() else { return [0.0; 4] };
    if t <= first.0 {
        return first.1;
    }
    for w in stops.windows(2) {
        let ((t0, c0), (t1, c1)) = (w[0], w[1]);
        if t <= t1 {
            let f = if t1 > t0 { (t - t0) / (t1 - t0) } else { 1.0 };
            return std::array::from_fn(|k| c0[k] + (c1[k] - c0[k]) * f);
        }
    }
    stops.last().unwrap().1
}

fn extend(t: f32, mode: ttf_parser::colr::GradientExtend) -> f32 {
    use ttf_parser::colr::GradientExtend::*;
    match mode {
        Pad => t,
        Repeat => t - t.floor(),
        Reflect => {
            let r = t.rem_euclid(2.0);
            if r > 1.0 {
                2.0 - r
            } else {
                r
            }
        }
    }
}

fn stops(it: impl Iterator<Item = ttf_parser::colr::ColorStop>) -> Vec<(f32, [f32; 4])> {
    let mut v: Vec<_> = it.map(|s| (s.stop_offset, rgba(s.color))).collect();
    v.sort_by(|a, b| a.0.total_cmp(&b.0));
    v
}

impl<'a> Painter<'a> for Canvas<'a, '_> {
    fn outline_glyph(&mut self, glyph_id: GlyphId) {
        let face = self.face;
        self.outline = Some(self.mask(|o| {
            face.outline_glyph(glyph_id, o);
        }));
    }

    fn paint(&mut self, paint: Paint<'a>) {
        match paint {
            Paint::Solid(c) => {
                let c = rgba(c);
                self.fill(|_, _| c);
            }
            Paint::LinearGradient(g) => {
                let st = stops(g.stops(0, &[]));
                // The gradient runs from p0 to p1 projected onto the normal of p0→p2.
                let (nx, ny) = (-(g.y2 - g.y0), g.x2 - g.x0);
                let nn = nx * nx + ny * ny;
                let (dx, dy) = if nn > 1e-6 {
                    let k = ((g.x1 - g.x0) * nx + (g.y1 - g.y0) * ny) / nn;
                    (nx * k, ny * k)
                } else {
                    (g.x1 - g.x0, g.y1 - g.y0)
                };
                let dd = (dx * dx + dy * dy).max(1e-6);
                let (x0, y0, ext) = (g.x0, g.y0, g.extend);
                self.fill(|x, y| color_line(&st, extend(((x - x0) * dx + (y - y0) * dy) / dd, ext)));
            }
            Paint::RadialGradient(g) => {
                let st = stops(g.stops(0, &[]));
                let (cx, cy, r0) = (g.x0, g.y0, g.r0);
                let (dcx, dcy, dr) = (g.x1 - g.x0, g.y1 - g.y0, g.r1 - g.r0);
                let ext = g.extend;
                self.fill(move |x, y| {
                    // Largest t with |p - c(t)| = r(t), r(t) >= 0 (two-point conical gradient).
                    let (px, py) = (x - cx, y - cy);
                    let a = dcx * dcx + dcy * dcy - dr * dr;
                    let b = px * dcx + py * dcy + r0 * dr;
                    let c = px * px + py * py - r0 * r0;
                    let t = if a.abs() < 1e-6 {
                        if b.abs() < 1e-6 {
                            return [0.0; 4];
                        }
                        c / (2.0 * b)
                    } else {
                        let disc = b * b - a * c;
                        if disc < 0.0 {
                            return [0.0; 4];
                        }
                        let sq = disc.sqrt();
                        let (t1, t2) = ((b + sq) / a, (b - sq) / a);
                        let (hi, lo) = if t1 > t2 { (t1, t2) } else { (t2, t1) };
                        if r0 + hi * dr >= 0.0 {
                            hi
                        } else if r0 + lo * dr >= 0.0 {
                            lo
                        } else {
                            return [0.0; 4];
                        }
                    };
                    color_line(&st, extend(t, ext))
                });
            }
            Paint::SweepGradient(g) => {
                let st = stops(g.stops(0, &[]));
                let (cx, cy, a0, a1, ext) = (g.center_x, g.center_y, g.start_angle, g.end_angle, g.extend);
                self.fill(move |x, y| {
                    let ang = (y - cy).atan2(x - cx).to_degrees().rem_euclid(360.0);
                    let t = if (a1 - a0).abs() > 1e-6 { (ang - a0) / (a1 - a0) } else { 0.0 };
                    color_line(&st, extend(t, ext))
                });
            }
        }
    }

    fn push_clip(&mut self) {
        let m = self.outline.take().unwrap_or_else(|| vec![0.0; self.w * self.h]);
        let m = self.intersect(m);
        self.clips.push(m);
    }

    fn push_clip_box(&mut self, b: ClipBox) {
        let m = self.mask(|o| {
            o.move_to(b.x_min, b.y_min);
            o.line_to(b.x_max, b.y_min);
            o.line_to(b.x_max, b.y_max);
            o.line_to(b.x_min, b.y_max);
            o.close();
        });
        let m = self.intersect(m);
        self.clips.push(m);
    }

    fn pop_clip(&mut self) {
        self.clips.pop();
    }

    // Composite modes other than source-over are rare in emoji fonts; layers then equal direct painting.
    fn push_layer(&mut self, _mode: CompositeMode) {}
    fn pop_layer(&mut self) {}

    fn push_transform(&mut self, t: Transform) {
        let cur = self.transforms.last().copied().unwrap_or(Mat([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]));
        self.transforms.push(cur.then(Mat::from(t)));
    }

    fn pop_transform(&mut self) {
        self.transforms.pop();
    }
}

fn render_colr(face: &Face, glyphs: &[GlyphId], w: u32, h: u32) -> Option<ColorImage> {
    let (w, h) = (w as usize, h as usize);
    // Glyphs sit at their pen positions; the box to fit is the union of the advances × ascender..descender
    // and every glyph's clip box (emoji art and family components reach past the ascender).
    let advance = |g: GlyphId| face.glyph_hor_advance(g).map_or(face.units_per_em() as f32, |a| a as f32);
    let (mut x0, mut x1, mut y0, mut y1) = (0.0f32, 0.0f32, face.descender() as f32, face.ascender() as f32);
    let mut pens = Vec::with_capacity(glyphs.len());
    let mut pen = 0.0;
    for g in glyphs {
        pens.push(pen);
        let b = face.tables().colr.and_then(|c| c.clip_box(*g, &[])).or_else(|| {
            face.glyph_bounding_box(*g).map(|r| ttf_parser::RectF { x_min: r.x_min as f32, y_min: r.y_min as f32, x_max: r.x_max as f32, y_max: r.y_max as f32 })
        });
        if let Some(b) = b {
            (x0, x1, y0, y1) = (x0.min(pen + b.x_min), x1.max(pen + b.x_max), y0.min(b.y_min), y1.max(b.y_max));
        }
        pen += advance(*g);
        x1 = x1.max(pen);
    }
    let (bw, bh) = ((x1 - x0).max(1.0), (y1 - y0).max(1.0));
    let s = (w as f32 / bw).min(h as f32 / bh);
    let ox = (w as f32 - bw * s) / 2.0 - x0 * s;
    let oy = (h as f32 - bh * s) / 2.0 + y1 * s;
    let mut canvas = Canvas { face, w, h, base: Mat([s, 0.0, 0.0, -s, ox, oy]), transforms: Vec::new(), clips: Vec::new(), outline: None, px: vec![[0.0; 4]; w * h] };
    for (g, pen) in glyphs.iter().zip(pens) {
        canvas.base = Mat([s, 0.0, 0.0, -s, ox + pen * s, oy]);
        canvas.outline = None;
        face.paint_color_glyph(*g, 0, RgbaColor::new(0, 0, 0, 255), &mut canvas)?;
    }
    let pixels = canvas
        .px
        .iter()
        .map(|p| {
            let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            Color32::from_rgba_premultiplied(q(p[0]), q(p[1]), q(p[2]), q(p[3]))
        })
        .collect();
    Some(ColorImage { size: [w, h], pixels })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presentation() {
        assert!(wants_color("😀"));
        assert!(wants_color("❤\u{FE0F}"));
        assert!(!wants_color("❤"));
        assert!(!wants_color("✔"));
        assert!(!wants_color("😀\u{FE0E}"));
        assert!(!wants_color("a"));
    }

    /// Renders a few emoji with the system colour font, if there is one, and checks they came out coloured.
    #[test]
    fn renders_colour() {
        let Some(font) = font_candidates().into_iter().find_map(|(p, index)| Some(Font { data: crate::fonts::load(&p)?, index })) else {
            eprintln!("no colour emoji font on this system");
            return;
        };
        let list = ["😀", "😂", "🥰", "😎", "🤔", "🚀", "❤\u{FE0F}", "👍", "🎉", "☕", "🔥", "🐧", "🌍", "🍕", "✅", "❌", "👨\u{200D}👩\u{200D}👧", "🧑\u{200D}💻", "👍🏽","🏳\u{FE0F}\u{200D}🌈", "1\u{FE0F}\u{20E3}"];
        let n = 64;
        let mut sheet = vec![0u8; list.len() * n * n * 4];
        for (k, s) in list.iter().enumerate() {
            let img = render(&font, s, n as u32, n as u32).unwrap_or_else(|| panic!("{s} not rendered"));
            let opaque = img.pixels.iter().filter(|p| p.a() > 128).count();
            let colourful = img.pixels.iter().filter(|p| p.a() > 128 && (p.r().abs_diff(p.g()) > 40 || p.g().abs_diff(p.b()) > 40)).count();
            assert!(opaque > 400, "{s}: only {opaque} opaque pixels");
            assert!(colourful > 80, "{s}: not coloured");
            for (i, p) in img.pixels.iter().enumerate() {
                let o = ((i / n) * list.len() * n + k * n + i % n) * 4;
                let a = p.a() as u32; // premultiplied, composited over white
                sheet[o..o + 4].copy_from_slice(&[(p.r() as u32 + 255 - a) as u8, (p.g() as u32 + 255 - a) as u8, (p.b() as u32 + 255 - a) as u8, 255]);
            }
        }
        // MYSSH_EMOJI_DUMP=<dir>: write the results as one strip for eyeballing.
        if let Some(dir) = std::env::var_os("MYSSH_EMOJI_DUMP") {
            let f = std::fs::File::create(std::path::Path::new(&dir).join("emoji.png")).unwrap();
            let mut e = png::Encoder::new(f, (list.len() * n) as u32, n as u32);
            e.set_color(png::ColorType::Rgba);
            e.write_header().unwrap().write_image_data(&sheet).unwrap();
        }
    }
}
