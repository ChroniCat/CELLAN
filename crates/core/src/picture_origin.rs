//! Remembers what a floating picture was before it went into a cell.
//!
//! A cell picture has no crop, rotation, flips or size of its own, so the picture shown in the
//! cell has them drawn in. The record kept here holds the settings and, when the shown pixels
//! differ, the picture they were applied to. It sits inside the shown image file, in a block
//! that image readers skip: saving, undo, copies between workbooks and rooms, also those with
//! older members, carry it along without knowing about it. A program that rewrites the image
//! drops the block, and the picture then floats the way it looks in the cell.
//!
//! Whoever takes the image out of the workbook calls [`strip`], because the record can hold
//! parts of the picture that were cropped away.

use crate::layout::Axis;
use crate::model::Sheet;
use crate::pic::{
    EMU_PER_PX, MAX_PICTURE_DIM_EMU, MAX_PICTURE_POS_EMU, MIN_PICTURE_EMU, Picture,
    PicturePlacement, visible_axis_cow,
};
use base64::{Engine, engine::general_purpose::STANDARD_NO_PAD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::ops::Range;
use std::sync::Arc;

/// Ancillary, private and not to be copied by editors that change the pixels.
const PNG_CHUNK: &[u8; 4] = b"clOR";
const JPEG_ID: &[u8] = b"CELLAN-ORIGIN\0";
const GIF_ID: &[u8; 11] = b"CELLANORIG1";

/// The settings of a floating picture, with its frame measured from the cell it went into.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PictureOrigin {
    /// The frame before rotation.
    pub width_emu: i64,
    pub height_emu: i64,
    /// From the top left corner of the cell to that of the frame.
    pub dx_emu: i64,
    pub dy_emu: i64,
    #[serde(default)]
    pub placement: PicturePlacement,
    #[serde(default)]
    pub rot_deg: f32,
    #[serde(default)]
    pub flip_h: bool,
    #[serde(default)]
    pub flip_v: bool,
    #[serde(default)]
    pub crop: [f32; 4],
}

