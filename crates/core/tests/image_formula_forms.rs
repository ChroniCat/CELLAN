//! 图片单元格公式的各种写法：识别、预览与结果是否一致、图片是否保留。
use sheetcore::cell_images::{self, CellImage};
use sheetcore::merge_tables::{MergeMode, MergeOptions, MergeSource, execute_sources, preview_sources};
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
        let name = e.name().unwrap().into_owned();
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

fn photo(byte: u8) -> CellImage {
    CellImage { data: Arc::new([PNG, &[byte]].concat()), ext: "png".into(), alt: "图片".into(), width: 1, height: 1 }
}
fn put(wb: &mut Workbook, r: u32, c: u32, text: &str) {
    wb.sheets[0].set(r, c, Cell { value: Value::text(text), formula: None });
}
fn put_formula(wb: &mut Workbook, r: u32, c: u32, text: &str, formula: &str) {
    wb.sheets[0].set(r, c, Cell { value: Value::text(text), formula: Some(formula.into()) });
}
fn source(book: &Workbook) -> MergeSource<'_> {
    MergeSource { book_label: "a".into(), book_stem: "a".into(), book, sheet_index: 0, is_current_book: false }
}
fn shown(wb: &Workbook, formula: &str) -> Option<String> {
    cell_images::resolve(wb, 0, 9, 9, formula).map(|spec| spec.source)
}

/// 图片取自条件选中的那一支；条件不成立、结果是文字或数组时不显示图片。
#[test]
fn nested_formula_shows_the_selected_picture() {
    let mut wb = Workbook::new_blank();
    for (id, byte) in [("A", 1), ("B", 2)] {
        wb.cell_images.insert(id.into(), photo(byte));
    }
    put(&mut wb, 0, 0, "是");
    put_formula(&mut wb, 1, 0, "是", "A1");
    for (formula, want) in [
        ("=IF(A1=\"是\",DISPIMG(\"A\",1),DISPIMG(\"B\",1))", Some("A")),
        ("=IF($A$2=\"否\",DISPIMG(\"A\",1),DISPIMG(\"B\",1))", Some("B")),
        ("=IF(A1=\"否\",DISPIMG(\"A\",1))", None),
        ("=IF(A1=\"否\",DISPIMG(\"A\",1),\"无图\")", None),
        ("=IF({1,0},DISPIMG(\"A\",1),DISPIMG(\"B\",1))", None),
        ("=IF(ROW()=10,DISPIMG(\"A\",1),\"\")", Some("A")),
        ("=IFERROR(DISPIMG(\"丢失\",1),DISPIMG(\"B\",1))", Some("B")),
        ("=IFERROR(DISPIMG(\"A\",1),DISPIMG(\"B\",1))", Some("A")),
        ("=IFNA(NA(),DISPIMG(\"B\",1))", Some("B")),
        ("=IFNA(1/0,DISPIMG(\"B\",1))", None),
        ("=_xlfn.IFS(A1=\"否\",1,TRUE,DISPIMG(\"B\",1))", Some("B")),
        ("=SWITCH(A1,\"否\",DISPIMG(\"A\",1),\"是\",DISPIMG(\"B\",1))", Some("B")),
        ("=SWITCH(A1,\"否\",DISPIMG(\"A\",1),DISPIMG(\"B\",1))", Some("B")),
        ("=CHOOSE(2,DISPIMG(\"A\",1),DISPIMG(\"B\",1))", Some("B")),
        ("=CHOOSE(3,DISPIMG(\"A\",1),DISPIMG(\"B\",1))", None),
        ("=LET(p,DISPIMG(\"A\",1),q,\"B\",IF(A1=\"否\",p,DISPIMG(q,1)))", Some("B")),
        ("=LET(p,DISPIMG(\"A\",1),IF(A1=\"是\",p,\"\"))", Some("A")),
        ("=IF(TRUE,IFERROR(+(DISPIMG(\"A\",1)),\"\"),\"\")", Some("A")),
        ("=-DISPIMG(\"A\",1)", None),
        ("=DISPIMG(\"A\",1)&\"\"", Some("A")),
        ("=DISPIMG(\"A\",1)&\"号\"", None),
        ("=LEN(DISPIMG(\"A\",1))", None),
        ("=\"DISPIMG(\"\"A\"\",1)\"", None),
        ("=IF(TRUE,IMAGE(\"https://example.invalid/a.png\"),\"\")", Some("https://example.invalid/a.png")),
        ("=IF(TRUE,IMAGE(\"http://example.invalid/a.png\"),\"\")", None),
    ] {
        assert_eq!(shown(&wb, formula).as_deref(), want, "{formula}");
    }
}

