use emath::{remap_clamp, Rect};

use crate::{FontImage, ImageDelta};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Rectu {
    /// inclusive
    min_x: usize,

    /// inclusive
    min_y: usize,

    /// exclusive
    max_x: usize,

    /// exclusive
    max_y: usize,
}

impl Rectu {
    const NOTHING: Self = Self {
        min_x: usize::MAX,
        min_y: usize::MAX,
        max_x: 0,
        max_y: 0,
    };
    const EVERYTHING: Self = Self {
        min_x: 0,
        min_y: 0,
        max_x: usize::MAX,
        max_y: usize::MAX,
    };
}

#[derive(Copy, Clone, Debug)]
struct PrerasterizedDisc {
    r: f32,
    uv: Rectu,
}

/// A pre-rasterized disc (filled circle), somewhere in the texture atlas.
#[derive(Copy, Clone, Debug)]
pub struct PreparedDisc {
    /// The radius of this disc in texels.
    pub r: f32,

    /// Width in texels.
    pub w: f32,

    /// Where in the texture atlas the disc is.
    /// Normalized in 0-1 range.
    pub uv: Rect,
}

/// Cap font atlas width at 4096 px so backends reporting 8192/16384 (`wgpu` / `glow`)
/// do not allocate ultra-wide atlases with excessive per-row memory and upload cost.
pub(crate) const MAX_FONT_ATLAS_WIDTH: usize = 4096;

/// Cap font atlas height at 8192 px (`4096 × 8192 = 33.5M texels`, <= 96 MiB in 3 B/texel ClearType).
pub(crate) const MAX_FONT_ATLAS_HEIGHT: usize = 8192;

/// Rebuild `FontsImpl` when atlas vertical occupancy exceeds 90% (or overflows),
/// leaving 10% headroom against mid-frame overwrites without discarding 20% unused capacity.
pub(crate) const FONT_ATLAS_REBUILD_FILL_RATIO: f32 = 0.90;

/// Double atlas height while small (`32 -> 64 -> ... -> 1024`) to amortize startup
/// warmup, then step linearly by 512 rows so large multi-size sessions avoid doubling
/// multi-dozen-MiB buffers and GPU uploads.
pub(crate) const LINEAR_GROWTH_THRESHOLD: usize = 1024;
pub(crate) const LINEAR_GROWTH_STEP: usize = 512;

/// Contains font data in an atlas, where each character occupied a small rectangle.
///
/// More characters can be added, possibly expanding the texture.
#[derive(Clone)]
pub struct TextureAtlas {
    image: FontImage,

    /// Maximum texture height allowed by the GPU backend (decoupled from `image.width()`
    /// so clamping atlas width to 4096 does not prematurely halve atlas capacity).
    max_height: usize,

    /// What part of the image that is dirty
    dirty: Rectu,

    /// Used for when allocating new rectangles.
    cursor: (usize, usize),

    row_height: usize,

    /// Set when someone requested more space than was available.
    overflowed: bool,
    replacement: (usize, usize),
    overflow_buffer: Option<FontImage>,

    /// pre-rasterized discs of radii `2^i`, where `i` is the index.
    discs: Vec<PrerasterizedDisc>,
}

impl TextureAtlas {
    pub fn new(size: [usize; 2]) -> Self {
        Self::new_with_subpixel(size, false)
    }

    pub(crate) fn new_with_subpixel(size: [usize; 2], subpixel: bool) -> Self {
        Self::new_with_limits(size, size[1].max(size[0]), subpixel)
    }

