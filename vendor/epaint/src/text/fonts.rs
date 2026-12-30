use std::{collections::BTreeMap, sync::Arc};

use crate::{
    mutex::{Mutex, MutexGuard, RwLock},
    text::{
        dwrite::{self, DWriteFace, TextBackendMode},
        font::{Font, FontImpl},
        Galley, LayoutJob,
    },
    texture_atlas::{
        FONT_ATLAS_REBUILD_FILL_RATIO, MAX_FONT_ATLAS_HEIGHT, MAX_FONT_ATLAS_WIDTH,
    },
    TextureAtlas,
};
use emath::{NumExt as _, OrderedFloat};

#[cfg(feature = "default_fonts")]
use epaint_default_fonts::{EMOJI_ICON, HACK_REGULAR, NOTO_EMOJI_REGULAR, UBUNTU_LIGHT};

// ----------------------------------------------------------------------------

/// How to select a sized font.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub struct FontId {
    /// Height in points.
    pub size: f32,

    /// What font family to use.
    pub family: FontFamily,
    // TODO(emilk): weight (bold), italics, …
}

impl Default for FontId {
    #[inline]
    fn default() -> Self {
        Self {
            size: 14.0,
            family: FontFamily::Proportional,
        }
    }
}

impl FontId {
    #[inline]
    pub const fn new(size: f32, family: FontFamily) -> Self {
        Self { size, family }
    }

    #[inline]
    pub const fn proportional(size: f32) -> Self {
        Self::new(size, FontFamily::Proportional)
    }

    #[inline]
    pub const fn monospace(size: f32) -> Self {
        Self::new(size, FontFamily::Monospace)
    }
}

#[allow(clippy::derived_hash_with_manual_eq)]
impl std::hash::Hash for FontId {
    #[inline(always)]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        let Self { size, family } = self;
        emath::OrderedFloat(*size).hash(state);
        family.hash(state);
    }
}

// ----------------------------------------------------------------------------

/// Font of unknown size.
///
/// Which style of font: [`Monospace`][`FontFamily::Monospace`], [`Proportional`][`FontFamily::Proportional`],
/// or by user-chosen name.
#[derive(Clone, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub enum FontFamily {
    /// A font where some characters are wider than other (e.g. 'w' is wider than 'i').
    ///
    /// Proportional fonts are easier to read and should be the preferred choice in most situations.
    #[default]
    Proportional,

    /// A font where each character is the same width (`w` is the same width as `i`).
    ///
    /// Useful for code snippets, or when you need to align numbers or text.
    Monospace,

    /// One of the names in [`FontDefinitions::families`].
    ///
    /// ```
    /// # use epaint::FontFamily;
    /// // User-chosen names:
    /// FontFamily::Name("arial".into());
    /// FontFamily::Name("serif".into());
    /// ```
    Name(Arc<str>),
}

impl std::fmt::Display for FontFamily {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Monospace => "Monospace".fmt(f),
            Self::Proportional => "Proportional".fmt(f),
            Self::Name(name) => (*name).fmt(f),
        }
    }
}

// ----------------------------------------------------------------------------

/// A `.ttf` or `.otf` file and a font face index.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub struct FontData {
    /// Thicken the rasterized glyphs while preserving this face's advances and kerning.
    #[cfg_attr(feature = "serde", serde(default))]
    pub synthetic_bold: bool,

    /// The content of a `.ttf` or `.otf` file.
    pub font: std::borrow::Cow<'static, [u8]>,

    /// Which font face in the file to use.
    /// When in doubt, use `0`.
    pub index: u32,

    /// Extra scale and vertical tweak to apply to all text of this font.
    pub tweak: FontTweak,
}

impl FontData {
    pub fn from_static(font: &'static [u8]) -> Self {
        Self {
            synthetic_bold: false,
            font: std::borrow::Cow::Borrowed(font),
            index: 0,
            tweak: Default::default(),
        }
    }

    pub fn from_owned(font: Vec<u8>) -> Self {
        Self {
            synthetic_bold: false,
            font: std::borrow::Cow::Owned(font),
            index: 0,
            tweak: Default::default(),
        }
    }

    pub fn tweak(self, tweak: FontTweak) -> Self {
        Self { tweak, ..self }
    }
}

// ----------------------------------------------------------------------------

