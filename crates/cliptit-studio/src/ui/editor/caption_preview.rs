//! Styled subtitle preview overlay for the clip editor program monitor.
//!
//! Renders crisp rounded double strokes and soft drop shadows with `ab_glyph`
//! into bounded, cached `rune::Pixels` bitmaps. Falls back to Rune native text
//! when glyphs require system font fallback or complex-script shaping.

use super::caption_fonts;
use ab_glyph::{Font, FontRef, GlyphId, OutlinedGlyph, PxScale, ScaleFont, point};
use cliptit_core::SubtitleStyle;
use rune::{Align, Color, El, ImageFilter, Pixels, TextStyle, col, el, text};
use std::{cell::RefCell, sync::OnceLock};

const OVERLAY_KEY: &str = "edit-caption-overlay";
const BITMAP_KEY: &str = "edit-caption-bitmap";
const FALLBACK_KEY: &str = "edit-caption-fallback";

const REF_HEIGHT: f32 = 1080.0;
const SAFE_WIDTH_RATIO: f32 = 0.88;
const MAX_SAFE_HEIGHT_RATIO: f32 = 0.72;
const TARGET_RASTER_SCALE: f32 = 2.0;
const MAX_BITMAP_DIM: u32 = 2048;
const MAX_BITMAP_PIXELS: u64 = 2048 * 1024;
const MAX_CACHE_ENTRIES: usize = 24;
const MAX_CACHE_BYTES: usize = 16 * 1024 * 1024;

// Unit vector at 60 degrees down-right for natural broadcast drop shadows.
const SHADOW_DIR_X: f32 = 0.5;
const SHADOW_DIR_Y: f32 = 0.866_025_4;
const SHADOW_BLUR_FACTOR: f32 = 0.42;
const SHADOW_ALPHA: f32 = 0.82;

const MIN_FONT_SIZE: u16 = 24;
const MAX_FONT_SIZE: u16 = 180;
const MAX_STROKE_PX: u8 = 24;
const MAX_SHADOW_PX: u8 = 30;
const MAX_BOTTOM_PCT: u8 = 80;

const DEFAULT_FILL_RGB: [u8; 3] = [255, 255, 255];
const DEFAULT_INNER_RGB: [u8; 3] = [0, 0, 0];
const DEFAULT_OUTER_RGB: [u8; 3] = [255, 255, 255];
const DEFAULT_SHADOW_RGB: [u8; 3] = [0, 0, 0];

const LILITA_ONE_BYTES: &[u8] = include_bytes!("../../../../../assets/fonts/LilitaOne-Regular.ttf");
const BANGERS_BYTES: &[u8] = include_bytes!("../../../../../assets/fonts/Bangers-Regular.ttf");
const IBM_PLEX_SANS_BYTES: &[u8] = include_bytes!("../../../../../assets/fonts/IBMPlexSans.ttf");

struct FontSet {
    lilita_one: FontRef<'static>,
    bangers: FontRef<'static>,
    ibm_plex_sans: FontRef<'static>,
}

static FONTS: OnceLock<FontSet> = OnceLock::new();

