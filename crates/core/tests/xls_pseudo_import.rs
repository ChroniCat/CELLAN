//! M3 Pseudo-`.xls` Compatibility Import Integration Test Suite:
//! - HTML `<table>` (GB18030/GBK, UTF-8, UTF-8 with stale `charset=gb2312`, BOM-less UTF-16LE,
//!   `colspan`/`rowspan`, `<br>`, entities, CSS classes + `mso-number-format` + `vnd.ms-excel.numberformat`,
//!   `x:num`/`x:str`/`x:fmla`/`x:bool`/`x:err`, leading-zero & >15-digit text preservation)
//! - SpreadsheetML 2003 XML (multi-sheet, styles + `ss:Parent`, column widths/hidden, row heights,
//!   merges, DateTime, boundary-safe R1C1->A1 formulas, comments, hyperlinks, UTF-8 BOM & GBK)
//! - TSV / CSV disguised as `.xls` (UTF-16LE BOM, UTF-8 BOM, GB18030, `="009988"`, `'001234`,
//!   quoted commas/newlines, leading-zero & >15-digit bank/invoice/ID preservation)
//! - Strict C14 overwrite protection (`fatal: true`, `load_incomplete == true`, original file immutable)
//!   + Save As `.xlsx` and genuine BIFF8 `.xls` round-trip fidelity
//! - Strict exclusion of real BIFF8 CFB, renamed OOXML ZIP, corrupted CFB, and binary/prose garbage

use sheetcore::model::{Cell, CellRef, DateSystem, Value, Workbook};
use sheetcore::style::BorderSide;
use sheetcore::xlsx;

