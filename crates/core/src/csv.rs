//! CSV / TSV 解析：替代 Power Query 的“外部数据”入口。
//!
//! 支持：逗号/制表符/分号自动判别、双引号包裹、字段内换行、`""` 转义。

/// 自动识别会尝试的分隔符。用其中之一导出时，含任何一个的字段都加引号，否则自己导出的文件会被认错。
const SNIFF_DELIMS: [char; 3] = [',', '\t', ';'];

/// 按引号外的分隔符统计逻辑记录。限制样本大小，避免预览时扫描整份文件。
pub fn sniff(text: &str) -> char {
    sniff_with_quote(text, '"')
}

pub fn sniff_with_quote(text: &str, quote: char) -> char {
    const SAMPLE_BYTES: usize = 256 * 1024;
    const SAMPLE_ROWS: usize = 32;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut bytes = text[..text.floor_char_boundary(SAMPLE_BYTES.min(text.len()))].chars().peekable();
    let mut records = Vec::with_capacity(SAMPLE_ROWS);
    let mut row = [0usize; 3];
    let mut quote_edges = [0usize; 3];
    let mut quote_conflict = [false; 3];
    let mut preceding_delim = None;
    let (mut at_start, mut in_quotes, mut closed) = (true, false, false);
    while let Some(b) = bytes.next() {
        if in_quotes {
            if b == quote && bytes.next_if_eq(&quote).is_none() {
                in_quotes = false;
                closed = true;
            }
            continue;
        }
        if b == quote && at_start {
            in_quotes = true;
            at_start = false;
            continue;
        }
        if matches!(b, '\n' | '\r') {
            if row != [0; 3] {
                records.push(row);
                if records.len() == SAMPLE_ROWS {
                    break;
                }
            }
            row = [0; 3];
            preceding_delim = None;
            at_start = true;
        } else if let Some(i) = SNIFF_DELIMS.iter().position(|&delim| b == delim) {
            row[i] += 1;
            // 行首或候选分隔符后开启的引号字段，闭引号后只能接同一分隔符或换行。
            // 不能让小数逗号的列数更稳定这一点压过严格解析器的语法约束。
            if closed {
                for (candidate, conflict) in quote_conflict.iter_mut().enumerate() {
                    if candidate != i && preceding_delim.is_none_or(|prev| prev == candidate) {
                        *conflict = true;
                    }
                }
            }
            if closed || bytes.peek() == Some(&quote) {
                quote_edges[i] += 1;
            }
            preceding_delim = Some(i);
            at_start = true;
        } else {
            at_start = false;
        }
        closed = false;
    }
    // 样本末尾的半条记录不参与投票，除非没有完整记录可用。
    if records.len() < SAMPLE_ROWS && row != [0; 3]
        && (records.is_empty() || (!in_quotes && text.len() <= SAMPLE_BYTES))
    {
        records.push(row);
    }

    // 每个非零列分隔数计一票，符合最常见列数的记录再计一票。
    // 同分时优先覆盖更多行、紧邻引号和列数较多的分隔符，最后沿用逗号、制表符、分号的顺序。
    let mut best = (false, 0, 0, 0, 0);
    let mut delimiter = ',';
    for (i, candidate) in SNIFF_DELIMS.into_iter().enumerate() {
        let widths = records.iter().map(|r| r[i]).filter(|&count| count > 0);
        let coverage = widths.clone().count();
        let (agree, width) = widths
            .map(|count| (records.iter().filter(|r| r[i] == count).count(), count))
            .max()
            .unwrap_or_default();
        let score = (
            coverage != 0 && !quote_conflict[i],
            coverage + agree,
            coverage,
            quote_edges[i],
            width,
        );
        if score > best {
            best = score;
            delimiter = candidate;
        }
    }
    delimiter
}

/// 解析成二维字符串。跳过空行，保留显式写出的带引号空字段。
pub fn parse(text: &str, delim: char) -> Vec<Vec<String>> {
    parse_rows_while(text, delim, '"', false, false, || true)
        .expect("permissive CSV parsing without cancellation cannot fail")
}