fn fonts() -> &'static FontSet {
    FONTS.get_or_init(|| FontSet {
        lilita_one: FontRef::try_from_slice(LILITA_ONE_BYTES)
            .expect("bundled LilitaOne-Regular.ttf must be valid"),
        bangers: FontRef::try_from_slice(BANGERS_BYTES)
            .expect("bundled Bangers-Regular.ttf must be valid"),
        ibm_plex_sans: FontRef::try_from_slice(IBM_PLEX_SANS_BYTES)
            .expect("bundled IBMPlexSans.ttf must be valid"),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FontChoice {
    LilitaOne,
    Bangers,
    IbmPlexSans,
    System(&'static str),
}

impl FontChoice {
    fn from_name(name: &str) -> Self {
        match caption_fonts::canonical_name(name.trim()) {
            Some("Lilita One") => Self::LilitaOne,
            Some("Bangers") => Self::Bangers,
            Some("IBM Plex Sans") | None => Self::IbmPlexSans,
            Some(name) => Self::System(name),
        }
    }

    fn fallback_weight(self) -> f32 {
        match self {
            Self::LilitaOne | Self::Bangers => 800.0,
            Self::IbmPlexSans => 700.0,
            Self::System(_) => 400.0,
        }
    }

    fn fallback_italic(self) -> bool {
        matches!(self, Self::Bangers)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RasterKey {
    font: FontChoice,
    size: u16,
    fill: [u8; 3],
    inner_color: [u8; 3],
    outer_color: [u8; 3],
    shadow_color: [u8; 3],
    inner_px: u8,
    outer_px: u8,
    shadow_px: u8,
    uppercase: bool,
    width_px: u32,
    height_px: u32,
}

#[derive(Clone)]
struct RenderedBitmap {
    pixels: Pixels,
    logical_w: f32,
    logical_h: f32,
    origin_x: f32,
    bottom_anchor_y: f32,
    bytes: usize,
}

#[derive(Clone)]
struct FallbackPlan {
    display_text: String,
    font_pt: f32,
    inner_pt: f32,
    outer_pt: f32,
    shadow_pt: f32,
    safe_w: f32,
    estimated_h: f32,
}

#[derive(Clone)]
enum CachedRender {
    Empty,
    Bitmap(RenderedBitmap),
    Fallback(FallbackPlan),
}

impl CachedRender {
    fn byte_size(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Bitmap(bitmap) => bitmap.bytes,
            Self::Fallback(plan) => plan.display_text.len(),
        }
    }
}

struct CacheEntry {
    text: String,
    key: RasterKey,
    render: CachedRender,
    last_used: u64,
}

#[derive(Default)]
struct CaptionCache {
    entries: Vec<CacheEntry>,
    total_bytes: usize,
    clock: u64,
}

impl CaptionCache {
    fn get_or_insert(
        &mut self,
        raw_text: &str,
        key: RasterKey,
        build: impl FnOnce() -> CachedRender,
    ) -> CachedRender {
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.key == key && entry.text == raw_text)
        {
            self.clock = self.clock.wrapping_add(1);
            entry.last_used = self.clock;
            return entry.render.clone();
        }

        let render = build();
        let entry_bytes = render.byte_size();
        self.clock = self.clock.wrapping_add(1);
        self.entries.push(CacheEntry {
            text: raw_text.to_string(),
            key,
            render: render.clone(),
            last_used: self.clock,
        });
        self.total_bytes = self.total_bytes.saturating_add(entry_bytes);
        self.evict_excess();
        render
    }

    fn evict_excess(&mut self) {
        while self.entries.len() > 1
            && (self.entries.len() > MAX_CACHE_ENTRIES || self.total_bytes > MAX_CACHE_BYTES)
        {
            if let Some((victim_idx, _)) = self
                .entries
                .iter()
                .enumerate()
                .min_by_key(|(_, entry)| entry.last_used)
            {
                let removed = self.entries.swap_remove(victim_idx);
                self.total_bytes = self.total_bytes.saturating_sub(removed.render.byte_size());
            } else {
                break;
            }
        }
    }
}

thread_local! {
    static CACHE: RefCell<CaptionCache> = RefCell::new(CaptionCache::default());
}

fn raster_key(style: &SubtitleStyle, w: f32, h: f32) -> RasterKey {
    RasterKey {
        font: FontChoice::from_name(&style.font),
        size: style.size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE),
        fill: parse_hex_rgb(&style.fill, DEFAULT_FILL_RGB),
        inner_color: parse_hex_rgb(&style.inner_color, DEFAULT_INNER_RGB),
        outer_color: parse_hex_rgb(&style.outer_color, DEFAULT_OUTER_RGB),
        shadow_color: parse_hex_rgb(&style.shadow_color, DEFAULT_SHADOW_RGB),
        inner_px: style.inner_px.min(MAX_STROKE_PX),
        outer_px: style.outer_px.min(MAX_STROKE_PX),
        shadow_px: style.shadow_px.min(MAX_SHADOW_PX),
        uppercase: style.uppercase,
        width_px: w.round().clamp(1.0, u32::MAX as f32) as u32,
        height_px: h.round().clamp(1.0, u32::MAX as f32) as u32,
    }
}

// Build the next cue away from the UI thread. Only the latest request and
// one finished image can be pending. Misses on explicit seeks render now.
type Request = (String, RasterKey);
struct Preload {
    queue: std::sync::mpsc::SyncSender<Request>,
    ready: std::sync::mpsc::Receiver<(Request, CachedRender)>,
    last: Option<Request>,
}
impl Preload {
    fn new() -> Option<Self> {
        let (queue, rx) = std::sync::mpsc::sync_channel::<Request>(1);
        let (done, ready) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("subtitle-preview".into())
            .spawn(move || {
                while let Ok(request) = rx.recv() {
                    let render = build_caption(&request.0, request.1);
                    if done.send((request, render)).is_err() {
                        break;
                    }
                }
            })
            .ok()?;
        Some(Self {
            queue,
            ready,
            last: None,
        })
    }
}
thread_local! {
    static PRELOAD:RefCell<Option<Preload>>=RefCell::new(Preload::new());
}

pub(super) fn prepare(next: Option<&str>, style: &SubtitleStyle, width: f32, height: f32) {
    if width <= 0. || height <= 0. {
        return;
    }
    PRELOAD.with(|preload| {
        let mut state = preload.borrow_mut();
        let Some(worker) = state.as_mut() else { return };
        while let Ok(((text, key), render)) = worker.ready.try_recv() {
            if worker
                .last
                .as_ref()
                .is_some_and(|(t, k)| *t == text && *k == key)
            {
                worker.last = None;
            }
            CACHE.with(|cache| cache.borrow_mut().get_or_insert(&text, key, || render));
        }
        let Some(text) = next else { return };
        let key = raster_key(style, width, height);
        if worker
            .last
            .as_ref()
            .is_some_and(|(t, k)| t == text && *k == key)
            || CACHE.with(|cache| {
                cache
                    .borrow()
                    .entries
                    .iter()
                    .any(|entry| entry.text == text && entry.key == key)
            })
        {
            return;
        }
        let request = (text.to_owned(), key);
        if worker.queue.try_send(request.clone()).is_ok() {
            worker.last = Some(request);
        }
    });
}

/// Renders a transparent `width x height` subtitle overlay positioned over the
/// program video frame, clipped to the frame bounds.
pub(super) fn view(text_value: &str, style: &SubtitleStyle, width: f32, height: f32) -> El {
    let valid_dims = width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0;
    let w = if valid_dims { width } else { 0.0 };
    let h = if valid_dims { height } else { 0.0 };

    if !valid_dims || text_value.trim().is_empty() {
        return empty_overlay(w, h);
    }

    let key = raster_key(style, w, h);
    let bottom_pct = style.bottom.min(MAX_BOTTOM_PCT) as f32;
    let bottom_margin = h * (bottom_pct / 100.0);

    let rendered = CACHE.with(|cache| {
        cache
            .borrow_mut()
            .get_or_insert(text_value, key, || build_caption(text_value, key))
    });

    match rendered {
        CachedRender::Empty => empty_overlay(w, h),
        CachedRender::Bitmap(bitmap) => {
            // Downscale the cached bitmap only when the requested margin
            // would push the first line beyond the top of the picture.
            let available = h - bottom_margin;
            let scale = (available / bitmap.bottom_anchor_y).min(1.);
            let left = (w * 0.5) - bitmap.origin_x * scale;
            let top = (available - bitmap.bottom_anchor_y * scale).max(0.);
            el().key(OVERLAY_KEY).w(w).h(h).clip_soft(0.0).child(
                el().key(BITMAP_KEY)
                    .absolute(left, top)
                    .frame_motion(rune::Anim::INSTANT)
                    .size(bitmap.logical_w * scale, bitmap.logical_h * scale)
                    .pixels(&bitmap.pixels)
                    .image_filter(ImageFilter::Linear),
            )
        }
        CachedRender::Fallback(plan) => build_fallback_overlay(w, h, bottom_margin, key, &plan),
    }
}

fn empty_overlay(w: f32, h: f32) -> El {
    el().key(OVERLAY_KEY).w(w).h(h).clip_soft(0.0)
}

fn build_caption(raw_text: &str, key: RasterKey) -> CachedRender {
    let paragraphs = normalize_paragraphs(raw_text, key.uppercase);
    if paragraphs.is_empty() {
        return CachedRender::Empty;
    }

    let font_set = fonts();
    let fallback = &font_set.ibm_plex_sans;
    let joined = paragraphs.join("\n");
    let data;
    let system_font;
    let primary = match key.font {
        FontChoice::LilitaOne => &font_set.lilita_one,
        FontChoice::Bangers => &font_set.bangers,
        FontChoice::IbmPlexSans => fallback,
        FontChoice::System(name) => {
            data = caption_fonts::find(name).and_then(|f| f.load());
            let Some(font) = data.as_ref().and_then(|(bytes, index)| {
                FontRef::try_from_slice_and_index(bytes.as_ref(), *index).ok()
            }) else {
                return CachedRender::Fallback(build_fallback_plan(joined, key));
            };
            system_font = font;
            &system_font
        }
    };

    if !can_rasterize(&joined, primary, fallback) {
        return CachedRender::Fallback(build_fallback_plan(joined, key));
    }

    match rasterize_caption(&paragraphs, primary, fallback, key) {
        Some(bitmap) => CachedRender::Bitmap(bitmap),
        None => CachedRender::Fallback(build_fallback_plan(joined, key)),
    }
}

fn build_fallback_plan(display_text: String, key: RasterKey) -> FallbackPlan {
    let w = key.width_px as f32;
    let h = key.height_px as f32;
    let ref_scale = h / REF_HEIGHT;
    let safe_w = (w * SAFE_WIDTH_RATIO).max(1.0);
    let max_safe_h = (h * MAX_SAFE_HEIGHT_RATIO).max(1.0);

    let base_font_pt = (key.size as f32) * ref_scale;
    // Estimate each paragraph separately. A long token wraps at glyph
    // boundaries in Rune, including when there are no word separators.
    let mut fit_scale = 1.0_f32;
    let mut display_text = display_text;
    let mut estimated_h = 0.;
    for _ in 0..10 {
        let font_pt = base_font_pt * fit_scale;
        let stroke_pt = ((key.inner_px as f32) + (key.outer_px as f32)) * ref_scale * fit_scale;
        let avail_w = (safe_w - 2.0 * stroke_pt).max(safe_w * 0.4);
        let chars_per_line = (avail_w / (font_pt * 1.1).max(1.0)).floor().max(1.0);
        let est_lines: f32 = display_text
            .lines()
            .map(|line| {
                (line.chars().count() as f32 / chars_per_line)
                    .ceil()
                    .max(1.)
            })
            .sum();
        let est_h = est_lines * (font_pt * 1.22) + 2.0 * stroke_pt;
        estimated_h = est_h;
        if est_h <= max_safe_h {
            break;
        }
        if fit_scale <= 0.36 && display_text.contains('\n') {
            display_text = display_text.replace('\n', " ");
            continue;
        }
        fit_scale *= (max_safe_h / est_h).sqrt().clamp(0.35, 0.9);
    }

    FallbackPlan {
        display_text,
        font_pt: (base_font_pt * fit_scale).max(1.0),
        inner_pt: (key.inner_px as f32) * ref_scale * fit_scale,
        outer_pt: (key.outer_px as f32) * ref_scale * fit_scale,
        shadow_pt: (key.shadow_px as f32) * ref_scale * fit_scale,
        safe_w,
        estimated_h,
    }
}

fn build_fallback_overlay(
    w: f32,
    h: f32,
    bottom_margin: f32,
    key: RasterKey,
    plan: &FallbackPlan,
) -> El {
    let scale = ((h - bottom_margin) / plan.estimated_h.max(1.)).min(1.);
    let font_pt = plan.font_pt * scale;
    let mut ts = TextStyle::new(font_pt, key.font.fallback_weight()).lh(font_pt * 1.18);
    if let FontChoice::System(name) = key.font {
        ts = ts.family(rune::Family::Named(name));
    }
    if key.font.fallback_italic() {
        ts = ts.italic();
    }

    let fill_col = rgb_to_rune_color(key.fill, 1.0);
    let inner_col = rgb_to_rune_color(key.inner_color, 1.0);
    let outer_col = rgb_to_rune_color(key.outer_color, 1.0);
    let shadow_col = rgb_to_rune_color(key.shadow_color, SHADOW_ALPHA);

    let make_layer = || {
        text(plan.display_text.clone())
            .font(ts)
            .align(Align::Center)
            .wrap_anywhere()
            .w(plan.safe_w)
    };

    let apply_shadow = |layer: El| {
        if plan.shadow_pt > 0.0 {
            let blur = (plan.shadow_pt * scale * SHADOW_BLUR_FACTOR * 2.0).clamp(1.0, 32.0);
            layer.text_shadow(
                plan.shadow_pt * scale * SHADOW_DIR_X,
                plan.shadow_pt * scale * SHADOW_DIR_Y,
                blur,
                shadow_col,
            )
        } else {
            layer
        }
    };

    let caption = if plan.inner_pt > 0.0 && plan.outer_pt > 0.0 {
        let base = apply_shadow(
            make_layer()
                .color(outer_col)
                .text_stroke((plan.inner_pt + plan.outer_pt) * scale, outer_col),
        );
        let inner = make_layer()
            .absolute(0.0, 0.0)
            .color(inner_col)
            .text_stroke(plan.inner_pt * scale, inner_col);
        let fill = make_layer().absolute(0.0, 0.0).color(fill_col);
        el().key(FALLBACK_KEY)
            .w(plan.safe_w)
            .child(base)
            .child(inner)
            .child(fill)
    } else if plan.outer_pt > 0.0 {
        let layer = apply_shadow(
            make_layer()
                .color(fill_col)
                .text_stroke(plan.outer_pt * scale, outer_col),
        );
        el().key(FALLBACK_KEY).w(plan.safe_w).child(layer)
    } else if plan.inner_pt > 0.0 {
        let layer = apply_shadow(
            make_layer()
                .color(fill_col)
                .text_stroke(plan.inner_pt * scale, inner_col),
        );
        el().key(FALLBACK_KEY).w(plan.safe_w).child(layer)
    } else {
        let layer = apply_shadow(make_layer().color(fill_col));
        el().key(FALLBACK_KEY).w(plan.safe_w).child(layer)
    };

    col()
        .key(OVERLAY_KEY)
        .w(w)
        .h(h)
        .clip_soft(0.0)
        .justify_end()
        .items_center()
        .pb(bottom_margin)
        .child(caption)
}

fn parse_hex_rgb(raw: &str, fallback: [u8; 3]) -> [u8; 3] {
    let trimmed = raw.trim();
    let hex = trimmed.strip_prefix('#').unwrap_or(trimmed);
    let bytes = hex.as_bytes();
    let nibble = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    let pair = |i: usize| -> Option<u8> { Some((nibble(bytes[i])? << 4) | nibble(bytes[i + 1])?) };
    match bytes.len() {
        3 => match (nibble(bytes[0]), nibble(bytes[1]), nibble(bytes[2])) {
            (Some(r), Some(g), Some(b)) => [r * 17, g * 17, b * 17],
            _ => fallback,
        },
        6 | 8 => match (pair(0), pair(2), pair(4)) {
            (Some(r), Some(g), Some(b)) => [r, g, b],
            _ => fallback,
        },
        _ => fallback,
    }
}

fn rgb_to_rune_color([r, g, b]: [u8; 3], alpha: f32) -> Color {
    Color {
        r: rune::color::srgb_decode(r as f32 / 255.0),
        g: rune::color::srgb_decode(g as f32 / 255.0),
        b: rune::color::srgb_decode(b as f32 / 255.0),
        a: alpha.clamp(0.0, 1.0),
    }
}

fn rgb_to_linear([r, g, b]: [u8; 3]) -> [f32; 3] {
    [
        rune::color::srgb_decode(r as f32 / 255.0),
        rune::color::srgb_decode(g as f32 / 255.0),
        rune::color::srgb_decode(b as f32 / 255.0),
    ]
}

fn normalize_paragraphs(raw: &str, uppercase: bool) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for raw_line in raw.replace("\r\n", "\n").replace('\r', "\n").split('\n') {
        let mut collapsed = String::new();
        for word in raw_line.split_whitespace() {
            if !collapsed.is_empty() {
                collapsed.push(' ');
            }
            if uppercase {
                collapsed.push_str(&word.to_uppercase());
            } else {
                collapsed.push_str(word);
            }
        }
        if !collapsed.is_empty() {
            lines.push(collapsed);
        }
    }
    lines
}

fn needs_system_shaping(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x0300..=0x036F
            | 0x0590..=0x109F
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x200C..=0x200F
            | 0x202A..=0x202E
            | 0x2066..=0x2069
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
    )
}