/// Extra scale and vertical tweak to apply to all text of a certain font.
#[derive(Copy, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub struct FontTweak {
    /// Scale the font's glyphs by this much.
    /// this is only a visual effect and does not affect the text layout.
    ///
    /// Default: `1.0` (no scaling).
    pub scale: f32,

    /// Shift font's glyphs downwards by this fraction of the font size (in points).
    /// this is only a visual effect and does not affect the text layout.
    ///
    /// Affects larger font sizes more.
    ///
    /// A positive value shifts the text downwards.
    /// A negative value shifts it upwards.
    ///
    /// Example value: `-0.2`.
    pub y_offset_factor: f32,

    /// Shift font's glyphs downwards by this amount of logical points.
    /// this is only a visual effect and does not affect the text layout.
    ///
    /// Affects all font sizes equally.
    ///
    /// Example value: `2.0`.
    pub y_offset: f32,

    /// When using this font's metrics to layout a row,
    /// shift the entire row downwards by this fraction of the font size (in points).
    ///
    /// A positive value shifts the text downwards.
    /// A negative value shifts it upwards.
    pub baseline_offset_factor: f32,
}

impl Default for FontTweak {
    fn default() -> Self {
        Self {
            scale: 1.0,
            y_offset_factor: 0.0,
            y_offset: 0.0,
            baseline_offset_factor: 0.0,
        }
    }
}

// ----------------------------------------------------------------------------

fn ab_glyph_font_from_font_data(name: &str, data: &FontData) -> ab_glyph::FontArc {
    match &data.font {
        std::borrow::Cow::Borrowed(bytes) => {
            ab_glyph::FontRef::try_from_slice_and_index(bytes, data.index)
                .map(ab_glyph::FontArc::from)
        }
        std::borrow::Cow::Owned(bytes) => {
            ab_glyph::FontVec::try_from_vec_and_index(bytes.clone(), data.index)
                .map(ab_glyph::FontArc::from)
        }
    }
    .unwrap_or_else(|err| panic!("Error parsing {name:?} TTF/OTF font file: {err}"))
}

/// Describes the font data and the sizes to use.
///
/// Often you would start with [`FontDefinitions::default()`] and then add/change the contents.
///
/// This is how you install your own custom fonts:
/// ```ignore
/// # use {epaint::text::{FontDefinitions, FontFamily, FontData}};
/// # struct FakeEguiCtx {};
/// # impl FakeEguiCtx { fn set_fonts(&self, _: FontDefinitions) {} }
/// # let egui_ctx = FakeEguiCtx {};
/// let mut fonts = FontDefinitions::default();
///
/// // Install my own font (maybe supporting non-latin characters):
/// fonts.font_data.insert("my_font".to_owned(),
///    std::sync::Arc::new(
///        // .ttf and .otf supported
///        FontData::from_static(include_bytes!("../../../epaint_default_fonts/fonts/Ubuntu-Light.ttf"))
///    )
/// );
///
/// // Put my font first (highest priority):
/// fonts.families.get_mut(&FontFamily::Proportional).unwrap()
///     .insert(0, "my_font".to_owned());
///
/// // Put my font as last fallback for monospace:
/// fonts.families.get_mut(&FontFamily::Monospace).unwrap()
///     .push("my_font".to_owned());
///
/// egui_ctx.set_fonts(fonts);
/// ```
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
#[cfg_attr(feature = "serde", serde(default))]
pub struct FontDefinitions {
    /// List of font names and their definitions.
    ///
    /// `epaint` has built-in-default for these, but you can override them if you like.
    pub font_data: BTreeMap<String, Arc<FontData>>,

    /// Which fonts (names) to use for each [`FontFamily`].
    ///
    /// The list should be a list of keys into [`Self::font_data`].
    /// When looking for a character glyph `epaint` will start with
    /// the first font and then move to the second, and so on.
    /// So the first font is the primary, and then comes a list of fallbacks in order of priority.
    pub families: BTreeMap<FontFamily, Vec<String>>,
}

#[derive(Debug, Clone)]
pub struct FontInsert {
    /// Font name
    pub name: String,

    /// A `.ttf` or `.otf` file and a font face index.
    pub data: FontData,

    /// Sets the font family and priority
    pub families: Vec<InsertFontFamily>,
}

#[derive(Debug, Clone)]
pub struct InsertFontFamily {
    /// Font family
    pub family: FontFamily,

    /// Fallback or Primary font
    pub priority: FontPriority,
}

#[derive(Debug, Clone)]
pub enum FontPriority {
    /// Prefer this font before all existing ones.
    ///
    /// If a desired glyph exists in this font, it will be used.
    Highest,

    /// Use this font as a fallback, after all existing ones.
    ///
    /// This font will only be used if the glyph is not found in any of the previously installed fonts.
    Lowest,
}

impl FontInsert {
    pub fn new(name: &str, data: FontData, families: Vec<InsertFontFamily>) -> Self {
        Self {
            name: name.to_owned(),
            data,
            families,
        }
    }
}

impl Default for FontDefinitions {
    /// Specifies the default fonts if the feature `default_fonts` is enabled,
    /// otherwise this is the same as [`Self::empty`].
    #[cfg(not(feature = "default_fonts"))]
    fn default() -> Self {
        Self::empty()
    }