/// 一次性：自动判分隔符再解析
pub fn parse_auto(text: &str) -> Vec<Vec<String>> {
    parse(text, sniff(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16(text: &str, be: bool, bom: bool) -> Vec<u8> {
        let mut out = Vec::new();
        let mut units: Vec<u16> = text.encode_utf16().collect();
        if bom {
            units.insert(0, 0xFEFF);
        }
        for u in units {
            out.extend_from_slice(&if be { u.to_be_bytes() } else { u.to_le_bytes() });
        }
        out
    }

    #[test]
    fn f30_chunked_decode_matches_whole_decode_for_utf16_and_gb18030() {
        let text = "名称,金额\r\n苹果,12\n\"多行\n文本\",3𝄞\n";
        let (gb, _, _) = encoding_rs::GB18030.encode(text);
        let mut odd_le = utf16(text, false, true);
        odd_le.push(0x41);
        let mut lone_surrogate = utf16("ab", false, true);
        lone_surrogate.extend_from_slice(&0xD800u16.to_le_bytes());
        lone_surrogate.extend_from_slice(&utf16("cd", false, false));
        let mut bad_gb = gb.to_vec();
        bad_gb.insert(5, 0xFF);
        let mut bom_bad_utf8 = vec![0xEF, 0xBB, 0xBF];
        bom_bad_utf8.extend_from_slice(&gb);
        let mut utf8_bom_ok = vec![0xEF, 0xBB, 0xBF];
        utf8_bom_ok.extend_from_slice(text.as_bytes());
        let samples: Vec<(Vec<u8>, Option<Encoding>)> = vec![
            (utf16(text, false, true), None),
            (utf16(text, true, true), None),
            (utf16(text, false, false), Some(Encoding::Utf16Le)),
            (utf16(text, true, false), Some(Encoding::Utf16Be)),
            (utf16(text, false, true), Some(Encoding::Utf16Be)),
            (utf16(text, true, true), Some(Encoding::Utf16Le)),
            (utf8_bom_ok.clone(), Some(Encoding::Utf16Le)),
            (utf8_bom_ok.clone(), Some(Encoding::Gb18030)),
            (utf8_bom_ok, None),
            (odd_le, None),
            (lone_surrogate, None),
            (gb.to_vec(), None),
            (gb.to_vec(), Some(Encoding::Gb18030)),
            (bad_gb, None),
            (bom_bad_utf8, None),
            (b"plain,ascii\n1,2\n".to_vec(), Some(Encoding::Gb18030)),
            (text.as_bytes().to_vec(), None),
            (text.as_bytes().to_vec(), Some(Encoding::Utf8)),
            (Vec::new(), Some(Encoding::Utf16Le)),
            (Vec::new(), Some(Encoding::Utf16Be)),
            (Vec::new(), Some(Encoding::Gb18030)),
            (Vec::new(), Some(Encoding::Utf8)),
            (Vec::new(), None),
        ];
        for (bytes, wanted) in &samples {
            let (whole, enc, bad) = decode_cow(bytes, *wanted);
            for chunk in [1usize, 2, 3, 7, 64, DECODE_CHUNK_BYTES] {
                let (streamed, s_enc, s_bad) =
                    decode_cow_chunked(bytes, *wanted, chunk, || true).unwrap();
                assert_eq!(streamed, whole, "chunk={chunk} wanted={wanted:?}");
                assert_eq!((s_enc, s_bad), (enc, bad), "chunk={chunk} wanted={wanted:?}");
                assert_eq!(
                    matches!(streamed, std::borrow::Cow::Borrowed(_)),
                    matches!(whole, std::borrow::Cow::Borrowed(_)),
                    "borrow parity chunk={chunk} wanted={wanted:?}"
                );
            }
        }
    }

    #[test]
    fn f30_chunked_decode_polls_cancel_between_chunks() {
        let bytes = utf16(&"x,y\n".repeat(64), false, true);
        let mut polls = 0usize;
        let res = decode_cow_chunked(&bytes, None, 16, || {
            polls += 1;
            polls < 3
        });
        assert!(res.is_err(), "cancelled decode must stop early");
        assert_eq!(polls, 3, "decode must stop at the first cancelled poll");
    }

    #[test]
    fn f30_bounded_summary_stops_as_soon_as_rows_exceed_limit() {
        let text = "a,b\n".repeat(200_000);
        let mut polls = 0usize;
        let err = scan_summary_bounded(&text, ',', '"', Encoding::Utf8, 8, (10, 16), || {
            polls += 1;
            true
        })
        .err()
        .unwrap();
        assert_eq!(err, CSV_OUT_OF_GRID_ERR);
        assert!(polls <= 2, "out-of-grid scan must stop early, polled {polls} times");
        let err = scan_summary_bounded("a,b,c\n", ',', '"', Encoding::Utf8, 8, (10, 2), || true)
            .err()
            .unwrap();
        assert_eq!(err, CSV_OUT_OF_GRID_ERR);
        // Wide single line exceeding col_limit must stop early before scanning to EOL.
        let wide_line = format!("{}\n", "x,".repeat(200_000));
        let mut wide_polls = 0usize;
        let err = scan_summary_bounded(&wide_line, ',', '"', Encoding::Utf8, 8, (10, 8), || {
            wide_polls += 1;
            true
        })
        .err()
        .unwrap();
        assert_eq!(err, CSV_OUT_OF_GRID_ERR);
        assert!(wide_polls <= 2, "wide single line must stop early, polled {wide_polls} times");
        // Final row without trailing newline must also enforce row_limit / col_limit.
        let err = scan_summary_bounded("a,b\nc,d", ',', '"', Encoding::Utf8, 8, (1, 16), || true)
            .err()
            .unwrap();
        assert_eq!(err, CSV_OUT_OF_GRID_ERR);
        let err = scan_summary_bounded("a,b,c", ',', '"', Encoding::Utf8, 8, (10, 2), || true)
            .err()
            .unwrap();
        assert_eq!(err, CSV_OUT_OF_GRID_ERR);
        let ok = scan_summary_bounded(&text, ',', '"', Encoding::Utf8, 8, (200_000, 2), || true)
            .unwrap();
        assert_eq!((ok.row_count, ok.cols), (200_000, 2));
    }

    #[test]
    fn bounded_records_keep_blank_positions_and_reject_partial_input() {
        let sample = "id,amount\r\n\r\n\"a\nb\",12\r\n";
        let rows = bounded_records(sample, ',', 3, 2, 6, || true).unwrap();
        assert_eq!(rows[1], [""]);
        assert_eq!(rows[2], ["a\nb", "12"]);
        for (r, c, n) in [(2, 2, 6), (3, 1, 6), (3, 2, 5)] {
            assert!(bounded_records(sample, ',', r, c, n, || true).is_err());
        }
        assert!(bounded_records(sample, ',', 3, 2, 6, || false).is_err());
        assert!(bounded_records("a,\"bad", ',', 3, 2, 6, || true).is_err());
    }

    #[test]
    fn parses_simple_csv() {
        let rows = parse_auto("姓名,部门\n张三,研发\n李四,销售\n");
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1], vec!["张三", "研发"]);
    }

    #[test]
    fn handles_quotes_and_commas_inside() {
        let rows = parse_auto("名称,备注\n\"甲,乙\",\"他说\"\"好\"\"\"\n");
        assert_eq!(rows[1][0], "甲,乙");
        assert_eq!(rows[1][1], "他说\"好\"");
    }

    #[test]
    fn handles_newline_inside_quotes() {
        let rows = parse_auto("a,b\n\"第一行\n第二行\",c\n");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1][0], "第一行\n第二行");
    }

    #[test]
    fn detects_tab_and_semicolon() {
        assert_eq!(sniff("a\tb\tc\n1\t2\t3"), '\t');
        assert_eq!(sniff("a;b;c\n1;2;3"), ';');
        assert_eq!(sniff("a,b\n1,2"), ',');
    }

    #[test]
    fn sniff_excludes_quoted_header_delimiters_in_preview_and_other_book() {
        let body = "\"Code, Department, Tier\";Amount\r\nA1;30\r\nA2;40";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("semicolon.csv");
        std::fs::write(&path, body).unwrap();
        let (preview, cols, delimiter, _) = read_preview_head(&path, None, '"', 8).unwrap();
        assert_eq!((delimiter, cols), (';', 2));
        assert_eq!(preview, parse_strict(body, ';').unwrap());
        assert_eq!(preview[0], ["Code, Department, Tier", "Amount"]);
        let workbook = crate::other_book::load(&path, &|| false, &|_, _| None).unwrap();
        let sheet = workbook.sheet(0);
        assert_eq!(sheet.value(0, 0), crate::Value::text("Code, Department, Tier"));
        assert_eq!(sheet.value(1, 1), crate::Value::Number(30.0));
        assert_eq!(sheet.value(2, 1), crate::Value::Number(40.0));

        // Alternating omitted Memo fields make decimal commas more consistent than semicolons.
        let body = concat!(
            "\"Code, Department, Tier\";Amount;Memo\r\n",
            "A1;30,00\r\nA2;40,00;ok\r\nA3;10,00\r\nA4;20,00;ok\r\n",
            "A5;30,00\r\nA6;40,00;ok\r\nA7;50,00",
        );
        std::fs::write(&path, body).unwrap();
        assert!(parse_strict(body, ',').is_err());
        let (preview, cols, delimiter, _) = read_preview_head(&path, None, '"', 8).unwrap();
        assert_eq!((delimiter, cols), (';', 3));
        assert_eq!(preview, parse_strict(body, ';').unwrap());
        assert_eq!(preview[1], ["A1", "30,00"]);
        let workbook = crate::other_book::load(&path, &|| false, &|_, _| None).unwrap();
        assert_eq!(workbook.sheet(0).value(2, 2), crate::Value::text("ok"));
        assert_eq!(workbook.sheet(0).value(7, 0), crate::Value::text("A7"));
    }

    #[test]
    fn sniff_tracks_logical_records_with_multiline_and_escaped_quotes() {
        for (delimiter, distractors) in [(';', ",,,\t"), ('\t', ";;,,"), (',', ";;\t\t")] {
            let body = format!(
                "Key{delimiter}\"x\"\"{distractors}\r\n{distractors}\"\"y\"\r\n\
                 A{delimiter}\"{distractors}\n{distractors}\"\r\n\
                 B{delimiter}\"{distractors}\""
            );
            assert_eq!(sniff(&body), delimiter);
            assert_eq!(sniff(&format!("\u{feff}{body}")), delimiter);
            let rows = parse_strict(&body, sniff(&body)).unwrap();
            assert_eq!(rows.len(), 3);
            assert!(rows.iter().all(|r| r.len() == 2));
            assert_eq!(rows[0][1], format!("x\"{distractors}\r\n{distractors}\"y"));
        }
        assert_eq!(sniff("16\";2;3\n18\";4;5"), ';');
    }

    #[test]
    fn sniff_uses_stable_columns_despite_titles_and_short_rows() {
        for (body, delimiter) in [
            ("Report, Region, 2026, Q1\r\n\r\nCode;Amount;Tax\r\nA;3;4\r\nB;5\r\nC;6;7", ';'),
            ("Title\n\nItem\tCount\tCost\nShort\nA\t2\nB\t8\t1,000\nC\t3\t2,000", '\t'),
            ("Code;Amount\nA;30,00\nB;40,00\nC;50,00", ';'),
            ("Key,Other;Amt\nA,one,two;20\nB,three;40\nC,four,five,six;60", ';'),
            ("Only one column\n\nNext row\n", ','),
            ("", ','),
            ("a;b,c", ','),
            ("a\tb;c", '\t'),
        ] {
            assert_eq!(sniff(body), delimiter, "{body:?}");
        }
        let malformed = "Key;Amount\nA;1\nB;\"2,3,4\n";
        assert_eq!(sniff(malformed), ';');
        assert!(parse_strict(malformed, sniff(malformed)).is_err());
    }

    #[test]
    fn skips_blank_lines() {
        let rows = parse_auto("a,b\n\n\n1,2\n");
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn sparse_csv_streams_wide_gaps_all_encodings_and_preserves_exact_fields() {
        use crate::model::{Cell, Value, Workbook};
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        sh.set(0, 1, Cell { value: Value::Text("a界\"🙂\n".into()), formula: None });
        sh.set(2, 0, Cell { value: Value::Number(1.5), formula: None });
        sh.set(2, 16_383, Cell { value: Value::Bool(true), formula: None });
        let gap = "界".repeat(16_383);
        let expected = format!("界\"a界\"\"🙂\n\"{}\n{gap}\n1.5{gap}TRUE\n", "界".repeat(16_382));
        for encoding in [Encoding::Utf8, Encoding::Utf16Le, Encoding::Utf16Be, Encoding::Gb18030] {
            for bom in [false, true] {
                let bytes = export_sheet_csv_bytes(sh, &wb.styles, wb.date_system, '界', encoding, bom).unwrap();
                let oracle = match encoding {
                    Encoding::Utf8 => [if bom { "\u{feff}" } else { "" }, &expected].concat().into_bytes(),
                    Encoding::Utf16Le => "\u{feff}".encode_utf16().chain(expected.encode_utf16())
                        .flat_map(u16::to_le_bytes).collect(),
                    Encoding::Utf16Be => "\u{feff}".encode_utf16().chain(expected.encode_utf16())
                        .flat_map(u16::to_be_bytes).collect(),
                    Encoding::Gb18030 => encoding_rs::GB18030.encode(&expected).0.into_owned(),
                };
                assert_eq!(bytes, oracle, "{encoding:?} bom={bom}");
            }
        }
    }

    #[test]
    fn sparse_csv_writer_bounds_chunks_and_propagates_write_failures() {
        use crate::model::{Cell, Value, Workbook};
        #[derive(Default)]
        struct Sink { total: usize, writes: usize, stop: bool }
        impl std::io::Write for Sink {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                assert!(bytes.len() <= 256 * 1024);
                if self.stop { return Err(std::io::Error::other("full")); }
                self.total += bytes.len();
                self.writes += 1;
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
        }
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        sh.set(256, 16_383, Cell { value: Value::Number(7.0), formula: None });
        for (encoding, width, bom) in [(Encoding::Utf8, 1, 0), (Encoding::Utf16Le, 2, 2)] {
            let mut sink = Sink::default();
            write_encoded_csv(sh, &wb.styles, wb.date_system, &mut sink, ',', encoding, false).unwrap();
            assert_eq!(sink.total, (257 * 16_384 + 1) * width + bom);
            assert!((2..=64).contains(&sink.writes));
            sink.stop = true;
            assert!(write_encoded_csv(sh, &wb.styles, wb.date_system, &mut sink, ',', encoding, false).is_err());
        }
    }

    #[test]
    fn simd_scan_partition_and_streaming_csv_export_roundtrip() {
        let mut csv_text = String::with_capacity(600_000);
        csv_text.push_str("id,label,amount\n");
        for i in 0..20_000usize {
            if i % 500 == 0 {
                csv_text.push_str(&format!("{i},\"含,逗号与\"\"引号\"\"\n第二行\",{}.25\n", i * 10));
            } else {
                csv_text.push_str(&format!("{i},item_{i},{}.5\n", i));
            }
        }
        let summary = scan_summary_while(&csv_text, ',', '"', Encoding::Utf8, 8, || true).unwrap();
        assert_eq!(summary.row_count, 20_001);
        assert_eq!(summary.cols, 3);
        assert_eq!(summary.preview_rows.len(), 8);

        let chunks = partition_csv_chunks(&csv_text, ',', '"', 4).unwrap();
        assert!(chunks.len() >= 2);
        let mut total_rows = 0usize;
        for &(s, e, start_r) in &chunks {
            assert_eq!(start_r, total_rows);
            let parsed = records_strict(&csv_text[s..e], ',').unwrap();
            total_rows += parsed.len();
        }
        assert_eq!(total_rows, 20_001);

        let mut wb = crate::model::Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        sh.set(0, 0, crate::model::Cell { value: crate::model::Value::Text("姓名,部门".into()), formula: None });
        sh.set(0, 2, crate::model::Cell { value: crate::model::Value::Number(123.45), formula: None });
        sh.set(1, 1, crate::model::Cell { value: crate::model::Value::Bool(true), formula: None });
        let mut exported = Vec::new();
        export_sheet_csv_writer(sh, &wb.styles, wb.date_system, &mut exported, ',').unwrap();
        let out_str = String::from_utf8(exported).unwrap();
        assert_eq!(out_str, "\"姓名,部门\",,123.45\n,TRUE,\n");
    }
}

