//! 「两表核对」「查找录入」从另一个文件取数：只读，不改那个文件。

use crate::crypto::OpenDenied;
use crate::formula::{date_to_serial_in, serial_to_date_in};
use crate::model::{Cell, DateSystem, Sheet, Value, Workbook};
use crate::style::is_calendar_format;
use crate::xlsx::LoadDiag;
use anyhow::{Result, anyhow, bail, ensure};
use std::io::ErrorKind;
use std::path::Path;
use std::sync::Arc;

/// 能选的文件类型。
pub const EXTENSIONS: &[&str] = &["xlsx", "xlsm", "xls", "xlsb", "csv", "tsv"];

/// 文本文件的体积上限。
const MAX_TEXT_BYTES: u64 = 512 * 1024 * 1024;

/// 向用户要某个文件的打开密码。第二个参数为真时，上次给的不对。用户不给就返回 `None`。
/// 会一直等到有答复，只能在后台线程里调用。
pub type AskPassword<'a> = &'a dyn Fn(&Path, bool) -> Option<String>;

/// 读取另一个工作簿，有打开密码就问用户，答错了接着问。
pub fn load_workbook(path: &Path, ask: AskPassword<'_>) -> Result<(Workbook, LoadDiag)> {
    if !crate::crypto::needs_password(path) {
        return crate::xlsx::load_diag(path);
    }
    let mut wrong = false;
    loop {
        let Some(password) = ask(path, wrong) else {
            return Err(OpenDenied::NoPassword.into());
        };
        match crate::xlsx::load_with_password_diag(path, &password) {
            Err(e) if OpenDenied::of(&e) == Some(OpenDenied::WrongPassword) => wrong = true,
            result => return result,
        }
    }
}

/// 读取一个文件。没算完的公式先算好，取到的才是最新结果。
pub fn load(
    path: &Path,
    cancelled: &(dyn Fn() -> bool + Sync),
    ask: AskPassword<'_>,
) -> Result<Workbook> {
    if let Err(e) = std::fs::File::open(path) {
        match e.kind() {
            ErrorKind::NotFound => bail!("找不到这个文件，可能已经移动、改名或删除"),
            _ => bail!("打不开这个文件，可能没有权限，或正被其他程序占用（{e}）"),
        }
    }
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
    let mut book = if matches!(ext.as_str(), "csv" | "tsv") {
        load_text(path, ext == "tsv", cancelled)?
    } else {
        let (book, diag) = load_workbook(path, ask).map_err(|e| match OpenDenied::of(&e) {
            Some(denied) => denied.into(),
            None => anyhow!("文件已损坏，或不是表格文件（{}）", e.root_cause()),
        })?;
        ensure!(!diag.has_fatal(), "没有完整读出这个文件：{}", diag.summary());
        book
    };
    ensure!(!cancelled(), "已取消");
    if book.calc_pending {
        crate::formula::recalc_all(&mut book);
    }
    Ok(book)
}

/// 已经打开着的工作簿的一份快照。还有没算完的公式时先补算。
pub fn from_open(mut book: Workbook, recalc: bool) -> Workbook {
    if recalc {
        crate::formula::recalc_all(&mut book);
    }
    book
}

fn load_text(path: &Path, tabs: bool, cancelled: &(dyn Fn() -> bool + Sync)) -> Result<Workbook> {
    let size = std::fs::metadata(path)?.len();
    ensure!(size <= MAX_TEXT_BYTES, "文件太大，请先拆分");
    let bytes = std::fs::read(path)?;
    let (text, _, bad) = crate::csv::decode_cow(&bytes, None);
    ensure!(!bad, "认不出这个文件的文字编码，请先另存为 xlsx");
    let delim = if tabs { '\t' } else { crate::csv::sniff(&text) };
    let mut book = Workbook::new_blank();
    let sheet = &mut book.sheets[0];
    let imported = crate::external::import_csv_str_parallel_with_key_limit(
        sheet,
        &text,
        delim,
        '"',
        true,
        &padded_columns(&text, delim, cancelled)?,
        (0, 0),
        (0, 0),
        Some(0),
        Some(book.date_system),
        &|| !cancelled(),
    )
    .map_err(|e| anyhow!("{e}"))?;
    imported
        .formats
        .apply(sheet, &mut book.styles, true)
        .map_err(|e| anyhow!("{e}"))?;
    Ok(book)
}

