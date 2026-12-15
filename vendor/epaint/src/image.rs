use crate::{textures::TextureOptions, Color32};
use std::sync::Arc;

/// An image stored in RAM.
///
/// To load an image file, see [`ColorImage::from_rgba_unmultiplied`].
///
/// In order to paint the image on screen, you first need to convert it to
///
/// See also: [`ColorImage`], [`FontImage`].
#[derive(Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub enum ImageData {
    /// RGBA image.
    Color(Arc<ColorImage>),

    /// Used for the font texture.
    Font(FontImage),
}

impl ImageData {
    pub fn size(&self) -> [usize; 2] {
        match self {
            Self::Color(image) => image.size,
            Self::Font(image) => image.size,
        }
    }

    pub fn width(&self) -> usize {
        self.size()[0]
    }

    pub fn height(&self) -> usize {
        self.size()[1]
    }

    pub fn bytes_per_pixel(&self) -> usize {
        match self {
            Self::Color(_) | Self::Font(_) => 4,
        }
    }
}

// ----------------------------------------------------------------------------

/// A 2D RGBA color image in RAM.
#[derive(Clone, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub struct ColorImage {
    /// width, height.
    pub size: [usize; 2],

    /// The pixels, row by row, from top to bottom.
    pub pixels: Vec<Color32>,
}

impl ColorImage {
    /// Create an image filled with the given color.
    pub fn new(size: [usize; 2], color: Color32) -> Self {
        Self {
            size,
            pixels: vec![color; size[0] * size[1]],
        }
    }

    /// Create a [`ColorImage`] from flat un-multiplied RGBA data.
    ///
    /// This is usually what you want to use after having loaded an image file.
    ///
    /// Panics if `size[0] * size[1] * 4 != rgba.len()`.
    ///
    /// ## Example using the [`image`](crates.io/crates/image) crate:
    /// ``` ignore
    /// fn load_image_from_path(path: &std::path::Path) -> Result<egui::ColorImage, image::ImageError> {
    ///     let image = image::io::Reader::open(path)?.decode()?;
    ///     let size = [image.width() as _, image.height() as _];
    ///     let image_buffer = image.to_rgba8();
    ///     let pixels = image_buffer.as_flat_samples();
    ///     Ok(egui::ColorImage::from_rgba_unmultiplied(
    ///         size,
    ///         pixels.as_slice(),
    ///     ))
    /// }
    ///
    /// fn load_image_from_memory(image_data: &[u8]) -> Result<ColorImage, image::ImageError> {
    ///     let image = image::load_from_memory(image_data)?;
    ///     let size = [image.width() as _, image.height() as _];
    ///     let image_buffer = image.to_rgba8();
    ///     let pixels = image_buffer.as_flat_samples();
    ///     Ok(ColorImage::from_rgba_unmultiplied(
    ///         size,
    ///         pixels.as_slice(),
    ///     ))
    /// }
    /// ```
    pub fn from_rgba_unmultiplied(size: [usize; 2], rgba: &[u8]) -> Self {
        assert_eq!(size[0] * size[1] * 4, rgba.len());
        let pixels = rgba
            .chunks_exact(4)
            .map(|p| Color32::from_rgba_unmultiplied(p[0], p[1], p[2], p[3]))
            .collect();
        Self { size, pixels }
    }

    pub fn from_rgba_premultiplied(size: [usize; 2], rgba: &[u8]) -> Self {
        assert_eq!(size[0] * size[1] * 4, rgba.len());
        let pixels = rgba
            .chunks_exact(4)
            .map(|p| Color32::from_rgba_premultiplied(p[0], p[1], p[2], p[3]))
            .collect();
        Self { size, pixels }
    }

    /// Create a [`ColorImage`] from flat opaque gray data.
    ///
    /// Panics if `size[0] * size[1] != gray.len()`.
    pub fn from_gray(size: [usize; 2], gray: &[u8]) -> Self {
        assert_eq!(size[0] * size[1], gray.len());
        let pixels = gray.iter().map(|p| Color32::from_gray(*p)).collect();
        Self { size, pixels }
    }

    /// Alternative method to `from_gray`.
    /// Create a [`ColorImage`] from iterator over flat opaque gray data.
    ///
    /// Panics if `size[0] * size[1] != gray_iter.len()`.
    #[doc(alias = "from_grey_iter")]
    pub fn from_gray_iter(size: [usize; 2], gray_iter: impl Iterator<Item = u8>) -> Self {
        let pixels: Vec<_> = gray_iter.map(Color32::from_gray).collect();
        assert_eq!(size[0] * size[1], pixels.len());
        Self { size, pixels }
    }

    /// A view of the underlying data as `&[u8]`
    #[cfg(feature = "bytemuck")]
    pub fn as_raw(&self) -> &[u8] {
        bytemuck::cast_slice(&self.pixels)
    }

