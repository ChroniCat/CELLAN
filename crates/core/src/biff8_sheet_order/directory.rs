//! Only change references carried by the workbook directory. BIFF cell and
//! chart formulas already point into EXTERNSHEET and retain their token bytes.
use super::*;

type Edit = (Range<usize>, Vec<u8>);

impl SheetOrder {
    /// Convert the old directory to the dense order of surviving original tabs.
    /// Added sheets and final visual order are applied in the following stages.
    pub fn prepare(
        &self,
        mut data: Vec<u8>,
        mut layout: WorkbookLayout,
        mut base: Workbook,
        wb: &Workbook,
    ) -> Result<(Vec<u8>, WorkbookLayout, Workbook)> {
        ensure!(
            layout
                .bof_sheet_names
                .iter()
                .eq(base.sheets.iter().map(|s| &s.name))
                && layout.substreams.iter().all(|s| s.dt == 0),
            "原工作表目录包含无法核验的工作表"
        );
        let mut dense = vec![None; self.source.len()];
        let mut names = HashMap::new();
        let mut removed = Vec::new();
        let mut n = 0;
        for (i, target) in self.source.iter().enumerate() {
            let old = &base.sheets[i];
            if let Some(target) = *target {
                dense[i] = Some(n);
                n += 1;
                let new = &wb.sheets[target].name;
                if *new != old.name {
                    ensure!(
                        new.trim() == new && new.encode_utf16().count() <= 31,
                        "工作表名称不符合 .xls 限制"
                    );
                    names.insert(old.name.to_lowercase(), Some(new.clone()));
                }
            } else {
                ensure!(
                    old.protection.is_none() && old.protected_ranges.is_empty(),
                    "不能在原包中删除受保护的工作表"
                );
                names.insert(old.name.to_lowercase(), None);
                removed.push(i);
            }
        }
        let moving = !self.slots.iter().copied().eq(0..self.slots.len());
        if (moving || !removed.is_empty()) && layout.externsheet_range.is_some() {
            self.reset_span_cache(&mut data, &layout, wb)?;
        }
        let legacy = data.starts_with(crate::xls_write::TPL_PREFIX)
            && layout.substreams.iter().all(|sub| sub.index.is_none());
        if names.is_empty() && !(moving && legacy && self.original > 1) {
            return Ok((data, layout, base));
        }
        for (i, sh) in base.sheets.iter().enumerate() {
            // Reordering alone leaves every link target valid.
            if names.is_empty() {
                break;
            }
            if dense[i].is_none() {
                continue;
            }
            for link in sh.hyperlinks.values().filter(|v| !v.external) {
                if let Some((target, _)) = link.location.rsplit_once('!') {
                    let target = target
                        .trim_start_matches('#')
                        .trim_matches('\'')
                        .replace("''", "'")
                        .to_lowercase();
                    ensure!(
                        !names.contains_key(&target),
                        "内部超链接指向改名或删除的工作表，请另存为 .xlsx"
                    );
                }
            }
        }
        if !removed.is_empty()
            && let Some(clean) = scrub_removed(&data, &layout, &base, &removed)?
        {
            data = clean;
            layout = WorkbookLayout::parse(&data)?;
            layout.ensure_relocatable()?;
        }
        let fallback = dense
            .iter()
            .zip(&base.sheets)
            .find_map(|(&slot, sh)| slot.filter(|_| !sh.is_hidden()))
            .context("请至少保留一张可见的原工作表")?;
        let remap = |old: u16| -> Result<u16> {
            dense
                .get(usize::from(old))
                .copied()
                .flatten()
                .context("跨表引用或局部名称指向待删除的工作表，请另存为 .xlsx")
                .and_then(|n| Ok(u16::try_from(n)?))
        };
        let mut edits = Vec::new();
        let mut books = Vec::new();
        let mut p = 0;
        let mut ordinal = 0;
        let mut activate = false;
        while p < layout.globals_eof_pos {
            let start = p;
            let (tag, r) = record(&data, &mut p)?;
            let b = &data[r.clone()];
            match tag {
                0x85 => {
                    if let Some(target) = self.source[ordinal] {
                        let name = &wb.sheets[target].name;
                        if *name != base.sheets[ordinal].name {
                            let mut raw = vec![name.encode_utf16().count() as u8, 1];
                            raw.extend(name.encode_utf16().flat_map(u16::to_le_bytes));
                            edits.push((
                                start + 2..r.start,
                                u16::try_from(6 + raw.len())?.to_le_bytes().to_vec(),
                            ));
                            edits.push((r.start + 6..r.end, raw));
                        }
                    } else {
                        let index = layout.sheet_by_name[&base.sheets[ordinal].name];
                        edits.push((start..p, vec![]));
                        edits.push((layout.substreams[index].range.clone(), vec![]));
                    }
                    ordinal += 1;
                }
                0x51 => dconref(b, start..p, &names, &mut edits)?,
                0x13d if !removed.is_empty() || (moving && legacy && b.len() == 2) => {
                    let mut ids = Vec::new();
                    ensure!(
                        b.len() == 2 * dense.len() || (legacy && b == [1, 0]),
                        "原表工作表标识数量不一致"
                    );
                    for (i, slot) in dense.iter().enumerate() {
                        if slot.is_some() {
                            let id = if b.len() == 2 {
                                u16::try_from(i + 1)?
                            } else {
                                word(b, i * 2)?
                            };
                            ids.extend_from_slice(&id.to_le_bytes());
                        }
                    }
                    replace_record(tag, start..p, &ids, &mut edits)?;
                }
                _ if removed.is_empty() => (),
                0x1ae => {
                    let own = b.len() == 4 && word(b, 2)? == 0x0401;
                    books.push(own);
                    if own {
                        patch_word(&mut edits, r.start, u16::try_from(self.original)?);
                    }
                }
                0x17 => {
                    let count = usize::from(word(b, 0)?);
                    ensure!(
                        b.len() == 2 + 6 * count,
                        "跨表引用跨越多个记录，不能安全删除工作表"
                    );
                    for (i, xti) in b[2..].chunks_exact(6).enumerate() {
                        if *books
                            .get(usize::from(word(xti, 0)?))
                            .context("跨表引用的来源无效")?
                        {
                            for off in [2, 4] {
                                let old = word(xti, off)?;
                                if old < 0xfffe {
                                    patch_word(&mut edits, r.start + 2 + i * 6 + off, remap(old)?);
                                }
                            }
                        }
                    }
                }
                0x18 => {
                    let local = word(b, 8)?;
                    if local != 0 {
                        patch_word(&mut edits, r.start + 8, remap(local - 1)? + 1);
                    }
                }
                0x3d => {
                    for off in [10, 12] {
                        let old = word(b, off)?;
                        let mapped = dense.get(usize::from(old)).context("活动工作表序号越界")?;
                        if mapped.is_none() && off == 10 {
                            activate = true;
                        }
                        patch_word(
                            &mut edits,
                            r.start + off,
                            u16::try_from(mapped.unwrap_or(fallback))?,
                        );
                    }
                    ensure!(
                        word(b, 14)? <= 1,
                        "组合选择的工作表不能安全删除，请先取消组合"
                    );
                }
                _ => (),
            }
        }
        if activate {
            let old = dense
                .iter()
                .position(|&n| n == Some(fallback))
                .context("无法确定活动表")?;
            let sub = &layout.substreams[layout.sheet_by_name[&base.sheets[old].name]];
            let mut pos = sub.range.start;
            let mut depth = 0;
            while pos < sub.range.end {
                let (tag, r) = record(&data, &mut pos)?;
                match tag {
                    0x0809 => depth += 1,
                    0x0a => depth -= 1,
                    0x23e if depth == 1 => {
                        patch_word(&mut edits, r.start, word(&data[r], 0)? | 0x0600);
                        break;
                    }
                    _ => (),
                }
            }
        }
        for &i in removed.iter().rev() {
            ensure!(
                crate::sheet_ops::delete_sheet(&mut base, i),
                "无法删除指定工作表"
            );
        }
        // Break rename cycles without ever guessing by cell contents or position.
        let mut pending = Vec::new();
        let mut next = 0;
        for (i, &target) in self.slots[..self.original].iter().enumerate() {
            let name = &wb.sheets[target].name;
            if base.sheets[i].name == *name {
                continue;
            }
            if crate::sheet_ops::valid_name(&base, Some(i), name) {
                ensure!(
                    crate::sheet_ops::rename_sheet(&mut base, i, name),
                    "工作表名称「{name}」无效"
                );
                continue;
            }
            let placeholder = loop {
                next += 1;
                let candidate = format!("_CELLAN_TAB_{next}");
                if crate::sheet_ops::valid_name(&base, None, &candidate)
                    && crate::sheet_ops::valid_name(wb, None, &candidate)
                {
                    break candidate;
                }
            };
            ensure!(
                crate::sheet_ops::rename_sheet(&mut base, i, &placeholder),
                "无法核验工作表改名"
            );
            pending.push((i, name));
        }
        for (i, name) in pending {
            ensure!(
                crate::sheet_ops::rename_sheet(&mut base, i, name),
                "工作表名称「{name}」无效"
            );
        }
        let (out, layout) = crate::biff8_added_sheets::splice_checked(&data, &layout, edits)?;
        ensure!(
            layout
                .bof_sheet_names
                .iter()
                .eq(base.sheets.iter().map(|s| &s.name)),
            "工作表目录写回不一致"
        );
        Ok((out, layout, base))
    }