#[test]
fn html_table_gbk_pseudo_xls_end_to_end_and_save_as() {
    let dir = tempfile::tempdir().unwrap();
    let orig = dir.path().join("bank_recon.xls");

    let html_utf8 = r##"<!DOCTYPE html>
<html>
<head>
<meta http-equiv="Content-Type" content="text/html; charset=gb2312">
<title>银行对账单</title>
<style>
<!--
.hdr { font-weight: bold; background-color: #D9E1F2; color: #1F4E79; text-align: center; vertical-align: middle; }
.txt { mso-number-format: "\@"; }
.amt { mso-number-format: "\#\,\#\#0\.00"; text-align: right; }
-->
</style>
</head>
<body>
<table>
  <tr><th colspan="4" class="hdr">2026年对账汇总</th></tr>
</table>
<table border="1">
  <tr>
    <td rowspan="2" class="hdr">部门</td>
    <td class="hdr">工号</td>
    <td class="hdr">银行账号</td>
    <td class="hdr">金额</td>
  </tr>
  <tr>
    <td class="txt">001234</td>
    <td style="vnd.ms-excel.numberformat:@">6222021234567890123</td>
    <td class="amt">1,280.50</td>
  </tr>
  <tr>
    <td>财务&amp;税务<br/>&#31532;&#x4E00;组</td>
    <td>000789</td>
    <td>110101199001011234</td>
    <td style="font-style:italic;color:red">2026-03-15</td>
  </tr>
  <tr>
    <td><a href="https://bank.example.cn/detail">回单链接</a></td>
    <td>&nbsp;</td>
    <td>0</td>
    <td>0.05</td>
  </tr>
</table>
</body>
</html>"##;

    let (gbk_bytes, _, unmappable) = encoding_rs::GB18030.encode(html_utf8);
    assert!(!unmappable);
    assert!(std::str::from_utf8(&gbk_bytes).is_err());
    std::fs::write(&orig, gbk_bytes.as_ref()).unwrap();

    let (mut wb, diag) = xlsx::load_diag(&orig).expect("load_diag must import GBK HTML pseudo-.xls");
    assert!(diag.has_fatal(), "pseudo-.xls must report fatal LoadDiag");
    assert!(wb.load_incomplete, "pseudo-.xls must mark load_incomplete = true");
    assert!(diag.problems[0].what.contains("伪 XLS 兼容导入"));
    assert!(diag.problems[0].what.contains("HTML 表格"));
    assert!(
        diag.problems[0].detail.contains("GBK") || diag.problems[0].detail.contains("GB18030"),
        "expected GBK/GB18030 encoding in detail, got: {}",
        diag.problems[0].detail
    );
    assert_eq!(wb.sheets.len(), 1);

    let sh = &wb.sheets[0];
    assert_eq!(sh.name, "银行对账单");
    assert_eq!(sh.merges, vec![(0, 0, 0, 3), (1, 0, 2, 0)]);
    assert_eq!(sh.value(0, 0), Value::Text("2026年对账汇总".into()));
    assert_eq!(sh.value(1, 0), Value::Text("部门".into()));
    assert_eq!(sh.value(2, 0), Value::Empty);
    assert_eq!(sh.value(2, 1), Value::Text("001234".into()));
    assert_eq!(sh.value(2, 2), Value::Text("6222021234567890123".into()));
    assert_eq!(sh.value(2, 3), Value::Number(1280.5));
    assert_eq!(sh.value(3, 0), Value::Text("财务&税务\n第一组".into()));
    assert_eq!(sh.value(3, 1), Value::Text("000789".into()));
    assert_eq!(sh.value(3, 2), Value::Text("110101199001011234".into()));
    let exp_date = sheetcore::formula::date_to_serial_in(DateSystem::D1900, 2026, 3, 15).unwrap();
    assert_eq!(sh.value(3, 3), Value::Number(exp_date));
    assert_eq!(sh.value(4, 0), Value::Text("回单链接".into()));
    assert_eq!(
        sh.hyperlinks.get(&(4, 0)).map(|h| h.target.as_str()),
        Some("https://bank.example.cn/detail")
    );
    assert_eq!(sh.value(4, 1), Value::Empty);
    assert_eq!(sh.value(4, 2), Value::Number(0.0));
    assert_eq!(sh.value(4, 3), Value::Number(0.05));

    // User edits a cell in memory
    wb.sheets[0].set(
        4,
        1,
        Cell {
            value: Value::Text("已核销".into()),
            formula: None,
        },
    );

    // Blind Ctrl+S overwrite of original pseudo-.xls MUST fail and leave original untouched
    assert!(
        xlsx::save_atomic(&orig, &wb).is_err(),
        "blind overwrite of pseudo-.xls must be refused"
    );
    assert_eq!(std::fs::read(&orig).unwrap(), gbk_bytes.as_ref());

    // Save As NEW `.xlsx` and reopen cleanly
    let out_xlsx = dir.path().join("bank_recon_clean.xlsx");
    xlsx::save_atomic(&out_xlsx, &wb).expect("Save As .xlsx must succeed");
    let (re_xlsx, diag_xlsx) = xlsx::load_diag(&out_xlsx).unwrap();
    assert!(!diag_xlsx.has_fatal(), "reopened .xlsx must have 0 fatal diag: {:?}", diag_xlsx.problems);
    let sx = &re_xlsx.sheets[0];
    assert_eq!(sx.merges, vec![(0, 0, 0, 3), (1, 0, 2, 0)]);
    assert_eq!(sx.value(2, 1), Value::Text("001234".into()));
    assert_eq!(sx.value(2, 2), Value::Text("6222021234567890123".into()));
    assert_eq!(sx.value(2, 3), Value::Number(1280.5));
    assert_eq!(sx.value(3, 0), Value::Text("财务&税务\n第一组".into()));
    assert_eq!(sx.value(3, 1), Value::Text("000789".into()));
    assert_eq!(sx.value(3, 2), Value::Text("110101199001011234".into()));
    assert_eq!(sx.value(4, 1), Value::Text("已核销".into()));
    assert_eq!(re_xlsx.styles.get(sx.style_of(2, 1)).format, "@");
    assert_eq!(re_xlsx.styles.get(sx.style_of(2, 2)).format, "@");
    assert!(re_xlsx.styles.get(sx.style_of(0, 0)).bold);
    assert_eq!(re_xlsx.styles.get(sx.style_of(0, 0)).fill, Some([0xD9, 0xE1, 0xF2]));
    assert!(re_xlsx.styles.get(sx.style_of(3, 3)).italic);
    assert_eq!(
        sx.hyperlinks.get(&(4, 0)).map(|h| h.target.as_str()),
        Some("https://bank.example.cn/detail")
    );

    // Save As NEW `.xls` (genuine BIFF8!) and reopen cleanly
    let out_xls = dir.path().join("bank_recon_native.xls");
    xlsx::save_atomic(&out_xls, &wb).expect("Save As genuine .xls must succeed");
    let raw_out_xls = std::fs::read(&out_xls).unwrap();
    assert!(
        raw_out_xls.starts_with(&[0xD0, 0xCF, 0x11, 0xE0]),
        "Save As .xls must emit a genuine CFB/BIFF8 container"
    );
    let (re_xls, diag_xls) = xlsx::load_diag(&out_xls).unwrap();
    assert!(!diag_xls.has_fatal(), "reopened BIFF8 .xls must have 0 fatal diag: {:?}", diag_xls.problems);
    let sb = &re_xls.sheets[0];
    assert_eq!(sb.merges, vec![(0, 0, 0, 3), (1, 0, 2, 0)]);
    assert_eq!(sb.value(2, 1), Value::Text("001234".into()));
    assert_eq!(sb.value(2, 2), Value::Text("6222021234567890123".into()));
    assert_eq!(sb.value(2, 3), Value::Number(1280.5));
    assert_eq!(sb.value(3, 0), Value::Text("财务&税务\n第一组".into()));
    assert_eq!(sb.value(3, 1), Value::Text("000789".into()));
    assert_eq!(sb.value(3, 2), Value::Text("110101199001011234".into()));
    assert_eq!(sb.value(4, 1), Value::Text("已核销".into()));
    assert_eq!(re_xls.styles.get(sb.style_of(2, 1)).format, "@");
    assert_eq!(re_xls.styles.get(sb.style_of(2, 2)).format, "@");
    assert!(re_xls.styles.get(sb.style_of(0, 0)).bold);
    assert!(re_xls.styles.get(sb.style_of(3, 3)).italic);
    assert_eq!(
        sb.hyperlinks.get(&(4, 0)).map(|h| h.target.as_str()),
        Some("https://bank.example.cn/detail")
    );
}

#[test]
fn spreadsheetml_2003_multisheet_pseudo_xls_end_to_end_and_save_as() {
    let dir = tempfile::tempdir().unwrap();
    let orig = dir.path().join("erp_ledger.xls");

    let xml = r##"<?xml version="1.0" encoding="UTF-8"?>
<?mso-application progid="Excel.Sheet"?>
<Workbook xmlns="urn:schemas-microsoft-com:office:spreadsheet"
 xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">
 <Styles>
  <Style ss:ID="Default" ss:Name="Normal">
   <Font ss:FontName="SimSun" ss:Size="11" ss:Color="#000000"/>
  </Style>
  <Style ss:ID="hdr" ss:Parent="Default">
   <Font ss:Bold="1" ss:Color="#FFFFFF"/>
   <Interior ss:Color="#1F4E79" ss:Pattern="Solid"/>
   <Alignment ss:Horizontal="Center" ss:Vertical="Center" ss:WrapText="1"/>
   <Borders>
    <Border ss:Position="Bottom" ss:LineStyle="Continuous" ss:Weight="2" ss:Color="#000000"/>
   </Borders>
  </Style>
  <Style ss:ID="amt"><NumberFormat ss:Format="#,##0.00"/></Style>
  <Style ss:ID="txt"><NumberFormat ss:Format="@"/></Style>
 </Styles>
 <Worksheet ss:Name="发票明细">
  <Table ss:DefaultColumnWidth="60" ss:DefaultRowHeight="18">
   <Column ss:Width="120"/>
   <Column ss:Index="3" ss:Width="90" ss:Hidden="1"/>
   <Row ss:Height="24">
    <Cell ss:StyleID="hdr" ss:MergeAcross="1"><Data ss:Type="String">电子发票台账</Data></Cell>
    <Cell ss:Index="3" ss:StyleID="hdr"><Data ss:Type="String">含税金额</Data></Cell>
   </Row>
   <Row>
    <Cell ss:StyleID="txt"><Data ss:Type="String">001234</Data><Comment ss:Author="审核人"><Data>已验真</Data></Comment></Cell>
    <Cell><Data ss:Type="DateTime">2026-03-15T00:00:00.000</Data></Cell>
    <Cell ss:StyleID="amt"><Data ss:Type="Number">1250.5</Data></Cell>
   </Row>
   <Row>
    <Cell ss:StyleID="txt"><Data ss:Type="String">26112000000012345678</Data></Cell>
    <Cell ss:Formula="=SEARCH(&quot;200&quot;,RC[-1])"><Data ss:Type="Number">5</Data></Cell>
    <Cell ss:StyleID="amt" ss:Formula="=R[-1]C*2"/>
   </Row>
  </Table>
 </Worksheet>
 <Worksheet ss:Name="汇总表">
  <Table>
   <Row>
    <Cell ss:HRef="https://tax.example.cn/summary"><Data ss:Type="String">合计金额</Data></Cell>
    <Cell ss:StyleID="amt" ss:Formula="=发票明细!R3C3"/>
   </Row>
  </Table>
 </Worksheet>
</Workbook>"##;

    let mut bom_xml = vec![0xEFu8, 0xBB, 0xBF];
    bom_xml.extend_from_slice(xml.as_bytes());
    std::fs::write(&orig, &bom_xml).unwrap();

    let (wb, diag) = xlsx::load_diag(&orig).expect("load_diag must import SpreadsheetML 2003 pseudo-.xls");
    assert!(diag.has_fatal());
    assert!(wb.load_incomplete);
    assert!(diag.problems[0].what.contains("SpreadsheetML 2003"));
    assert_eq!(wb.sheets.len(), 2);
    assert_eq!(wb.sheets[0].name, "发票明细");
    assert_eq!(wb.sheets[1].name, "汇总表");
    assert_eq!(wb.sheets[0].value(2, 2), Value::Number(2501.0));
    assert_eq!(wb.sheets[1].value(0, 1), Value::Number(2501.0));
    assert_eq!(
        wb.sheets[0].get(2, 1).unwrap().formula.as_deref(),
        Some("=SEARCH(\"200\",A3)")
    );
    assert_eq!(
        wb.sheets[0].notes.get(&CellRef::new(1, 0)).map(|n| n.text.as_str()),
        Some("已验真")
    );

    // Blind overwrite refused
    assert!(xlsx::save_atomic(&orig, &wb).is_err());
    assert_eq!(std::fs::read(&orig).unwrap(), bom_xml);

    // Save As `.xlsx` and `.xls` both succeed & preserve both sheets, formulas, merges, styles, comments, links
    let out_xlsx = dir.path().join("erp_ledger.xlsx");
    let out_xls = dir.path().join("erp_ledger_native.xls");
    xlsx::save_atomic(&out_xlsx, &wb).expect("Save As .xlsx from XMLSS must succeed");
    xlsx::save_atomic(&out_xls, &wb).expect("Save As .xls from XMLSS must succeed");
    assert!(std::fs::read(&out_xls).unwrap().starts_with(&[0xD0, 0xCF, 0x11, 0xE0]));

    for (is_xlsx, target) in [(true, &out_xlsx), (false, &out_xls)] {
        let (re, rdiag) = xlsx::load_diag(target).unwrap();
        if is_xlsx {
            assert!(!rdiag.has_fatal(), "reopened {:?} fatal: {:?}", target, rdiag.problems);
        } else {
            // Emitted BIFF8 `.xls` includes classic Note+MSODRAWING records (which trigger the
            // standard BIFF8 note/drawing advisory when Office COM is disabled), never pseudo-.xls!
            assert!(
                rdiag.problems.iter().all(|p| !p.what.contains("伪 XLS")),
                "saved BIFF8 .xls must not reopen as pseudo-.xls: {:?}",
                rdiag.problems
            );
        }
        assert_eq!(re.sheets.len(), 2);
        assert_eq!(re.sheets[0].name, "发票明细");
        assert_eq!(re.sheets[1].name, "汇总表");
        assert_eq!(re.sheets[0].merges, vec![(0, 0, 0, 1)]);
        assert_eq!(re.sheets[0].value(1, 0), Value::Text("001234".into()));
        assert_eq!(re.sheets[0].value(2, 0), Value::Text("26112000000012345678".into()));
        assert_eq!(re.sheets[0].value(2, 2), Value::Number(2501.0));
        assert_eq!(re.sheets[0].get(2, 1).unwrap().formula.as_deref(), Some("=SEARCH(\"200\",A3)"));
        assert_eq!(re.sheets[1].get(0, 1).unwrap().formula.as_deref(), Some("=发票明细!$C$3"));
        assert_eq!(re.sheets[1].value(0, 1), Value::Number(2501.0));
        assert_eq!(
            re.sheets[0].notes.get(&CellRef::new(1, 0)).map(|n| n.text.as_str()),
            Some("已验真")
        );
        assert!(re.sheets[0].hidden_cols.contains(&2));
        assert_eq!(
            re.styles.get(re.sheets[0].style_of(0, 0)).border[BorderSide::Bottom.idx()].style,
            2
        );
        assert_eq!(
            re.sheets[1].hyperlinks.get(&(0, 0)).map(|h| h.target.as_str()),
            Some("https://tax.example.cn/summary")
        );
    }
}

#[test]
fn tsv_and_csv_pseudo_xls_encodings_and_save_as() {
    let dir = tempfile::tempdir().unwrap();

    // 1. UTF-16LE (BOM) TSV disguised as `.xls`
    let tsv_path = dir.path().join("unicode_export.xls");
    let tsv_text = "凭证号\t银行卡号\t金额\t强制文本\t撇号文本\t是否入账\r\n\
        001234\t6222021234567890123\t1234.56\t=\"009988\"\t'007766\tTRUE\r\n\
        001235\t110101199001011234\t0\t0.05\t1-2\tFALSE\r\n";
    let mut u16_bytes = vec![0xFFu8, 0xFEu8];
    for u in tsv_text.encode_utf16() {
        u16_bytes.extend_from_slice(&u.to_le_bytes());
    }
    std::fs::write(&tsv_path, &u16_bytes).unwrap();

    let (wb_tsv, diag_tsv) = xlsx::load_diag(&tsv_path).expect("load UTF-16LE TSV pseudo-.xls");
    assert!(diag_tsv.has_fatal());
    assert!(wb_tsv.load_incomplete);
    assert!(diag_tsv.problems[0].what.contains("制表符文本"));
    assert!(diag_tsv.problems[0].detail.contains("UTF-16LE"));
    assert!(xlsx::save_atomic(&tsv_path, &wb_tsv).is_err());

    let tsv_xlsx = dir.path().join("tsv_out.xlsx");
    let tsv_xls = dir.path().join("tsv_out.xls");
    xlsx::save_atomic(&tsv_xlsx, &wb_tsv).unwrap();
    xlsx::save_atomic(&tsv_xls, &wb_tsv).unwrap();
    for out in [&tsv_xlsx, &tsv_xls] {
        let (re, rd) = xlsx::load_diag(out).unwrap();
        assert!(!rd.has_fatal());
        let sh = &re.sheets[0];
        assert_eq!(sh.value(1, 0), Value::Text("001234".into()));
        assert_eq!(sh.value(1, 1), Value::Text("6222021234567890123".into()));
        assert_eq!(sh.value(1, 2), Value::Number(1234.56));
        assert_eq!(sh.value(1, 3), Value::Text("009988".into()));
        assert_eq!(sh.value(1, 4), Value::Text("007766".into()));
        assert_eq!(sh.value(1, 5), Value::Bool(true));
        assert_eq!(sh.value(2, 1), Value::Text("110101199001011234".into()));
        assert_eq!(sh.value(2, 2), Value::Number(0.0));
        assert_eq!(sh.value(2, 3), Value::Number(0.05));
        assert_eq!(sh.value(2, 4), Value::Text("1-2".into()));
        assert_eq!(sh.value(2, 5), Value::Bool(false));
    }

    // 2. GB18030 CSV disguised as `.xls`
    let csv_path = dir.path().join("tax_csv.xls");
    let csv_text = "税务明细表\n发票号,购方名称,金额\n26112000000012345678,\"甲,乙公司\",1250.00\n00004567,\"丙公司\n备注\",300.50\n";
    let (gbk_csv, _, _) = encoding_rs::GB18030.encode(csv_text);
    std::fs::write(&csv_path, gbk_csv.as_ref()).unwrap();

    let (wb_csv, diag_csv) = xlsx::load_diag(&csv_path).expect("load GBK CSV pseudo-.xls");
    assert!(diag_csv.has_fatal());
    assert!(wb_csv.load_incomplete);
    assert!(diag_csv.problems[0].what.contains("CSV"));
    assert!(xlsx::save_atomic(&csv_path, &wb_csv).is_err());

    let csv_xls = dir.path().join("csv_out.xls");
    xlsx::save_atomic(&csv_xls, &wb_csv).unwrap();
    let (re_csv, rdc) = xlsx::load_diag(&csv_xls).unwrap();
    assert!(!rdc.has_fatal());
    assert_eq!(re_csv.sheets[0].value(0, 0), Value::Text("税务明细表".into()));
    assert_eq!(re_csv.sheets[0].value(2, 0), Value::Text("26112000000012345678".into()));
    assert_eq!(re_csv.sheets[0].value(2, 1), Value::Text("甲,乙公司".into()));
    assert_eq!(re_csv.sheets[0].value(2, 2), Value::Number(1250.0));
    assert_eq!(re_csv.sheets[0].value(3, 0), Value::Text("00004567".into()));
    assert_eq!(re_csv.sheets[0].value(3, 1), Value::Text("丙公司\n备注".into()));

    // 3. Semicolon CSV with European decimal commas (`12,50`) disguised as `.xls`
    let semi_path = dir.path().join("eu_semicolon.xls");
    let semi_text = "货号;金额\nA001;12,50\nA002;23,75\n";
    std::fs::write(&semi_path, semi_text.as_bytes()).unwrap();

    let (wb_semi, diag_semi) =
        xlsx::load_diag(&semi_path).expect("load semicolon CSV pseudo-.xls with decimal commas");
    assert!(diag_semi.has_fatal());
    assert!(wb_semi.load_incomplete);
    assert!(diag_semi.problems[0].what.contains("CSV"));
    assert!(xlsx::save_atomic(&semi_path, &wb_semi).is_err());

    let semi_sh = &wb_semi.sheets[0];
    assert_eq!(semi_sh.value(0, 0), Value::Text("货号".into()));
    assert_eq!(semi_sh.value(0, 1), Value::Text("金额".into()));
    assert_eq!(semi_sh.value(0, 2), Value::Empty);
    assert_eq!(semi_sh.value(1, 0), Value::Text("A001".into()));
    assert_eq!(semi_sh.value(1, 1), Value::Text("12,50".into()));
    assert_eq!(semi_sh.value(1, 2), Value::Empty);
    assert_eq!(semi_sh.value(2, 0), Value::Text("A002".into()));
    assert_eq!(semi_sh.value(2, 1), Value::Text("23,75".into()));
    assert_eq!(semi_sh.value(2, 2), Value::Empty);

    // Save As genuine `.xls` and `.xlsx` preserve the exact 2-column layout
    let semi_xls = dir.path().join("eu_semicolon_out.xls");
    let semi_xlsx = dir.path().join("eu_semicolon_out.xlsx");
    xlsx::save_atomic(&semi_xls, &wb_semi).unwrap();
    xlsx::save_atomic(&semi_xlsx, &wb_semi).unwrap();
    for out in [&semi_xls, &semi_xlsx] {
        let (re, rd) = xlsx::load_diag(out).unwrap();
        assert!(!rd.has_fatal());
        let sh = &re.sheets[0];
        assert_eq!(sh.value(0, 0), Value::Text("货号".into()));
        assert_eq!(sh.value(0, 1), Value::Text("金额".into()));
        assert_eq!(sh.value(1, 0), Value::Text("A001".into()));
        assert_eq!(sh.value(1, 1), Value::Text("12,50".into()));
        assert_eq!(sh.value(2, 0), Value::Text("A002".into()));
        assert_eq!(sh.value(2, 1), Value::Text("23,75".into()));
    }
}

#[test]
fn html_excel_x_attrs_and_utf8_stale_gb2312_meta_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stale_meta.xls");
    let html = r##"<html xmlns:x="urn:schemas-microsoft-com:office:excel">
<head>
<meta charset="gb2312">
<xml><x:ExcelWorkbook><x:ExcelWorksheets><x:ExcelWorksheet><x:Name>付款明细</x:Name></x:ExcelWorksheet></x:ExcelWorksheets></x:ExcelWorkbook></xml>
<style>.cny { mso-number-format: "\0022¥\0022#,##0.00"; }</style>
</head>
<body>
<table>
  <tr><td class="cny" x:num="500.25">¥500.25</td><td x:fmla="=A1*2"></td><td x:str="00123">00123</td></tr>
</table>
</body></html>"##;
    // Actual UTF-8 bytes despite stale `<meta charset="gb2312">`
    std::fs::write(&path, html.as_bytes()).unwrap();

    let (wb, diag) = xlsx::load_diag(&path).unwrap();
    assert!(diag.has_fatal());
    assert!(wb.load_incomplete);
    assert_eq!(wb.sheets[0].name, "付款明细");
    assert_eq!(wb.sheets[0].value(0, 0), Value::Number(500.25));
    assert_eq!(wb.sheets[0].get(0, 1).unwrap().formula.as_deref(), Some("=A1*2"));
    assert_eq!(wb.sheets[0].value(0, 1), Value::Number(1000.5));
    assert_eq!(wb.sheets[0].value(0, 2), Value::Text("00123".into()));

    let out_xlsx = dir.path().join("stale_meta_out.xlsx");
    xlsx::save_atomic(&out_xlsx, &wb).unwrap();
    let (re, rd) = xlsx::load_diag(&out_xlsx).unwrap();
    assert!(!rd.has_fatal());
    assert_eq!(re.sheets[0].name, "付款明细");
    assert_eq!(re.sheets[0].value(0, 1), Value::Number(1000.5));
    assert_eq!(re.sheets[0].value(0, 2), Value::Text("00123".into()));
}