    /// A view of the underlying data as `&mut [u8]`
    #[cfg(feature = "bytemuck")]
    pub fn as_raw_mut(&mut self) -> &mut [u8] {
        bytemuck::cast_slice_mut(&mut self.pixels)
    }

    /// Create a [`ColorImage`] from flat RGB data.
    ///
    /// This is what you want to use after having loaded an image file (and if
    /// you are ignoring the alpha channel - considering it to always be 0xff)
    ///
    /// Panics if `size[0] * size[1] * 3 != rgb.len()`.
    pub fn from_rgb(size: [usize; 2], rgb: &[u8]) -> Self {
        assert_eq!(size[0] * size[1] * 3, rgb.len());
        let pixels = rgb
            .chunks_exact(3)
            .map(|p| Color32::from_rgb(p[0], p[1], p[2]))
            .collect();
        Self { size, pixels }
    }

    /// An example color image, useful for tests.
    pub fn example() -> Self {
        let width = 128;
        let height = 64;
        let mut img = Self::new([width, height], Color32::TRANSPARENT);
        for y in 0..height {
            for x in 0..width {
                let h = x as f32 / width as f32;
                let s = 1.0;
                let v = 1.0;
                let a = y as f32 / height as f32;
                img[(x, y)] = crate::Hsva { h, s, v, a }.into();
            }
        }
        img
    }

    #[inline]
    pub fn width(&self) -> usize {
        self.size[0]
    }

    #[inline]
    pub fn height(&self) -> usize {
        self.size[1]
    }

    /// Create a new image from a patch of the current image.
    ///
    /// This method is especially convenient for screenshotting a part of the app
    /// since `region` can be interpreted as screen coordinates of the entire screenshot if `pixels_per_point` is provided for the native application.
    /// The floats of [`emath::Rect`] are cast to usize, rounding them down in order to interpret them as indices to the image data.
    ///
    /// Panics if `region.min.x > region.max.x || region.min.y > region.max.y`, or if a region larger than the image is passed.
    pub fn region(&self, region: &emath::Rect, pixels_per_point: Option<f32>) -> Self {
        let pixels_per_point = pixels_per_point.unwrap_or(1.0);
        let min_x = (region.min.x * pixels_per_point) as usize;
        let max_x = (region.max.x * pixels_per_point) as usize;
        let min_y = (region.min.y * pixels_per_point) as usize;
        let max_y = (region.max.y * pixels_per_point) as usize;
        assert!(
            min_x <= max_x && min_y <= max_y,
            "Screenshot region is invalid: {region:?}"
        );
        let width = max_x - min_x;
        let height = max_y - min_y;
        let mut output = Vec::with_capacity(width * height);
        let row_stride = self.size[0];

        for row in min_y..max_y {
            output.extend_from_slice(
                &self.pixels[row * row_stride + min_x..row * row_stride + max_x],
            );
        }
        Self {
            size: [width, height],
            pixels: output,
        }
    }
}

impl std::ops::Index<(usize, usize)> for ColorImage {
    type Output = Color32;

    #[inline]
    fn index(&self, (x, y): (usize, usize)) -> &Color32 {
        let [w, h] = self.size;
        assert!(x < w && y < h);
        &self.pixels[y * w + x]
    }
}

impl std::ops::IndexMut<(usize, usize)> for ColorImage {
    #[inline]
    fn index_mut(&mut self, (x, y): (usize, usize)) -> &mut Color32 {
        let [w, h] = self.size;
        assert!(x < w && y < h);
        &mut self.pixels[y * w + x]
    }
}

impl From<ColorImage> for ImageData {
    #[inline(always)]
    fn from(image: ColorImage) -> Self {
        Self::Color(Arc::new(image))
    }
}

impl From<Arc<ColorImage>> for ImageData {
    #[inline]
    fn from(image: Arc<ColorImage>) -> Self {
        Self::Color(image)
    }
}

impl std::fmt::Debug for ColorImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ColorImage")
            .field("size", &self.size)
            .field("pixel-count", &self.pixels.len())
            .finish_non_exhaustive()
    }
}

// ----------------------------------------------------------------------------

/// A single-channel image designed for the font texture.
///
/// Each value represents "coverage", i.e. how much a texel is covered by a character.
///
/// This is roughly interpreted as the opacity of a white image.
#[derive(Clone, Default, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub struct FontImage {
    /// width, height
    pub size: [usize; 2],

    /// The coverage value.
    ///
    /// Often you want to use [`Self::srgba_pixels`] instead.
    pub pixels: Vec<f32>,

    /// Optional per-texel 3x1 RGB ClearType subpixel coverage (`[r, g, b]` in `0..=255`).
    ///
    /// Stored behind an `Arc` so full-atlas `ImageDelta::full(self.image.clone(), ...)`
    /// is an O(1) refcount bump instead of cloning tens of MiB on the UI thread; writes
    /// mutate in place via `Arc::make_mut` once the previous frame's delta is dropped.
    ///
    /// When `Some`, `pixels` stays empty (3 B/texel instead of 7 B/texel) and
    /// `srgba_pixels` / `write_srgba_pixels` output linear RGB subpixel masks directly
    /// (with solid white `[255, 255, 255, 255]` at `(0, 0)` and neutral `[a, a, a, a]`
    /// for discs/fallback glyphs) for hardware dual-source ClearType blending.
    #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
    pub(crate) subpixel_rgb: Option<Arc<Vec<[u8; 3]>>>,
}

