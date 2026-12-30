//! 单元格级修订日志：谁、什么时候、改了哪格、改之前是什么。
//!
//! 修订记录默认仅保留在当前会话内存中，绝不在原文件目录生成 `.~sheetflow-history` 等附属文件；
//! 若显式调用落盘辅助函数（如单测），也统一写入系统临时目录而非原工作簿所在文件夹。

use crate::model::{Cell, Value};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};

/// 一条动作里最多记多少格（大块粘贴只记前 N 格 + 总数）
pub const MAX_CELLS: usize = 200;
/// 日志超过这个大小就轮转
const ROTATE_BYTES: u64 = 8 * 1024 * 1024;

/// 某一格的快照（值 + 公式 + 类型）
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Snap {
    #[serde(default)]
    pub v: String,
    #[serde(default)]
    pub f: Option<String>,
    /// n 数字 / s 文本 / b 布尔 / e 空
    #[serde(default)]
    pub t: String,
}

impl Snap {
    pub fn from_cell(c: &Cell) -> Self {
        let t = match &c.value {
            Value::Number(_) => "n",
            Value::Bool(_) => "b",
            Value::Empty => "e",
            Value::Text(_) => "s",
            // "x" 是错误值：旧版本没有这个分支，读到时按文本兜底
            Value::Error(_) => "x",
        };
        Self {
            v: c.value.display(),
            f: c.formula.as_deref().map(|s| s.to_string()),
            t: t.to_string(),
        }
    }

    pub fn to_cell(&self) -> Cell {
        let value = match self.t.as_str() {
            "n" => self.v.parse::<f64>().map(Value::Number).unwrap_or(Value::Empty),
            "b" => Value::Bool(self.v.eq_ignore_ascii_case("true") || self.v == "1"),
            "e" => Value::Empty,
            "x" => crate::formula::ErrKind::from_text(&self.v)
                .map(Value::Error)
                .unwrap_or_else(|| Value::Text(self.v.as_str().into())),
            _ => {
                if self.v.is_empty() {
                    Value::Empty
                } else {
                    Value::Text(self.v.as_str().into())
                }
            }
        };
        Cell {
            value,
            formula: self.f.as_deref().map(|s| s.into()),
        }
    }

    pub fn same(&self, c: Option<&Cell>) -> bool {
        match c {
            Some(c) => Snap::from_cell(c) == *self,
            None => *self == Snap::default(),
        }
    }

