//! Incremental AutoRecover Write-Ahead Log (`CLNWAL01`).
//!
//! Stores compact, SHA-256-checksummed cell and explicit-style delta frames alongside a base
//! `.xlsx`/`.xlsm` AutoRecover snapshot, avoiding repeated full ZIP rewrites on every checkpoint.
//! Every frame binds to the base snapshot's exact SHA-256 digest and monotonic `wal_epoch`, so
//! compaction and torn-tail crashes are atomic without multi-file rename hazards.

use crate::model::{Cell, Value, Workbook};
use crate::style::CellStyle;
use sha2::{Digest, Sha256};
use std::path::Path;

pub const WAL_MAGIC: &[u8; 8] = b"CLNWAL01";
pub const WAL_VERSION: u32 = 1;
pub const WAL_HEADER_LEN: usize = 96;
pub const MAX_WAL_DELTA_OPS: usize = 8_192;
pub const MAX_WAL_FRAMES: u32 = 32;
pub const MAX_WAL_BYTES: u64 = 4 * 1024 * 1024;
pub const MAX_WAL_READ_BYTES: u64 = 32 * 1024 * 1024;

pub fn sha256_file(path: &Path) -> std::io::Result<[u8; 32]> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

#[derive(Debug, Clone)]
pub enum WalOp {
    SetCell {
        sheet_idx: u32,
        row: u32,
        col: u32,
        cell: Cell,
    },
    ClearCell {
        sheet_idx: u32,
        row: u32,
        col: u32,
    },
    SetCellStyle {
        sheet_idx: u32,
        row: u32,
        col: u32,
        /// `None` clears explicit cell style (style ID 0); `Some((style, quote))` interns the
        /// exact `CellStyle` on replay so `styles.xml` pruning/renumbering can never shift IDs.
        style: Option<(Box<CellStyle>, bool)>,
    },
}

pub enum DeltaOutcome {
    NoChange,
    Delta(Vec<WalOp>),
    FullSnapshot,
}

fn err_kind_to_u8(kind: crate::formula::ErrKind) -> u8 {
    use crate::formula::ErrKind;
    match kind {
        ErrKind::Null => 0,
        ErrKind::Div0 => 1,
        ErrKind::Value => 2,
        ErrKind::Ref => 3,
        ErrKind::Name => 4,
        ErrKind::Num => 5,
        ErrKind::Na => 6,
        ErrKind::Circular => 7,
        ErrKind::Spill => 8,
        ErrKind::Calc => 9,
        ErrKind::Field => 10,
    }
}

fn err_kind_from_u8(code: u8) -> Option<crate::formula::ErrKind> {
    use crate::formula::ErrKind;
    Some(match code {
        0 => ErrKind::Null,
        1 => ErrKind::Div0,
        2 => ErrKind::Value,
        3 => ErrKind::Ref,
        4 => ErrKind::Name,
        5 => ErrKind::Num,
        6 => ErrKind::Na,
        7 => ErrKind::Circular,
        8 => ErrKind::Spill,
        9 => ErrKind::Calc,
        10 => ErrKind::Field,
        _ => return None,
    })
}

fn cell_style_is_json_finite(style: &CellStyle) -> bool {
    style.size.is_finite()
        && style
            .diagonal
            .as_ref()
            .and_then(|d| d.color_theme)
            .is_none_or(|(_, tint)| tint.is_finite())
}

/// Serialize into the final frame, including its header. The style JSON
/// serializer uses the same byte limit as the fixed fields and strings.
struct Frame {
    bytes: Vec<u8>,
    limit: usize,
}

impl Frame {
    fn put(&mut self, data: &[u8]) -> Option<()> {
        let n = crate::capacity::checked_total(self.bytes.len(), data.len(), 1, self.limit)?;
        if n > self.bytes.capacity() {
            let grow = (2 * self.bytes.capacity()).max(n).min(self.limit);
            self.bytes.try_reserve_exact(grow - self.bytes.len()).ok()?;
        }
        self.bytes.extend_from_slice(data);
        #[cfg(test)]
        {
            crate::capacity::expansion_cost::peak("wal.live", n);
            crate::capacity::expansion_cost::peak("wal.capacity", self.bytes.capacity());
        }
        Some(())
    }

    fn field(&mut self, text: &str, trailing_bytes: usize) -> Option<()> {
        self.put(&u32::try_from(text.len()).ok()?.to_le_bytes())?;
        crate::capacity::checked_total(self.bytes.len(), text.len(), 1, self.limit.checked_sub(trailing_bytes)?)?;
        self.put(text.as_bytes())?;
        #[cfg(test)]
        crate::capacity::expansion_cost::add("wal.fields", text.len());
        Some(())
    }
}