/// CSV 文本编码。BOM 优先，其次按 UTF-8 严格解码，失败再按 GB18030。
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Encoding {
    Utf8,
    Utf16Le,
    Utf16Be,
    Gb18030,
}

impl Encoding {
    pub fn id(self) -> &'static str {
        match self {
            Encoding::Utf8 => "utf-8",
            Encoding::Utf16Le => "utf-16le",
            Encoding::Utf16Be => "utf-16be",
            Encoding::Gb18030 => "gb18030",
        }
    }
    pub fn from_id(s: &str) -> Option<Encoding> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "auto" | "utf-8" | "utf8" => Some(Encoding::Utf8),
            "utf-16le" | "utf-16" => Some(Encoding::Utf16Le),
            "utf-16be" => Some(Encoding::Utf16Be),
            "gb18030" | "gbk" | "gb2312" => Some(Encoding::Gb18030),
            _ => None,
        }
    }
}

/// 解码 CSV 字节流，返回文本与最终采用的编码。
/// 显式传入的 `wanted` 优先；`None`/`auto` 时按 BOM → UTF-8 → GB18030 探测。
/// 有损解码会返回 `had_errors`，调用方可以据此提示（但不静默丢内容）。
pub fn decode(bytes: &[u8], wanted: Option<Encoding>) -> (String, Encoding, bool) {
    // 指定编码就按指定的解，失败也不回退：由调用方报错并保留旧数据。
    // 只有 `None`（自动）才做 BOM → UTF-8 → GB18030 探测。
    if let Some(w) = wanted {
        return match w {
            Encoding::Utf8 => match std::str::from_utf8(bytes) {
                Ok(t) => (
                    t.trim_start_matches('\u{feff}').to_string(),
                    Encoding::Utf8,
                    false,
                ),
                Err(_) => (String::new(), Encoding::Utf8, true),
            },
            Encoding::Utf16Le => {
                let (cow, _, bad) = encoding_rs::UTF_16LE.decode(bytes);
                (cow.into_owned(), Encoding::Utf16Le, bad)
            }
            Encoding::Utf16Be => {
                let (cow, _, bad) = encoding_rs::UTF_16BE.decode(bytes);
                (cow.into_owned(), Encoding::Utf16Be, bad)
            }
            Encoding::Gb18030 => {
                let (cow, _, bad) = encoding_rs::GB18030.decode(bytes);
                (cow.into_owned(), Encoding::Gb18030, bad)
            }
        };
    }
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return match std::str::from_utf8(bytes) {
            Ok(t) => (
                t.trim_start_matches('\u{feff}').to_string(),
                Encoding::Utf8,
                false,
            ),
            Err(_) => {
                let (cow, _, bad) = encoding_rs::GB18030.decode(bytes);
                (cow.into_owned(), Encoding::Gb18030, bad)
            }
        };
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let (cow, _, bad) = encoding_rs::UTF_16LE.decode(bytes);
        return (cow.into_owned(), Encoding::Utf16Le, bad);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let (cow, _, bad) = encoding_rs::UTF_16BE.decode(bytes);
        return (cow.into_owned(), Encoding::Utf16Be, bad);
    }
    match std::str::from_utf8(bytes) {
        Ok(t) => (t.to_string(), Encoding::Utf8, false),
        Err(_) => {
            let (cow, _, bad) = encoding_rs::GB18030.decode(bytes);
            (cow.into_owned(), Encoding::Gb18030, bad)
        }
    }
}

/// 严格解析：引号未闭合、闭引号后还有多余字符都报错。
///
/// 刷新外部数据时用它：解析失败必须整体放弃，旧区域一个格都不能动。
pub fn parse_strict(text: &str, delim: char) -> Result<Vec<Vec<String>>, String> {
    parse_strict_q(text, delim, '"')
}

/// 同 `parse_strict`，但可指定引号字符（部分德语/法语 CSV 用 `'`）。
pub fn parse_strict_q(text: &str, delim: char, quote: char) -> Result<Vec<Vec<String>>, String> {
    parse_rows_while(text, delim, quote, true, false, || true)
}

/// Keep empty logical records so row numbers in a diagnostic still identify the
/// original spreadsheet row. Enforce bounds while scanning, before allocating
/// all columns in a malformed or very wide input.
pub fn bounded_records(
    text: &str,
    delim: char,
    max_rows: usize,
    max_cols: usize,
    max_cells: usize,
    mut keep_going: impl FnMut() -> bool,
) -> Result<Vec<Vec<String>>, String> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut width = 0;
    visit_fields_while(
        text, delim, '"', true,
        || keep_going().then_some(()).ok_or_else(|| "CSV 读取已取消".to_owned()),
        |field, last| {
            width = width.max(row.len() + 1);
            if rows.len() >= max_rows || width > max_cols || (rows.len() + 1).saturating_mul(width) > max_cells {
                return Err("文本附件超出行列或单元格上限，请分区核对".to_owned());
            }
            row.push(field);
            if last {
                rows.push(std::mem::take(&mut row));
            }
            Ok(())
        },
    ).map_err(|e| match e {
        FieldScanError::Syntax(msg) | FieldScanError::Stopped(msg) => msg,
    })?;
    Ok(rows)
}

/// Strict record parsing with cooperative cancellation, including inside multiline fields.
pub fn records_strict_while(text: &str, delim: char, quote: char, keep_going: impl FnMut() -> bool) -> Result<Vec<Vec<String>>, String> {
    parse_rows_while(text, delim, quote, true, true, keep_going)
}

/// 带引号的空串和空白均是用户显式给出的字段。只有整条记录只有一个未加引号的空字段时才跳过。
#[inline]
pub(crate) fn skip_blank_record(cols: usize, quoted: bool, blank: bool) -> bool {
    cols == 1 && !quoted && blank
}

fn parse_rows_while(
    text: &str,
    delim: char,
    quote: char,
    strict: bool,
    skip_whitespace: bool,
    mut keep_going: impl FnMut() -> bool,
) -> Result<Vec<Vec<String>>, String> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    visit_fields_with_quotes(
        text,
        delim,
        quote,
        strict,
        || {
            if keep_going() {
                Ok(())
            } else {
                Err("CSV 读取已取消".to_owned())
            }
        },
        |field, last, quoted| {
            if last && skip_blank_record(
                row.len() + 1, quoted, field.is_empty() || (skip_whitespace && field.trim().is_empty()),
            ) {
                return Ok(());
            }
            row.push(field);
            if last {
                rows.push(std::mem::take(&mut row));
            }
            Ok(())
        },
    )
    .map_err(|e| match e {
        FieldScanError::Syntax(msg) | FieldScanError::Stopped(msg) => msg,
    })?;
    Ok(rows)
}

