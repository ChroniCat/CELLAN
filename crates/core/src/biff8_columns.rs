//! Insert and delete whole columns directly in a BIFF8 `Workbook` stream.
//!
//! The result is loaded again and compared with the live workbook before anything is saved
//! (see `biff8_native::stage`). Whatever this pass does not move correctly is therefore
//! reported to the user instead of being written.

use super::*;
use crate::biff8_rowblock::{ColState, build_colinfo_bytes};

const VPAGEBREAKS: u16 = 0x001A;
const AUTOFILTER: u16 = 0x009E;
const LAST: u32 = MAX_BIFF8_COL;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ColShift {
    pub at: u32,
    pub count: u32,
    pub delete: bool,
    /// Ranges which end in column IV keep that end when columns are deleted. The range may have
    /// been cut off at IV when an earlier insertion was saved.
    pub pin: bool,
}

impl ColShift {
    fn end(self) -> u32 {
        self.at.saturating_add(self.count)
    }

    /// `None`: the column is deleted.
    fn map(self, col: u16) -> Result<Option<u16>> {
        let c = u32::from(col);
        if c < self.at {
            return Ok(Some(col));
        }
        if self.delete {
            return Ok((c >= self.end()).then(|| (c - self.count) as u16));
        }
        let next = c + self.count;
        ensure!(next <= LAST, "插入列后内容超出 .xls 的最后一列（IV）");
        Ok(Some(next as u16))
    }

    /// Column of an object corner: a deleted column collapses to the start of the deletion.
    fn map_point(self, col: u16) -> u16 {
        self.map(col)
            .map_or(LAST as u16, |c| c.unwrap_or(self.at.min(LAST) as u16))
    }

    /// Cell ranges: an end in column IV stays there on insertion.
    fn map_range(self, c1: u16, c2: u16) -> Result<Option<(u16, u16)>> {
        let (a, b) = (u32::from(c1.min(c2)), u32::from(c1.max(c2)));
        let pinned = b == LAST;
        if !self.delete {
            let na = if pinned && a == 0 { Some(0) } else { self.map(a as u16)? };
            let nb = if pinned { Some(LAST as u16) } else { self.map(b as u16)? };
            return Ok(na.zip(nb));
        }
        if a >= self.at && b < self.end() {
            return Ok(None);
        }
        let na = if a < self.at { a } else { a.max(self.end()) - self.count };
        let nb = if pinned && self.pin {
            LAST
        } else if b >= self.end() {
            b - self.count
        } else {
            b.min(self.at.saturating_sub(1))
        };
        Ok((na <= nb).then_some((na as u16, nb as u16)))
    }

    /// References: `1:3` covers whole rows and stays so.
    fn map_ref(self, c1: u16, c2: u16) -> Result<Option<(u16, u16)>> {
        if c1.min(c2) == 0 && u32::from(c1.max(c2)) == LAST {
            return Ok(Some((c1, c2)));
        }
        let mapped = self.map_range(c1, c2)?;
        Ok(if c1 <= c2 { mapped } else { mapped.map(|(a, b)| (b, a)) })
    }

    /// First column of a range that is still there afterwards, in old coordinates.
    fn first_surviving(self, c1: u16) -> u16 {
        if self.delete && (self.at..self.end()).contains(&u32::from(c1)) {
            self.end().min(LAST) as u16
        } else {
            c1
        }
    }

    fn structural(self) -> crate::structural::Structural {
        use crate::structural::Structural;
        if self.delete {
            Structural::DeleteCols { at: self.at, n: self.count }
        } else {
            Structural::InsertCols { at: self.at, n: self.count }
        }
    }
}

/// How relative columns are stored in the formula at hand.
#[derive(Clone, Copy)]
enum Anchor {
    /// Cells, names, charts: always the column itself.
    None,
    /// `CF`, `DV`: `PtgRefN` holds the distance from this column (before, after).
    RefN(u16, u16),
    /// `CF12`: `PtgRef` also holds a distance if the column is relative.
    Cf12(u16, u16),
}

struct Target<'a> {
    globals: &'a GlobalsContext,
    bof: usize,
    name: &'a str,
    shift: ColShift,
}

fn set_col(tok: &mut [u8], at: usize, col: u16) -> Result<bool> {
    let word = u16le(tok, at)?;
    let next = (word & 0xFF00) | (col & 0xFF);
    write_u16le(tok, at, next);
    Ok(next != word)
}