impl std::io::Write for Frame {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.put(buf).ok_or_else(|| std::io::Error::other("WAL limit"))?;
        #[cfg(test)]
        crate::capacity::expansion_cost::add("wal.fields", buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub fn encode_wal_frame(
    wal_epoch: u64,
    saved_unix_secs: u64,
    base_sha256: [u8; 32],
    ops: &[WalOp],
) -> Option<Vec<u8>> {
    encode_wal_frame_bounded(wal_epoch, saved_unix_secs, base_sha256, ops, MAX_WAL_BYTES)
}

/// A frame that does not fit the remaining journal must be replaced by a full checkpoint.
pub fn encode_wal_frame_bounded(
    wal_epoch: u64,
    saved_unix_secs: u64,
    base_sha256: [u8; 32],
    ops: &[WalOp],
    remaining: u64,
) -> Option<Vec<u8>> {
    if ops.len() > MAX_WAL_DELTA_OPS {
        return None;
    }
    let limit = remaining.min(MAX_WAL_BYTES) as usize;
    #[cfg(test)]
    let limit = crate::capacity::expansion_cost::limit("wal.frame", limit);
    let minimum = crate::capacity::checked_total(WAL_HEADER_LEN + 4, ops.len(), 13, limit)?;
    let mut frame = Frame { bytes: Vec::with_capacity(minimum), limit };
    frame.put(WAL_MAGIC)?;
    frame.put(&WAL_VERSION.to_le_bytes())?;
    frame.put(&wal_epoch.to_le_bytes())?;
    frame.put(&saved_unix_secs.to_le_bytes())?;
    frame.put(&base_sha256)?;
    let size_at = frame.bytes.len();
    frame.put(&[0; 4 + 32])?;
    debug_assert_eq!(frame.bytes.len(), WAL_HEADER_LEN);
    frame.put(&(ops.len() as u32).to_le_bytes())?;
    for op in ops {
        let (tag, sheet_idx, row, col) = match op {
            WalOp::SetCell { sheet_idx, row, col, .. } => (1, sheet_idx, row, col),
            WalOp::ClearCell { sheet_idx, row, col } => (2, sheet_idx, row, col),
            WalOp::SetCellStyle { sheet_idx, row, col, .. } => (3, sheet_idx, row, col),
        };
        frame.put(&[tag])?;
        frame.put(&sheet_idx.to_le_bytes())?;
        frame.put(&row.to_le_bytes())?;
        frame.put(&col.to_le_bytes())?;
        match op {
            WalOp::SetCell { cell, .. } => {
                match &cell.value {
                    Value::Empty => frame.put(&[0])?,
                    Value::Number(n) => {
                        frame.put(&[1])?;
                        frame.put(&n.to_bits().to_le_bytes())?;
                    }
                    Value::Text(t) => {
                        frame.put(&[2])?;
                        frame.field(t, 1)?;
                    }
                    Value::Bool(b) => frame.put(&[3, u8::from(*b)])?,
                    Value::Error(e) => frame.put(&[4, err_kind_to_u8(*e)])?,
                }
                if let Some(formula) = cell.formula.as_deref() {
                    frame.put(&[1])?;
                    frame.field(formula, 0)?;
                } else {
                    frame.put(&[0])?;
                }
            }
            WalOp::ClearCell { .. } => {}
            WalOp::SetCellStyle { style, .. } => {
                if let Some((cell_style, quote)) = style {
                    if !cell_style_is_json_finite(cell_style.as_ref()) {
                        return None;
                    }
                    frame.put(&[1, u8::from(*quote)])?;
                    let at = frame.bytes.len();
                    frame.put(&[0; 4])?;
                    serde_json::to_writer(&mut frame, cell_style.as_ref()).ok()?;
                    let size = frame.bytes.len() - at - 4;
                    if size == 0 {
                        return None;
                    }
                    frame.bytes[at..at + 4].copy_from_slice(&(size as u32).to_le_bytes());
                } else {
                    frame.put(&[0])?;
                }
            }
        }
    }
    let mut bytes = frame.bytes;
    let size = bytes.len() - WAL_HEADER_LEN;
    bytes[size_at..size_at + 4].copy_from_slice(&(size as u32).to_le_bytes());
    let mut hasher = Sha256::new();
    hasher.update(&bytes[..size_at + 4]);
    hasher.update(&bytes[WAL_HEADER_LEN..]);
    bytes[size_at + 4..WAL_HEADER_LEN].copy_from_slice(&hasher.finalize());
    Some(bytes)
}

fn decode_wal_payload(payload: &[u8]) -> Option<Vec<WalOp>> {
    let mut pos = 0usize;
    let take_bytes = |pos: &mut usize, n: usize| -> Option<&[u8]> {
        let end = pos.checked_add(n)?;
        let slice = payload.get(*pos..end)?;
        *pos = end;
        Some(slice)
    };
    let take_u8 = |pos: &mut usize| -> Option<u8> {
        let b = *payload.get(*pos)?;
        *pos += 1;
        Some(b)
    };
    let take_u32 = |pos: &mut usize| -> Option<u32> {
        let b: [u8; 4] = take_bytes(pos, 4)?.try_into().ok()?;
        Some(u32::from_le_bytes(b))
    };
    let take_u64 = |pos: &mut usize| -> Option<u64> {
        let b: [u8; 8] = take_bytes(pos, 8)?.try_into().ok()?;
        Some(u64::from_le_bytes(b))
    };

    let op_count = take_u32(&mut pos)? as usize;
    if op_count > MAX_WAL_DELTA_OPS * 2 {
        return None;
    }
    let mut ops = Vec::with_capacity(op_count.min(1024));
    for _ in 0..op_count {
        let tag = take_u8(&mut pos)?;
        let sheet_idx = take_u32(&mut pos)?;
        let row = take_u32(&mut pos)?;
        let col = take_u32(&mut pos)?;
        if row >= crate::sync::MAX_ROWS || col >= crate::sync::MAX_COLS {
            return None;
        }
        match tag {
            1 => {
                let value = match take_u8(&mut pos)? {
                    0 => Value::Empty,
                    1 => Value::Number(f64::from_bits(take_u64(&mut pos)?)),
                    2 => {
                        let len = take_u32(&mut pos)? as usize;
                        let s = std::str::from_utf8(take_bytes(&mut pos, len)?).ok()?;
                        Value::Text(s.into())
                    }
                    3 => Value::Bool(match take_u8(&mut pos)? {
                        0 => false,
                        1 => true,
                        _ => return None,
                    }),
                    4 => Value::Error(err_kind_from_u8(take_u8(&mut pos)?)?),
                    _ => return None,
                };
                let formula = match take_u8(&mut pos)? {
                    0 => None,
                    1 => {
                        let len = take_u32(&mut pos)? as usize;
                        let s = std::str::from_utf8(take_bytes(&mut pos, len)?).ok()?;
                        Some(std::sync::Arc::<str>::from(s))
                    }
                    _ => return None,
                };
                ops.push(WalOp::SetCell {
                    sheet_idx,
                    row,
                    col,
                    cell: Cell { value, formula },
                });
            }
            2 => ops.push(WalOp::ClearCell {
                sheet_idx,
                row,
                col,
            }),
            3 => {
                let style = match take_u8(&mut pos)? {
                    0 => None,
                    1 => {
                        let quote = match take_u8(&mut pos)? {
                            0 => false,
                            1 => true,
                            _ => return None,
                        };
                        let len = take_u32(&mut pos)? as usize;
                        let json = take_bytes(&mut pos, len)?;
                        let parsed: CellStyle = serde_json::from_slice(json).ok()?;
                        Some((Box::new(parsed), quote))
                    }
                    _ => return None,
                };
                ops.push(WalOp::SetCellStyle {
                    sheet_idx,
                    row,
                    col,
                    style,
                });
            }
            _ => return None,
        }
    }
    (pos == payload.len()).then_some(ops)
}

struct ParsedWalFrame<'a> {
    wal_epoch: u64,
    saved_unix_secs: u64,
    base_sha256: [u8; 32],
    payload: &'a [u8],
    next_offset: usize,
}

fn parse_wal_frame_at(data: &[u8], offset: usize) -> Option<ParsedWalFrame<'_>> {
    let header_end = offset.checked_add(WAL_HEADER_LEN)?;
    if header_end > data.len() {
        return None;
    }
    let hdr = &data[offset..header_end];
    if &hdr[0..8] != WAL_MAGIC {
        return None;
    }
    let version = u32::from_le_bytes(hdr[8..12].try_into().ok()?);
    if version != WAL_VERSION {
        return None;
    }
    let wal_epoch = u64::from_le_bytes(hdr[12..20].try_into().ok()?);
    let saved_unix_secs = u64::from_le_bytes(hdr[20..28].try_into().ok()?);
    let base_sha256: [u8; 32] = hdr[28..60].try_into().ok()?;
    let payload_len = u32::from_le_bytes(hdr[60..64].try_into().ok()?) as usize;
    let expected_digest: [u8; 32] = hdr[64..96].try_into().ok()?;