/// Only syntax errors allow trying a different delimiter or permissive TSV.
/// A consumer's cancellation or resource limit must terminate the whole import.
pub(crate) enum FieldScanError<E> {
    Syntax(String),
    Stopped(E),
}

/// Emit each field immediately, passing true at the end of a logical record.
/// The consumer decides which blank records to skip. No row buffer is required.
pub(crate) fn visit_fields_while<E>(
    text: &str,
    delim: char,
    quote: char,
    strict: bool,
    check: impl FnMut() -> Result<(), E>,
    mut visit: impl FnMut(String, bool) -> Result<(), E>,
) -> Result<(), FieldScanError<E>> {
    visit_fields_with_quotes(text, delim, quote, strict, check, |value, last, _| visit(value, last))
}

/// 保留字段是否被引号包围，不能仅凭解码后的空字符串判断是否跳行。
fn visit_fields_with_quotes<E>(
    text: &str,
    delim: char,
    quote: char,
    strict: bool,
    mut check: impl FnMut() -> Result<(), E>,
    mut visit: impl FnMut(String, bool, bool) -> Result<(), E>,
) -> Result<(), FieldScanError<E>> {
    let mut field = String::new();
    let mut in_quotes = false;
    let mut has_delimiter = false;
    let mut quoted_field = false;
    let mut closed = false;
    let mut line = 1usize;
    let mut chars = text.chars().peekable();
    let mut ticks = 0usize;
    while let Some(ch) = chars.next() {
        if ticks % 8192 == 0 {
            check().map_err(FieldScanError::Stopped)?;
        }
        ticks += 1;
        if in_quotes {
            if ch == quote {
                if chars.peek() == Some(&quote) {
                    field.push(quote);
                    chars.next();
                } else {
                    in_quotes = false;
                    closed = true;
                }
            } else {
                if ch == '\n' {
                    line += 1;
                }
                field.push(ch);
            }
            continue;
        }
        if strict && closed && ch != delim && ch != '\r' && ch != '\n' {
            return Err(FieldScanError::Syntax(format!(
                "第 {line} 行：引号字段结束后还有多余字符"
            )));
        }
        match ch {
            c if c == quote && field.is_empty() => {
                in_quotes = true;
                quoted_field = true;
            }
            c if strict && c == quote && quoted_field => {
                return Err(FieldScanError::Syntax(format!(
                    "第 {line} 行：引号字段结束后还有多余字符"
                )));
            }
            c if c == delim => {
                visit(std::mem::take(&mut field), false, quoted_field).map_err(FieldScanError::Stopped)?;
                has_delimiter = true;
                quoted_field = false;
                closed = false;
            }
            '\r' | '\n' => {
                if ch == '\r' {
                    chars.next_if_eq(&'\n');
                }
                visit(std::mem::take(&mut field), true, quoted_field).map_err(FieldScanError::Stopped)?;
                has_delimiter = false;
                quoted_field = false;
                closed = false;
                line += 1;
            }
            c => field.push(c),
        }
    }
    check().map_err(FieldScanError::Stopped)?;
    if strict && in_quotes {
        return Err(FieldScanError::Syntax(format!(
            "第 {line} 行：引号没有闭合"
        )));
    }
    if !field.is_empty() || has_delimiter || closed {
        visit(field, true, quoted_field).map_err(FieldScanError::Stopped)?;
    }
    Ok(())
}

/// 严格模式的记录视图（跳过空行）
pub fn records_strict(text: &str, delim: char) -> Result<Vec<Vec<String>>, String> {
    records_strict_q(text, delim, '"')
}

/// 可指定引号字符的严格记录视图
pub fn records_strict_q(text: &str, delim: char, quote: char) -> Result<Vec<Vec<String>>, String> {
    records_strict_while(text, delim, quote, || true)
}

/// Summary of a validated CSV stream keeping only a bounded row preview in memory.
pub struct CsvSummary {
    pub preview_rows: Vec<Vec<String>>,
    pub row_count: usize,
    pub cols: usize,
    pub delim: char,
    pub encoding: Encoding,
}

/// Borrow UTF-8 CSV text without copying when valid; fall back to `decode` for UTF-16 / GB18030.
pub fn decode_cow(bytes: &[u8], wanted: Option<Encoding>) -> (std::borrow::Cow<'_, str>, Encoding, bool) {
    if let Some(w) = wanted {
        return match w {
            Encoding::Utf8 => match std::str::from_utf8(bytes) {
                Ok(t) => (
                    std::borrow::Cow::Borrowed(t.strip_prefix('\u{feff}').unwrap_or(t)),
                    Encoding::Utf8,
                    false,
                ),
                Err(_) => (std::borrow::Cow::Borrowed(""), Encoding::Utf8, true),
            },
            Encoding::Utf16Le => {
                let (cow, _, bad) = encoding_rs::UTF_16LE.decode(bytes);
                (cow, Encoding::Utf16Le, bad)
            }
            Encoding::Utf16Be => {
                let (cow, _, bad) = encoding_rs::UTF_16BE.decode(bytes);
                (cow, Encoding::Utf16Be, bad)
            }
            Encoding::Gb18030 => {
                let (cow, _, bad) = encoding_rs::GB18030.decode(bytes);
                (cow, Encoding::Gb18030, bad)
            }
        };
    }
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        if let Ok(t) = std::str::from_utf8(&bytes[3..]) {
            return (std::borrow::Cow::Borrowed(t), Encoding::Utf8, false);
        }
        let (cow, _, bad) = encoding_rs::GB18030.decode(bytes);
        return (cow, Encoding::Gb18030, bad);
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let (cow, _, bad) = encoding_rs::UTF_16LE.decode(bytes);
        return (cow, Encoding::Utf16Le, bad);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let (cow, _, bad) = encoding_rs::UTF_16BE.decode(bytes);
        return (cow, Encoding::Utf16Be, bad);
    }
    match std::str::from_utf8(bytes) {
        Ok(t) => (std::borrow::Cow::Borrowed(t), Encoding::Utf8, false),
        Err(_) => {
            let (cow, _, bad) = encoding_rs::GB18030.decode(bytes);
            (cow, Encoding::Gb18030, bad)
        }
    }
}

/// Same result as [`decode_cow`], but non-UTF-8 decodes run in bounded chunks and poll
/// `keep_going` between chunks, so a cancelled import stops promptly (F30). The decoder is
/// `encoding_rs`' own streaming decoder with the same BOM sniffing and replacement
/// semantics as `Encoding::decode`, so the decoded text is identical.
/// Returns `Err(())` when cancelled.
pub fn decode_cow_while<'a>(
    bytes: &'a [u8],
    wanted: Option<Encoding>,
    keep_going: impl FnMut() -> bool,
) -> Result<(std::borrow::Cow<'a, str>, Encoding, bool), ()> {
    decode_cow_chunked(bytes, wanted, DECODE_CHUNK_BYTES, keep_going)
}

const DECODE_CHUNK_BYTES: usize = 4 * 1024 * 1024;

fn validate_utf8_chunked<'a>(
    bytes: &'a [u8],
    chunk: usize,
    keep_going: &mut impl FnMut() -> bool,
) -> Result<Option<&'a str>, ()> {
    let chunk = chunk.max(1);
    let mut pos = 0usize;
    while pos < bytes.len() {
        if !keep_going() {
            return Err(());
        }
        let mut end = (pos + chunk).min(bytes.len());
        let limit = (end + 3).min(bytes.len());
        while end < limit && (bytes[end] & 0xC0) == 0x80 {
            end += 1;
        }
        if std::str::from_utf8(&bytes[pos..end]).is_err() {
            return Ok(None);
        }
        pos = end;
    }
    // SAFETY: every contiguous slice covering `bytes` was validated as UTF-8 above.
    Ok(Some(unsafe { std::str::from_utf8_unchecked(bytes) }))
}

fn check_ascii_chunked(
    bytes: &[u8],
    chunk: usize,
    keep_going: &mut impl FnMut() -> bool,
) -> Result<bool, ()> {
    let chunk = chunk.max(1);
    let mut pos = 0usize;
    while pos < bytes.len() {
        if !keep_going() {
            return Err(());
        }
        let end = (pos + chunk).min(bytes.len());
        if !bytes[pos..end].is_ascii() {
            return Ok(false);
        }
        pos = end;
    }
    Ok(true)
}

