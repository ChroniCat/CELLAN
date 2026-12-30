//! Which picture each compared cell shows. An in-cell picture is stored as a text or error value,
//! so different pictures can have the same cell value.

use super::*;
use crate::cell_images::{ImageResolver, may_show_image};
use crate::model::CellRef;
use crate::pic::MediaDigest;
use crate::Workbook;
use crate::transfer::Rect;

#[derive(PartialEq, Eq, Hash)]
enum Picture {
    Embedded(MediaDigest),
    Missing(String),
    Remote(String),
    Native(u32),
    /// The source file cannot be read, so only cells with the same record are equal.
    Unread(u32),
}

/// Pictures of the cells compared when duplicate rows are looked up. Equal numbers are equal
/// pictures.
#[derive(Default)]
pub struct RowPictures(FxHashMap<(u32, u32), u32>);

impl RowPictures {
    /// Cheap test for callers that need a copy of the workbook to look up pictures in background.
    pub fn possible(book: &Workbook, sheet_idx: usize) -> bool {
        let sheet = &book.sheets[sheet_idx];
        !sheet.rich_vm.is_empty() || sheet.has_formulas()
    }

    /// An empty `cols` stands for every column of `region`.
    pub fn read(book: &Workbook, sheet_idx: usize, region: Rect, cols: &[u32]) -> Self {
        let sheet = &book.sheets[sheet_idx];
        if !Self::possible(book, sheet_idx) {
            return Self::default();
        }
        let (r1, c1, r2, c2) = region;
        let columns: HashSet<_> = cols.iter().copied().collect();
        let compared = |r: u32, c: u32| {
            (r1..=r2).contains(&r) && (c1..=c2).contains(&c) && (columns.is_empty() || columns.contains(&c))
        };
        let (mut cells, mut known) = (FxHashMap::default(), HashMap::new());
        let mut add = |at: &CellRef, picture: Picture| {
            let next = known.len() as u32;
            cells.insert((at.row, at.col), *known.entry(picture).or_insert(next));
        };
        let mut native = crate::xlsx::NativeProjection::default();
        // Every failure may have opened and verified the source file again.
        let mut attempts = 4;
        for (at, &vm) in sheet.rich_vm.iter().filter(|(at, _)| compared(at.row, at.col)) {
            match (attempts > 0).then(|| native.at(book, sheet, at.row, at.col)) {
                Some(Ok(Some(id))) => add(at, Picture::Native(id)),
                Some(Ok(None)) => {}
                failed => {
                    attempts -= i32::from(failed.is_some());
                    add(at, Picture::Unread(vm));
                }
            }
        }
        if !sheet.has_formulas() {
            return Self(cells);
        }
        let gallery = &book.cell_images;
        let mut images = ImageResolver::new(book);
        // Looking up a small selection in a sheet of formulas must not visit the entire sheet.
        let area = (r2.saturating_sub(r1) as usize + 1).saturating_mul(c2.saturating_sub(c1) as usize + 1);
        let candidates: Box<dyn Iterator<Item = _> + '_> = if area < sheet.formula_count() {
            Box::new(sheet.iter_rect_views(region))
        } else {
            Box::new(sheet.formula_cells())
        };
        for (at, cell) in candidates.filter(|(at, _)| compared(at.row, at.col)) {
            let Some(formula) = cell.formula_cow() else { continue };
            if !may_show_image(&formula, cell.value().as_ref(), !gallery.is_empty()) {
                continue;
            }
            if let Some(image) = images.resolve(sheet_idx, at.row, at.col, &formula) {
                add(&at, match gallery.get(&image.source) {
                    _ if image.remote => Picture::Remote(image.source),
                    Some(asset) => Picture::Embedded(asset.media_digest()),
                    None => Picture::Missing(image.source),
                });
            }
        }
        Self(cells)
    }

    /// Adds the pictures of `row` to the hash of its values. Every row needs `cols` in the same order.
    pub(super) fn hash_row(&self, mut h: u64, row: u32, cols: &[u32]) -> u64 {
        if self.0.is_empty() {
            return h;
        }
        for &c in cols {
            if let Some(picture) = self.0.get(&(row, c)) {
                h = fnv_mix(h, &c.to_le_bytes());
                h = fnv_mix(h, &picture.to_le_bytes());
            }
        }
        h
    }

    pub(super) fn same_row(&self, a: u32, b: u32, cols: &[u32]) -> bool {
        self.0.is_empty() || cols.iter().all(|&c| self.0.get(&(a, c)) == self.0.get(&(b, c)))
    }
}
