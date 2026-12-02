//! 读 OLE 复合文档（CFB）：vbaProject.bin 用的就是这种容器。
//!
//! 只实现读取所需的最小集：头、FAT、MiniFAT、目录项、流。不写、不改、不建。

use anyhow::{Result, anyhow};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{Cursor, Read, Seek, SeekFrom};

const SIGNATURE: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];

fn u16le(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

pub struct Entry {
    pub name: String,
    pub kind: u8, // 1 storage, 2 stream, 5 root
    pub start: u32,
    pub size: u64,
}

pub struct Compound {
    data: Vec<u8>,
    geometry: Geometry,
    mini_cutoff: u32,
    fat: Vec<u32>,
    minifat: Vec<u32>,
    mini_stream: Vec<u8>,
    pub entries: Vec<Entry>,
    parents: Vec<Option<usize>>,
}

const FREE: u32 = 0xFFFF_FFFF;
const END: u32 = 0xFFFF_FFFE;

impl Compound {
    pub fn open(data: Vec<u8>) -> Result<Compound> {
        let g = Geometry::from_header(&data, data.len() as u64)
            .ok_or_else(|| anyhow!("无效的 OLE 文件头"))?;
        let head = &data[..512];
        let sector_shift = u16le(head, 30) as usize;
        let mini_cutoff = u32le(head, 56);
        let mut reader = Cursor::new(&data);
        let fat = read_fat(&mut reader, g, head).ok_or_else(|| anyhow!("无效的 OLE FAT 目录"))?;
        let dir_bytes = regular_chain(&mut reader, g, &fat, u32le(head, 48), None)
            .into_complete().ok_or_else(|| anyhow!("OLE 目录流不完整"))?;
        let mut entries = Vec::new();
        let indices: Vec<_> = dir_bytes
            .chunks_exact(128)
            .map(|slot| {
                let entry = directory_entry(slot, sector_shift)?;
                let index = entries.len();
                entries.push(entry);
                Some(index)
            })
            .collect();
        let mut parents = vec![None; entries.len()];
        if indices.first() == Some(&Some(0)) && entries[0].kind == 5 {
            let child = u32le(&dir_bytes, 76);
            if child == 0 {
                // Historical synthetic documents omit the root's tree links.
                parents.iter_mut().skip(1).for_each(|p| *p = Some(0));
            } else {
                let mut visited = vec![false; indices.len()];
                visited[0] = true;
                let mut stack = vec![(child, 0)];
                while let Some((slot, parent)) = stack.pop() {
                    let slot = slot as usize;
                    let Some(&Some(index)) = indices.get(slot) else {
                        continue;
                    };
                    if std::mem::replace(&mut visited[slot], true) {
                        continue;
                    }
                    parents[index] = Some(parent);
                    let bytes = &dir_bytes[slot * 128..][..128];
                    stack.push((u32le(bytes, 68), parent));
                    stack.push((u32le(bytes, 72), parent));
                    if entries[index].kind == 1 {
                        stack.push((u32le(bytes, 76), index));
                    }
                }
            }
        }
        let (minifat, mini_stream) = if let Some(root) = entries.iter().find(|e| e.kind == 5) {
            mini_storage(&mut reader, g, head, &fat, root)
                .ok_or_else(|| anyhow!("无效的 OLE MiniFAT"))?
        } else {
            (Vec::new(), Vec::new())
        };

        Ok(Compound {
            data,
            geometry: g,
            mini_cutoff,
            fat,
            minifat,
            mini_stream,
            entries,
            parents,
        })
    }

    /// 按名字取流（大小写不敏感，VBA 里 "VBA/dir" 这种路径是逐级存储）
    pub fn stream_by_path(&self, path: &str) -> Option<Vec<u8>> {
        let mut components = path.split('/').filter(|name| !name.is_empty()).peekable();
        let mut parent = 0;
        while let Some(name) = components.next() {
            let kind = if components.peek().is_none() { 2 } else { 1 };
            let found = self.entries.iter().enumerate().find(|(i, e)| {
                self.parents[*i] == Some(parent)
                    && e.kind == kind
                    && e.name.eq_ignore_ascii_case(name)
            });
            let Some((index, entry)) = found else {
                // VBA callers also use an unqualified module leaf as a last resort.
                if !path.contains('/')
                    && !name.eq_ignore_ascii_case("Workbook")
                    && !name.eq_ignore_ascii_case("Book")
                {
                    return self
                        .entries
                        .iter()
                        .enumerate()
                        .find(|(i, e)| self.parents[*i].is_some() && e.kind == 2 && e.name.eq_ignore_ascii_case(name))
                        .and_then(|(_, e)| self.entry_chain(e).into_complete());
                }
                return None;
            };
            if kind == 2 {
                return self.entry_chain(entry).into_complete();
            }
            parent = index;
        }
        None
    }

    /// Diagnostic raw read: returns the readable prefix of an incomplete stream.
    /// Importers use `stream_by_path` to require the complete directory-declared size.
    pub fn read_stream(&self, e: &Entry) -> Vec<u8> {
        self.entry_chain(e).bytes
    }

    fn entry_chain(&self, e: &Entry) -> Chain {
        if e.size < u64::from(self.mini_cutoff) {
            mini_chain(&self.mini_stream, self.geometry.mini_size, &self.minifat, e)
        } else {
            regular_chain(
                &mut Cursor::new(&self.data),
                self.geometry,
                &self.fat,
                e.start,
                Some(usize::try_from(e.size).unwrap_or(usize::MAX)),
            )
        }
    }

    pub fn debug_mini_len(&self) -> usize {
        self.mini_stream.len()
    }

    pub fn names(&self) -> Vec<String> {
        self.entries
            .iter()
            .filter(|e| !e.name.is_empty())
            .map(|e| format!("{}[{}]", e.name, e.kind))
            .collect()
    }

    /// 目录项按名字建索引（调试用）
    pub fn index(&self) -> HashMap<String, usize> {
        self.entries
            .iter()
            .enumerate()
            .map(|(i, e)| (e.name.clone(), i))
            .collect()
    }
}

// Sector geometry is validated before any shift, offset calculation or allocation.
#[derive(Clone, Copy)]
struct Geometry {
    sector_size: usize,
    sector_count: usize,
    mini_size: usize,
}

impl Geometry {
    fn from_header(head: &[u8], file_len: u64) -> Option<Self> {
        if head.len() < 512 || head[..8] != SIGNATURE {
            return None;
        }
        let shift = u16le(head, 30);
        let mini_shift = u16le(head, 32);
        if !matches!(shift, 9 | 12) || !(1..=shift).contains(&mini_shift) {
            return None;
        }
        let sector_size = 1usize << shift;
        let sector_count = (file_len / sector_size as u64).checked_sub(1)?;
        Some(Self {
            sector_size,
            sector_count: usize::try_from(sector_count).ok()?,
            mini_size: 1usize << mini_shift,
        })
    }
}

fn read_at<R: Read + Seek>(reader: &mut R, offset: u64, buf: &mut [u8]) -> bool {
    reader.seek(SeekFrom::Start(offset)).is_ok() && reader.read_exact(buf).is_ok()
}

struct Chain {
    bytes: Vec<u8>,
    complete: bool,
}

impl Chain {
    fn into_complete(self) -> Option<Vec<u8>> {
        self.complete.then_some(self.bytes)
    }
}

// Keep coalesced reads for contiguous sectors. Validate each FAT link once
// against both the table and the physical stream, including mini-sector chains.
fn read_chain<R: Read + Seek>(
    reader: &mut R,
    data_offset: usize,
    sector_size: usize,
    physical_sectors: usize,
    fat: &[u32],
    start: u32,
    expected: Option<usize>,
) -> Chain {
    let count = physical_sectors.min(fat.len());
    let limit = expected.unwrap_or(usize::MAX);
    let mut cur = start as usize;
    let mut out = Vec::new();
    if cur >= count || limit == 0 {
        return Chain { bytes: out, complete: limit == 0 || (expected.is_none() && start == END) };
    }
    let mut read_ok = true;
    let mut visited = vec![0u64; count.div_ceil(64)];
    while cur < count && out.len() < limit {
        let first = cur;
        let max_run = (limit - out.len()).div_ceil(sector_size);
        let mut run = 0;
        while cur < count && cur == first + run && run < max_run {
            let bits = &mut visited[cur / 64];
            let bit = 1u64 << (cur % 64);
            let next = fat[cur];
            // Free, FAT and DIFAT sectors cannot supply stream payload.
            if *bits & bit != 0 || (next >= 0xffff_fffc && next != END) {
                break;
            }
            *bits |= bit;
            cur = next as usize;
            run += 1;
        }
        if run == 0 {
            break;
        }
        let bytes = (run * sector_size).min(limit - out.len());
        let old_len = out.len();
        if out.try_reserve(bytes).is_err() {
            read_ok = false;
            break;
        }
        out.resize(old_len + bytes, 0);
        let offset = data_offset as u64 + first as u64 * sector_size as u64;
        if !read_at(reader, offset, &mut out[old_len..]) {
            out.truncate(old_len);
            read_ok = false;
            break;
        }
    }
    let complete = read_ok && expected.map_or(cur == END as usize, |n| out.len() == n);
    Chain { bytes: out, complete }
}

fn read_difat<R: Read + Seek>(reader: &mut R, g: Geometry, head: &[u8]) -> Option<Vec<u32>> {
    let n_fat = u32le(head, 44) as usize;
    let n_difat = u32le(head, 72) as usize;
    if n_fat == 0 || n_fat.checked_add(n_difat)? > g.sector_count {
        return None;
    }
    let mut ids = Vec::new();
    let mut visited = std::collections::HashSet::new();
    let append =
        |slots: &[u8], ids: &mut Vec<u32>, visited: &mut std::collections::HashSet<u32>| {
            for word in slots.chunks_exact(4) {
                if ids.len() == n_fat {
                    break;
                }
                let sid = u32le(word, 0);
                if sid == FREE {
                    break;
                }
                if sid as usize >= g.sector_count || !visited.insert(sid) {
                    return None;
                }
                ids.push(sid);
            }
            Some(())
        };
    append(&head[76..512], &mut ids, &mut visited)?;
    let mut next = u32le(head, 68);
    let mut buf = vec![0; g.sector_size];
    for _ in 0..n_difat {
        if ids.len() == n_fat {
            break;
        }
        if next as usize >= g.sector_count || !visited.insert(next) {
            return None;
        }
        let offset = (u64::from(next) + 1) * g.sector_size as u64;
        if !read_at(reader, offset, &mut buf) {
            return None;
        }
        let end = buf.len() - 4;
        append(&buf[..end], &mut ids, &mut visited)?;
        next = u32le(&buf, end);
    }
    (ids.len() == n_fat).then_some(ids)
}

fn read_fat<R: Read + Seek>(reader: &mut R, g: Geometry, head: &[u8]) -> Option<Vec<u32>> {
    let ids = read_difat(reader, g, head)?;
    let mut fat = Vec::new();
    let mut buf = Vec::new();
    let mut pos = 0;
    while pos < ids.len() && fat.len() < g.sector_count {
        let start = ids[pos];
        let mut end = pos + 1;
        while end < ids.len() && ids[end - 1].checked_add(1) == Some(ids[end]) {
            end += 1;
        }
        let bytes =
            ((end - pos) * g.sector_size).min((g.sector_count - fat.len()).saturating_mul(4));
        buf.resize(bytes, 0);
        if !read_at(
            reader,
            (u64::from(start) + 1) * g.sector_size as u64,
            &mut buf,
        ) {
            return None;
        }
        fat.extend(buf.chunks_exact(4).map(|w| u32le(w, 0)));
        pos = end;
    }
    Some(fat)
}

fn regular_chain<R: Read + Seek>(
    reader: &mut R,
    g: Geometry,
    fat: &[u32],
    start: u32,
    expected: Option<usize>,
) -> Chain {
    read_chain(
        reader,
        g.sector_size,
        g.sector_size,
        g.sector_count,
        fat,
        start,
        expected,
    )
}

fn mini_storage<R: Read + Seek>(
    reader: &mut R,
    g: Geometry,
    head: &[u8],
    fat: &[u32],
    root: &Entry,
) -> Option<(Vec<u32>, Vec<u8>)> {
    let count = u32le(head, 64) as usize;
    if count > g.sector_count {
        return None;
    }
    let mini_stream = regular_chain(
        reader,
        g,
        fat,
        root.start,
        Some(usize::try_from(root.size).ok()?),
    ).into_complete()?;
    let bytes = regular_chain(
        reader,
        g,
        fat,
        u32le(head, 60),
        Some(count.checked_mul(g.sector_size)?),
    ).into_complete()?;
    let minifat = bytes
        .chunks_exact(4)
        .take(mini_stream.len().div_ceil(g.mini_size))
        .map(|w| u32le(w, 0))
        .collect();
    Some((minifat, mini_stream))
}

fn mini_chain(mini_stream: &[u8], size: usize, fat: &[u32], entry: &Entry) -> Chain {
    read_chain(
        &mut Cursor::new(mini_stream),
        0,
        size,
        mini_stream.len() / size,
        fat,
        entry.start,
        Some(usize::try_from(entry.size).unwrap_or(usize::MAX)),
    )
}

/// 单次打开 CFB 容器解析出的 `Workbook`/`Book` 流与全部目录状态标志。
#[derive(Debug)]
pub struct BiffContainer {
    pub stream: Vec<u8>,
    pub stream_name: &'static str,
    pub has_vba: bool,
    pub has_et_ext_data: bool,
    pub has_encrypted_package: bool,
    pub has_data_spaces: bool,
    pub has_signatures: bool,
    pub has_extra_entries: bool,
    pub digest: Option<[u8; 32]>,
}

struct DirScan {
    root_entry: Option<Entry>,
    wb_entry: Option<Entry>,
    book_entry: Option<Entry>,
    has_vba: bool,
    has_et_ext_data: bool,
    has_encrypted_package: bool,
    has_data_spaces: bool,
    has_signatures: bool,
    has_extra_entries: bool,
}

fn is_standard_root_stream(name: &str) -> bool {
    name.eq_ignore_ascii_case("Workbook")
        || name.eq_ignore_ascii_case("Book")
        || name.eq_ignore_ascii_case("\u{1}CompObj")
        || name.eq_ignore_ascii_case("ETExtData")
        || name.eq_ignore_ascii_case("\u{5}SummaryInformation")
        || name.eq_ignore_ascii_case("\u{5}DocumentSummaryInformation")
}

fn directory_entry(b: &[u8], sector_shift: usize) -> Option<Entry> {
    let kind = b[66];
    if kind == 0 {
        return None;
    }
    let name_len = u16le(b, 64) as usize;
    if !(2..=64).contains(&name_len) {
        return None;
    }
    let raw: Vec<u16> = (0..(name_len / 2 - 1)).map(|k| u16le(b, k * 2)).collect();
    let name = String::from_utf16_lossy(&raw);
    let start = u32le(b, 116);
    let size = if sector_shift == 12 {
        u32le(b, 120) as u64 | ((u32le(b, 124) as u64) << 32)
    } else {
        u32le(b, 120) as u64
    };
    Some(Entry {
        name,
        kind,
        start,
        size,
    })
}

fn scan_directory(dir_bytes: &[u8], sector_shift: usize) -> DirScan {
    let n_entries = dir_bytes.len() / 128;
    let mut scan = DirScan {
        root_entry: None,
        wb_entry: None,
        book_entry: None,
        has_vba: false,
        has_et_ext_data: false,
        has_encrypted_package: false,
        has_data_spaces: false,
        has_signatures: false,
        has_extra_entries: false,
    };
    if n_entries == 0 {
        return scan;
    }

    let parse_entry = |idx: usize| directory_entry(&dir_bytes[idx * 128..][..128], sector_shift);
    let mut visit_root_child = |entry: Entry| {
        if entry.kind == 1 {
            if entry.name.eq_ignore_ascii_case("_VBA_PROJECT_CUR") {
                scan.has_vba = true;
            }
            if entry.name.eq_ignore_ascii_case("_signatures")
                || entry.name.eq_ignore_ascii_case("_xmlsignatures")
            {
                scan.has_signatures = true;
            }
            if entry.name.eq_ignore_ascii_case("\u{6}DataSpaces") {
                scan.has_data_spaces = true;
            }
            scan.has_extra_entries = true;
        } else if entry.kind == 2 {
            if entry.name.eq_ignore_ascii_case("Workbook") && scan.wb_entry.is_none() {
                scan.wb_entry = Some(entry);
            } else if entry.name.eq_ignore_ascii_case("Book") && scan.book_entry.is_none() {
                scan.book_entry = Some(entry);
            } else {
                if entry.name.eq_ignore_ascii_case("ETExtData") {
                    scan.has_et_ext_data = true;
                }
                if entry.name.eq_ignore_ascii_case("EncryptedPackage") {
                    scan.has_encrypted_package = true;
                }
                if entry.name.eq_ignore_ascii_case("\u{6}DataSpaces") {
                    scan.has_data_spaces = true;
                }
                if entry.name.eq_ignore_ascii_case("_signatures")
                    || entry.name.eq_ignore_ascii_case("_xmlsignatures")
                {
                    scan.has_signatures = true;
                }
                if !is_standard_root_stream(&entry.name) {
                    scan.has_extra_entries = true;
                }
            }
        }
    };

    // Walk ONLY direct children of Root Entry (`/`) via left/right sibling pointers so
    // nested entries like `/VendorObjects/Workbook` cannot spoof root `/Workbook`,
    // and deleted/orphaned directory slots are ignored.
    let root_b = &dir_bytes[0..128];
    let root_child = u32le(root_b, 76);
    if root_b[66] == 5 && root_child != FREE && root_child != 0 && (root_child as usize) < n_entries
    {
        scan.root_entry = parse_entry(0);
        let mut visited = vec![false; n_entries];
        visited[0] = true;
        let mut stack = vec![root_child as usize];
        while let Some(idx) = stack.pop() {
            if idx >= n_entries || visited[idx] {
                continue;
            }
            visited[idx] = true;
            let b = &dir_bytes[idx * 128..(idx + 1) * 128];
            if b[66] == 0 {
                continue;
            }
            for off in [68usize, 72] {
                let sib = u32le(b, off);
                if sib != FREE && (sib as usize) < n_entries && !visited[sib as usize] {
                    stack.push(sib as usize);
                }
            }
            if let Some(entry) = parse_entry(idx) {
                visit_root_child(entry);
            }
        }
        return scan;
    }

    // A real empty tree has no reachable streams, even if old slots remain.
    if root_b[66] != 5 || root_child != 0 {
        return scan;
    }
    // Fallback for minimal synthetic CFBs whose directory tree pointers are zeroed.
    for i in 0..n_entries {
        let Some(entry) = parse_entry(i) else {
            continue;
        };
        if entry.kind == 5 {
            if scan.root_entry.is_none() {
                scan.root_entry = Some(entry);
            }
            continue;
        }
        visit_root_child(entry);
    }
    scan
}

/// 从内存字节单次解析 CFB 容器，提取 `Workbook`/`Book` 流及全部目录标志。
pub fn parse_biff_container_bytes(data: &[u8]) -> Option<BiffContainer> {
    let head = data.get(..512)?;
    parse_biff_reader(&mut Cursor::new(data), head, data.len() as u64)
}

fn parse_biff_reader<R: Read + Seek>(
    reader: &mut R,
    head: &[u8],
    file_len: u64,
) -> Option<BiffContainer> {
    let g = Geometry::from_header(head, file_len)?;
    let fat = read_fat(reader, g, head)?;
    let dir_bytes = regular_chain(reader, g, &fat, u32le(head, 48), None).into_complete()?;
    let scan = scan_directory(&dir_bytes, u16le(head, 30) as usize);
    let (stream_name, target) = if let Some(entry) = scan.wb_entry {
        ("Workbook", entry)
    } else {
        ("Book", scan.book_entry?)
    };
    let stream = if target.size >= u64::from(u32le(head, 56)) {
        regular_chain(
            reader,
            g,
            &fat,
            target.start,
            Some(usize::try_from(target.size).ok()?),
        )
    } else {
        let (minifat, mini_stream) = mini_storage(reader, g, head, &fat, &scan.root_entry?)?;
        mini_chain(&mini_stream, g.mini_size, &minifat, &target)
    }.into_complete()?;
    Some(BiffContainer {
        stream,
        stream_name,
        has_vba: scan.has_vba,
        has_et_ext_data: scan.has_et_ext_data,
        has_encrypted_package: scan.has_encrypted_package,
        has_data_spaces: scan.has_data_spaces,
        has_signatures: scan.has_signatures,
        has_extra_entries: scan.has_extra_entries,
        digest: None,
    })
}

fn read_sector_at(
    f: &mut std::fs::File,
    file_len: u64,
    sector_size: usize,
    sid: u32,
    buf: &mut [u8],
) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let Some(off) = (sid as u64)
        .checked_add(1)
        .and_then(|n| n.checked_mul(sector_size as u64))
    else {
        return false;
    };
    if off + sector_size as u64 > file_len {
        return false;
    }
    f.seek(SeekFrom::Start(off)).is_ok() && f.read_exact(&mut buf[..sector_size]).is_ok()
}