fn decode_cow_chunked<'a>(
    bytes: &'a [u8],
    wanted: Option<Encoding>,
    chunk: usize,
    mut keep_going: impl FnMut() -> bool,
) -> Result<(std::borrow::Cow<'a, str>, Encoding, bool), ()> {
    if !keep_going() {
        return Err(());
    }
    let chunk = chunk.max(1);
    let target = match wanted {
        Some(Encoding::Utf8) => {
            return match validate_utf8_chunked(bytes, chunk, &mut keep_going)? {
                Some(t) => Ok((
                    std::borrow::Cow::Borrowed(t.strip_prefix('\u{feff}').unwrap_or(t)),
                    Encoding::Utf8,
                    false,
                )),
                None => Ok((std::borrow::Cow::Borrowed(""), Encoding::Utf8, true)),
            };
        }
        Some(Encoding::Utf16Le) => (encoding_rs::UTF_16LE, Encoding::Utf16Le),
        Some(Encoding::Utf16Be) => (encoding_rs::UTF_16BE, Encoding::Utf16Be),
        Some(Encoding::Gb18030) => (encoding_rs::GB18030, Encoding::Gb18030),
        None => {
            if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
                if let Some(t) = validate_utf8_chunked(rest, chunk, &mut keep_going)? {
                    return Ok((std::borrow::Cow::Borrowed(t), Encoding::Utf8, false));
                }
                (encoding_rs::GB18030, Encoding::Gb18030)
            } else if bytes.starts_with(&[0xFF, 0xFE]) {
                (encoding_rs::UTF_16LE, Encoding::Utf16Le)
            } else if bytes.starts_with(&[0xFE, 0xFF]) {
                (encoding_rs::UTF_16BE, Encoding::Utf16Be)
            } else if let Some(t) = validate_utf8_chunked(bytes, chunk, &mut keep_going)? {
                return Ok((std::borrow::Cow::Borrowed(t), Encoding::Utf8, false));
            } else {
                (encoding_rs::GB18030, Encoding::Gb18030)
            }
        }
    };
    let (enc, label) = target;
    // Match `encoding_rs::Encoding::decode` BOM sniffing and zero-copy borrow semantics exactly:
    // UTF-8 borrows valid UTF-8, GB18030 borrows pure ASCII, UTF-16LE/BE always return Owned.
    let (eff_enc, bom_len) = encoding_rs::Encoding::for_bom(bytes).unwrap_or((enc, 0));
    let body = &bytes[bom_len..];
    if eff_enc == encoding_rs::UTF_8 {
        if let Some(t) = validate_utf8_chunked(body, chunk, &mut keep_going)? {
            return Ok((std::borrow::Cow::Borrowed(t), label, false));
        }
    } else if eff_enc == encoding_rs::GB18030 {
        if check_ascii_chunked(body, chunk, &mut keep_going)? {
            // SAFETY: verified pure ASCII above.
            let t = unsafe { std::str::from_utf8_unchecked(body) };
            return Ok((std::borrow::Cow::Borrowed(t), label, false));
        }
    }
    let mut decoder = eff_enc.new_decoder_without_bom_handling();
    let mut out = String::new();
    let mut bad = false;
    let mut pos = 0usize;
    loop {
        let end = (pos + chunk).min(body.len());
        let last = end == body.len();
        let mut src = &body[pos..end];
        loop {
            let need = decoder
                .max_utf8_buffer_length(src.len())
                .unwrap_or(src.len().saturating_mul(3).saturating_add(16));
            out.reserve(need);
            let (result, read, replaced) = decoder.decode_to_string(src, &mut out, last);
            bad |= replaced;
            src = &src[read..];
            match result {
                encoding_rs::CoderResult::InputEmpty => break,
                encoding_rs::CoderResult::OutputFull => continue,
            }
        }
        if last {
            break;
        }
        pos = end;
        if !keep_going() {
            return Err(());
        }
    }
    Ok((std::borrow::Cow::Owned(out), label, bad))
}

/// Fast-path preview from the first 64 KiB of a CSV file so the import dialog can render
/// preview rows immediately before background full-tail validation completes.
pub fn read_preview_head(
    path: &std::path::Path,
    wanted: Option<Encoding>,
    quote: char,
    max_rows: usize,
) -> Option<(Vec<Vec<String>>, usize, char, Encoding)> {
    read_preview_head_with_delim(path, wanted, quote, max_rows, None)
}

pub fn read_preview_head_with_delim(
    path: &std::path::Path,
    wanted: Option<Encoding>,
    quote: char,
    max_rows: usize,
    selected: Option<char>,
) -> Option<(Vec<Vec<String>>, usize, char, Encoding)> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0usize;
    while total < buf.len() {
        match file.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(_) => return None,
        }
    }
    if total == 0 {
        return None;
    }
    let eof = total < buf.len();
    buf.truncate(total);
    // Trim incomplete trailing multi-byte sequence when we stopped mid-file.
    if !eof {
        if matches!(wanted, Some(Encoding::Utf16Le | Encoding::Utf16Be))
            || buf.starts_with(&[0xFF, 0xFE])
            || buf.starts_with(&[0xFE, 0xFF])
        {
            if buf.len() % 2 == 1 {
                buf.pop();
            }
        } else if let Err(err) = std::str::from_utf8(&buf) {
            if err.error_len().is_none() {
                buf.truncate(err.valid_up_to());
            }
        }
    }
    let (cow, enc, bad) = decode_cow(&buf, wanted);
    if bad {
        return None;
    }
    let sample = if eof {
        cow.as_ref()
    } else if let Some(nl) = cow.rfind(['\n', '\r']) {
        &cow[..=nl]
    } else {
        return None;
    };
    let delim = selected.unwrap_or_else(|| sniff_with_quote(sample, quote));
    let mut rows = parse_rows_while(sample, delim, quote, false, false, || true).ok()?;
    rows.truncate(max_rows);
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    Some((rows, cols, delim, enc))
}

/// Strictly validate `text` and collect `(preview_rows, row_count, max_cols)` without
/// allocating `String` / `Vec<String>` for rows beyond `preview_limit`.
pub fn scan_summary_while(
    text: &str,
    delim: char,
    quote: char,
    encoding: Encoding,
    preview_limit: usize,
    keep_going: impl FnMut() -> bool,
) -> Result<CsvSummary, String> {
    scan_summary_bounded(text, delim, quote, encoding, preview_limit, (usize::MAX, usize::MAX), keep_going)
}

/// 越界早停时返回的错误文本（与导入向导的边界提示一致）
pub const CSV_OUT_OF_GRID_ERR: &str = "数据超出工作表边界";

