//! Moves a picture between the two ways a sheet can hold one: floating over the cells, with a
//! frame, crop, rotation and flips of its own, or inside a cell, as plain pixels. Single and
//! batch conversions share this, and [`picture_origin`] remembers what the way back needs.

use std::sync::Arc;

use anyhow::{Context as _, Result};
use image::{DynamicImage, GenericImageView as _, Rgba, RgbaImage};
use sheetcore::cell_images::CellImage;
use sheetcore::image_batch::fit_picture_to_cell_anchor;
use sheetcore::model::Sheet;
use sheetcore::pic::{EMU_PER_PX, Picture};
use sheetcore::picture_origin::{self, PictureOrigin};

use super::worker::{encode_dynamic_image, prepare_image_bytes, probe_image_bytes};

/// Tells the user why a picture will come back without its crop and rotation.
pub(crate) const ORIGINAL_NOT_KEPT: &str =
    "图片较大，未能连同裁剪前的原图一起保存，转回浮动图片时会保持现在的样子";

/// Longest edge of a picture turned by an odd angle. It needs transparent corners and with them
/// a format that packs photos badly; the original keeps the full resolution.
const MAX_TILTED_EDGE_PX: f64 = 1600.0;

pub(super) struct Embedded {
    pub(super) asset: CellImage,
    /// The transformations were drawn in for good, because the original did not fit in `limit`.
    pub(super) original_lost: bool,
}

/// The cell picture for a floating one. With `draw` it looks the way the floating picture did,
/// otherwise the cell shows the whole file. `limit` is for the resulting file.
pub(super) fn embed(
    raw: &[u8],
    origin: &PictureOrigin,
    alt: String,
    draw: bool,
    limit: usize,
) -> Result<Embedded> {
    let raw = picture_origin::strip(raw).into_owned();
    let (mut base, mut ext, mut width, mut height) = prepare_image_bytes(raw, None, true)?;
    if ext == "bmp" {
        // This format has no place for the record.
        let img = super::decode_image_for_transcode(&base, Some(image::ImageFormat::Bmp))?;
        let (png, png_ext) = encode_dynamic_image(&img, false, 90)?;
        (base, ext) = (png, png_ext.to_owned());
    }
    let fits = |file: Option<Vec<u8>>| file.filter(|file| file.len() <= limit);
    let mut original_lost = false;
    let data = if draw && origin.is_transformed() {
        let (shown, shown_ext, size) = draw_transformed(&base, origin)?;
        (width, height) = size;
        let original = Some((base.as_slice(), ext.as_str()));
        let data = fits(picture_origin::attach(&shown, origin, original)).unwrap_or_else(|| {
            original_lost = true;
            fits(picture_origin::attach(&shown, &origin.flattened(), None)).unwrap_or(shown)
        });
        ext = shown_ext;
        data
    } else {
        if draw {
            (width, height) = stretched((width, height), origin);
        }
        fits(picture_origin::attach(&base, origin, None)).unwrap_or(base)
    };
    let asset = CellImage { data: Arc::new(data), ext, alt, width, height };
    Ok(Embedded { asset, original_lost })
}

/// The floating picture for the one shown in `cell`: the picture it once was, or else a new one
/// placed at the cell. `fit_in_cell` makes it fit inside the cell in either case.
pub(super) fn float(
    sheet: &Sheet,
    cell: (u32, u32),
    asset: &CellImage,
    fit_in_cell: bool,
) -> Result<Picture> {
    let normal = |ext: &str| match ext.to_ascii_lowercase().as_str() {
        "jpg" => "jpeg".to_owned(),
        other => other.to_owned(),
    };
    let mut pic = Picture {
        name: if asset.alt.trim().is_empty() {
            format!("图片_{}", crate::cell_name(cell.0, cell.1))
        } else {
            asset.alt.clone()
        },
        ..Picture::default()
    };
    let kept = picture_origin::read(&asset.data).and_then(|kept| {
        let ext = kept.ext.unwrap_or_else(|| normal(&asset.ext));
        let readable = probe_image_bytes(&kept.bytes).is_ok_and(|(_, found, ..)| found == ext);
        readable.then_some((kept.origin, kept.bytes, ext))
    });
    let data = if let Some((origin, bytes, ext)) = kept {
        let origin = if fit_in_cell { origin.fitted_to_cell(sheet, cell) } else { origin };
        origin.apply_to(sheet, cell, &mut pic);
        pic.ext = ext;
        Arc::new(bytes)
    } else {
        let shown = picture_origin::strip_shared(&asset.data);
        pic.ext = normal(&asset.ext);
        let (mut width, mut height) = super::upright_size(asset, None);
        let data = if matches!(pic.ext.as_str(), "png" | "jpeg" | "gif" | "bmp") {
            shown
        } else {
            // Excel shows no other formats in a drawing.
            let bytes;
            (bytes, pic.ext, width, height) = prepare_image_bytes(shown.to_vec(), None, true)
                .context("转换图片格式失败")?;
            Arc::new(bytes)
        };
        (pic.rect, pic.off) =
            fit_picture_to_cell_anchor(sheet, cell.0, cell.1, width, height, fit_in_cell);
        data
    };
    pic.part = sheetcore::pic_write::memory_part(&data, &pic.ext);
    pic.data = Some(data);
    Ok(pic)
}