impl FontImage {
    pub fn new(size: [usize; 2]) -> Self {
        Self {
            size,
            pixels: vec![0.0; size[0] * size[1]],
            subpixel_rgb: None,
        }
    }

    pub(crate) fn new_subpixel(size: [usize; 2]) -> Self {
        let len = size[0] * size[1];
        Self {
            size,
            pixels: Vec::new(),
            subpixel_rgb: Some(Arc::new(vec![[0, 0, 0]; len])),
        }
    }

    #[inline]
    pub(crate) fn is_subpixel(&self) -> bool {
        self.subpixel_rgb.is_some()
    }

    /// Number of texels stored in the active backing buffer (`subpixel_rgb` in ClearType mode,
    /// `pixels` in grayscale mode).
    #[inline]
    pub fn texel_len(&self) -> usize {
        if let Some(rgb) = self.subpixel_rgb.as_deref() {
            rgb.len()
        } else {
            self.pixels.len()
        }
    }

    /// Write a neutral grayscale coverage value `[0.0..=1.0]` into the active backing buffer
    /// (`subpixel_rgb` as `[a, a, a]` in ClearType mode, or `pixels` in grayscale mode).
    #[inline]
    pub(crate) fn set_coverage_linear(&mut self, (x, y): (usize, usize), coverage: f32) {
        let [w, h] = self.size;
        assert!(x < w && y < h);
        let idx = y * w + x;
        let clamped = coverage.clamp(0.0, 1.0);
        if let Some(rgb) = self.subpixel_rgb.as_mut() {
            let a = fast_round(clamped * 255.0);
            Arc::make_mut(rgb)[idx] = [a, a, a];
        } else {
            self.pixels[idx] = clamped;
        }
    }

    /// Write a 3x1 ClearType RGB subpixel coverage triplet `[r, g, b]` in `0..=255`.
    #[cfg(test)]
    #[inline]
    pub(crate) fn set_subpixel_rgb(&mut self, (x, y): (usize, usize), rgb: [u8; 3]) {
        let [w, h] = self.size;
        assert!(x < w && y < h);
        let idx = y * w + x;
        if let Some(buf) = self.subpixel_rgb.as_mut() {
            Arc::make_mut(buf)[idx] = rgb;
        } else {
            self.pixels[idx] = subpixel_luma(rgb);
        }
    }

    /// Copy a packed `width × height` 3x1 ClearType RGB glyph bitmap into the atlas at `(x, y)`.
    pub(crate) fn write_subpixel_rgb_rect(
        &mut self,
        (x, y): (usize, usize),
        width: usize,
        height: usize,
        src: &[[u8; 3]],
    ) {
        let [w, h] = self.size;
        assert!(x + width <= w && y + height <= h);
        assert_eq!(src.len(), width * height);
        if let Some(buf) = self.subpixel_rgb.as_mut() {
            let dst = Arc::make_mut(buf);
            for row in 0..height {
                let dst_start = (y + row) * w + x;
                let src_start = row * width;
                dst[dst_start..dst_start + width]
                    .copy_from_slice(&src[src_start..src_start + width]);
            }
        } else {
            for row in 0..height {
                let dst_start = (y + row) * w + x;
                let src_start = row * width;
                for col in 0..width {
                    self.pixels[dst_start + col] = subpixel_luma(src[src_start + col]);
                }
            }
        }
    }

    /// Horizontal dilation of the original stroke mask inside its reserved atlas rectangle.
    /// The fractional last pixel smooths the change in weight at different zoom levels.
    pub(crate) fn embolden_glyph(
        &mut self,
        (x, y): (usize, usize),
        width: usize,
        height: usize,
        spread: f32,
    ) {
        let stride = self.width();
        let pad = spread.ceil() as usize;
        let mut maxima = std::collections::VecDeque::new();
        if let Some(rgb_arc) = self.subpixel_rgb.as_mut() {
            let rgb_buf = Arc::make_mut(rgb_arc);
            for row in y..y + height {
                let start = row * stride + x;
                let end = start + width + pad;
                let rgb = &mut rgb_buf[start..end];
                for channel in 0..3 {
                    expand_coverage(
                        rgb.iter_mut().map(|pixel| &mut pixel[channel]),
                        width,
                        spread,
                        &mut maxima,
                        fast_round,
                    );
                }
            }
        } else {
            for row in y..y + height {
                let start = row * stride + x;
                let end = start + width + pad;
                let gray = &mut self.pixels[start..end];
                expand_coverage(gray.iter_mut(), width, spread, &mut maxima, |v| v);
            }
        }
    }