/// 同 [`scan_summary_while`]，但行数或列数一旦超过 `(max_rows, max_cols)` 立即以
/// [`CSV_OUT_OF_GRID_ERR`] 早停，而不是扫到文件末尾（F30）。
pub fn scan_summary_bounded(
    text: &str,
    delim: char,
    quote: char,
    encoding: Encoding,
    preview_limit: usize,
    (row_limit, col_limit): (usize, usize),
    mut keep_going: impl FnMut() -> bool,
) -> Result<CsvSummary, String> {
    let mut preview_rows: Vec<Vec<String>> = Vec::with_capacity(preview_limit.min(16));
    let mut preview_row: Vec<String> = Vec::new();
    let mut preview_field = String::new();

    let mut row_count = 0usize;
    let mut max_cols = 0usize;
    let mut cur_cols = 0usize;
    let mut field_non_empty = false;
    let mut field_non_ws = false;
    let mut in_quotes = false;
    let mut quoted_field = false;
    let mut closed = false;
    let mut line = 1usize;

    // Fast byte-level state machine when delimiter and quote are ASCII (standard CSV/TSV).
    if delim.is_ascii() && quote.is_ascii() && delim != '\r' && delim != '\n' && quote != '\r' && quote != '\n' {
        let bytes = text.as_bytes();
        let db = delim as u8;
        let qb = quote as u8;
        let mut i = 0usize;
        let mut seg_start = 0usize;
        let mut last_cancel_check = 0usize;
        while i < bytes.len() {
            if i.saturating_sub(last_cancel_check) >= 8192 {
                last_cancel_check = i;
                if !keep_going() {
                    return Err("CSV 读取已取消".into());
                }
            } else if (i & 8191) == 0 && !keep_going() {
                return Err("CSV 读取已取消".into());
            }
            let collecting = row_count < preview_limit;
            if in_quotes && !collecting {
                let rem = &bytes[i..];
                let window = &rem[..rem.len().min(8192)];
                match crate::xlsx::sheets::stream::simd_memchr2(qb, b'\n', window) {
                    Some(rel) => {
                        if rel > 0 {
                            field_non_empty = true;
                            if !field_non_ws
                                && window[..rel].iter().any(|b| !b.is_ascii_whitespace())
                            {
                                field_non_ws = true;
                            }
                            i += rel;
                        }
                    }
                    None => {
                        field_non_empty = true;
                        if !field_non_ws && window.iter().any(|b| !b.is_ascii_whitespace()) {
                            field_non_ws = true;
                        }
                        i += window.len();
                        continue;
                    }
                }
            } else if !in_quotes
                && !closed
                && !collecting
                && field_non_empty
                && (cur_cols > 0 || field_non_ws)
            {
                let rem = &bytes[i..];
                let window = &rem[..rem.len().min(8192)];
                match crate::xlsx::sheets::stream::simd_memchr3(db, b'\n', b'\r', window) {
                    Some(rel) => {
                        i += rel;
                    }
                    None => {
                        i += window.len();
                        continue;
                    }
                }
            }
            let b = bytes[i];
            if in_quotes {
                if b == qb {
                    if bytes.get(i + 1) == Some(&qb) {
                        if collecting {
                            preview_field.push_str(&text[seg_start..i]);
                            preview_field.push(quote);
                        }
                        field_non_empty = true;
                        field_non_ws = true;
                        i += 2;
                        seg_start = i;
                        continue;
                    }
                    if collecting {
                        preview_field.push_str(&text[seg_start..i]);
                    }
                    in_quotes = false;
                    closed = true;
                    i += 1;
                    seg_start = i;
                    continue;
                }
                if b == b'\n' {
                    line += 1;
                }
                field_non_empty = true;
                if !b.is_ascii_whitespace() {
                    field_non_ws = true;
                }
                i += 1;
                continue;
            }
            if closed && b != db && b != b'\r' && b != b'\n' {
                return Err(format!("第 {line} 行：引号字段结束后还有多余字符"));
            }
            if b == qb && !field_non_empty && !quoted_field {
                in_quotes = true;
                quoted_field = true;
                i += 1;
                seg_start = i;
                continue;
            }
            if b == qb && quoted_field {
                return Err(format!("第 {line} 行：引号字段结束后还有多余字符"));
            }
            if b == db {
                if collecting {
                    if !quoted_field {
                        preview_field.push_str(&text[seg_start..i]);
                    }
                    preview_row.push(std::mem::take(&mut preview_field));
                }
                cur_cols += 1;
                if cur_cols >= col_limit {
                    return Err(CSV_OUT_OF_GRID_ERR.into());
                }
                field_non_empty = false;
                field_non_ws = false;
                quoted_field = false;
                closed = false;
                i += 1;
                seg_start = i;
                continue;
            }
            if matches!(b, b'\n' | b'\r') {
                if collecting {
                    if !quoted_field {
                        preview_field.push_str(&text[seg_start..i]);
                    }
                    preview_row.push(std::mem::take(&mut preview_field));
                }
                cur_cols += 1;
                let skip_row = skip_blank_record(cur_cols, quoted_field, !field_non_ws);
                if !skip_row {
                    max_cols = max_cols.max(cur_cols);
                    if collecting {
                        preview_rows.push(std::mem::take(&mut preview_row));
                    }
                    row_count += 1;
                    if row_count > row_limit || max_cols > col_limit {
                        return Err(CSV_OUT_OF_GRID_ERR.into());
                    }
                } else if collecting {
                    preview_row.clear();
                }
                cur_cols = 0;
                field_non_empty = false;
                field_non_ws = false;
                quoted_field = false;
                closed = false;
                line += 1;
                i += 1 + usize::from(b == b'\r' && bytes.get(i + 1) == Some(&b'\n'));
                seg_start = i;
                continue;
            }
            field_non_empty = true;
            if !b.is_ascii_whitespace() {
                // Non-ASCII UTF-8 bytes (`>= 0x80`): check Unicode whitespace only if single-field candidate.
                if b < 0x80 {
                    field_non_ws = true;
                } else if let Some(ch) = text[i..].chars().next() {
                    if !ch.is_whitespace() {
                        field_non_ws = true;
                    }
                    i += ch.len_utf8();
                    continue;
                }
            }
            i += 1;
        }
        if in_quotes {
            return Err(format!("第 {line} 行：引号没有闭合"));
        }
        if field_non_empty || quoted_field || cur_cols > 0 {
            let collecting = row_count < preview_limit;
            if collecting {
                if !quoted_field && seg_start < bytes.len() {
                    preview_field.push_str(&text[seg_start..bytes.len()]);
                }
                preview_row.push(preview_field);
            }
            cur_cols += 1;
            let skip_row = skip_blank_record(cur_cols, quoted_field, !field_non_ws);
            if !skip_row {
                max_cols = max_cols.max(cur_cols);
                if collecting {
                    preview_rows.push(preview_row);
                }
                row_count += 1;
                if row_count > row_limit || max_cols > col_limit {
                    return Err(CSV_OUT_OF_GRID_ERR.into());
                }
            }
        }
        return Ok(CsvSummary {
            preview_rows,
            row_count,
            cols: max_cols,
            delim,
            encoding,
        });
    }

    // 非 ASCII 也按逻辑记录判界。字段结束符已经证明后面还有一列，
    // 不必等待超宽行的其余字段，更不必在预览之外留存整份记录。
    visit_fields_with_quotes(
        text, delim, quote, true,
        || keep_going().then_some(()).ok_or_else(|| "CSV 读取已取消".to_owned()),
        |field, last, quoted| {
            if last && skip_blank_record(cur_cols + 1, quoted, field.trim().is_empty()) {
                return Ok(());
            }
            cur_cols += 1;
            if row_count >= row_limit || cur_cols > col_limit || (!last && cur_cols == col_limit) {
                return Err(CSV_OUT_OF_GRID_ERR.to_owned());
            }
            if row_count < preview_limit {
                preview_row.push(field);
                if last {
                    #[cfg(test)]
                    crate::capacity::expansion_cost::add("csv.buffered_rows", 1);
                    preview_rows.push(std::mem::take(&mut preview_row));
                }
            }
            if last {
                max_cols = max_cols.max(cur_cols);
                row_count += 1;
                cur_cols = 0;
            }
            Ok(())
        },
    ).map_err(|e| match e {
        FieldScanError::Syntax(msg) | FieldScanError::Stopped(msg) => msg,
    })?;
    Ok(CsvSummary {
        preview_rows,
        row_count,
        cols: max_cols,
        delim,
        encoding,
    })
}

/// Partition validated ASCII-delimited/quoted CSV `text` into up to `target_chunks` slices
/// `(byte_start, byte_end, starting_logical_row_index)` split strictly at an unquoted CR, LF or CRLF.
pub fn partition_csv_chunks(
    text: &str,
    delim: char,
    quote: char,
    target_chunks: usize,
) -> Option<Vec<(usize, usize, usize)>> {
    if !delim.is_ascii()
        || !quote.is_ascii()
        || delim == '\r'
        || delim == '\n'
        || quote == '\r'
        || quote == '\n'
        || text.is_empty()
    {
        return None;
    }
    let chunks = target_chunks.max(1);
    let bytes = text.as_bytes();
    let target_bytes = (bytes.len() / chunks).max(256 * 1024);
    let db = delim as u8;
    let qb = quote as u8;

    let mut out = Vec::with_capacity(chunks);
    let mut chunk_start = 0usize;
    let mut chunk_row_start = 0usize;
    let mut next_split_at = target_bytes;

    let mut row_count = 0usize;
    let mut cur_cols = 0usize;
    let mut field_non_empty = false;
    let mut field_non_ws = false;
    let mut in_quotes = false;
    let mut quoted_field = false;
    let mut i = 0usize;

    while i < bytes.len() {
        if in_quotes {
            if let Some(rel) = crate::xlsx::sheets::stream::simd_memchr(qb, &bytes[i..]) {
                i += rel;
                if bytes.get(i + 1) == Some(&qb) {
                    i += 2;
                    continue;
                }
                in_quotes = false;
                i += 1;
                continue;
            } else {
                break;
            }
        } else if field_non_empty && (cur_cols > 0 || field_non_ws) {
            match crate::xlsx::sheets::stream::simd_memchr3(db, b'\n', b'\r', &bytes[i..]) {
                Some(rel) => {
                    i += rel;
                }
                None => {
                    break;
                }
            }
        }
        let b = bytes[i];
        if in_quotes {
            if b == qb {
                if bytes.get(i + 1) == Some(&qb) {
                    i += 2;
                    continue;
                }
                in_quotes = false;
            }
            i += 1;
            continue;
        }
        if b == qb && !field_non_empty && !quoted_field {
            in_quotes = true;
            quoted_field = true;
            i += 1;
            continue;
        }
        if b == db {
            cur_cols += 1;
            field_non_empty = false;
            field_non_ws = false;
            quoted_field = false;
            i += 1;
            continue;
        }
        if matches!(b, b'\n' | b'\r') {
            cur_cols += 1;
            let skip_row = skip_blank_record(cur_cols, quoted_field, !field_non_ws);
            if !skip_row {
                row_count += 1;
            }
            cur_cols = 0;
            field_non_empty = false;
            field_non_ws = false;
            quoted_field = false;
            let line_end = i + 1 + usize::from(b == b'\r' && bytes.get(i + 1) == Some(&b'\n'));
            if line_end >= next_split_at && out.len() + 1 < chunks && line_end < bytes.len() {
                out.push((chunk_start, line_end, chunk_row_start));
                chunk_start = line_end;
                chunk_row_start = row_count;
                next_split_at = line_end + target_bytes;
            }
            i = line_end;
            continue;
        }
        field_non_empty = true;
        if b < 0x80 {
            if !b.is_ascii_whitespace() {
                field_non_ws = true;
            }
            i += 1;
        } else if let Some(ch) = text[i..].chars().next() {
            if !ch.is_whitespace() {
                field_non_ws = true;
            }
            i += ch.len_utf8();
        } else {
            i += 1;
        }
    }
    if chunk_start < bytes.len() {
        out.push((chunk_start, bytes.len(), chunk_row_start));
    }
    Some(out)
}