/// The picture to float again: its file, format and settings.
#[derive(Clone, Debug, PartialEq)]
pub struct KeptPicture {
    pub origin: PictureOrigin,
    pub bytes: Vec<u8>,
    /// `None` when the file is the one shown in the cell.
    pub ext: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Header {
    origin: PictureOrigin,
    /// Digest of the shown image, so that a block copied into another image is not trusted.
    shown: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    original: Option<Original>,
}

#[derive(Serialize, Deserialize)]
struct Original {
    ext: String,
    len: usize,
}

fn emu(px: f64) -> i64 {
    (px * EMU_PER_PX).round() as i64
}

fn px(emu: i64) -> f64 {
    emu as f64 / EMU_PER_PX
}

/// The item an unzoomed position falls into, and the distance from its start.
pub(crate) fn locate(axis: &Axis, at: f64, last: u32) -> (u32, i64) {
    // Half an EMU, so that a position on a border belongs to the item it starts.
    const EPS: f64 = 0.5 / EMU_PER_PX;
    let at = at.max(0.0);
    let mut i = axis.index_at(at as f32).min(last);
    // `index_at` works in single precision and can be off by an item far down the sheet.
    for _ in 0..64 {
        if i > 0 && axis.start_position(i) > at + EPS {
            i -= 1;
        } else if i < last && axis.start_position(i + 1) <= at + EPS {
            i += 1;
        } else {
            break;
        }
    }
    let inside = (at - axis.start_position(i)).clamp(0.0, f64::from(axis.size(i)).max(0.0));
    (i, emu(inside))
}

impl PictureOrigin {
    /// Reads the settings of `pic`, which goes into `cell` (the top left one of a merged range).
    pub fn of(sheet: &Sheet, pic: &Picture, cell: (u32, u32)) -> Self {
        let finite = |v: f32| if v.is_finite() { v } else { 0.0 };
        let (r1, c1, r2, c2) = pic.rect;
        let start = |axis: &Axis, i: u32, off: i64| {
            axis.start_position(i)
                + f64::from(crate::pic::clamp_cell_offset_px(off, axis.size(i)))
        };
        let (mut cell_at, x0, y0, width, height);
        cell_at = (sheet.cols.start_position(cell.1), sheet.rows.start_position(cell.0));
        match pic.placement {
            // Measured as if no row or column were hidden, which is what the anchor means.
            PicturePlacement::TwoCell { .. } => {
                x0 = start(&sheet.cols, c1, pic.off[0]);
                y0 = start(&sheet.rows, r1, pic.off[1]);
                let end = |axis: &Axis, i: u32, off: i64, from: f64| {
                    let at = start(axis, i, off);
                    if at - from < 1.0 { axis.start_position(i) + f64::from(axis.size(i)) } else { at }
                };
                width = end(&sheet.cols, c2, pic.off[2], x0) - x0;
                height = end(&sheet.rows, r2, pic.off[3], y0) - y0;
            }
            PicturePlacement::OneCell { width_emu, height_emu } => {
                x0 = start(&sheet.cols, c1, pic.off[0]);
                y0 = start(&sheet.rows, r1, pic.off[1]);
                (width, height) = (px(width_emu), px(height_emu));
            }
            // Its position counts from the corner of the sheet as shown.
            PicturePlacement::Absolute { x_emu, y_emu, width_emu, height_emu } => {
                let (cols, rows) = visible_axes(sheet);
                cell_at = (cols.start_position(cell.1), rows.start_position(cell.0));
                (x0, y0) = (px(x_emu.max(0)), px(y_emu.max(0)));
                (width, height) = (px(width_emu), px(height_emu));
            }
        }
        Self {
            width_emu: emu(width).clamp(MIN_PICTURE_EMU, MAX_PICTURE_DIM_EMU),
            height_emu: emu(height).clamp(MIN_PICTURE_EMU, MAX_PICTURE_DIM_EMU),
            dx_emu: emu(x0 - cell_at.0),
            dy_emu: emu(y0 - cell_at.1),
            placement: pic.placement,
            rot_deg: finite(pic.rot_deg).rem_euclid(360.0),
            flip_h: pic.flip_h,
            flip_v: pic.flip_v,
            crop: pic.crop.map(|v| finite(v).clamp(0.0, 1.0)),
        }
    }

    fn valid(&self) -> bool {
        let size = MIN_PICTURE_EMU..=MAX_PICTURE_DIM_EMU;
        let place = -MAX_PICTURE_POS_EMU..=MAX_PICTURE_POS_EMU;
        size.contains(&self.width_emu)
            && size.contains(&self.height_emu)
            && place.contains(&self.dx_emu)
            && place.contains(&self.dy_emu)
            && self.placement.is_valid_wire()
            && self.rot_deg.is_finite()
            && self.crop.iter().all(|v| (0.0..=1.0).contains(v))
    }

    pub fn is_cropped(&self) -> bool {
        self.crop.iter().any(|&v| v > 1e-4)
    }

    /// The rotation as whole quarter turns, or `None` for any other angle.
    pub fn quarter_turns(&self) -> Option<u8> {
        let turns = self.rot_deg.rem_euclid(360.0) / 90.0;
        ((turns - turns.round()).abs() * 90.0 <= 0.05).then(|| turns.round() as u8 % 4)
    }

    /// Whether the picture looks different from its file (a stretched frame aside).
    pub fn is_transformed(&self) -> bool {
        self.is_cropped() || self.flip_h || self.flip_v || self.quarter_turns() != Some(0)
    }

    /// The box the rotated frame takes up.
    pub fn rotated_size_emu(&self) -> (i64, i64) {
        let (w, h) = (self.width_emu, self.height_emu);
        match self.quarter_turns() {
            Some(0 | 2) => (w, h),
            Some(_) => (h, w),
            None => {
                let (sin, cos) = f64::from(self.rot_deg).to_radians().sin_cos();
                let (w, h, sin, cos) = (w as f64, h as f64, sin.abs(), cos.abs());
                ((w * cos + h * sin).round() as i64, (w * sin + h * cos).round() as i64)
            }
        }
    }

