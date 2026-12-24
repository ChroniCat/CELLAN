//! A newly inserted worksheet is serialized at the physical end of Workbook.
//! BIFF references use tab order (BoundSheet8 order), not substream offsets.
//! Reorder the directory only after all new substreams have been constructed.

use super::*;

#[path = "biff8_sheet_order/directory.rs"]
mod directory;

pub(super) struct SheetOrder {
    // Physical serialization order -> requested tab order.
    pub slots: Vec<usize>,
    pub original: usize,
    // Source BoundSheet ordinal -> requested tab, or None after deletion.
    source: Vec<Option<usize>>,
    renamed: HashMap<usize, (String, String)>,
}

impl SheetOrder {
    pub fn changed(wb: &Workbook, layout: &WorkbookLayout) -> bool {
        let bound = wb.sheets.iter().any(|s| s.biff8_origin.is_some());
        wb.sheets.len() != layout.sheet_by_name.len()
            || wb.sheets.iter().enumerate().any(|(i, s)| {
                (bound && s.biff8_origin.is_none())
                    || s.biff8_origin.is_some_and(|(_, old)| old != i)
            })
            || !layout
                .bof_sheet_names
                .iter()
                .eq(wb.sheets.iter().map(|s| &s.name))
    }

    pub fn plan(wb: &Workbook, base: &Workbook) -> Result<Self> {
        let mut source = vec![None; base.sheets.len()];
        let mut added = Vec::new();
        let mut seen = HashSet::new();
        let mut renamed = HashMap::new();
        let mut identities = HashSet::new();
        let bound = wb.sheets.iter().any(|s| s.biff8_origin.is_some());
        let mut legacy = base.sheets.iter().enumerate().peekable();
        for (i, sheet) in wb.sheets.iter().enumerate() {
            ensure!(seen.insert(sheet.name.to_lowercase()), "工作表重名");
            ensure!(identities.insert(sheet.identity), "工作表身份重复");
            let old = if bound {
                if let Some((digest, slot)) = sheet.biff8_origin {
                    ensure!(
                        Some(digest) == wb.biff8_source,
                        "工作表来源版本不匹配，请重新打开 .xls"
                    );
                    Some(slot)
                } else {
                    None
                }
            } else {
                // Synthetic/older snapshots without origin tickets keep the former
                // append-only contract. Never infer a rename, move or deletion.
                legacy
                    .next_if(|(_, s)| s.name == sheet.name)
                    .map(|(n, _)| n)
            };
            if let Some(old) = old {
                let slot = source.get_mut(old).context("原工作表序号无效")?;
                ensure!(slot.replace(i).is_none(), "原工作表身份重复");
                if base.sheets[old].name != sheet.name {
                    renamed.insert(old, (base.sheets[old].name.clone(), sheet.name.clone()));
                }
            } else {
                added.push(i);
            }
        }
        ensure!(
            bound || legacy.next().is_none(),
            "无法核验原工作表身份，请重新打开 .xls"
        );
        ensure!(
            wb.sheets.iter().any(|s| !s.is_hidden()),
            "请至少保留一张可见工作表"
        );
        let mut slots: Vec<_> = source.iter().copied().flatten().collect();
        let original = slots.len();
        ensure!(original > 0, "无法同时移除全部原工作表");
        if base.has_vba || wb.has_vba {
            ensure!(
                base.sheets.len() == wb.sheets.len()
                    && source
                        .iter()
                        .enumerate()
                        .all(|(i, &target)| target == Some(i)
                            && base.sheets[i].name == wb.sheets[i].name),
                "带有 VBA 的 .xls 不能安全变更工作表目录"
            );
        }
        slots.extend(added);
        Ok(Self {
            slots,
            original,
            source,
            renamed,
        })
    }