#[test]
fn image_function_screen_ignores_strings_and_similar_names() {
    use cell_images::{calls_image_function, is_direct_image_formula};
    for f in ["=IMAGE(A1)", "=_xlfn._xlws.image (A1)", "=IF(A1,dispimg(\"x\",1),\"\")", "=\"a\"&DISPIMG(A1)", "=+IMAGE(A1)"] {
        assert!(calls_image_function(f), "{f}");
    }
    for f in ["", "=SUM(A1:A9)", "=MYIMAGE(A1)", "=IMAGE_2(A1)", "=\"IMAGE(1)\"", "=IMAGE+(A1)", "=图IMAGE(A1)", "=IMAGE"] {
        assert!(!calls_image_function(f), "{f}");
    }
    assert!(is_direct_image_formula("=@_xlfn.DISPIMG(\"x\",1)"));
    assert!(!is_direct_image_formula("=IF(A1,DISPIMG(\"x\",1),\"\")"));
}

/// 合为多表后公式仍可重新选图：两支的图片都要带走。编号撞上另一张图片时不能显示成别人的图。
#[test]
fn combined_sheets_keep_live_formulas_and_never_swap_photos() {
    let mut a = Workbook::new_blank();
    a.cell_images.insert("X".into(), photo(1));
    a.cell_images.insert("Y".into(), photo(2));
    put(&mut a, 0, 0, "是");
    let live = "=IF(A1=\"是\",DISPIMG(\"X\",1),DISPIMG(\"Y\",1))";
    put_formula(&mut a, 0, 1, "图片", live);
    let mut b = Workbook::new_blank();
    b.cell_images.insert("X".into(), photo(3));
    put(&mut b, 0, 0, "是");
    put_formula(&mut b, 0, 1, "图片", "=IF(A1=\"是\",DISPIMG(\"X\",1),\"\")");
    put_formula(&mut b, 0, 2, "无", "=IF(A1=\"否\",DISPIMG(\"X\",1),\"无\")");
    let opts = MergeOptions { mode: MergeMode::CombineAsSheets, ..Default::default() };
    let out = execute_sources(&[source(&a), source(&b)], a.date_system, &opts, &SplitControl::default()).unwrap();
    assert_eq!(out.sheets[0].formula_of(0, 1), Some(live));
    assert_eq!((out.images.get("X"), out.images.get("Y")), (Some(&photo(1)), Some(&photo(2))));
    assert_eq!(out.sheets[1].formula_of(0, 1), Some("_xlfn.DISPIMG(\"X_1\",1)"));
    assert_eq!(out.images.get("X_1"), Some(&photo(3)));
    assert_eq!((out.sheets[1].formula_of(0, 2), out.sheets[1].value(0, 2)), (None, Value::text("无")));
}

/// 导出单表时，条件引用别的表的图片公式要固化成图片，不能只剩文字。
#[test]
fn exported_sheet_freezes_pictures_that_depend_on_other_sheets() {
    let mut wb = Workbook::new_blank();
    wb.cell_images.insert("X".into(), photo(1));
    let mut other = Sheet::new("参数");
    other.set(0, 0, Cell { value: Value::Number(1.0), formula: None });
    wb.sheets.push(other);
    put_formula(&mut wb, 0, 0, "图片", "=IF(参数!A1=1,DISPIMG(\"X\",1),\"\")");
    for mode in [ExportContentMode::PreserveFormulas, ExportContentMode::ValuesOnly] {
        let out = build_standalone_workbook(&wb, 0, mode).unwrap();
        assert_eq!(out.sheets[0].formula_of(0, 0), Some("_xlfn.DISPIMG(\"X\",1)"));
        assert_eq!(out.cell_images.len(), 1);
    }
}