    /// For a picture whose transformations were drawn in for good: the same place and size.
    pub fn flattened(&self) -> Self {
        let (w, h) = self.rotated_size_emu();
        Self {
            width_emu: w.clamp(MIN_PICTURE_EMU, MAX_PICTURE_DIM_EMU),
            height_emu: h.clamp(MIN_PICTURE_EMU, MAX_PICTURE_DIM_EMU),
            dx_emu: self.dx_emu + (self.width_emu - w) / 2,
            dy_emu: self.dy_emu + (self.height_emu - h) / 2,
            placement: self.placement,
            rot_deg: 0.0,
            flip_h: false,
            flip_v: false,
            crop: [0.0; 4],
        }
    }

    /// The same picture, made to fit inside `cell` with its rotation.
    pub fn fitted_to_cell(&self, sheet: &Sheet, cell: (u32, u32)) -> Self {
        let (r1, c1, r2, c2) =
            sheet.merges.at(cell.0, cell.1).unwrap_or((cell.0, cell.1, cell.0, cell.1));
        let span = |axis: &Axis, a: u32, b: u32| {
            (axis.start_position(b) + f64::from(axis.size(b)) - axis.start_position(a)) as f32
        };
        let (w, h) = self.rotated_size_emu();
        let (x0, y0, x1, y1) = crate::image_batch::contain_box_in_slot(
            0.0,
            0.0,
            span(&sheet.cols, c1, c2),
            span(&sheet.rows, r1, r2),
            u32::try_from(w).unwrap_or(u32::MAX),
            u32::try_from(h).unwrap_or(u32::MAX),
        );
        // The frame before the turn may be larger than the cell, but cannot start before the sheet.
        let room = |start: f64, a: f32, b: f32, side: i64| {
            2.0 * (start + f64::from(a + b) / 2.0) * EMU_PER_PX / side.max(1) as f64
        };
        let scale = (f64::from(x1 - x0) * EMU_PER_PX / w.max(1) as f64)
            .min(room(sheet.cols.start_position(c1), x0, x1, self.width_emu))
            .min(room(sheet.rows.start_position(r1), y0, y1, self.height_emu));
        let side = |v: i64| ((v as f64 * scale).round() as i64).max(MIN_PICTURE_EMU);
        let (width_emu, height_emu) = (side(self.width_emu), side(self.height_emu));
        Self {
            width_emu,
            height_emu,
            dx_emu: emu(f64::from(x0 + x1) / 2.0) - width_emu / 2,
            dy_emu: emu(f64::from(y0 + y1) / 2.0) - height_emu / 2,
            ..self.clone()
        }
    }