    // A 3-D formula's token bytes may remain identical while the set of
    // intervening tabs changes. Do not advertise a current formula cache.
    fn reset_span_cache(
        &self,
        data: &mut [u8],
        layout: &WorkbookLayout,
        wb: &Workbook,
    ) -> Result<()> {
        let mut books = Vec::new();
        let mut p = 0;
        while p < layout.globals_eof_pos {
            let (id, r) = record(data, &mut p)?;
            let b = &data[r];
            match id {
                0x1ae => books.push(b.len() == 4 && word(b, 2)? == 0x0401),
                0x17 => {
                    let count = usize::from(word(b, 0)?);
                    ensure!(
                        b.len() == 2 + 6 * count,
                        "跨表引用跨越多个记录，不能安全更改表序"
                    );
                    for xti in b[2..].chunks_exact(6) {
                        let first = usize::from(word(xti, 2)?);
                        let last = usize::from(word(xti, 4)?);
                        if first == last
                            || first >= 0xfffe
                            || last >= 0xfffe
                            || !*books
                                .get(usize::from(word(xti, 0)?))
                                .context("跨表引用的来源无效")?
                        {
                            continue;
                        }
                        let range = self
                            .source
                            .get(first.min(last)..=first.max(last))
                            .context("跨表引用越界")?;
                        if range
                            .windows(2)
                            .all(|w| w[0].is_some_and(|i| w[1] == Some(i + 1)))
                        {
                            continue;
                        }
                        let field = layout
                            .recalc_field
                            .clone()
                            .context("跨表汇总范围改变，缺少自动重算记录")?;
                        ensure!(!wb.calc_manual, "手动计算模式下不能改变跨表汇总范围");
                        for sub in &layout.substreams {
                            worksheet_records(data, sub.range.start, |tag, body| {
                                ensure!(
                                    tag != 0x0d || word(&data[body], 0)? == 1,
                                    "手动计算模式下不能改变跨表汇总范围"
                                );
                                Ok(())
                            })?;
                        }
                        data[field].fill(0);
                        return Ok(());
                    }
                }
                _ => (),
            }
        }
        Ok(())
    }
}