/// 解码后整个字段都是带前导零的纯数字，才将整列作为编号。时间等交给常规导入识别。
fn padded_columns(text: &str, delim: char, cancelled: &dyn Fn() -> bool) -> Result<Vec<u32>> {
    use crate::csv::{CSV_OUT_OF_GRID_ERR, FieldScanError, visit_fields_while};
    let mut padded = vec![false; crate::sync::MAX_COLS as usize];
    let mut col = 0usize;
    visit_fields_while(
        text,
        delim,
        '"',
        true,
        || if cancelled() { Err("已取消") } else { Ok(()) },
        |field, last| {
            let slot = padded.get_mut(col).ok_or(CSV_OUT_OF_GRID_ERR)?;
            if !*slot && field.len() > 1 && field.starts_with('0') {
                *slot = field.bytes().all(|b| b.is_ascii_digit());
            }
            col = if last { 0 } else { col + 1 };
            Ok(())
        },
    )
    .map_err(|e| match e {
        FieldScanError::Syntax(msg) => anyhow!(msg),
        FieldScanError::Stopped(msg) => anyhow!(msg),
    })?;
    Ok(padded.iter().enumerate().filter_map(|(i, &pad)| pad.then_some(i as u32)).collect())
}

/// 另一个文件里选中的那张表。
#[derive(Clone)]
pub struct OtherSheet {
    pub book: Arc<Workbook>,
    pub index: usize,
    /// 结果表里显示的名字
    pub name: String,
}

/// 后台计算用的独立快照，内容按页共享，不复制单元格。
pub struct Snapshot {
    pub book: Workbook,
    /// 还有没算完的公式，先补算
    pub recalc: bool,
    /// 接在所有工作表后面，下标就是接入前的表数
    pub other: Option<OtherSheet>,
}

impl Snapshot {
    pub(crate) fn settle(self) -> Result<Workbook> {
        let Self { mut book, recalc, other } = self;
        // 先补算再接入：另一个文件的公式引用的是它自己的表，不能在这里重算。
        if recalc {
            crate::formula::recalc_all(&mut book);
        }
        if let Some(other) = other {
            attach(&mut book, &other)?;
        }
        Ok(book)
    }
}

fn attach(book: &mut Workbook, other: &OtherSheet) -> Result<()> {
    let Some(source) = other.book.sheets.get(other.index) else {
        bail!("所选工作表已不在那个文件里");
    };
    let mut sheet = source.clone();
    if other.book.date_system != book.date_system {
        convert_dates(&mut sheet, &other.book, book.date_system);
    }
    let failures = book.styles.allocation_failures();
    crate::wps_data::remap_sheet_styles_into(&mut sheet, &other.book.styles, &mut book.styles);
    if book.styles.allocation_failures() != failures {
        bail!("工作簿样式数量已达上限，无法带入另一个文件的格式");
    }
    sheet.name = other.name.clone();
    book.sheets.push(sheet);
    Ok(())
}