/// 按需跳转只读 CFB 头与目录扇区（~1.5KB），判断是否存在 `EncryptedPackage` 流，
/// 避免打开 200MB `.xls` 时全盘逐兆字节扫描。仅在小型损坏/合成桩文件上回退字节扫描。
pub fn has_encrypted_package_file(path: &std::path::Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(meta) = f.metadata() else {
        return false;
    };
    let file_len = meta.len();
    if file_len < 8 {
        return false;
    }
    let check_dir = |f: &mut std::fs::File| -> Result<bool, ()> {
        if file_len < 512 {
            return Err(());
        }
        let mut head = [0u8; 512];
        f.read_exact(&mut head).map_err(|_| ())?;
        if head[0..8] != SIGNATURE {
            return Ok(false);
        }
        let g = Geometry::from_header(&head, file_len).ok_or(())?;
        let sector_size = g.sector_size;
        let dir_start = u32le(&head, 48);
        if dir_start == FREE || dir_start == END {
            return Err(());
        }
        let difat = read_difat(f, g, &head).ok_or(())?;
        let per_fat = sector_size / 4;
        let mut fat_cache: HashMap<usize, Vec<u32>> = HashMap::new();
        let mut sec_buf = vec![0u8; sector_size];
        let mut dir_buf = vec![0u8; sector_size];
        let mut directory = Vec::new();
        let mut cur = dir_start;
        let mut visited = std::collections::HashSet::new();
        while cur != END && cur != FREE {
            if !visited.insert(cur) || !read_sector_at(f, file_len, sector_size, cur, &mut dir_buf)
            {
                return Err(());
            }
            directory.try_reserve(sector_size).map_err(|_| ())?;
            directory.extend_from_slice(&dir_buf);
            let fat_idx = (cur as usize) / per_fat;
            let fat_off = (cur as usize) % per_fat;
            let fat_sec = if let Some(v) = fat_cache.get(&fat_idx) {
                v
            } else {
                let &fat_sid = difat.get(fat_idx).ok_or(())?;
                if !read_sector_at(f, file_len, sector_size, fat_sid, &mut sec_buf) {
                    return Err(());
                }
                let words: Vec<u32> = (0..per_fat).map(|k| u32le(&sec_buf, k * 4)).collect();
                fat_cache.entry(fat_idx).or_insert(words)
            };
            cur = fat_sec[fat_off];
        }
        Ok(scan_directory(&directory, u16le(&head, 30) as usize).has_encrypted_package)
    };

    match check_dir(&mut f) {
        Ok(ans) => ans,
        Err(()) => {
            if file_len > 64 * 1024 || f.seek(SeekFrom::Start(0)).is_err() {
                return false;
            }
            let mut raw = Vec::with_capacity(file_len as usize);
            if f.read_to_end(&mut raw).is_err() || raw.len() < 8 || raw[0..8] != SIGNATURE {
                return false;
            }
            const NEEDLE: [u8; 32] = [
                b'E', 0, b'n', 0, b'c', 0, b'r', 0, b'y', 0, b'p', 0, b't', 0, b'e', 0, b'd', 0,
                b'P', 0, b'a', 0, b'c', 0, b'k', 0, b'a', 0, b'g', 0, b'e', 0,
            ];
            raw.windows(NEEDLE.len()).any(|w| w == NEEDLE)
        }
    }
}