fn patch_word(edits: &mut Vec<Edit>, at: usize, n: u16) {
    edits.push((at..at + 2, n.to_le_bytes().to_vec()));
}

fn replace_record(tag: u16, span: Range<usize>, body: &[u8], edits: &mut Vec<Edit>) -> Result<()> {
    ensure!(body.len() <= 8224, "工作表引用超出 BIFF8 记录长度");
    let mut buf = tag.to_le_bytes().to_vec();
    buf.extend_from_slice(&u16::try_from(body.len())?.to_le_bytes());
    buf.extend_from_slice(body);
    edits.push((span, buf));
    Ok(())
}

fn dconref(
    body: &[u8],
    span: Range<usize>,
    names: &HashMap<String, Option<String>>,
    edits: &mut Vec<Edit>,
) -> Result<()> {
    let count = usize::from(word(body, 6)?);
    let flags = *body.get(8).context("透视数据来源名称截断")?;
    let wide = flags & 1 != 0;
    let end = 9 + count * if wide { 2 } else { 1 };
    let raw = body.get(9..end).context("透视数据来源名称截断")?;
    let text = if wide {
        let chars = raw
            .chunks_exact(2)
            .map(|v| u16::from_le_bytes([v[0], v[1]]))
            .collect::<Vec<_>>();
        String::from_utf16(&chars)?
    } else {
        raw.iter().copied().map(char::from).collect()
    };
    if let Some(sheet) = text.strip_prefix('\u{2}')
        && let Some(new) = names.get(&sheet.to_lowercase())
    {
        let name = new
            .as_ref()
            .context("待删除工作表仍是原有数据透视表的数据源")?;
        let mut b = body[..6].to_vec();
        b.extend_from_slice(&u16::try_from(name.encode_utf16().count() + 1)?.to_le_bytes());
        b.push(flags | 1);
        b.extend_from_slice(&[2, 0]);
        b.extend(name.encode_utf16().flat_map(u16::to_le_bytes));
        b.extend_from_slice(&body[end..]);
        replace_record(0x51, span, &b, edits)?;
    }
    Ok(())
}