    pub(crate) fn resize_buffers(&mut self, new_len: usize) {
        if let Some(buf) = self.subpixel_rgb.as_mut() {
            if let Some(vec) = Arc::get_mut(buf) {
                if new_len > vec.len() {
                    vec.reserve_exact(new_len - vec.len());
                }
                vec.resize(new_len, [0, 0, 0]);
            } else {
                let mut next = Vec::with_capacity(new_len);
                let copy_len = buf.len().min(new_len);
                next.extend_from_slice(&buf[..copy_len]);
                next.resize(new_len, [0, 0, 0]);
                *buf = Arc::new(next);
            }
        } else {
            if new_len > self.pixels.len() {
                self.pixels.reserve_exact(new_len - self.pixels.len());
            }
            self.pixels.resize(new_len, 0.0);
        }
    }

    #[inline]
    pub fn width(&self) -> usize {
        self.size[0]
    }

    #[inline]
    pub fn height(&self) -> usize {
        self.size[1]
    }

    /// Returns the textures as `sRGBA` premultiplied pixels, row by row, top to bottom.
    ///
    /// `gamma` should normally be set to `None`.
    ///
    /// If you are having problems with text looking skinny and pixelated, try using a low gamma, e.g. `0.4`.
    #[inline]
    pub fn srgba_pixels(&self, gamma: Option<f32>) -> impl ExactSizeIterator<Item = Color32> + '_ {
        // TODO(emilk): this default coverage gamma is a magic constant, chosen by eye. I don't even know why we need it.
        // Maybe we need to implement the ideas in https://hikogui.org/2022/10/24/the-trouble-with-anti-aliasing.html
        let gamma = gamma.unwrap_or(0.55);
        let subpixel_rgb = self.subpixel_rgb.as_deref().map(Vec::as_slice);
        let len = subpixel_rgb.map_or(self.pixels.len(), <[[u8; 3]]>::len);
        (0..len).map(move |idx| {
            if let Some(rgb) = subpixel_rgb {
                let [r, g, b] = rgb[idx];
                let a = r.max(g).max(b);
                Color32::from_rgba_premultiplied(r, g, b, a)
            } else {
                let alpha = self.pixels[idx].powf(gamma);
                // We want to multiply with `vec4(alpha)` in the fragment shader:
                let a = fast_round(alpha * 255.0);
                Color32::from_rgba_premultiplied(a, a, a, a)
            }
        })
    }

    /// Convert all texels to `sRGBA` premultiplied [`Color32`] pixels in `out`,
    /// reserving exact capacity and avoiding per-texel mode branching.
    pub fn write_srgba_pixels(&self, gamma: Option<f32>, out: &mut Vec<Color32>) {
        self.write_srgba_rows(0..self.height(), gamma, out);
    }

    /// Convert a contiguous range of rows `rows` (`0..=self.height()`) into `sRGBA` premultiplied
    /// [`Color32`] pixels inside `out` (reusing existing capacity across strip uploads).
    pub fn write_srgba_rows(
        &self,
        rows: std::ops::Range<usize>,
        gamma: Option<f32>,
        out: &mut Vec<Color32>,
    ) {
        let [w, h] = self.size;
        assert!(rows.start <= rows.end && rows.end <= h);
        let start = rows.start * w;
        let end = rows.end * w;
        let count = end - start;
        out.clear();
        out.reserve_exact(count);
        if let Some(rgb) = self.subpixel_rgb.as_deref() {
            out.extend(rgb[start..end].iter().map(|&[r, g, b]| {
                let a = r.max(g).max(b);
                Color32::from_rgba_premultiplied(r, g, b, a)
            }));
        } else {
            let gamma = gamma.unwrap_or(0.55);
            out.extend(self.pixels[start..end].iter().map(|&cov| {
                let a = fast_round(cov.powf(gamma) * 255.0);
                Color32::from_rgba_premultiplied(a, a, a, a)
            }));
        }
    }

    /// Clone a sub-region as a new image.
    pub fn region(&self, [x, y]: [usize; 2], [w, h]: [usize; 2]) -> Self {
        assert!(x + w <= self.width());
        assert!(y + h <= self.height());

        if let Some(src) = self.subpixel_rgb.as_deref() {
            let mut dst = Vec::with_capacity(w * h);
            for row in y..y + h {
                let offset = row * self.width() + x;
                dst.extend_from_slice(&src[offset..(offset + w)]);
            }
            assert_eq!(dst.len(), w * h);
            Self {
                size: [w, h],
                pixels: Vec::new(),
                subpixel_rgb: Some(Arc::new(dst)),
            }
        } else {
            let mut pixels = Vec::with_capacity(w * h);
            for row in y..y + h {
                let offset = row * self.width() + x;
                pixels.extend_from_slice(&self.pixels[offset..(offset + w)]);
            }
            assert_eq!(pixels.len(), w * h);
            Self {
                size: [w, h],
                pixels,
                subpixel_rgb: None,
            }
        }
    }
}