/// 单次打开文件读取 CFB 容器、提取 `Workbook`/`Book` 流及目录标志，可选同步计算整文件 SHA-256。
/// 对 <= 64MB 的文件执行单次顺序读取（零 seek），大文件自动退回扇区链流式读取。
pub fn read_biff_container_file(
    path: &std::path::Path,
    with_digest: bool,
) -> Option<BiffContainer> {
    use std::io::Read;
    let mut f = std::fs::File::open(path).ok()?;
    let file_len = f.metadata().ok()?.len();
    if file_len < 512 {
        return None;
    }
    let mut head = [0u8; 512];
    f.read_exact(&mut head).ok()?;
    if head[0..8] != SIGNATURE {
        return None;
    }

    const IN_MEMORY_LIMIT: u64 = 64 * 1024 * 1024;
    if file_len <= IN_MEMORY_LIMIT {
        let len = file_len as usize;
        let mut bytes = vec![0u8; len];
        bytes[..512].copy_from_slice(&head);
        if len > 512 {
            f.read_exact(&mut bytes[512..]).ok()?;
        }
        let digest = with_digest.then(|| Sha256::digest(&bytes).into());
        let mut container = parse_biff_container_bytes(&bytes)?;
        container.digest = digest;
        return Some(container);
    }

    let digest = if with_digest {
        use std::io::{Seek, SeekFrom};
        let mut h = Sha256::new();
        h.update(&head);
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = f.read(&mut buf).ok()?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
        let _ = f.seek(SeekFrom::Start(512));
        Some(h.finalize().into())
    } else {
        None
    };

    let mut container = parse_biff_reader(&mut f, &head, file_len)?;
    container.digest = digest;
    Some(container)
}