/// The size with which `size` pixels fill the frame, which may be stretched.
fn stretched((w, h): (u32, u32), origin: &PictureOrigin) -> (u32, u32) {
    let (w, h) = (f64::from(w.max(1)), f64::from(h.max(1)));
    let frame = origin.width_emu as f64 / origin.height_emu as f64;
    let (mut nw, mut nh) = match frame / (w / h) {
        // The rounding of a frame that was meant to keep the proportions.
        ratio if (ratio - 1.0).abs() < 0.01 => (w, h),
        ratio if ratio > 1.0 => (h * frame, h),
        _ => (w, w / frame),
    };
    // Only the proportions matter, so an extreme shape is described by a smaller size.
    let shrink = (16_000_000.0 / (nw * nh)).sqrt();
    if shrink < 1.0 && (nw, nh) != (w, h) {
        (nw, nh) = (nw * shrink, nh * shrink);
    }
    let side = |v: f64| (v.round() as u32).max(1);
    (side(nw), side(nh))
}

/// Draws crop, flips and rotation in, in the order the sheet applies them. Returns the file, its
/// format and the size to show it with.
fn draw_transformed(base: &[u8], origin: &PictureOrigin) -> Result<(Vec<u8>, String, (u32, u32))> {
    let (format, ..) = probe_image_bytes(base)?;
    let mut img = super::decode_image_for_transcode(base, Some(format)).context("图片解码失败")?;
    if origin.is_cropped() {
        let (w, h) = img.dimensions();
        let [l, t, r, b] = origin.crop;
        // The same bounds as on the sheet.
        let span = |from: f32, to: f32, size: u32| {
            let from = from.clamp(0.0, 0.9);
            let to = (1.0 - to).clamp((from + 0.02).min(1.0), 1.0);
            let at = |v: f32| (v * size as f32).round() as u32;
            let start = at(from).min(size.saturating_sub(1));
            (start, at(to).clamp(start + 1, size.max(start + 1)) - start)
        };
        let ((x, width), (y, height)) = (span(l, r, w), span(t, b, h));
        img = img.crop_imm(x, y, width, height);
    }
    if origin.flip_h {
        img = img.fliph();
    }
    if origin.flip_v {
        img = img.flipv();
    }
    let mut size = stretched(img.dimensions(), origin);
    img = match origin.quarter_turns() {
        Some(0) => img,
        Some(1) => img.rotate90(),
        Some(2) => img.rotate180(),
        Some(_) => img.rotate270(),
        None => {
            let turned = tilt(&img, size, origin);
            size = turned.dimensions();
            DynamicImage::ImageRgba8(turned)
        }
    };
    if matches!(origin.quarter_turns(), Some(1 | 3)) {
        size = (size.1, size.0);
    }
    let prefer_jpeg = format == image::ImageFormat::Jpeg && !img.color().has_alpha();
    let (file, ext) = encode_dynamic_image(&img, prefer_jpeg, 90)?;
    Ok((file, ext.to_owned(), size))
}

/// Turns the picture, stretched to `size`, clockwise by an angle that is not a quarter turn.
fn tilt(img: &DynamicImage, size: (u32, u32), origin: &PictureOrigin) -> RgbaImage {
    let (sin, cos) = f64::from(origin.rot_deg).to_radians().sin_cos();
    let outer = |w: f64, h: f64| (w * cos.abs() + h * sin.abs(), w * sin.abs() + h * cos.abs());
    let (natural_w, natural_h) = outer(size.0.into(), size.1.into());
    let natural = natural_w.max(natural_h);
    let (seen_w, seen_h) = origin.rotated_size_emu();
    let seen = seen_w.max(seen_h) as f64 / EMU_PER_PX;
    let scale = natural.max(seen).min(MAX_TILTED_EDGE_PX) / natural;
    let side = |v: u32| ((f64::from(v) * scale).round() as u32).max(1);
    let (sw, sh) = (side(size.0), side(size.1));
    let src = img.resize_exact(sw, sh, image::imageops::FilterType::Triangle).to_rgba8();

    let (w, h) = (f64::from(sw), f64::from(sh));
    let (out_w, out_h) = outer(w, h);
    let (out_w, out_h) = ((out_w.ceil() as u32).max(1), (out_h.ceil() as u32).max(1));
    // Alpha comes first, so that the transparent surroundings do not darken the edges.
    let pixel = |x: i64, y: i64| -> [f64; 4] {
        if x < 0 || y < 0 || x >= i64::from(sw) || y >= i64::from(sh) {
            return [0.0; 4];
        }
        let [r, g, b, a] = src.get_pixel(x as u32, y as u32).0.map(f64::from);
        [r * a, g * a, b * a, a]
    };
    RgbaImage::from_fn(out_w, out_h, |x, y| {
        let dx = f64::from(x) + 0.5 - f64::from(out_w) / 2.0;
        let dy = f64::from(y) + 0.5 - f64::from(out_h) / 2.0;
        let sx = dx * cos + dy * sin + w / 2.0 - 0.5;
        let sy = dy * cos - dx * sin + h / 2.0 - 0.5;
        if sx <= -1.0 || sy <= -1.0 || sx >= w || sy >= h {
            return Rgba([0; 4]);
        }
        let (x0, y0) = (sx.floor(), sy.floor());
        let (fx, fy) = (sx - x0, sy - y0);
        let (x0, y0) = (x0 as i64, y0 as i64);
        let corners = [
            (pixel(x0, y0), (1.0 - fx) * (1.0 - fy)),
            (pixel(x0 + 1, y0), fx * (1.0 - fy)),
            (pixel(x0, y0 + 1), (1.0 - fx) * fy),
            (pixel(x0 + 1, y0 + 1), fx * fy),
        ];
        let sum = |i: usize| corners.iter().map(|(p, weight)| p[i] * weight).sum::<f64>();
        let alpha = sum(3);
        if alpha < 0.5 {
            return Rgba([0; 4]);
        }
        let channel = |i: usize| (sum(i) / alpha).round().clamp(0.0, 255.0) as u8;
        Rgba([channel(0), channel(1), channel(2), alpha.round().min(255.0) as u8])
    })
}


#[cfg(test)]
mod m5p2c_q;