    let payload_end = header_end.checked_add(payload_len)?;
    if payload_end > data.len() {
        return None;
    }
    let payload = &data[header_end..payload_end];
    let mut hasher = Sha256::new();
    hasher.update(&hdr[0..64]);
    hasher.update(payload);
    let actual_digest: [u8; 32] = hasher.finalize().into();
    if actual_digest != expected_digest {
        return None;
    }
    Some(ParsedWalFrame {
        wal_epoch,
        saved_unix_secs,
        base_sha256,
        payload,
        next_offset: payload_end,
    })
}

fn audit_unchanged(
    prev: &crate::audit::WorkbookAudit,
    cur: &crate::audit::WorkbookAudit,
) -> bool {
    if prev.strip_on_save != cur.strip_on_save
        || prev.stripped_marker != cur.stripped_marker
        || prev.parse_error != cur.parse_error
    {
        return false;
    }
    match (&prev.log, &cur.log) {
        (None, None) => true,
        (Some(a), Some(b)) => std::sync::Arc::ptr_eq(a, b) || a == b,
        _ => false,
    }
}

// A DISPIMG name can survive a byte replacement (e.g. compression and Undo).
// Compare keys and dimensions even when backing bytes are shared. No hashing
// or traversal of shared image data during a typical checkpoint.
fn same_cell_media(a: &crate::cell_images::Assets, b: &crate::cell_images::Assets) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|((ka, x), (kb, y))| {
            ka == kb
                && x.ext == y.ext
                && x.alt == y.alt
                && x.width == y.width
                && x.height == y.height
                && (std::sync::Arc::ptr_eq(&x.data, &y.data) || x.data == y.data)
        })
}

