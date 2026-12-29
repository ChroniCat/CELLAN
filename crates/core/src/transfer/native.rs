//! Same-document value metadata for ordinary cell copy and Ctrl+drag.
//! Slots are identifiers in a specific retained workbook. They are not media.
use super::{AttributeTransferMode, CellTransferPlan, TransferOpKind};
use crate::{
    CellRef, Workbook,
    undo::{MAX_DENSE_RECT_KEYS, NoteUndoEdit, VmChange},
};

/// Original package slots are resolved from their retained package. A projected
/// picture instead has a process-local handle and immutable bytes on its source
/// sheet. Take only selected handles, once per picture, without copying pixels.
#[derive(Clone, Debug, Default)]
pub(crate) struct NativeAssets(
    Option<std::sync::Arc<std::collections::HashMap<u32, crate::xlsx::NativeImage>>>,
);

impl NativeAssets {
    pub(crate) fn capture(&mut self, sheet: &crate::Sheet, id: u32) -> bool {
        if !crate::xlsx::transient_native_handle(id) {
            return true;
        }
        let Some(photo) = sheet.native_images.get(&id) else {
            return false;
        };
        std::sync::Arc::make_mut(self.0.get_or_insert_with(Default::default))
            .entry(id)
            .or_insert_with(|| photo.clone());
        true
    }

    pub(crate) fn install(&self, sheet: &mut crate::Sheet, id: Option<u32>) {
        if let (Some(table), Some(id)) = (&self.0, id)
            && !sheet.native_images.contains_key(&id)
            && let Some(asset) = table.get(&id)
        {
            sheet.native_images.insert(id, asset.clone());
        }
    }
}

#[derive(Debug)]
pub struct CopiedNative {
    assets: NativeAssets,
    package: Option<([u8; 32], [u8; 32])>,
    // Compact source offsets, before any destination tiling.
    ids: Vec<((u32, u32), u32)>,
}

#[derive(Clone, Debug, Default)]
pub struct NativePlacement {
    assets: NativeAssets,
    // Retain equal bindings too: clears preceding an overlapping copy may detach them.
    writes: Vec<VmChange>,
}

impl CopiedNative {
    fn verify_package(&self, book: &Workbook) -> Result<(), &'static str> {
        if self.package.is_none() || self.package != book.native_source_revision() {
            return Err("单元格图片的来源工作簿版本已变化，请重新复制");
        }
        Ok(())
    }

    pub fn capture(
        book: &Workbook,
        si: usize,
        index: impl Fn(u32, u32) -> Option<(u32, u32)>,
    ) -> Option<Box<Self>> {
        let s = book.sheet(si);
        let mut ids = Vec::new();
        let mut assets = NativeAssets::default();
        for (&k, &id) in s.rich_vm.iter() {
            if let Some(offset) = index(k.row, k.col) {
                let carrier = id != 0
                    && !s.spilled.contains(&k)
                    && s.formula_of(k.row, k.col).is_none()
                    && matches!(s.value_ref(k.row, k.col).as_ref(), crate::Value::Error(_))
                    && assets.capture(s, id);
                // Preserve the fact that a non-supported source was selected. Never
                // degrade a malformed native value into its displayed error.
                ids.push((offset, if carrier { id } else { 0 }));
            }
        }
        (!ids.is_empty()).then(|| {
            Box::new(Self {
                assets,
                package: book.native_source_revision(),
                ids,
            })
        })
    }
}

impl CellTransferPlan {
    pub fn cut_native_complete(&self, book: &Workbook) -> bool {
        if !self.policy.clears_source() {
            return true;
        }
        let Some(src) = self.src_sheet.and_then(|s| book.sheets.get(s)) else {
            return false;
        };
        !src.rich_vm.iter().any(|(k, &id)| {
            crate::xlsx::transient_native_handle(id)
                && !src.native_images.contains_key(&id)
                && self.src_rows.index_of(k.row).is_some()
                && self.src_cols.index_of(k.col).is_some()
        })
    }

