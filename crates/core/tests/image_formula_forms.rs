//! 图片单元格公式的各种写法：识别、预览与结果是否一致、图片是否保留。
use sheetcore::cell_images::{self, CellImage};
use sheetcore::merge_tables::{MergeMode, MergeOptions, MergeSource, execute_sources};
use sheetcore::payslip::{self, PayslipControl, PayslipRequest};
use sheetcore::room_tx::PortableNewSheet;
use sheetcore::sheet_manage::{ExportContentMode, build_standalone_workbook};
use sheetcore::sheet_split::{self, BlankKeys, SplitBy, SplitControl, SplitRequest};
use sheetcore::table_reshape::*;
use sheetcore::{Cell, Sheet, Value, Workbook};
use std::io::{Read, Write};
use std::sync::Arc;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nA";

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('"', "&quot;")
}

/// 姓名 | 照片 | 备注；第 2 行正常，第 3 行只有图片，第 4 行没有图片。
fn load_file(formula: &str, cached: Option<&str>) -> Workbook {
    load_file_as(formula, cached, "<calcPr calcId=\"191029\"/>")
}

fn load_file_as(formula: &str, cached: Option<&str>, calc_pr: &str) -> Workbook {
    let dir = tempfile::tempdir().unwrap();
    let (src, path) = (dir.path().join("a.xlsx"), dir.path().join("b.xlsx"));
    let mut wb = Workbook::new_blank();
    wb.cell_images.insert(
        "ID_A".into(),
        CellImage { data: Arc::new(PNG.to_vec()), ext: "png".into(), alt: "头像".into(), width: 1, height: 1 },
    );
    wb.sheets[0].set(
        1, 1,
        Cell { value: Value::text("图"), formula: Some("_xlfn.DISPIMG(\"ID_A\",1)".into()) },
    );
    sheetcore::xlsx::save(&src, &wb).unwrap();
    let s = |r: &str, t: &str| format!("<c r=\"{r}\" t=\"inlineStr\"><is><t>{t}</t></is></c>");
    let img = |r: &str| match cached {
        Some(v) => format!("<c r=\"{r}\" t=\"str\"><f>{}</f><v>{}</v></c>", esc(formula), esc(v)),
        None => format!("<c r=\"{r}\"><f>{}</f></c>", esc(formula)),
    };
    let sheet = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"><sheetData>\
<row r=\"1\">{}{}{}</row><row r=\"2\">{}{}{}</row><row r=\"3\">{}</row><row r=\"4\">{}{}</row></sheetData></worksheet>",
        s("A1", "姓名"), s("B1", "照片"), s("C1", "备注"),
        s("A2", "ID_A"), img("B2"), s("C2", "x"), img("B3"), s("A4", "李四"), s("C4", "y"),
    );
    let mut zin = zip::ZipArchive::new(std::fs::File::open(&src).unwrap()).unwrap();
    let mut zout = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
    for i in 0..zin.len() {
        let mut e = zin.by_index(i).unwrap();
        let name = e.name().to_owned();
        let mut body = Vec::new();
        e.read_to_end(&mut body).unwrap();
        if name.starts_with("xl/worksheets/sheet") {
            body = sheet.clone().into_bytes();
        }
        if name == "xl/workbook.xml" {
            let xml = String::from_utf8(body).unwrap();
            let head = xml.split("<calcPr").next().unwrap().replace("</workbook>", "");
            let tail = xml.split_once("<calcPr").and_then(|(_, t)| t.split_once("/>")).map_or("</workbook>", |(_, t)| t);
            body = format!("{head}{calc_pr}{tail}").into_bytes();
        }
        zout.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
        zout.write_all(&body).unwrap();
    }
    zout.finish().unwrap();
    sheetcore::xlsx::load(&path).unwrap()
}

fn has_img(sh: &Sheet) -> usize {
    sh.formula_cells()
        .filter(|(_, c)| {
            c.formula_ref().is_some_and(|f| {
                let f = f.as_cow().to_ascii_uppercase().replace(' ', "");
                f.contains("DISPIMG(") || f.contains("IMAGE(")
            })
        })
        .count()
}

fn unpivot_counts(wb: &Workbook, recalc: bool) -> (usize, usize) {
    let layout = sheet_split::detect_layout(&wb.sheets[0], (0, 0)).unwrap();
    let req = ReshapeRequest::Unpivot(UnpivotRequest {
        layout, id_cols: vec![0], unpivot_cols: vec![1, 2], attr_name: String::new(), value_name: String::new(),
        skip_blanks: true, skip_zeros: false, skip_totals: true, exclude_trailing_total_col: false, visible_only: false,
    });
    let ctl = SplitControl::default();
    let n = |p: &ReshapePreview| match p { ReshapePreview::Unpivot(p) => p.output_rows, _ => unreachable!() };
    let pre = plan_on_snapshot(wb.clone(), 0, recalc, &req, &ctl).unwrap();
    let out = build_on_snapshot(wb.clone(), 0, recalc, false, &req, "r", &ctl).unwrap();
    (n(&pre), n(&out.preview))
}