fn workbook_wal_eligible(prev: &Workbook, cur: &Workbook) -> bool {
    // Never write plaintext WAL frames for encrypted, host-password-protected, or digitally signed workbooks.
    if prev.encryption.is_some()
        || cur.encryption.is_some()
        || prev.source_encryption.is_some()
        || cur.source_encryption.is_some()
        || prev.host_has_open_password
        || cur.host_has_open_password
        || prev.document_signature_source.is_some()
        || cur.document_signature_source.is_some()
    {
        return false;
    }
    // Style table must either be untouched or append-only (no in-place mutation of prior style IDs).
    let styles_append_only =
        prev.styles.ptr_eq(&cur.styles) || cur.styles.unchanged_prefix_len(&prev.styles) == prev.styles.len();
    if !styles_append_only
        || prev.coord_epoch() != cur.coord_epoch()
        || prev.sheets.len() != cur.sheets.len()
        || prev.has_vba != cur.has_vba
        || prev.load_incomplete != cur.load_incomplete
        || prev.date_system != cur.date_system
        || prev.compatibility_version != cur.compatibility_version
        || prev.precision_as_displayed != cur.precision_as_displayed
        || prev.calc_manual != cur.calc_manual
        || prev.calc_iterate != cur.calc_iterate
        || prev.calc_max_iterations != cur.calc_max_iterations
        || prev.calc_max_change.to_bits() != cur.calc_max_change.to_bits()
        || prev.names_dirty != cur.names_dirty
        || prev.names != cur.names
        || prev.hidden_names != cur.hidden_names
        || prev.protection_dirty != cur.protection_dirty
        || prev.protection != cur.protection
        || prev.file_sharing != cur.file_sharing
        || prev.sources != cur.sources
        || prev.links_removed != cur.links_removed
        || prev.links != cur.links
        || prev.pivot_shifts != cur.pivot_shifts
        || prev.pivots != cur.pivots
        || prev.pivots_removed_parts != cur.pivots_removed_parts
        || prev.pivot_calc_fields != cur.pivot_calc_fields
        || prev.chart_edits != cur.chart_edits
        || prev.cell_image_catalog != cur.cell_image_catalog
        || prev.retired_cell_images != cur.retired_cell_images
        || !same_cell_media(&prev.cell_images, &cur.cell_images)
        || prev.biff8_row_ops != cur.biff8_row_ops
        || prev.draft_title != cur.draft_title
        || !audit_unchanged(&prev.audit, &cur.audit)
    {
        return false;
    }
    prev.sheets.iter().zip(&cur.sheets).all(|(p, c)| {
        p.identity == c.identity
            && p.name == c.name
            && p.coordinate_revision() == c.coordinate_revision()
            && p.merges.revision() == c.merges.revision()
            && p.spilled == c.spilled
            && p.spill_shapes == c.spill_shapes
            && p.arrays == c.arrays
            && p.dynamic_formula_declarations() == c.dynamic_formula_declarations()
            && p.tables == c.tables
            && p.pictures == c.pictures
            && p.textboxes == c.textboxes
            && p.display_shapes == c.display_shapes
            && p.foreign_anchors == c.foreign_anchors
            && p.cols == c.cols
            && p.rows == c.rows
            && p.col_styles == c.col_styles
            && p.row_styles == c.row_styles
            && p.cf == c.cf
            && p.dv == c.dv
            && p.notes == c.notes
            && p.threads == c.threads
            && p.freeze == c.freeze
            && p.filter == c.filter
            && p.hidden_rows == c.hidden_rows
            && p.hidden_rows_user == c.hidden_rows_user
            && p.hidden_cols == c.hidden_cols
            && p.scenarios == c.scenarios
            && p.scenario_settings == c.scenario_settings
            && p.ignored_errors == c.ignored_errors
            && p.outline_summary_below == c.outline_summary_below
            && p.outline_summary_right == c.outline_summary_right
            && p.outline_symbols == c.outline_symbols
            && p.row_levels == c.row_levels
            && p.col_levels == c.col_levels
            && p.page == c.page
            && p.charts == c.charts
            && p.deleted_charts == c.deleted_charts
            && p.tab_color == c.tab_color
            && p.protection == c.protection
            && p.protected_ranges == c.protected_ranges
            && p.rich == c.rich
            // Native placeholders may be identical while their bindings
            // changed. Both maps are sparse, with shared-map fast paths.
            && p.rich_vm == c.rich_vm
            && p.native_images == c.native_images
            && p.hyperlinks == c.hyperlinks
            && p.sparklines == c.sparklines
            && p.hidden == c.hidden
            && p.very_hidden == c.very_hidden
            && p.zoom_scale == c.zoom_scale
            && p.show_gridlines == c.show_gridlines
            && p.show_headings == c.show_headings
    })
}