    pub fn same_sheet_native_drag(&self, book: &Workbook) -> Result<NativePlacement, &'static str> {
        if self.policy.op != TransferOpKind::DragCopy || self.src_sheet != Some(self.dst_sheet) {
            return Err("拖动的源区域已变化，请重新选择");
        }
        let src = CopiedNative::capture(book, self.dst_sheet, |r, c| {
            Some((self.src_rows.index_of(r)?, self.src_cols.index_of(c)?))
        });
        self.native_placement(book, src.as_deref())
    }

    pub fn same_book_native_paste(
        &self,
        book: &Workbook,
        source: Option<&CopiedNative>,
    ) -> Result<NativePlacement, &'static str> {
        if self.policy.op != TransferOpKind::PasteAll {
            return Ok(NativePlacement::default());
        }
        if let Some(s) = source {
            s.verify_package(book)?;
        }
        self.native_placement(book, source)
    }

    fn native_placement(
        &self,
        book: &Workbook,
        source: Option<&CopiedNative>,
    ) -> Result<NativePlacement, &'static str> {
        let dst = book.sheet(self.dst_sheet);
        if source.is_none() && dst.rich_vm.is_empty() {
            return Ok(NativePlacement::default());
        }
        if self.tile_height == 0
            || self.tile_width == 0
            || self.policy.value != AttributeTransferMode::Copy
        {
            return Err("无法确定单元格图片的落点");
        }
        let writable = self.runs_mask();
        let mut writes = Vec::new();
        const LIMIT: &str = "需要记录的单元格图片过多，请缩小范围";
        if let Some(src) = source {
            for &((i, j), id) in &src.ids {
                let (i, j) = if self.transpose { (j, i) } else { (i, j) };
                if i >= self.tile_height || j >= self.tile_width || id == 0 {
                    return Err("单元格含无法完整复制的富值，已保留目标区域");
                }
                for y in (i..self.dest_height()).step_by(self.tile_height as usize) {
                    let r = self.dest_row_at(y);
                    for x in (j..self.dest_width()).step_by(self.tile_width as usize) {
                        let c = self.dest_col_at(x);
                        if !writable(r, c) {
                            continue;
                        }
                        if writes.len() >= MAX_DENSE_RECT_KEYS {
                            return Err(LIMIT);
                        }
                        let old = dst.rich_vm.get(&CellRef::new(r, c)).copied();
                        writes.push((self.dst_sheet, (r, c), old, Some(id)));
                    }
                }
            }
        }
        // Most clipboards contain no images. Look at existing destination bindings,
        // not the bounding rectangle; skip filtered-out rows and holes in the plan.
        if !dst.rich_vm.is_empty() {
            writes.sort_unstable_by_key(|p| p.1);
            let incoming = writes.len();
            for (&k, &id) in dst.rich_vm.iter() {
                if self.dst_rows.logical_of(k.row).is_some()
                    && k.col
                        .checked_sub(self.dst_col)
                        .is_some_and(|off| off < self.dest_width())
                    && writable(k.row, k.col)
                    && writes[..incoming]
                        .binary_search_by_key(&(k.row, k.col), |p| p.1)
                        .is_err()
                {
                    if writes.len() >= MAX_DENSE_RECT_KEYS {
                        return Err(LIMIT);
                    }
                    writes.push((self.dst_sheet, (k.row, k.col), Some(id), None));
                }
            }
        }
        Ok(NativePlacement {
            assets: source.map(|s| s.assets.clone()).unwrap_or_default(),
            writes,
        })
    }
}

impl NativePlacement {
    pub(crate) fn is_empty(&self) -> bool {
        self.writes.is_empty()
    }

    /// Both passes follow the immutable target order used to build the intent.
    /// A skipped blank must leave any prior binding intact. Never infer a slot
    /// from an error value, nor copy a handle across package revisions.
    pub fn for_multi(
        book: &Workbook,
        sheet: usize,
        source: Option<&CopiedNative>,
        target: &super::MultiPasteTarget,
        (h, w): (u32, u32),
        transpose: bool,
        cells: &[crate::tx::PasteCellWrite],
    ) -> Result<Self, &'static str> {
        let dst = book.sheet(sheet);
        if source.is_none() && dst.rich_vm.is_empty() {
            return Ok(Self::default());
        }
        const BAD: &str = "单元格含无法完整复制的富值，已保留目标区域";
        if h == 0 || w == 0 || target.cell_count() > MAX_DENSE_RECT_KEYS as u64 {
            return Err(BAD);
        }
        let mut ids = std::collections::HashMap::new();
        if let Some(src) = source {
            src.verify_package(book)?;
            for &((i, j), id) in &src.ids {
                if i >= h || j >= w || id == 0 {
                    return Err(BAD);
                }
                let key = if transpose { (j, i) } else { (i, j) };
                ids.insert(key, id);
            }
        }
        let (h, w) = if transpose { (w, h) } else { (h, w) };
        let mut result = Self {
            assets: source.map(|s| s.assets.clone()).unwrap_or_default(),
            writes: Vec::new(),
        };
        let mut actual = cells.iter().filter(|p| p.cell.is_some()).peekable();
        let mut invalid = false;
        target.for_each_cell(h, w, |r, c, i, j| {
            let incoming = ids.get(&(i, j)).copied();
            let Some(write) = actual.next_if(|p| (p.row, p.col) == (r, c)) else {
                invalid |= incoming.is_some();
                return;
            };
            if incoming.is_some() && !write.cell.as_ref().is_some_and(|cell| {
                cell.formula.is_none() && matches!(cell.value, crate::Value::Error(_))
            }) {
                invalid = true;
                return;
            }
            let old = dst.rich_vm.get(&CellRef::new(r, c)).copied();
            if old.is_some() || incoming.is_some() {
                result.writes.push((sheet, (r, c), old, incoming));
            }
        });
        if invalid || actual.next().is_some() {
            return Err(BAD);
        }
        Ok(result)
    }

    pub fn changed(&self) -> bool {
        self.writes.iter().any(|p| p.2 != p.3)
    }

    pub fn assigns_picture(&self) -> bool {
        self.writes.iter().any(|p| p.2 != p.3 && p.3.is_some())
    }

    // After the value transfer and before the existing history or room diff is sealed.
    pub fn install(&self, target: &mut crate::Sheet) {
        for &(_, k, _, id) in &self.writes {
            self.assets.install(target, id);
            NoteUndoEdit::apply_vm(target, k, id);
        }
    }

    /// History captured before the paste has no slot for a new binding.
    /// Replacements and removals are already part of that capture.
    pub fn new_bindings(&self) -> impl Iterator<Item = VmChange> + '_ {
        self.writes.iter().filter(|p| p.2.is_none() && p.3.is_some()).copied()
    }
}