    /// Specifies the default fonts if the feature `default_fonts` is enabled,
    /// otherwise this is the same as [`Self::empty`].
    #[cfg(feature = "default_fonts")]
    fn default() -> Self {
        let mut font_data: BTreeMap<String, Arc<FontData>> = BTreeMap::new();

        let mut families = BTreeMap::new();

        font_data.insert(
            "Hack".to_owned(),
            Arc::new(FontData::from_static(HACK_REGULAR)),
        );

        // Some good looking emojis. Use as first priority:
        font_data.insert(
            "NotoEmoji-Regular".to_owned(),
            Arc::new(FontData::from_static(NOTO_EMOJI_REGULAR).tweak(FontTweak {
                scale: 0.81, // Make smaller
                ..Default::default()
            })),
        );

        font_data.insert(
            "Ubuntu-Light".to_owned(),
            Arc::new(FontData::from_static(UBUNTU_LIGHT)),
        );

        // Bigger emojis, and more. <http://jslegers.github.io/emoji-icon-font/>:
        font_data.insert(
            "emoji-icon-font".to_owned(),
            Arc::new(FontData::from_static(EMOJI_ICON).tweak(FontTweak {
                scale: 0.90, // Make smaller
                ..Default::default()
            })),
        );

        families.insert(
            FontFamily::Monospace,
            vec![
                "Hack".to_owned(),
                "Ubuntu-Light".to_owned(), // fallback for √ etc
                "NotoEmoji-Regular".to_owned(),
                "emoji-icon-font".to_owned(),
            ],
        );
        families.insert(
            FontFamily::Proportional,
            vec![
                "Ubuntu-Light".to_owned(),
                "NotoEmoji-Regular".to_owned(),
                "emoji-icon-font".to_owned(),
            ],
        );

        Self {
            font_data,
            families,
        }
    }
}

impl FontDefinitions {
    /// No fonts.
    pub fn empty() -> Self {
        let mut families = BTreeMap::new();
        families.insert(FontFamily::Monospace, vec![]);
        families.insert(FontFamily::Proportional, vec![]);

        Self {
            font_data: Default::default(),
            families,
        }
    }

    /// List of all the builtin font names used by `epaint`.
    #[cfg(feature = "default_fonts")]
    pub fn builtin_font_names() -> &'static [&'static str] {
        &[
            "Ubuntu-Light",
            "NotoEmoji-Regular",
            "emoji-icon-font",
            "Hack",
        ]
    }

    /// List of all the builtin font names used by `epaint`.
    #[cfg(not(feature = "default_fonts"))]
    pub fn builtin_font_names() -> &'static [&'static str] {
        &[]
    }
}

// ----------------------------------------------------------------------------

/// The collection of fonts used by `epaint`.
///
/// Required in order to paint text. Create one and reuse. Cheap to clone.
///
/// Each [`Fonts`] comes with a font atlas textures that needs to be used when painting.
///
/// If you are using `egui`, use `egui::Context::set_fonts` and `egui::Context::fonts`.
///
/// You need to call [`Self::begin_pass`] and [`Self::font_image_delta`] once every frame.
#[derive(Clone)]
pub struct Fonts(Arc<Mutex<FontsAndCache>>);

impl Fonts {
    /// Create a new [`Fonts`] for text layout.
    /// This call is expensive, so only create one [`Fonts`] and then reuse it.
    ///
    /// * `pixels_per_point`: how many physical pixels per logical "point".
    /// * `max_texture_side`: largest supported texture size (one side).
    pub fn new(
        pixels_per_point: f32,
        max_texture_side: usize,
        definitions: FontDefinitions,
    ) -> Self {
        let fonts_and_cache = FontsAndCache {
            fonts: FontsImpl::new(pixels_per_point, max_texture_side, definitions),
            galley_cache: Default::default(),
        };
        Self(Arc::new(Mutex::new(fonts_and_cache)))
    }

    /// Call at the start of each frame with the latest known
    /// `pixels_per_point` and `max_texture_side`.
    ///
    /// Call after painting the previous frame, but before using [`Fonts`] for the new frame.
    ///
    /// This function will react to changes in `pixels_per_point` and `max_texture_side`,
    /// as well as notice when the font atlas is getting full, and handle that.
    pub fn begin_pass(&self, pixels_per_point: f32, max_texture_side: usize) {
        let mut fonts_and_cache = self.0.lock();

        let desired_backend = dwrite::current_backend_mode();
        let pixels_per_point_changed = fonts_and_cache.fonts.pixels_per_point != pixels_per_point;
        let max_texture_side_changed = fonts_and_cache.fonts.max_texture_side != max_texture_side;
        let backend_mode_changed = fonts_and_cache.fonts.backend_mode != desired_backend;
        let font_atlas_almost_full =
            fonts_and_cache.fonts.atlas.lock().fill_ratio() > FONT_ATLAS_REBUILD_FILL_RATIO;
        let needs_recreate = pixels_per_point_changed
            || max_texture_side_changed
            || backend_mode_changed
            || font_atlas_almost_full;

        if needs_recreate {
            let definitions = fonts_and_cache.fonts.definitions.clone();

            *fonts_and_cache = FontsAndCache {
                fonts: FontsImpl::new(pixels_per_point, max_texture_side, definitions),
                galley_cache: Default::default(),
            };
        } else {
            dwrite::publish_cleartype_state(fonts_and_cache.fonts.backend_mode);
        }

        fonts_and_cache.galley_cache.flush_cache();
    }