    /// 一行摘要：`10` / `=A1*2` / `(空)`
    pub fn summary(&self) -> String {
        match (&self.f, self.v.as_str()) {
            (Some(f), _) => f.clone(),
            (None, "") => "(空)".into(),
            (None, v) => v.to_string(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Change {
    pub r: u32,
    pub c: u32,
    pub before: Snap,
    pub after: Snap,
    /// 格式也变了才带上（整份 CellStyle，撤回时能还原字体/底色/边框）
    #[serde(default)]
    pub before_style: Option<crate::style::CellStyle>,
    #[serde(default)]
    pub after_style: Option<crate::style::CellStyle>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Entry {
    /// unix 毫秒
    pub ts: u64,
    pub who: String,
    #[serde(default)]
    pub site: u32,
    /// 动作名：编辑单元格 / 从 Excel 粘贴 / 设置格式…
    pub label: String,
    pub sheet: String,
    #[serde(default)]
    pub cells: Vec<Change>,
    /// 大块动作或结构改动的说明（"共 1200 格" / "插入 2 行 @3"）
    #[serde(default)]
    pub note: String,
    /// 远端来的改动：只展示，不提供"撤回"（本地没有它的 undo 上下文）
    #[serde(default)]
    pub remote: bool,
    /// The producer's full count. Legacy lines without it stay readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<usize>,
    #[serde(skip)]
    pub live: Option<Box<LiveRevision>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RevisionKey {
    pub owner: u64,   // actual doc_uid
    pub serial: u64,  // process-unique live event, never the FIFO position
}

#[derive(Clone, Debug)]
struct LiveCell {
    owner: u64,
    revision: u64,
    pos: Option<(u32, u32)>,
}

#[derive(Clone, Debug)]
pub struct LiveRevision {
    key: RevisionKey,
    formula_basis: Option<u64>,
    targets: Vec<LiveCell>,
    /// The cells as they really were. `Snap` holds what is shown, which may drop digits.
    exact: Vec<(Cell, Cell)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Address {
    pub sheet: usize,
    pub row: u32,
    pub col: u32,
    pub change: usize,
}

impl Entry {
    pub fn bind_local(
        &mut self, owner: u64, book: &crate::Workbook,
        mut events: impl Iterator<Item=(usize,u32,u32)>, total: usize,
    ) {
        self.total = Some(total);
        self.live = None;
        if self.remote || total == 0 || total > MAX_CELLS || self.cells.len() != total {
            return;
        }
        let mut targets = Vec::with_capacity(total);
        let mut seen = std::collections::HashSet::with_capacity(total);
        for ch in &self.cells {
            let Some((si, r, c)) = events.next() else { return; };
            if (r,c) != (ch.r,ch.c) || !seen.insert((si,r,c)) { return; }
            let Some(sh) = book.sheets.get(si) else { return; };
            targets.push(LiveCell {
                owner: sh.identity, revision: sh.coordinate_revision(), pos: Some((ch.r, ch.c)),
            });
        }
        if targets.len() == total && events.next().is_none() {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
            let serial = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let formula_basis = self.cells.iter().any(|ch| ch.before.f.is_some() || ch.after.f.is_some())
                .then(|| book.coord_epoch());
            self.live = Some(Box::new(LiveRevision {
                key: RevisionKey { owner, serial },
                formula_basis,
                targets,
                exact: Vec::new(),
            }));
        }
    }

    /// Give a bound entry the original cells, one pair for each change.
    pub fn keep_exact(&mut self, cells: impl Iterator<Item = (Cell, Cell)>) {
        if let Some(live) = &mut self.live {
            live.exact = cells.collect();
            if live.exact.len() != self.cells.len() {
                self.live = None;
            }
        }
    }

    /// What a change replaced and what it wrote.
    pub fn cells_of(&self, change: usize) -> (Cell, Cell) {
        self.live.as_ref().and_then(|live| live.exact.get(change)).cloned().unwrap_or_else(|| {
            let ch = &self.cells[change];
            (ch.before.to_cell(), ch.after.to_cell())
        })
    }

    pub fn local_key(&self, owner: u64) -> Option<RevisionKey> {
        let live = self.live.as_ref()?;
        (live.key.owner == owner && !self.remote).then_some(live.key)
    }

    /// Before/after revision come from the actual successful structural operation.
    /// Unknown steps or holes in the lineage must not authorize a later action.
    /// Run even if the workbook's recording option is disabled. Never modify
    /// original Change coordinates, note, or the stored audit history.
    pub fn follow_axis(
        &mut self, sheet_id: u64, before: u64, after: u64, op: &crate::structural::Structural,
    ) {
        if let Some(live) = &mut self.live {
            for cell in &mut live.targets {
                if cell.owner != sheet_id || cell.revision != before { continue; }
                cell.pos = cell.pos.and_then(|(r,c)| {
                    if live.formula_basis.is_some() { return None; }
                    crate::sync::shift_structural_coord(r,c,op)
                });
                cell.revision = after;
            }
        }
    }

    /// Shared for the action button, jump, and actual invocation. No scan when idle.
    /// The source event's key is checked again at invocation, surviving 500-row FIFO eviction.
    pub fn targets(&self, book: &crate::Workbook, key: RevisionKey) -> Option<Vec<Address>> {
        let live = self.live.as_ref()?;
        if self.remote || live.key != key || self.cells.is_empty()
            || self.cells.len() > MAX_CELLS || self.total != Some(self.cells.len())
            || live.targets.len() != self.cells.len() { return None; }
        if live.formula_basis.is_some_and(|basis| basis != book.coord_epoch()) { return None; }
        let mut seen = std::collections::HashSet::with_capacity(self.cells.len());
        // Resolve only this revision's distinct owners in one pass. The caller's UI cache
        // prevents a per-frame scan on an idle panel.
        let mut sheets: std::collections::HashMap<u64, Option<usize>> =
            live.targets.iter().map(|cell| (cell.owner, None)).collect();
        for (idx, sheet) in book.sheets.iter().enumerate() {
            if let Some(value) = sheets.get_mut(&sheet.identity)
                && value.replace(idx).is_some() { return None; }
        }
        let mut addresses = Vec::with_capacity(self.cells.len());
        for (change, t) in live.targets.iter().enumerate() {
            let sheet = sheets.get(&t.owner).copied().flatten()?;
            let (row, col) = t.pos?;
            if book.sheets[sheet].coordinate_revision() != t.revision
                || row >= crate::sync::MAX_ROWS || col >= crate::sync::MAX_COLS
                || !seen.insert((sheet,row,col)) { return None; }
            addresses.push(Address { sheet, row, col, change });
        }
        Some(addresses)
    }
}

impl Entry {
    pub fn new(who: &str, site: u32, label: &str, sheet: &str) -> Self {
        Self {
            ts: now_ms(),
            who: who.to_string(),
            site,
            label: label.to_string(),
            sheet: sheet.to_string(),
            cells: Vec::new(),
            note: String::new(),
            remote: false,
            total: None,
            live: None,
        }
    }

    /// 位置摘要：`B10` 或 `B10:D20`
    pub fn range(&self) -> String {
        let Some(first) = self.cells.first() else {
            return String::new();
        };
        let (mut r1, mut c1, mut r2, mut c2) = (first.r, first.c, first.r, first.c);
        for ch in &self.cells {
            r1 = r1.min(ch.r);
            c1 = c1.min(ch.c);
            r2 = r2.max(ch.r);
            c2 = c2.max(ch.c);
        }
        let a = format!("{}{}", crate::model::col_label(c1), r1 + 1);
        if (r1, c1) == (r2, c2) {
            a
        } else {
            format!("{}:{}{}", a, crate::model::col_label(c2), r2 + 1)
        }
    }

    /// 前后变化的简短描述
    pub fn delta_text(&self) -> String {
        let Some(ch) = self.cells.first() else {
            return self.note.clone();
        };
        if self.cells.len() == 1 {
            let same_value = ch.before.summary() == ch.after.summary();
            if same_value {
                // 值没变，那就是格式变了：把字体变化说出来，否则一行"x → x"看不出改了什么
                if let (Some(b), Some(a)) = (&ch.before_style, &ch.after_style) {
                    let name = |f: &str| if f.is_empty() { "默认".to_string() } else { f.to_string() };
                    let mut bits = Vec::new();
                    if b.font != a.font {
                        bits.push(format!("字体 {} → {}", name(&b.font), name(&a.font)));
                    }
                    if b.size != a.size {
                        bits.push(format!("字号 {} → {}", b.size, a.size));
                    }
                    if (b.bold, b.italic) != (a.bold, a.italic) {
                        bits.push("字形变化".into());
                    }
                    if b.fill != a.fill {
                        bits.push("底色变化".into());
                    }
                    if b.format != a.format {
                        bits.push(format!("格式 {} → {}", b.format, a.format));
                    }
                    if !bits.is_empty() {
                        return format!("格式：{}", bits.join("，"));
                    }
                }
                format!("{}（无变化）", ch.after.summary())
            } else {
                format!("{} → {}", ch.before.summary(), ch.after.summary())
            }
        } else {
            format!("{} 格（{}）", self.cells.len(), self.note)
        }
    }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 系统临时目录下的隔离修订缓存路径（绝不污染工作簿原目录）
pub fn dir_for(file: &Path) -> PathBuf {
    let parent = file
        .parent()
        .and_then(|p| p.canonicalize().ok().or_else(|| Some(p.to_path_buf())))
        .unwrap_or_default();
    let raw = parent.to_string_lossy().replace('\\', "/");
    let nfc = crate::path_norm::normalize_nfc(&raw);
    let norm = if cfg!(windows) {
        nfc.to_lowercase()
    } else {
        nfc.into_owned()
    };
    let mut h = Sha256::new();
    h.update(norm.as_bytes());
    let bucket: String = h.finalize()[..8].iter().map(|b| format!("{b:02x}")).collect();
    let name = crate::path_norm::file_name_lossy_nfc(file)
        .unwrap_or_else(|| "workbook".into());
    let root = std::env::var_os("SC_REV_CACHE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("cellan-revisions-cache"));
    root.join(bucket).join(name)
}

pub fn log_path(file: &Path) -> PathBuf {
    dir_for(file).join("revisions.jsonl")
}

/// 追加一条；日志太大先轮转
pub fn append(file: &Path, e: &Entry) -> std::io::Result<()> {
    append_batch(file, std::slice::from_ref(e))
}

/// 批量追加多条修订日志（单次 open/write/close，保留 ROTATE_BYTES 轮转语义与严格 FIFO 顺序）。
pub fn append_batch(file: &Path, entries: &[Entry]) -> std::io::Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    let dir = dir_for(file);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("revisions.jsonl");
    if let Ok(m) = std::fs::metadata(&path) {
        if m.len() > ROTATE_BYTES {
            let _ = std::fs::rename(&path, dir.join("revisions.1.jsonl"));
        }
    }
    let mut buf = String::with_capacity(entries.len().saturating_mul(256));
    for e in entries {
        if let Ok(line) = serde_json::to_string(e) {
            buf.push_str(&line);
        }
        buf.push('\n');
    }
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
    f.write_all(buf.as_bytes())
}

/// 读最后 `limit` 条（新的在后）
pub fn load(file: &Path, limit: usize) -> Vec<Entry> {
    load_entries(&log_path(file), limit)
}

fn load_entries(path: &Path, limit: usize) -> Vec<Entry> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut out: Vec<Entry> = text
        .lines()
        .rev()
        .take(limit.max(1) * 4)
        .filter_map(|l| serde_json::from_str::<Entry>(l).ok())
        .collect();
    out.reverse();
    if out.len() > limit {
        out.drain(0..out.len() - limit);
    }
    out
}

/// 持久化审计日志路径（存在 `%LOCALAPPDATA%\CELLAN\audit\`，绝不污染原工作簿目录）
pub fn audit_log_path(doc: &Path) -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("CELLAN")
        .join("audit");
    let norm = crate::path_norm::normalize_nfc(&doc.to_string_lossy()).to_lowercase();
    let mut h = Sha256::new();
    h.update(norm.as_bytes());
    let digest = h.finalize();
    let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    base.join(format!("{hex}.jsonl"))
}

/// 追加一条结构化审计记录到持久化日志（超过上限自动轮转）
pub fn append_audit(doc: &Path, entry: &Entry) -> std::io::Result<()> {
    append_audit_batch(doc, std::slice::from_ref(entry))
}

/// 批量追加结构化审计记录（单次 open/write/close，保留 ROTATE_BYTES 轮转语义与严格 FIFO 顺序）。
pub fn append_audit_batch(doc: &Path, entries: &[Entry]) -> std::io::Result<()> {
    append_audit_entries(&audit_log_path(doc), entries)
}

fn append_audit_entries(p: &Path, entries: &[Entry]) -> std::io::Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if let Ok(meta) = std::fs::metadata(&p)
        && meta.len() >= ROTATE_BYTES
    {
        let old = p.with_extension("jsonl.old");
        let _ = std::fs::remove_file(&old);
        let _ = std::fs::rename(&p, &old);
    }
    let mut buf = String::with_capacity(entries.len().saturating_mul(256));
    for entry in entries {
        let line = serde_json::to_string(entry).map_err(std::io::Error::other)?;
        buf.push_str(&line);
        buf.push('\n');
    }
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&p)?;
    f.write_all(buf.as_bytes())
}

/// 读取最近 N 条持久化审计记录
pub fn load_audit(doc: &Path, limit: usize) -> Vec<Entry> {
    load_entries(&audit_log_path(doc), limit)
}

/// 按操作者、工作表、关键词过滤审计记录
pub fn filter_entries<'a>(
    entries: &'a [Entry],
    who: &str,
    sheet: &str,
    keyword: &str,
) -> Vec<&'a Entry> {
    let who_q = who.trim().to_lowercase();
    let sheet_q = sheet.trim().to_lowercase();
    let kw_q = keyword.trim().to_lowercase();
    entries
        .iter()
        .filter(|e| {
            if !who_q.is_empty() && !e.who.to_lowercase().contains(&who_q) {
                return false;
            }
            if !sheet_q.is_empty() && !e.sheet.to_lowercase().contains(&sheet_q) {
                return false;
            }
            if !kw_q.is_empty() {
                let hit = e.label.to_lowercase().contains(&kw_q)
                    || e.note.to_lowercase().contains(&kw_q)
                    || e.range().to_lowercase().contains(&kw_q)
                    || e.delta_text().to_lowercase().contains(&kw_q);
                if !hit {
                    return false;
                }
            }
            true
        })
        .collect()
}

/// 将修订审计记录导出为标准 UTF-8 CSV（带 BOM 便于 Excel 直接打开）
pub fn export_csv(entries: &[Entry]) -> String {
    fn esc(s: &str) -> String {
        if s.contains([',', '"', '\n', '\r']) {
            format!("\"{}\"", s.replace('"', "\"\""))
        } else {
            s.to_string()
        }
    }
    let mut out = String::from("\u{FEFF}时间戳(ms),操作者,站点,来源,工作表,操作,区域,详情\r\n");
    for e in entries {
        let src = if e.remote { "远端协同" } else { "本机" };
        let detail = if !e.note.is_empty() {
            e.note.clone()
        } else {
            e.delta_text()
        };
        out.push_str(&format!(
            "{},{},{},{},{},{},{},{}\r\n",
            e.ts,
            esc(&e.who),
            e.site,
            src,
            esc(&e.sheet),
            esc(&e.label),
            esc(&e.range()),
            esc(&detail),
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // The revision cache lives outside the document directory. Each test uses
    // a fresh parent (hence a distinct cache bucket) and removes only its log.
    struct TestLog(PathBuf);

    impl TestLog {
        fn for_book(file: &Path) -> Self {
            let path = log_path(file);
            assert!(!path.try_exists().unwrap());
            Self(path)
        }
    }

    impl Drop for TestLog {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            if let Some(dir) = self.0.parent() {
                let _ = std::fs::remove_dir(dir);
                if let Some(bucket) = dir.parent() {
                    let _ = std::fs::remove_dir(bucket);
                }
            }
        }
    }

    #[test]
    fn snap_roundtrip() {
        let c = Cell {
            value: Value::Number(12.5),
            formula: Some("=A1*2".into()),
        };
        let s = Snap::from_cell(&c);
        assert_eq!(s.t, "n");
        assert_eq!(s.v, "12.5");
        assert_eq!(s.f.as_deref(), Some("=A1*2"));
        let back = s.to_cell();
        assert_eq!(back.value.display(), "12.5");
        assert_eq!(back.formula.as_deref(), Some("=A1*2"));
        assert!(s.same(Some(&c)));

        let t = Snap::from_cell(&Cell { value: Value::Text("你好".into()), formula: None });
        assert_eq!(t.t, "s");
        assert_eq!(t.to_cell().value.display(), "你好");
    }

    #[test]
    fn append_and_load_last_entries() {
        let workspace = tempfile::tempdir().unwrap();
        let f = workspace.path().join("账.xlsx");
        let _log = TestLog::for_book(&f);
        for i in 0..5u32 {
            let mut e = Entry::new("张三", 0, "编辑单元格", "Sheet1");
            e.cells.push(Change {
                r: i,
                c: 0,
                before: Snap::default(),
                after: Snap {
                    v: i.to_string(),
                    f: None,
                    t: "n".into(),
                },
                before_style: None,
                after_style: None,
            });
            append(&f, &e).unwrap();
        }
        let all = load(&f, 100);
        assert_eq!(all.len(), 5);
        assert_eq!(all[4].cells[0].r, 4);
        let last2 = load(&f, 2);
        assert_eq!(last2.len(), 2);
        assert_eq!(last2[1].cells[0].r, 4);
    }

    #[test]
    fn log_never_pollutes_workbook_directory() {
        let workspace = tempfile::tempdir().unwrap();
        let f = workspace.path().join("账.xlsx");
        let p = log_path(&f);
        assert!(p.starts_with(std::env::temp_dir()), "{p:?}");
        assert!(!f.parent().unwrap().join(".~sheetflow-history").exists());
    }

    #[test]
    fn entry_range_and_text() {
        let mut e = Entry::new("我", 0, "粘贴", "Sheet1");
        for (r, c) in [(0u32, 1u32), (1, 2)] {
            e.cells.push(Change {
                r,
                c,
                before: Snap::default(),
                after: Snap { v: "1".into(), f: None, t: "n".into() },
                before_style: None,
                after_style: None,
            });
        }
        assert_eq!(e.range(), "B1:C2");
        assert!(e.delta_text().contains("2 格"));
    }

    #[test]
    fn append_batch_and_audit_batch_preserve_order_and_rotation() {
        let workspace = tempfile::tempdir().unwrap();
        let f = workspace.path().join("账.xlsx");
        let _log = TestLog::for_book(&f);
        let entries: Vec<Entry> = (0..6u32)
            .map(|i| Entry::new("张三", 1, &format!("op-{i}"), "Sheet1"))
            .collect();
        append_batch(&f, &entries[..3]).unwrap();
        append_batch(&f, &entries[3..]).unwrap();
        let got = load(&f, 100);
        let labels: Vec<&str> = got.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(labels, ["op-0", "op-1", "op-2", "op-3", "op-4", "op-5"]);

        // Use the fixture directory for both streams. A temporary document
        // name alone would still send audit records to the user's profile.
        let audit = f.with_extension("jsonl");
        append_audit_entries(&audit, &entries[..4]).unwrap();
        append_audit_entries(&audit, &entries[4..]).unwrap();
        let got_audit = load_entries(&audit, 100);
        let a_labels: Vec<&str> = got_audit.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(a_labels, ["op-0", "op-1", "op-2", "op-3", "op-4", "op-5"]);
    }
}