fn can_rasterize(text_value: &str, primary: &FontRef<'_>, fallback: &FontRef<'_>) -> bool {
    for ch in text_value.chars() {
        if needs_system_shaping(ch) {
            return false;
        }
        if ch.is_whitespace() || ch.is_control() {
            continue;
        }
        if primary.glyph_id(ch) == GlyphId(0) && fallback.glyph_id(ch) == GlyphId(0) {
            return false;
        }
    }
    true
}

fn em_px_to_scale(font: &FontRef<'_>, em_px: f32) -> PxScale {
    let scale = match font.units_per_em() {
        Some(upem) if upem > 0.0 => em_px * (font.height_unscaled() / upem),
        _ => em_px,
    };
    PxScale::from(scale.max(1.0))
}

#[derive(Clone, Copy)]
struct ResolvedGlyph {
    use_primary: bool,
    id: GlyphId,
}

fn resolve_glyph(ch: char, primary: &FontRef<'_>, fallback: &FontRef<'_>) -> ResolvedGlyph {
    let mapped = if ch.is_whitespace() { ' ' } else { ch };
    let primary_id = primary.glyph_id(mapped);
    if primary_id != GlyphId(0) {
        ResolvedGlyph {
            use_primary: true,
            id: primary_id,
        }
    } else {
        let fallback_id = fallback.glyph_id(mapped);
        if fallback_id != GlyphId(0) {
            ResolvedGlyph {
                use_primary: false,
                id: fallback_id,
            }
        } else {
            ResolvedGlyph {
                use_primary: true,
                id: primary_id,
            }
        }
    }
}

fn measure_text_advance(
    s: &str,
    primary: &FontRef<'_>,
    fallback: &FontRef<'_>,
    font_px: f32,
) -> f32 {
    let p_scaled = primary.as_scaled(em_px_to_scale(primary, font_px));
    let f_scaled = fallback.as_scaled(em_px_to_scale(fallback, font_px));
    let mut pen_x = 0.0_f32;
    let mut prev: Option<ResolvedGlyph> = None;

    for ch in s.chars() {
        if ch.is_control() {
            continue;
        }
        let resolved = resolve_glyph(ch, primary, fallback);
        if let Some(last) = prev
            && last.use_primary == resolved.use_primary
        {
            pen_x += if resolved.use_primary {
                p_scaled.kern(last.id, resolved.id)
            } else {
                f_scaled.kern(last.id, resolved.id)
            };
        }
        let adv = if resolved.use_primary {
            p_scaled.h_advance(resolved.id)
        } else {
            f_scaled.h_advance(resolved.id)
        };
        pen_x += if adv > 0.0 {
            adv
        } else if ch.is_whitespace() {
            font_px * 0.3
        } else {
            0.0
        };
        prev = Some(resolved);
    }
    pen_x
}

fn count_greedy_lines(word_widths: &[f32], space_w: f32, max_w: f32) -> usize {
    if word_widths.is_empty() {
        return 0;
    }
    let mut lines = 1usize;
    let mut cur = word_widths[0];
    for &w in &word_widths[1..] {
        if cur + space_w + w <= max_w {
            cur += space_w + w;
        } else {
            lines += 1;
            cur = w;
        }
    }
    lines
}

fn wrap_words_greedy(words: &[&str], word_widths: &[f32], space_w: f32, max_w: f32) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    if words.is_empty() {
        return lines;
    }
    let mut cur_line = String::from(words[0]);
    let mut cur_w = word_widths[0];
    for (&word, &w) in words[1..].iter().zip(&word_widths[1..]) {
        if cur_w + space_w + w <= max_w {
            cur_line.push(' ');
            cur_line.push_str(word);
            cur_w += space_w + w;
        } else {
            lines.push(cur_line);
            cur_line = String::from(word);
            cur_w = w;
        }
    }
    lines.push(cur_line);
    lines
}

fn split_long_word(
    word: &str,
    primary: &FontRef<'_>,
    fallback: &FontRef<'_>,
    font_px: f32,
    max_w: f32,
) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    for ch in word.chars() {
        if cur.is_empty() {
            cur.push(ch);
            continue;
        }
        cur.push(ch);
        if measure_text_advance(&cur, primary, fallback, font_px) > max_w {
            cur.pop();
            parts.push(cur);
            cur = String::new();
            cur.push(ch);
        }
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    parts
}

fn wrap_paragraphs_balanced(
    paragraphs: &[String],
    primary: &FontRef<'_>,
    fallback: &FontRef<'_>,
    font_px: f32,
    max_w: f32,
    allow_char_break: bool,
) -> (Vec<String>, f32) {
    let space_w = measure_text_advance(" ", primary, fallback, font_px).max(font_px * 0.25);
    let mut out = Vec::new();
    let mut max_word_w = 0.0_f32;

    for para in paragraphs {
        let words: Vec<&str> = para.split_whitespace().collect();
        if words.is_empty() {
            continue;
        }
        let word_widths: Vec<f32> = words
            .iter()
            .map(|word| measure_text_advance(word, primary, fallback, font_px))
            .collect();
        let para_max_word = word_widths.iter().copied().fold(0.0_f32, f32::max);
        max_word_w = max_word_w.max(para_max_word);

        let min_lines = count_greedy_lines(&word_widths, space_w, max_w);
        let target_w = if (2..=4).contains(&min_lines) && para_max_word <= max_w {
            let mut lo = para_max_word;
            let mut hi = max_w;
            for _ in 0..8 {
                let mid = 0.5 * (lo + hi);
                if count_greedy_lines(&word_widths, space_w, mid) <= min_lines {
                    hi = mid;
                } else {
                    lo = mid;
                }
            }
            hi + 0.05
        } else {
            max_w
        };

        for line in wrap_words_greedy(&words, &word_widths, space_w, target_w) {
            if allow_char_break
                && !line.contains(' ')
                && measure_text_advance(&line, primary, fallback, font_px) > max_w
            {
                out.extend(split_long_word(&line, primary, fallback, font_px, max_w));
            } else {
                out.push(line);
            }
        }
    }

    (out, max_word_w)
}

fn line_step_for_metrics(primary: &FontRef<'_>, font_px: f32, inner_px: f32, outer_px: f32) -> f32 {
    let scaled = primary.as_scaled(em_px_to_scale(primary, font_px));
    let base = (scaled.ascent() - scaled.descent() + scaled.line_gap()).max(font_px * 1.12);
    let stroke_breathing = (inner_px + outer_px * 0.45).min(font_px * 0.35);
    base + stroke_breathing
}