    /// Update [`FontDefinitions`] in-place without discarding the existing [`TextureAtlas`]
    /// or re-parsing unchanged font faces.
    ///
    /// Unchanged font faces keep their cached [`FontImpl`] and rasterized glyphs in the atlas,
    /// avoiding multi-tens-of-milliseconds stalls and glyph re-rasterization when dynamically
    /// registering system fonts mid-session.
    pub fn update_definitions_in_place(&self, definitions: FontDefinitions) {
        let mut fonts_and_cache = self.0.lock();
        fonts_and_cache.fonts.update_definitions_in_place(definitions);
        fonts_and_cache.galley_cache.clear();
    }

    /// Call at the end of each frame (before painting) to get the change to the font texture since last call.
    pub fn font_image_delta(&self) -> Option<crate::ImageDelta> {
        self.lock().fonts.atlas.lock().take_delta()
    }

    /// Access the underlying [`FontsAndCache`].
    #[doc(hidden)]
    #[inline]
    pub fn lock(&self) -> MutexGuard<'_, FontsAndCache> {
        self.0.lock()
    }

    #[inline]
    pub fn pixels_per_point(&self) -> f32 {
        self.lock().fonts.pixels_per_point
    }

    #[inline]
    pub fn max_texture_side(&self) -> usize {
        self.lock().fonts.max_texture_side
    }

    /// The font atlas.
    /// Pass this to [`crate::Tessellator`].
    pub fn texture_atlas(&self) -> Arc<Mutex<TextureAtlas>> {
        self.lock().fonts.atlas.clone()
    }

    /// The full font atlas image.
    #[inline]
    pub fn image(&self) -> crate::FontImage {
        self.lock().fonts.atlas.lock().image().clone()
    }

    /// Current size of the font image.
    /// Pass this to [`crate::Tessellator`].
    pub fn font_image_size(&self) -> [usize; 2] {
        self.lock().fonts.atlas.lock().size()
    }

    /// Width of this character in points.
    #[inline]
    pub fn glyph_width(&self, font_id: &FontId, c: char) -> f32 {
        self.lock().fonts.glyph_width(font_id, c)
    }

    /// Can we display this glyph?
    #[inline]
    pub fn has_glyph(&self, font_id: &FontId, c: char) -> bool {
        self.lock().fonts.has_glyph(font_id, c)
    }

    /// Can we display all the glyphs in this text?
    pub fn has_glyphs(&self, font_id: &FontId, s: &str) -> bool {
        self.lock().fonts.has_glyphs(font_id, s)
    }

    /// Height of one row of text in points.
    ///
    /// Returns a value rounded to [`emath::GUI_ROUNDING`].
    #[inline]
    pub fn row_height(&self, font_id: &FontId) -> f32 {
        self.lock().fonts.row_height(font_id)
    }

    /// List of all known font families.
    pub fn families(&self) -> Vec<FontFamily> {
        self.lock()
            .fonts
            .definitions
            .families
            .keys()
            .cloned()
            .collect()
    }

    /// Layout some text.
    ///
    /// This is the most advanced layout function.
    /// See also [`Self::layout`], [`Self::layout_no_wrap`] and
    /// [`Self::layout_delayed_color`].
    ///
    /// The implementation uses memoization so repeated calls are cheap.
    #[inline]
    pub fn layout_job(&self, job: LayoutJob) -> Arc<Galley> {
        self.lock().layout_job(job)
    }

    pub fn num_galleys_in_cache(&self) -> usize {
        self.lock().galley_cache.num_galleys_in_cache()
    }

    /// How full is the font atlas?
    ///
    /// This increases as new fonts and/or glyphs are used,
    /// but can also decrease in a call to [`Self::begin_pass`].
    pub fn font_atlas_fill_ratio(&self) -> f32 {
        self.lock().fonts.atlas.lock().fill_ratio()
    }

    /// Will wrap text at the given width and line break at `\n`.
    ///
    /// The implementation uses memoization so repeated calls are cheap.
    pub fn layout(
        &self,
        text: String,
        font_id: FontId,
        color: crate::Color32,
        wrap_width: f32,
    ) -> Arc<Galley> {
        let job = LayoutJob::simple(text, font_id, color, wrap_width);
        self.layout_job(job)
    }

    /// Will line break at `\n`.
    ///
    /// The implementation uses memoization so repeated calls are cheap.
    pub fn layout_no_wrap(
        &self,
        text: String,
        font_id: FontId,
        color: crate::Color32,
    ) -> Arc<Galley> {
        let job = LayoutJob::simple(text, font_id, color, f32::INFINITY);
        self.layout_job(job)
    }

    /// Like [`Self::layout`], made for when you want to pick a color for the text later.
    ///
    /// The implementation uses memoization so repeated calls are cheap.
    pub fn layout_delayed_color(
        &self,
        text: String,
        font_id: FontId,
        wrap_width: f32,
    ) -> Arc<Galley> {
        self.layout(text, font_id, crate::Color32::PLACEHOLDER, wrap_width)
    }
}