    /// Puts the frame and settings on `pic`, counted from where `cell` is now.
    pub fn apply_to(&self, sheet: &Sheet, cell: (u32, u32), pic: &mut Picture) {
        const LAST_ROW: u32 = crate::sync::MAX_ROWS - 1;
        const LAST_COL: u32 = crate::sync::MAX_COLS - 1;
        let (width_emu, height_emu) = (self.width_emu, self.height_emu);
        let x0 = (sheet.cols.start_position(cell.1) + px(self.dx_emu)).max(0.0);
        let y0 = (sheet.rows.start_position(cell.0) + px(self.dy_emu)).max(0.0);
        let (c1, dx1) = locate(&sheet.cols, x0, LAST_COL);
        let (r1, dy1) = locate(&sheet.rows, y0, LAST_ROW);
        let (c2, dx2) = locate(&sheet.cols, x0 + px(width_emu), LAST_COL);
        let (r2, dy2) = locate(&sheet.rows, y0 + px(height_emu), LAST_ROW);
        pic.rect = (r1, c1, r2, c2);
        pic.off = [dx1, dy1, dx2, dy2];
        pic.placement = match self.placement {
            two_cell @ PicturePlacement::TwoCell { .. } => two_cell,
            PicturePlacement::OneCell { .. } => PicturePlacement::OneCell { width_emu, height_emu },
            PicturePlacement::Absolute { .. } => {
                let (cols, rows) = visible_axes(sheet);
                let at = |start: f64, d: i64| (emu(start) + d).clamp(0, MAX_PICTURE_POS_EMU);
                PicturePlacement::Absolute {
                    x_emu: at(cols.start_position(cell.1), self.dx_emu),
                    y_emu: at(rows.start_position(cell.0), self.dy_emu),
                    width_emu,
                    height_emu,
                }
            }
        };
        pic.reconcile_rect_for_sheet(sheet);
        pic.rot_deg = self.rot_deg;
        pic.flip_h = self.flip_h;
        pic.flip_v = self.flip_v;
        pic.crop = self.crop;
    }
}

fn visible_axes(sheet: &Sheet) -> (Cow<'_, Axis>, Cow<'_, Axis>) {
    (
        visible_axis_cow(&sheet.cols, &sheet.hidden_cols, None),
        visible_axis_cow(&sheet.rows, &sheet.hidden_rows, Some(&sheet.hidden_rows_user)),
    )
}

/// Adds the record to the image shown in the cell. `original` is the untransformed file with its
/// extension, needed only when it is not the shown one. `None` when the format has no room for it.
pub fn attach(shown: &[u8], origin: &PictureOrigin, original: Option<(&[u8], &str)>) -> Option<Vec<u8>> {
    let shown = strip(shown);
    let header = Header {
        origin: origin.clone(),
        shown: digest(&shown),
        original: original.map(|(bytes, ext)| Original { ext: ext.to_owned(), len: bytes.len() }),
    };
    let json = serde_json::to_vec(&header).ok()?;
    let mut payload = u32::try_from(json.len()).ok()?.to_be_bytes().to_vec();
    payload.extend_from_slice(&json);
    payload.extend_from_slice(original.map_or(&[], |(bytes, _)| bytes));

    let scan = Scan::of(&shown)?;
    let block = scan.format.wrap(&payload)?;
    let mut out = Vec::with_capacity(shown.len() + block.len());
    out.extend_from_slice(&shown[..scan.insert_at]);
    out.extend_from_slice(&block);
    out.extend_from_slice(&shown[scan.insert_at..]);
    Some(out)
}

/// The floating picture behind an image shown in a cell.
pub fn read(image: &[u8]) -> Option<KeptPicture> {
    let scan = Scan::of(image)?;
    let payload = scan.payload(image)?;
    let (len, rest) = payload.split_first_chunk::<4>()?;
    let (json, original) = rest.split_at_checked(u32::from_be_bytes(*len) as usize)?;
    let header: Header = serde_json::from_slice(json).ok()?;
    let shown = scan.without_blocks(image);
    if !header.origin.valid() || header.shown != digest(&shown) {
        return None;
    }
    let (bytes, ext) = match header.original {
        Some(Original { ext, len }) => {
            let known = matches!(ext.as_str(), "png" | "jpeg" | "gif" | "bmp");
            if !known || len == 0 || len != original.len() {
                return None;
            }
            (original.to_vec(), Some(ext))
        }
        None => (shown.into_owned(), None),
    };
    Some(KeptPicture { origin: header.origin, bytes, ext })
}

/// The image without the record, for anything that leaves the workbook.
pub fn strip(image: &[u8]) -> Cow<'_, [u8]> {
    Scan::of(image).map_or(Cow::Borrowed(image), |scan| scan.without_blocks(image))
}

/// [`strip`] for shared bytes, which are passed on as they are when there is no record.
pub fn strip_shared(image: &Arc<Vec<u8>>) -> Arc<Vec<u8>> {
    match strip(image) {
        Cow::Borrowed(_) => Arc::clone(image),
        Cow::Owned(bytes) => Arc::new(bytes),
    }
}

fn digest(bytes: &[u8]) -> String {
    STANDARD_NO_PAD.encode(&Sha256::digest(bytes)[..16])
}