/// 按扇区链直接从文件读取 `Workbook`（或 `Book`）流。
pub fn read_workbook_stream_file(path: &std::path::Path) -> Option<Vec<u8>> {
    read_biff_container_file(path, false).map(|c| c.stream)
}

#[cfg(test)]
#[path = "../tests/support/stress.rs"]
mod stress;

#[cfg(test)]
mod tests {
    use super::*;

    use super::stress;

    #[test]
    fn finite_sector_graph_visits_each_node_once() {
        use std::collections::BTreeSet;
        for seed in 0..stress::count("CELLAN_STRESS_SEEDS", 4) {
            let mut rng = stress::Rng::new(seed);
            for step in 0..stress::count("CELLAN_STRESS_STEPS", 16) {
                let nodes = 8 + rng.below(25);
                let data: Vec<u8> = (0..nodes as u8).collect();
                let links: Vec<u32> = (0..nodes).map(|_| match rng.below(nodes + 2) {
                    n if n == nodes => END,
                    n if n == nodes + 1 => FREE,
                    n => n as u32,
                }).collect();
                let start = rng.below(nodes) as u32;
                let limit = (rng.below(2) == 0).then(|| rng.below(nodes + 4));
                let mut expected = Vec::new();
                let mut visited = BTreeSet::new();
                let mut node = start;
                while let Some(&next) = links.get(node as usize) {
                    if limit == Some(expected.len()) || next == FREE || !visited.insert(node) {
                        break;
                    }
                    expected.push(node as u8);
                    node = next;
                }
                let complete = limit.map_or(node == END, |len| expected.len() == len);
                let actual = read_chain(&mut Cursor::new(data), 0, 1, nodes, &links, start, limit);
                assert_eq!(actual.bytes, expected, "seed={seed} step={step}");
                assert_eq!(actual.complete, complete, "seed={seed} step={step}");
            }
        }
    }