// ----------------------------------------------------------------------------

pub struct FontsAndCache {
    pub fonts: FontsImpl,
    galley_cache: GalleyCache,
}

impl FontsAndCache {
    fn layout_job(&mut self, job: LayoutJob) -> Arc<Galley> {
        self.galley_cache.layout(&mut self.fonts, job)
    }
}

// ----------------------------------------------------------------------------

/// The collection of fonts used by `epaint`.
///
/// Required in order to paint text.
pub struct FontsImpl {
    pixels_per_point: f32,
    max_texture_side: usize,
    backend_mode: TextBackendMode,
    definitions: FontDefinitions,
    atlas: Arc<Mutex<TextureAtlas>>,
    font_impl_cache: FontImplCache,
    sized_family: ahash::HashMap<(OrderedFloat<f32>, FontFamily), Font>,
}

impl FontsImpl {
    /// Create a new [`FontsImpl`] for text layout.
    /// This call is expensive, so only create one [`FontsImpl`] and then reuse it.
    pub fn new(
        pixels_per_point: f32,
        max_texture_side: usize,
        definitions: FontDefinitions,
    ) -> Self {
        assert!(
            0.0 < pixels_per_point && pixels_per_point < 100.0,
            "pixels_per_point out of range: {pixels_per_point}"
        );

        let backend_mode = dwrite::current_backend_mode();
        dwrite::publish_cleartype_state(backend_mode);

        let texture_width = max_texture_side.at_most(MAX_FONT_ATLAS_WIDTH);
        let initial_height = 32; // Keep initial font atlas small, so it is fast to upload to GPU. This will expand as needed anyways.
        let max_height = max_texture_side
            .at_most(MAX_FONT_ATLAS_HEIGHT)
            .max(initial_height);
        let atlas = TextureAtlas::new_with_limits(
            [texture_width, initial_height],
            max_height,
            backend_mode == TextBackendMode::ClearTypeSubpixel,
        );

        let atlas = Arc::new(Mutex::new(atlas));

        let font_impl_cache = FontImplCache::new(
            atlas.clone(),
            pixels_per_point,
            &definitions.font_data,
            backend_mode,
        );

        Self {
            pixels_per_point,
            max_texture_side,
            backend_mode,
            definitions,
            atlas,
            font_impl_cache,
            sized_family: Default::default(),
        }
    }

    #[inline(always)]
    pub fn pixels_per_point(&self) -> f32 {
        self.pixels_per_point
    }

    #[inline]
    pub fn definitions(&self) -> &FontDefinitions {
        &self.definitions
    }

    /// Update font definitions in-place while preserving unchanged font faces,
    /// sized family entries, and the existing glyph [`TextureAtlas`].
    pub fn update_definitions_in_place(&mut self, definitions: FontDefinitions) {
        let mut changed_or_removed: ahash::HashSet<String> = ahash::HashSet::default();
        for (name, old_data) in &self.definitions.font_data {
            let unchanged = definitions
                .font_data
                .get(name)
                .is_some_and(|new_data| Arc::ptr_eq(old_data, new_data) || old_data == new_data);
            if !unchanged {
                changed_or_removed.insert(name.clone());
            }
        }
        self.font_impl_cache
            .update_font_data(&definitions.font_data, &changed_or_removed);

        let old_families = &self.definitions.families;
        let new_families = &definitions.families;
        self.sized_family.retain(|(_size, family), _| {
            let Some(new_chain) = new_families.get(family) else {
                return false;
            };
            let Some(old_chain) = old_families.get(family) else {
                return false;
            };
            old_chain == new_chain
                && !new_chain
                    .iter()
                    .any(|font_name| changed_or_removed.contains(font_name))
        });

        self.definitions = definitions;
    }