#[derive(Clone, Copy)]
enum Format {
    Png,
    Jpeg,
    Gif,
}

/// Where the blocks of an image file are.
struct Scan {
    format: Format,
    insert_at: usize,
    /// Whole blocks of ours, and the payload inside each.
    blocks: Vec<(Range<usize>, Range<usize>)>,
}

impl Scan {
    fn of(image: &[u8]) -> Option<Self> {
        if image.starts_with(b"\x89PNG\r\n\x1a\n") {
            Self::png(image)
        } else if image.starts_with(&[0xFF, 0xD8]) {
            Self::jpeg(image)
        } else if image.starts_with(b"GIF8") {
            Self::gif(image)
        } else {
            None
        }
    }

    fn png(image: &[u8]) -> Option<Self> {
        let mut blocks = Vec::new();
        let mut at = 8;
        loop {
            let head = image.get(at..at + 8)?;
            let len = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
            let kind = &head[4..];
            if kind == b"IEND" {
                return Some(Self { format: Format::Png, insert_at: at, blocks });
            }
            let end = (at + 12).checked_add(len).filter(|&end| end <= image.len())?;
            if kind == PNG_CHUNK {
                blocks.push((at..end, at + 8..end - 4));
            }
            at = end;
        }
    }

    /// The block goes after the frame header, so that the size is still found near the start.
    fn jpeg(image: &[u8]) -> Option<Self> {
        let mut blocks = Vec::new();
        let mut at = 2;
        loop {
            if *image.get(at)? != 0xFF {
                return None;
            }
            let marker = *image.get(at + 1)?;
            match marker {
                0xFF => at += 1,
                0x01 | 0xD0..=0xD7 => at += 2,
                0xDA => return Some(Self { format: Format::Jpeg, insert_at: at, blocks }),
                0xD9 => return None,
                _ => {
                    let len = image.get(at + 2..at + 4)?;
                    let len = usize::from(u16::from_be_bytes([len[0], len[1]]));
                    let end = Some(at + 2 + len).filter(|&end| len >= 2 && end <= image.len())?;
                    // An index and a count follow the name.
                    let data = at + 4 + JPEG_ID.len() + 4;
                    if marker == 0xEF && data <= end && image[at + 4..].starts_with(JPEG_ID) {
                        blocks.push((at..end, data..end));
                    }
                    at = end;
                }
            }
        }
    }

    fn gif(image: &[u8]) -> Option<Self> {
        let table = |flags: u8| if flags & 0x80 == 0 { 0 } else { 3 << ((flags & 7) + 1) };
        let sub_blocks_end = |mut at: usize| loop {
            match usize::from(*image.get(at)?) {
                0 => return Some(at + 1),
                len => at += len + 1,
            }
        };
        let mut blocks = Vec::new();
        let mut at = 13 + table(*image.get(10)?);
        loop {
            match *image.get(at)? {
                0x3B => return Some(Self { format: Format::Gif, insert_at: at, blocks }),
                0x21 => {
                    let end = sub_blocks_end(at + 2)?;
                    let ours = image.get(at + 1..at + 3) == Some(&[0xFF, 11])
                        && image[at + 3..].starts_with(GIF_ID);
                    if ours {
                        blocks.push((at..end, at + 14..end));
                    }
                    at = end;
                }
                0x2C => at = sub_blocks_end(at + 11 + table(*image.get(at + 9)?))?,
                _ => return None,
            }
        }
    }