    pub(crate) fn new_with_limits(size: [usize; 2], max_height: usize, subpixel: bool) -> Self {
        assert!(size[0] >= 1024, "Tiny texture atlas");
        let max_height = max_height.max(size[1]);
        let image = if subpixel {
            FontImage::new_subpixel(size)
        } else {
            FontImage::new(size)
        };
        let mut atlas = Self {
            image,
            max_height,
            dirty: Rectu::EVERYTHING,
            cursor: (0, 0),
            row_height: 0,
            overflowed: false,
            replacement: (0, 0),
            overflow_buffer: None,
            discs: vec![], // will be filled in below
        };

        // Make the top left pixel fully white for `WHITE_UV`, i.e. painting something with solid color:
        let (pos, image) = atlas.allocate((1, 1));
        assert_eq!(pos, (0, 0));
        image.set_coverage_linear(pos, 1.0);

        // Allocate a series of anti-aliased discs used to render small filled circles:
        // TODO(emilk): these circles can be packed A LOT better.
        // In fact, the whole texture atlas could be packed a lot better.
        // for r in [1, 2, 4, 8, 16, 32, 64] {
        //     let w = 2 * r + 3;
        //     let hw = w as i32 / 2;
        const LARGEST_CIRCLE_RADIUS: f32 = 8.0; // keep small so that the initial texture atlas is small
        for i in 0.. {
            let r = 2.0_f32.powf(i as f32 / 2.0 - 1.0);
            if r > LARGEST_CIRCLE_RADIUS {
                break;
            }
            let hw = (r + 0.5).ceil() as i32;
            let w = (2 * hw + 1) as usize;
            let ((x, y), image) = atlas.allocate((w, w));
            for dx in -hw..=hw {
                for dy in -hw..=hw {
                    let distance_to_center = ((dx * dx + dy * dy) as f32).sqrt();
                    let coverage =
                        remap_clamp(distance_to_center, (r - 0.5)..=(r + 0.5), 1.0..=0.0);
                    image.set_coverage_linear(
                        ((x as i32 + hw + dx) as usize, (y as i32 + hw + dy) as usize),
                        coverage,
                    );
                }
            }
            atlas.discs.push(PrerasterizedDisc {
                r,
                uv: Rectu {
                    min_x: x,
                    min_y: y,
                    max_x: x + w,
                    max_y: y + w,
                },
            });
        }

        // Keep an immutable missing-glyph box available even when the last row fills.
        let (pos, image) = atlas.allocate((8, 8));
        for y in 0..8 {
            for x in 0..8 {
                if x == 0 || y == 0 || x == 7 || y == 7 {
                    image.set_coverage_linear((pos.0 + x, pos.1 + y), 1.0);
                }
            }
        }
        atlas.replacement = pos;
        atlas
    }

    pub fn size(&self) -> [usize; 2] {
        self.image.size
    }

    /// Returns the locations and sizes of pre-rasterized discs (filled circles) in this atlas.
    pub fn prepared_discs(&self) -> Vec<PreparedDisc> {
        let size = self.size();
        let inv_w = 1.0 / size[0] as f32;
        let inv_h = 1.0 / size[1] as f32;
        self.discs
            .iter()
            .map(|disc| {
                let r = disc.r;
                let Rectu {
                    min_x,
                    min_y,
                    max_x,
                    max_y,
                } = disc.uv;
                let w = max_x - min_x;
                let uv = Rect::from_min_max(
                    emath::pos2(min_x as f32 * inv_w, min_y as f32 * inv_h),
                    emath::pos2(max_x as f32 * inv_w, max_y as f32 * inv_h),
                );
                PreparedDisc { r, w: w as f32, uv }
            })
            .collect()
    }

    pub(crate) fn max_height(&self) -> usize {
        self.max_height.max(self.image.height())
    }

    /// When this get high, it might be time to clear and start over!
    pub fn fill_ratio(&self) -> f32 {
        if self.overflowed {
            1.0
        } else {
            (self.cursor.1 + self.row_height) as f32 / self.max_height() as f32
        }
    }

    /// The texture options suitable for a font texture
    #[inline]
    pub fn texture_options() -> crate::textures::TextureOptions {
        if crate::text::cleartype_subpixel_active() {
            crate::textures::TextureOptions::NEAREST
        } else {
            crate::textures::TextureOptions::LINEAR
        }
    }

    /// The full font atlas image.
    #[inline]
    pub fn image(&self) -> &FontImage {
        &self.image
    }