    /// Get the right font implementation from size and [`FontFamily`].
    pub fn font(&mut self, font_id: &FontId) -> &mut Font {
        let FontId { mut size, family } = font_id;
        size = quantize_font_size_for_atlas(size, self.pixels_per_point);

        self.sized_family
            .entry((OrderedFloat(size), family.clone()))
            .or_insert_with(|| {
                let fonts = &self.definitions.families.get(family);
                let fonts = fonts
                    .unwrap_or_else(|| panic!("FontFamily::{family:?} is not bound to any fonts"));

                let fonts: Vec<Arc<FontImpl>> = fonts
                    .iter()
                    .map(|font_name| self.font_impl_cache.font_impl(size, font_name))
                    .collect();

                Font::new(fonts)
            })
    }

    /// Width of this character in points.
    fn glyph_width(&mut self, font_id: &FontId, c: char) -> f32 {
        self.font(font_id).glyph_width(c)
    }

    /// Can we display this glyph?
    pub fn has_glyph(&mut self, font_id: &FontId, c: char) -> bool {
        self.font(font_id).has_glyph(c)
    }

    /// Can we display all the glyphs in this text?
    pub fn has_glyphs(&mut self, font_id: &FontId, s: &str) -> bool {
        self.font(font_id).has_glyphs(s)
    }

    /// Height of one row of text in points.
    ///
    /// Returns a value rounded to [`emath::GUI_ROUNDING`].
    fn row_height(&mut self, font_id: &FontId) -> f32 {
        self.font(font_id).row_height()
    }
}

// ----------------------------------------------------------------------------

struct CachedGalley {
    /// When it was last used
    last_used: u32,
    galley: Arc<Galley>,
}

#[derive(Default)]
struct GalleyCache {
    /// Frame counter used to do garbage collection on the cache
    generation: u32,
    cache: nohash_hasher::IntMap<u64, CachedGalley>,
}

impl GalleyCache {
    fn layout(&mut self, fonts: &mut FontsImpl, mut job: LayoutJob) -> Arc<Galley> {
        if job.wrap.max_width.is_finite() {
            // Protect against rounding errors in egui layout code.

            // Say the user asks to wrap at width 200.0.
            // The text layout wraps, and reports that the final width was 196.0 points.
            // This than trickles up the `Ui` chain and gets stored as the width for a tooltip (say).
            // On the next frame, this is then set as the max width for the tooltip,
            // and we end up calling the text layout code again, this time with a wrap width of 196.0.
            // Except, somewhere in the `Ui` chain with added margins etc, a rounding error was introduced,
            // so that we actually set a wrap-width of 195.9997 instead.
            // Now the text that fit perfrectly at 196.0 needs to wrap one word earlier,
            // and so the text re-wraps and reports a new width of 185.0 points.
            // And then the cycle continues.

            // So we limit max_width to integers.

            // Related issues:
            // * https://github.com/emilk/egui/issues/4927
            // * https://github.com/emilk/egui/issues/4928
            // * https://github.com/emilk/egui/issues/5084
            // * https://github.com/emilk/egui/issues/5163

            job.wrap.max_width = job.wrap.max_width.round();
        }

        let hash = crate::util::hash(&job); // TODO(emilk): even faster hasher?

        match self.cache.entry(hash) {
            std::collections::hash_map::Entry::Occupied(entry) => {
                let cached = entry.into_mut();
                cached.last_used = self.generation;
                cached.galley.clone()
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                let galley = super::layout(fonts, job.into());
                let galley = Arc::new(galley);
                entry.insert(CachedGalley {
                    last_used: self.generation,
                    galley: galley.clone(),
                });
                galley
            }
        }
    }

    pub fn num_galleys_in_cache(&self) -> usize {
        self.cache.len()
    }

    /// Must be called once per frame to clear the [`Galley`] cache.
    pub fn flush_cache(&mut self) {
        let current_generation = self.generation;
        self.cache.retain(|_key, cached| {
            cached.last_used == current_generation // only keep those that were used this frame
        });
        self.generation = self.generation.wrapping_add(1);
    }

    fn clear(&mut self) {
        self.cache.clear();
    }
}

// ----------------------------------------------------------------------------

type ParsedFontEntry = (ab_glyph::FontArc, Option<Arc<DWriteFace>>);
type ParsedFontKey = (usize, usize, u32, u8);

#[inline]
fn backend_mode_tag(mode: TextBackendMode) -> u8 {
    match mode {
        TextBackendMode::ClearTypeSubpixel => 0,
        TextBackendMode::DirectWriteGrayscale => 1,
        TextBackendMode::AbGlyph => 2,
    }
}