/// 两个文件的日期起点不同（1900 / 1904）时，换成同一天的数值。
fn convert_dates(sheet: &mut Sheet, from: &Workbook, to: DateSystem) {
    let dates: Vec<_> = sheet
        .iter()
        .filter_map(|(p, cell)| {
            let Value::Number(n) = cell.value else { return None };
            let style = sheet.style_of(p.row, p.col);
            if !is_calendar_format(&from.styles.get(style).format) {
                return None;
            }
            let (y, m, d) = serial_to_date_in(from.date_system, n)?;
            Some((p.row, p.col, date_to_serial_in(to, y, m, d)? + n.rem_euclid(1.0)))
        })
        .collect();
    for (row, col, n) in dates {
        sheet.set(row, col, Cell { value: Value::Number(n), formula: None });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lookup_fill::{LookupColumn, LookupRequest};
    use crate::reconcile::ReconcileRequest;
    use crate::sheet_split::detect_layout;
    use crate::style::CellStyle;

    fn text(t: &str) -> Cell {
        Cell { value: Value::text(t), formula: None }
    }

    fn number(n: f64) -> Cell {
        Cell { value: Value::Number(n), formula: None }
    }

    fn dated(book: &mut Workbook, format: &str) -> u16 {
        book.styles.intern(CellStyle { format: format.into(), ..Default::default() })
    }

    /// 编号、日期；两本的样式编号错开，日期起点不同。
    fn books() -> (Workbook, Workbook) {
        let mut own = Workbook::new_blank();
        let date = dated(&mut own, "yyyy-mm-dd");
        let mut other = Workbook::new_blank();
        other.date_system = DateSystem::D1904;
        dated(&mut other, "0.000");
        let other_date = dated(&mut other, "yyyy/m/d");
        for (book, style, serials) in
            [(&mut own, date, [45001.0, 45002.0]), (&mut other, other_date, [43539.0, 43541.0])]
        {
            let sh = &mut book.sheets[0];
            sh.set(0, 0, text("编号"));
            sh.set(0, 1, text("日期"));
            for (i, n) in serials.into_iter().enumerate() {
                let row = i as u32 + 1;
                sh.set(row, 0, text(&format!("A{row}")));
                sh.set(row, 1, number(n));
                sh.set_style(row, 1, style);
            }
        }
        (own, other)
    }

    fn snapshot(own: &Workbook, other: Workbook) -> Snapshot {
        let other = OtherSheet { book: Arc::new(other), index: 0, name: "对账单.xlsx / Sheet1".into() };
        Snapshot { book: own.clone(), recalc: false, other: Some(other) }
    }

    #[test]
    fn other_file_dates_compare_by_day_and_only_the_own_sheet_is_highlighted() {
        let (own, other) = books();
        let layout = detect_layout(&own.sheets[0], (0, 0)).unwrap();
        let req = ReconcileRequest {
            layouts: [layout, detect_layout(&other.sheets[0], (0, 0)).unwrap()],
            keys: vec![(0, 0)],
            columns: vec![(1, 1)],
            tolerance: 0.0,
        };
        let plan =
            crate::reconcile::plan_on_snapshot(snapshot(&own, other), false, [0, 1], &req, &|| false)
                .unwrap();
        // 43539 在 1904 体系里就是 45001；第二行差一天。
        assert_eq!((plan.paired, plan.differing), (2, 1));
        assert_eq!(plan.marks[0].len(), 1);
        assert!(plan.marks[1].is_empty(), "另一个文件不标色");
        let report = &plan.reports[0];
        assert_eq!(report.value(0, 3).display(), "右表：对账单.xlsx / Sheet1");
        assert_eq!(report.value(1, 3), Value::Number(45003.0));
        assert_eq!(plan.styles.get(report.style_of(1, 3)).format, "yyyy/m/d");
    }

    #[test]
    fn lookup_from_another_file_carries_its_number_format() {
        let (own, other) = books();
        let layout = |b: &Workbook| detect_layout(&b.sheets[0], (0, 0)).unwrap();
        let req = LookupRequest {
            target: layout(&own),
            source: layout(&other),
            keys: vec![(0, 0)],
            columns: vec![LookupColumn { source: 1, target: None }],
            duplicates: Default::default(),
            overwrite: false,
        };
        let plan =
            crate::lookup_fill::plan_on_snapshot(snapshot(&own, other), 0, 1, &req, &|| false).unwrap();
        assert_eq!(plan.filled, 2);
        let w = plan.writes.iter().find(|w| w.row == 1 && w.value.is_some()).unwrap();
        assert_eq!(w.value, Some(Value::Number(45001.0)));
        let (base, from) = w.style.unwrap();
        // 只带过来用到的格式，其余样式不进当前工作簿。
        let mut styles = own.styles.clone();
        let id = crate::lookup_fill::merged_style(&mut styles, base, &plan.styles, from).unwrap();
        assert_eq!(styles.get(id).format, "yyyy/m/d");
        assert!(styles.len() <= own.styles.len() + 1);
    }

    #[test]
    fn lookup_csv_quoted_and_plain_times_sum_to_twenty_hours() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hours.csv");
        for time in ["08:00", "\"08:00\""] {
            std::fs::write(&path, format!("Name,Time\na,{time}\nb,12:00\n")).unwrap();
            let source = load(&path, &|| false, &|_, _| None).unwrap();
            let mut own = Workbook::new_blank();
            let sheet = &mut own.sheets[0];
            sheet.set(0, 0, text("Name"));
            sheet.set(0, 1, text("Time"));
            sheet.set(1, 0, text("a"));
            sheet.set(2, 0, text("b"));
            let layout = crate::sheet_split::SplitLayout {
                header: Some(0),
                rows: (0, 2),
                cols: (0, 1),
            };
            let req = LookupRequest {
                target: layout.clone(),
                source: layout,
                keys: vec![(0, 0)],
                columns: vec![LookupColumn { source: 1, target: Some(1) }],
                duplicates: Default::default(),
                overwrite: false,
            };
            let plan = crate::lookup_fill::plan_on_snapshot(
                snapshot(&own, source), 0, 1, &req, &|| false,
            ).unwrap();
            assert_eq!(plan.filled, 2);
            for w in plan.writes {
                let (base, from) = w.style.unwrap();
                let id = crate::lookup_fill::merged_style(&mut own.styles, base, &plan.styles, from)
                    .unwrap();
                assert_eq!(own.styles.get(id).format, "hh:mm");
                own.sheets[0].set(w.row, w.col, Cell { value: w.value.unwrap(), formula: None });
                own.sheets[0].set_style(w.row, w.col, id);
            }
            assert_eq!(own.sheets[0].value(1, 1), Value::Number(8.0 / 24.0));
            assert_eq!(own.sheets[0].value(2, 1), Value::Number(12.0 / 24.0));
            own.sheets[0].set(3, 1, Cell {
                value: Value::Empty,
                formula: Some("=SUM(B2:B3)".into()),
            });
            crate::formula::recalc_all_force(&mut own);
            let Value::Number(days) = own.sheets[0].value(3, 1) else { panic!("expected a sum") };
            assert!((days * 24.0 - 20.0).abs() < 1e-10, "{time}: {days}");
        }
    }

    #[test]
    fn padded_ids_use_complete_decoded_fields_across_quoted_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("records.csv");
        let body = concat!(
            "Note,ID,Date,Amount,Code,Qty\r\n",
            "\"a,\"\"b\"\"\r\n007,more\",72,2026-04-07,00.50,08A,0\r\n",
            "other,\"001\",\"2026-04-08\",12.5,17,9",
        );
        std::fs::write(&path, body).unwrap();
        let book = load(&path, &|| false, &|_, _| None).unwrap();
        let sh = &book.sheets[0];
        assert_eq!(sh.value(1, 0), Value::text("a,\"b\"\r\n007,more"));
        assert_eq!(sh.value(1, 1), Value::text("72"));
        assert_eq!(sh.value(2, 1), Value::text("001"));
        for (row, day) in [(1, 7), (2, 8)] {
            let serial = date_to_serial_in(book.date_system, 2026, 4, day).unwrap();
            assert_eq!(sh.value(row, 2), Value::Number(serial));
        }
        assert_eq!(sh.value(2, 3), Value::Number(12.5));
        assert_eq!(sh.value(2, 4), Value::Number(17.0));
        assert_eq!(sh.value(1, 5), Value::Number(0.0));
        assert_eq!(sh.value(2, 5), Value::Number(9.0));
        assert_eq!(padded_columns("ID\tNote\n\"00\"\t\"0\"\"8\"\n", '\t', &|| false).unwrap(), [0]);
    }

    #[test]
    fn padded_column_scan_cancels_inside_long_fields_and_rejects_bad_csv() {
        let calls = std::cell::Cell::new(0);
        let input = format!("ID,Note\n001,\"{}\"", "x".repeat(100_000));
        let result = padded_columns(&input, ',', &|| {
            calls.set(calls.get() + 1);
            calls.get() >= 2
        });
        assert!(result.unwrap_err().to_string().contains("取消"));
        assert_eq!(calls.get(), 2);
        assert!(padded_columns("A,B\n\"001\", \"\n\"002", ',', &|| false).is_err());
        let wide = ",".repeat(crate::sync::MAX_COLS as usize);
        let err = padded_columns(&wide, ',', &|| false).unwrap_err();
        assert_eq!(err.to_string(), crate::csv::CSV_OUT_OF_GRID_ERR);
    }

    #[test]
    fn text_files_keep_padded_ids_and_read_chinese_encodings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("流水.csv");
        let body = "单号,摘要,金额\n001,\"货款,一月\",12.5\n020,\"他说\"\"好\"\"\",7\n";
        let (gbk, _, _) = encoding_rs::GB18030.encode(body);
        for bytes in [body.as_bytes(), &gbk] {
            std::fs::write(&path, bytes).unwrap();
            let book = load(&path, &|| false, &|_, _| None).unwrap();
            let sh = &book.sheets[0];
            assert_eq!(sh.value(1, 0), Value::text("001"));
            assert_eq!(sh.value(2, 0), Value::text("020"));
            assert_eq!(sh.value(1, 1).display(), "货款,一月");
            assert_eq!(sh.value(2, 1).display(), "他说\"好\"");
            assert_eq!(sh.value(1, 2), Value::Number(12.5));
        }
        assert!(load(&path, &|| true, &|_, _| None).is_err(), "取消后不再返回内容");
        assert!(load(&dir.path().join("没有.xlsx"), &|| false, &|_, _| None).is_err());
    }
}