    /// Call to get the change to the image since last call.
    pub fn take_delta(&mut self) -> Option<ImageDelta> {
        let texture_options = if self.image.is_subpixel() {
            crate::textures::TextureOptions::NEAREST
        } else {
            crate::textures::TextureOptions::LINEAR
        };

        let dirty = std::mem::replace(&mut self.dirty, Rectu::NOTHING);
        if dirty == Rectu::NOTHING {
            None
        } else if dirty == Rectu::EVERYTHING {
            Some(ImageDelta::full(self.image.clone(), texture_options))
        } else {
            let pos = [dirty.min_x, dirty.min_y];
            let size = [dirty.max_x - dirty.min_x, dirty.max_y - dirty.min_y];
            let region = self.image.region(pos, size);
            Some(ImageDelta::partial(pos, region, texture_options))
        }
    }

    pub(crate) fn replacement(&self) -> (usize, usize) {
        self.replacement
    }

    pub(crate) fn try_allocate_glyph(
        &mut self,
        (w, h): (usize, usize),
    ) -> Option<((usize, usize), &mut FontImage)> {
        let needs_row = self.cursor.0.saturating_add(w) > self.image.width();
        let end = if needs_row {
            self.cursor.1.saturating_add(self.row_height).saturating_add(1).saturating_add(h)
        } else {
            self.cursor.1.saturating_add(self.row_height.max(h))
        };
        if w > self.image.width() || end > self.max_height() {
            self.overflowed = true;
            return None;
        }
        Some(self.allocate((w, h)))
    }

    /// A full atlas never recycles a live rectangle. Legacy raw writes go to
    /// an isolated buffer on overflow. Fonts use the fallible path instead.
    pub fn allocate(&mut self, (w, h): (usize, usize)) -> ((usize, usize), &mut FontImage) {
        /// On some low-precision GPUs (my old iPad) characters get muddled up
        /// if we don't add some empty pixels between the characters.
        /// On modern high-precision GPUs this is not needed.
        const PADDING: usize = 1;

        assert!(
            w <= self.image.width(),
            "Tried to allocate a {} wide glyph in a {} wide texture atlas",
            w,
            self.image.width()
        );
        if self.cursor.0 + w > self.image.width() {
            // New row:
            self.cursor.0 = 0;
            self.cursor.1 += self.row_height + PADDING;
            self.row_height = 0;
        }

        self.row_height = self.row_height.max(h);

        let required_height = self.cursor.1 + self.row_height;

        let max_height = self.max_height();
        if required_height > max_height {
            self.overflowed = true;
            let size = [w, h.min(max_height)];
            let buffer = if self.image.is_subpixel() {
                FontImage::new_subpixel(size)
            } else {
                FontImage::new(size)
            };
            return ((0, 0), self.overflow_buffer.insert(buffer));
        } else if resize_to_min_height(&mut self.image, required_height, max_height) {
            self.dirty = Rectu::EVERYTHING;
        }

        let pos = self.cursor;
        self.cursor.0 += w + PADDING;

        self.dirty.min_x = self.dirty.min_x.min(pos.0);
        self.dirty.min_y = self.dirty.min_y.min(pos.1);
        self.dirty.max_x = self.dirty.max_x.max(pos.0 + w);
        self.dirty.max_y = self.dirty.max_y.max(pos.1 + h);

        (pos, &mut self.image)
    }
}

pub(crate) fn next_atlas_height(
    current_height: usize,
    required_height: usize,
    max_height: usize,
) -> usize {
    let mut next_h = current_height.max(1);
    while next_h < required_height {
        if next_h < LINEAR_GROWTH_THRESHOLD {
            next_h *= 2;
        } else {
            next_h += LINEAR_GROWTH_STEP;
        }
    }
    next_h.min(max_height.max(current_height))
}

fn resize_to_min_height(image: &mut FontImage, required_height: usize, max_height: usize) -> bool {
    let new_height = next_atlas_height(image.height(), required_height, max_height);
    if new_height > image.height() {
        image.size[1] = new_height;
    }

    let target_len = image.width() * image.height();
    if target_len > image.texel_len() {
        image.resize_buffers(target_len);
        true
    } else {
        false
    }
}