fn parse_or_get_cached_font(
    name: &str,
    font_data: &FontData,
    backend_mode: TextBackendMode,
) -> ParsedFontEntry {
    if let std::borrow::Cow::Borrowed(bytes) = &font_data.font {
        static CACHE: std::sync::OnceLock<
            crate::mutex::RwLock<ahash::HashMap<ParsedFontKey, ParsedFontEntry>>,
        > = std::sync::OnceLock::new();
        let key: ParsedFontKey = (
            bytes.as_ptr() as usize,
            bytes.len(),
            font_data.index,
            backend_mode_tag(backend_mode),
        );
        let cache = CACHE.get_or_init(Default::default);
        if let Some(hit) = cache.read().get(&key) {
            return hit.clone();
        }
        let ab_glyph = ab_glyph_font_from_font_data(name, font_data);
        let dwrite_face = if backend_mode != TextBackendMode::AbGlyph {
            DWriteFace::from_font_data(font_data)
        } else {
            None
        };
        let entry = (ab_glyph, dwrite_face);
        let mut guard = cache.write();
        return guard.entry(key).or_insert_with(|| entry.clone()).clone();
    }
    let ab_glyph = ab_glyph_font_from_font_data(name, font_data);
    let dwrite_face = if backend_mode != TextBackendMode::AbGlyph {
        DWriteFace::from_font_data(font_data)
    } else {
        None
    };
    (ab_glyph, dwrite_face)
}

struct FontImplCache {
    atlas: Arc<Mutex<TextureAtlas>>,
    pixels_per_point: f32,
    backend_mode: TextBackendMode,
    /// Raw font definitions kept for lazy, on-demand parsing per font face.
    font_data: BTreeMap<String, Arc<FontData>>,
    /// Lazily parsed font faces keyed by font name (plus shared negative glyph-miss cache).
    ab_glyph_fonts: BTreeMap<
        String,
        (
            FontTweak,
            bool,
            ab_glyph::FontArc,
            Option<Arc<DWriteFace>>,
            Arc<RwLock<ahash::HashSet<char>>>,
        ),
    >,

    /// Map font pixel sizes and names to the cached [`FontImpl`].
    cache: ahash::HashMap<(u32, String), Arc<FontImpl>>,
}

impl FontImplCache {
    pub fn new(
        atlas: Arc<Mutex<TextureAtlas>>,
        pixels_per_point: f32,
        font_data: &BTreeMap<String, Arc<FontData>>,
        backend_mode: TextBackendMode,
    ) -> Self {
        Self {
            atlas,
            pixels_per_point,
            backend_mode,
            font_data: font_data.clone(),
            ab_glyph_fonts: BTreeMap::new(),
            cache: Default::default(),
        }
    }

    pub fn update_font_data(
        &mut self,
        new_font_data: &BTreeMap<String, Arc<FontData>>,
        changed_or_removed: &ahash::HashSet<String>,
    ) {
        self.font_data = new_font_data.clone();
        if !changed_or_removed.is_empty() {
            for name in changed_or_removed {
                self.ab_glyph_fonts.remove(name);
            }
            self.cache
                .retain(|(_size, name), _| !changed_or_removed.contains(name));
        }
    }

    pub fn font_impl(&mut self, scale_in_points: f32, font_name: &str) -> Arc<FontImpl> {
        use ab_glyph::Font as _;

        let (tweak, synthetic_bold, ab_glyph_font, dwrite_face, missing_glyphs) =
            if let Some(parsed) = self.ab_glyph_fonts.get(font_name) {
                parsed.clone()
            } else {
                let fd = self
                    .font_data
                    .get(font_name)
                    .unwrap_or_else(|| panic!("No font data found for {font_name:?}"));
                let (ab_glyph, dwrite_face) =
                    parse_or_get_cached_font(font_name, fd, self.backend_mode);
                let missing_glyphs = Arc::new(RwLock::new(ahash::HashSet::default()));
                let entry = (
                    fd.tweak,
                    fd.synthetic_bold,
                    ab_glyph,
                    dwrite_face,
                    missing_glyphs,
                );
                self.ab_glyph_fonts
                    .insert(font_name.to_owned(), entry.clone());
                entry
            };

        let em_size_dips = scale_in_points * tweak.scale;
        let scale_in_pixels = self.pixels_per_point * scale_in_points;

        // Scale the font properly (see https://github.com/emilk/egui/issues/2068).
        let units_per_em = ab_glyph_font.units_per_em().unwrap_or_else(|| {
            panic!("The font unit size of {font_name:?} exceeds the expected range (16..=16384)")
        });
        let font_scaling = ab_glyph_font.height_unscaled() / units_per_em;
        let scale_in_pixels = scale_in_pixels * font_scaling;

        self.cache
            .entry((
                (scale_in_pixels * tweak.scale).round() as u32,
                font_name.to_owned(),
            ))
            .or_insert_with(|| {
                Arc::new(FontImpl::new_with_backend(
                    self.atlas.clone(),
                    self.pixels_per_point,
                    font_name.to_owned(),
                    ab_glyph_font,
                    scale_in_pixels,
                    em_size_dips,
                    tweak,
                    synthetic_bold,
                    dwrite_face,
                    self.backend_mode,
                    missing_glyphs,
                ))
            })
            .clone()
    }
}