/// 文字相同、图片不同的两行不是重复行；预览和结果要给出同样的行数。
#[test]
fn merge_preview_counts_match_result_with_photos() {
    let mut wb = Workbook::new_blank();
    for (id, byte) in [("X", 1), ("Y", 2)] {
        wb.cell_images.insert(id.into(), photo(byte));
    }
    for (c, t) in ["姓名", "照片"].iter().enumerate() {
        put(&mut wb, 0, c as u32, t);
    }
    for (r, id, cached) in [(1, "X", "图片"), (2, "Y", "图片"), (3, "X", "图片")] {
        put(&mut wb, r, 0, "张三");
        put_formula(&mut wb, r, 1, cached, &format!("=DISPIMG(\"{id}\",1)"));
    }
    put_formula(&mut wb, 4, 1, "", "=DISPIMG(\"Y\",1)");
    for mode in [MergeMode::ByHeaderName, MergeMode::ByColumnPosition] {
        for deduplicate_rows in [false, true] {
            let opts = MergeOptions { mode, deduplicate_rows, include_source_cols: false, ..Default::default() };
            let ctl = SplitControl::default();
            let pre = preview_sources(&[source(&wb)], wb.date_system, &opts, &ctl).unwrap();
            let out = execute_sources(&[source(&wb)], wb.date_system, &opts, &ctl).unwrap();
            assert_eq!(out.total_rows, if deduplicate_rows { 3 } else { 4 });
            assert_eq!((pre.estimated_rows, pre.skipped_duplicates), (out.total_rows, out.skipped_duplicates));
        }
    }
}

/// 打开后会先补算的文件不受空缓存影响；手动计算的工作簿和空字符串缓存不补算。
#[test]
fn reshape_preview_matches_result_for_every_calculation_setting() {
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
            let (recalc, counts) = row(cached, pr);
            assert_eq!(recalc, name == "自动" && cached.is_none(), "{name} {c}");
            assert_eq!(counts, (4, 4), "{name} {c}");
        }
    }
}

/// 向下填充后存成共享公式的图片公式，每一行都按自己的行取条件。
#[test]
fn shared_nested_formulas_resolve_per_row() {
    let dir = tempfile::tempdir().unwrap();
    let (src, path) = (dir.path().join("a.xlsx"), dir.path().join("b.xlsx"));
    let mut wb = Workbook::new_blank();
    wb.cell_images.insert("A".into(), photo(1));
    put_formula(&mut wb, 0, 3, "图", "=DISPIMG(\"A\",1)");
    sheetcore::xlsx::save(&src, &wb).unwrap();
    let sheet = r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1"><v>1</v></c><c r="B1" t="str"><f t="shared" ref="B1:B3" si="0">IF(A1=1,_xlfn.DISPIMG("A",1),"")</f><v>图</v></c></row><row r="2"><c r="A2"><v>0</v></c><c r="B2" t="str"><f t="shared" si="0"/><v></v></c></row><row r="3"><c r="A3"><v>1</v></c><c r="B3" t="str"><f t="shared" si="0"/><v>图</v></c></row></sheetData></worksheet>"#;
    let mut zin = zip::ZipArchive::new(std::fs::File::open(&src).unwrap()).unwrap();
    let mut zout = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
    for i in 0..zin.len() {
        let mut e = zin.by_index(i).unwrap();
        let name = e.name().unwrap().into_owned();
        let mut body = Vec::new();
        e.read_to_end(&mut body).unwrap();
        if name.starts_with("xl/worksheets/sheet") {
            body = sheet.as_bytes().to_vec();
        }
        zout.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
        zout.write_all(&body).unwrap();
    }
    zout.finish().unwrap();
    let wb = sheetcore::xlsx::load(&path).unwrap();
    let mut images = cell_images::ImageResolver::new(&wb);
    let drawn: Vec<bool> = (0..3)
        .map(|r| images.resolve(0, r, 1, wb.sheets[0].formula_of(r, 1).unwrap()).is_some())
        .collect();
    assert_eq!(drawn, [true, false, true]);
}