/// 记录模式：跳过完全空行，但**保留**字段内的换行与引号。
pub fn records(text: &str, delim: char) -> Vec<Vec<String>> {
    parse_rows_while(text, delim, '"', false, true, || true)
        .expect("permissive CSV parsing without cancellation cannot fail")
}

/// Append one quoted or unquoted field, without its delimiter or line ending.
pub fn write_csv_escaped_bytes(out: &mut Vec<u8>, s: &str, delim: char) {
    let bytes = s.as_bytes();
    let need_quote = if delim.is_ascii() {
        let db = delim as u8;
        crate::xlsx::sheets::stream::simd_memchr3(db, b'"', b'\n', bytes).is_some()
            || crate::xlsx::sheets::stream::simd_memchr(b'\r', bytes).is_some()
    } else {
        s.chars().any(|c| c == delim || c == '"' || c == '\n' || c == '\r')
    };
    if !need_quote {
        out.extend_from_slice(bytes);
        return;
    }
    write_csv_quoted_bytes(out, s);
}

fn write_csv_quoted_bytes(out: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    out.push(b'"');
    let mut pos = 0usize;
    while pos < bytes.len() {
        match crate::xlsx::sheets::stream::simd_memchr(b'"', &bytes[pos..]) {
            Some(rel) => {
                out.extend_from_slice(&bytes[pos..pos + rel + 1]);
                out.push(b'"');
                pos += rel + 1;
            }
            None => {
                out.extend_from_slice(&bytes[pos..]);
                break;
            }
        }
    }
    out.push(b'"');
}

/// Stream `sheet` to `writer` as RFC-4180 CSV/TSV without materializing an intermediate
/// `Vec<Vec<String>>`, formatting numbers via `zmij` when `num_format` is General/empty.
pub fn export_sheet_csv_writer(
    sheet: &crate::model::Sheet,
    styles: &crate::style::StyleTable,
    date_system: crate::model::DateSystem,
    writer: impl std::io::Write,
    delim: char,
) -> std::io::Result<()> {
    write_encoded_csv(sheet, styles, date_system, writer, delim, Encoding::Utf8, false)
}

fn encode_chunk<'a>(text: &'a str, encoding: Encoding, scratch: &'a mut Vec<u8>) -> std::borrow::Cow<'a, [u8]> {
    use std::borrow::Cow;
    match encoding {
        Encoding::Utf8 => Cow::Borrowed(text.as_bytes()),
        Encoding::Gb18030 => encoding_rs::GB18030.encode(text).0,
        Encoding::Utf16Le | Encoding::Utf16Be => {
            scratch.clear();
            for unit in text.encode_utf16() {
                let bytes = if encoding == Encoding::Utf16Le { unit.to_le_bytes() } else { unit.to_be_bytes() };
                scratch.extend_from_slice(&bytes);
            }
            Cow::Borrowed(scratch.as_slice())
        }
    }
}

/// Stream the approved encoding directly. Only one field, a bounded run of
/// delimiters and the file buffer are retained, independent of the row count.
///
/// 只有一列时，空行和纯空白行写成带引号的字段。读取端会跳过没有引号的单字段空行，
/// 直接写空行会让后面的数据上移。
fn write_encoded_csv(
    sheet: &crate::model::Sheet,
    styles: &crate::style::StyleTable,
    date_system: crate::model::DateSystem,
    writer: impl std::io::Write,
    delim: char,
    encoding: Encoding,
    utf8_bom: bool,
) -> std::io::Result<()> {
    use std::io::Write;
    let mut writer = std::io::BufWriter::with_capacity(256 * 1024, writer);
    match encoding {
        Encoding::Utf8 if utf8_bom => writer.write_all(b"\xef\xbb\xbf")?,
        Encoding::Utf16Le => writer.write_all(b"\xff\xfe")?,
        Encoding::Utf16Be => writer.write_all(b"\xfe\xff")?,
        _ => {}
    }
    let Some((_, _, max_r, max_c)) = sheet.used_bounds() else {
        return writer.flush();
    };
    let mut scratch = Vec::new();
    let newline = encode_chunk("\n", encoding, &mut scratch).into_owned();
    let empty_field = encode_chunk("\"\"", encoding, &mut scratch).into_owned();
    let single_column = max_c == 0;
    // 竖线等分隔符本来就要手动选，多加引号帮不上识别，只会让简单切分的接收方读到引号。
    // 单列文件里没有分隔符，读取时总是自动识别。
    let sniffed = single_column || SNIFF_DELIMS.contains(&delim);
    let candidates = SNIFF_DELIMS.into_iter().filter(|_| sniffed);
    let mut quoted_ascii = [false; 256];
    for ch in ['"', '\r', '\n', delim].into_iter().chain(candidates).filter(char::is_ascii) {
        quoted_ascii[ch as usize] = true;
    }
    let mut delim_utf8 = [0; 4];
    let delim_bytes = encode_chunk(delim.encode_utf8(&mut delim_utf8), encoding, &mut scratch);
    let width = delim_bytes.len();
    let block = max_c.clamp(1, 16_384);
    let separators = delim_bytes.repeat(block as usize);
    let write_gap = |writer: &mut std::io::BufWriter<_>, mut count: u32| -> std::io::Result<()> {
        while count > 0 {
            let n = count.min(block);
            writer.write_all(&separators[..n as usize * width])?;
            count -= n;
        }
        Ok(())
    };
    let mut buf = Vec::new();
    let mut escaped = Vec::new();
    let mut it = sheet.cells().iter_rect_views((0, 0, max_r, max_c)).peekable();

    for r in 0..=max_r {
        let mut last_col = 0u32;
        let mut row_has_field = false;
        while let Some(&(pos, view)) = it.peek() {
            if pos.row != r {
                break;
            }
            let _ = it.next();
            row_has_field = true;
            write_gap(&mut writer, pos.col - last_col)?;
            last_col = pos.col;
            buf.clear();
            let sid = sheet.style_of(pos.row, pos.col);
            let fmt = if sid == 0 {
                ""
            } else {
                styles.get(sid).format.as_str()
            };
            let plain_num = fmt.is_empty() || fmt.eq_ignore_ascii_case("General");
            let val_cow = view.value();
            match val_cow.as_ref() {
                crate::model::Value::Empty => {}
                crate::model::Value::Number(n) if plain_num && n.is_finite() => {
                    let n = if *n == 0.0 { 0.0 } else { *n };
                    let iv = n as i64;
                    if (iv as f64) == n && iv.unsigned_abs() < 10_000_000_000_000_000 {
                        let _ = std::io::Write::write_fmt(&mut buf, format_args!("{iv}"));
                    } else {
                        let _ = serde_json::to_writer(&mut buf, &n);
                    }
                }
                crate::model::Value::Bool(b) if plain_num => {
                    buf.extend_from_slice(if *b { b"TRUE" } else { b"FALSE" });
                }
                crate::model::Value::Error(e) => {
                    buf.extend_from_slice(e.text().as_bytes());
                }
                crate::model::Value::Text(s) if plain_num => buf.extend_from_slice(s.as_bytes()),
                owned => buf.extend_from_slice(crate::style::format_value_in(date_system, owned, fmt).as_bytes()),
            }
            let raw = std::str::from_utf8(&buf).map_err(std::io::Error::other)?;
            let quoted = raw.bytes().any(|b| quoted_ascii[b as usize])
                || (!delim.is_ascii() && raw.contains(delim))
                || (single_column && raw.trim().is_empty());
            let buf = if quoted {
                escaped.clear();
                write_csv_quoted_bytes(&mut escaped, raw);
                &escaped
            } else {
                &buf
            };
            if encoding == Encoding::Utf8 {
                writer.write_all(&buf)?;
            } else {
                let text = std::str::from_utf8(&buf).map_err(std::io::Error::other)?;
                writer.write_all(&encode_chunk(text, encoding, &mut scratch))?;
            }
        }
        if single_column && !row_has_field {
            writer.write_all(&empty_field)?;
        }
        write_gap(&mut writer, max_c - last_col)?;
        writer.write_all(&newline)?;
    }
    writer.flush()
}

/// Stream `sheet` to `path` as UTF-8 CSV/TSV with a 256 KiB buffered writer.
pub fn export_sheet_csv(
    sheet: &crate::model::Sheet,
    styles: &crate::style::StyleTable,
    date_system: crate::model::DateSystem,
    path: &std::path::Path,
    delim: char,
) -> std::io::Result<()> {
    export_sheet_csv_encoded(sheet, styles, date_system, path, delim, Encoding::Utf8, false)
}

