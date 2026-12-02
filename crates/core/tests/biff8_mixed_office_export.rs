//! Real Office conversions of BIFF character formatting together with data validation.
#![cfg(windows)]

use sheetcore::{Cell, Value, office_compat, structural, xls_read, xlsx};
use std::{io::Read, path::Path, process::Command};

const EXCEL: &str = r#"
param([string]$Mode, [string]$Original, [string]$Copy, [int]$DoubleUnderline)
$ErrorActionPreference = 'Stop'
function Confirm($ok, $message) { if (-not $ok) { throw $message } }
$kanji = [string][char]0x65e5 + [char]0x672c
$ni = [string][char]0x306b
$hon = [string][char]0x307b + [char]0x3093
function Verify($path, $row, $number, $charsetFixture=$false) {
    $b = $excel.Workbooks.Open($path,0,$true)
    try {
        Confirm ($b.ReadOnly -and $b.FileFormat -eq 56 -and -not $b.RepairMode) 'Normal BIFF8 open'
        $s=$b.Worksheets.Item(1)
        $a=$s.Cells.Item($row,1)
        Confirm ($a.Value2 -ceq $kanji) 'Text at expected coordinate'
        if ($charsetFixture) {
            Confirm ($a.Characters(1,1).Font.Underline -eq -4142) 'Plain first character'
            Confirm ($a.Characters(2,1).Font.Underline -eq -4119) 'Double underline on the second character'
        } else {
            Confirm ($a.Phonetics.Count -eq 2) 'Missing phonetic text'
            $p=$a.Phonetics.Item(1); $q=$a.Phonetics.Item(2)
            Confirm ($p.Start -eq 1 -and $p.Length -eq 1 -and $p.Text -ceq $ni) 'First reading and span'
            Confirm ($q.Start -eq 2 -and $q.Length -eq 1 -and $q.Text -ceq $hon) 'Second reading and span'
        }
        Confirm ($s.Cells.Item($row,2).Value2 -eq $number) 'Numeric edit'
        if ($DoubleUnderline) {
            $c=$s.Cells.Item($row,3)
            Confirm ($c.Value2 -ceq 'AB' -and $c.Characters(1,1).Font.Underline -eq -4142) 'Plain first character'
            Confirm ($c.Characters(2,1).Font.Underline -eq -4119) 'Double underline on the second character'
            Write-Output "Excel verified the double underline on character two of C$row."
        }
        $validation=$s.Cells.Item(($row+1),2).Validation
        Confirm ($validation.Type -eq 3 -and ($validation.Formula1 -replace ';',',') -ceq 'Yes,No' -and $validation.InCellDropdown) 'Dropdown location and choices'
        if (-not $charsetFixture -or $Mode -eq 'charset-cf-saved') {
            $rules=$s.Cells.Item(($row+3),4).FormatConditions
            Confirm ($rules.Count -eq 1) 'Conditional format moved to the correct cell'
            $rule=$rules.Item(1)
            Confirm ($rule.Type -eq 1 -and $rule.Operator -eq 5 -and $rule.Formula1.TrimStart('=') -eq '7' -and $rule.Font.Bold) 'Conditional format predicate and bold'
        }
        if ($row -eq 2) {
            Confirm ($null -eq $s.Cells.Item(1,1).Value2) 'Old A1 should be empty'
            $oldType=$null
            try { $oldType=$s.Range('B2').Validation.Type } catch {}
            Confirm ($oldType -ne 3) 'Validation duplicated at old location'
        }
        Write-Output "Excel $($excel.Version) verified A$row character formatting, $number at B$row and the list at B$($row+1)."
    } finally { $b.Close($false) }
}
Add-Type -TypeDefinition 'using System.Runtime.InteropServices; public static class MixedExcelWindow { [DllImport("user32")] public static extern uint GetWindowThreadProcessId(System.IntPtr hwnd, out uint id); }'
$existing = @(Get-Process EXCEL -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Id)
$excel = New-Object -ComObject Excel.Application
$owned=$false
try {
    [uint32]$id=0
    [void][MixedExcelWindow]::GetWindowThreadProcessId([IntPtr]::new($excel.Hwnd),[ref]$id)
    Confirm ($id -gt 0 -and $existing -notcontains $id) 'Expected private Excel process'
    $owned=$true
    $excel.Visible=$false; $excel.DisplayAlerts=$false; $excel.EnableEvents=$false; $excel.AutomationSecurity=3; $excel.AskToUpdateLinks=$false
    if ($Mode -eq 'make') {
        $b=$excel.Workbooks.Add(-4167)
        try {
            $s=$b.Worksheets.Item(1); $a=$s.Range('A1')
            $a.Value2=$kanji
            $null=$a.Phonetics.Add(1,1,$ni)
            $null=$a.Phonetics.Add(2,1,$hon)
            $s.Range('B1').Value2=[double]42
            $s.Range('B2').Validation.Add(3,1,1,'Yes,No')
            $rule=$s.Range('D4').FormatConditions.Add(1,5,'7')
            $rule.Font.Bold=$true
            if ($DoubleUnderline) {
                $c=$s.Range('C1')
                $c.Value2='AB'
                $c.Characters(2,1).Font.Underline=-4119
            }
            $b.SaveAs($Original,56)
        } finally { $b.Close($false) }
        Verify $Original 1 42
    } elseif ($Mode -eq 'charset-original') {
        Verify $Original 1 42 $true
    } elseif ($Mode -eq 'charset-saved' -or $Mode -eq 'charset-cf-saved') {
        Verify $Original 2 43 $true
    } else {
        Verify $Original 1 43
        Verify $Copy 2 43
    }
} finally { if($owned) { $excel.Quit() } }
"#;