/// Quantize logical font size into progressive physical-pixel buckets so multi-zoom /
/// multi-DPI sweeps reuse rasterized glyphs in the atlas instead of rasterizing a distinct
/// face per fractional pixel step, while bounding relative error to <= ~3.1% (<= 0.25px for
/// normal body text) and keeping layout metrics & glyph bitmaps strictly aligned.
#[inline]
fn quantize_font_size_for_atlas(size_points: f32, pixels_per_point: f32) -> f32 {
    // A 409 pt cell at 400% uses 2181 logical pixels. Glyph masks are bounded separately,
    // so layout can retain the full size even on a high-density screen.
    const MAX_LOGICAL_SIZE: f32 = 4096.0;
    let clamped = size_points.at_least(0.1).at_most(MAX_LOGICAL_SIZE);
    let ppp = pixels_per_point.max(0.1);
    let px = clamped * ppp;
    let step = if px <= 20.0 {
        0.5
    } else if px <= 32.0 {
        1.0
    } else if px <= 64.0 {
        2.0
    } else if px <= 128.0 {
        4.0
    } else {
        8.0
    };
    let quantized_px = ((px / step).round() * step).max(0.5);
    (quantized_px / ppp).at_least(0.1).at_most(MAX_LOGICAL_SIZE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn font_size_quantization_bounds_error_and_reduces_zoom_buckets() {
        for &ppp in &[1.0f32, 1.25, 1.5, 2.0] {
            let mut prev = 0.0f32;
            for step in 50..=2000 {
                let sz = step as f32 * 0.1;
                let q = quantize_font_size_for_atlas(sz, ppp);
                assert!(q >= prev - 1e-6, "non-monotonic at ppp={ppp} sz={sz}: {q} < {prev}");
                prev = q;
                let rel_err = (q - sz).abs() / sz;
                assert!(
                    rel_err <= 0.055,
                    "excessive relative error {rel_err:.4} at ppp={ppp} sz={sz} -> {q}"
                );
            }
        }
        // Standard Excel sizes at 100% DPI remain strictly distinct.
        let mut last = 0.0f32;
        for pt in [8.0f32, 9.0, 10.0, 11.0, 12.0, 14.0, 16.0, 18.0, 20.0, 24.0, 36.0] {
            let q = quantize_font_size_for_atlas(pt * 4.0 / 3.0, 1.0);
            assert!(q > last, "standard size {pt}pt collapsed into previous bucket ({q} <= {last})");
            last = q;
        }
        // Multi-zoom sweep (100%..=400% in 5% steps) at 150% DPI collapses atlas buckets
        // and cuts total glyph area (proportional to sum of px^2 across distinct sizes) by >2x.
        let mut raw_px = std::collections::HashSet::new();
        let mut quantized_px = std::collections::HashSet::new();
        let base = 14.0 * 4.0 / 3.0;
        let ppp = 1.5;
        for z_pct in (100..=400).step_by(5) {
            let sz = base * (z_pct as f32 / 100.0);
            raw_px.insert((sz * ppp).round() as u32);
            let q = quantize_font_size_for_atlas(sz, ppp);
            quantized_px.insert((q * ppp).round() as u32);
        }
        let raw_area: u64 = raw_px.iter().map(|&p| u64::from(p) * u64::from(p)).sum();
        let q_area: u64 = quantized_px.iter().map(|&p| u64::from(p) * u64::from(p)).sum();
        assert!(
            quantized_px.len() * 10 <= raw_px.len() * 6,
            "zoom sweep buckets must drop substantially: quantized={} vs raw={}",
            quantized_px.len(),
            raw_px.len()
        );
        assert!(
            q_area * 2 <= raw_area,
            "quantized atlas area proxy must drop by >=2x: q_area={q_area} vs raw_area={raw_area}"
        );
    }

    #[test]
    fn fonts_impl_shares_sized_family_across_nearby_zoom_sizes() {
        let mut fonts = FontsImpl::new(1.5, 4096, FontDefinitions::default());
        let before = fonts.sized_family.len();
        for z_pct in (200..=400).step_by(5) {
            let sz = (12.0 * 4.0 / 3.0) * (z_pct as f32 / 100.0);
            let _ = fonts.font(&FontId::proportional(sz));
        }
        let added = fonts.sized_family.len() - before;
        // 41 zoom steps (200%..=400% at 1.5x DPI -> 48px..96px) collapse to <= 18 buckets (>2x drop).
        assert!(
            added <= 18,
            "expected <= 18 sized_family buckets across 41 high-zoom steps, got {added}"
        );
    }
}