struct FittedLayout {
    lines: Vec<String>,
    font_pt: f32,
    inner_pt: f32,
    outer_pt: f32,
    shadow_pt: f32,
}

fn fit_layout(
    paragraphs: &[String],
    primary: &FontRef<'_>,
    fallback: &FontRef<'_>,
    key: RasterKey,
) -> FittedLayout {
    let w = key.width_px as f32;
    let h = key.height_px as f32;
    let ref_scale = h / REF_HEIGHT;
    let safe_w = (w * SAFE_WIDTH_RATIO).max(1.0);
    let max_safe_h = (h * MAX_SAFE_HEIGHT_RATIO).max(1.0);

    let base_font_pt = (key.size as f32) * ref_scale;
    let base_inner_pt = (key.inner_px as f32) * ref_scale;
    let base_outer_pt = (key.outer_px as f32) * ref_scale;
    let base_shadow_pt = (key.shadow_px as f32) * ref_scale;

    let min_font_pt = (base_font_pt * 0.35).max(8.0).min(base_font_pt);
    let min_scale = (min_font_pt / base_font_pt.max(1.0)).clamp(0.1, 1.0);
    let mut fit_scale = 1.0_f32;

    for _ in 0..10 {
        let font_pt = base_font_pt * fit_scale;
        let inner_pt = base_inner_pt * fit_scale;
        let outer_pt = base_outer_pt * fit_scale;
        let stroke_pad = inner_pt + outer_pt;
        let max_line_w = (safe_w - 2.0 * stroke_pad).max(safe_w * 0.35);

        let (lines, max_word_w) =
            wrap_paragraphs_balanced(paragraphs, primary, fallback, font_pt, max_line_w, false);

        if max_word_w > max_line_w && fit_scale > min_scale + 1e-4 {
            let ratio = (max_line_w / max_word_w * 0.97).clamp(0.35, 0.94);
            fit_scale = (fit_scale * ratio).max(min_scale);
            continue;
        }

        let step = line_step_for_metrics(primary, font_pt, inner_pt, outer_pt);
        let block_h = (lines.len().max(1) as f32) * step + 2.0 * stroke_pad;
        let too_tall = block_h > max_safe_h;
        let too_many_lines = lines.len() > 4;

        if (too_tall || too_many_lines) && fit_scale > min_scale + 1e-4 {
            let h_ratio = if too_tall {
                (max_safe_h / block_h).sqrt().clamp(0.55, 0.92)
            } else {
                0.86
            };
            fit_scale = (fit_scale * h_ratio).max(min_scale);
            continue;
        }

        break;
    }

    let font_pt = base_font_pt * fit_scale;
    let inner_pt = base_inner_pt * fit_scale;
    let outer_pt = base_outer_pt * fit_scale;
    let max_line_w = (safe_w - 2.0 * (inner_pt + outer_pt)).max(safe_w * 0.35);
    // Check the actual line count after breaking long words. Excessive
    // manual breaks may not fit at the preferred minimum. Reflow those
    // breaks for preview only, then scale the entire layout if necessary.
    let (mut lines, _) =
        wrap_paragraphs_balanced(paragraphs, primary, fallback, font_pt, max_line_w, true);
    let step = line_step_for_metrics(primary, font_pt, inner_pt, outer_pt);
    let height = |count: usize| step * count as f32 + 2.0 * (inner_pt + outer_pt);
    if height(lines.len()) > max_safe_h && paragraphs.len() > 1 {
        lines = wrap_paragraphs_balanced(
            &[paragraphs.join(" ")],
            primary,
            fallback,
            font_pt,
            max_line_w,
            true,
        )
        .0;
    }
    let scale = (max_safe_h / height(lines.len()).max(1.)).min(1.);
    FittedLayout {
        lines,
        font_pt: font_pt * scale,
        inner_pt: inner_pt * scale,
        outer_pt: outer_pt * scale,
        shadow_pt: base_shadow_pt * fit_scale * scale,
    }
}

struct OutlinedScene {
    glyphs: Vec<OutlinedGlyph>,
    ink_min_x: f32,
    ink_max_x: f32,
    ink_min_y: f32,
    ink_max_y: f32,
}

fn outline_lines(
    lines: &[String],
    primary: &FontRef<'_>,
    fallback: &FontRef<'_>,
    font_px: f32,
    inner_px: f32,
    outer_px: f32,
) -> Option<OutlinedScene> {
    let p_scale = em_px_to_scale(primary, font_px);
    let f_scale = em_px_to_scale(fallback, font_px);
    let p_scaled = primary.as_scaled(p_scale);
    let f_scaled = fallback.as_scaled(f_scale);
    let line_step = line_step_for_metrics(primary, font_px, inner_px, outer_px);

    let mut all_glyphs: Vec<OutlinedGlyph> = Vec::new();
    let mut ink_min_x = f32::INFINITY;
    let mut ink_max_x = f32::NEG_INFINITY;
    let mut ink_min_y = f32::INFINITY;
    let mut ink_max_y = f32::NEG_INFINITY;

    for (line_idx, line) in lines.iter().enumerate() {
        let baseline_y = (line_idx as f32) * line_step;
        let mut pen_x = 0.0_f32;
        let mut prev: Option<ResolvedGlyph> = None;
        let mut placed: Vec<(ResolvedGlyph, f32)> = Vec::with_capacity(line.len());

        for ch in line.chars() {
            if ch.is_control() {
                continue;
            }
            let resolved = resolve_glyph(ch, primary, fallback);
            if let Some(last) = prev
                && last.use_primary == resolved.use_primary
            {
                pen_x += if resolved.use_primary {
                    p_scaled.kern(last.id, resolved.id)
                } else {
                    f_scaled.kern(last.id, resolved.id)
                };
            }
            if !ch.is_whitespace() {
                placed.push((resolved, pen_x));
            }
            let adv = if resolved.use_primary {
                p_scaled.h_advance(resolved.id)
            } else {
                f_scaled.h_advance(resolved.id)
            };
            pen_x += if adv > 0.0 {
                adv
            } else if ch.is_whitespace() {
                font_px * 0.3
            } else {
                0.0
            };
            prev = Some(resolved);
        }

        // First pass finds visual horizontal bounds so italic overhangs stay dead-center.
        let mut line_min_x = f32::INFINITY;
        let mut line_max_x = f32::NEG_INFINITY;
        for &(resolved, x) in &placed {
            let (font, scale) = if resolved.use_primary {
                (primary, p_scale)
            } else {
                (fallback, f_scale)
            };
            let g = resolved
                .id
                .with_scale_and_position(scale, point(x, baseline_y));
            if let Some(outlined) = font.outline_glyph(g) {
                let bounds = outlined.px_bounds();
                line_min_x = line_min_x.min(bounds.min.x);
                line_max_x = line_max_x.max(bounds.max.x);
            }
        }

        let center_shift = if line_min_x.is_finite() && line_max_x.is_finite() {
            -0.5 * (line_min_x + line_max_x)
        } else {
            -0.5 * pen_x
        };

        for &(resolved, x) in &placed {
            let (font, scale) = if resolved.use_primary {
                (primary, p_scale)
            } else {
                (fallback, f_scale)
            };
            let g = resolved
                .id
                .with_scale_and_position(scale, point(x + center_shift, baseline_y));
            if let Some(outlined) = font.outline_glyph(g) {
                let bounds = outlined.px_bounds();
                ink_min_x = ink_min_x.min(bounds.min.x);
                ink_max_x = ink_max_x.max(bounds.max.x);
                ink_min_y = ink_min_y.min(bounds.min.y);
                ink_max_y = ink_max_y.max(bounds.max.y);
                all_glyphs.push(outlined);
            }
        }
    }

    if all_glyphs.is_empty() || !ink_min_x.is_finite() || !ink_min_y.is_finite() {
        return None;
    }

    Some(OutlinedScene {
        glyphs: all_glyphs,
        ink_min_x,
        ink_max_x,
        ink_min_y,
        ink_max_y,
    })
}

struct BitmapMetrics {
    bmp_w: u32,
    bmp_h: u32,
    shift_x: i32,
    shift_y: i32,
    inner_r: f32,
    outer_r: f32,
    shadow_dx: f32,
    shadow_dy: f32,
    blur_radii: [usize; 3],
}

fn compute_bitmap_metrics(
    scene: &OutlinedScene,
    layout: &FittedLayout,
    raster_scale: f32,
) -> BitmapMetrics {
    let inner_r = layout.inner_pt * raster_scale;
    let outer_r = layout.outer_pt * raster_scale;
    let total_stroke_r = inner_r + outer_r;
    let shadow_r = layout.shadow_pt * raster_scale;

    let (shadow_dx, shadow_dy, blur_radii) = if shadow_r > 0.0 {
        let sigma = (shadow_r * SHADOW_BLUR_FACTOR).clamp(0.8, 24.0);
        (
            shadow_r * SHADOW_DIR_X,
            shadow_r * SHADOW_DIR_Y,
            box_blur_radii_for_sigma(sigma),
        )
    } else {
        (0.0, 0.0, [0, 0, 0])
    };

    let blur_pad = (blur_radii[0] + blur_radii[1] + blur_radii[2]) as f32;
    let aa_pad = 2.0_f32;
    let pad_left = total_stroke_r + aa_pad + (-shadow_dx).max(0.0) + blur_pad;
    let pad_right = total_stroke_r + aa_pad + shadow_dx.max(0.0) + blur_pad;
    let pad_top = total_stroke_r + aa_pad + (-shadow_dy).max(0.0) + blur_pad;
    let pad_bottom = total_stroke_r + aa_pad + shadow_dy.max(0.0) + blur_pad;

    let shift_x = (pad_left - scene.ink_min_x).ceil() as i32;
    let shift_y = (pad_top - scene.ink_min_y).ceil() as i32;
    let bmp_w = ((scene.ink_max_x + shift_x as f32 + pad_right).ceil() as u32).max(1);
    let bmp_h = ((scene.ink_max_y + shift_y as f32 + pad_bottom).ceil() as u32).max(1);

    BitmapMetrics {
        bmp_w,
        bmp_h,
        shift_x,
        shift_y,
        inner_r,
        outer_r,
        shadow_dx,
        shadow_dy,
        blur_radii,
    }
}