/// 第 1 张表：A 列编号，B 列照片，C 列说明；第 4 行的照片套在 IF 里，第 5 行没有照片。
fn directory() -> Workbook {
    let mut wb = Workbook::new_blank();
    for (r, id) in ["A", "B", "C"].into_iter().enumerate() {
        let r = r as u32 + 1;
        wb.cell_images.insert(id.into(), CellImage { alt: format!("照片{id}"), ..photo(r as u8) });
        put(&mut wb, r, 0, &format!("工号{r}"));
        put(&mut wb, r, 2, &format!("说明{r}"));
        let formula = if r == 3 { "=IF(TRUE,DISPIMG(\"C\",1),\"\")".to_owned() } else { format!("=DISPIMG(\"{id}\",1)") };
        put_formula(&mut wb, r, 1, &format!("照片{id}"), &formula);
    }
    put(&mut wb, 0, 0, "工号");
    put(&mut wb, 0, 1, "照片");
    put(&mut wb, 4, 0, "工号4");
    put(&mut wb, 4, 1, "暂无");
    wb.sheets[0].name = "名册".into();
    wb.sheets.push(Sheet::new("查询"));
    wb
}

/// 在「查询」表里算出公式，返回画面上应显示的图片编号。
fn referenced(wb: &mut Workbook, formula: &str) -> Option<String> {
    wb.sheets[1].set(0, 1, Cell { value: Value::Empty, formula: Some(formula.into()) });
    sheetcore::formula::recalc_all_force(wb);
    cell_images::resolve(wb, 1, 0, 1, formula).map(|spec| spec.source)
}

/// 引用或查到图片格时，显示那一格的图片；查到文字、查不到或拼接后的文字不显示图片。
#[test]
fn references_and_lookups_show_the_picture_they_return() {
    let mut wb = directory();
    wb.names.push(("当前照片".into(), None, "INDEX(名册!$B:$B,MATCH(查询!$A$1,名册!$A:$A,0))".into()));
    wb.sheets[1].set(0, 0, Cell { value: Value::text("工号2"), formula: None });
    let cases: &[(&str, Option<&str>)] = &[
        ("=名册!B2", Some("A")),
        ("='名册'!$B$4", Some("C")),
        ("=+名册!B3", Some("B")),
        ("=名册!C2", None),
        ("=名册!B5", None),
        ("=名册!B99", None),
        ("=INDEX(名册!B2:B4,2)", Some("B")),
        ("=INDEX(名册!A:C,MATCH(A1,名册!A:A,0),2)", Some("B")),
        ("=VLOOKUP(A1,名册!A:C,2,FALSE)", Some("B")),
        ("=VLOOKUP(\"工号4\",名册!A:C,2,0)", None),
        ("=VLOOKUP(A1,名册!A:C,3,FALSE)", None),
        ("=VLOOKUP(\"没有\",名册!A:C,2,FALSE)", None),
        ("=VLOOKUP(\"工号1*\",名册!A2:C5,2,)", Some("A")),
        ("=VLOOKUP(\"工号3\",名册!A2:B5,2)", Some("C")),
        ("=IFERROR(VLOOKUP(A1,名册!A:C,2,FALSE),\"\")", Some("B")),
        ("=IFERROR(VLOOKUP(\"没有\",名册!A:C,2,FALSE),名册!B2)", Some("A")),
        ("=VLOOKUP(\"说明3\",IF({1,0},名册!C2:C5,名册!B2:B5),2,0)", Some("C")),
        ("=VLOOKUP(\"说明3\",CHOOSE({1,2},名册!C2:C5,名册!B2:B5),2,0)", Some("C")),
        ("=HLOOKUP(\"照片\",名册!A1:C5,3,FALSE)", Some("B")),
        ("=LOOKUP(A1,名册!A2:A5,名册!B2:B5)", Some("B")),
        ("=LOOKUP(1,0/(名册!A2:A5=A1),名册!B2:B5)", Some("B")),
        ("=XLOOKUP(A1,名册!A:A,名册!B:B)", Some("B")),
        ("=OFFSET(名册!B1,1,0)", Some("A")),
        ("=INDIRECT(\"名册!B\"&3)", Some("B")),
        ("=当前照片", Some("B")),
        ("=IF(A1=\"工号2\",名册!B2,\"\")", Some("A")),
        ("=IF(A1=\"\",名册!B2,\"\")", None),
        ("=LET(p,名册!B2,q,名册!B3,IF(A1=\"\",p,q))", Some("B")),
        ("=名册!B2&\"号\"", None),
        ("=VLOOKUP(A1,名册!A:C,2,FALSE)&\"\"", Some("B")),
        ("=T(名册!B2)", Some("A")),
        ("=LEN(名册!B2)", None),
    ];
    for (formula, want) in cases {
        assert_eq!(referenced(&mut wb, formula).as_deref(), *want, "{formula}");
    }
    // WPS 保存的文件里，缓存文字是图片公式本身；打开后还没重算也要能显示。
    let f = "=VLOOKUP(A1,名册!A:C,2,FALSE)";
    wb.sheets[1].set(0, 1, Cell { value: Value::text("=DISPIMG(\"B\",1)"), formula: Some(f.into()) });
    assert_eq!(cell_images::resolve(&wb, 1, 0, 1, f).map(|s| s.source).as_deref(), Some("B"));
}