#[cfg(test)]
mod atlas_limits_and_growth_tests {
    use std::sync::Arc;

    use super::*;
    use crate::{
        text::{FontDefinitions, Fonts},
        ImageData,
    };

    #[test]
    fn fonts_clamps_atlas_width_to_4096_and_decouples_max_height_up_to_8192() {
        let _serial = crate::image::DUAL_SOURCE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (max_side, expected_w, expected_max_h) in [
            (16_384, MAX_FONT_ATLAS_WIDTH, MAX_FONT_ATLAS_HEIGHT),
            (8_192, MAX_FONT_ATLAS_WIDTH, MAX_FONT_ATLAS_HEIGHT),
            (4_096, 4_096, 4_096),
            (2_048, 2_048, 2_048),
        ] {
            let fonts = Fonts::new(1.0, max_side, FontDefinitions::default());
            assert_eq!(fonts.max_texture_side(), max_side);
            let atlas = fonts.texture_atlas();
            let atlas = atlas.lock();
            assert_eq!(atlas.size(), [expected_w, 32]);
            assert_eq!(atlas.max_height(), expected_max_h);
        }
    }

    #[test]
    fn atlas_height_doubles_until_1024_then_steps_by_512_capped_at_max_height() {
        let mut h = 32;
        let expected_seq = [64, 128, 256, 512, 1024, 1536, 2048, 2560, 3072];
        for expected in expected_seq {
            h = next_atlas_height(h, h + 1, 8192);
            assert_eq!(h, expected);
        }
        // Exact boundary at max_height must never overshoot max_height.
        assert_eq!(next_atlas_height(7680, 8192, 8192), 8192);
        assert_eq!(next_atlas_height(8192, 8192, 8192), 8192);
        assert_eq!(next_atlas_height(1536, 2048, 2048), 2048);

        // Verify live TextureAtlas grows in stepped increments without exceeding max_height,
        // and uses max_height (8192) rather than width (4096) as the fill_ratio denominator.
        let mut atlas = TextureAtlas::new_with_limits([4096, 32], 8192, true);
        let mut observed_heights = vec![atlas.size()[1]];
        while atlas.size()[1] < 2048 {
            let ((x, y), img) = atlas.allocate((4096, 256));
            img.set_coverage_linear((x, y), 1.0);
            let cur_h = atlas.size()[1];
            if *observed_heights.last().unwrap() != cur_h {
                observed_heights.push(cur_h);
            }
        }
        assert_eq!(observed_heights, vec![32, 512, 1024, 1536, 2048]);
        assert!(atlas.image().pixels.is_empty());
        assert_eq!(atlas.image().texel_len(), 4096 * 2048);
        // At ~1536..2048 rows used out of max_height=8192, fill_ratio stays well below 0.30.
        assert!(atlas.fill_ratio() < 0.30, "got fill_ratio={}", atlas.fill_ratio());
    }