pub fn compute_wal_delta(prev: &Workbook, cur: &Workbook) -> DeltaOutcome {
    if !workbook_wal_eligible(prev, cur) {
        return DeltaOutcome::FullSnapshot;
    }
    const PAGE_ROWS: u32 = 256;
    let max_col = crate::sync::MAX_COLS - 1;
    let mut ops: Vec<WalOp> = Vec::new();
    for (si, (p, c)) in prev.sheets.iter().zip(&cur.sheets).enumerate() {
        let si_u32 = si as u32;
        if p.cell_version() != c.cell_version() {
            let max_row = match (p.used_bounds(), c.used_bounds()) {
                (Some(a), Some(b)) => Some(a.2.max(b.2)),
                (Some(a), None) => Some(a.2),
                (None, Some(b)) => Some(b.2),
                (None, None) => None,
            };
            if let Some(max_row) = max_row {
                let max_page = max_row / PAGE_ROWS;
                for page_idx in 0..=max_page {
                    if p.same_page(c, page_idx) {
                        continue;
                    }
                    let r1 = page_idx * PAGE_ROWS;
                    let r2 = r1
                        .saturating_add(PAGE_ROWS - 1)
                        .min(crate::sync::MAX_ROWS - 1);
                    let rect = (r1, 0, r2, max_col);
                    let mut pi = p.iter_rect_views(rect).peekable();
                    let mut ci = c.iter_rect_views(rect).peekable();
                    loop {
                        match (pi.peek(), ci.peek()) {
                            (None, None) => break,
                            (Some(&(pk, _)), None) => {
                                pi.next();
                                ops.push(WalOp::ClearCell {
                                    sheet_idx: si_u32,
                                    row: pk.row,
                                    col: pk.col,
                                });
                            }
                            (None, Some(&(ck, cv))) => {
                                ci.next();
                                ops.push(WalOp::SetCell {
                                    sheet_idx: si_u32,
                                    row: ck.row,
                                    col: ck.col,
                                    cell: cv.to_cell(),
                                });
                            }
                            (Some(&(pk, pv)), Some(&(ck, cv))) => {
                                match (pk.row, pk.col).cmp(&(ck.row, ck.col)) {
                                    std::cmp::Ordering::Less => {
                                        pi.next();
                                        ops.push(WalOp::ClearCell {
                                            sheet_idx: si_u32,
                                            row: pk.row,
                                            col: pk.col,
                                        });
                                    }
                                    std::cmp::Ordering::Greater => {
                                        ci.next();
                                        ops.push(WalOp::SetCell {
                                            sheet_idx: si_u32,
                                            row: ck.row,
                                            col: ck.col,
                                            cell: cv.to_cell(),
                                        });
                                    }
                                    std::cmp::Ordering::Equal => {
                                        pi.next();
                                        ci.next();
                                        if !pv.same_cell(&cv) {
                                            ops.push(WalOp::SetCell {
                                                sheet_idx: si_u32,
                                                row: ck.row,
                                                col: ck.col,
                                                cell: cv.to_cell(),
                                            });
                                        }
                                    }
                                }
                            }
                        }
                        if ops.len() > MAX_WAL_DELTA_OPS {
                            return DeltaOutcome::FullSnapshot;
                        }
                    }
                }
            }
        }
        if p.styles.version() != c.styles.version() {
            let style_op = |id: u16| -> Option<Option<(Box<CellStyle>, bool)>> {
                let theme = cur.styles.theme_of(id);
                if theme.font.is_some()
                    || theme.fill.is_some()
                    || cur.styles.pattern_of(id).is_some()
                {
                    return None;
                }
                Some(Some((
                    Box::new(cur.styles.get(id).clone()),
                    cur.styles.quote_of(id),
                )))
            };
            // Page/slab-level Arc::ptr_eq diff: skips unchanged style pages in O(1)
            // even on sheets with >16,384 styled cells, bounded only by `MAX_WAL_DELTA_OPS`.
            for k in c.styles.changed_keys(&p.styles) {
                let Some(&new_id) = c.styles.get(&k) else { continue };
                if p.styles.get(&k).copied() != Some(new_id) {
                    let Some(style) = style_op(new_id) else {
                        return DeltaOutcome::FullSnapshot;
                    };
                    ops.push(WalOp::SetCellStyle {
                        sheet_idx: si_u32,
                        row: k.row,
                        col: k.col,
                        style,
                    });
                    if ops.len() > MAX_WAL_DELTA_OPS {
                        return DeltaOutcome::FullSnapshot;
                    }
                }
            }
            for k in p.styles.changed_keys(&c.styles) {
                if c.styles.get(&k).is_none() && p.styles.get(&k).is_some() {
                    // Legacy None applies set_style(0), which creates an
                    // explicit override under an axis style. Keep old frames
                    // readable and snapshot an unrepresentable removal.
                    if c.row_styles.contains_key(&k.row) || c.col_styles.contains_key(&k.col) {
                        return DeltaOutcome::FullSnapshot;
                    }
                    ops.push(WalOp::SetCellStyle {
                        sheet_idx: si_u32,
                        row: k.row,
                        col: k.col,
                        style: None,
                    });
                    if ops.len() > MAX_WAL_DELTA_OPS {
                        return DeltaOutcome::FullSnapshot;
                    }
                }
            }
        }
    }
    if ops.is_empty() {
        DeltaOutcome::NoChange
    } else {
        DeltaOutcome::Delta(ops)
    }
}

fn append_wal_frame_with<F>(wal_path: &Path, fresh: bool, write_fn: F) -> std::io::Result<()>
where
    F: FnOnce(&mut std::fs::File) -> std::io::Result<()>,
{
    use std::io::{Seek, SeekFrom};
    let mut opts = std::fs::OpenOptions::new();
    // Avoid `OpenOptions::append(true)`: on Windows it opens with `FILE_APPEND_DATA`
    // only (without `FILE_WRITE_DATA`), causing `File::set_len(prior_len)` to fail with
    // `PermissionDenied` when rolling back a partial write.
    opts.write(true).create(true);
    if fresh {
        opts.truncate(true);
    }
    let mut file = opts.open(wal_path)?;
    let prior_len = if fresh {
        0
    } else {
        file.seek(SeekFrom::End(0))?
    };
    if let Err(err) = write_fn(&mut file).and_then(|()| file.sync_all()) {
        let _ = file.set_len(prior_len);
        let _ = file.sync_all();
        return Err(err);
    }
    Ok(())
}

pub fn append_wal_frame(wal_path: &Path, frame: &[u8], fresh: bool) -> std::io::Result<()> {
    use std::io::Write;
    append_wal_frame_with(wal_path, fresh, |file| file.write_all(frame))
}