static SUBPIXEL_LUMA_LUT: [f32; 256] = {
    let mut lut = [0.0_f32; 256];
    let mut i = 0;
    while i < 256 {
        lut[i] = i as f32 / 255.0;
        i += 1;
    }
    lut
};

impl std::ops::Index<(usize, usize)> for FontImage {
    type Output = f32;

    #[inline]
    fn index(&self, (x, y): (usize, usize)) -> &f32 {
        let [w, h] = self.size;
        assert!(x < w && y < h);
        let idx = y * w + x;
        if let Some(rgb) = self
            .subpixel_rgb
            .as_deref()
            .filter(|_| self.pixels.is_empty())
        {
            let luma_u8 = fast_round(subpixel_luma(rgb[idx]) * 255.0);
            return &SUBPIXEL_LUMA_LUT[usize::from(luma_u8)];
        }
        &self.pixels[idx]
    }
}

impl std::ops::IndexMut<(usize, usize)> for FontImage {
    #[inline]
    fn index_mut(&mut self, (x, y): (usize, usize)) -> &mut f32 {
        let [w, h] = self.size;
        assert!(x < w && y < h);
        let idx = y * w + x;
        if let Some(rgb) = self.subpixel_rgb.take() {
            // Demote out of subpixel-only storage into canonical grayscale `pixels` so writes
            // through `&mut f32` reach `srgba_pixels`/`write_srgba_rows`/`region` (GPU uploads),
            // stay consistent with `resize_buffers`, and never retain both buffers (7 B/texel).
            self.pixels = rgb.iter().copied().map(subpixel_luma).collect();
        }
        &mut self.pixels[idx]
    }
}

impl From<FontImage> for ImageData {
    #[inline(always)]
    fn from(image: FontImage) -> Self {
        Self::Font(image)
    }
}

#[inline]
fn fast_round(r: f32) -> u8 {
    (r + 0.5) as _ // rust does a saturating cast since 1.45
}

fn subpixel_luma([r, g, b]: [u8; 3]) -> f32 {
    ((0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32) / 255.0).clamp(0.0, 1.0)
}

/// The queue holds candidate maxima for the preceding whole pixels, largest first.
/// Each sample enters and leaves once, even when zoom and DPI produce a large spread.
fn expand_coverage<'a, T: Copy + Into<f32> + 'a>(
    samples: impl Iterator<Item = &'a mut T>,
    width: usize,
    spread: f32,
    maxima: &mut std::collections::VecDeque<(usize, f32)>,
    encode: impl Fn(f32) -> T,
) {
    let whole = spread as usize;
    let fraction = spread.fract();
    if whole == 0 {
        let mut previous = 0.0;
        for (i, sample) in samples.enumerate() {
            let value: f32 = if i < width { (*sample).into() } else { 0.0 };
            *sample = encode(value.max(previous * fraction));
            previous = value;
        }
        return;
    }
    maxima.clear();
    for (i, sample) in samples.enumerate() {
        let value = if i < width { (*sample).into() } else { 0.0 };
        let mut edge = 0.0;
        if maxima.front().is_some_and(|&(j, _)| i - j > whole) {
            edge = maxima.pop_front().unwrap().1 * fraction;
        }
        while maxima.back().is_some_and(|&(_, v)| v <= value) {
            maxima.pop_back();
        }
        maxima.push_back((i, value));
        *sample = encode(edge.max(maxima[0].1));
    }
}

#[cfg(test)]
mod synthetic_bold_tests {
    use super::*;

    #[test]
    fn synthetic_bold_expands_gray_and_rgb_coverage_at_large_and_fractional_sizes() {
        let width = 160;
        for spread in [0.375_f32, 1.0, 2.5, 96.75] {
            let row_len = width + spread.ceil() as usize + 2;
            let mut gray = FontImage::new([row_len, 1]);
            let mut rgb = FontImage::new_subpixel([row_len, 1]);
            let source: Vec<_> = (0..width).map(|i| ((i * 73 % 157) as f32) / 156.0).collect();
            let red: Vec<_> = source.iter().map(|&v| f32::from(fast_round(v * 255.0))).collect();
            for (x, &v) in source.iter().enumerate() {
                gray.set_coverage_linear((x + 1, 0), v);
                rgb.set_subpixel_rgb((x + 1, 0), [fast_round(v * 255.0), 0, 0]);
            }
            gray.embolden_glyph((1, 0), width, 1, spread);
            rgb.embolden_glyph((1, 0), width, 1, spread);
            for x in 0..row_len - 2 {
                let expected = |samples: &[f32]| {
                    samples.iter().enumerate().take(x + 1).map(|(i, &v)| {
                        let weight = (spread + 1.0 - (x - i) as f32).clamp(0.0, 1.0);
                        v * weight
                    }).fold(0.0_f32, f32::max)
                };
                assert!((gray[(x + 1, 0)] - expected(&source)).abs() < 0.0001);
                assert_eq!(rgb.subpixel_rgb.as_ref().unwrap()[x + 1], [fast_round(expected(&red)), 0, 0]);
            }
            for x in [0, row_len - 1] {
                assert_eq!(gray[(x, 0)], 0.0);
                assert_eq!(rgb[(x, 0)], 0.0);
            }
        }
    }
}