    /// Build a minimal valid 512-byte-sector CFB file with custom FAT layout and Workbook stream.
    fn build_synthetic_cfb(sector_order: &[u32], payload: &[u8]) -> Vec<u8> {
        let sector_size = 512usize;
        let max_data_sid = sector_order.iter().copied().max().unwrap_or(0);
        let dir_sid = max_data_sid + 1;
        let fat_sid = dir_sid + 1;
        let total_sectors = (fat_sid + 1) as usize;
        let mut img = vec![0u8; (total_sectors + 1) * sector_size];

        // Header (512 bytes)
        img[0..8].copy_from_slice(&SIGNATURE);
        img[30..32].copy_from_slice(&9u16.to_le_bytes()); // sector_shift = 9 (512B)
        img[32..34].copy_from_slice(&6u16.to_le_bytes()); // mini_shift = 6 (64B)
        img[44..48].copy_from_slice(&1u32.to_le_bytes()); // n_fat = 1
        img[48..52].copy_from_slice(&dir_sid.to_le_bytes()); // dir_start
        img[56..60].copy_from_slice(&4096u32.to_le_bytes()); // mini_cutoff = 4096
        img[60..64].copy_from_slice(&END.to_le_bytes()); // minifat_start
        img[64..68].copy_from_slice(&0u32.to_le_bytes()); // n_minifat = 0
        img[68..72].copy_from_slice(&END.to_le_bytes()); // difat_start
        img[72..76].copy_from_slice(&0u32.to_le_bytes()); // n_difat = 0
        for i in 0..109 {
            let v = if i == 0 { fat_sid } else { FREE };
            img[76 + i * 4..80 + i * 4].copy_from_slice(&v.to_le_bytes());
        }

        // Write payload slices according to `sector_order`
        for (k, &sid) in sector_order.iter().enumerate() {
            let src_start = k * sector_size;
            let src_end = (src_start + sector_size).min(payload.len());
            if src_start < src_end {
                let dst = (sid as usize + 1) * sector_size;
                img[dst..dst + (src_end - src_start)].copy_from_slice(&payload[src_start..src_end]);
            }
        }

        // Directory sector: entry 0 = Root Entry, entry 1 = Workbook
        let dir_off = (dir_sid as usize + 1) * sector_size;
        let write_entry = |buf: &mut [u8], name: &str, kind: u8, start: u32, size: u32| {
            let utf16: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            for (i, u) in utf16.iter().enumerate() {
                buf[i * 2..i * 2 + 2].copy_from_slice(&u.to_le_bytes());
            }
            buf[64..66].copy_from_slice(&((utf16.len() * 2) as u16).to_le_bytes());
            buf[66] = kind;
            buf[116..120].copy_from_slice(&start.to_le_bytes());
            buf[120..124].copy_from_slice(&size.to_le_bytes());
        };
        write_entry(&mut img[dir_off..dir_off + 128], "Root Entry", 5, END, 0);
        write_entry(
            &mut img[dir_off + 128..dir_off + 256],
            "Workbook",
            2,
            sector_order[0],
            payload.len() as u32,
        );

        // FAT sector
        let fat_off = (fat_sid as usize + 1) * sector_size;
        for i in 0..(sector_size / 4) {
            img[fat_off + i * 4..fat_off + i * 4 + 4].copy_from_slice(&FREE.to_le_bytes());
        }
        for w in sector_order.windows(2) {
            let p = fat_off + w[0] as usize * 4;
            img[p..p + 4].copy_from_slice(&w[1].to_le_bytes());
        }
        let last_p = fat_off + *sector_order.last().unwrap() as usize * 4;
        img[last_p..last_p + 4].copy_from_slice(&END.to_le_bytes());
        let dir_p = fat_off + dir_sid as usize * 4;
        img[dir_p..dir_p + 4].copy_from_slice(&END.to_le_bytes());
        let fat_p = fat_off + fat_sid as usize * 4;
        img[fat_p..fat_p + 4].copy_from_slice(&0xFFFF_FFFDu32.to_le_bytes());

        img
    }

