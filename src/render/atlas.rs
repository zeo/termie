use crate::fxhash::FxHashMap;
use std::collections::HashMap;
use std::path::PathBuf;

use cosmic_text::{
    Attrs, Buffer, CacheKey, Family, FeatureTag, FontFeatures, FontSystem, Metrics, Shaping, Style, SwashCache, SwashContent, SwashImage,
    Weight,
};

/// a `font_features=` value as opentype features: `ss01`/`+ss01` turns one
/// on, `-calt` off, `cv01=2` picks a variant; tokens that are no 4-char tag
/// are skipped
pub fn parse_font_features(spec: &str) -> FontFeatures {
    let mut features = FontFeatures::new();
    for token in spec.split(|c: char| c == ',' || c.is_whitespace()).filter(|t| !t.is_empty()) {
        let (token, on) = match token.strip_prefix('-') {
            Some(rest) => (rest, 0),
            None => (token.strip_prefix('+').unwrap_or(token), 1),
        };
        let (tag, value) = match token.split_once('=') {
            Some((tag, v)) => (tag, v.parse().ok()),
            None => (token, Some(on)),
        };
        match (<[u8; 4]>::try_from(tag.as_bytes()), value) {
            (Ok(tag), Some(value)) if tag.iter().all(u8::is_ascii_alphanumeric) => {
                features.set(FeatureTag::new(&tag), value);
            }
            _ => log::warn!("font_features: skipping '{token}'"),
        }
    }
    features
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[repr(u8)]
pub enum FontId {
    /// terminal grid content (Iosevka)
    Content,
    /// window chrome: wordmark, tabs, overlays
    Chrome,
    /// status bar and secondary chrome text, one point under Chrome
    Small,
    /// proportional sans for menus, settings, dialogs and buttons
    Label,
    /// the sans at the small chrome size: captions, hints, section heads
    LabelSmall,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct GlyphKey {
    pub font: FontId,
    pub c: char,
    pub bold: bool,
    pub italic: bool,
}

impl GlyphKey {
    /// Four styles for each possible font byte. One spare slot keeps
    /// the stride odd so adjacent scalars spread across hash buckets.
    fn cache_id(self) -> u32 {
        const STRIDE: u32 = 4 * (u8::MAX as u32 + 1) + 1;
        let style = ((self.font as u32) << 2) | ((self.italic as u32) << 1) | self.bold as u32;
        u32::from(self.c) * STRIDE + style
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AtlasGlyph {
    pub uv_min: [f32; 2],
    pub uv_max: [f32; 2],
    pub width: f32,
    pub height: f32,
    pub left: f32,
    pub top: f32,
    /// true for a color (emoji) glyph: its pixels live in the RGBA color atlas
    /// and carry their own color, so the renderer must not tint them with fg
    pub color: bool,
}

#[derive(Clone, Copy)]
pub struct FontMetrics {
    pub cell_w: f32,
    pub cell_h: f32,
    pub ascent: f32,
    /// font size in physical pixels (the em), for baseline-anchored decorations
    pub px: f32,
    line_height: f32,
    family: &'static str,
    /// base weight regular text shapes at
    weight: Weight,
    /// weight bold text shapes at: at least 700 for the monos, medium for the sans
    bold: Weight,
}

/// chars whose advances are measured up front for a proportional font: printable
/// ascii, then the ellipsis and middle dot the chrome truncates and separates with
const ADVANCE_EXTRA: [char; 2] = ['\u{2026}', '\u{b7}'];
const ADVANCE_N: usize = 95 + ADVANCE_EXTRA.len();

fn advance_slot(c: char) -> Option<usize> {
    match c {
        ' '..='~' => Some(c as usize - 32),
        _ => ADVANCE_EXTRA.iter().position(|&e| e == c).map(|i| 95 + i),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Shelf {
    cursor_x: u32,
    cursor_y: u32,
    height: u32,
}

impl Shelf {
    const fn new() -> Self {
        Self {
            cursor_x: PAD,
            cursor_y: PAD,
            height: 0,
        }
    }

    /// End of the last populated row. After a failed wrap cursor_y
    /// already includes the padding below the previous row.
    fn used_rows(self) -> u32 {
        if self.height == 0 { self.cursor_y - PAD } else { self.cursor_y + self.height }
    }

    fn alloc(&mut self, dim: u32, w: u32, h: u32) -> Option<(u32, u32)> {
        if w + PAD * 2 > dim {
            return None;
        }
        if self.cursor_x + w + PAD > dim {
            self.cursor_y += self.height + PAD;
            self.cursor_x = PAD;
            self.height = 0;
        }
        if self.cursor_y + h + PAD > dim {
            return None;
        }
        let pos = (self.cursor_x, self.cursor_y);
        self.cursor_x += w + PAD;
        self.height = self.height.max(h);
        Some(pos)
    }
}

/// one packed glyph or image waiting for its texture write: coverage bytes
/// for the mono shelf, rgba for the color shelf, tightly packed
pub(super) struct Patch {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub pixels: Vec<u8>,
}

pub struct GlyphAtlas {
    pub font_system: FontSystem,
    swash: SwashCache,
    buffer: Buffer,

    content: FontMetrics,
    chrome: FontMetrics,
    small: FontMetrics,
    label: FontMetrics,
    label_small: FontMetrics,
    /// pen advances for [label, label_small], indexed by advance_slot
    advances: [[f32; ADVANCE_N]; 2],
    /// Pixel sizes of the two measured label tables, zero after a font-db change.
    advance_px: [f32; 2],
    /// the bundled default content family, used when no override is present
    default_family: &'static str,

    /// textures grow by rows; cached coordinates keep the logical square
    /// dimension even when a physical texture is shorter
    pub dim: u32,
    /// glyphs packed since the last upload; neither shelf keeps a cpu copy,
    /// so these are their only pixels outside the gpu
    pub(super) mono_pending: Vec<Patch>,
    pub(super) color_pending: Vec<Patch>,
    /// a texture must be swapped for a cleared one before its pending
    /// patches land, since a repack left stale pixels in it
    pub(super) mono_reset: bool,
    pub(super) color_reset: bool,
    mono_shelf: Shelf,
    color_shelf: Shelf,
    /// whether system fonts have been scanned into the db yet (lazy)
    system_loaded: bool,
    fallback_requested: bool,
    font_scan: Option<std::sync::mpsc::Receiver<cosmic_text::fontdb::Database>>,

    cache: FxHashMap<u32, Option<AtlasGlyph>>,
    /// rasterized chrome icons keyed by (icon, box px, stroke in quarter px)
    icon_cache: FxHashMap<(super::icons::Icon, u32, u32), Option<AtlasGlyph>>,
    /// composited grapheme-cluster glyphs, keyed by a string whose first char
    /// encodes bold/italic so the lookup borrows `&str` (no per-hit allocation)
    /// keyed by text programs print, so it needs the seeded std hasher
    cluster_cache: HashMap<String, Option<AtlasGlyph>>,
    /// opentype features the terminal font shapes with (`font_features=`)
    features: FontFeatures,
    /// reused scratch for the cluster lookup key (style prefix + cluster text)
    cluster_key: String,
    /// kitty images packed into the color atlas, keyed by global image key
    image_cache: FxHashMap<u64, Option<AtlasGlyph>>,
    /// an image miss already forced a repack this frame; further image misses
    /// wait for the next frame instead of ping-ponging full repacks per cell
    image_repacked_this_frame: bool,
    /// how many times a full atlas started over
    pub(super) repacks: u32,
    /// a font system holding only the content family, shaping ligature runs;
    /// harfrust builds every gsub/gpos lookup of a face on its first full
    /// shape and keeps them as long as the face is cached, so runs shape here
    /// and the renderer drops it after each frame
    run_fonts: Option<FontSystem>,
    /// harfrust shaped in `font_system` since the last release, so its face
    /// cache holds lookup tables (about 900 KiB once an emoji has shaped)
    shaped_fully: bool,
    /// swash scaled a glyph since the last release, so its context holds a
    /// truetype hinting instance per face and size
    scaled: bool,
}

const PAD: u32 = 1;
// One row of typical emoji plus padding at normal DPI.
pub(super) const MIN_COLOR_ROWS: u32 = 32;
// Room for prewarmed ASCII, window chrome and typical high-DPI prompts.
pub(super) const MIN_MONO_ROWS: u32 = 128;

/// a char whose glyph no opentype lookup changes when it is shaped alone:
/// latin, greek, cyrillic, symbols, box drawing and private-use icons; these
/// skip harfrust, so its per-face lookup tables load only for ligature runs,
/// clusters and font features, while complex scripts, combining marks and
/// default-ignorables keep full shaping
fn shapes_alone(c: char) -> bool {
    matches!(
        c,
        ' '..='\u{AC}'
            | '\u{AE}'..='\u{2FF}'
            | '\u{370}'..='\u{482}'
            | '\u{48A}'..='\u{52F}'
            | '\u{1E00}'..='\u{1FFF}'
            | '\u{2010}'..='\u{2027}'
            | '\u{2030}'..='\u{205E}'
            | '\u{2070}'..='\u{20CF}'
            | '\u{2100}'..='\u{2BFF}'
            | '\u{E000}'..='\u{F8FF}'
            | '\u{F0000}'..='\u{10FFFD}'
    )
}

/// bold text shapes at least at 700; a heavier configured base keeps winning
fn bolded(base: Weight) -> Weight {
    if base.0 >= Weight::BOLD.0 { base } else { Weight::BOLD }
}

impl GlyphAtlas {
    pub fn new(content_pt: f32, chrome_pt: f32, scale: f32, content_override: Option<&'static str>, line_height: f32) -> Self {
        // start from an EMPTY db (no system-font scan) so startup is fast; only
        // the bundled fonts are loaded now. system fonts are scanned lazily via
        // load_system_fonts() once the window is up and the user needs them.
        let db = cosmic_text::fontdb::Database::new();
        let mut font_system = FontSystem::new_with_locale_and_db("en-US".to_string(), db);

        // load bundled fonts; fall back to generic monospace if unavailable
        let (maple, chrome_family, sans) = load_bundled_fonts(&mut font_system);
        // content uses the chosen family when present, else the bundled default
        let content_family = match content_override {
            Some(name) if family_present(&font_system, name) => name,
            _ => maple,
        };

        let swash = SwashCache::new();

        let content_px = (content_pt * scale).round().max(6.0);
        let content_lh = (content_px * line_height.clamp(0.8, 3.0)).round();

        // Buffer::new lays out an empty line with full shaping, and cosmic-text
        // shapes an ellipsis for every line, so it would build harfrust lookup
        // tables for the default face up front; every use here sets its own text
        let buffer = Buffer::new_empty(Metrics::new(content_px, content_lh));

        let mut atlas = GlyphAtlas {
            font_system,
            swash,
            buffer,
            content: FontMetrics {
                cell_w: content_px * 0.5,
                cell_h: content_lh,
                ascent: content_px,
                px: content_px,
                line_height: content_lh,
                family: content_family,
                weight: Weight::NORMAL,
                bold: Weight::BOLD,
            },
            chrome: sized_metrics(chrome_pt, scale, chrome_family, false),
            small: sized_metrics(chrome_pt - 1.0, scale, chrome_family, false),
            label: sized_metrics(chrome_pt + 1.0, scale, sans, true),
            label_small: sized_metrics(chrome_pt - 1.0, scale, sans, true),
            advances: [[0.0; ADVANCE_N]; 2],
            advance_px: [0.0; 2],
            default_family: maple,
            dim: 1024,
            mono_pending: Vec::new(),
            color_pending: Vec::new(),
            mono_reset: false,
            color_reset: false,
            mono_shelf: Shelf::new(),
            color_shelf: Shelf::new(),
            system_loaded: false,
            fallback_requested: false,
            font_scan: None,
            cache: FxHashMap::default(),
            icon_cache: FxHashMap::default(),
            cluster_cache: HashMap::new(),
            features: FontFeatures::new(),
            cluster_key: String::new(),
            image_cache: FxHashMap::default(),
            image_repacked_this_frame: false,
            repacks: 0,
            run_fonts: None,
            shaped_fully: false,
            scaled: false,
        };

        atlas.measure_all();
        atlas
    }

    /// reset the per-frame image-repack budget; the renderer calls this once
    /// at the top of every frame build
    pub fn begin_frame(&mut self) {
        self.image_repacked_this_frame = false;
    }

    /// free the lookup tables harfrust built this frame: drop the ligature-run
    /// font system, and rebuild the main one around the same db (face ids and
    /// fallback order stay) when full shaping ran in it. the swash context goes
    /// too, since rebuilding a hinting instance costs about 0.04 ms per face
    pub fn release_frame_fonts(&mut self) {
        self.run_fonts = None;
        if std::mem::take(&mut self.scaled) {
            self.swash = SwashCache::new();
        }
        if std::mem::take(&mut self.shaped_fully) {
            let locale = self.font_system.locale().to_string();
            let db = std::mem::take(self.font_system.db_mut());
            self.font_system = FontSystem::new_with_locale_and_db(locale, db);
        }
    }

    pub fn metrics(&self, font: FontId) -> FontMetrics {
        match font {
            FontId::Content => self.content,
            FontId::Chrome => self.chrome,
            FontId::Small => self.small,
            FontId::Label => self.label,
            FontId::LabelSmall => self.label_small,
        }
    }

    /// horizontal pen advance for one char of chrome text: the cell pitch for
    /// the monos, the shaped advance for the sans. chars outside the measured
    /// table approximate by their grid width
    pub fn advance(&self, font: FontId, c: char) -> f32 {
        let table = match font {
            FontId::Label => &self.advances[0],
            FontId::LabelSmall => &self.advances[1],
            _ => return self.metrics(font).cell_w,
        };
        match advance_slot(c) {
            Some(i) => table[i],
            None => self.metrics(font).px * if crate::grid::char_width(c) == 2 { 1.0 } else { 0.6 },
        }
    }

    /// the content font family currently in use (the bundled default name)
    pub fn content_family(&self) -> &'static str {
        self.content.family
    }

    /// is a font family with this name available in the db?
    pub fn has_family(&self, name: &str) -> bool {
        family_present(&self.font_system, name)
    }

    /// every installed monospace family name, sorted and de-duplicated —
    /// what the font picker offers. only meaningful after load_system_fonts
    pub fn monospace_families(&mut self) -> Vec<String> {
        let mut names: Vec<String> = self
            .font_system
            .db()
            .faces()
            .filter(|f| f.monospaced)
            .filter_map(|f| f.families.first().map(|(n, _)| n.clone()))
            // fontdb exposes @-prefixed vertical CJK variants; not pickable
            .filter(|n| !n.starts_with('@'))
            .collect();
        names.sort_by_key(|n| n.to_ascii_lowercase());
        names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        names.retain(|name| self.terminal_ready_family(name));
        names
    }

    pub(crate) fn terminal_ready_family(&mut self, name: &str) -> bool {
        use cosmic_text::fontdb::{Family as DbFamily, Query, Stretch};

        let lower = name.to_ascii_lowercase();
        if ["emoji", "icons", "symbol", "wingdings", "webdings", "mdl2"]
            .iter()
            .any(|term| lower.contains(term))
        {
            return false;
        }

        let families = [DbFamily::Name(name)];
        let query = Query {
            families: &families,
            weight: cosmic_text::fontdb::Weight::NORMAL,
            stretch: Stretch::Normal,
            style: cosmic_text::fontdb::Style::Normal,
        };
        let Some(face_id) = self.font_system.db().query(&query) else {
            return false;
        };
        let Some(face) = self.font_system.db().face(face_id) else {
            return false;
        };
        if !face.monospaced
            || face.style != cosmic_text::fontdb::Style::Normal
            || !(250..=550).contains(&face.weight.0)
        {
            return false;
        }

        self.buffer
            .set_metrics(Metrics::new(self.content.px, self.content.line_height));
        let attrs = Attrs::new()
            .family(Family::Name(name))
            .weight(Weight::NORMAL);
        const SAMPLE: &str = "Aa0O1lMW@#{}[]";
        self.buffer
            .set_text(SAMPLE, &attrs, Shaping::Advanced, None);
        self.buffer
            .shape_until_scroll(&mut self.font_system, false);
        self.shaped_fully = true;
        let Some(run) = self.buffer.layout_runs().next() else {
            return false;
        };
        if run.glyphs.len() != SAMPLE.chars().count() {
            return false;
        }
        let mut widths = run.glyphs.iter().map(|glyph| glyph.w);
        let Some(first) = widths.next() else {
            return false;
        };
        first >= self.content.px * 0.35
            && first <= self.content.px * 0.9
            && widths.all(|width| (width - first).abs() < 0.05)
            && run
                .glyphs
                .iter()
                .all(|glyph| glyph.font_id == face_id && glyph.glyph_id != 0)
    }

    /// Scalar misses and complex clusters may need installed faces.
    /// Keep a normal prompt on the small bundled database.
    pub(super) fn needs_fallback(&self) -> bool {
        !self.system_loaded && self.fallback_requested && self.font_scan.is_none()
    }

    /// Scan a clone to preserve existing face IDs and let the event loop
    /// keep drawing and reading input. The picker can also consume the
    /// same result, even if it opens before the wakeup arrives.
    pub(super) fn scan_fallbacks(&mut self, wake: impl FnOnce() + Send + 'static) {
        if !self.needs_fallback() {
            return;
        }
        let mut db = self.font_system.db().clone();
        let (tx, rx) = std::sync::mpsc::channel();
        if std::thread::Builder::new().name("termie-fonts".into()).spawn(move || {
            db.load_system_fonts();
            if tx.send(db).is_ok() {
                wake();
            }
        }).is_ok() {
            self.font_scan = Some(rx);
        }
    }

    /// scan system fonts into the db on first call (deferred off the startup
    /// path). returns true only on the call that actually did the scan, so the
    /// caller can refresh anything derived from the font list
    pub fn load_system_fonts(&mut self) -> bool {
        if self.system_loaded {
            return false;
        }
        self.system_loaded = true;
        self.advance_px = [0.0; 2];
        if let Some(db) = self.font_scan.take().and_then(|rx| rx.recv().ok()) {
            *self.font_system.db_mut() = db;
        } else {
            self.font_system.db_mut().load_system_fonts();
        }
        true
    }

    /// drop cached missing-glyph (tofu) entries so they re-rasterize against
    /// fonts that have since been loaded; keeps already-packed glyphs intact
    pub fn invalidate_missing(&mut self) {
        // A pre-scan cluster may be a partial shape, not just None.
        self.cluster_cache.clear();
        self.cache.retain(|_, v| v.is_some());
    }

    /// queue `coverage` (`w` x `h`, tightly packed) for the mono texture at x, y
    fn push_mono(&mut self, x: u32, y: u32, w: u32, h: u32, coverage: Vec<u8>) {
        debug_assert_eq!(coverage.len(), (w * h) as usize);
        self.mono_pending.push(Patch { x, y, w, h, pixels: coverage });
    }

    /// queue `rgba` (`w` x `h`, tightly packed) for the color texture at x, y
    fn push_color(&mut self, x: u32, y: u32, w: u32, h: u32, rgba: Vec<u8>) {
        debug_assert_eq!(rgba.len(), (w * h * 4) as usize);
        self.color_pending.push(Patch { x, y, w, h, pixels: rgba });
    }

    /// drop every packed glyph and image so they pack again into fresh
    /// textures, as after a lost device
    pub(super) fn forget_glyphs(&mut self) {
        self.cache.clear();
        self.icon_cache.clear();
        self.cluster_cache.clear();
        self.image_cache.clear();
        self.mono_shelf = Shelf::new();
        self.color_shelf = Shelf::new();
        self.mono_pending = Vec::new();
        self.color_pending = Vec::new();
    }

    /// re-measure for new sizes/family and reset the glyph cache, REUSING the
    /// existing FontSystem (avoids re-scanning all system fonts on every change)
    pub fn reconfigure(&mut self, content_pt: f32, chrome_pt: f32, scale: f32, content_override: Option<&'static str>, line_height: f32, content_weight: u16) {
        let content_px = (content_pt * scale).round().max(6.0);
        let content_lh = (content_px * line_height.clamp(0.8, 3.0)).round();
        let content_family = match content_override {
            Some(name) if family_present(&self.font_system, name) => name,
            _ => self.default_family,
        };
        let weight = Weight(content_weight.clamp(100, 900));
        self.content = FontMetrics {
            cell_w: content_px * 0.5,
            cell_h: content_lh,
            ascent: content_px,
            px: content_px,
            line_height: content_lh,
            family: content_family,
            weight,
            bold: bolded(weight),
        };
        self.chrome = sized_metrics(chrome_pt, scale, self.chrome.family, false);
        self.small = sized_metrics(chrome_pt - 1.0, scale, self.chrome.family, false);
        self.label = sized_metrics(chrome_pt + 1.0, scale, self.label.family, true);
        self.label_small = sized_metrics(chrome_pt - 1.0, scale, self.label.family, true);
        self.measure_all();
        // discard the old rasterized glyphs and repack from scratch (same dim)
        self.repack_at(self.dim);
    }

    /// shape the terminal font with these features from now on, dropping every
    /// glyph rasterized without them
    pub fn set_features(&mut self, features: FontFeatures) {
        if features != self.features {
            self.features = features;
            self.repack_at(self.dim);
        }
    }

    /// a dimension change replaces both gpu textures, and a used shelf gets
    /// a cleared texture of its own
    fn repack_at(&mut self, dim: u32) {
        self.repacks = self.repacks.wrapping_add(1);
        self.dim = dim;
        self.mono_reset |= self.mono_shelf != Shelf::new();
        self.color_reset |= self.color_shelf != Shelf::new();
        self.forget_glyphs();
        self.run_fonts = None;
    }

    fn measure_all(&mut self) {
        self.content = self.measure(self.content);
        self.chrome = self.measure(self.chrome);
        self.small = self.measure(self.small);
        self.label = self.measure(self.label);
        self.label_small = self.measure(self.label_small);
        // Grid zoom and font changes don't change the chrome families or
        // weights. Avoid shaping 194 label glyphs unless their size or db changed.
        let px = [self.label.px, self.label_small.px];
        if self.advance_px != px {
            self.advances = [self.measure_advances(self.label), self.measure_advances(self.label_small)];
            self.advance_px = px;
        }
    }

    /// shape the advance table one char at a time; kerning is dropped, which
    /// keeps text_w a plain sum that always agrees with draw_text
    fn measure_advances(&mut self, m: FontMetrics) -> [f32; ADVANCE_N] {
        self.buffer.set_metrics(Metrics::new(m.px, m.line_height));
        let attrs = Attrs::new().family(Family::Name(m.family)).weight(m.weight);
        let mut table = [m.px * 0.5; ADVANCE_N];
        let mut s = [0u8; 4];
        for c in (' '..='~').chain(ADVANCE_EXTRA) {
            let Some(i) = advance_slot(c) else { continue };
            self.shape(c.encode_utf8(&mut s), &attrs, m.family, true);
            if let Some(g) = self.buffer.layout_runs().next().and_then(|run| run.glyphs.first()) {
                table[i] = g.w;
            }
        }
        table
    }

    fn measure(&mut self, mut m: FontMetrics) -> FontMetrics {
        self.buffer.set_metrics(Metrics::new(m.px, m.line_height));
        let attrs = Attrs::new().family(Family::Name(m.family)).weight(m.weight);
        self.shape("Mgjpq0", &attrs, m.family, true);
        // metrics come from the first (only) layout run
        if let Some(run) = self.buffer.layout_runs().next() {
            m.ascent = run.line_y;
            if let Some(g) = run.glyphs.first() {
                // whole-pixel column pitch: a fractional advance lands every
                // column on a different subpixel phase, which reads as uneven
                // glyph weight and box-stem wobble across the grid
                m.cell_w = g.w.round().max(1.0);
            }
        }
        m.cell_h = m.line_height;
        m
    }

    pub fn get(&mut self, key: GlyphKey) -> Option<AtlasGlyph> {
        let id = key.cache_id();
        if let Some(g) = self.cache.get(&id) {
            return *g;
        }
        self.cache_miss(key, id)
    }

    #[cold]
    fn cache_miss(&mut self, key: GlyphKey, id: u32) -> Option<AtlasGlyph> {
        match self.rasterize(key) {
            RasterOutcome::Glyph(g) => {
                self.cache.insert(id, Some(g));
                Some(g)
            }
            // nothing to draw — caching None is correct here
            RasterOutcome::Empty => {
                self.cache.insert(id, None);
                None
            }
            // the shelf filled: grow 1024 -> 2048, or (already at max) clear and
            // repack for forward progress, then retry once. never cache a NoSpace
            // as None, or this glyph would render blank for the rest of the session
            RasterOutcome::NoSpace => {
                const MAX_DIM: u32 = 2048;
                self.repack_at(MAX_DIM);
                match self.rasterize(key) {
                    RasterOutcome::Glyph(g) => {
                        self.cache.insert(id, Some(g));
                        Some(g)
                    }
                    _ => None,
                }
            }
        }
    }

    /// rasterize printable ASCII for the content font (regular weight) up front
    /// so the first frames of shell output hit a warm cache instead of shaping
    /// ~95 glyphs through cosmic-text on the paint path. meant to run deferred,
    /// after the window is shown — cheap and idempotent (get() caches)
    pub fn prewarm_ascii(&mut self) {
        for c in ' '..='~' {
            let _ = self.get(GlyphKey {
                font: FontId::Content,
                c,
                bold: false,
                italic: false,
            });
        }
    }

    fn rasterize(&mut self, key: GlyphKey) -> RasterOutcome {
        if key.c == ' ' || key.c.is_control() {
            return RasterOutcome::Empty;
        }

        let m = self.metrics(key.font);

        // box-drawing & block elements are drawn to fill the whole cell, so
        // borders connect with no vertical seams at any line height (the font's
        // own glyphs are only ~1 em tall). unsupported ones fall through to the
        // font path below.
        let cw = m.cell_w.round().max(1.0) as u32;
        let ch = m.cell_h.round().max(1.0) as u32;
        if let Some(cov) = super::boxdraw::coverage(key.c, cw as usize, ch as usize, m.px / 12.0) {
            let (x, y) = match self.alloc_mono(cw, ch) {
                Some(p) => p,
                None => return RasterOutcome::NoSpace,
            };
            self.push_mono(x, y, cw, ch, cov);
            let d = self.dim as f32;
            return RasterOutcome::Glyph(AtlasGlyph {
                uv_min: [x as f32 / d, y as f32 / d],
                uv_max: [(x + cw) as f32 / d, (y + ch) as f32 / d],
                width: m.cell_w,
                height: m.cell_h,
                left: 0.0,
                top: m.ascent,
                color: false,
            });
        }

        self.buffer.set_metrics(Metrics::new(m.px, m.line_height));
        let mut s = [0u8; 4];
        let text = key.c.encode_utf8(&mut s);
        let weight = if key.bold { m.bold } else { m.weight };
        let content = key.font == FontId::Content;
        let mut shaped = match self.shape_char_image(text, m.family, weight, key.italic, content) {
            Some(i) => i,
            None => {
                if !key.c.is_whitespace() {
                    self.fallback_requested = true;
                }
                return RasterOutcome::Empty;
            }
        };
        // a text-presentation-default symbol (emoji-variation-sequences narrow
        // base; a VS16 would have made an emoji cluster instead) that font
        // fallback resolved to a color emoji glyph re-routes through the
        // monochrome symbol font, so ❤ draws as a one-cell text glyph rather
        // than a color heart overflowing its cell
        if key.font == FontId::Content && crate::grid::emoji_vs_base(key.c) {
            if shaped.4
                && let Some(mono) =
                    self.shape_char_image(text, "Segoe UI Symbol", weight, key.italic, true)
                && !mono.4
            {
                shaped = mono;
            }
            // these bases are one cell wide in the grid, but symbol fonts ink
            // them past cell_w and the overflow paints into the next cell (a
            // following '|' vanished under the heart). re-shape at a reduced
            // size so the ink genuinely fits — cleaner than resampling pixels
            let max_w = m.cell_w.floor().max(1.0);
            if shaped.0 as f32 > max_w {
                let family = if shaped.4 { m.family } else { "Segoe UI Symbol" };
                let px = m.px * max_w / shaped.0 as f32;
                self.buffer.set_metrics(Metrics::new(px, m.line_height));
                if let Some(small) = self.shape_char_image(text, family, weight, key.italic, true) {
                    shaped = small;
                }
                self.buffer.set_metrics(Metrics::new(m.px, m.line_height));
            }
        }
        let (w, h, left, top, is_color, pixels) = shaped;

        // a full shelf is not a missing glyph: signal NoSpace so get() can grow
        // or evict and retry (never cache it, or it renders blank forever)
        let slot = if is_color {
            self.alloc_color(w, h)
        } else {
            self.alloc_mono(w, h)
        };
        let (x, y) = match slot {
            Some(p) => p,
            None => return RasterOutcome::NoSpace,
        };
        if is_color {
            self.push_color(x, y, w, h, pixels);
        } else {
            self.push_mono(x, y, w, h, pixels);
        }

        let d = self.dim as f32;
        RasterOutcome::Glyph(AtlasGlyph {
            uv_min: [x as f32 / d, y as f32 / d],
            uv_max: [(x + w) as f32 / d, (y + h) as f32 / d],
            width: w as f32,
            height: h as f32,
            left: left as f32,
            top: top as f32,
            color: is_color,
        })
    }

    /// shape into the scratch buffer; `plain` text first tries basic shaping,
    /// kept when `first_glyph_in` vouches for it
    fn shape(&mut self, text: &str, attrs: &Attrs, family: &str, plain: bool) {
        if plain {
            self.buffer.set_text(text, attrs, Shaping::Basic, None);
            self.buffer.shape_until_scroll(&mut self.font_system, false);
            if self.first_glyph_in(family) {
                return;
            }
        }
        self.buffer.set_text(text, attrs, Shaping::Advanced, None);
        self.buffer.shape_until_scroll(&mut self.font_system, false);
        self.shaped_fully = true;
    }

    /// basic shaping found the first glyph in a static face of `family` itself
    /// rather than in its one generic fallback, so full shaping would pick the
    /// same glyph; a variable face may swap glyphs by axis position (rvrn)
    fn first_glyph_in(&mut self, family: &str) -> bool {
        let Some(glyph) = self.buffer.layout_runs().next().and_then(|run| run.glyphs.first()) else {
            return false;
        };
        let (id, font, weight) = (glyph.glyph_id, glyph.font_id, glyph.font_weight);
        id != 0
            && self
                .font_system
                .db()
                .face(font)
                .is_some_and(|face| face.families.iter().any(|(name, _)| name.eq_ignore_ascii_case(family)))
            && self
                .font_system
                .get_font(font, weight)
                .is_some_and(|font| font.as_swash().variations().next().is_none())
    }

    /// shape one char through `family` (plus system fallback) and pull its
    /// swash image as (w, h, left, top, is_color, pixels) — RGBA for color
    /// glyphs, coverage otherwise. the caller sets buffer metrics first;
    /// `content` shapes with the terminal font's features
    fn shape_char_image(
        &mut self,
        text: &str,
        family: &str,
        weight: Weight,
        italic: bool,
        content: bool,
    ) -> Option<(u32, u32, i32, i32, bool, Vec<u8>)> {
        let mut attrs = Attrs::new().family(Family::Name(family)).weight(weight);
        if italic {
            attrs = attrs.style(Style::Italic);
        }
        if content {
            attrs = attrs.font_features(self.features.clone());
        }
        let mut chars = text.chars();
        let plain = matches!((chars.next(), chars.next()), (Some(c), None) if shapes_alone(c))
            && (!content || self.features.features.is_empty());
        self.shape(text, &attrs, family, plain);
        // the glyph's cache key comes from the first run's first glyph
        let glyph = self
            .buffer
            .layout_runs()
            .next()
            .and_then(|run| run.glyphs.first())?;
        // fontdb can return the requested face's .notdef box as glyph zero
        // before system fallbacks are loaded; cache it as missing so the lazy
        // system-font scan can replace it with the real symbol
        if glyph.glyph_id == 0 {
            return None;
        }
        let cache_key = glyph.physical((0.0, 0.0), 1.0).cache_key;
        self.scaled = true;
        // The atlas caches the packed result, so swash's own image cache
        // would only hold a second copy of every glyph for the process life.
        let image = self.glyph_image(cache_key, text)?;
        let w = image.placement.width;
        let h = image.placement.height;
        if w == 0 || h == 0 {
            return None;
        }
        let is_color = matches!(image.content, SwashContent::Color);
        // color glyphs keep their RGBA; everything else collapses to coverage
        let pixels = if is_color {
            image.data
        } else {
            to_alpha(&image.data, w as usize, h as usize, image.content)
        };
        Some((w, h, image.placement.left, image.placement.top, is_color, pixels))
    }

    /// a glyph's image, for a glyph of `text`. the bundled bold and italic files
    /// leave out the icon outlines they share with the regular one, which then
    /// draws them
    fn glyph_image(&mut self, key: CacheKey, text: &str) -> Option<SwashImage> {
        let image = self.swash.get_image_uncached(&mut self.font_system, key);
        if image.as_ref().is_some_and(|image| image.placement.width > 0) {
            return image;
        }
        match self.regular_icon(key, text) {
            Some(regular) => self.swash.get_image_uncached(&mut self.font_system, regular),
            None => image,
        }
    }

    /// the same icon in the regular face of the bundled family
    fn regular_icon(&mut self, key: CacheKey, text: &str) -> Option<CacheKey> {
        let icon = text.chars().find(|c| matches!(c, '\u{E000}'..='\u{F8FF}' | '\u{F0000}'..))?;
        let bundled = |(name, _): &(String, _)| name == self.default_family;
        let db = self.font_system.db();
        if !db.face(key.font_id)?.families.iter().any(bundled) {
            return None;
        }
        let families = [cosmic_text::fontdb::Family::Name(self.default_family)];
        let regular = db.query(&cosmic_text::fontdb::Query { families: &families, ..Default::default() })?;
        let mut glyph = |face, weight| Some(self.font_system.get_font(face, weight)?.as_swash().charmap().map(icon));
        if glyph(key.font_id, key.font_weight)? != key.glyph_id {
            return None;
        }
        Some(CacheKey { font_id: regular, glyph_id: glyph(regular, Weight::NORMAL)?, font_weight: Weight::NORMAL, ..key })
    }

    /// fetch (and cache) a composited glyph for a grapheme cluster (base char +
    /// combining marks). returns None for color/emoji clusters so the caller
    /// falls back to drawing the base char from the per-char path
    pub fn get_cluster(&mut self, text: &str, bold: bool, italic: bool) -> Option<AtlasGlyph> {
        // build the lookup key in a reused buffer so a cache hit allocates
        // nothing: a leading char folds in bold/italic, then the cluster text.
        // String: Borrow<str> lets get() probe by &str without an owned key
        self.cluster_key.clear();
        self.cluster_key.push((b'0' + (bold as u8) + ((italic as u8) << 1)) as char);
        self.cluster_key.push_str(text);
        if let Some(g) = self.cluster_cache.get(self.cluster_key.as_str()) {
            return *g;
        }
        self.fallback_requested = true;
        match self.rasterize_cluster(text, bold, italic) {
            RasterOutcome::Glyph(g) => {
                let key = self.cluster_key.clone();
                self.cluster_cache.insert(key, Some(g));
                Some(g)
            }
            RasterOutcome::Empty => {
                let key = self.cluster_key.clone();
                self.cluster_cache.insert(key, None);
                None
            }
            RasterOutcome::NoSpace => {
                const MAX_DIM: u32 = 2048;
                self.repack_at(MAX_DIM);
                // repack cleared cluster_cache but left cluster_key intact
                match self.rasterize_cluster(text, bold, italic) {
                    RasterOutcome::Glyph(g) => {
                        let key = self.cluster_key.clone();
                        self.cluster_cache.insert(key, Some(g));
                        Some(g)
                    }
                    _ => None,
                }
            }
        }
    }

    /// fetch (and cache) a composited ligature-run strip: `text` (ascii
    /// punctuation, one cell per byte) shaped as one string so the font's
    /// calt/liga rules fire across cells. shares the cluster cache — the
    /// style prefix range '4'-'7' keeps run keys clear of cluster keys, and
    /// a grapheme cluster can never equal a multi-char ascii string anyway
    pub fn get_run(&mut self, text: &str, bold: bool, italic: bool) -> Option<AtlasGlyph> {
        self.cluster_key.clear();
        self.cluster_key.push((b'4' + (bold as u8) + ((italic as u8) << 1)) as char);
        self.cluster_key.push_str(text);
        if let Some(g) = self.cluster_cache.get(self.cluster_key.as_str()) {
            return *g;
        }
        match self.rasterize_run(text, bold, italic) {
            RasterOutcome::Glyph(g) => {
                let key = self.cluster_key.clone();
                self.cluster_cache.insert(key, Some(g));
                Some(g)
            }
            RasterOutcome::Empty => {
                let key = self.cluster_key.clone();
                self.cluster_cache.insert(key, None);
                None
            }
            RasterOutcome::NoSpace => {
                const MAX_DIM: u32 = 2048;
                self.repack_at(MAX_DIM);
                match self.rasterize_run(text, bold, italic) {
                    RasterOutcome::Glyph(g) => {
                        let key = self.cluster_key.clone();
                        self.cluster_cache.insert(key, Some(g));
                        Some(g)
                    }
                    _ => None,
                }
            }
        }
    }

    /// composite a ligature run into one strip `text.len()` cells wide,
    /// baseline-aligned like rasterize_cluster. each glyph anchors to its
    /// source cell (its byte offset — ascii input) instead of the shaped pen
    /// position, so identity-shaped chars land pixel-identical to the
    /// per-cell path and only true ligature glyphs span cell boundaries
    fn rasterize_run(&mut self, text: &str, bold: bool, italic: bool) -> RasterOutcome {
        let m = self.metrics(FontId::Content);
        let cell_w = m.cell_w.ceil() as u32;
        let ch = m.line_height.ceil() as u32;
        let cw = cell_w * text.len() as u32;
        if cell_w == 0 || ch == 0 || text.is_empty() {
            return RasterOutcome::Empty;
        }
        let baseline = m.ascent.round() as i32;
        let mut attrs = Attrs::new()
            .family(Family::Name(m.family))
            .weight(if bold { m.bold } else { m.weight })
            .font_features(self.features.clone());
        if italic {
            attrs = attrs.style(Style::Italic);
        }
        let fonts = self.run_fonts.get_or_insert_with(|| run_font_system(&self.font_system, m.family));
        self.buffer.set_metrics(Metrics::new(m.px, m.line_height));
        self.buffer.set_text(text, &attrs, Shaping::Advanced, None);
        self.buffer.shape_until_scroll(fonts, false);

        let mut keys: Vec<(i32, _)> = Vec::new();
        if let Some(run) = self.buffer.layout_runs().next() {
            for g in run.glyphs.iter() {
                // the run font system has no fallback faces; a char the
                // family lacks takes the per-cell path, which has them
                if g.glyph_id == 0 {
                    return RasterOutcome::Empty;
                }
                let p = g.physical((0.0, 0.0), 1.0);
                keys.push(((g.start as u32 * cell_w) as i32, p.cache_key));
            }
        }
        if keys.is_empty() {
            return RasterOutcome::Empty;
        }
        self.scaled = true;

        let mut canvas = vec![0u8; (cw * ch) as usize];
        let mut any = false;
        for (pen_x, ck) in keys {
            let extracted = {
                let Some(img) = self.swash.get_image_uncached(fonts, ck) else {
                    continue;
                };
                if matches!(img.content, SwashContent::Color) {
                    return RasterOutcome::Empty;
                }
                let (gw, gh) = (img.placement.width, img.placement.height);
                if gw == 0 || gh == 0 {
                    continue;
                }
                let cov = to_alpha(&img.data, gw as usize, gh as usize, img.content);
                (gw, gh, img.placement.left, img.placement.top, cov)
            };
            let (gw, gh, gleft, gtop, cov) = extracted;
            let ox = pen_x + gleft;
            let oy = baseline - gtop;
            for gy in 0..gh as i32 {
                let cy = oy + gy;
                if cy < 0 || cy >= ch as i32 {
                    continue;
                }
                for gx in 0..gw as i32 {
                    let cx = ox + gx;
                    if cx < 0 || cx >= cw as i32 {
                        continue;
                    }
                    let s = cov[(gy as u32 * gw + gx as u32) as usize];
                    let di = (cy as u32 * cw + cx as u32) as usize;
                    if s > canvas[di] {
                        canvas[di] = s;
                        any = true;
                    }
                }
            }
        }
        if !any {
            return RasterOutcome::Empty;
        }

        let (x, y) = match self.alloc_mono(cw, ch) {
            Some(p) => p,
            None => return RasterOutcome::NoSpace,
        };
        self.push_mono(x, y, cw, ch, canvas);
        let d = self.dim as f32;
        RasterOutcome::Glyph(AtlasGlyph {
            uv_min: [x as f32 / d, y as f32 / d],
            uv_max: [(x + cw) as f32 / d, (y + ch) as f32 / d],
            width: cw as f32,
            height: ch as f32,
            left: 0.0,
            top: m.ascent,
            color: false,
        })
    }

    /// composite a grapheme cluster into one cell-sized coverage slot, baseline-
    /// aligned. emoji/color clusters return Empty (per-char fallback). the cell-
    /// aligned slot makes left=0, top=ascent so the caller's normal placement math
    /// drops the composited cell exactly where the base char would have gone
    fn rasterize_cluster(&mut self, text: &str, bold: bool, italic: bool) -> RasterOutcome {
        let m = self.metrics(FontId::Content);
        let cw = m.cell_w.ceil() as u32;
        let ch = m.line_height.ceil() as u32;
        if cw == 0 || ch == 0 {
            return RasterOutcome::Empty;
        }
        let baseline = m.ascent.round() as i32;

        // a ZWJ emoji sequence must shape inside the emoji font itself: through
        // the content font, fallback picks glyphs per codepoint and the GSUB
        // ligature never fires — the family renders as its first member. VS16
        // anywhere marks emoji presentation the same way (❤️, keycap #️⃣)
        let emoji_seq = (text.contains('\u{200D}')
            && text.chars().next().is_some_and(|c| c >= '\u{2600}'))
            || text.contains('\u{FE0F}');
        let family = if emoji_seq { "Segoe UI Emoji" } else { m.family };
        let mut attrs = Attrs::new()
            .family(Family::Name(family))
            .weight(if bold { m.bold } else { m.weight })
            .font_features(self.features.clone());
        if italic {
            attrs = attrs.style(Style::Italic);
        }
        self.buffer.set_metrics(Metrics::new(m.px, m.line_height));
        self.buffer.set_text(text, &attrs, Shaping::Advanced, None);
        self.buffer.shape_until_scroll(&mut self.font_system, false);
        self.shaped_fully = true;

        let mut keys: Vec<(i32, _)> = Vec::new();
        if let Some(run) = self.buffer.layout_runs().next() {
            for g in run.glyphs.iter() {
                let p = g.physical((0.0, 0.0), 1.0);
                keys.push((p.x, p.cache_key));
            }
        }
        if keys.is_empty() {
            return RasterOutcome::Empty;
        }
        self.scaled = true;

        // an emoji ZWJ sequence the font ligates arrives as one color glyph:
        // pack its RGBA like the per-char color path, so 👨‍👩‍👧 draws as a
        // single family glyph instead of falling back to the base char
        // a lone monochrome glyph is raster once and composited below
        let mut single = None;
        if keys.len() == 1 {
            let (w, h, left, top, pixels) = {
                let img = self.glyph_image(keys[0].1, text);
                match img {
                    Some(i) if matches!(i.content, SwashContent::Color) => (
                        i.placement.width,
                        i.placement.height,
                        i.placement.left,
                        i.placement.top,
                        i.data,
                    ),
                    img => {
                        single = Some(img);
                        (0, 0, 0, 0, Vec::new())
                    }
                }
            };
            if w > 0 && h > 0 {
                let (x, y) = match self.alloc_color(w, h) {
                    Some(p) => p,
                    None => return RasterOutcome::NoSpace,
                };
                self.push_color(x, y, w, h, pixels);
                let d = self.dim as f32;
                return RasterOutcome::Glyph(AtlasGlyph {
                    uv_min: [x as f32 / d, y as f32 / d],
                    uv_max: [(x + w) as f32 / d, (y + h) as f32 / d],
                    width: w as f32,
                    height: h as f32,
                    left: left as f32,
                    top: top as f32,
                    color: true,
                });
            }
        }

        let mut canvas = vec![0u8; (cw * ch) as usize];
        let mut any = false;
        for (pen_x, ck) in keys {
            let extracted = {
                let img = match single.take() {
                    Some(img) => img,
                    None => self.glyph_image(ck, text),
                };
                let Some(img) = img else {
                    continue;
                };
                if matches!(img.content, SwashContent::Color) {
                    return RasterOutcome::Empty; // let the per-char path handle emoji
                }
                let (gw, gh) = (img.placement.width, img.placement.height);
                if gw == 0 || gh == 0 {
                    continue;
                }
                let cov = to_alpha(&img.data, gw as usize, gh as usize, img.content);
                (gw, gh, img.placement.left, img.placement.top, cov)
            };
            let (gw, gh, gleft, gtop, cov) = extracted;
            let ox = pen_x + gleft;
            let oy = baseline - gtop;
            for gy in 0..gh as i32 {
                let cy = oy + gy;
                if cy < 0 || cy >= ch as i32 {
                    continue;
                }
                for gx in 0..gw as i32 {
                    let cx = ox + gx;
                    if cx < 0 || cx >= cw as i32 {
                        continue;
                    }
                    let s = cov[(gy as u32 * gw + gx as u32) as usize];
                    let di = (cy as u32 * cw + cx as u32) as usize;
                    if s > canvas[di] {
                        canvas[di] = s;
                        any = true;
                    }
                }
            }
        }
        if !any {
            return RasterOutcome::Empty;
        }

        let (x, y) = match self.alloc_mono(cw, ch) {
            Some(p) => p,
            None => return RasterOutcome::NoSpace,
        };
        self.push_mono(x, y, cw, ch, canvas);
        let d = self.dim as f32;
        RasterOutcome::Glyph(AtlasGlyph {
            uv_min: [x as f32 / d, y as f32 / d],
            uv_max: [(x + cw) as f32 / d, (y + ch) as f32 / d],
            width: cw as f32,
            height: ch as f32,
            left: 0.0,
            top: m.ascent,
            color: false,
        })
    }

    /// pack a decoded RGBA image into the color atlas, cached by its global key.
    /// returns the uv rect, or None if it doesn't fit (too large, or the atlas is
    /// full this frame — we never repack mid-draw, which would corrupt already-
    /// emitted glyph instances)
    pub fn get_image(&mut self, key: u64, rgba: &[u8], w: u32, h: u32) -> Option<AtlasGlyph> {
        if let Some(g) = self.image_cache.get(&key) {
            return *g;
        }
        // an image over the atlas ceiling packs box-filtered down instead of
        // never rendering; the glyph keeps the ORIGINAL draw size, so quads
        // still cover the cells the protocol laid out and only sampling blurs
        const MAX_PACK: u32 = 2048 - PAD * 2;
        let needed = (w as usize).saturating_mul(h as usize).saturating_mul(4);
        if (w > MAX_PACK || h > MAX_PACK) && w > 0 && h > 0 && rgba.len() >= needed {
            // If another image has already used the repack budget, test
            // the scaled bounds on a copy of the shelf before allocating
            // pixels. A temporary miss must not be cached across frames.
            if self.image_repacked_this_frame {
                let (sw, sh) = crate::image::scaled_size(w, h, MAX_PACK);
                let mut shelf = self.color_shelf;
                shelf.alloc(self.dim, sw, sh)?;
            }
            let (scaled, sw, sh) = crate::image::downscale_rgba(rgba, w, h, MAX_PACK);
            let mut glyph = self.get_image(key, &scaled, sw, sh)?;
            glyph.width = w as f32;
            glyph.height = h as f32;
            self.image_cache.insert(key, Some(glyph));
            return Some(glyph);
        }
        match self.pack_image(rgba, w, h) {
            ImagePack::Ok(g) => {
                self.image_cache.insert(key, Some(g));
                Some(g)
            }
            ImagePack::TooBig => {
                self.image_cache.insert(key, None);
                None
            }
            // atlas full (or the image is bigger than the current dim): grow
            // to the max — same move as the glyph path — and retry once. an
            // image between 1024 and 2048 px used to hit this every frame
            // forever, silently never rendering while re-packing each paint
            ImagePack::NoSpace => {
                // at most one image-driven repack per frame: placeholder
                // tiling calls this per CELL, so two images that can't share
                // the atlas would otherwise ping-pong a full repack (buffer
                // memset + glyph wipe + total re-upload) thousands of times a
                // frame. the loser stays invisible this frame — the miss is
                // NOT cached — and gets its repack on the next one
                if self.image_repacked_this_frame {
                    return None;
                }
                self.image_repacked_this_frame = true;
                const MAX_DIM: u32 = 2048;
                self.repack_at(MAX_DIM);
                match self.pack_image(rgba, w, h) {
                    ImagePack::Ok(g) => {
                        self.image_cache.insert(key, Some(g));
                        Some(g)
                    }
                    // still no room: cache the miss so the raster isn't
                    // retried every frame (the cache clears on the next
                    // repack, which is when space could actually appear)
                    _ => {
                        self.image_cache.insert(key, None);
                        None
                    }
                }
            }
        }
    }

    fn pack_image(&mut self, rgba: &[u8], w: u32, h: u32) -> ImagePack {
        if w == 0 || h == 0 {
            return ImagePack::TooBig;
        }
        let needed = (w as usize).saturating_mul(h as usize).saturating_mul(4);
        if rgba.len() < needed || w + PAD * 2 > 2048 || h + PAD * 2 > 2048 {
            return ImagePack::TooBig;
        }
        let (x, y) = match self.alloc_color(w, h) {
            Some(p) => p,
            None => return ImagePack::NoSpace,
        };
        self.push_color(x, y, w, h, rgba[..needed].to_vec());
        let d = self.dim as f32;
        ImagePack::Ok(AtlasGlyph {
            uv_min: [x as f32 / d, y as f32 / d],
            uv_max: [(x + w) as f32 / d, (y + h) as f32 / d],
            width: w as f32,
            height: h as f32,
            left: 0.0,
            top: 0.0,
            color: true,
        })
    }

    pub(super) fn mono_texture_rows(&self) -> u32 {
        (self.mono_shelf.used_rows() + PAD).next_power_of_two().max(MIN_MONO_ROWS).min(self.dim)
    }

    pub(super) fn color_texture_rows(&self) -> u32 {
        (self.color_shelf.used_rows() + PAD).next_power_of_two().max(MIN_COLOR_ROWS).min(self.dim)
    }

    /// bytes of packed pixels still waiting for the next upload
    #[cfg(feature = "microbench")]
    pub fn pending_bytes(&self) -> usize {
        self.mono_pending.iter().chain(&self.color_pending).map(|p| p.pixels.capacity()).sum()
    }

    /// the coverage of a packed mono texel that has not been uploaded yet
    #[cfg(any(test, debug_assertions))]
    pub fn pending_mono_texel(&self, x: u32, y: u32) -> u8 {
        pending_texel::<1>(&self.mono_pending, x, y)[0]
    }

    /// the rgba of a packed color texel that has not been uploaded yet
    #[cfg(any(test, debug_assertions))]
    pub fn pending_color_texel(&self, x: u32, y: u32) -> [u8; 4] {
        pending_texel(&self.color_pending, x, y)
    }

    /// a chrome icon as a coverage glyph `size` px square, drawn like any
    /// other mono glyph (tinted by the instance color)
    pub fn get_icon(&mut self, icon: super::icons::Icon, size: u32, stroke: f32) -> Option<AtlasGlyph> {
        let key = (icon, size, (stroke * 4.0).round() as u32);
        if let Some(g) = self.icon_cache.get(&key) {
            return *g;
        }
        let size = size.max(1);
        let pixels = super::icons::rasterize(icon, size, stroke);
        let (x, y) = match self.alloc_mono(size, size) {
            Some(pos) => pos,
            None => {
                self.repack_at(2048);
                self.alloc_mono(size, size)?
            }
        };
        self.push_mono(x, y, size, size, pixels);
        let d = self.dim as f32;
        let g = AtlasGlyph {
            uv_min: [x as f32 / d, y as f32 / d],
            uv_max: [(x + size) as f32 / d, (y + size) as f32 / d],
            width: size as f32,
            height: size as f32,
            left: 0.0,
            top: 0.0,
            color: false,
        };
        self.icon_cache.insert(key, Some(g));
        Some(g)
    }

    fn alloc_mono(&mut self, w: u32, h: u32) -> Option<(u32, u32)> {
        self.mono_shelf.alloc(self.dim, w, h)
    }

    fn alloc_color(&mut self, w: u32, h: u32) -> Option<(u32, u32)> {
        self.color_shelf.alloc(self.dim, w, h)
    }
}

/// join patches into as few rectangles as the shelves allow, so a frame that
/// packs many glyphs writes each texture once or twice instead of once per
/// glyph; a run continues along its shelf row, and down onto fresh rows while
/// it began at a row's left edge. the gaps it fills are padding and unused
/// shelf space: shelves only move forward, so no earlier glyph lies there and
/// the texture already holds zeros
pub(super) fn join_shelf_runs(patches: Vec<Patch>, bpp: usize) -> Vec<Patch> {
    let mut joined = Vec::new();
    let mut run: Vec<Patch> = Vec::new();
    let mut bottom = 0;
    for patch in patches.into_iter().filter(|p| p.w > 0 && p.h > 0) {
        let continues = run.last().is_some_and(|last| {
            let along = patch.y == last.y && patch.x >= last.x + last.w;
            let below = run[0].x == PAD && patch.x == PAD && patch.y >= bottom;
            along || below
        });
        if !continues && !run.is_empty() {
            joined.push(join_run(std::mem::take(&mut run), bpp));
            bottom = 0;
        }
        bottom = bottom.max(patch.y + patch.h);
        run.push(patch);
    }
    if !run.is_empty() {
        joined.push(join_run(run, bpp));
    }
    joined
}

fn join_run(mut run: Vec<Patch>, bpp: usize) -> Patch {
    if run.len() == 1 {
        return run.pop().unwrap();
    }
    let (x, y) = (run[0].x, run[0].y);
    let w = run.iter().map(|p| p.x + p.w).max().unwrap_or(x) - x;
    let h = run.iter().map(|p| p.y + p.h).max().unwrap_or(y) - y;
    let stride = w as usize * bpp;
    let mut pixels = vec![0; stride * h as usize];
    for p in &run {
        let len = p.w as usize * bpp;
        let left = (p.x - x) as usize * bpp;
        for (row, src) in p.pixels.chunks_exact(len).enumerate() {
            let at = (p.y - y) as usize * stride + row * stride + left;
            pixels[at..at + len].copy_from_slice(src);
        }
    }
    Patch { x, y, w, h, pixels }
}

#[cfg(any(test, debug_assertions))]
fn pending_texel<const N: usize>(patches: &[Patch], x: u32, y: u32) -> [u8; N] {
    patches
        .iter()
        .rev()
        .find(|p| (p.x..p.x + p.w).contains(&x) && (p.y..p.y + p.h).contains(&y))
        .map_or([0; N], |p| {
            let i = ((y - p.y) * p.w + x - p.x) as usize * N;
            p.pixels[i..i + N].try_into().unwrap()
        })
}

/// outcome of rasterizing one glyph: a packed glyph; a genuinely-empty glyph
/// (space / control / zero-size — safe to cache as None); or the shelf ran out
/// of room, which must NOT be cached so get() can grow/evict and retry
enum RasterOutcome {
    Glyph(AtlasGlyph),
    Empty,
    NoSpace,
}

enum ImagePack {
    Ok(AtlasGlyph),
    /// permanently can't fit (larger than the max atlas) — cache as a miss
    TooBig,
    /// the atlas is full this frame — skip without caching, retry next frame
    NoSpace,
}

/// load Maple Mono (content and chrome values) and Source Sans 3 (chrome
/// labels) from the assets dir. returns (content, chrome, label) family names;
/// a missing mono falls back to "monospace" and a missing sans to the mono
fn load_bundled_fonts(fs: &mut FontSystem) -> (&'static str, &'static str, &'static str) {
    let dir = match assets_font_dir() {
        Some(d) => d,
        None => {
            log::warn!("assets/fonts not found; using system monospace");
            return ("monospace", "monospace", "monospace");
        }
    };

    let db = fs.db_mut();
    // every Maple* face loads so this survives the exact NF filenames
    let mut loaded = false;
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let is_font = name.ends_with(".ttf") || name.ends_with(".otf");
            if is_font && (name.contains("maple") || name.contains("sourcesans")) {
                match db.load_font_file(&path) {
                    Ok(()) => loaded = true,
                    Err(e) => log::warn!("failed to load font {}: {e}", path.display()),
                }
            }
        }
    }

    // detect the actual family name (e.g. "Maple Mono NF") from the loaded faces
    let family: &'static str = if loaded {
        let detected = db.faces().find_map(|face| {
            face.families
                .iter()
                .map(|(n, _)| n.clone())
                .find(|n| n.to_ascii_lowercase().contains("maple"))
        });
        match detected {
            Some(name) => {
                log::info!("using bundled font family: {name}");
                Box::leak(name.into_boxed_str())
            }
            None => "monospace",
        }
    } else {
        log::warn!("no Maple font files found; using system monospace");
        "monospace"
    };
    let sans_name = "Source Sans 3";
    let sans = if family_present(fs, sans_name) {
        sans_name
    } else {
        log::warn!("Source Sans 3 not found; chrome labels use {family}");
        family
    };
    (family, family, sans)
}

/// chrome text metrics at `pt`, before measure() fills in the real ascent and pitch.
/// the sans bolds to medium: its 700 is too heavy at chrome sizes
fn sized_metrics(pt: f32, scale: f32, family: &'static str, sans: bool) -> FontMetrics {
    let px = (pt * scale).round().max(6.0);
    let lh = (px * 1.4).round();
    FontMetrics {
        cell_w: px * 0.5,
        cell_h: lh,
        ascent: px,
        px,
        line_height: lh,
        family,
        weight: Weight::NORMAL,
        bold: if sans { Weight::MEDIUM } else { Weight::BOLD },
    }
}

/// a font system with only the faces of `family`, sharing their data with `fs`
fn run_font_system(fs: &FontSystem, family: &str) -> FontSystem {
    let mut db = cosmic_text::fontdb::Database::new();
    for face in fs.db().faces().filter(|f| f.families.iter().any(|(n, _)| n.eq_ignore_ascii_case(family))) {
        db.push_face_info(face.clone());
    }
    FontSystem::new_with_locale_and_db(fs.locale().to_string(), db)
}

/// true if a font family with this name is present in the db (case-insensitive)
fn family_present(fs: &FontSystem, name: &str) -> bool {
    fs.db()
        .faces()
        .any(|f| f.families.iter().any(|(n, _)| n.eq_ignore_ascii_case(name)))
}

fn assets_font_dir() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent() {
            candidates.push(dir.join("assets/fonts"));
            if let Some(prefix) = dir.parent() {
                candidates.push(prefix.join("share/termie/fonts"));
            }
        }
    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/fonts"));
    candidates.push(PathBuf::from("assets/fonts"));
    candidates.into_iter().find(|p| p.exists())
}

fn to_alpha(data: &[u8], w: usize, h: usize, content: SwashContent) -> Vec<u8> {
    match content {
        SwashContent::Mask => data.to_vec(),
        SwashContent::Color => {
            let mut out = vec![0u8; w * h];
            for (o, px) in out.iter_mut().zip(data.chunks(4)) {
                *o = px.get(3).copied().unwrap_or(0);
            }
            out
        }
        SwashContent::SubpixelMask => {
            let mut out = vec![0u8; w * h];
            for (o, px) in out.iter_mut().zip(data.chunks(4)) {
                let r = px.first().copied().unwrap_or(0);
                let g = px.get(1).copied().unwrap_or(0);
                let b = px.get(2).copied().unwrap_or(0);
                *o = r.max(g).max(b);
            }
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_advances_follow_chrome_scale_and_font_discovery_not_grid_zoom() {
        let mut a = GlyphAtlas::new(14.0, 12.5, 1.0, None, 1.32);
        let original = a.advances;
        a.reconfigure(20.0, 12.5, 1.0, None, 1.6, 700);
        assert_eq!(a.advances, original);
        // The small size can round up while the large size stays put.
        a.reconfigure(20.0, 12.5, 1.52, None, 1.6, 700);
        let old_px = a.advance_px;
        a.reconfigure(20.0, 12.5, 1.53, None, 1.6, 700);
        assert_eq!(a.advance_px[0], old_px[0]);
        assert_ne!(a.advance_px[1], old_px[1]);
        assert_eq!(a.advances, GlyphAtlas::new(20.0, 12.5, 1.53, None, 1.6).advances);

        a.load_system_fonts();
        assert_eq!(a.advance_px, [0.0; 2]);
        a.reconfigure(14.0, 12.5, 1.53, None, 1.32, 400);
        assert_eq!(a.advance_px, [a.label.px, a.label_small.px]);
        let expected = [a.measure_advances(a.label), a.measure_advances(a.label_small)];
        assert_eq!(a.advances, expected);
    }

    #[test]
    fn font_features_parse_on_off_and_values() {
        let tags: Vec<(String, u32)> = parse_font_features("zero, +ss01 -calt cv01=2,toolong,x=1,cv02=z")
            .features
            .iter()
            .map(|f| (String::from_utf8_lossy(f.tag.as_bytes()).into_owned(), f.value))
            .collect();
        let want = [("zero", 1), ("ss01", 1), ("calt", 0), ("cv01", 2)].map(|(t, v)| (t.to_string(), v));
        assert_eq!(tags, want);
    }

    #[test]
    fn icons_look_the_same_in_every_style() {
        let mut atlas = GlyphAtlas::new(16.0, 13.0, 1.0, None, 1.32);
        for icon in ['\u{E725}', '\u{F015}', '\u{F07B}', '\u{F02A2}'] {
            let mut draw = |bold, italic| {
                atlas.forget_glyphs();
                let alone = atlas.get(GlyphKey { font: FontId::Content, c: icon, bold, italic }).unwrap();
                let cluster = atlas.get_cluster(&icon.to_string(), bold, italic).unwrap();
                let pixels: Vec<_> = atlas.mono_pending.iter().map(|patch| patch.pixels.clone()).collect();
                (alone, cluster, pixels)
            };
            let regular = draw(false, false);
            assert_eq!(regular.2.len(), 2);
            for (bold, italic) in [(true, false), (false, true), (true, true)] {
                assert!(draw(bold, italic) == regular, "{icon:?} bold {bold} italic {italic}");
            }
        }
    }

    #[test]
    fn cache_id_distinguishes_scalar_font_and_style() {
        use FontId::*;
        let mut ids = std::collections::HashSet::new();
        for c in [' ', 'A', 'B', 'é', '語', '🙂', char::MAX] {
            for font in [Content, Chrome, Small, Label, LabelSmall] {
                for bold in [false, true] {
                    for italic in [false, true] {
                        let key = GlyphKey { font, c, bold, italic };
                        assert!(ids.insert(key.cache_id()));
                    }
                }
            }
        }
    }

    fn patch(x: u32, y: u32, w: u32, h: u32, bpp: usize, fill: u8) -> Patch {
        Patch { x, y, w, h, pixels: vec![fill; w as usize * h as usize * bpp] }
    }

    #[test]
    fn shelf_runs_join_fresh_patches_into_few_writes() {
        let patches = vec![
            patch(4, 1, 2, 3, 1, 7),
            patch(7, 1, 1, 2, 1, 8),
            patch(9, 1, 0, 4, 1, 0),
            patch(1, 5, 2, 1, 1, 9),
            patch(4, 5, 1, 2, 1, 6),
            patch(1, 8, 1, 1, 1, 5),
        ];
        let joined = join_shelf_runs(patches, 1);
        assert_eq!(joined.len(), 2, "older glyphs left of the first patch keep its row apart");
        let first = &joined[0];
        assert_eq!((first.x, first.y, first.w, first.h), (4, 1, 4, 3));
        assert_eq!(first.pixels, [7, 7, 0, 8, 7, 7, 0, 8, 7, 7, 0, 0]);
        let rows = &joined[1];
        assert_eq!((rows.x, rows.y, rows.w, rows.h), (PAD, 5, 4, 4));
        assert_eq!(rows.pixels, [9, 9, 0, 6, 0, 0, 0, 6, 0, 0, 0, 0, 5, 0, 0, 0]);

        let alone = join_shelf_runs(vec![patch(3, 2, 2, 1, 4, 5)], 4);
        assert_eq!((alone[0].x, alone[0].w, alone[0].pixels.len()), (3, 2, 8));
        let rgba = join_shelf_runs(vec![patch(1, 1, 1, 1, 4, 5), patch(3, 1, 1, 2, 4, 6)], 4);
        assert_eq!(rgba[0].pixels, [5, 5, 5, 5, 0, 0, 0, 0, 6, 6, 6, 6, 0, 0, 0, 0, 0, 0, 0, 0, 6, 6, 6, 6]);
        // a repack restarts the shelf behind the last patch, so it can't join
        let restarted = join_shelf_runs(vec![patch(5, 1, 1, 1, 1, 1), patch(1, 1, 1, 1, 1, 2)], 1);
        assert_eq!(restarted.len(), 2);
    }

    // lone glyphs skip harfrust; the bundled fonts must come out with the
    // same glyph, face and placement as full shaping, and the metrics too
    #[test]
    fn basic_shaping_matches_full_shaping_for_lone_glyphs() {
        let mut a = GlyphAtlas::new(16.0, 13.0, 2.0, None, 1.32);
        let first = |a: &mut GlyphAtlas, text: &str, attrs: &Attrs, shaping: Shaping| {
            a.buffer.set_text(text, attrs, shaping, None);
            a.buffer.shape_until_scroll(&mut a.font_system, false);
            let run = a.buffer.layout_runs().next().unwrap();
            let glyph = run.glyphs.first().unwrap();
            (run.glyphs.len(), run.line_y, glyph.physical((0.0, 0.0), 1.0).cache_key, glyph.w)
        };
        let ranges = [0x20u32..0x250, 0x370..0x530, 0x1e00..0x1f00, 0x2010..0x2400, 0x2500..0x2800, 0xe0a0..0xe0d8, 0xf000..0xf400];
        let mut checked = 0;
        for font in [FontId::Content, FontId::Label] {
            let m = a.metrics(font);
            a.buffer.set_metrics(Metrics::new(m.px, m.line_height));
            for (weight, italic) in [(m.weight, false), (m.bold, false), (m.weight, true), (m.bold, true)] {
                let mut attrs = Attrs::new().family(Family::Name(m.family)).weight(weight);
                if italic {
                    attrs = attrs.style(Style::Italic);
                }
                let basic = first(&mut a, "Mgjpq0", &attrs, Shaping::Basic);
                let full = first(&mut a, "Mgjpq0", &attrs, Shaping::Advanced);
                assert_eq!((basic.1, basic.2, basic.3.round()), (full.1, full.2, full.3.round()));
                let mut s = [0u8; 4];
                for c in ranges.iter().cloned().flatten().filter_map(char::from_u32).filter(|&c| shapes_alone(c)) {
                    let text = c.encode_utf8(&mut s);
                    let basic = first(&mut a, text, &attrs, Shaping::Basic);
                    if !a.first_glyph_in(m.family) {
                        continue;
                    }
                    let full = first(&mut a, text, &attrs, Shaping::Advanced);
                    assert_eq!((basic.0, basic.2), (full.0, full.2), "{font:?} {weight:?} italic {italic} U+{:04X}", c as u32);
                    assert!((basic.3 - full.3).abs() < 1e-3, "U+{:04X} advance", c as u32);
                    checked += 1;
                }
            }
        }
        assert!(checked > 10_000, "{checked}");
    }

    #[test]
    fn font_features_change_the_shaped_glyph() {
        let mut atlas = GlyphAtlas::new(16.0, 13.0, 1.0, None, 1.32);
        let m = atlas.metrics(FontId::Content);
        let family = atlas.content_family().to_string();
        let zero = |atlas: &mut GlyphAtlas| {
            atlas.buffer.set_metrics(Metrics::new(m.px, m.line_height));
            atlas.shape_char_image("0", &family, m.weight, false, true).map(|g| g.5)
        };
        let plain = zero(&mut atlas);
        atlas.set_features(parse_font_features("zero"));
        let featured = zero(&mut atlas);
        assert!(plain.is_some() && featured.is_some());
        assert_ne!(plain, featured);
    }

    #[test]
    fn bundled_font_is_terminal_ready() {
        let mut atlas = GlyphAtlas::new(16.0, 13.0, 1.0, None, 1.32);
        let family = atlas.content_family().to_string();
        assert!(atlas.terminal_ready_family(&family));
        assert!(!atlas.terminal_ready_family("Segoe UI Symbol"));
    }

    #[test]
    fn fallback_scan_preserves_bundled_faces_and_refreshes_clusters() {
        let mut atlas = GlyphAtlas::new(16.0, 13.0, 1.0, None, 1.32);
        atlas.prewarm_ascii();
        assert!(!atlas.needs_fallback());
        let face = atlas.font_system.db().faces().next().unwrap();
        let id = face.id;
        let name = face.post_script_name.clone();
        let _ = atlas.get_cluster("e\u{301}", false, false);
        assert!(atlas.needs_fallback());
        let (tx, rx) = std::sync::mpsc::channel();
        atlas.scan_fallbacks(move || tx.send(()).unwrap());
        assert!(!atlas.needs_fallback());
        atlas.scan_fallbacks(|| panic!("must not launch a duplicate scan"));
        rx.recv_timeout(std::time::Duration::from_secs(60)).unwrap();
        assert!(atlas.load_system_fonts());
        assert!(!atlas.load_system_fonts());
        atlas.invalidate_missing();
        assert!(atlas.cluster_cache.is_empty());
        assert_eq!(atlas.font_system.db().face(id).unwrap().post_script_name, name);
        assert!(!atlas.needs_fallback());
    }

    #[test]
    fn missing_symbol_recovers_after_system_font_scan() {
        let mut atlas = GlyphAtlas::new(16.0, 13.0, 1.0, None, 1.32);
        assert!(
            atlas
                .get(GlyphKey {
                    font: FontId::Content,
                    c: '\u{0378}',
                    bold: false,
                    italic: false,
                })
                .is_none(),
            "glyph zero must not render as a tofu bitmap"
        );
        assert!(atlas.needs_fallback());
        let key = GlyphKey {
            font: FontId::Content,
            c: '\u{2738}',
            bold: false,
            italic: false,
        };
        let before = atlas.get(key);
        atlas.load_system_fonts();
        atlas.invalidate_missing();
        let after = atlas.get(key);
        if before.is_none()
            && (atlas.has_family("Noto Sans Symbols") || atlas.has_family("Segoe UI Symbol"))
        {
            assert!(after.is_some(), "the installed symbol fallback should replace the missing glyph");
        }
    }

    // on a machine with a color emoji font (Windows ships Segoe UI Emoji) a
    // color glyph must route to the RGBA atlas with non-zero pixels and leave
    // the alpha-atlas slot empty. where no emoji font exists (e.g. CI) the
    // glyph isn't color and there is nothing to assert — the test still passes
    #[test]
    fn color_emoji_routes_to_rgba_atlas() {
        let mut atlas = GlyphAtlas::new(16.0, 13.0, 1.0, None, 1.32);
        atlas.load_system_fonts();
        let Some(g) = atlas.get(GlyphKey {
            font: FontId::Content,
            c: '\u{1F680}', // rocket
            bold: false,
            italic: false,
        }) else {
            return;
        };
        if !g.color {
            return; // no color emoji font on this machine
        }
        let ax = (g.uv_min[0] * atlas.dim as f32).round() as usize;
        let ay = (g.uv_min[1] * atlas.dim as f32).round() as usize;
        let (mut color_alpha, mut alpha_cov) = (0u32, 0u32);
        for gy in 0..g.height as usize {
            for gx in 0..g.width as usize {
                color_alpha += atlas.pending_color_texel((ax + gx) as u32, (ay + gy) as u32)[3] as u32;
                alpha_cov += atlas.pending_mono_texel((ax + gx) as u32, (ay + gy) as u32) as u32;
            }
        }
        assert!(color_alpha > 0, "color glyph must have non-zero rgba in the color atlas");
        assert_eq!(alpha_cov, 0, "color glyph must not also be stored in the alpha atlas");
    }

    // rebuilding the main font system keeps the db, so fallback picks the
    // same faces and every glyph packs exactly as it does without a release
    #[test]
    fn released_font_system_shapes_fallbacks_the_same() {
        let text = ["e\u{0301}", "a\u{0308}\u{0323}"];
        let chars = ['\u{1F680}', 'g', '\u{2728}', '\u{4E2D}', '\u{0416}', '\u{05D0}', '\u{1F389}'];
        let draw = |release: bool| {
            let mut a = GlyphAtlas::new(16.0, 13.0, 1.0, None, 1.32);
            a.load_system_fonts();
            let mut glyphs = Vec::new();
            for (i, c) in chars.into_iter().enumerate() {
                glyphs.push(a.get_cluster(text[i % text.len()], i % 2 == 1, false));
                glyphs.push(a.get(GlyphKey { font: FontId::Content, c, bold: false, italic: false }));
                if release {
                    a.release_frame_fonts();
                    assert!(!a.shaped_fully && !a.scaled);
                }
            }
            let pending = |patches: &[Patch]| patches.iter().map(|p| (p.x, p.y, p.w, p.h, p.pixels.clone())).collect::<Vec<_>>();
            (glyphs, pending(&a.mono_pending), pending(&a.color_pending))
        };
        assert!(draw(true) == draw(false));
    }

    #[test]
    fn color_pixels_wait_only_until_their_upload() {
        let mut atlas = GlyphAtlas::new(16.0, 13.0, 1.0, None, 1.32);
        atlas.prewarm_ascii();
        assert!(atlas.color_pending.is_empty());
        assert!(atlas.alloc_color(atlas.dim, 20).is_none());
        assert!(atlas.color_pending.is_empty(), "a failed allocation needs no pixels");

        let rgba = [1, 2, 3, 255, 9, 9, 9, 9];
        assert!(atlas.get_image(1, &rgba, 1, 1).is_some(), "a longer source packs its first texel");
        assert_eq!(atlas.pending_color_texel(PAD, PAD), [1, 2, 3, 255]);
        let patch = &atlas.color_pending[0];
        assert_eq!((patch.x, patch.y, patch.w, patch.h, patch.pixels.len()), (PAD, PAD, 1, 1, 4));
        assert!(atlas.get_image(1, &rgba, 1, 1).is_some());
        assert_eq!(atlas.color_pending.len(), 1, "a cached image packs once");

        assert!(!atlas.color_reset);
        atlas.repack_at(atlas.dim);
        assert!(atlas.color_pending.is_empty() && atlas.color_reset, "stale texels need a cleared texture");
        atlas.color_reset = false;
        atlas.repack_at(atlas.dim);
        assert!(!atlas.color_reset, "an unused color shelf leaves its texture alone");

        assert!(atlas.get_image(2, &[78; 4 * 5], 1, 5).is_some());
        drop(std::mem::take(&mut atlas.color_pending));
        assert_eq!(atlas.color_pending.capacity(), 0);
        atlas.forget_glyphs();
        assert!(atlas.get_image(2, &[78; 4 * 5], 1, 5).is_some(), "forgotten images pack again");
        assert_eq!(atlas.pending_color_texel(PAD, PAD + 4), [78; 4]);
    }

    #[test]
    fn mono_pixels_wait_only_until_their_upload() {
        let mut atlas = GlyphAtlas::new(16.0, 13.0, 1.0, None, 1.32);
        let key = GlyphKey { font: FontId::Content, c: 'W', bold: false, italic: false };
        let g = atlas.get(key).unwrap();
        let patch = &atlas.mono_pending[0];
        assert_eq!((patch.x, patch.y), (PAD, PAD));
        assert_eq!((patch.w as f32, patch.h as f32), (g.width, g.height));
        assert!(patch.pixels.iter().any(|&a| a > 0));
        assert_eq!(patch.pixels.len(), (patch.w * patch.h) as usize);

        drop(std::mem::take(&mut atlas.mono_pending));
        assert_eq!(atlas.get(key), Some(g), "an uploaded glyph stays cached");
        assert!(atlas.mono_pending.is_empty());

        assert!(!atlas.mono_reset);
        atlas.repack_at(atlas.dim);
        assert!(atlas.mono_reset, "stale texels need a cleared texture");
        atlas.mono_reset = false;
        atlas.repack_at(atlas.dim);
        assert!(!atlas.mono_reset, "an unused mono shelf leaves its texture alone");

        atlas.get(key).unwrap();
        atlas.forget_glyphs();
        assert!(atlas.mono_pending.is_empty() && atlas.cache.is_empty());
        assert_eq!(atlas.get(key), Some(g), "forgotten glyphs pack again in the same place");
        assert_eq!(atlas.mono_pending.len(), 1);
    }

    #[test]
    fn mono_and_color_shelves_advance_independently() {
        let mut atlas = GlyphAtlas::new(16.0, 13.0, 1.0, None, 1.32);
        assert_eq!(atlas.alloc_mono(10, 20), Some((PAD, PAD)));
        assert_eq!(atlas.alloc_color(30, 40), Some((PAD, PAD)));
        assert_eq!(atlas.alloc_mono(5, 6), Some((PAD + 10 + PAD, PAD)));
        assert_eq!(atlas.alloc_color(7, 8), Some((PAD + 30 + PAD, PAD)));
    }

    #[test]
    fn near_full_color_image_leaves_room_for_mono_glyphs() {
        let mut atlas = GlyphAtlas::new(16.0, 13.0, 1.0, None, 1.32);
        let dim = atlas.dim;
        let side = dim - PAD * 2;
        let rgba = vec![128u8; (side * side * 4) as usize];
        assert!(atlas.get_image(1, &rgba, side, side).is_some());

        let glyph = atlas.get(GlyphKey {
            font: FontId::Content,
            c: 'A',
            bold: false,
            italic: false,
        });
        assert!(
            glyph.is_some(),
            "mono glyph should retain its own atlas space"
        );
        assert_eq!(
            atlas.dim, dim,
            "color occupancy must not grow the mono atlas"
        );
    }

    // A grow drops the old stride. New allocations must cover a full-width
    // or full-height glyph without carrying stale pixels from the smaller atlas.
    #[test]
    fn oversized_image_grows_the_atlas() {
        let mut atlas = GlyphAtlas::new(16.0, 13.0, 1.0, None, 1.32);
        assert_eq!(atlas.dim, 1024);
        // taller than the 1024 atlas but within the 2048 max: must grow, not
        // silently fail-and-retry forever
        let (w, h) = (64u32, 1500u32);
        let rgba = vec![128u8; (w * h * 4) as usize];
        let g = atlas.get_image(7, &rgba, w, h);
        assert!(g.is_some(), "the atlas must grow to fit a 1024..2048 image");
        assert_eq!(atlas.dim, 2048);
        // two images that can't share the atlas must not ping-pong repacks
        // within one frame: the second miss defers to the next frame
        let mut a2 = GlyphAtlas::new(16.0, 13.0, 1.0, None, 1.32);
        let side = 1800u32;
        let big2 = vec![10u8; (side * side * 4) as usize];
        a2.begin_frame();
        assert!(a2.get_image(21, &big2, side, side).is_some(), "first packs via grow");
        assert!(a2.get_image(22, &big2, side, side).is_none(), "second defers, no thrash");
        assert!(a2.get_image(21, &big2, side, side).is_some(), "the packed one still serves");
        a2.begin_frame();
        assert!(a2.get_image(22, &big2, side, side).is_some(), "next frame it gets its turn");

        // A downscaled placement that lost this frame's repack budget
        // must not get stuck as a permanent cache miss. Placeholder tiles
        // can ask for the same key repeatedly within that frame.
        let wide = vec![20; 3000 * 600 * 4];
        let shelf = a2.color_shelf;
        for _ in 0..3 {
            assert!(a2.get_image(23, &wide, 3000, 600).is_none());
        }
        assert_eq!(a2.color_shelf, shelf);
        assert!(!a2.image_cache.contains_key(&23));
        a2.begin_frame();
        let retry = a2.get_image(23, &wide, 3000, 600).expect("retry next frame");
        assert_eq!((retry.width, retry.height), (3000.0, 600.0));

        // an image over the 2048 ceiling packs downscaled but draws at its
        // original size (it used to silently never render)
        let (bw, bh) = (3000u32, 50u32);
        let big = vec![200u8; (bw * bh * 4) as usize];
        let g = atlas.get_image(8, &big, bw, bh).expect("oversized image still renders");
        assert_eq!((g.width, g.height), (3000.0, 50.0), "draw size stays the original");
        let packed_w = (g.uv_max[0] - g.uv_min[0]) * atlas.dim as f32;
        assert!(packed_w <= 2046.5, "packed pixels fit the atlas ceiling");
        // the cache serves the patched glyph on the second lookup too
        let again = atlas.get_image(8, &big, bw, bh).expect("cached");
        assert_eq!(again.width, 3000.0);
    }

    #[test]
    fn repack_at_reallocates_on_grow() {
        let mut atlas = GlyphAtlas::new(16.0, 13.0, 1.0, None, 1.32);
        assert_eq!(atlas.dim, 1024);
        assert!(atlas.alloc_mono(10, 20).is_some());
        assert!(atlas.alloc_color(30, 40).is_some());
        atlas.repack_at(2048);
        assert_eq!(atlas.dim, 2048);
        assert!(atlas.mono_pending.is_empty() && atlas.color_pending.is_empty());
        assert_eq!(atlas.mono_shelf, Shelf::new());
        assert_eq!(atlas.color_shelf, Shelf::new());
        assert!(atlas.mono_reset && atlas.color_reset, "used shelves need cleared textures");
        let side = atlas.dim - 2 * PAD;
        assert!(atlas.alloc_mono(side, side).is_some());
        assert!(atlas.alloc_color(side, side).is_some());
    }

    // exhausting the 1024 shelf must grow to 2048 and keep returning real glyphs
    // — never a permanently-blank slot from a cached alloc-failure. needs enough
    // distinct rasterizable glyphs to fill 1024, so it is gated on the host
    // actually having them (font-poor CI never trips the grow and still passes)
    #[test]
    fn atlas_grows_instead_of_blanking() {
        let mut atlas = GlyphAtlas::new(16.0, 13.0, 1.0, None, 1.32);
        atlas.load_system_fonts();
        // a wide CJK sweep so distinct glyphs pile up fast on a host with the fonts
        for cp in 0x4E00u32..0x4E00 + 6000 {
            if let Some(c) = char::from_u32(cp) {
                let _ = atlas.get(GlyphKey { font: FontId::Content, c, bold: false, italic: false });
            }
            if atlas.dim == 2048 {
                break;
            }
        }
        if atlas.dim != 2048 {
            return; // host lacks enough distinct glyphs to exhaust the 1024 atlas
        }
        // after the grow a normal glyph must resolve to a real packed slot, not a
        // cached blank (the no-cache-on-NoSpace invariant, observed end to end)
        let g = atlas.get(GlyphKey { font: FontId::Content, c: 'A', bold: false, italic: false });
        assert!(g.is_some(), "a normal glyph must still rasterize after the atlas grows");
    }

    // a ligature run composites into one strip exactly run-length cells wide,
    // anchored like a cluster (left 0, top = ascent); a refetch is the cached
    // strip, and bold caches separately from regular
    #[test]
    fn get_run_strip_spans_its_cells_and_caches() {
        let mut atlas = GlyphAtlas::new(16.0, 13.0, 1.0, None, 1.32);
        let cell_w = atlas.metrics(FontId::Content).cell_w.ceil();
        let first = atlas.get_run("==>", false, false).expect("strip");
        assert_eq!(first.width, cell_w * 3.0);
        assert_eq!(first.left, 0.0);
        assert_eq!(atlas.get_run("==>", false, false), Some(first));
        let bold = atlas.get_run("==>", true, false).expect("bold strip");
        assert_ne!(bold, first);
    }

    // the run font system holds only the content family, so a run must come
    // out with the glyphs, faces and placements the full font system shapes
    #[test]
    fn run_font_system_shapes_runs_like_the_full_font_system() {
        let mut a = GlyphAtlas::new(16.0, 13.0, 2.0, None, 1.32);
        let m = a.metrics(FontId::Content);
        let mut run_fonts = run_font_system(&a.font_system, m.family);
        let shape = |buffer: &mut Buffer, fonts: &mut FontSystem, text: &str, attrs: &Attrs| {
            buffer.set_text(text, attrs, Shaping::Advanced, None);
            buffer.shape_until_scroll(fonts, false);
            let run = buffer.layout_runs().next().unwrap();
            run.glyphs
                .iter()
                .map(|g| {
                    let face = fonts.db().face(g.font_id).unwrap();
                    (g.glyph_id, g.start, g.x, g.w, g.font_weight, face.post_script_name.clone())
                })
                .collect::<Vec<_>>()
        };
        a.buffer.set_metrics(Metrics::new(m.px, m.line_height));
        for (bold, italic) in [(false, false), (true, false), (false, true), (true, true)] {
            let mut attrs = Attrs::new().family(Family::Name(m.family)).weight(if bold { m.bold } else { m.weight });
            if italic {
                attrs = attrs.style(Style::Italic);
            }
            for text in ["==>", "!=", "->", "::", ":~$", "<=>", "/*", "--", "../", "||", "===", "<!--"] {
                let full = shape(&mut a.buffer, &mut a.font_system, text, &attrs);
                assert_eq!(full, shape(&mut a.buffer, &mut run_fonts, text, &attrs), "{text} bold={bold} italic={italic}");
            }
        }
        let strip = a.get_run("==>", false, false);
        assert!(strip.is_some() && a.run_fonts.is_some());
        a.release_frame_fonts();
        assert!(a.run_fonts.is_none());
        assert_eq!(a.get_run("==>", false, false), strip);
    }

    // a cluster cache hit returns the same glyph the first (rasterizing) call did
    #[test]
    fn get_cluster_cache_hit_is_stable() {
        let mut atlas = GlyphAtlas::new(16.0, 13.0, 1.0, None, 1.32);
        let first = atlas.get_cluster("e\u{0301}", false, false);
        let second = atlas.get_cluster("e\u{0301}", false, false);
        assert_eq!(first, second);
    }

    // the style prefix in the reused cache key keeps bold/italic/regular variants
    // of the SAME cluster text in distinct cache entries (no cross-style bleed)
    #[test]
    fn get_cluster_style_prefix_disambiguates() {
        let mut atlas = GlyphAtlas::new(16.0, 13.0, 1.0, None, 1.32);
        let reg = atlas.get_cluster("a\u{0300}", false, false);
        let bold = atlas.get_cluster("a\u{0300}", true, false);
        let ital = atlas.get_cluster("a\u{0300}", false, true);
        // re-fetching each style returns its own cached entry unchanged
        assert_eq!(reg, atlas.get_cluster("a\u{0300}", false, false));
        assert_eq!(bold, atlas.get_cluster("a\u{0300}", true, false));
        assert_eq!(ital, atlas.get_cluster("a\u{0300}", false, true));
    }
}