/// Replay all valid, checksum-verified WAL frames matching `base_path` (and optional
/// `expected_epoch`) onto an owned `Workbook`. A torn or corrupted tail frame is gracefully
/// ignored without corrupting prior committed frames.
pub fn replay_wal_onto_workbook(
    base_path: &Path,
    wal_path: &Path,
    expected_epoch: Option<u64>,
    mut wb: Workbook,
) -> anyhow::Result<(Workbook, usize)> {
    let meta = match std::fs::metadata(wal_path) {
        Ok(m) if m.is_file() => m,
        Ok(_) => anyhow::bail!("恢复日志不是普通文件"),
        #[cfg(windows)]
        Err(e) if e.raw_os_error() == Some(2) => return Ok((wb, 0)),
        #[cfg(not(windows))]
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((wb, 0)),
        Err(e) => return Err(e.into()),
    };
    if meta.len() == 0 {
        return Ok((wb, 0));
    }
    anyhow::ensure!(
        meta.len() <= MAX_WAL_READ_BYTES,
        "恢复日志过大，已保留原草稿"
    );
    let data = std::fs::read(wal_path)?;
    let actual_base_sha256 = sha256_file(base_path)?;
    let mut offset = 0usize;
    let mut applied = 0usize;
    let mut active_epoch: Option<u64> = expected_epoch;
    while offset < data.len() {
        let Some(frame) = parse_wal_frame_at(&data, offset) else {
            // A future file version is distinct from a torn suffix of a supported frame.
            let tail = &data[offset..];
            if tail.starts_with(WAL_MAGIC) && tail.len() >= 12 {
                anyhow::ensure!(
                    tail[8..12] == WAL_VERSION.to_le_bytes(),
                    "不支持此恢复日志版本，已保留原草稿"
                );
            }
            break;
        };
        if frame.base_sha256 != actual_base_sha256 {
            break;
        }
        if let Some(ep) = active_epoch
            && frame.wal_epoch != ep
        {
            break;
        }
        let Some(ops) = decode_wal_payload(frame.payload) else {
            break;
        };
        if ops.iter().any(|op| match op {
            WalOp::SetCell { sheet_idx, .. }
            | WalOp::ClearCell { sheet_idx, .. }
            | WalOp::SetCellStyle { sheet_idx, .. } => (*sheet_idx as usize) >= wb.sheets.len(),
        }) {
            break;
        }
        if active_epoch.is_none() {
            active_epoch = Some(frame.wal_epoch);
        }
        for op in ops {
            match op {
                WalOp::SetCell {
                    sheet_idx,
                    row,
                    col,
                    cell,
                } => {
                    wb.sheets[sheet_idx as usize].set(row, col, cell);
                }
                WalOp::ClearCell {
                    sheet_idx,
                    row,
                    col,
                } => {
                    wb.sheets[sheet_idx as usize].remove(row, col);
                }
                WalOp::SetCellStyle {
                    sheet_idx,
                    row,
                    col,
                    style,
                } => {
                    if let Some((cell_style, quote)) = style {
                        let id = wb.styles.intern_with_quote(*cell_style, quote);
                        wb.sheets[sheet_idx as usize].set_explicit_style(row, col, Some(id));
                    } else {
                        wb.sheets[sheet_idx as usize].set_style(row, col, 0);
                    }
                }
            }
        }
        applied += 1;
        offset = frame.next_offset;
    }
    Ok((wb, applied))
}