    pub fn physical_copy(&self, wb: &Workbook) -> Result<Workbook> {
        let mut copy = wb.clone();
        let to_disk = self.inverse();
        let map_local = |local: Option<usize>| -> Result<Option<usize>> {
            local
                .map(|i| to_disk.get(i).copied().context("定义名称引用无效工作表"))
                .transpose()
        };
        for (_, local, _) in &mut copy.names {
            *local = map_local(*local)?;
        }
        copy.hidden_names = wb
            .hidden_names
            .iter()
            .map(|(name, local)| Ok((name.clone(), map_local(*local)?)))
            .collect::<Result<_>>()?;
        let mut sheets: Vec<_> = copy.sheets.into_iter().map(Some).collect();
        copy.sheets = self
            .slots
            .iter()
            .map(|&s| sheets[s].take().unwrap())
            .collect();
        for p in &mut copy.pivots {
            p.target_sheet = *to_disk
                .get(p.target_sheet)
                .context("透视表目标工作表不存在")?;
        }
        // The row journal uses ordinals. Check the independent named log
        // before translating them: an insert/move may have followed the shift.
        if !copy.biff8_row_ops.is_empty() {
            ensure!(
                wb.biff8_row_ops
                    .iter()
                    .all(|op| op.is_valid_for_sheets(wb.sheets.len())),
                "整行、整列操作的工作表序号无效"
            );
            let shifts = crate::model::biff8_row_ops_to_pivot_shifts(&wb.sheets, &wb.biff8_row_ops);
            let columns = wb.biff8_row_ops.iter().any(|op| op.is_column());
            ensure!(
                shifts
                    .iter()
                    .eq(wb.pivot_shifts.iter().filter(|s| columns || s.1 == 0)),
                "整行、整列操作后的工作表位置发生变化，无法核验操作目标，请另存为 .xlsx"
            );
            copy.biff8_row_ops.retain_mut(|op| {
                let sheet_idx = op.sheet_index_mut();
                *sheet_idx = to_disk[*sheet_idx];
                *sheet_idx < self.original
            });
        }
        let new_names: HashSet<_> = copy.sheets[self.original..]
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        copy.pivot_shifts
            .retain(|(name, ..)| !new_names.contains(name.as_str()));
        Ok(copy)
    }

    fn inverse(&self) -> Vec<usize> {
        let mut out = vec![0; self.slots.len()];
        for (slot, &target) in self.slots.iter().enumerate() {
            out[target] = slot;
        }
        out
    }

    pub fn sync_paper<F: Read + Seek + Write>(
        &self,
        cf: &mut cfb::CompoundFile<F>,
        xf_count: usize,
    ) -> Result<()> {
        if !cf.is_stream("/ETExtData")
            || (self.renamed.is_empty()
                && self.source.len() == self.slots.len()
                && self
                    .source
                    .iter()
                    .copied()
                    .eq((0..self.slots.len()).map(Some)))
        {
            return Ok(());
        }
        let mut stream = cf.open_stream("/ETExtData")?;
        let data = crate::biff8_cfb::read_bounded_stream(
            &mut stream,
            crate::biff8_cfb::MAX_ETEXTDATA_BYTES,
            "ETExtData",
        )?;
        // A surplus XF table can travel with an unchanged worksheet directory. Rebuilding
        // this private stream for a sheet change still requires synchronized style tables.
        let info = crate::biff8_cfb::validate_wps_etextdata(
            &data, Some(xf_count), Some(self.source.len()),
        ).context("无法在保留 WPS 扩展样式的同时修改工作表目录，请另存为 .xlsx")?;
        let mut out = Vec::new();
        let mut p = 0;
        let mut papers = vec![Vec::new(); self.slots.len()];
        while p < data.len() {
            let start = p;
            let (tag, r) = record(&data, &mut p)?;
            match tag {
                0xff7 => {
                    let i = usize::from(word(&data[r], 0)?);
                    if let Some(target) = self.source[i] {
                        papers[target] = data[start..p].to_vec();
                    }
                    if i + 1 == info.sheet_count {
                        let default = papers[self.slots[0]].clone();
                        for (n, paper) in papers.iter_mut().enumerate() {
                            if paper.is_empty() {
                                paper.clone_from(&default);
                            }
                            paper[4..6].copy_from_slice(&u16::try_from(n)?.to_le_bytes());
                            out.extend_from_slice(paper);
                        }
                    }
                }
                0xff6 => {
                    // WPS 12 places an opaque prefix before the sheet index.
                    let b = &data[r];
                    let i = usize::from(word(b, 2)?);
                    if let Some(target) = self.source[i] {
                        let mut entry = data[start..p].to_vec();
                        entry[6..8].copy_from_slice(&u16::try_from(target)?.to_le_bytes());
                        if let Some((old, new)) = self.renamed.get(&i) {
                            let text = &b[7..b.len() - 6];
                            let same = if b[6] == 1 {
                                text.iter()
                                    .copied()
                                    .eq(old.encode_utf16().flat_map(u16::to_le_bytes))
                            } else {
                                text.iter().map(|&v| u16::from(v)).eq(old.encode_utf16())
                            };
                            if same {
                                entry.truncate(8);
                                entry.extend_from_slice(
                                    &u16::try_from(new.encode_utf16().count())?.to_le_bytes(),
                                );
                                entry.push(1);
                                entry.extend(new.encode_utf16().flat_map(u16::to_le_bytes));
                                entry.extend_from_slice(&[0; 6]);
                                let size = u16::try_from(entry.len() - 4)?;
                                entry[2..4].copy_from_slice(&size.to_le_bytes());
                            }
                        }
                        out.extend_from_slice(&entry);
                    }
                }
                _ => out.extend_from_slice(&data[start..p]),
            }
        }
        crate::biff8_cfb::validate_wps_etextdata(&out, None, Some(self.slots.len()))?;
        if out == data {
            return Ok(());
        }
        drop(stream);
        // A removed or shortened tab name must not survive in an orphaned
        // mini-sector. Use the same wipe-before-resize path as /Workbook.
        replace_workbook_stream_in_cf(cf, "/ETExtData", &out)
    }