    fn without_blocks<'a>(&self, image: &'a [u8]) -> Cow<'a, [u8]> {
        if self.blocks.is_empty() {
            return Cow::Borrowed(image);
        }
        let mut out = Vec::with_capacity(image.len());
        let mut from = 0;
        for (block, _) in &self.blocks {
            out.extend_from_slice(&image[from..block.start]);
            from = block.end;
        }
        out.extend_from_slice(&image[from..]);
        Cow::Owned(out)
    }

    fn payload(&self, image: &[u8]) -> Option<Vec<u8>> {
        match self.format {
            Format::Png => {
                let [(_, data)] = self.blocks.as_slice() else { return None };
                Some(image[data.clone()].to_vec())
            }
            Format::Jpeg => {
                let mut out = Vec::new();
                for (i, (_, data)) in self.blocks.iter().enumerate() {
                    let numbers = &image[data.start - 4..data.start];
                    let (index, count) = numbers.split_at(2);
                    let number = |b: &[u8]| usize::from(u16::from_be_bytes([b[0], b[1]]));
                    if number(index) != i || number(count) != self.blocks.len() {
                        return None;
                    }
                    out.extend_from_slice(&image[data.clone()]);
                }
                Some(out)
            }
            Format::Gif => {
                let [(_, data)] = self.blocks.as_slice() else { return None };
                let mut out = Vec::new();
                let mut at = data.start;
                while at < data.end && image[at] != 0 {
                    let len = usize::from(image[at]);
                    out.extend_from_slice(image.get(at + 1..at + 1 + len)?);
                    at += len + 1;
                }
                Some(out)
            }
        }
    }
}