pub fn latest_valid_wal_timestamp(
    base_path: &Path,
    wal_path: &Path,
    expected_epoch: Option<u64>,
) -> Option<u64> {
    let meta = std::fs::metadata(wal_path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_WAL_READ_BYTES {
        return None;
    }
    let base_sha256 = sha256_file(base_path).ok()?;
    let data = std::fs::read(wal_path).ok()?;
    let mut offset = 0usize;
    let mut latest: Option<u64> = None;
    let mut active_epoch = expected_epoch;
    while offset < data.len() {
        let Some(frame) = parse_wal_frame_at(&data, offset) else {
            break;
        };
        if frame.base_sha256 != base_sha256 {
            break;
        }
        if let Some(ep) = active_epoch
            && frame.wal_epoch != ep
        {
            break;
        }
        if active_epoch.is_none() {
            active_epoch = Some(frame.wal_epoch);
        }
        latest = Some(latest.map_or(frame.saved_unix_secs, |prev| {
            prev.max(frame.saved_unix_secs)
        }));
        offset = frame.next_offset;
    }
    latest
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn encode_wal_frame_rejects_non_finite_style_instead_of_writing_empty_json() {
        let nan_style = CellStyle {
            size: f32::NAN,
            ..Default::default()
        };
        let inf_diag_style = CellStyle {
            diagonal: Some(crate::style_ext::DiagBorder {
                style: "thin".into(),
                color: [0, 0, 0],
                color_theme: Some((1, f32::INFINITY)),
                up: true,
                down: false,
            }),
            ..Default::default()
        };
        for bad_style in [nan_style, inf_diag_style] {
            let ops = [WalOp::SetCellStyle {
                sheet_idx: 0,
                row: 0,
                col: 0,
                style: Some((Box::new(bad_style), false)),
            }];
            assert!(
                encode_wal_frame(1, 100, [7u8; 32], &ops).is_none(),
                "non-finite CellStyle must fail WAL encoding so caller falls back to full snapshot"
            );
        }

        let good_ops = [WalOp::SetCellStyle {
            sheet_idx: 0,
            row: 0,
            col: 0,
            style: Some((
                Box::new(CellStyle {
                    bold: true,
                    size: 12.0,
                    ..Default::default()
                }),
                true,
            )),
        }];
        let encoded = encode_wal_frame(1, 100, [7u8; 32], &good_ops)
            .expect("valid finite CellStyle must encode cleanly");
        let parsed = parse_wal_frame_at(&encoded, 0).expect("valid frame header/checksum");
        let decoded = decode_wal_payload(parsed.payload).expect("valid payload must decode");
        assert_eq!(decoded.len(), 1);
    }

    #[test]
    fn append_wal_frame_truncates_partial_write_so_subsequent_frames_remain_replayable() {
        let dir = std::env::temp_dir().join(format!(
            "cellan-wal-rollback-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let base_path = dir.join("base.xlsx");
        let wal_path = dir.join("base.wal");

        let mut base_wb = Workbook::new_blank();
        base_wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(1.0),
                formula: None,
            },
        );
        crate::xlsx::save(&base_path, &base_wb).unwrap();
        let base_sha = sha256_file(&base_path).unwrap();

        let frame1 = encode_wal_frame(
            1,
            1000,
            base_sha,
            &[WalOp::SetCell {
                sheet_idx: 0,
                row: 0,
                col: 0,
                cell: Cell {
                    value: Value::Number(2.0),
                    formula: None,
                },
            }],
        )
        .unwrap();
        append_wal_frame(&wal_path, &frame1, true).unwrap();
        let len_after_frame1 = std::fs::metadata(&wal_path).unwrap().len();
        assert_eq!(len_after_frame1, frame1.len() as u64);

        // Simulate a mid-write I/O failure that writes half of frame2 before erroring.
        let frame2 = encode_wal_frame(
            1,
            1001,
            base_sha,
            &[WalOp::SetCell {
                sheet_idx: 0,
                row: 1,
                col: 0,
                cell: Cell {
                    value: Value::Number(99.0),
                    formula: None,
                },
            }],
        )
        .unwrap();
        let err = append_wal_frame_with(&wal_path, false, |file| {
            file.write_all(&frame2[..frame2.len() / 2])?;
            Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "simulated mid-frame disk full",
            ))
        })
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::WriteZero);
        assert_eq!(
            std::fs::metadata(&wal_path).unwrap().len(),
            len_after_frame1,
            "failed append_wal_frame must truncate partial bytes back to prior_len"
        );

        // A subsequent valid frame appended later must NOT sit behind corrupt partial bytes
        // and must replay cleanly alongside frame1 with 0 data loss.
        let frame3 = encode_wal_frame(
            1,
            1002,
            base_sha,
            &[WalOp::SetCell {
                sheet_idx: 0,
                row: 2,
                col: 0,
                cell: Cell {
                    value: Value::Text("after-rollback".into()),
                    formula: None,
                },
            }],
        )
        .unwrap();
        append_wal_frame(&wal_path, &frame3, false).unwrap();

        let loaded = crate::xlsx::load(&base_path).unwrap();
        let (replayed, applied) =
            replay_wal_onto_workbook(&base_path, &wal_path, Some(1), loaded).unwrap();
        assert_eq!(applied, 2, "both frame1 and frame3 must replay after rolled-back frame2");
        assert_eq!(replayed.sheet(0).value(0, 0), Value::Number(2.0));
        assert_eq!(replayed.sheet(0).value(1, 0), Value::Empty);
        assert_eq!(
            replayed.sheet(0).value(2, 0),
            Value::Text("after-rollback".into())
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_delta_stays_incremental_beyond_16384_styled_cells() {
        let mut prev = Workbook::new_blank();
        let sid_a = prev.styles.intern(CellStyle {
            bold: true,
            ..Default::default()
        });
        let sid_b = prev.styles.intern(CellStyle {
            italic: true,
            ..Default::default()
        });
        for c in 0..4u32 {
            for r in 0..5_000u32 {
                prev.sheet_mut(0).set_style(r, c, sid_a);
            }
        }
        assert_eq!(prev.sheet(0).styles.len(), 20_000);

        let mut cur = prev.clone();
        cur.sheet_mut(0).set_style(10, 0, sid_b);
        cur.sheet_mut(0).set_style(11, 0, 0);

        let t0 = std::time::Instant::now();
        let outcome = compute_wal_delta(&prev, &cur);
        assert!(
            t0.elapsed() < std::time::Duration::from_millis(50),
            "page-level style diff must skip unchanged slabs in O(mutated pages), took {:?}",
            t0.elapsed()
        );
        match outcome {
            DeltaOutcome::Delta(ops) => {
                assert_eq!(ops.len(), 2, "only the 2 modified style cells should emit WAL ops");
            }
            DeltaOutcome::NoChange => panic!("expected incremental Delta beyond 16,384 styled cells, got NoChange"),
            DeltaOutcome::FullSnapshot => panic!("expected incremental Delta beyond 16,384 styled cells, got FullSnapshot"),
        }
    }

    #[test]
    fn c1_host_open_password_blocks_wal_delta_and_password_protected_flag() {
        let mut prev = Workbook::new_blank();
        prev.sheet_mut(0).set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        assert!(!prev.password_protected());
        assert!(!prev.lacks_local_open_password());

        let mut cur = prev.clone();
        cur.sheet_mut(0).set(0, 0, Cell { value: Value::Number(2.0), formula: None });
        assert!(
            matches!(compute_wal_delta(&prev, &cur), DeltaOutcome::Delta(_)),
            "unprotected edit should normally use WAL delta"
        );

        // Once host_has_open_password is set without a local password, workbook is protected
        // and WAL delta MUST refuse to emit plaintext frames.
        cur.host_has_open_password = true;
        assert!(cur.password_protected());
        assert!(cur.lacks_local_open_password());
        assert!(
            matches!(compute_wal_delta(&prev, &cur), DeltaOutcome::FullSnapshot),
            "cur.host_has_open_password must block plaintext WAL delta"
        );

        prev.host_has_open_password = true;
        cur.host_has_open_password = false;
        assert!(
            matches!(compute_wal_delta(&prev, &cur), DeltaOutcome::FullSnapshot),
            "prev.host_has_open_password must block plaintext WAL delta"
        );

        // Setting a local open password clears lacks_local_open_password while keeping password_protected.
        prev.encryption = Some(crate::crypto::EncryptionSettings::new("CopyPass#1"));
        assert!(prev.password_protected());
        assert!(!prev.lacks_local_open_password());
    }
}

#[cfg(test)]
mod frame_cost_tests {
    use super::*;
    use crate::capacity::expansion_cost::observe;