fn pivot_counts(wb: &Workbook) -> (usize, usize) {
    let layout = sheet_split::detect_layout(&wb.sheets[0], (0, 0)).unwrap();
    let req = ReshapeRequest::PivotExpand(PivotExpandRequest {
        layout, row_keys: vec![2], col_field: 0, value_field: Some(1), agg: AggFunc::Count, join_sep: "、".into(),
        join_dedup: true, col_order: ColumnOrder::FirstSeen, blank_fill: BlankFill::Empty, add_row_total: false,
        add_col_total: false, skip_totals: true, visible_only: false,
    });
    let ctl = SplitControl::default();
    let n = |p: &ReshapePreview| match p { ReshapePreview::PivotExpand(p) => p.non_empty_cells * 100 + p.output_rows, _ => unreachable!() };
    let pre = plan_on_snapshot(wb.clone(), 0, false, &req, &ctl).unwrap();
    let out = build_on_snapshot(wb.clone(), 0, false, false, &req, "r", &ctl).unwrap();
    (n(&pre), n(&out.preview))
}

fn split(wb: &Workbook) -> (usize, usize, usize) {
    let run = |wb: &Workbook, sh: &Sheet| {
        let layout = sheet_split::detect_layout(sh, (0, 0)).unwrap();
        let req = SplitRequest {
            layout, by: SplitBy::Rows(100), blanks: BlankKeys::Separate, skip_totals: true, visible_only: false,
            keep_titles: true, keep_formulas: false, keep_footer: true,
        };
        sheet_split::plan_split(sh, &wb.styles, wb.date_system, &req, &SplitControl::default()).unwrap()
    };
    let pre = run(wb, &wb.sheets[0]).data_rows;
    let (book, src) = sheet_split::prepare_source(wb.clone(), 0, false);
    let plan = run(&book, &src);
    let parts = sheet_split::name_parts(&plan, &[0], "", "表", &mut Default::default());
    let out = sheet_split::build_sheets(&src, &plan, &parts, &SplitControl::default()).unwrap();
    (pre, plan.data_rows, has_img(&out[0]))
}

fn slips(wb: &Workbook) -> (usize, usize, usize) {
    let run = |wb: &Workbook, sh: &Sheet| {
        let layout = payslip::detect_layout(sh, &wb.styles, wb.date_system, (0, 0)).unwrap();
        let req = PayslipRequest {
            layout, included_cols: vec![0, 1, 2], banner: None, skip_totals: true, skip_blank_rows: true,
            visible_only: false, keep_formulas: false, spacer_rows: 1, cut_line: false, records_per_page: 0,
            fit_to_width: true, name_col: Some(0), file_template: String::new(),
        };
        payslip::plan_payslip(sh, &wb.styles, wb.date_system, &req, &PayslipControl::default()).unwrap()
    };
    let pre = run(wb, &wb.sheets[0]).record_rows.len();
    let (mut book, src) = sheet_split::prepare_source(wb.clone(), 0, false);
    let plan = run(&book, &src);
    let out = payslip::build_payslip_sheet(&src, &mut book.styles, &plan, "条", &PayslipControl::default()).unwrap();
    (pre, plan.record_rows.len(), has_img(&out))
}

fn merge(wb: &Workbook, mode: MergeMode) -> (usize, usize) {
    let src = [MergeSource { book_label: "a".into(), book_stem: "a".into(), book: wb, sheet_index: 0, is_current_book: false }];
    let out = execute_sources(&src, wb.date_system, &MergeOptions { mode, ..Default::default() }, &SplitControl::default()).unwrap();
    (out.sheets.iter().map(has_img).sum(), out.images.len())
}

fn reopen(wb: &Workbook) -> (usize, usize) {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("s.xlsx");
    sheetcore::xlsx::save(&p, wb).unwrap();
    let back = sheetcore::xlsx::load(&p).unwrap();
    (has_img(&back.sheets[0]), back.cell_images.len())
}

const WPS_CACHE: Option<&str> = Some("=DISPIMG(\"ID_A\",1)");
/// 图片函数在最外层的写法：大小写、空格、前缀、`@`、省略参数、由单元格或表达式给出编号。
const DIRECT: &[&str] = &[
    "_xlfn.DISPIMG(\"ID_A\",1)", "DISPIMG(\"ID_A\",1)", "=DISPIMG(\"ID_A\",1)", "dispimg(\"ID_A\",1)",
    "_XLFN.DISPIMG(\"ID_A\",1)", " DISPIMG( \"ID_A\" , 1 )", "DISPIMG (\"ID_A\",1)", "@DISPIMG(\"ID_A\",1)",
    "DISPIMG(\"ID_A\")", "DISPIMG(\"ID_\"&\"A\",1)", "DISPIMG(A$2,1)",
];
/// 图片函数被别的运算或函数包住的写法。
const WRAPPED: &[&str] = &[
    "+DISPIMG(\"ID_A\",1)", "(DISPIMG(\"ID_A\",1))", "_xlfn.SINGLE(_xlfn.DISPIMG(\"ID_A\",1))",
    "IF(TRUE,DISPIMG(\"ID_A\",1),\"\")", "IFERROR(_xlfn.DISPIMG(\"ID_A\",1),\"\")",
];

