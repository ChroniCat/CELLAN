//! A newly inserted worksheet is serialized at the physical end of Workbook.
//! BIFF references use tab order (BoundSheet8 order), not substream offsets.
//! Reorder the directory only after all new substreams have been constructed.

use super::*;

pub(super) struct SheetOrder {
    // Physical serialization order -> requested tab order.
    pub slots: Vec<usize>,
    pub original: usize,
}

impl SheetOrder {
    pub fn plan(wb: &Workbook, base: &Workbook) -> Result<Self> {
        let mut slots = Vec::new();
        let mut added = Vec::new();
        let mut seen = HashSet::new();
        let mut old = base.sheets.iter().peekable();
        for (i, sheet) in wb.sheets.iter().enumerate() {
            ensure!(seen.insert(sheet.name.to_lowercase()), "工作表重名");
            if old.peek().is_some_and(|s| s.name == sheet.name) {
                old.next();
                slots.push(i);
            } else {
                added.push(i);
            }
        }
        ensure!(
            old.next().is_none(),
            "此 .xls 暂不支持同时删除、改名或移动原工作表，请另存为 .xlsx"
        );
        let original = slots.len();
        slots.extend(added);
        Ok(Self { slots, original })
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
        Ok(copy)
    }

    fn inverse(&self) -> Vec<usize> {
        let mut out = vec![0; self.slots.len()];
        for (slot, &target) in self.slots.iter().enumerate() {
            out[target] = slot;
        }
        out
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
                            for off in [2, 4] {
                                let old = word(xti, off)?;
                                if old < 0xfffe {
                                    xti[off..off + 2].copy_from_slice(&map(old)?.to_le_bytes());
                                }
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