    #[test]
    fn wal_frame_refuses_one_byte_short_before_copying_the_unaffordable_field() {
        let mut ops = vec![
            WalOp::SetCell {
                sheet_idx: 0,
                row: 0,
                col: 0,
                cell: Cell { value: Value::Number(21.0), formula: Some("=7*3".into()) },
            },
            WalOp::SetCellStyle {
                sheet_idx: 0,
                row: 0,
                col: 0,
                style: Some((Box::new(crate::style::CellStyle { bold: true, ..Default::default() }), false)),
            },
        ];
        let text = "月结🙂".repeat(100);
        for row in 1..=6 {
            ops.push(WalOp::SetCell {
                sheet_idx: 0,
                row,
                col: 0,
                cell: Cell { value: Value::Text(text.clone().into()), formula: None },
            });
        }
        let encode = || encode_wal_frame(7, 123, [0; 32], &ops);
        let full = encode().unwrap();
        let budget = full.len();
        let parsed = parse_wal_frame_at(&full, 0).unwrap();
        assert_eq!(budget, WAL_HEADER_LEN + parsed.payload.len());
        let decoded = decode_wal_payload(parsed.payload).unwrap();
        assert_eq!(decoded.len(), 8);
        assert_eq!(encode_wal_frame(7, 123, [0; 32], &decoded).unwrap(), full);
        let (exact, accepted) = observe(Some(("wal.frame", budget)), encode);
        let (short, failed) = observe(Some(("wal.frame", budget - 1)), encode);
        let (tiny, none) = observe(Some(("wal.frame", WAL_HEADER_LEN + 3)), encode);
        eprintln!(
            "bytes={budget} text={} fields_copied={}/{}/{} live_lengths={}/{}/{}",
            text.len(),
            accepted.get("wal.fields"),
            failed.get("wal.fields"),
            none.get("wal.fields"),
            accepted.get("wal.live"),
            failed.get("wal.live"),
            none.get("wal.live")
        );
        eprintln!(
            "separate_frame_capacity={}/{}/{}",
            accepted.get("wal.capacity"),
            failed.get("wal.capacity"),
            none.get("wal.capacity")
        );
        assert_eq!(exact.unwrap(), full);
        assert!(accepted.get("wal.fields") >= 6 * text.len());
        assert!(short.is_none() && tiny.is_none());
        assert!(failed.get("wal.fields") + text.len() <= accepted.get("wal.fields"));
        assert_eq!(none.get("wal.fields"), 0);
        // 分开记录单帧实际长度和预留容量，不用它们代替进程内存。
        assert_eq!(accepted.get("wal.live"), budget);
        assert!(accepted.get("wal.capacity") <= budget);
        for n in 1..=2 {
            let fit = encode_wal_frame(7, 123, [0; 32], &ops[..n]).unwrap();
            let short = fit.len() - 1;
            let (result, reads) =
                observe(None, || encode_wal_frame_bounded(7, 123, [0; 32], &ops[..n], short as u64));
            assert!(result.is_none());
            assert!(reads.get("wal.live") <= short && reads.get("wal.capacity") <= short);
        }
        // 与真实阈值对照。复用文本，避免在本测试先构建一份完整的未裁剪帧。
        let value = Value::text("月".repeat(30_000));
        let long: Vec<_> = (0..128)
            .map(|row| WalOp::SetCell {
                sheet_idx: 0,
                row,
                col: 0,
                cell: Cell { value: value.clone(), formula: None },
            })
            .collect();
        for count in [32, 64, 128] {
            let (frame, stats) = observe(None, || encode_wal_frame(7, 123, [0; 32], &long[..count]));
            let size = frame.as_ref().map(Vec::len);
            eprintln!(
                "ops={count} frame={size:?} live={} capacity={}",
                stats.get("wal.live"),
                stats.get("wal.capacity")
            );
            assert_eq!(size, (count == 32).then_some(2_880_708));
            assert!(stats.get("wal.live") <= MAX_WAL_BYTES as usize);
            assert!(stats.get("wal.capacity") <= MAX_WAL_BYTES as usize);
            // 一条文本含 90,000 字节，4 MiB 放不下第 47 份。
            assert_eq!(stats.get("wal.fields"), count.min(46) * 90_000);
        }
        let op = WalOp::ClearCell { sheet_idx: 0, row: 2, col: 0 };
        let mut many = vec![op.clone(); MAX_WAL_DELTA_OPS];
        assert!(encode_wal_frame(7, 123, [0; 32], &many).is_some());
        many.push(op);
        assert!(encode_wal_frame(7, 123, [0; 32], &many).is_none());
    }
}

#[cfg(test)]
#[test]
fn o09_wal_766_respects_cell_image_identity_bytes_metadata_and_noop_reallocation() {
    use crate::cell_images::CellImage;
    use std::sync::Arc;
    let mut base = Workbook::new_blank();
    let key = "ID_MEDIA";
    base.cell_image_catalog.insert(key.into());
    base.cell_images.insert(
        key.into(),
        CellImage {
            data: Arc::new(vec![3, 1, 4]),
            ext: "png".into(),
            alt: "receipt".into(),
            width: 9,
            height: 12,
        },
    );
    let mut same = base.clone();
    let a = same.cell_images.get_mut(key).unwrap();
    a.data = Arc::new(a.data.as_ref().clone());
    assert!(matches!(compute_wal_delta(&base, &same), DeltaOutcome::NoChange));
    let mut outcomes = Vec::new();
    for which in 0..7 {
        let mut edited = same.clone();
        let item = edited.cell_images.get_mut(key).unwrap();
        match which {
            0 => item.data = Arc::new(vec![3, 1, 5]),
            1 => item.ext = "jpeg".into(),
            2 => item.alt.push('!'),
            3 => item.width += 1,
            4 => item.height += 1,
            5 => {
                edited.cell_images.remove(key);
            }
            _ => {
                let item = edited.cell_images.remove(key).unwrap();
                edited.cell_images.insert("ID_OTHER".into(), item);
            }
        }
        outcomes.push(matches!(
            compute_wal_delta(&base, &edited),
            DeltaOutcome::FullSnapshot
        ));
    }
    assert_eq!(outcomes, vec![true; 7]);
}