// Delete text through the existing SST accounting path first. It scrubs orphan
// strings and refuses to discard a slot when unknown consumers may share it.
fn scrub_removed(
    data: &[u8],
    layout: &WorkbookLayout,
    base: &Workbook,
    removed: &[usize],
) -> Result<Option<Vec<u8>>> {
    let mut rewrites = vec![SheetRewrite::Unchanged; layout.substreams.len()];
    let mut sst = None;
    for &ordinal in removed {
        let index = layout.sheet_by_name[&base.sheets[ordinal].name];
        let sub = &layout.substreams[index];
        let mut pos = sub.range.start;
        let mut patch = WorksheetPatch::default();
        while pos < sub.range.end {
            let start = pos;
            let (tag, r) = record(data, &mut pos)?;
            match tag {
                0x809 if start == sub.range.start => (),
                0x809 | 0x5d | 0xec | 0x1c | 0xb0 | 0x878 | 0x887 | 0x872 | 0x867 => {
                    bail!("待删除工作表含绘图、表格或透视对象，无法安全清除关联记录")
                }
                0xfd => {
                    let b = &data[r];
                    let cell = (u32::from(word(b, 0)?), u32::from(word(b, 2)?));
                    patch.cells.insert(
                        cell,
                        CellPatch {
                            value: CellValuePatch::Constant(Value::Empty),
                            ixfe: None,
                        },
                    );
                }
                _ => (),
            }
        }
        if !patch.cells.is_empty() {
            if sst.is_none() {
                sst = Some(SstAppender::from_stream(data, layout)?);
            }
            let strings = sst.as_mut().context("缺少共享字符串表")?;
            let rewritten =
                rewrite_worksheet_patch(&data[sub.range.clone()], &patch, None, &mut |s| {
                    strings.intern(s)
                })?;
            ensure!(
                rewritten.sst_ref_delta == -(patch.cells.len() as i64),
                "删除工作表后共享字符串计数异常"
            );
            strings.adjust_total_refs(rewritten.sst_ref_delta);
            rewrites[index] = SheetRewrite::Replaced(rewritten.bytes);
        }
    }
    sst.as_ref()
        .map(|sst| layout.relocate(data, sst, &rewrites, RelocOptions::default()))
        .transpose()
}