// ----------------------------------------------------------------------------

/// A change to an image.
///
/// Either a whole new image, or an update to a rectangular region of it.
#[derive(Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
#[must_use = "The painter must take care of this"]
pub struct ImageDelta {
    /// What to set the texture to.
    ///
    /// If [`Self::pos`] is `None`, this describes the whole texture.
    ///
    /// If [`Self::pos`] is `Some`, this describes a patch of the whole image starting at [`Self::pos`].
    pub image: ImageData,

    pub options: TextureOptions,

    /// If `None`, set the whole texture to [`Self::image`].
    ///
    /// If `Some(pos)`, update a sub-region of an already allocated texture with the patch in [`Self::image`].
    pub pos: Option<[usize; 2]>,
}

impl ImageDelta {
    /// Update the whole texture.
    pub fn full(image: impl Into<ImageData>, options: TextureOptions) -> Self {
        Self {
            image: image.into(),
            options,
            pos: None,
        }
    }

    /// Update a sub-region of an existing texture.
    pub fn partial(pos: [usize; 2], image: impl Into<ImageData>, options: TextureOptions) -> Self {
        Self {
            image: image.into(),
            options,
            pos: Some(pos),
        }
    }

    /// Is this affecting the whole texture?
    /// If `false`, this is a partial (sub-region) update.
    pub fn is_whole(&self) -> bool {
        self.pos.is_none()
    }
}