fn check(forms: &[&str], cached: Option<&str>, f: impl Fn(&Workbook) -> Result<(), String>) {
    let bad: Vec<_> = forms.iter().filter_map(|x| f(&load_file(x, cached)).err().map(|e| format!("{x}: {e}"))).collect();
    assert!(bad.is_empty(), "\n{}", bad.join("\n"));
}
fn same<T: PartialEq + std::fmt::Debug>(what: &str, got: T, want: T) -> Result<(), String> {
    (got == want).then_some(()).ok_or(format!("{what} 得到 {got:?}，应为 {want:?}"))
}

#[test]
fn direct_forms_with_cached_text_survive_every_tool() {
    check(DIRECT, WPS_CACHE, |wb| {
        let f = wb.sheets[0].formula_of(1, 1).unwrap().to_owned();
        same("显示", cell_images::resolve(wb, 0, 1, 1, &f).is_some(), true)?;
        same("逆透视", unpivot_counts(wb, false), (4, 4))?;
        same("透视展开", pivot_counts(wb), (303, 303))?;
        same("拆分", split(wb), (3, 3, 2))?;
        same("工资条", slips(wb), (3, 3, 2))?;
        same("合并", merge(wb, MergeMode::ByHeaderName), (2, 1))?;
        same("合为多表", merge(wb, MergeMode::CombineAsSheets), (2, 1))?;
        same("另存重开", reopen(wb), (2, 1))
    });
}

#[test]
fn empty_cache_reshape_preview_matches_result() {
    for cached in [Some(""), None] {
        check(DIRECT, cached, |wb| {
            let (pre, out) = unpivot_counts(wb, false);
            same("逆透视预览行数", pre, out)?;
            let (pre, out) = pivot_counts(wb);
            same("透视展开预览", pre, out)
        });
    }
}

#[test]
fn empty_cache_split_keeps_photo_only_rows() {
    check(DIRECT, Some(""), |wb| same("拆分", split(wb).2, 2));
}
#[test]
fn empty_cache_payslip_keeps_photo_only_rows() {
    check(DIRECT, Some(""), |wb| same("工资条", slips(wb).2, 2));
}
#[test]
fn empty_cache_merge_keeps_photo_only_rows() {
    check(DIRECT, Some(""), |wb| same("合并", merge(wb, MergeMode::ByHeaderName).0, 2));
}

#[test]
fn wrapped_forms_are_drawn() {
    check(WRAPPED, WPS_CACHE, |wb| {
        let f = wb.sheets[0].formula_of(1, 1).unwrap().to_owned();
        same("显示", cell_images::resolve(wb, 0, 1, 1, &f).is_some(), true)
    });
}
#[test]
fn wrapped_forms_keep_photo_file_when_sheets_are_combined() {
    check(WRAPPED, WPS_CACHE, |wb| same("公式/图片", merge(wb, MergeMode::CombineAsSheets), (2, 1)));
}
#[test]
fn wrapped_forms_keep_photo_file_when_sheet_is_exported_with_formulas() {
    check(WRAPPED, WPS_CACHE, |wb| {
        let out = build_standalone_workbook(wb, 0, ExportContentMode::PreserveFormulas).unwrap();
        same("公式/图片", (has_img(&out.sheets[0]), out.cell_images.len()), (2, 1))
    });
}
#[test]
fn wrapped_forms_survive_save_and_reopen() {
    check(WRAPPED, WPS_CACHE, |wb| same("公式/图片", reopen(wb), (2, 1)));
}

#[test]
fn room_import_carries_every_referenced_photo() {
    let forms: Vec<&str> = DIRECT.iter().chain(WRAPPED).copied().collect();
    check(&forms, WPS_CACHE, |wb| same("图片", PortableNewSheet::capture(wb, &wb.sheets[0]).cell_images.len(), 1));
}

/// 打开后会先补算的文件不受空缓存影响；手动计算的工作簿和空字符串缓存不补算。
#[test]
fn which_files_open_without_recalculation() {
    let f = "_xlfn.DISPIMG(\"ID_A\",1)";
    let auto = "<calcPr calcId=\"191029\"/>";
    let manual = "<calcPr calcId=\"191029\" calcMode=\"manual\"/>";
    let row = |cached, pr| {
        let wb = load_file_as(f, cached, pr);
        let recalc = !wb.calc_manual && wb.calc_pending;
        (recalc, unpivot_counts(&wb, recalc))
    };
    for (name, pr) in [("自动", auto), ("手动", manual)] {
        for (c, cached) in [("无 <v>", None), ("空 <v>", Some("")), ("WPS 文本", WPS_CACHE)] {
            println!("{name} {c}: (补算, (预览, 结果)) = {:?}", row(cached, pr));
        }
    }
}