fn rasterize_caption(
    paragraphs: &[String],
    primary: &FontRef<'_>,
    fallback: &FontRef<'_>,
    key: RasterKey,
) -> Option<RenderedBitmap> {
    let layout = fit_layout(paragraphs, primary, fallback, key);
    let mut raster_scale = TARGET_RASTER_SCALE;

    let mut scene = outline_lines(
        &layout.lines,
        primary,
        fallback,
        layout.font_pt * raster_scale,
        layout.inner_pt * raster_scale,
        layout.outer_pt * raster_scale,
    )?;
    let mut metrics = compute_bitmap_metrics(&scene, &layout, raster_scale);

    // Clamp raster density if extreme frame dimensions would exceed our memory cap.
    let pixels_count = (metrics.bmp_w as u64) * (metrics.bmp_h as u64);
    if metrics.bmp_w > MAX_BITMAP_DIM
        || metrics.bmp_h > MAX_BITMAP_DIM
        || pixels_count > MAX_BITMAP_PIXELS
    {
        let scale_w = MAX_BITMAP_DIM as f32 / metrics.bmp_w as f32;
        let scale_h = MAX_BITMAP_DIM as f32 / metrics.bmp_h as f32;
        let scale_area = (MAX_BITMAP_PIXELS as f64 / pixels_count as f64).sqrt() as f32;
        let shrink = scale_w.min(scale_h).min(scale_area) * 0.96;
        raster_scale = (raster_scale * shrink).max(0.25);

        scene = outline_lines(
            &layout.lines,
            primary,
            fallback,
            layout.font_pt * raster_scale,
            layout.inner_pt * raster_scale,
            layout.outer_pt * raster_scale,
        )?;
        metrics = compute_bitmap_metrics(&scene, &layout, raster_scale);
    }

    let w = metrics.bmp_w as usize;
    let h = metrics.bmp_h as usize;
    let len = w.checked_mul(h)?;
    // Oversized layouts may still exceed the budget at minimum density.
    if metrics.bmp_w > MAX_BITMAP_DIM
        || metrics.bmp_h > MAX_BITMAP_DIM
        || len as u64 > MAX_BITMAP_PIXELS
    {
        return None;
    }

    let mut fill_alpha = vec![0.0_f32; len];
    for outlined in &scene.glyphs {
        let bounds = outlined.px_bounds();
        let base_x = bounds.min.x as i32 + metrics.shift_x;
        let base_y = bounds.min.y as i32 + metrics.shift_y;
        outlined.draw(|gx, gy, cov| {
            let x = base_x + gx as i32;
            let y = base_y + gy as i32;
            if x >= 0 && y >= 0 && (x as usize) < w && (y as usize) < h {
                let c = cov.clamp(0.0, 1.0);
                if c > 0.0 {
                    let idx = (y as usize) * w + (x as usize);
                    let dst = fill_alpha[idx];
                    fill_alpha[idx] = (dst + c * (1.0 - dst)).min(1.0);
                }
            }
        });
    }

    let has_inner = metrics.inner_r > 0.0;
    let has_outer = metrics.outer_r > 0.0;
    let has_shadow = layout.shadow_pt > 0.0;
    let outer_total_r = metrics.inner_r + metrics.outer_r;

    let dist = if has_inner || has_outer {
        Some(compute_subpixel_edt(&fill_alpha, w, h))
    } else {
        None
    };

    let shadow_alpha = if has_shadow {
        let mut silhouette = vec![0.0_f32; len];
        if let Some(d) = &dist {
            let r_sil = if has_outer {
                outer_total_r
            } else {
                metrics.inner_r
            };
            for (slot, (&di, &fa)) in silhouette.iter_mut().zip(d.iter().zip(&fill_alpha)) {
                let cov = (r_sil + 0.5 - di).clamp(0.0, 1.0);
                *slot = cov.max(fa);
            }
        } else {
            silhouette.copy_from_slice(&fill_alpha);
        }

        let mut shifted =
            shift_mask_bilinear(&silhouette, w, h, metrics.shadow_dx, metrics.shadow_dy);
        box_blur_3pass(&mut shifted, w, h, metrics.blur_radii);
        Some(shifted)
    } else {
        None
    };

    let fill_lin = rgb_to_linear(key.fill);
    let inner_lin = rgb_to_linear(key.inner_color);
    let outer_lin = rgb_to_linear(key.outer_color);
    let shadow_lin = rgb_to_linear(key.shadow_color);

    let byte_len = len.checked_mul(4)?;
    let mut rgba = vec![0u8; byte_len];

    for i in 0..len {
        let fa = fill_alpha[i];
        let mut inner_cov = 0.0_f32;
        let mut outer_cov = 0.0_f32;

        if let Some(d) = &dist {
            let di = d[i];
            if has_inner {
                inner_cov = (metrics.inner_r + 0.5 - di).clamp(0.0, 1.0).max(fa);
            }
            if has_outer {
                let base_cov = if has_inner { inner_cov } else { fa };
                outer_cov = (outer_total_r + 0.5 - di).clamp(0.0, 1.0).max(base_cov);
            }
        }

        let sa = shadow_alpha
            .as_ref()
            .map_or(0.0, |buf| (buf[i] * SHADOW_ALPHA).clamp(0.0, 1.0));

        if fa <= 1e-5 && inner_cov <= 1e-5 && outer_cov <= 1e-5 && sa <= 1e-5 {
            continue;
        }

        // Composite bottom-to-top in premultiplied linear sRGB:
        // shadow -> outer stroke -> inner stroke -> fill.
        let mut acc = [0.0_f32; 4];
        if sa > 0.0 {
            acc = premul_over(shadow_lin, sa, acc);
        }
        if outer_cov > 0.0 {
            acc = premul_over(outer_lin, outer_cov, acc);
        }
        if inner_cov > 0.0 {
            acc = premul_over(inner_lin, inner_cov, acc);
        }
        if fa > 0.0 {
            acc = premul_over(fill_lin, fa, acc);
        }

        let a = acc[3].clamp(0.0, 1.0);
        if a > 1e-5 {
            let inv_a = 1.0 / a;
            let o = i * 4;
            rgba[o] = linear_to_srgb_u8(acc[0] * inv_a);
            rgba[o + 1] = linear_to_srgb_u8(acc[1] * inv_a);
            rgba[o + 2] = linear_to_srgb_u8(acc[2] * inv_a);
            rgba[o + 3] = (a * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
        }
    }

    let bytes = rgba.len();
    let pixels = Pixels::from_rgba(metrics.bmp_w, metrics.bmp_h, rgba);
    let logical_w = metrics.bmp_w as f32 / raster_scale;
    let logical_h = metrics.bmp_h as f32 / raster_scale;
    let origin_x = metrics.shift_x as f32 / raster_scale;
    let bottom_anchor_y = (scene.ink_max_y + metrics.shift_y as f32 + outer_total_r) / raster_scale;

    Some(RenderedBitmap {
        pixels,
        logical_w,
        logical_h,
        origin_x,
        bottom_anchor_y,
        bytes,
    })
}

#[inline]
fn premul_over(rgb: [f32; 3], alpha: f32, dst: [f32; 4]) -> [f32; 4] {
    let inv = 1.0 - alpha;
    [
        rgb[0] * alpha + dst[0] * inv,
        rgb[1] * alpha + dst[1] * inv,
        rgb[2] * alpha + dst[2] * inv,
        alpha + dst[3] * inv,
    ]
}

#[inline]
fn linear_to_srgb_u8(linear: f32) -> u8 {
    let encoded = rune::color::srgb_encode(linear.clamp(0.0, 1.0));
    (encoded * 255.0 + 0.5).clamp(0.0, 255.0) as u8
}

/// Computes an exact 2D Euclidean distance field from an antialiased coverage
/// mask using separable Felzenszwalb-Huttenlocher 1D transforms plus a
/// continuous subpixel boundary offset from the winning seed pixel.
fn compute_subpixel_edt(alpha: &[f32], w: usize, h: usize) -> Vec<f32> {
    const INF: f32 = 1e20;
    let len = w * h;
    if len == 0 {
        return Vec::new();
    }

    let mut seed_threshold = 0.5_f32;
    let has_half_seed = alpha.iter().any(|&a| a >= seed_threshold);
    if !has_half_seed {
        seed_threshold = 0.1;
        if !alpha.iter().any(|&a| a >= seed_threshold) {
            return vec![INF; len];
        }
    }

    let max_dim = w.max(h);
    let mut f = vec![0.0_f32; max_dim];
    let mut v = vec![0usize; max_dim];
    let mut z = vec![0.0_f32; max_dim + 1];
    let mut out_d = vec![0.0_f32; max_dim];
    let mut out_arg = vec![0usize; max_dim];

    // Pass 1: horizontal squared distance and nearest x seed per row.
    let mut row_d = vec![INF; len];
    let mut row_arg_x = vec![0u32; len];
    for y in 0..h {
        let row_off = y * w;
        for (slot, &a) in f[..w].iter_mut().zip(&alpha[row_off..row_off + w]) {
            *slot = if a >= seed_threshold { 0.0 } else { INF };
        }
        edt_1d(
            &f[..w],
            &mut v[..w],
            &mut z[..=w],
            &mut out_d[..w],
            &mut out_arg[..w],
            INF,
        );
        row_d[row_off..row_off + w].copy_from_slice(&out_d[..w]);
        for (dst_arg, &src_arg) in row_arg_x[row_off..row_off + w]
            .iter_mut()
            .zip(&out_arg[..w])
        {
            *dst_arg = src_arg as u32;
        }
    }

    // Pass 2: vertical squared distance and exact nearest 2D seed (sx, sy).
    let mut dist = vec![INF; len];
    for x in 0..w {
        for (y, slot) in f[..h].iter_mut().enumerate() {
            *slot = row_d[y * w + x];
        }
        edt_1d(
            &f[..h],
            &mut v[..h],
            &mut z[..=h],
            &mut out_d[..h],
            &mut out_arg[..h],
            INF,
        );
        for y in 0..h {
            let d_sq = out_d[y];
            if d_sq >= INF {
                continue;
            }
            let idx = y * w + x;
            let sy = out_arg[y];
            let sx = row_arg_x[sy * w + x] as usize;
            let a_s = alpha[sy * w + sx];

            if d_sq <= 0.0 {
                dist[idx] = seed_threshold - alpha[idx];
            } else {
                let d = d_sq.sqrt();
                let offset = if a_s < 1.0 {
                    a_s - seed_threshold
                } else {
                    let ux = (x as f32 - sx as f32) / d;
                    let uy = (y as f32 - sy as f32) / d;
                    let a_out =
                        sample_bilinear(alpha, w, h, sx as f32 + ux, sy as f32 + uy).min(0.5);
                    0.5 + a_out
                };
                dist[idx] = d - offset;
            }
        }
    }

    dist
}

fn edt_1d(
    f: &[f32],
    v: &mut [usize],
    z: &mut [f32],
    out_d: &mut [f32],
    out_arg: &mut [usize],
    inf: f32,
) {
    let n = f.len();
    let mut len = 0usize;

    for q in 0..n {
        let fq = f[q];
        if fq >= inf {
            continue;
        }
        let qf = q as f32;
        let q2 = qf * qf;
        if len == 0 {
            v[0] = q;
            z[0] = f32::NEG_INFINITY;
            z[1] = f32::INFINITY;
            len = 1;
            continue;
        }
        loop {
            let vk = v[len - 1];
            let vkf = vk as f32;
            let s = ((fq + q2) - (f[vk] + vkf * vkf)) / (2.0 * (qf - vkf));
            if s <= z[len - 1] {
                len -= 1;
                if len == 0 {
                    v[0] = q;
                    z[0] = f32::NEG_INFINITY;
                    z[1] = f32::INFINITY;
                    len = 1;
                    break;
                }
            } else {
                v[len] = q;
                z[len] = s;
                z[len + 1] = f32::INFINITY;
                len += 1;
                break;
            }
        }
    }

    if len == 0 {
        out_d[..n].fill(inf);
        out_arg[..n].fill(0);
        return;
    }

    let mut k = 0usize;
    for p in 0..n {
        let pf = p as f32;
        while z[k + 1] < pf {
            k += 1;
        }
        let vk = v[k];
        let diff = pf - vk as f32;
        out_d[p] = diff * diff + f[vk];
        out_arg[p] = vk;
    }
}

#[inline]
fn sample_bilinear(buf: &[f32], w: usize, h: usize, x: f32, y: f32) -> f32 {
    let x0 = x.floor() as isize;
    let y0 = y.floor() as isize;
    let fx = x - x0 as f32;
    let fy = y - y0 as f32;

    let at = |ix: isize, iy: isize| -> f32 {
        if ix >= 0 && iy >= 0 && (ix as usize) < w && (iy as usize) < h {
            buf[(iy as usize) * w + (ix as usize)]
        } else {
            0.0
        }
    };

    let v00 = at(x0, y0);
    let v10 = at(x0 + 1, y0);
    let v01 = at(x0, y0 + 1);
    let v11 = at(x0 + 1, y0 + 1);
    let top = v00 + (v10 - v00) * fx;
    let bot = v01 + (v11 - v01) * fx;
    top + (bot - top) * fy
}

fn shift_mask_bilinear(src: &[f32], w: usize, h: usize, dx: f32, dy: f32) -> Vec<f32> {
    let mut dst = vec![0.0_f32; w * h];
    for y in 0..h {
        let sy = y as f32 - dy;
        let row_off = y * w;
        for x in 0..w {
            let sx = x as f32 - dx;
            dst[row_off + x] = sample_bilinear(src, w, h, sx, sy);
        }
    }
    dst
}

fn box_blur_radii_for_sigma(sigma: f32) -> [usize; 3] {
    if !sigma.is_finite() || sigma <= 0.25 {
        return [0, 0, 0];
    }
    let w_ideal = (4.0 * sigma * sigma + 1.0).sqrt();
    let mut wl = w_ideal.floor() as usize;
    if wl.is_multiple_of(2) {
        wl = wl.saturating_sub(1);
    }
    let wl = wl.max(1);
    let wu = wl + 2;
    let wlf = wl as f32;
    let num = 12.0 * sigma * sigma - (3.0 * wlf * wlf + 12.0 * wlf + 9.0);
    let den = -4.0 * wlf - 4.0;
    let m = (num / den).round().clamp(0.0, 3.0) as usize;
    let mut radii = [0usize; 3];
    for (i, slot) in radii.iter_mut().enumerate() {
        let width = if i < m { wl } else { wu };
        *slot = (width - 1) / 2;
    }
    radii
}

fn box_blur_3pass(buf: &mut [f32], w: usize, h: usize, radii: [usize; 3]) {
    if w == 0 || h == 0 || radii == [0, 0, 0] {
        return;
    }
    let mut scratch = vec![0.0_f32; w * h];
    for radius in radii {
        if radius == 0 {
            continue;
        }
        box_blur_horizontal(buf, &mut scratch, w, h, radius);
        box_blur_vertical(&scratch, buf, w, h, radius);
    }
}

fn box_blur_horizontal(src: &[f32], dst: &mut [f32], w: usize, h: usize, radius: usize) {
    let inv = 1.0 / (2 * radius + 1) as f64;
    let r = radius as isize;
    let wi = w as isize;

    for y in 0..h {
        let row_s = &src[y * w..(y + 1) * w];
        let row_d = &mut dst[y * w..(y + 1) * w];
        let mut sum = 0.0_f64;
        let init_end = (radius + 1).min(w);
        for &v in &row_s[..init_end] {
            sum += v as f64;
        }
        for x in 0..wi {
            row_d[x as usize] = (sum * inv).max(0.0) as f32;
            let add = x + r + 1;
            if add < wi {
                sum += row_s[add as usize] as f64;
            }
            let rem = x - r;
            if rem >= 0 {
                sum -= row_s[rem as usize] as f64;
            }
        }
    }
}

fn box_blur_vertical(src: &[f32], dst: &mut [f32], w: usize, h: usize, radius: usize) {
    let inv = 1.0 / (2 * radius + 1) as f64;
    let r = radius as isize;
    let hi = h as isize;

    for x in 0..w {
        let mut sum = 0.0_f64;
        let init_end = (radius + 1).min(h);
        for y in 0..init_end {
            sum += src[y * w + x] as f64;
        }
        for y in 0..hi {
            dst[(y as usize) * w + x] = (sum * inv).max(0.0) as f32;
            let add = y + r + 1;
            if add < hi {
                sum += src[(add as usize) * w + x] as f64;
            }
            let rem = y - r;
            if rem >= 0 {
                sum -= src[(rem as usize) * w + x] as f64;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blue_rounded_style() -> SubtitleStyle {
        SubtitleStyle {
            font: "Lilita One".into(),
            size: 96,
            fill: "#2B9BFF".into(),
            inner_color: "#000000".into(),
            outer_color: "#FFFFFF".into(),
            shadow_color: "#000000".into(),
            inner_px: 12,
            outer_px: 0,
            shadow_px: 14,
            bottom: 10,
            uppercase: true,
        }
    }

    fn comic_double_stroke_style() -> SubtitleStyle {
        SubtitleStyle {
            font: "Bangers".into(),
            size: 108,
            fill: "#FFE600".into(),
            inner_color: "#000000".into(),
            outer_color: "#FFFFFF".into(),
            shadow_color: "#080808".into(),
            inner_px: 5,
            outer_px: 14,
            shadow_px: 16,
            bottom: 12,
            uppercase: false,
        }
    }

    fn key_for(style: &SubtitleStyle, width: u32, height: u32) -> RasterKey {
        RasterKey {
            font: FontChoice::from_name(&style.font),
            size: style.size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE),
            fill: parse_hex_rgb(&style.fill, DEFAULT_FILL_RGB),
            inner_color: parse_hex_rgb(&style.inner_color, DEFAULT_INNER_RGB),
            outer_color: parse_hex_rgb(&style.outer_color, DEFAULT_OUTER_RGB),
            shadow_color: parse_hex_rgb(&style.shadow_color, DEFAULT_SHADOW_RGB),
            inner_px: style.inner_px.min(MAX_STROKE_PX),
            outer_px: style.outer_px.min(MAX_STROKE_PX),
            shadow_px: style.shadow_px.min(MAX_SHADOW_PX),
            uppercase: style.uppercase,
            width_px: width,
            height_px: height,
        }
    }

    fn rect_for(
        rt: &rune::Runtime<(String, SubtitleStyle, f32, f32)>,
        key: &str,
    ) -> Option<[f32; 4]> {
        rt.elements()
            .into_iter()
            .find(|el| el.key.as_deref() == Some(key))
            .map(|el| el.rect)
    }

    #[test]
    fn hex_color_parsing_accepts_standard_shorthand_and_falls_back() {
        assert_eq!(parse_hex_rgb("#2B9BFF", [1, 2, 3]), [0x2B, 0x9B, 0xFF]);
        assert_eq!(parse_hex_rgb("ffe600", [1, 2, 3]), [0xFF, 0xE6, 0x00]);
        assert_eq!(parse_hex_rgb(" #0f8 ", [1, 2, 3]), [0x00, 0xFF, 0x88]);
        assert_eq!(parse_hex_rgb("#112233cc", [1, 2, 3]), [0x11, 0x22, 0x33]);
        assert_eq!(parse_hex_rgb("not-a-color", [9, 8, 7]), [9, 8, 7]);
    }

    #[test]
    fn font_selection_maps_exact_names_and_defaults_safely() {
        assert_eq!(FontChoice::from_name("Lilita One"), FontChoice::LilitaOne);
        assert_eq!(FontChoice::from_name("Bangers"), FontChoice::Bangers);
        assert_eq!(FontChoice::from_name("lilita one"), FontChoice::LilitaOne);
        assert_eq!(
            FontChoice::from_name("IBM Plex Sans"),
            FontChoice::IbmPlexSans
        );
        assert_eq!(
            FontChoice::from_name("Unknown Font"),
            FontChoice::IbmPlexSans
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn installed_family_changes_the_caption_bitmap() {
        let render = |font: &str| {
            let mut style = blue_rounded_style();
            style.font = font.into();
            let key = key_for(&style, 960, 540);
            let CachedRender::Bitmap(bitmap) = build_caption("Wide Wi", key) else {
                panic!("Expected bitmap for {font}");
            };
            bitmap
                .pixels
                .with_rgba(|_, _, pixels| pixels.to_vec())
                .unwrap()
        };
        assert_ne!(render("Menlo"), render("IBM Plex Sans"));
    }

    #[test]
    fn blue_rounded_reference_renders_fill_stroke_and_soft_shadow() {
        let style = blue_rounded_style();
        let key = key_for(&style, 960, 540);
        let CachedRender::Bitmap(bitmap) = build_caption("no way!", key) else {
            panic!("expected rasterized bitmap for Latin Lilita One caption");
        };

        let (has_blue_fill, has_black_stroke, has_soft_shadow) = bitmap
            .pixels
            .with_rgba(|w, h, rgba| {
                assert!(w > 20 && h > 20);
                let mut blue = false;
                let mut black = false;
                let mut soft = false;
                for px in rgba.as_chunks::<4>().0 {
                    let (r, g, b, a) = (px[0], px[1], px[2], px[3]);
                    if a == 255 && b > 220 && g > 130 && r < 70 {
                        blue = true;
                    }
                    if a == 255 && r < 10 && g < 10 && b < 10 {
                        black = true;
                    }
                    if (20..200).contains(&a) && r < 15 && g < 15 && b < 15 {
                        soft = true;
                    }
                }
                (blue, black, soft)
            })
            .expect("bitmap pixels must expose RGBA data");

        assert!(has_blue_fill, "expected vivid blue glyph fill pixels");
        assert!(
            has_black_stroke,
            "expected opaque black round outline pixels"
        );
        assert!(
            has_soft_shadow,
            "expected softened translucent shadow pixels"
        );
    }

    #[test]
    fn comic_italic_reference_renders_independent_double_stroke_and_shadow() {
        let style = comic_double_stroke_style();
        let key = key_for(&style, 960, 540);
        let CachedRender::Bitmap(bitmap) = build_caption("BOOM!", key) else {
            panic!("expected rasterized bitmap for Latin Bangers caption");
        };

        let (has_yellow, has_black, has_white, has_soft_shadow) = bitmap
            .pixels
            .with_rgba(|_, _, rgba| {
                let mut yellow = false;
                let mut black = false;
                let mut white = false;
                let mut soft = false;
                for px in rgba.as_chunks::<4>().0 {
                    let (r, g, b, a) = (px[0], px[1], px[2], px[3]);
                    if a == 255 && r > 230 && g > 200 && b < 30 {
                        yellow = true;
                    }
                    if a == 255 && r < 12 && g < 12 && b < 12 {
                        black = true;
                    }
                    if a == 255 && r > 240 && g > 240 && b > 240 {
                        white = true;
                    }
                    if (15..190).contains(&a) && r < 25 && g < 25 && b < 25 {
                        soft = true;
                    }
                }
                (yellow, black, white, soft)
            })
            .expect("bitmap pixels must expose RGBA data");

        assert!(has_yellow, "expected vivid yellow fill");
        assert!(has_black, "expected black inner stroke");
        assert!(has_white, "expected thick white outer stroke");
        assert!(has_soft_shadow, "expected soft dark drop shadow");

        // Disabling outer stroke and shadow removes white outer ring and translucent dark shadow.
        let mut no_outer = comic_double_stroke_style();
        no_outer.outer_px = 0;
        no_outer.shadow_px = 0;
        let CachedRender::Bitmap(inner_only) = build_caption("BOOM!", key_for(&no_outer, 960, 540))
        else {
            panic!("expected bitmap without outer stroke");
        };
        let has_white_when_disabled = inner_only
            .pixels
            .with_rgba(|_, _, rgba| {
                rgba.as_chunks::<4>()
                    .0
                    .iter()
                    .any(|px| px[3] > 180 && px[0] > 240 && px[1] > 240 && px[2] > 240)
            })
            .unwrap_or(false);
        assert!(
            !has_white_when_disabled,
            "outer stroke must disappear when outer_px is 0"
        );
    }

    #[test]
    fn wrapping_and_autofit_keep_long_text_inside_safe_width() {
        let mut style = blue_rounded_style();
        style.size = 160;
        let key = key_for(&style, 360, 640);
        let CachedRender::Bitmap(bitmap) = build_caption(
            "This is a much longer subtitle sentence that should wrap cleanly inside a vertical frame",
            key,
        ) else {
            panic!("expected rasterized bitmap");
        };
        assert!(
            bitmap.logical_w <= 360.0 * 0.98,
            "wrapped caption width {} should fit within narrow 360pt frame",
            bitmap.logical_w
        );

        let CachedRender::Bitmap(unbroken) =
            build_caption("SUPERLONGUNBROKENWORDWITHOUTSPACES1234567890", key)
        else {
            panic!("expected rasterized bitmap for unbroken token");
        };
        assert!(
            unbroken.logical_w <= 360.0 * 0.98,
            "unbroken word width {} should shrink and break within 360pt frame",
            unbroken.logical_w
        );
    }

    #[test]
    fn high_bottom_margins_fit_the_same_cached_bitmap() {
        let mut style = comic_double_stroke_style();
        style.font = "IBM Plex Sans".into();
        style.size = 180;
        style.bottom = 75;
        let mut rt = rune::Runtime::new(
            ("A\nA\nA\nA".to_string(), style, 960.0_f32, 540.0_f32),
            |(caption, st, w, h), _| view(caption, st, *w, *h),
            (960., 540.),
            rune::Env::new(true, 1.),
        );
        rt.frame(0.);
        let first = rect_for(&rt, BITMAP_KEY).unwrap();
        rt.state.1.bottom = 80;
        rt.invalidate();
        rt.frame(0.);
        let second = rect_for(&rt, BITMAP_KEY).unwrap();
        assert!(first[1] >= 0. && second[1] >= 0.);
        assert!(
            (second[3] / first[3] - 0.8).abs() < 0.02,
            "{first:?} {second:?}"
        );
    }

    #[test]
    fn bottom_percentage_and_horizontal_centering_position_overlay() {
        let mut style = comic_double_stroke_style();
        style.bottom = 10;

        let mut rt = rune::Runtime::new(
            ("HELLO WORLD".to_string(), style, 640.0_f32, 360.0_f32),
            |(caption, st, w, h), _| view(caption, st, *w, *h),
            (640.0, 360.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);

        let overlay = rect_for(&rt, OVERLAY_KEY).expect("overlay element must mount");
        assert!((overlay[2] - 640.0).abs() < 0.5);
        assert!((overlay[3] - 360.0).abs() < 0.5);

        let low_rect = rect_for(&rt, BITMAP_KEY).expect("bitmap element must mount");
        let low_center_x = low_rect[0] + low_rect[2] * 0.5;
        assert!(
            (low_center_x - 320.0).abs() < 12.0,
            "caption should stay horizontally centered around 320pt (got {low_center_x})"
        );

        rt.state.1.bottom = 50;
        rt.invalidate();
        rt.frame(0.0);
        let mid_rect = rect_for(&rt, BITMAP_KEY).expect("bitmap element must stay mounted");
        let delta_y = low_rect[1] - mid_rect[1];
        let expected_delta = 360.0 * 0.40;
        assert!(
            (delta_y - expected_delta).abs() < 1.0,
            "moving bottom from 10% to 50% should raise caption by {expected_delta}pt (got {delta_y}pt)"
        );
    }

    #[test]
    fn empty_text_and_zero_dimensions_return_transparent_overlay_without_caption() {
        let mut rt = rune::Runtime::new(
            (
                "   \n\t ".to_string(),
                blue_rounded_style(),
                640.0_f32,
                360.0_f32,
            ),
            |(caption, st, w, h), _| view(caption, st, *w, *h),
            (640.0, 360.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        assert!(rect_for(&rt, OVERLAY_KEY).is_some());
        assert!(rect_for(&rt, BITMAP_KEY).is_none());
        assert!(rect_for(&rt, FALLBACK_KEY).is_none());

        let mut rt_zero = rune::Runtime::new(
            ("Hello".to_string(), blue_rounded_style(), 0.0_f32, 0.0_f32),
            |(caption, st, w, h), _| view(caption, st, *w, *h),
            (640.0, 360.0),
            rune::Env::new(true, 1.0),
        );
        rt_zero.frame(0.0);
        assert!(rect_for(&rt_zero, OVERLAY_KEY).is_some());
        assert!(rect_for(&rt_zero, BITMAP_KEY).is_none());
    }

    #[test]
    fn two_hundred_lines_fit_the_frame_without_losing_words() {
        let key = key_for(&comic_double_stroke_style(), 640, 360);
        let paragraphs = vec!["WORD".to_owned(); 200];
        let layout = fit_layout(&paragraphs, &fonts().bangers, &fonts().ibm_plex_sans, key);
        let step = line_step_for_metrics(
            &fonts().bangers,
            layout.font_pt,
            layout.inner_pt,
            layout.outer_pt,
        );
        let height = layout.lines.len() as f32 * step + 2. * (layout.inner_pt + layout.outer_pt);
        assert!(
            height <= 360. * MAX_SAFE_HEIGHT_RATIO + 0.01,
            "height={height}"
        );
        assert_eq!(layout.lines.join(" "), paragraphs.join(" "));
        let CachedRender::Bitmap(bitmap) = build_caption(&paragraphs.join("\n"), key) else {
            panic!("Expected a caption bitmap")
        };
        assert!(bitmap.logical_h <= 360.);
    }

    #[test]
    fn long_unbroken_system_text_wraps_inside_the_picture() {
        let token = format!("{}\u{3042}", "W".repeat(200));
        let style = comic_double_stroke_style();
        let key = key_for(&style, 640, 360);
        let CachedRender::Fallback(plan) = build_caption(&token, key) else {
            panic!("Expected system shaping")
        };
        assert_eq!(plan.display_text, token);
        let mut rt = rune::Runtime::new(
            (token, style, 640.0_f32, 360.0_f32),
            |(caption, st, w, h), _| view(caption, st, *w, *h),
            (640., 360.),
            rune::Env::new(true, 1.),
        );
        rt.frame(0.);
        let [x, y, w, h] = rect_for(&rt, FALLBACK_KEY).unwrap();
        assert!(h > plan.font_pt * 2., "expected multiple lines, got {h}");
        assert!(
            x >= 0. && y >= 0. && x + w <= 640. && y + h <= 360.,
            "{x} {y} {w} {h}"
        );
    }

    #[test]
    fn non_latin_text_uses_rune_system_text_fallback() {
        let style = comic_double_stroke_style();
        let cjk = "\u{3053}\u{3093}\u{306B}\u{3061}\u{306F}\u{4E16}\u{754C}";

        let mut rt = rune::Runtime::new(
            (cjk.to_string(), style, 640.0_f32, 360.0_f32),
            |(caption, st, w, h), _| view(caption, st, *w, *h),
            (640.0, 360.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);

        assert!(rect_for(&rt, OVERLAY_KEY).is_some());
        assert!(rect_for(&rt, BITMAP_KEY).is_none());
        assert!(rect_for(&rt, FALLBACK_KEY).is_some());
    }

    #[test]
    fn preloaded_caption_can_be_queued_again_after_eviction() {
        // Use a controlled worker so completion cannot race the test.
        let style = blue_rounded_style();
        let request = ("NEXT".to_owned(), raster_key(&style, 640., 360.));
        let (queue, rx) = std::sync::mpsc::sync_channel(1);
        let (done, ready) = std::sync::mpsc::sync_channel(1);
        let old = PRELOAD.with(|slot| {
            slot.replace(Some(Preload {
                queue,
                ready,
                last: Some(request.clone()),
            }))
        });
        done.send((request.clone(), CachedRender::Empty)).unwrap();
        prepare(None, &style, 640., 360.);
        prepare(Some("NEXT"), &style, 640., 360.);
        assert!(rx.try_recv().is_err());
        CACHE.with(|cache| cache.replace(CaptionCache::default()));
        prepare(Some("NEXT"), &style, 640., 360.);
        assert_eq!(rx.try_recv().unwrap(), request);
        PRELOAD.with(|slot| slot.replace(old));
    }

    #[test]
    fn cache_reuses_pixels_across_frames_and_bottom_changes_and_bounds_memory() {
        let style = blue_rounded_style();
        let mut cache = CaptionCache::default();
        let key = key_for(&style, 640, 360);

        let first = cache.get_or_insert("CACHE HIT", key, || build_caption("CACHE HIT", key));
        let second = cache.get_or_insert("CACHE HIT", key, || {
            panic!("expected cache hit without rebuilding bitmap")
        });

        let ptr = |render: &CachedRender| match render {
            CachedRender::Bitmap(b) => b.pixels.with_rgba(|_, _, bytes| bytes.as_ptr()).unwrap(),
            _ => panic!("expected bitmap"),
        };
        assert_eq!(ptr(&first), ptr(&second));

        // Changing only bottom preserves the exact same RasterKey and hits cache.
        let mut moved = blue_rounded_style();
        moved.bottom = 65;
        assert_eq!(key, key_for(&moved, 640, 360));

        // Flood cache with distinct captions and verify entry and memory caps hold.
        for i in 0..40 {
            let phrase = format!("LINE NUMBER {i} WITH EXTRA WORDS");
            let _ = cache.get_or_insert(&phrase, key, || build_caption(&phrase, key));
            assert!(cache.entries.len() <= MAX_CACHE_ENTRIES);
            assert!(cache.total_bytes <= MAX_CACHE_BYTES);
        }
    }

    #[test]
    fn subpixel_edt_matches_exact_euclidean_distance() {
        // Vertical step edge at x = 10.75 (pixel 10 has alpha 1.0, pixel 11 has alpha 0.25).
        let w = 24;
        let h = 9;
        let mut mask = vec![0.0_f32; w * h];
        for y in 0..h {
            for x in 0..=10 {
                mask[y * w + x] = 1.0;
            }
            mask[y * w + 11] = 0.25;
        }
        let dist = compute_subpixel_edt(&mask, w, h);
        let mid_y = 4;
        // Distance from pixel center 12.0 to edge 10.75 is 1.25.
        assert!((dist[mid_y * w + 12] - 1.25).abs() < 1e-4);
        // Distance from pixel center 15.0 to edge 10.75 is 4.25.
        assert!((dist[mid_y * w + 15] - 4.25).abs() < 1e-4);
    }

    #[test]
    fn box_blur_preserves_mass_and_softens_edges() {
        let w = 31;
        let h = 31;
        let mut buf = vec![0.0_f32; w * h];
        buf[15 * w + 15] = 1.0;
        let radii = box_blur_radii_for_sigma(2.5);
        box_blur_3pass(&mut buf, w, h, radii);

        let sum: f32 = buf.iter().sum();
        assert!(
            (sum - 1.0).abs() < 1e-4,
            "blur should conserve mass (got {sum})"
        );
        assert!(buf[15 * w + 15] < 0.2, "peak should soften");
        assert!(
            (buf[15 * w + 13] - buf[15 * w + 17]).abs() < 1e-5,
            "horizontal symmetry should hold"
        );
        assert!(
            (buf[13 * w + 15] - buf[17 * w + 15]).abs() < 1e-5,
            "vertical symmetry should hold"
        );
    }
}