#[cfg(test)]
pub(crate) static DUAL_SOURCE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod cleartype_image_tests {
    use super::*;
    use crate::{
        text::{
            cleartype_subpixel_active, dual_source_blending_supported,
            set_dual_source_blending_supported, FontDefinitions, FontId, Fonts, LayoutJob,
        },
        textures::TextureOptions,
        TextureAtlas,
    };

    #[test]
    fn font_image_subpixel_srgba_preserves_solid_white_and_rgb_masks() {
        let mut atlas = TextureAtlas::new_with_subpixel([1024, 32], true);
        let (pos, img) = atlas.allocate((2, 2));
        img.set_subpixel_rgb((pos.0, pos.1), [240, 128, 32]);
        img.set_subpixel_rgb((pos.0 + 1, pos.1), [12, 200, 255]);
        img.set_coverage_linear((pos.0, pos.1 + 1), 0.5);

        let full: Vec<Color32> = atlas.image().srgba_pixels(None).collect();
        // Top-left (0, 0) WHITE_UV must remain exact Color32::WHITE [255, 255, 255, 255]
        assert_eq!(full[0], Color32::WHITE);
        assert_eq!(full[0].to_array(), [255, 255, 255, 255]);

        // Subpixel texels output exact [r, g, b, max(r, g, b)] without grayscale gamma distortion
        let w = atlas.image().width();
        assert_eq!(
            full[pos.1 * w + pos.0].to_array(),
            [240, 128, 32, 240]
        );
        assert_eq!(
            full[pos.1 * w + pos.0 + 1].to_array(),
            [12, 200, 255, 255]
        );
        // Linear neutral coverage (used by discs / fallback glyphs) maps uniformly to [a, a, a, a]
        let disc_px = full[(pos.1 + 1) * w + pos.0].to_array();
        assert_eq!(disc_px[0], disc_px[1]);
        assert_eq!(disc_px[1], disc_px[2]);
        assert_eq!(disc_px[2], disc_px[3]);
        assert!((126..=129).contains(&disc_px[0]), "got {disc_px:?}");

        // Partial region extraction preserves subpixel RGB data and emits NEAREST TextureOptions
        let region = atlas.image().region([pos.0, pos.1], [2, 2]);
        let rpx: Vec<Color32> = region.srgba_pixels(None).collect();
        assert_eq!(rpx[0].to_array(), [240, 128, 32, 240]);
        assert_eq!(rpx[1].to_array(), [12, 200, 255, 255]);

        let delta = atlas.take_delta().expect("initial full delta");
        assert_eq!(delta.options, TextureOptions::NEAREST);
    }

    #[cfg(windows)]
    #[test]
    fn fonts_begin_pass_rebuilds_atlas_when_dual_source_flips_and_snaps_quads() {
        let _serial = super::DUAL_SOURCE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let prev = dual_source_blending_supported();
        set_dual_source_blending_supported(false);

        let fonts = Fonts::new(1.0, 2048, FontDefinitions::default());
        assert!(!cleartype_subpixel_active());
        let d0 = fonts.font_image_delta().expect("initial grayscale delta");
        assert_eq!(d0.options, TextureOptions::LINEAR);

        // Simulate GPU backend enabling Dual-Source Blending before first frame
        set_dual_source_blending_supported(true);
        fonts.begin_pass(1.0, 2048);

        let job = LayoutJob::simple(
            "Hello 123".into(),
            FontId::proportional(13.0),
            Color32::BLACK,
            f32::INFINITY,
        );
        let galley = fonts.layout_job(job);
        let delta = fonts
            .font_image_delta()
            .expect("rebuilt full atlas delta after dual-source flip");
        assert!(delta.is_whole());
        if cleartype_subpixel_active() {
            assert_eq!(delta.options, TextureOptions::NEAREST);

            // Verify tessellate_text snaps fractional galley_pos to integer physical pixels
            let mut tess = crate::Tessellator::new(
                1.0,
                crate::TessellationOptions {
                    round_text_to_pixels: false,
                    ..Default::default()
                },
                fonts.font_image_size(),
                vec![],
            );
            let mut mesh = crate::Mesh::default();
            tess.tessellate_text(
                &crate::TextShape::new(
                    emath::pos2(10.37, 20.61),
                    galley,
                    Color32::BLACK,
                ),
                &mut mesh,
            );
            assert!(!mesh.vertices.is_empty());
            for v in &mesh.vertices {
                assert!(
                    (v.pos.x - v.pos.x.round()).abs() < 1e-4
                        && (v.pos.y - v.pos.y.round()).abs() < 1e-4,
                    "subpixel glyph vertex should snap to physical integer pixels: {:?}",
                    v.pos
                );
            }
        }

        // Restore previous state
        set_dual_source_blending_supported(prev);
    }

    #[test]
    fn cleartype_font_image_uses_3b_subpixel_only_and_zero_copy_clone_with_cow() {
        let mut img = FontImage::new_subpixel([64, 16]);
        assert!(img.pixels.is_empty());
        assert_eq!(img.pixels.capacity(), 0);
        assert_eq!(img.texel_len(), 64 * 16);
        assert_eq!(img.subpixel_rgb.as_ref().unwrap().len(), 64 * 16);

        let src = [[10, 20, 30], [240, 128, 32], [1, 2, 3], [255, 255, 255]];
        img.write_subpixel_rgb_rect((4, 2), 2, 2, &src);

        // Clone shares the underlying Arc buffer with O(1) zero-copy.
        let snapshot = img.clone();
        assert!(snapshot.pixels.is_empty());
        assert!(Arc::ptr_eq(
            img.subpixel_rgb.as_ref().unwrap(),
            snapshot.subpixel_rgb.as_ref().unwrap(),
        ));

        // Mutating while snapshot is alive triggers copy-on-write and preserves snapshot.
        img.set_subpixel_rgb((4, 2), [99, 88, 77]);
        assert!(!Arc::ptr_eq(
            img.subpixel_rgb.as_ref().unwrap(),
            snapshot.subpixel_rgb.as_ref().unwrap(),
        ));
        assert_eq!(snapshot.subpixel_rgb.as_ref().unwrap()[2 * 64 + 4], [10, 20, 30]);
        assert_eq!(img.subpixel_rgb.as_ref().unwrap()[2 * 64 + 4], [99, 88, 77]);
        assert!(img.pixels.is_empty());

        // Dropping snapshot restores unique ownership: subsequent writes mutate in place.
        drop(snapshot);
        let ptr_before = Arc::as_ptr(img.subpixel_rgb.as_ref().unwrap());
        img.set_coverage_linear((5, 3), 0.5);
        img.embolden_glyph((4, 2), 2, 2, 1.5);
        assert_eq!(Arc::as_ptr(img.subpixel_rgb.as_ref().unwrap()), ptr_before);
        assert!(img.pixels.is_empty());

        // Shared resize detaches cleanly without mutating an in-flight clone.
        let before_resize = img.clone();
        assert!(Arc::ptr_eq(
            img.subpixel_rgb.as_ref().unwrap(),
            before_resize.subpixel_rgb.as_ref().unwrap(),
        ));
        img.size[1] = 32;
        img.resize_buffers(64 * 32);
        assert_eq!(before_resize.texel_len(), 64 * 16);
        assert_eq!(img.texel_len(), 64 * 32);
        assert!(img.pixels.is_empty());
        assert_eq!(
            img.subpixel_rgb.as_ref().unwrap()[..64 * 16],
            before_resize.subpixel_rgb.as_ref().unwrap()[..],
        );
    }

    #[test]
    fn cleartype_and_grayscale_write_srgba_rows_match_srgba_pixels_byte_for_byte() {
        let mut ct = FontImage::new_subpixel([13, 7]);
        let mut gray = FontImage::new([13, 7]);
        for y in 0..7 {
            for x in 0..13 {
                let r = ((x * 37 + y * 19) % 256) as u8;
                let g = ((x * 13 + y * 53) % 256) as u8;
                let b = ((x * 71 + y * 29) % 256) as u8;
                ct.set_subpixel_rgb((x, y), [r, g, b]);
                gray.set_coverage_linear((x, y), (r as f32) / 255.0);
            }
        }

        for img in [&ct, &gray] {
            let expected: Vec<Color32> = img.srgba_pixels(None).collect();
            let mut full_out = Vec::new();
            img.write_srgba_pixels(None, &mut full_out);
            assert_eq!(full_out, expected);

            // Chunked strip conversion (3-row strips over 7 rows -> 3 + 3 + 1) matches identically.
            let mut chunked = Vec::new();
            let mut scratch = Vec::new();
            for y0 in (0..img.height()).step_by(3) {
                let y1 = (y0 + 3).min(img.height());
                img.write_srgba_rows(y0..y1, None, &mut scratch);
                chunked.extend_from_slice(&scratch);
            }
            assert_eq!(chunked, expected);

            // Region extraction preserves exact texel output without inflating ClearType pixels.
            let sub = img.region([2, 1], [5, 4]);
            if img.is_subpixel() {
                assert!(sub.pixels.is_empty());
            }
            let sub_iter: Vec<Color32> = sub.srgba_pixels(None).collect();
            let mut sub_out = Vec::new();
            sub.write_srgba_pixels(None, &mut sub_out);
            assert_eq!(sub_out, sub_iter);
            for sy in 0..4 {
                for sx in 0..5 {
                    assert_eq!(sub_out[sy * 5 + sx], expected[(1 + sy) * 13 + (2 + sx)]);
                }
            }
        }

        // Empty 0x0 image works cleanly.
        let empty = FontImage::new([0, 0]);
        let mut empty_out = Vec::new();
        empty.write_srgba_pixels(None, &mut empty_out);
        assert!(empty_out.is_empty());
    }

    #[test]
    fn cleartype_font_image_index_reads_luma_without_allocating_pixels() {
        let mut img = FontImage::new_subpixel([4, 2]);
        img.set_subpixel_rgb((0, 0), [0, 0, 0]);
        img.set_subpixel_rgb((1, 0), [255, 255, 255]);
        img.set_subpixel_rgb((2, 0), [240, 128, 32]);
        assert_eq!(img[(0, 0)], 0.0);
        assert_eq!(img[(1, 0)], 1.0);
        let expected_luma = subpixel_luma([240, 128, 32]);
        assert!((img[(2, 0)] - expected_luma).abs() < 0.005);
        assert!(img.pixels.is_empty(), "Index read must not allocate pixels");
    }

    #[test]
    fn cleartype_font_image_index_mut_demotes_cleanly_for_gpu_uploads_without_dual_buffer_bloat() {
        let mut img = FontImage::new_subpixel([4, 2]);
        img.set_subpixel_rgb((0, 0), [255, 255, 255]);
        img.set_subpixel_rgb((1, 0), [240, 128, 32]);

        // External write via `IndexMut` must drop `subpixel_rgb` and become visible to GPU upload
        // iterators/strip writers/regions instead of silently staying shadowed by `subpixel_rgb`.
        img[(2, 1)] = 0.75;
        assert!(
            !img.is_subpixel() && img.subpixel_rgb.is_none(),
            "IndexMut must release subpixel_rgb instead of keeping both buffers (7 B/texel)"
        );
        assert_eq!(img.pixels.len(), 8);
        assert_eq!(img.texel_len(), 8);
        assert_eq!(img[(0, 0)], 1.0);
        assert!((img[(1, 0)] - subpixel_luma([240, 128, 32])).abs() < 1e-6);
        assert_eq!(img[(2, 1)], 0.75);

        let expected_a = fast_round(0.75 * 255.0);
        let expected_px = Color32::from_rgba_premultiplied(expected_a, expected_a, expected_a, expected_a);
        let srgba: Vec<Color32> = img.srgba_pixels(Some(1.0)).collect();
        assert_eq!(srgba[1 * 4 + 2], expected_px);
        let mut rows_out = Vec::new();
        img.write_srgba_rows(0..2, Some(1.0), &mut rows_out);
        assert_eq!(rows_out, srgba);
        let sub = img.region([2, 1], [1, 1]);
        assert_eq!(sub.srgba_pixels(Some(1.0)).collect::<Vec<_>>(), vec![expected_px]);

        // Subsequent atlas growth must resize `pixels` cleanly without panicking.
        img.size = [4, 4];
        img.resize_buffers(16);
        assert_eq!(img.texel_len(), 16);
        assert_eq!(img[(2, 1)], 0.75);
        assert_eq!(img[(2, 3)], 0.0);
    }
}