impl Format {
    fn wrap(self, payload: &[u8]) -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(payload.len() + payload.len() / 128 + 64);
        match self {
            Self::Png => {
                out.extend_from_slice(&u32::try_from(payload.len()).ok()?.to_be_bytes());
                out.extend_from_slice(PNG_CHUNK);
                out.extend_from_slice(payload);
                let mut crc = flate2::Crc::new();
                crc.update(&out[4..]);
                out.extend_from_slice(&crc.sum().to_be_bytes());
            }
            Self::Jpeg => {
                let overhead = 2 + JPEG_ID.len() + 4;
                let parts = payload.chunks(usize::from(u16::MAX) - overhead);
                let count = u16::try_from(parts.len()).ok()?;
                for (i, part) in parts.enumerate() {
                    out.extend_from_slice(&[0xFF, 0xEF]);
                    out.extend_from_slice(&((overhead + part.len()) as u16).to_be_bytes());
                    out.extend_from_slice(JPEG_ID);
                    out.extend_from_slice(&(i as u16).to_be_bytes());
                    out.extend_from_slice(&count.to_be_bytes());
                    out.extend_from_slice(part);
                }
            }
            Self::Gif => {
                out.extend_from_slice(&[0x21, 0xFF, 11]);
                out.extend_from_slice(GIF_ID);
                for part in payload.chunks(255) {
                    out.push(part.len() as u8);
                    out.extend_from_slice(part);
                }
                out.push(0);
            }
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::textbox::AnchorEditAs;

    fn png() -> Vec<u8> {
        const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
        base64::engine::general_purpose::STANDARD.decode(PNG).unwrap()
    }

    /// Only the outer structure matters here; the application's tests use real photos.
    fn jpeg() -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8, 0xFF, 0xE0, 0, 4, 1, 2];
        out.extend_from_slice(&[0xFF, 0xC0, 0, 11, 8, 0, 20, 0, 30, 1, 1, 0x11, 0]);
        out.extend_from_slice(&[0xFF, 0xDA, 0, 8, 1, 1, 0, 0, 63, 0, 0x12, 0x34, 0xFF, 0xD9]);
        out
    }

    fn gif() -> Vec<u8> {
        base64::engine::general_purpose::STANDARD
            .decode("R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7")
            .unwrap()
    }

    fn origin() -> PictureOrigin {
        PictureOrigin {
            width_emu: 1_234_567,
            height_emu: 765_432,
            dx_emu: -9_525,
            dy_emu: 4_321,
            placement: PicturePlacement::TwoCell { edit_as: AnchorEditAs::OneCell },
            rot_deg: 33.3,
            flip_h: true,
            flip_v: false,
            crop: [0.1, 0.0, 0.25, 0.05],
        }
    }

    #[test]
    fn record_survives_in_every_format_and_leaves_the_image_alone() {
        // Long enough for several JPEG segments.
        let original: Vec<u8> = (0..200_000u32).map(|i| (i * 7 + i / 251) as u8).collect();
        for shown in [png(), jpeg(), gif()] {
            let whole = attach(&shown, &origin(), Some((&original, "jpeg"))).unwrap();
            assert_eq!(strip(&whole), shown);
            assert_eq!(crate::pic_write::image_size(&whole), crate::pic_write::image_size(&shown));
            let kept = read(&whole).unwrap();
            assert_eq!((kept.origin, kept.ext.as_deref()), (origin(), Some("jpeg")));
            assert_eq!(kept.bytes, original);

            // Without a separate original the shown file is the picture, down to the last byte.
            let light = attach(&whole, &origin(), None).unwrap();
            assert!(light.len() < shown.len() + 1_000, "the old record is replaced");
            let kept = read(&light).unwrap();
            assert_eq!((kept.bytes, kept.ext), (shown.clone(), None));

            assert!(read(&shown).is_none());
            assert!(matches!(strip(&shown), Cow::Borrowed(_)));
        }
    }

    #[test]
    fn damaged_or_foreign_records_are_ignored() {
        let whole = attach(&png(), &origin(), Some((b"original", "png"))).unwrap();
        let block = Scan::of(&whole).unwrap().blocks[0].0.clone();

        // A copy of the block in another image, as some editors make when they change the pixels.
        let other = attach(&png(), &origin(), None).unwrap();
        let mut other = strip(&other).into_owned();
        let at = Scan::of(&other).unwrap().insert_at;
        other.splice(at..at, [0, 0, 0, 0, b't', b'E', b'X', b't', 0, 0, 0, 0]);
        let at = Scan::of(&other).unwrap().insert_at;
        other.splice(at..at, whole[block.clone()].iter().copied());
        assert!(read(&other).is_none());
        assert!(!strip(&other).windows(4).any(|w| w == PNG_CHUNK), "still removed on export");

        // Cut off, twice, and with lengths that lie.
        for end in [block.start + 3, block.start + 20, whole.len() - 13] {
            assert!(read(&whole[..end]).is_none());
        }
        let mut twice = whole.clone();
        twice.splice(block.start..block.start, whole[block.clone()].iter().copied());
        assert!(read(&twice).is_none());
        for (at, value) in [(block.start, 0x7F), (block.start + 8, 0xFF), (block.start + 11, 0xFF)] {
            let mut broken = whole.clone();
            broken[at] = value;
            assert!(read(&broken).is_none());
        }

        let mut bad = origin();
        bad.width_emu = i64::MAX;
        assert!(read(&attach(&png(), &bad, None).unwrap()).is_none());
        bad = origin();
        bad.rot_deg = f32::NAN;
        assert!(read(&attach(&png(), &bad, None).unwrap()).is_none());
        assert!(read(&attach(&png(), &origin(), Some((b"x", "exe"))).unwrap()).is_none());
        for junk in [&b""[..], b"\x89PNG\r\n\x1a\n", b"\xFF\xD8", b"\xFF\xD8\xFF", b"GIF89a", b"BM", b"\xFF\xD8\xFF\xEF\0\0"] {
            assert!(read(junk).is_none() && attach(junk, &origin(), None).is_none());
            assert_eq!(strip(junk), junk);
        }
    }

    #[test]
    fn frames_return_to_the_same_anchor_and_follow_the_cell() {
        let mut sheet = Sheet::new("S");
        sheet.cols.set(2, 131.3);
        sheet.rows.set(900_001, 47.7);
        sheet.hidden_rows.insert(900_003);
        let base = Picture {
            rect: (900_000, 1, 900_004, 4),
            off: [12_345, 6_789, 23_456, 98_765],
            rot_deg: 30.0,
            flip_v: true,
            crop: [0.2, 0.1, 0.0, 0.3],
            placement: PicturePlacement::TwoCell { edit_as: AnchorEditAs::Absolute },
            ..Picture::default()
        };
        let place = |origin: &PictureOrigin, cell| {
            let mut out = Picture::default();
            origin.apply_to(&sheet, cell, &mut out);
            out
        };
        let near = |a: &Picture, b: &Picture| {
            assert_eq!(a.rect, b.rect);
            assert!(a.off.iter().zip(&b.off).all(|(a, b)| (a - b).abs() <= 2), "{:?} {:?}", a.off, b.off);
            assert_eq!((a.rot_deg, a.flip_h, a.flip_v, a.crop), (b.rot_deg, b.flip_h, b.flip_v, b.crop));
        };
        // Its own top left cell, and one in the middle of the picture.
        for cell in [(900_000, 1), (900_002, 3)] {
            let origin = PictureOrigin::of(&sheet, &base, cell);
            let back = place(&origin, cell);
            near(&back, &base);
            assert_eq!(back.placement, base.placement);
        }

        let one = PicturePlacement::OneCell { width_emu: 2_000_001, height_emu: 1_000_003 };
        let mut fixed = Picture { placement: one, ..base.clone() };
        fixed.reconcile_rect_for_sheet(&sheet);
        let origin = PictureOrigin::of(&sheet, &fixed, (900_000, 1));
        let back = place(&origin, (900_000, 1));
        near(&back, &fixed);
        assert_eq!(back.placement, one);
        let moved = place(&origin, (5, 6));
        assert_eq!((moved.rect.0, moved.rect.1, moved.placement), (5, 6, one));

        let mut free = Picture {
            placement: PicturePlacement::Absolute {
                x_emu: 3_000_000,
                y_emu: 2_000_000,
                width_emu: 900_000,
                height_emu: 600_000,
            },
            ..Picture::default()
        };
        free.reconcile_rect_for_sheet(&sheet);
        let cell = (free.rect.0, free.rect.1);
        let origin = PictureOrigin::of(&sheet, &free, cell);
        let back = place(&origin, cell);
        assert_eq!(back.placement, free.placement);
        assert_eq!(back.rect, free.rect);
        let right = place(&origin, (cell.0, cell.1 + 3));
        assert!(right.rect.1 >= cell.1 + 3, "moves with the cell");

        // Against the edges of the sheet the frame stays on it.
        let corner = place(&PictureOrigin { dx_emu: -90_000_000, dy_emu: -90_000_000, ..origin }, (0, 0));
        assert_eq!((corner.rect.0, corner.rect.1), (0, 0));
        assert!(corner.placement.is_valid_wire());
    }

    #[test]
    fn rotated_frames_are_measured_and_fitted_with_their_corners() {
        let sheet = Sheet::new("S");
        let mut origin = PictureOrigin { rot_deg: 90.0, ..origin() };
        assert_eq!(origin.quarter_turns(), Some(1));
        assert_eq!(origin.rotated_size_emu(), (origin.height_emu, origin.width_emu));
        let flat = origin.flattened();
        assert_eq!((flat.width_emu, flat.height_emu), (origin.height_emu, origin.width_emu));
        assert!(!flat.is_transformed());
        let center = |o: &PictureOrigin| (o.dx_emu + o.width_emu / 2, o.dy_emu + o.height_emu / 2);
        assert!((center(&flat).0 - center(&origin).0).abs() <= 1);
        assert!((center(&flat).1 - center(&origin).1).abs() <= 1);

        origin.rot_deg = 45.0;
        assert_eq!(origin.quarter_turns(), None);
        let (w, h) = origin.rotated_size_emu();
        assert!((w - h).abs() <= 1 && w > origin.width_emu);
        let fitted = origin.fitted_to_cell(&sheet, (3, 3));
        let (w, h) = fitted.rotated_size_emu();
        let cell = (emu(sheet.cols.size(3).into()), emu(sheet.rows.size(3).into()));
        assert!(w <= cell.0 && h <= cell.1, "{w}x{h} in {cell:?}");
        assert_eq!((fitted.rot_deg, fitted.crop), (origin.rot_deg, origin.crop));
        let aspect = |o: &PictureOrigin| o.width_emu as f64 / o.height_emu as f64;
        assert!((aspect(&fitted) / aspect(&origin) - 1.0).abs() < 0.01);
    }
}