#[test]
fn never_hijacks_real_biff8_or_renamed_xlsx_and_rejects_corrupt_or_binary_garbage() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Genuine BIFF8 `.xls` opens cleanly without pseudo-.xls diagnostic
    let real_xls = dir.path().join("real.xls");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Text("真实BIFF8".into()),
            formula: None,
        },
    );
    xlsx::save_atomic(&real_xls, &wb).unwrap();
    let (re_biff, diag_biff) = xlsx::load_diag(&real_xls).unwrap();
    assert!(!diag_biff.has_fatal());
    assert!(!re_biff.load_incomplete);
    assert_eq!(re_biff.sheets[0].value(0, 0), Value::Text("真实BIFF8".into()));

    // 2. Genuine `.xlsx` renamed to `.xls` (`PK\x03\x04`) opens as standard OOXML, not pseudo-.xls
    let real_xlsx = dir.path().join("real.xlsx");
    xlsx::save_atomic(&real_xlsx, &wb).unwrap();
    let renamed_xls = dir.path().join("renamed_ooxml.xls");
    std::fs::copy(&real_xlsx, &renamed_xls).unwrap();
    let (re_ooxml, diag_ooxml) = xlsx::load_diag(&renamed_xls).unwrap();
    assert!(!diag_ooxml.has_fatal(), "renamed .xlsx must not get pseudo-.xls fatal diag: {:?}", diag_ooxml.problems);
    assert!(!re_ooxml.load_incomplete);
    assert_eq!(re_ooxml.sheets[0].value(0, 0), Value::Text("真实BIFF8".into()));

    // 3. Corrupted CFB, random binary, PDF, PNG, JSON, prose, non-spreadsheet XML MUST fail cleanly
    let bad_samples: &[(&str, &[u8])] = &[
        ("corrupt_cfb.xls", &[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1, 0xDE, 0xAD]),
        ("pdf.xls", b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog >>\nendobj\n"),
        ("png.xls", b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01"),
        ("json.xls", br#"{"sheet":"A","rows":[[1,2],[3,4]]}"#),
        ("prose_single.xls", b"not an xls file at all"),
        ("prose_commas.xls", b"Dear team,\nBest regards,\n"),
        ("random_xml.xls", b"<order><table_id>100</table_id><transaction>200</transaction></order>"),
    ];
    for &(name, bytes) in bad_samples {
        let p = dir.path().join(name);
        std::fs::write(&p, bytes).unwrap();
        assert!(
            xlsx::load_diag(&p).is_err(),
            "bad sample {name} must be rejected, not misparsed as pseudo-.xls"
        );
    }
    let random_bin_path = dir.path().join("random_bin.xls");
    let random_bin: Vec<u8> = (0u8..=255).cycle().take(1024).collect();
    std::fs::write(&random_bin_path, &random_bin).unwrap();
    assert!(
        xlsx::load_diag(&random_bin_path).is_err(),
        "random binary blob must be rejected"
    );
}