    #[test]
    fn coalesced_fat_reads_contiguous_fragmented_and_unaligned_streams() {
        let dir = tempfile::tempdir().unwrap();
        // 5000 bytes (> 4096 mini_cutoff, unaligned to 512B -> 10 sectors, last sector partial)
        let payload: Vec<u8> = (0..5000usize).map(|i| ((i * 31 + 7) & 0xFF) as u8).collect();

        // 1) Pure contiguous run 0..10
        let p1 = dir.path().join("contiguous.xls");
        std::fs::write(&p1, build_synthetic_cfb(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9], &payload)).unwrap();
        assert_eq!(read_workbook_stream_file(&p1).unwrap(), payload);

        // 2) Mixed contiguous runs & jumps: [0,1,2] -> [6,7] -> [3,4,5] -> [9] -> [8]
        let p2 = dir.path().join("fragmented.xls");
        std::fs::write(&p2, build_synthetic_cfb(&[0, 1, 2, 6, 7, 3, 4, 5, 9, 8], &payload)).unwrap();
        assert_eq!(read_workbook_stream_file(&p2).unwrap(), payload);

        // 3) Truncated stream whose last FAT sector lies past EOF stops cleanly without panic
        let mut trunc_img = build_synthetic_cfb(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9], &payload);
        // Point sector 9 to an out-of-bounds sector 99 and claim size 6000
        let dir_off = (10usize + 1) * 512;
        trunc_img[dir_off + 128 + 120..dir_off + 128 + 124].copy_from_slice(&6000u32.to_le_bytes());
        let fat_off = (11usize + 1) * 512;
        trunc_img[fat_off + 9 * 4..fat_off + 9 * 4 + 4].copy_from_slice(&99u32.to_le_bytes());
        let p3 = dir.path().join("truncated.xls");
        std::fs::write(&p3, &trunc_img).unwrap();
        assert!(read_workbook_stream_file(&p3).is_none());
        assert!(parse_biff_container_bytes(&trunc_img).is_none());
        let raw = Compound::open(trunc_img).unwrap();
        assert!(raw.stream_by_path("Workbook").is_none());
        let workbook = raw.entries.iter().find(|e| e.name == "Workbook").unwrap();
        let got = raw.read_stream(workbook);
        assert_eq!(got.len(), 10 * 512);
        assert_eq!(&got[..5000], payload.as_slice());
    }
}