    pub fn remap(&self, data: &mut [u8]) -> Result<()> {
        if self.slots.iter().copied().eq(0..self.slots.len()) {
            return Ok(());
        }
        let mut bounds = Vec::new();
        let mut books = Vec::new();
        let map = |n: u16| -> Result<u16> {
            let slot = *self
                .slots
                .get(usize::from(n))
                .context("原文件含越界工作表引用")?;
            Ok(u16::try_from(slot)?)
        };
        let mut pos = 0;
        loop {
            let start = pos;
            let (id, r) = record(data, &mut pos)?;
            let b = &mut data[r];
            match id {
                0x0a => break,
                0x85 => {
                    ensure!(b.get(5) == Some(&0), "含非普通工作表的 .xls 不支持中间插表");
                    bounds.push(start..pos);
                }
                0x01ae => books.push(b.len() == 4 && word(b, 2)? == 0x0401),
                0x17 => {
                    let count = usize::from(word(b, 0)?);
                    ensure!(
                        b.len() == 2 + 6 * count,
                        "此 .xls 的跨表引用跨越多个记录，无法安全插表"
                    );
                    for xti in b[2..].chunks_exact_mut(6) {
                        let sup = usize::from(word(xti, 0)?);
                        if *books.get(sup).context("跨表引用的工作簿不存在")? {
                            let old_first = word(xti, 2)?;
                            let old_last = word(xti, 4)?;
                            let mut new_first = if old_first < 0xfffe {
                                Some(map(old_first)?)
                            } else {
                                None
                            };
                            let mut new_last = if old_last < 0xfffe {
                                Some(map(old_last)?)
                            } else {
                                None
                            };
                            // MS-XLS §2.5.273 requires iTabFirst <= iTabLast for valid 3-D spans,
                            // matching in-memory `three_d_indices` and `xls_formula::ixti_span`.
                            if let (Some(f), Some(l)) = (new_first, new_last)
                                && f > l
                            {
                                new_first = Some(l);
                                new_last = Some(f);
                            }
                            if let Some(f) = new_first {
                                xti[2..4].copy_from_slice(&f.to_le_bytes());
                            }
                            if let Some(l) = new_last {
                                xti[4..6].copy_from_slice(&l.to_le_bytes());
                            }
                        }
                    }
                }
                0x18 => {
                    let itab = word(b, 8)?;
                    if itab != 0 {
                        b[8..10].copy_from_slice(&(map(itab - 1)? + 1).to_le_bytes());
                    }
                }
                0x3d => {
                    for off in [10, 12] {
                        let tab = map(word(b, off)?)?;
                        b[off..off + 2].copy_from_slice(&tab.to_le_bytes());
                    }
                }
                0x013d => {
                    ensure!(b.len() == self.slots.len() * 2, "工作表标识数量不一致");
                    let old = b.to_vec();
                    for (slot, &t) in self.slots.iter().enumerate() {
                        b[t * 2..t * 2 + 2].copy_from_slice(&old[slot * 2..slot * 2 + 2]);
                    }
                }
                _ => (),
            }
        }
        ensure!(
            bounds.len() == self.slots.len() && bounds.windows(2).all(|p| p[0].end == p[1].start),
            "工作表目录顺序异常"
        );
        let mut directory = Vec::new();
        for slot in self.inverse() {
            directory.extend_from_slice(&data[bounds[slot].clone()]);
        }
        let start = bounds[0].start;
        data[start..start + directory.len()].copy_from_slice(&directory);
        Ok(())
    }
}

#[cfg(test)]
#[path = "biff8_sheet_order/tests.rs"]
mod tests;