/// 将工作表导出为指定编码（UTF-8 / UTF-8 BOM / GB18030-GBK / UTF-16LE）与自定义分隔符的 CSV 字节流。
pub fn export_sheet_csv_bytes(
    sheet: &crate::model::Sheet,
    styles: &crate::style::StyleTable,
    date_system: crate::model::DateSystem,
    delim: char,
    encoding: Encoding,
    utf8_bom: bool,
) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    write_encoded_csv(sheet, styles, date_system, &mut out, delim, encoding, utf8_bom)?;
    Ok(out)
}

/// 按指定编码与分隔符导出工作表到 CSV/TSV 文件。
pub fn export_sheet_csv_encoded(
    sheet: &crate::model::Sheet,
    styles: &crate::style::StyleTable,
    date_system: crate::model::DateSystem,
    path: &std::path::Path,
    delim: char,
    encoding: Encoding,
    utf8_bom: bool,
) -> std::io::Result<()> {
    let target = crate::xlsx::SaveTarget::capture(path).map_err(std::io::Error::other)?;
    export_sheet_csv_to_target(sheet, styles, date_system, &target, delim, encoding, utf8_bom)
}

/// Immutable view at export dispatch. Only a pending calculation needs a
/// workbook snapshot, since its inputs may reference other worksheets.
pub enum CsvExportSnapshot {
    Ready(Box<crate::Sheet>, crate::style::StyleTable, crate::model::DateSystem),
    Pending(Box<crate::Workbook>, usize),
}

impl CsvExportSnapshot {
    pub fn capture(wb: &crate::Workbook, si: usize, needs_calculation: bool) -> Self {
        if needs_calculation && !wb.calc_manual {
            Self::Pending(Box::new(wb.clone()), si)
        } else {
            Self::Ready(Box::new(wb.sheet(si).clone()), wb.styles.clone(), wb.date_system)
        }
    }

    /// Consume only the detached copy. Export never acknowledges a save or
    /// installs calculated cells back into the document being edited.
    pub fn write_to_target(
        self,
        target: &crate::xlsx::SaveTarget,
        delim: char,
        encoding: Encoding,
        utf8_bom: bool,
    ) -> std::io::Result<()> {
        match self {
            Self::Ready(sheet, styles, system) => {
                export_sheet_csv_to_target(&sheet, &styles, system, target, delim, encoding, utf8_bom)
            }
            Self::Pending(mut wb, si) => {
                crate::formula::recalc_all(&mut wb);
                export_sheet_csv_to_target(
                    wb.sheet(si), &wb.styles, wb.date_system, target, delim, encoding, utf8_bom,
                )
            }
        }
    }
}

/// Export to the exact destination the user approved before recalculating the sheet.
pub fn export_sheet_csv_to_target(
    sheet: &crate::model::Sheet,
    styles: &crate::style::StyleTable,
    date_system: crate::model::DateSystem,
    target: &crate::xlsx::SaveTarget,
    delim: char,
    encoding: Encoding,
    utf8_bom: bool,
) -> std::io::Result<()> {
    let path = target.path();
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(std::path::Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    write_encoded_csv(sheet, styles, date_system, temp.as_file_mut(), delim, encoding, utf8_bom)?;
    temp.as_file().sync_all()?;
    target.commit_export(&temp.into_temp_path())
}

#[cfg(test)]
mod bounded_summary_cases {
    use super::*;
    use crate::capacity::expansion_cost::observe;

    #[test]
    fn quoted_empty_records_keep_positions_in_preview_and_strict_readers() {
        for (d, q) in [(',', '"'), ('，', '"'), (',', '＂'), ('，', '＂')] {
            for ending in ["", "\n", "\r\n"] {
                let text = format!("{q}{q}\n\n22\r\n{q} \t{q}\n{q}{q}{ending}");
                let expected = vec![vec![""], vec!["22"], vec![" \t"], vec![""]];
                for limit in [0, 1, 4] {
                    let seen = scan_summary_bounded(&text, d, q, Encoding::Utf8, limit, (4, 1), || true).unwrap();
                    assert_eq!((seen.row_count, seen.cols), (4, 1), "{d} {text:?}");
                    assert_eq!(seen.preview_rows, expected[..limit]);
                }
                let overflow = scan_summary_bounded(&text, d, q, Encoding::Utf8, 1, (3, 1), || true);
                assert_eq!(overflow.err().as_deref(), Some(CSV_OUT_OF_GRID_ERR));
                assert_eq!(records_strict_q(&text, d, q).unwrap(), expected);
                assert_eq!(parse_strict_q(&text, d, q).unwrap(), expected);
            }
            let pair = format!("{q}{q}{d}{q}{q}");
            assert_eq!(records_strict_q(&pair, d, q).unwrap(), [vec!["", ""]]);
            let overflow = format!("22\n{q}{q}\n{q}unfinished");
            let stop = scan_summary_bounded(&overflow, d, q, Encoding::Utf8, 0, (1, 1), || true);
            assert_eq!(stop.err().as_deref(), Some(CSV_OUT_OF_GRID_ERR));
        }
        // 保留诊断记录号的读取器不跳过物理空行。带引号的空字段也是一行，即使 EOF 没有换行。
        let text = "\n\"\"\n22\n\"\"";
        assert_eq!(
            bounded_records(text, ',', 4, 1, 4, || true).unwrap(),
            [vec![""], vec![""], vec!["22"], vec![""]]
        );
        assert!(bounded_records(text, ',', 3, 1, 3, || true).is_err());
        for read in [parse, records] {
            assert_eq!(read(text, ','), [vec![""], vec!["22"], vec![""]]);
        }
        let space = "  \n\" \"";
        assert_eq!(parse(space, ','), [vec!["  "], vec![" "]]);
        assert_eq!(parse_strict(space, ',').unwrap(), [vec!["  "], vec![" "]]);
        assert_eq!(records(space, ','), [vec![" "]]);
        assert_eq!(records_strict(space, ',').unwrap(), [vec![" "]]);
    }

    #[test]
    fn summary_stops_before_the_unread_tail_for_wide_quotes_and_delimiters() {
        for (d, q) in [(',', '"'), (',', '＂'), ('，', '"'), ('，', '＂')] {
            let line = format!("{q}a\nb{q}{d}{q}x{q}{q}y{q}\n\n");
            let source = line.repeat(4);
            let exact = scan_summary_bounded(&source, d, q, Encoding::Utf8, 2, (4, 2), || true).unwrap();
            assert_eq!((exact.row_count, exact.cols, exact.preview_rows.len()), (4, 2, 2));
            assert_eq!(exact.preview_rows[0], ["a\nb".to_owned(), format!("x{q}y")]);
            let large = format!("{}{q}unfinished", "1\n".repeat(30_000));
            let (result, work) =
                observe(None, || scan_summary_bounded(&large, d, q, Encoding::Utf8, 8, (4, 2), || true));
            eprintln!(
                "delimiter={d} quote={q} buffered_rows={} result={:?}",
                work.get("csv.buffered_rows"),
                result.as_ref().err()
            );
            assert!(work.get("csv.buffered_rows") <= 4);
            assert_eq!(result.err().as_deref(), Some(CSV_OUT_OF_GRID_ERR));
            let early = format!("1\n2\n3\n{q}unfinished");
            let syntax = scan_summary_bounded(&early, d, q, Encoding::Utf8, 8, (4, 2), || true).err().unwrap();
            assert_ne!(syntax, CSV_OUT_OF_GRID_ERR);
            let wider = format!("{source}1{d}2{d}3\n");
            let all = scan_summary_bounded(&wider, d, q, Encoding::Utf8, 1, (5, 3), || true).unwrap();
            assert_eq!((all.row_count, all.cols, all.preview_rows.len()), (5, 3, 1));
            let full = scan_summary_bounded(&wider, d, q, Encoding::Utf8, 1, (5, 2), || true);
            assert_eq!(full.err().as_deref(), Some(CSV_OUT_OF_GRID_ERR));
            let rows = line.repeat(1_000);
            let (normal, work) =
                observe(None, || scan_summary_bounded(&rows, d, q, Encoding::Utf8, 3, (1_000, 2), || true));
            assert_eq!(normal.unwrap().row_count, 1_000);
            if !d.is_ascii() || !q.is_ascii() {
                assert_eq!(work.get("csv.buffered_rows"), 3);
            }
            let mut checks = 0;
            let stopped = scan_summary_bounded(&large, d, q, Encoding::Utf8, 3, (40_000, 2), || {
                checks += 1;
                checks < 2
            });
            assert!(stopped.err().unwrap().contains("取消"));
            let stop = scan_summary_bounded(&large, d, q, Encoding::Utf8, 3, (40_000, 2), || false);
            assert!(stop.err().unwrap().contains("取消"));
        }
    }
}

#[cfg(test)]
mod export_roundtrip_cases;