    #[test]
    fn cleartype_atlas_take_delta_is_zero_copy_on_growth_and_mutates_in_place_after_drop() {
        let mut atlas = TextureAtlas::new_with_limits([1024, 32], 2048, true);

        // 1. Initial full delta shares the exact same Arc backing buffer (O(1) zero-copy).
        let d0 = atlas.take_delta().expect("initial full delta");
        assert!(d0.is_whole());
        let ImageData::Font(img0) = &d0.image else {
            panic!("expected FontImage");
        };
        assert!(img0.pixels.is_empty());
        assert!(Arc::ptr_eq(
            atlas.image().subpixel_rgb.as_ref().unwrap(),
            img0.subpixel_rgb.as_ref().unwrap(),
        ));
        // Renderer drops delta after uploading to GPU -> strong_count returns to 1.
        drop(d0);

        // 2. Non-expanding glyph allocation mutates in place (same Arc pointer) and emits partial delta.
        let ptr_before = Arc::as_ptr(atlas.image().subpixel_rgb.as_ref().unwrap());
        let (pos, img) = atlas.allocate((16, 16));
        img.write_subpixel_rgb_rect(pos, 16, 16, &vec![[200, 100, 50]; 16 * 16]);
        assert_eq!(
            Arc::as_ptr(atlas.image().subpixel_rgb.as_ref().unwrap()),
            ptr_before
        );
        let d1 = atlas.take_delta().expect("partial delta");
        assert!(!d1.is_whole());
        let ImageData::Font(patch) = &d1.image else {
            panic!("expected partial FontImage");
        };
        assert!(patch.pixels.is_empty());
        assert_eq!(patch.size, [16, 16]);
        assert_eq!(patch.texel_len(), 16 * 16);
        drop(d1);

        // 3. Growth frame emits full delta with O(1) Arc sharing and empty pixels.
        let (_pos, _img) = atlas.allocate((1024, 48));
        assert_eq!(atlas.size(), [1024, 128]);
        let d2 = atlas.take_delta().expect("growth full delta");
        assert!(d2.is_whole());
        let ImageData::Font(grown) = &d2.image else {
            panic!("expected grown FontImage");
        };
        assert!(grown.pixels.is_empty());
        assert_eq!(grown.texel_len(), 1024 * 128);
        assert!(Arc::ptr_eq(
            atlas.image().subpixel_rgb.as_ref().unwrap(),
            grown.subpixel_rgb.as_ref().unwrap(),
        ));
    }

    #[test]
    fn fonts_begin_pass_rebuilds_only_above_90_percent_fill_ratio_or_overflow() {
        let _serial = crate::image::DUAL_SOURCE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let fonts = Fonts::new(1.0, 2048, FontDefinitions::default());
        let atlas_initial = fonts.texture_atlas();
        {
            let mut a = atlas_initial.lock();
            assert_eq!(a.size(), [2048, 32]);
            assert_eq!(a.max_height(), 2048);
            // Push occupancy past 80% (~84%) but still <= 90%: must NOT trigger rebuild.
            while a.fill_ratio() <= 0.82 {
                let _ = a.allocate((2048, 128));
            }
            assert!(a.fill_ratio() > 0.80);
            assert!(a.fill_ratio() <= FONT_ATLAS_REBUILD_FILL_RATIO);
        }

        fonts.begin_pass(1.0, 2048);
        assert!(
            Arc::ptr_eq(&atlas_initial, &fonts.texture_atlas()),
            "atlas between 80% and 90% must not rebuild prematurely"
        );

        // Push occupancy strictly above 90%: next begin_pass must rebuild cleanly.
        {
            let mut a = atlas_initial.lock();
            while a.fill_ratio() <= FONT_ATLAS_REBUILD_FILL_RATIO {
                let _ = a.allocate((2048, 128));
            }
            assert!(a.size()[1] <= 2048, "height must never exceed max_height");
        }
        fonts.begin_pass(1.0, 2048);
        let atlas_rebuilt = fonts.texture_atlas();
        assert!(
            !Arc::ptr_eq(&atlas_initial, &atlas_rebuilt),
            "atlas above 90% must trigger FontsImpl rebuild"
        );
        assert_eq!(atlas_rebuilt.lock().size(), [2048, 32]);
        assert!(atlas_rebuilt.lock().fill_ratio() < 0.05);

        // Overflow safety: allocating beyond max_height wraps cursor without panic and rebuilds next pass.
        {
            let mut a = atlas_rebuilt.lock();
            let mut allocated_after_overflow = false;
            for _ in 0..32 {
                let (pos, img) = a.allocate((2048, 256));
                img.set_coverage_linear(pos, 1.0);
                if a.overflowed {
                    allocated_after_overflow = true;
                    break;
                }
            }
            assert!(allocated_after_overflow);
            assert_eq!(a.fill_ratio(), 1.0);
            assert!(a.size()[1] <= 2048);
        }
        fonts.begin_pass(1.0, 2048);
        let atlas_after_overflow = fonts.texture_atlas();
        assert!(!Arc::ptr_eq(&atlas_rebuilt, &atlas_after_overflow));
        assert_eq!(atlas_after_overflow.lock().size(), [2048, 32]);
    }
}