impl Target<'_> {
    /// `cols`: offset of the column words, one for a cell and two for an area. Returns `None`
    /// if the reference no longer exists.
    fn shift_cols(&self, tok: &mut [u8], cols: &[usize], n_token: bool, anchor: Anchor) -> Result<Option<bool>> {
        let base = match anchor {
            Anchor::RefN(old, new) if n_token => Some((old, new)),
            Anchor::Cf12(old, new) => Some((old, new)),
            _ => None,
        };
        let mut old = [0u16; 2];
        let mut relative = [false; 2];
        for (k, &at) in cols.iter().enumerate() {
            let word = u16le(tok, at)?;
            relative[k] = word & 0x4000 != 0;
            old[k] = word & 0xFF;
            if relative[k] {
                match base {
                    Some((from, _)) => old[k] = (from + old[k]) & 0xFF,
                    // Distance from an unknown cell: nothing to move.
                    None if n_token => return Ok(Some(false)),
                    None => {}
                }
            }
        }
        let new = if cols.len() == 1 {
            self.shift.map(old[0])?.map(|c| [c, 0])
        } else {
            self.shift.map_ref(old[0], old[1])?.map(|(a, b)| [a, b])
        };
        let Some(mut new) = new else { return Ok(None) };
        let mut changed = false;
        for (k, &at) in cols.iter().enumerate() {
            if relative[k] && let Some((_, to)) = base {
                new[k] = new[k].wrapping_sub(to);
            }
            changed |= set_col(tok, at, new[k])?;
        }
        Ok(Some(changed))
    }

    fn rgce(&self, rgce: &mut [u8], mut rgcb: Option<&mut [u8]>, own: bool, anchor: Anchor) -> Result<bool> {
        let mut i = 0;
        let mut extra = 0;
        let mut changed = false;
        while i < rgce.len() {
            let len = ptg_token_len(&rgce[i..])?;
            let tok = &mut rgce[i..i + len];
            i += len;
            let ptg = tok[0];
            ensure!(ptg != 0x18 || !own, "公式含结构化引用或透视名称，不能通过 BIFF8 原包插删列");
            if !(0x20..=0x7F).contains(&ptg) {
                continue;
            }
            // (offsets of the column words, relative form, error token)
            let (cols, n_token, error): (&[usize], bool, u8) = match (ptg & 0x1F) | 0x20 {
                0x20 => {
                    if let Some(cb) = rgcb.as_deref() {
                        skip_ptg_extra_array(cb, &mut extra)?;
                    }
                    continue;
                }
                0x26 => {
                    if let Some(cb) = rgcb.as_deref_mut() {
                        let n = usize::from(u16le(cb, extra)?);
                        for k in 0..if own { n } else { 0 } {
                            let at = extra + 2 + k * 8;
                            let (a, b) = self
                                .shift
                                .map_ref(u16le(cb, at + 4)?, u16le(cb, at + 6)?)?
                                .context("公式引用的区域已被整列删除")?;
                            write_u16le(cb, at + 4, a);
                            write_u16le(cb, at + 6, b);
                        }
                        extra += 2 + n * 8;
                        ensure!(extra <= cb.len(), "PtgExtraMem 截断");
                    }
                    continue;
                }
                0x24 if own => (&[3], false, 0x0A),
                0x2C if own => (&[3], true, 0x0A),
                0x25 if own => (&[5, 7], false, 0x0B),
                0x2D if own => (&[5, 7], true, 0x0B),
                0x3A | 0x3B => {
                    let ixti = u16le(tok, 1)?;
                    if self.globals.classify_ixti(ixti, self.bof) != ExternTargetKind::TargetSingleSheet {
                        continue;
                    }
                    if ptg & 1 == 0 { (&[5], false, 0x1C) } else { (&[7, 9], false, 0x1D) }
                }
                _ => continue,
            };
            // References to another sheet are never stored as a distance.
            let anchor = if error >= 0x1C { Anchor::None } else { anchor };
            match self.shift_cols(tok, cols, n_token, anchor)? {
                Some(c) => changed |= c,
                None => {
                    tok[0] = (ptg & 0x60) | error;
                    let keep = if error >= 0x1C { 3 } else { 1 };
                    tok[keep..].fill(0);
                    changed = true;
                }
            }
        }
        Ok(changed)
    }

    fn mark(&self, body: &[u8], own: bool) -> Result<Option<Vec<u8>>> {
        let tx = crate::transform::CoordTransform::from_structural(0, &self.shift.structural());
        rewrite_hlink_text_mark_with(body, |loc| {
            Ok(crate::transform::rewrite_internal_link_location_for_target(loc, self.name, own, &tx))
        })
    }

    /// Defined names and pivot sources. All changes keep the length of their record.
    fn globals_stream(&self, data: &mut [u8], end: usize) -> Result<()> {
        let mut p = 0;
        while p < end {
            let (_, id, r) = next_rec(data, &mut p)?;
            match id {
                EOF => break,
                NAME_REC if r.len() >= 15 => {
                    let body = &mut data[r];
                    let cce = usize::from(u16le(body, 4)?);
                    let itab = usize::from(u16le(body, 8)?);
                    let start = 15 + usize::from(body[3]) * (1 + usize::from(body[14] & 1));
                    if cce == 0 {
                        continue;
                    }
                    ensure!(start + cce <= body.len(), "定义名称跨 CONTINUE，不支持 BIFF8 原包插删列");
                    let (rgce, rgcb) = body[start..].split_at_mut(cce);
                    self.rgce(rgce, Some(rgcb), itab == self.bof + 1, Anchor::None)?;
                }
                DCONREF if r.len() >= 9 => {
                    let body = &mut data[r];
                    let len = usize::from(u16le(body, 6)?) * (1 + usize::from(body[8] & 1));
                    let Some(raw) = body.get(9..9 + len) else { continue };
                    let file = decode_biff_chars(raw, body[8] & 1 != 0)?;
                    if file
                        .strip_prefix('\u{2}')
                        .is_some_and(|s| s.eq_ignore_ascii_case(self.name))
                    {
                        let (a, b) = self
                            .shift
                            .map_range(u16::from(body[4]), u16::from(body[5]))?
                            .context("不能通过 BIFF8 原包删除透视表的全部来源列")?;
                        body[4] = a as u8;
                        body[5] = b as u8;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Columns of the worksheet's own AutoFilter, from its hidden `_FilterDatabase` name.
    fn filter_columns(&self, data: &[u8], end: usize) -> Result<Option<(u16, u16)>> {
        let mut p = 0;
        while p < end {
            let (_, id, r) = next_rec(data, &mut p)?;
            if id == EOF {
                break;
            }
            if id != NAME_REC || r.len() < 15 {
                continue;
            }
            let body = &data[r];
            let wide = body[14] & 1 != 0;
            let start = 15 + usize::from(body[3]) * (1 + usize::from(wide));
            if usize::from(u16le(body, 8)?) != self.bof + 1 {
                continue;
            }
            let Some(raw) = body.get(15..start) else { continue };
            let name = decode_biff_chars(raw, wide)?;
            let builtin = u16le(body, 0)? & 0x20 != 0 && name == "\u{d}";
            if (builtin || name.to_ascii_lowercase().ends_with("_filterdatabase"))
                && let Some(rgce) = body.get(start..start + usize::from(u16le(body, 4)?))
                && rgce.len() == 11
                && rgce[0] & 0x1F == 0x1B
            {
                return Ok(Some((u16le(rgce, 7)? & 0xFF, u16le(rgce, 9)? & 0xFF)));
            }
        }
        Ok(None)
    }
}

/// Apply `shift` to the worksheet `name` and to everything that refers to it.
pub(crate) fn apply(stream: &[u8], name: &str, shift: ColShift) -> Result<Vec<u8>> {
    ensure!(shift.at <= LAST && shift.count <= LAST + 1, "插删列超出 .xls 的 256 列");
    let layout = WorkbookLayout::parse(stream)?;
    layout.ensure_relocatable()?;
    let globals = GlobalsContext::parse(stream, &layout)?;
    let ws = globals
        .ws_to_bof
        .iter()
        .position(|&b| globals.bound_sheets[b].name == name)
        .context("找不到插删列的工作表")?;
    let order = globals.ws_to_stream[ws];
    let target = Target { globals: &globals, bof: globals.ws_to_bof[ws], name, shift };
    ensure!(layout.substreams[order].dt == 0, "只能对普通工作表插删列");

    let filter = target.filter_columns(stream, layout.globals_end)?;
    let mut head = stream[..layout.globals_end].to_vec();
    target.globals_stream(&mut head, layout.globals_end)?;
    let mut rewrites = Vec::with_capacity(layout.substreams.len());
    let mut refs = 0;
    for sub in &layout.substreams {
        let bytes = &stream[sub.range.clone()];
        rewrites.push(if sub.stream_order == order {
            let (out, removed) = target.worksheet(bytes, filter)?;
            refs -= removed;
            SheetRewrite::Replaced(out)
        } else {
            rewrite_foreign_refs(
                bytes,
                sub.dt,
                &mut |rgce, rgcb| target.rgce(rgce, rgcb, false, Anchor::None),
                &mut |body| target.mark(body, false),
            )?
        });
    }
    let mut sst = SstAppender::from_stream(stream, &layout)?;
    if refs != 0 {
        sst.adjust_total_refs(refs);
    }
    layout.relocate_with_patched_globals(
        stream,
        Some(&head),
        &sst,
        &rewrites,
        RelocOptions { reset_recalc_id: true },
    )
}

// ============================================================================
// The worksheet itself
// ============================================================================

/// `(row, new column)` of a shared formula cell and its own tokens afterwards.
type Member = (u16, u16, Vec<u8>, Vec<u8>);

fn ptg_exp(row: u16, col: u16) -> Vec<u8> {
    let mut out = vec![1];
    out.extend_from_slice(&row.to_le_bytes());
    out.extend_from_slice(&col.to_le_bytes());
    out
}

/// Express `rgce` of the cell at `(row, col)` in the relative form of `old`.
fn share_again(old: &[u8], rgce: &[u8], (row, col): (u16, u16)) -> Result<Vec<u8>> {
    let mut out = rgce.to_vec();
    let mut i = 0;
    while i < out.len() {
        let len = ptg_token_len(&out[i..])?;
        let before = old.get(i).copied().unwrap_or(0);
        let tok = &mut out[i..i + len];
        let cols: &[usize] = match (tok[0] & 0x1F, before & 0x1F) {
            (0x04, 0x0C) => &[3],
            (0x05, 0x0D) => &[5, 7],
            _ => &[],
        };
        for (k, &at) in cols.iter().enumerate() {
            let word = u16le(tok, at)?;
            if word & 0x4000 != 0 {
                set_col(tok, at, (word & 0xFF).wrapping_sub(col))?;
            }
            if word & 0x8000 != 0 {
                let r = u16le(tok, 1 + k * 2)?;
                write_u16le(tok, 1 + k * 2, r.wrapping_sub(row));
            }
        }
        if !cols.is_empty() {
            tok[0] = before;
        }
        i += len;
    }
    Ok(out)
}

impl Target<'_> {
    /// Returns the new substream and the number of removed shared strings.
    fn worksheet(&self, bytes: &[u8], filter: Option<(u16, u16)>) -> Result<(Vec<u8>, i64)> {
        let mut top = parse_top_items(bytes)?;
        self.preflight(&top)?;
        self.drawings(&mut top)?;
        let parsed = parse_cell_table(&top)?;
        let emit_blocks = parsed.index_item_idx.is_some() || parsed.orig_dbcell_count > 0;
        let mut removed = 0;

        // Shared formulas stay shared only if one relative form still describes every cell.
        let mut members: Vec<Vec<Member>> = vec![Vec::new(); parsed.shrfmlas.len()];
        for (&row, data) in &parsed.rows {
            for item in &data.items {
                if let OwnedCellItem::Formula(fc) = item
                    && let Some(id) = fc.shr_id
                    && let Some(col) = self.shift.map(fc.col)?
                {
                    let def = &parsed.shrfmlas[id];
                    let (mut rgce, mut rgcb) = self.expand(def, (row, fc.col))?;
                    self.rgce(&mut rgce, Some(&mut rgcb), true, Anchor::None)?;
                    members[id].push((row, col, rgce, rgcb));
                }
            }
        }
        let mut hosts: HashMap<(u16, u16), ShrFmlaDef> = HashMap::new();
        let mut shared: HashMap<(u16, u16), (u16, u16)> = HashMap::new();
        let mut single: HashMap<(u16, u16), (Vec<u8>, Vec<u8>)> = HashMap::new();
        for (def, cells) in parsed.shrfmlas.iter().zip(members) {
            match self.shared_after(def, &cells)? {
                Some(next) => {
                    let at = (next.rw_first, u16::from(next.col_first));
                    shared.extend(cells.iter().map(|m| ((m.0, m.1), at)));
                    hosts.insert(at, next);
                }
                None => single.extend(cells.into_iter().map(|(r, c, a, b)| ((r, c), (a, b)))),
            }
        }

        let mut rows = Vec::with_capacity(parsed.rows.len());
        let mut sheet_cols: Option<(u16, u16)> = None;
        for (row, mut data) in parsed.rows {
            data.items.sort_by_key(OwnedCellItem::col_first);
            let mut cells = Vec::new();
            let mut span: Option<(u16, u16)> = None;
            let mut grow = |a: u16, b: u16| {
                span = Some(span.map_or((a, b), |(x, y)| (x.min(a), y.max(b))));
            };
            for item in data.items {
                match item {
                    OwnedCellItem::Single { col, id, mut raw, .. } => {
                        // Empty formatted cells may leave the sheet on the right, content may not.
                        let next = if id == BLANK { self.shift.map(col).unwrap_or(None) } else { self.shift.map(col)? };
                        let Some(next) = next else {
                            removed += i64::from(id == LABELSST);
                            continue;
                        };
                        write_u16le(&mut raw, 6, next);
                        cells.extend_from_slice(&raw);
                        grow(next, next);
                    }
                    OwnedCellItem::MulBlank { col_first, xfs, .. } => {
                        let moved = xfs
                            .into_iter()
                            .enumerate()
                            .filter_map(|(k, xf)| {
                                let col = self.shift.map(col_first + k as u16).ok()??;
                                Some((col, xf))
                            })
                            .collect::<Vec<_>>();
                        for run in moved.chunk_by(|a, b| a.0 + 1 == b.0) {
                            let xfs: Vec<u16> = run.iter().map(|c| c.1).collect();
                            emit_mulblank_rec(&mut cells, row, run[0].0, &xfs)?;
                            grow(run[0].0, run[run.len() - 1].0);
                        }
                    }
                    OwnedCellItem::MulRk { col_first, entries, .. } => {
                        let mut moved = Vec::with_capacity(entries.len());
                        for (k, e) in entries.into_iter().enumerate() {
                            if let Some(col) = self.shift.map(col_first + k as u16)? {
                                moved.push((col, e));
                            }
                        }
                        for run in moved.chunk_by(|a, b| a.0 + 1 == b.0) {
                            let list: Vec<(u16, u32)> = run.iter().map(|c| c.1).collect();
                            emit_mulrk_rec(&mut cells, row, run[0].0, &list)?;
                            grow(run[0].0, run[run.len() - 1].0);
                        }
                    }
                    OwnedCellItem::Formula(mut fc) => {
                        let Some(col) = self.shift.map(fc.col)? else { continue };
                        fc.col = col;
                        let at = (row, col);
                        if let Some(&(r, c)) = shared.get(&at) {
                            fc.rgce = ptg_exp(r, c);
                            fc.rgcb.clear();
                        } else if let Some((rgce, rgcb)) = single.remove(&at) {
                            (fc.rgce, fc.rgcb) = (rgce, rgcb);
                            fc.grbit &= !0x0008; // fShrFmla
                        } else if let Some((r, c)) = fc.array_anchor {
                            fc.rgce = ptg_exp(r, self.shift.map(c)?.context("数组公式被部分删除")?);
                            if let Some(def) = fc.hosted_array.as_mut() {
                                let (a, b) = self
                                    .shift
                                    .map_range(u16::from(def.col_first), u16::from(def.col_last))?
                                    .context("数组公式被部分删除")?;
                                (def.col_first, def.col_last) = (a as u8, b as u8);
                                self.rgce(&mut def.rgce, Some(&mut def.rgcb), true, Anchor::None)?;
                            }
                        } else {
                            self.rgce(&mut fc.rgce, Some(&mut fc.rgcb), true, Anchor::None)?;
                        }
                        emit_formula_bundle(&mut cells, row, &fc, hosts.get(&at))?;
                        grow(col, col);
                    }
                }
            }
            let (lo, hi) = span.map_or((0, 0), |(a, b)| (a, b + 1));
            write_u16le(&mut data.body, 2, lo);
            write_u16le(&mut data.body, 4, hi);
            if let Some((a, b)) = span {
                sheet_cols = Some(sheet_cols.map_or((a, b), |(x, y)| (x.min(a), y.max(b))));
            }
            if data.had_explicit_row_rec || !cells.is_empty() {
                rows.push(BuiltRow {
                    rw: row,
                    body: data.body,
                    emit_row_rec: emit_blocks || data.had_explicit_row_rec,
                    cell_bytes: cells,
                });
            }
        }

        let after = top.split_off(parsed.ct_end);
        top.truncate(parsed.ct_start);
        let before = self.records(top, filter)?;
        let after = self.records(after, filter)?;
        let find = |want: u16| {
            before
                .iter()
                .position(|it| matches!(it, TopItem::Record { id, .. } if *id == want))
        };
        let out = assemble_worksheet_bytes(
            &before,
            &after,
            find(INDEX),
            find(DIMENSIONS),
            emit_blocks,
            &rows,
            sheet_cols.map(|c| c.0),
            sheet_cols.map(|c| c.1),
        )?;
        Ok((out, removed))
    }

    fn expand(&self, def: &ShrFmlaDef, cell: (u16, u16)) -> Result<(Vec<u8>, Vec<u8>)> {
        materialize_shrfmla_for_cell(
            &def.rgce,
            &def.rgcb,
            (def.rw_first, u16::from(def.col_first)),
            cell,
            self.globals,
            self.bof,
            None,
        )
    }

    fn shared_after(&self, def: &ShrFmlaDef, cells: &[Member]) -> Result<Option<ShrFmlaDef>> {
        let (a, b) = (u32::from(def.col_first), u32::from(def.col_last));
        if cells.is_empty() || (!self.shift.delete && a < self.shift.at && self.shift.at <= b) {
            return Ok(None);
        }
        let row = cells.iter().map(|m| m.0).min().unwrap_or(0);
        let col = cells.iter().map(|m| m.1).min().unwrap_or(0);
        let Some(first) = cells.iter().find(|m| (m.0, m.1) == (row, col)) else { return Ok(None) };
        let next = ShrFmlaDef {
            rw_first: row,
            rw_last: cells.iter().map(|m| m.0).max().unwrap_or(row),
            col_first: col as u8,
            col_last: cells.iter().map(|m| m.1).max().unwrap_or(col) as u8,
            reserved: def.reserved,
            rgce: share_again(&def.rgce, &first.2, (row, col))?,
            rgcb: first.3.clone(),
        };
        for (r, c, rgce, rgcb) in cells {
            if self.expand(&next, (*r, *c))? != (rgce.clone(), rgcb.clone()) {
                return Ok(None);
            }
        }
        Ok(Some(next))
    }

    /// Refuse what cannot be moved before anything is changed.
    fn preflight(&self, items: &[TopItem]) -> Result<()> {
        let s = self.shift;
        for item in items {
            let TopItem::Record { id, body } = item else { continue };
            match *id {
                PROTECT | PASSWORD if body.len() >= 2 && u16le(body, 0)? != 0 => {
                    bail!("工作表已受保护，不能通过 BIFF8 原包插删列");
                }
                FEAT if body.len() >= 14 && u16le(body, 12)? == 2 => {
                    bail!("工作表设置了允许编辑区域，不能通过 BIFF8 原包插删列");
                }
                AUTOFILTER12 if !crate::xls_autofilter::is_modeled_filter_record(*id, body) => {
                    bail!("工作表含颜色、动态等未支持的筛选条件，不能通过 BIFF8 原包插删列");
                }
                SCENARIO => bail!("工作表含方案，不能通过 BIFF8 原包插删列"),
                SCENMAN if body.len() >= 2 && u16le(body, 0)? > 0 => {
                    bail!("工作表含方案，不能通过 BIFF8 原包插删列");
                }
                SXVIEW if body.len() >= 8 => ensure!(
                    u32::from(u16le(body, 6)?) < s.at,
                    "插删列会移动数据透视表，不能通过 BIFF8 原包写回"
                ),
                ARRAY_REC if body.len() >= 6 => {
                    let (a, b) = (u32::from(body[4]), u32::from(body[5]));
                    let cut = if s.delete {
                        a < s.end() && b >= s.at && !(a >= s.at && b < s.end())
                    } else {
                        a < s.at && s.at <= b
                    };
                    ensure!(!cut, "插删列会切开数组公式，不能通过 BIFF8 原包写回");
                }
                TABLE_REC if body.len() >= 16 => ensure!(
                    [u16::from(body[5]), u16le(body, 10)?, u16le(body, 14)?]
                        .iter()
                        .all(|&c| u32::from(c) < s.at),
                    "插删列会移动模拟运算表，不能通过 BIFF8 原包写回"
                ),
                NOTE if body.len() >= 4 => {
                    ensure!(s.map(u16le(body, 2)?)?.is_some(), "删除的列中有批注，请先删除批注再保存");
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn drawings(&self, items: &mut [TopItem]) -> Result<()> {
        edit_sheet_drawings(items, &mut |a| {
            let mode = u16le(a, 0)? & 3;
            if mode == 3 {
                return Ok(()); // Fixed on the page, such as the box of a note.
            }
            let (c1, c2) = (u16le(a, 2)?, u16le(a, 10)?);
            let n1 = self.shift.map_point(c1);
            // The far edge is half-open: ending on the border of the new column does not stretch.
            let inside = u16::from(u16le(a, 12)? == 0 && c2 > c1);
            let mut n2 = self.shift.map_point(c2 - inside) + inside;
            if mode != 0 {
                n2 = (n1 + c2.saturating_sub(c1)).min(LAST as u16);
            }
            n2 = n2.max(n1);
            write_u16le(a, 2, n1);
            write_u16le(a, 10, n2);
            // Both edges can end up in the same column.
            if n1 == n2 && c1 != c2 && u16le(a, 4)? > u16le(a, 12)? {
                let dx = u16le(a, 4)?;
                write_u16le(a, 12, dx);
            }
            Ok(())
        })
    }

    /// Column words at `at` and `at + 2`. `false`: the range no longer exists.
    fn range(&self, body: &mut [u8], at: usize) -> Result<bool> {
        let Some((a, b)) = self.shift.map_range(u16le(body, at)?, u16le(body, at + 2)?)? else {
            return Ok(false);
        };
        write_u16le(body, at, a);
        write_u16le(body, at + 2, b);
        Ok(true)
    }

    /// Rewrite a counted list of `Ref8U` at the end of `body`; the count is at `count`.
    /// Returns the first column of the first range that is still there (before, after).
    fn ref_list(&self, body: &mut Vec<u8>, count: usize) -> Result<Option<(u16, u16)>> {
        let n = usize::from(u16le(body, count)?);
        let start = count + 2;
        ensure!(n >= 1 && body.len() == start + n * 8, "区域列表长度无效");
        let list = body.split_off(start);
        let mut anchor = None;
        for r in list.chunks_exact(8) {
            let mut r = r.to_vec();
            let old = u16le(&r, 4)?.min(u16le(&r, 6)?);
            if self.range(&mut r, 4)? {
                anchor.get_or_insert((self.shift.first_surviving(old), u16le(&r, 4)?));
                body.extend_from_slice(&r);
            }
        }
        let kept = (body.len() - start) / 8;
        write_u16le(body, count, kept as u16);
        Ok(anchor)
    }

    /// Smallest rectangle around the `Ref8U` list at `start`.
    fn bounds(body: &[u8], start: usize) -> Result<[u8; 8]> {
        let mut b = [u16::MAX, 0, u16::MAX, 0];
        for r in body[start..].chunks_exact(8) {
            b[0] = b[0].min(u16le(r, 0)?);
            b[1] = b[1].max(u16le(r, 2)?);
            b[2] = b[2].min(u16le(r, 4)?);
            b[3] = b[3].max(u16le(r, 6)?);
        }
        let mut out = [0; 8];
        for (k, v) in b.into_iter().enumerate() {
            write_u16le(&mut out, k * 2, v);
        }
        Ok(out)
    }

    fn records(&self, items: Vec<TopItem>, filter: Option<(u16, u16)>) -> Result<Vec<TopItem>> {
        let s = self.shift;
        let mut out: Vec<TopItem> = Vec::with_capacity(items.len());
        // Conditional formats: remaining rules and the anchor column of their formulas.
        let mut cf: (usize, Option<(u16, u16)>) = (0, None);
        let mut cf12: (usize, Option<(u16, u16)>) = (0, None);
        // Bounds and anchor by identifier; `None` if the whole range is deleted.
        let mut formats: HashMap<u16, Option<([u8; 8], (u16, u16))>> = HashMap::new();
        let mut dval: Option<(usize, u32)> = None;
        let mut cols: Option<(usize, [Option<ColState>; 256], Option<ColState>)> = None;
        let mut window: Option<usize> = None;
        let mut no_left_pane = false;
        let mut in_filter12 = false;
        let mut iter = items.into_iter().peekable();
        while let Some(item) = iter.next() {
            let (id, mut body) = match item {
                TopItem::NestedSubstream { mut bytes } => {
                    let mut q = 0;
                    while q < bytes.len() {
                        let (_, nid, r) = next_rec(&bytes, &mut q)?;
                        if nid == BRAI && r.len() >= 8 && bytes[r.start + 1] == 2 {
                            let cce = usize::from(u16le(&bytes, r.start + 6)?);
                            ensure!(8 + cce <= r.len(), "嵌套图表 BRAI 截断");
                            let (rgce, rgcb) = bytes[r.start + 8..r.end].split_at_mut(cce);
                            self.rgce(rgce, Some(rgcb), false, Anchor::None)?;
                        }
                    }
                    out.push(TopItem::NestedSubstream { bytes });
                    continue;
                }
                TopItem::Record { id, body } => (id, body),
            };
            let continues_filter = std::mem::take(&mut in_filter12) && id == CONTINUE_FRT12;
            let keep = match id {
                COLINFO if body.len() >= 10 => {
                    let state = ColState {
                        coldx: u16le(&body, 4)?,
                        ixfe: u16le(&body, 6)?,
                        grbit: u16le(&body, 8)?,
                        reserved: if body.len() >= 12 { u16le(&body, 10)? } else { 0 },
                    };
                    let slot = cols.get_or_insert_with(|| (out.len(), [None; 256], None));
                    for c in u16le(&body, 0)?..=u16le(&body, 2)?.min(256) {
                        if c == 256 {
                            slot.2 = Some(state);
                        } else if let Ok(Some(c)) = s.map(c) {
                            slot.1[usize::from(c)] = Some(state);
                        }
                    }
                    false
                }
                WINDOW2 => {
                    window = Some(out.len());
                    true
                }
                PANE if body.len() >= 10 => {
                    let frozen = window.is_some_and(|w| {
                        matches!(&out[w], TopItem::Record { body, .. } if body.first().is_some_and(|b| b & 8 != 0))
                    });
                    let (x, left) = (u32::from(u16le(&body, 0)?), u32::from(u16le(&body, 6)?));
                    let mut keep = true;
                    if frozen && x > 0 {
                        let step = |v: u32| {
                            if s.delete {
                                if v >= s.end() { v - s.count } else { v.min(s.at) }
                            } else if v > s.at {
                                v + s.count
                            } else {
                                v
                            }
                        };
                        let nx = step(x);
                        ensure!(nx <= LAST, "插入列后冻结窗格超出 .xls 的最后一列");
                        write_u16le(&mut body, 0, nx as u16);
                        write_u16le(&mut body, 6, step(left).min(LAST) as u16);
                        if nx == 0 {
                            no_left_pane = true;
                            keep = u16le(&body, 2)? != 0;
                            body[8] |= 2; // Only the panes above and below each other are left.
                            if !keep && let Some(w) = window
                                && let TopItem::Record { body, .. } = &mut out[w]
                            {
                                let bits = u16le(body, 0)? & !0x0108;
                                write_u16le(body, 0, bits);
                            }
                        }
                    }
                    keep
                }
                SELECTION if body.len() >= 9 => {
                    let col = s.map_point(u16le(&body, 3)?);
                    write_u16le(&mut body, 3, col);
                    for r in body[9..].chunks_exact_mut(6) {
                        let (a, b) = s.map_range(u16::from(r[4]), u16::from(r[5]))?.unwrap_or_else(|| {
                            let c = s.at.min(LAST) as u16;
                            (c, c)
                        });
                        (r[4], r[5]) = (a as u8, b as u8);
                    }
                    !no_left_pane || body[0] >= 2
                }
                VPAGEBREAKS if body.len() >= 2 => {
                    let mut kept: Vec<[u8; 6]> = Vec::new();
                    for b in body[2..].chunks_exact(6) {
                        if let Some(c) = s.map(u16le(b, 0)?)?.filter(|&c| c > 0) {
                            let mut b: [u8; 6] = b.try_into()?;
                            write_u16le(&mut b, 0, c);
                            kept.push(b);
                        }
                    }
                    kept.dedup_by_key(|b| [b[0], b[1]]);
                    body = (kept.len() as u16).to_le_bytes().to_vec();
                    body.extend(kept.iter().flatten());
                    !kept.is_empty()
                }
                NOTE if body.len() >= 4 => {
                    let col = s.map(u16le(&body, 2)?)?.context("批注所在列已删除")?;
                    write_u16le(&mut body, 2, col);
                    true
                }
                MERGEDCELLS if body.len() >= 2 => {
                    let list = body.split_off(2);
                    for r in list.chunks_exact(8) {
                        let mut r = r.to_vec();
                        if self.range(&mut r, 4)? && (r[0..2] != r[2..4] || r[4..6] != r[6..8]) {
                            body.extend_from_slice(&r);
                        }
                    }
                    let n = (body.len() - 2) / 8;
                    write_u16le(&mut body, 0, n as u16);
                    n > 0
                }
                AUTOFILTERINFO | AUTOFILTER if body.len() >= 2 => {
                    let (a, b) = filter.context("找不到筛选区域，不能通过 BIFF8 原包插删列")?;
                    let (na, nb) = s
                        .map_range(a, b)?
                        .context("筛选区域的列全部被删除，请先取消筛选再保存")?;
                    if id == AUTOFILTERINFO {
                        write_u16le(&mut body, 0, nb - na + 1);
                        true
                    } else if let Some(c) = s.map(a + u16le(&body, 0)?)? {
                        write_u16le(&mut body, 0, c - na);
                        true
                    } else {
                        false
                    }
                }
                _ if id == AUTOFILTER12 || continues_filter => {
                    ensure!(body.len() >= 14, "AUTOFILTER12 记录过短");
                    in_filter12 = true;
                    let old = u16le(&body, 8)?;
                    ensure!(self.range(&mut body, 8)?, "筛选区域的列全部被删除，请先取消筛选再保存");
                    if id == AUTOFILTER12 {
                        let na = u16le(&body, 8)?;
                        match s.map(old + u16le(&body, 12)?)? {
                            Some(c) => {
                                write_u16le(&mut body, 12, c - na);
                                true
                            }
                            None => {
                                // The condition leaves with its column, including its continuations.
                                while iter
                                    .next_if(|n| matches!(n, TopItem::Record { id, .. } if *id == CONTINUE_FRT12))
                                    .is_some()
                                {}
                                in_filter12 = false;
                                false
                            }
                        }
                    } else {
                        true
                    }
                }
                CONDFMT | CONDFMT12 => {
                    let lead = if id == CONDFMT { 0 } else { 12 };
                    while let Some(TopItem::Record { body: more, .. }) =
                        iter.next_if(|n| matches!(n, TopItem::Record { id, .. } if *id == CONTINUE))
                    {
                        body.extend_from_slice(&more);
                    }
                    ensure!(body.len() >= lead + 22, "条件格式记录截断");
                    let rules = usize::from(u16le(&body, lead)?);
                    let key = u16le(&body, lead + 2)? >> 1;
                    let anchor = self.ref_list(&mut body, lead + 12)?;
                    let state = if let Some((first, new)) = anchor {
                        let bounds = Self::bounds(&body, lead + 14)?;
                        body[lead + 4..lead + 12].copy_from_slice(&bounds);
                        if id == CONDFMT12 {
                            body[4..12].copy_from_slice(&bounds);
                        }
                        formats.insert(key, Some((bounds, (first, new))));
                        Some((first, new))
                    } else {
                        formats.insert(key, None);
                        None
                    };
                    if id == CONDFMT { cf = (rules, state) } else { cf12 = (rules, state) }
                    if state.is_some() && body.len() > MAX_BIFF_BODY {
                        // Never cut an 8-byte Ref8U entry across a CONTINUE boundary.
                        let hdr = lead + 14;
                        let first = hdr + ((MAX_BIFF_BODY - hdr) / 8) * 8;
                        out.push(TopItem::Record { id, body: body[..first].to_vec() });
                        out.extend(
                            body[first..]
                                .chunks((MAX_BIFF_BODY / 8) * 8)
                                .map(|c| TopItem::Record { id: CONTINUE, body: c.to_vec() }),
                        );
                        continue;
                    }
                    state.is_some()
                }
                CF => {
                    ensure!(cf.0 > 0, "条件格式规则缺少所属区域");
                    cf.0 -= 1;
                    if let Some((old, new)) = cf.1 {
                        let (a, b) = cf_formula_ranges(&body)?;
                        for r in [a, b] {
                            self.rgce(&mut body[r], None, true, Anchor::RefN(old, new))?;
                        }
                    }
                    cf.1.is_some()
                }
                CF12 => {
                    ensure!(cf12.0 > 0, "条件格式规则缺少所属区域");
                    cf12.0 -= 1;
                    let mut cuts = vec![body.len()];
                    while let Some(TopItem::Record { body: more, .. }) =
                        iter.next_if(|n| matches!(n, TopItem::Record { id, .. } if *id == CONTINUE))
                    {
                        cuts.push(more.len());
                        body.extend_from_slice(&more);
                    }
                    if let Some((old, new)) = cf12.1 {
                        let ranges = parse_cf12_formula_ranges(&body)?;
                        for r in ranges.cf_formulas {
                            self.rgce(&mut body[r], None, true, Anchor::Cf12(old, new))?;
                        }
                        for r in ranges.cfvo_formulas {
                            self.rgce(&mut body[r], None, true, Anchor::None)?;
                        }
                        let mut rest = body.as_slice();
                        for (k, n) in cuts.into_iter().enumerate() {
                            let (part, next) = rest.split_at(n);
                            out.push(TopItem::Record {
                                id: if k == 0 { CF12 } else { CONTINUE },
                                body: part.to_vec(),
                            });
                            rest = next;
                        }
                    }
                    false
                }
                CFEX => {
                    ensure!(body.len() >= 18, "CFEx 记录截断");
                    let is_cf12 = u32le(&body, 12)? != 0;
                    let info = match formats.get(&u16le(&body, 16)?) {
                        Some(info) => *info,
                        None => {
                            let old = u16le(&body, 8)?;
                            let kept = self.range(&mut body, 8)?;
                            kept.then(|| -> Result<_> {
                                let bounds: [u8; 8] = body[4..12].try_into()?;
                                Ok((bounds, (s.first_surviving(old), u16le(&body, 8)?)))
                            })
                            .transpose()?
                        }
                    };
                    if is_cf12 {
                        cf12 = (1, info.map(|i| i.1));
                    }
                    if let Some((bounds, _)) = info {
                        body[4..12].copy_from_slice(&bounds);
                    }
                    info.is_some()
                }
                DVAL => {
                    ensure!(body.len() == 18, "DVAL 记录长度无效");
                    dval = Some((out.len(), 0));
                    true
                }
                DV => {
                    let (a, b, list) = dv_section_offsets(&body)?;
                    let anchor = self.ref_list(&mut body, list)?;
                    if let Some((first, new)) = anchor {
                        for r in [a, b] {
                            self.rgce(&mut body[r], None, true, Anchor::RefN(first, new))?;
                        }
                        if let Some(d) = &mut dval {
                            d.1 += 1;
                        }
                    }
                    anchor.is_some()
                }
                HLINK if body.len() >= 8 => {
                    if self.range(&mut body, 4)? {
                        if let Some(next) = self.mark(&body, true)? {
                            body = next;
                        }
                        true
                    } else {
                        false
                    }
                }
                HLINKTOOLTIP if body.len() >= 10 => self.range(&mut body, 6)?,
                FEAT if body.len() >= 35 => self.feature_refs(&mut body)?,
                FEATURE11 | FEATURE12 => {
                    ensure!(body.len() >= 35, "表格记录过短");
                    let (a, b) = (u32::from(u16le(&body, 8)?), u32::from(u16le(&body, 10)?));
                    let apart = if s.delete { b < s.at || a >= s.end() } else { b < s.at || a >= s.at };
                    ensure!(apart, "插删列会改变表格的列，不能通过 BIFF8 原包写回");
                    self.range(&mut body, 8)? && self.feature_refs(&mut body)?
                }
                _ => true,
            };
            if keep {
                out.push(TopItem::Record { id, body });
            }
        }
        ensure!(cf12.0 == 0, "条件格式记录未闭合");

        // From here on positions in `out` change: last ones first.
        if let Some((at, n)) = dval {
            if n == 0 {
                out.remove(at);
            } else if let TopItem::Record { body, .. } = &mut out[at] {
                write_u32le(body, 14, n);
            }
        }
        if let Some((at, states, tail)) = cols {
            let bytes = build_colinfo_bytes(&states, tail)?;
            let mut list = Vec::new();
            let mut p = 0;
            while p < bytes.len() {
                let (_, id, r) = next_rec(&bytes, &mut p)?;
                list.push(TopItem::Record { id, body: bytes[r].to_vec() });
            }
            out.splice(at..at, list);
        }
        Ok(out)
    }

    /// Ranges of a shared feature: count at 19, list at 27.
    fn feature_refs(&self, body: &mut Vec<u8>) -> Result<bool> {
        let n = usize::from(u16le(body, 19)?);
        ensure!(body.len() >= 27 + n * 8, "工作表附加功能记录截断");
        let rest = body.split_off(27 + n * 8);
        let list = body.split_off(27);
        for r in list.chunks_exact(8) {
            let mut r = r.to_vec();
            if self.range(&mut r, 4)? {
                body.extend_from_slice(&r);
            }
        }
        let kept = (body.len() - 27) / 8;
        write_u16le(body, 19, kept as u16);
        body.extend_from_slice(&rest);
        Ok(kept > 0)
    }
}

#[cfg(test)]
mod h18_tests {
    use super::*;

    fn emit_rec(out: &mut Vec<u8>, id: u16, body: &[u8]) {
        out.extend_from_slice(&id.to_le_bytes());
        out.extend_from_slice(&(body.len() as u16).to_le_bytes());
        out.extend_from_slice(body);
    }

    fn ref8u(r1: u16, r2: u16, c1: u16, c2: u16) -> [u8; 8] {
        let mut b = [0u8; 8];
        b[0..2].copy_from_slice(&r1.to_le_bytes());
        b[2..4].copy_from_slice(&r2.to_le_bytes());
        b[4..6].copy_from_slice(&c1.to_le_bytes());
        b[6..8].copy_from_slice(&c2.to_le_bytes());
        b
    }

    #[test]
    fn h18_column_shift_splits_continued_condfmt_and_condfmt12_on_ref8u_boundaries() {
        let mut bof_g = [0u8; 16];
        bof_g[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
        bof_g[2..4].copy_from_slice(&0x0005u16.to_le_bytes());
        let mut bof_s = [0u8; 16];
        bof_s[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
        bof_s[2..4].copy_from_slice(&0x0010u16.to_le_bytes());

        let mut stream = Vec::new();
        emit_rec(&mut stream, BOF, &bof_g);
        let bs_patch = stream.len() + 4;
        let mut bs = vec![0u8; 8];
        bs[6] = 6;
        bs.extend_from_slice(b"Sheet1");
        emit_rec(&mut stream, BOUNDSHEET, &bs);
        emit_rec(&mut stream, EOF, &[]);

        let sheet_start = stream.len();
        stream[bs_patch..bs_patch + 4].copy_from_slice(&(sheet_start as u32).to_le_bytes());
        emit_rec(&mut stream, BOF, &bof_s);
        let mut dim = [0u8; 14];
        dim[4..8].copy_from_slice(&1030u32.to_le_bytes());
        dim[10..12].copy_from_slice(&5u16.to_le_bytes());
        emit_rec(&mut stream, DIMENSIONS, &dim);

        // 1,030 Ref8U entries -> CONDFMT body = 14 + 1030*8 = 8254 (> 8224), CONDFMT12 body = 26 + 1030*8 = 8266.
        let count: u16 = 1030;
        let mut condfmt = Vec::with_capacity(14 + usize::from(count) * 8);
        condfmt.extend_from_slice(&1u16.to_le_bytes()); // ccf = 1
        condfmt.extend_from_slice(&((1u16 << 1) | 1).to_le_bytes()); // nid = 1
        condfmt.extend_from_slice(&ref8u(0, count - 1, 1, 1)); // bbox
        condfmt.extend_from_slice(&count.to_le_bytes());
        for r in 0..count {
            condfmt.extend_from_slice(&ref8u(r, r, 1, 1));
        }
        emit_rec(&mut stream, CONDFMT, &condfmt[..8222]);
        emit_rec(&mut stream, CONTINUE, &condfmt[8222..]);

        // Matching CF rule: cellIs > 10 (no optional dxfn blocks -> f1 starts at offset 12)
        let mut cf_body = Vec::new();
        cf_body.push(1); // ct = cellIs
        cf_body.push(5); // cp = greaterThan
        cf_body.extend_from_slice(&3u16.to_le_bytes()); // cbf1 = 3
        cf_body.extend_from_slice(&0u16.to_le_bytes()); // cbf2 = 0
        cf_body.extend_from_slice(&0x803F_FFFFu32.to_le_bytes()); // dxfn flags1 (no blocks)
        cf_body.extend_from_slice(&0x8002u16.to_le_bytes()); // dxfn flags2
        cf_body.extend_from_slice(&[0x1E, 10, 0]); // PtgInt(10)
        emit_rec(&mut stream, CF, &cf_body);

        // CONDFMT12 with ccf = 0 and 1,030 Ref8U entries
        let mut condfmt12 = Vec::with_capacity(26 + usize::from(count) * 8);
        condfmt12.extend_from_slice(&CONDFMT12.to_le_bytes());
        condfmt12.extend_from_slice(&1u16.to_le_bytes());
        condfmt12.extend_from_slice(&ref8u(0, count - 1, 1, 1));
        condfmt12.extend_from_slice(&0u16.to_le_bytes()); // ccf = 0
        condfmt12.extend_from_slice(&((2u16 << 1) | 1).to_le_bytes()); // nid = 2
        condfmt12.extend_from_slice(&ref8u(0, count - 1, 1, 1));
        condfmt12.extend_from_slice(&count.to_le_bytes());
        for r in 0..count {
            condfmt12.extend_from_slice(&ref8u(r, r, 1, 1));
        }
        emit_rec(&mut stream, CONDFMT12, &condfmt12[..8218]);
        emit_rec(&mut stream, CONTINUE, &condfmt12[8218..]);
        emit_rec(&mut stream, EOF, &[]);

        // Insert 1 column at col 0: every range shifts from col 1 -> col 2.
        let shifted = apply(
            &stream,
            "Sheet1",
            ColShift {
                at: 0,
                count: 1,
                delete: false,
                pin: false,
            },
        )
        .expect("column shift with continued CONDFMT/CONDFMT12 must succeed");

        let layout = WorkbookLayout::parse(&shifted).unwrap();
        let ws_range = layout.substreams[0].range.clone();
        let ws = &shifted[ws_range];

        let mut p = 0usize;
        let mut cf_lens = Vec::new();
        let mut cf12_lens = Vec::new();
        let mut last_tag = 0u16;
        while p < ws.len() {
            let (_, id, br) = next_rec(ws, &mut p).unwrap();
            assert!(br.len() <= MAX_BIFF_BODY);
            match id {
                CONDFMT => {
                    cf_lens.push(br.len());
                    last_tag = CONDFMT;
                }
                CONDFMT12 => {
                    cf12_lens.push(br.len());
                    last_tag = CONDFMT12;
                }
                CONTINUE => {
                    if last_tag == CONDFMT {
                        cf_lens.push(br.len());
                    } else if last_tag == CONDFMT12 {
                        cf12_lens.push(br.len());
                    }
                }
                _ => last_tag = id,
            }
        }
        // CONDFMT header = 14 -> first = 8222 (1026 Ref8U), CONTINUE = 32 (4 Ref8U)
        assert_eq!(cf_lens, vec![8222, 32], "CONDFMT must split on 8-byte Ref8U boundary");
        assert_eq!((cf_lens[0] - 14) % 8, 0);
        assert_eq!(cf_lens[1] % 8, 0);
        // CONDFMT12 header = 26 -> first = 8218 (1024 Ref8U), CONTINUE = 48 (6 Ref8U)
        assert_eq!(cf12_lens, vec![8218, 48], "CONDFMT12 must split on 8-byte Ref8U boundary");
        assert_eq!((cf12_lens[0] - 26) % 8, 0);
        assert_eq!(cf12_lens[1] % 8, 0);

        // Verify xls_cf::decode_sheet_cf reassembles the shifted continued CONDFMT cleanly!
        let mut ctx = crate::xls_formula::DecodeContext::default();
        ctx.sheets = vec!["Sheet1".into()];
        let (decoded, _all_modeled) = crate::xls_cf::decode_sheet_cf(
            ws,
            &crate::xls_style::DEFAULT_PALETTE,
            &[],
            &ctx,
        );
        assert_eq!(decoded.blocks.len(), 1);
        assert_eq!(decoded.blocks[0].ranges.len(), 1030);
        assert_eq!(decoded.blocks[0].ranges[0], (0, 2, 0, 2));
        assert_eq!(decoded.blocks[0].ranges[1029], (1029, 2, 1029, 2));
    }
}

#[cfg(test)]
mod m3x_e_escher {
    use super::*;

    fn moved(mode: u16, axis_row: bool, at: u32, last: u16, off: u16) -> (u16, u16, u16) {
        let globals = GlobalsContext {
            bound_sheets: vec![],
            ws_to_bof: vec![],
            ws_to_stream: vec![],
            bof_sheet_names: vec![],
            supbooks: vec![],
            extern_sheets: vec![],
            names: vec![],
            self_supbook_idx: None,
        };
        // Escher OfficeArtClientAnchorSheet fragment. B3 to the top left corner of E7.
        let mut bytes = vec![0u8; 26];
        write_u16le(&mut bytes, 2, 0xf010);
        bytes[4..8].copy_from_slice(&18u32.to_le_bytes());
        let start = if axis_row { 6 } else { 2 };
        let a = &mut bytes[8..];
        for (pos, x) in [(0, mode), (2, 1), (6, 2), (10, 4), (14, 6), (start + 8, last), (start + 10, off)]
        {
            write_u16le(a, pos, x);
        }
        let mut items = [TopItem::Record { id: MSODRAWING, body: bytes }];
        if axis_row {
            patch_sheet_msodrawings_seq(
                &mut items,
                &[RowShift { at, count: 1, delete: false, pin_bottom_on_delete: false }],
            )
            .unwrap();
        } else {
            Target {
                globals: &globals,
                bof: 0,
                name: "Data",
                shift: ColShift { at, count: 1, delete: false, pin: false },
            }
            .drawings(&mut items)
            .unwrap();
        }
        let TopItem::Record { body, .. } = &items[0] else { panic!() };
        let a = &body[8..];
        assert_eq!(u16le(a, 0).unwrap(), mode);
        (u16le(a, start).unwrap(), u16le(a, start + 8).unwrap(), u16le(a, start + 10).unwrap())
    }
    #[test]
    fn m3x303_escher_resize_bottom_and_right_are_open_at_zero_offset() {
        for rows in [true, false] {
            let (first, edge) = if rows { (2, 6u16) } else { (1, 4) };
            for (last, off, after) in [(edge - 1, 62, edge - 1), (edge, 1, edge + 1), (edge, 0, edge)] {
                assert_eq!(
                    moved(0, rows, edge.into(), last, off),
                    (first, after, off),
                    "rows={rows}, off={off}"
                );
            }
        }
    }
    #[test]
    fn m3x304_escher_move_only_keeps_span_on_inner_insertions_on_either_axis() {
        for rows in [true, false] {
            let (first, last) = if rows { (2, 6) } else { (1, 4) };
            for (bits, after) in [(0u16, last + 1), (3, last), (1, last), (2, last)] {
                assert_eq!(moved(bits, rows, 3, last, 0), (first, after, 0), "rows={rows}, flag={bits}");
                let delta = if bits == 3 { 0 } else { 1 };
                assert_eq!(moved(bits, rows, 0, last, 0), (first + delta, last + delta, 0));
            }
        }
    }
}