fn excel(dir: &Path, mode: &str, original: &Path, copy: &Path, double: bool) {
    let script = dir.join("oracle.ps1");
    std::fs::write(&script, EXCEL).unwrap();
    let output = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(script)
        .arg(mode)
        .arg(original)
        .arg(copy)
        .arg(if double { "1" } else { "0" })
        .env("LOCALAPPDATA", dir)
        .env("TMP", dir)
        .env("TEMP", dir)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "Excel {mode}: {} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
}

fn take<'a>(data: &mut &'a [u8], len: usize) -> &'a [u8] {
    let (head, tail) = data.split_at(len);
    *data = tail;
    head
}
fn word(b: &[u8]) -> usize {
    usize::from(u16::from_le_bytes(b[..2].try_into().unwrap()))
}
fn dword(b: &[u8]) -> usize {
    u32::from_le_bytes(b[..4].try_into().unwrap()) as usize
}
fn records(mut data: &[u8]) -> impl Iterator<Item = (usize, &[u8])> {
    std::iter::from_fn(move || {
        if data.len() < 4 {
            return None;
        }
        let h = take(&mut data, 4);
        Some((word(h), take(&mut data, word(&h[2..]))))
    })
    .take_while(|(id, _)| *id != 10)
}

#[derive(Default)]
struct CharacterFormat {
    // Resolve workbook-local FONT indices to the actual payloads before comparing files.
    runs: Vec<(usize, Vec<u8>)>,
    guide: Option<(Vec<u8>, Vec<u8>)>,
}

fn verify_cell_and_dropdown(path: &Path, row: u16, number: f64) -> CharacterFormat {
    let native = xls_read::load(path).unwrap();
    assert_eq!(
        native.sheets[0].value(row.into(), 0),
        Value::Text("日本".into())
    );
    assert_eq!(native.sheets[0].value(row.into(), 1), Value::Number(number));
    let mut buf = Vec::new();
    cfb::open(path)
        .unwrap()
        .open_stream("/Workbook")
        .unwrap()
        .read_to_end(&mut buf)
        .unwrap();
    let globals: Vec<_> = records(&buf).collect();
    let start = dword(globals.iter().find(|r| r.0 == 0x85).unwrap().1);
    let rows: Vec<_> = records(&buf[start..]).collect();
    let label = rows
        .iter()
        .find(|(id, b)| *id == 0xfd && word(b) == usize::from(row) && word(&b[2..]) == 0)
        .expect("A cell must reference its rich SST entry")
        .1;
    let index = dword(&label[6..]);
    let sst = globals.iter().find(|r| r.0 == 0xfc).unwrap().1;
    let mut data = &sst[8..];
    let font = |index: usize| {
        assert_ne!(index, 4, "reserved BIFF FONT index");
        globals
            .iter()
            .filter(|r| r.0 == 0x31)
            .nth(index - usize::from(index > 4))
            .expect("referenced FONT")
            .1
            .to_vec()
    };
    let mut format = CharacterFormat::default();
    for i in 0..=index {
        let n = word(take(&mut data, 2));
        let flags = take(&mut data, 1)[0];
        let runs = if flags & 8 != 0 {
            word(take(&mut data, 2))
        } else {
            0
        };
        let ext = if flags & 4 != 0 {
            dword(take(&mut data, 4))
        } else {
            0
        };
        take(&mut data, n * if flags & 1 != 0 { 2 } else { 1 });
        let runs = take(&mut data, runs * 4);
        let ext = take(&mut data, ext);
        if i == index {
            format.runs = runs
                .chunks_exact(4)
                .map(|r| (word(r), font(word(&r[2..]))))
                .collect();
            if !ext.is_empty() {
                format.guide = Some((ext.to_vec(), font(word(&ext[4..]))));
            }
        }
    }
    let dv = rows
        .iter()
        .find(|r| r.0 == 0x1be)
        .expect("BIFF validation record")
        .1;
    let range = &dv[dv.len() - 10..];
    let r = usize::from(row) + 1;
    assert_eq!(
        (
            word(range),
            word(&range[2..]),
            word(&range[4..]),
            word(&range[6..]),
            word(&range[8..])
        ),
        (1, r, r, 1, 1)
    );
    format
}