/// 图片可以经过几格引用再显示；循环引用和很长的引用链要及时停下。
#[test]
fn picture_references_follow_chains_and_stop_on_cycles() {
    let mut wb = directory();
    for r in 1..2000u32 {
        wb.sheets[1].set(r, 0, Cell { value: Value::text("照片A"), formula: Some(if r == 1 { "=名册!B2".into() } else { format!("=A{r}").into() }) });
    }
    assert_eq!(cell_images::resolve(&wb, 1, 9, 0, "=A9").map(|s| s.source).as_deref(), Some("A"));
    assert!(cell_images::resolve(&wb, 1, 1999, 0, "=A1999").is_none());
    for (r, f) in [(0, "=LET(a,D2,b,D2,a)"), (1, "=LET(a,D1,b,D1,b)")] {
        wb.sheets[1].set(r, 3, Cell { value: Value::text("照片A"), formula: Some(f.into()) });
    }
    assert!(cell_images::resolve(&wb, 1, 0, 3, "=LET(a,D2,b,D2,a)").is_none());
}

/// 拆分、工资条等工具输出的是当前画面，引用来的图片也要带走；合为多表时本表内的引用仍是公式。
#[test]
fn table_tools_carry_referenced_pictures() {
    let mut wb = directory();
    put(&mut wb, 0, 3, "副本");
    put_formula(&mut wb, 1, 3, "照片A", "=B2");
    put_formula(&mut wb, 2, 3, "照片A", "=VLOOKUP(\"工号1\",A:B,2,0)");
    let opts = |mode| MergeOptions { mode, ..Default::default() };
    let ctl = SplitControl::default();
    let out = execute_sources(&[source(&wb)], wb.date_system, &opts(MergeMode::ByHeaderName), &ctl).unwrap();
    let col = (0..10).find(|&c| out.sheets[0].value(0, c) == Value::text("副本")).unwrap();
    for r in [1, 2] {
        assert_eq!(out.sheets[0].formula_of(r, col), Some("_xlfn.DISPIMG(\"A\",1)"));
    }
    let out = execute_sources(&[source(&wb)], wb.date_system, &opts(MergeMode::CombineAsSheets), &ctl).unwrap();
    assert_eq!(out.sheets[0].formula_of(1, 3), Some("=B2"));
    assert_eq!(out.images.len(), 3);

    let mut query = directory();
    query.sheets[1].set(0, 0, Cell { value: Value::text("照片B"), formula: Some("=名册!B3".into()) });
    for mode in [ExportContentMode::PreserveFormulas, ExportContentMode::ValuesOnly] {
        let out = build_standalone_workbook(&query, 1, mode).unwrap();
        assert_eq!(out.sheets[0].formula_of(0, 0), Some("_xlfn.DISPIMG(\"B\",1)"));
        assert_eq!(out.cell_images.keys().collect::<Vec<_>>(), ["B"]);
    }
}