fn verify_file(path: &Path, row: u16, number: f64) -> (usize, Vec<u8>) {
    let (ext, font) = verify_cell_and_dropdown(path, row, number)
        .guide
        .expect("phonetic guides");
    assert!(
        ext.len() >= 32,
        "A cell has no full phonetic guides at row {row}"
    );
    assert_eq!(
        (word(&ext[8..]), word(&ext[10..]), word(&ext[12..])),
        (2, 3, 3)
    );
    assert_eq!(&ext[14..20], &[0x6b, 0x30, 0x7b, 0x30, 0x93, 0x30]);
    assert_eq!(&ext[20..32], &[0, 0, 0, 0, 1, 0, 1, 0, 1, 0, 1, 0]);
    // Phs defines only the low four bits. Excel can clear the unused bits on SaveAs.
    (word(&ext[6..]) & 15, font)
}

fn verify_gb2312(path: &Path, row: u16, number: f64) {
    let format = verify_cell_and_dropdown(path, row, number);
    let (_, font) = format
        .runs
        .iter()
        .find(|(start, _)| *start == 1)
        .expect("a FONT on 本");
    assert_eq!(font[10], 2, "double underline at UTF-16 position 1");
    assert_eq!(font[12], 134, "GB2312 charset at UTF-16 position 1");
}

fn roundtrip(double: bool) {
    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("original.xls");
    let copy = dir.path().join("inserted.xls");
    excel(dir.path(), "make", &original, &copy, double);
    let guide_style = verify_file(&original, 0, 42.0);
    office_compat::enable();
    let (mut book, diag) = xlsx::load_diag(&original).unwrap();
    assert!(
        book.office_source
            .as_ref()
            .is_some_and(|s| !s.is_fast_native()),
        "{}",
        diag.summary()
    );
    book.sheets[0].set(
        0,
        1,
        Cell {
            value: Value::Number(43.0),
            formula: None,
        },
    );
    let opened = std::fs::read(&original).unwrap();
    if let Err(e) = xlsx::save_atomic(&original, &book) {
        assert_eq!(
            std::fs::read(&original).unwrap(),
            opened,
            "a failed save changed the original workbook"
        );
        panic!("the ordinary numeric edit must save without losing phonetics: {e:#}");
    }
    assert_eq!(verify_file(&original, 0, 43.0), guide_style);
    let original_bytes = std::fs::read(&original).unwrap();
    let mut book = xlsx::load(&original).unwrap();
    structural::apply_structural_wb(
        &mut book,
        0,
        &structural::Structural::InsertRows { at: 0, n: 1 },
    );
    xlsx::save_atomic(&copy, &book).unwrap();
    assert_eq!(std::fs::read(&original).unwrap(), original_bytes);
    assert_eq!(verify_file(&copy, 1, 43.0), guide_style);
    let reopened = xlsx::load(&copy).unwrap();
    assert_eq!(reopened.sheets[0].value(1, 1), Value::Number(43.0));
    assert!(!reopened.sheets[0].dv.is_empty());
    if double {
        assert_eq!(reopened.sheets[0].value(1, 2), Value::Text("AB".into()));
    }
    excel(dir.path(), "verify", &original, &copy, double);
}

#[test]
#[ignore = "requires an installed desktop Excel; run this test binary separately with --ignored"]
fn mixed_excel_validation_and_phonetics_survive_an_overwrite_and_a_structural_save_as() {
    roundtrip(false);
    roundtrip(true);
}

#[test]
#[ignore = "requires an installed desktop Excel; run this test binary separately with --ignored"]
fn mixed_excel_charset_134_survives_insert_overwrite_and_save_as() {
    office_compat::enable();
    for (fixture, provider) in [
        (
            include_bytes!("fixtures/office-compat/gb2312-double-underline-validation.xls")
                .as_slice(),
            false,
        ),
        (
            include_bytes!("fixtures/office-compat/gb2312-double-underline-validation-cf.xls")
                .as_slice(),
            true,
        ),
    ] {
        charset_roundtrip(fixture, provider);
    }
}

fn charset_roundtrip(fixture: &[u8], provider: bool) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("charset.xls");
    std::fs::write(&path, fixture).unwrap();
    verify_gb2312(&path, 0, 42.0);
    let (mut book, diag) = xlsx::load_diag(&path).unwrap();
    assert!(
        !diag.has_fatal()
            && book
                .office_source
                .as_ref()
                .is_some_and(|s| s.is_fast_native() != provider),
        "{}",
        diag.summary()
    );
    assert_eq!(book.sheets[0].dv.len(), 1);
    book.sheets[0].set(
        0,
        1,
        Cell {
            value: Value::Number(43.0),
            formula: None,
        },
    );
    structural::apply_structural_wb(
        &mut book,
        0,
        &structural::Structural::InsertRows { at: 0, n: 1 },
    );
    let receipt = xlsx::save_atomic_with_receipt(&path, &book).unwrap();
    receipt.apply_to(&mut book);
    verify_gb2312(&path, 1, 43.0);
    let original = std::fs::read(&path).unwrap();
    let reopened = xlsx::load(&path).unwrap();
    let copy = dir.path().join("another.xls");
    xlsx::save_atomic(&copy, &reopened).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), original);
    verify_gb2312(&copy, 1, 43.0);
    excel(
        dir.path(),
        if provider {
            "charset-cf-saved"
        } else {
            "charset-saved"
        },
        &copy,
        &copy,
        false,
    );
}
