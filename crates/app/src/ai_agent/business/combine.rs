//! Typed, read-only union of sources. Only a new export keeps detail values.
//! Schema checks always use all fields, never a truncated model preview.
use super::{Table, layout};
use crate::ai_sandbox::io_helpers::MAX_XLSX_EXPORT_CELLS;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

const SHOW_FIELDS: usize = 24;
const SHOW_SOURCES: usize = 8;
const MAX_TEXT_BYTES: usize = 64 * 1024 * 1024;
const ORIGIN: [&str; 2] = ["来源序号", "原始行号"];

pub(crate) struct Combine {
    fields: Vec<String>,
    explicit: bool,
    sources: usize,
    rows: usize,
    processed_rows: usize,
    mappings: Vec<Value>,
    truncated: bool,
    export: Option<Export>,
    failed: bool,
}

struct Export {
    detail: Vec<Value>,
    sources: Vec<Value>,
    mappings: Vec<Value>,
    cells: usize,
    text_bytes: usize,
}

impl Export {
    fn new() -> Self {
        let sources = json!([
            "来源序号",
            "来源文件",
            "工作表",
            "原始范围",
            "表头行",
            "表头层数",
            "明细行数",
            "排除合计行",
            "排除重复表头行"
        ]);
        let mappings = json!(["来源序号", "目标字段", "原始列号", "原始表头", "对应依据"]);
        Self {
            cells: sources.as_array().unwrap().len() + mappings.as_array().unwrap().len(),
            sources: vec![sources],
            mappings: vec![mappings],
            detail: vec![],
            text_bytes: 0,
        }
    }

    fn add_text(&mut self, bytes: usize) -> Result<(), String> {
        self.text_bytes = self.text_bytes.saturating_add(bytes);
        if self.text_bytes > MAX_TEXT_BYTES {
            return Err("汇总文本超过 64 MiB，请按来源分批导出".into());
        }
        Ok(())
    }

    fn add(
        &mut self,
        table: &Table,
        id: usize,
        fields: &[String],
        order: &[usize],
        explicit: bool,
    ) -> Result<(), String> {
        // All cells count against the exporter limit, including blanks, headers
        // and the two traceability sheets. Check before constructing detail rows.
        let width = fields.len() + ORIGIN.len();
        let cost = (table.details.len() + usize::from(id == 1)).saturating_mul(width)
            + self.sources[0].as_array().unwrap().len()
            + fields.len() * self.mappings[0].as_array().unwrap().len();
        self.cells = self.cells.saturating_add(cost);
        if self.cells > MAX_XLSX_EXPORT_CELLS {
            return Err(format!(
                "汇总及来源清单超过 {MAX_XLSX_EXPORT_CELLS} 格，请按来源分批导出"
            ));
        }
        if id == 1 {
            let header = ORIGIN
                .iter()
                .map(|s| json!(s))
                .chain(fields.iter().cloned().map(Value::String));
            self.detail.push(Value::Array(header.collect()));
        }
        self.sources.push(json!([
            id,
            table.source.path.as_deref().unwrap_or("当前工作簿"),
            table.sheet,
            table.source.range,
            table.start + table.layout.header,
            table.layout.depth,
            table.details.len(),
            table.layout.totals.len(),
            table.layout.repeated.len()
        ]));
        for (name, &c) in fields.iter().zip(order) {
            let old = &table.layout.fields[c];
            self.add_text(name.len() + old.len())?;
            let how = if explicit {
                "指定列"
            } else if old == name {
                "同名"
            } else {
                "规范化或同义字段"
            };
            self.mappings
                .push(json!([id, name, table.first + c, old, how]));
        }
        Ok(())
    }

    fn sheets(self) -> Vec<Value> {
        let sheet = |name: &str, rows: Vec<Value>, widths: Value| {
            let mut data = json!({"name":name,"col_widths":widths});
            data["rows"] = Value::Array(rows);
            data
        };
        vec![
            sheet("汇总明细", self.detail, json!({"A":100,"B":100})),
            sheet(
                "来源清单",
                self.sources,
                json!({"A":100,"B":280,"C":170,"D":150,"E":100,"F":100,"G":110,"H":120,"I":160}),
            ),
            sheet(
                "字段映射",
                self.mappings,
                json!({"A":100,"B":210,"C":100,"D":210,"E":180}),
            ),
        ]
    }
}

fn check_text(s: &str) -> Result<(), String> {
    let trimmed = s.trim();
    if trimmed.starts_with('#') && sheetcore::formula::ErrKind::from_text(trimmed).is_some() {
        return Err("含表格错误值，请先核实来源".into());
    }
    if s.encode_utf16().count() > 32767 {
        return Err("单元格文本超过 Excel 长度上限".into());
    }
    Ok(())
}

fn resolve(
    table: &Table,
    columns: Option<Value>,
    expected: &[String],
) -> Result<(Vec<String>, Vec<usize>), String> {
    let explicit = columns.is_some();
    if table.layout.uncertain && (!explicit || table.source.header_row.is_none()) {
        return Err("表头或字段不明确，请核对并指定 header_row 和 columns".into());
    }
    let chosen = if let Some(columns) = columns {
        let Value::Object(map) = columns else {
            return Err("columns 需要目标字段名到原始列号或字母的字典".into());
        };
        if map.is_empty() || map.len() > table.layout.fields.len() {
            return Err("columns 不能为空或超过原表列数".into());
        }
        let mut cols = map
            .into_iter()
            .map(|(key, col)| Ok((key, table.column(&col)?)))
            .collect::<Result<Vec<_>, String>>()?;
        cols.sort_by_key(|(_, c)| *c);
        if cols.windows(2).any(|w| w[0].1 == w[1].1) {
            return Err("同一原始列不能映射到多个目标字段".into());
        }
        cols
    } else {
        table
            .layout
            .fields
            .iter()
            .cloned()
            .enumerate()
            .map(|(i, name)| (name, i))
            .collect()
    };
    let mut unique = HashSet::new();
    let mut by_field = HashMap::new();
    for (name, c) in &chosen {
        check_text(name)?;
        check_text(&table.layout.fields[*c])?;
        let canonical = layout::canonical(name);
        if name.len() > 384
            || canonical.is_empty()
            || ORIGIN.contains(&canonical.as_str())
            || !unique.insert(canonical.clone())
        {
            return Err("目标字段为空、过长、重复或与来源序号、原始行号冲突".into());
        }
        by_field.insert(if explicit { name.clone() } else { canonical }, *c);
    }
    if expected.is_empty() {
        return Ok(chosen.into_iter().unzip());
    }
    if expected.len() != by_field.len() {
        return Err("字段数量与首份来源不同，不能自动丢弃或补齐列，请逐份指定 columns".into());
    }
    let order = expected
        .iter()
        .map(|name| {
            let key = if explicit {
                name.clone()
            } else {
                layout::canonical(name)
            };
            by_field.get(&key).copied().ok_or_else(|| {
                format!(
                    "字段「{}」无法与首份来源唯一对应，请核对 columns",
                    name.chars().take(48).collect::<String>()
                )
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok((Vec::new(), order))
}

impl Combine {
    pub(crate) fn new(export: bool) -> Self {
        Self {
            fields: vec![],
            explicit: false,
            sources: 0,
            rows: 0,
            processed_rows: 0,
            mappings: vec![],
            truncated: false,
            export: export.then(Export::new),
            failed: false,
        }
    }

    pub(crate) fn push(&mut self, mut table: Table, columns: Option<Value>) -> Result<(), String> {
        if self.failed {
            return Err("上一个来源未通过检查，请修正后重新汇总".into());
        }
        // Never let a caller recover a partial export after a failed push.
        self.failed = true;
        let id = self.sources + 1;
        let fail = |reason: String| format!("第 {id} 份来源，{reason}");
        if self.sources > 0 && self.explicit != columns.is_some() {
            return Err(fail("请为全部来源指定 columns，或全部使用自动对应".into()));
        }
        self.explicit = columns.is_some();
        table.check_totals().map_err(fail)?;
        let (fields, order) = resolve(&table, columns, &self.fields).map_err(fail)?;
        if id == 1 {
            self.fields = fields;
        }
        let cols: HashSet<usize> = order.iter().copied().collect();
        for position in &table.cached {
            let r = position[0]
                .as_u64()
                .ok_or_else(|| fail("公式位置无效".into()))? as usize;
            let c = position[1]
                .as_u64()
                .ok_or_else(|| fail("公式位置无效".into()))? as usize;
            if cols.contains(&c)
                && r >= table.layout.header
                && table.layout.totals.binary_search(&r).is_err()
                && table.layout.repeated.binary_search(&r).is_err()
            {
                return Err(fail(format!(
                    "第 {} 行第 {} 列含附件公式缓存，请先重算并提供已核实的值",
                    table.start + r,
                    table.first + c
                )));
            }
        }
        if let Some(out) = &mut self.export {
            out.add(&table, id, &self.fields, &order, self.explicit)
                .map_err(fail)?;
        }
        for &r in &table.details {
            let mut row = if self.export.is_some() {
                Vec::with_capacity(order.len() + 2)
            } else {
                Vec::new()
            };
            if self.export.is_some() {
                row.extend([json!(id), json!(table.start + r)]);
            }
            for &c in &order {
                let value = table.rows[r]
                    .get_mut(c)
                    .map(Value::take)
                    .unwrap_or(Value::Null);
                let at = |why: String| {
                    fail(format!(
                        "第 {} 行第 {} 列，{why}",
                        table.start + r,
                        table.first + c
                    ))
                };
                match &value {
                    Value::String(s) => {
                        check_text(s).map_err(at)?;
                        if let Some(out) = &mut self.export {
                            out.add_text(s.len())?;
                        }
                    }
                    Value::Object(_) | Value::Array(_) => {
                        return Err(at("只能汇总普通单元格值".into()));
                    }
                    _ => {}
                }
                if self.export.is_some() {
                    row.push(value);
                }
            }
            if let Some(out) = &mut self.export {
                out.detail.push(Value::Array(row));
            }
            self.processed_rows += 1;
        }
        self.sources += 1;
        self.rows += table.details.len();
        if self.sources <= SHOW_SOURCES {
            let columns: Vec<_> = order
                .iter()
                .take(SHOW_FIELDS)
                .map(|&c| table.first + c)
                .collect();
            let path = table.source.path.as_deref().unwrap_or("当前工作簿");
            let range = table.source.range.as_deref();
            self.truncated |= path.chars().count() > 96
                || table.sheet.chars().count() > 64
                || range.is_some_and(|r| r.chars().count() > 40);
            self.mappings.push(json!({
                "source":id,"path":path.chars().take(96).collect::<String>(),
                "sheet":table.sheet.chars().take(64).collect::<String>(),
                "range":range.map(|r| r.chars().take(40).collect::<String>()),
                "header_row":table.start+table.layout.header,"rows":table.details.len(),
                "skipped_totals":table.layout.totals.len(),"skipped_headers":table.layout.repeated.len(),
                "columns":columns,
            }));
        } else {
            self.truncated = true;
        }
        self.failed = false;
        Ok(())
    }

    pub(crate) fn finish(mut self) -> Result<(Value, Option<Vec<Value>>), String> {
        if self.failed || self.sources < 2 {
            return Err("至少需要两份全部通过检查的来源才能汇总".into());
        }
        if self.processed_rows != self.rows {
            return Err("合并明细行数与来源清单不符，未生成汇总".into());
        }
        self.truncated |= self.fields.len() > SHOW_FIELDS;
        let fields = self
            .fields
            .iter()
            .take(SHOW_FIELDS)
            .map(|s| {
                self.truncated |= s.chars().count() > 40;
                s.chars().take(40).collect::<String>()
            })
            .collect::<Vec<_>>();
        let summary = json!({"sources":self.sources,"rows":self.rows,"mapped":true,
            "partitions":self.sources,"partitioned_rows":self.processed_rows,
            "explicit":self.explicit,"fields":fields,"field_count":self.fields.len(),
            "mappings":self.mappings,"truncated":self.truncated});
        Ok((summary, self.export.map(Export::sheets)))
    }
}

#[cfg(test)]
mod tests {
    use super::super::Source;
    use super::*;

    fn source(path: &str, start: usize, first: usize, rows: Value) -> Table {
        Table::new(
            Source::parse(&json!({"path":path,"header_row":start})).unwrap(),
            json!({"rows":rows,"sheet":"明细","start_row":start,"start_col":first}),
        )
        .unwrap()
    }

    #[test]
    fn combine_aligns_aliases_and_preserves_original_rows_and_types() {
        let mut result = Combine::new(true);
        result
            .push(
                source(
                    "/input/A.xlsx",
                    40,
                    3,
                    json!([
                        ["订单编号", "金额", "客户名"],
                        ["001", 1.25, "=A1"],
                        ["订单编号", "金额", "客户名"],
                        ["002", 2.50, true],
                        ["合计", 3.75, null]
                    ]),
                ),
                None,
            )
            .unwrap();
        result
            .push(
                source(
                    "/input/B.xlsx",
                    9,
                    6,
                    json!([["客户名称", "订单号", "金额"], ["乙", "003", 3]]),
                ),
                None,
            )
            .unwrap();
        let (info, sheets) = result.finish().unwrap();
        assert_eq!(info["sources"], 2);
        assert_eq!(info["rows"], 3);
        assert_eq!(info["mappings"][0]["columns"], json!([3, 4, 5]));
        assert_eq!(info["mappings"][1]["columns"], json!([7, 8, 6]));
        let sheets = sheets.unwrap();
        assert_eq!(
            sheets[0]["rows"],
            json!([
                ["来源序号", "原始行号", "订单编号", "金额", "客户名"],
                [1, 41, "001", 1.25, "=A1"],
                [1, 43, "002", 2.50, true],
                [2, 10, "003", 3, "乙"]
            ])
        );
        assert_eq!(
            sheets[1]["rows"][1],
            json!([1, "/input/A.xlsx", "明细", null, 40, 1, 2, 1, 1])
        );
        assert_eq!(
            sheets[2]["rows"][4],
            json!([2, "订单编号", 7, "订单号", "规范化或同义字段"])
        );
    }

    #[test]
    fn combine_requires_matching_explicit_fields_and_rejects_ambiguous_sources() {
        let a = || {
            source(
                "/input/a.xlsx",
                1,
                3,
                json!([["编号", "金额", "金额"], ["001", 1, 2]]),
            )
        };
        let b = || source("/input/b.xlsx", 1, 1, json!([["金额", "编号"], [3, "002"]]));
        let projection = Some(json!({"编号":"C","金额":5}));
        let mut result = Combine::new(true);
        result.push(a(), projection.clone()).unwrap();
        result
            .push(b(), Some(json!({"编号":"B","金额":1})))
            .unwrap();
        let (info, sheets) = result.finish().unwrap();
        assert_eq!(info["explicit"], true);
        assert_eq!(
            sheets.unwrap()[0]["rows"],
            json!([
                ["来源序号", "原始行号", "编号", "金额"],
                [1, 2, "001", 2],
                [2, 2, "002", 3]
            ])
        );
        for columns in [
            None,
            Some(json!({"编号":3,"金额":"C"})),
            Some(json!({"编号":1})),
        ] {
            assert!(Combine::new(false).push(a(), columns).is_err());
        }
        for columns in [
            None,
            Some(json!({"编号":"B"})),
            Some(json!({"编号":2,"含税金额":1})),
        ] {
            let mut result = Combine::new(false);
            result.push(a(), projection.clone()).unwrap();
            assert!(result.push(b(), columns).is_err());
        }
        for header in [
            json!(["编号"]),
            json!(["编号", "含税金额"]),
            json!(["编号", "金额", "备注"]),
        ] {
            let mut result = Combine::new(false);
            result.push(b(), None).unwrap();
            assert!(
                result
                    .push(
                        source("/input/x.xlsx", 1, 1, json!([header, ["003"]])),
                        None
                    )
                    .is_err()
            );
        }
    }

    #[test]
    fn combine_rejects_error_values_and_cached_formulas_without_partial_exports() {
        let make = |value: Value| {
            source(
                "/input/a.xlsx",
                1,
                1,
                json!([["编号", "金额"], ["001", value]]),
            )
        };
        let cached = Table::new(
            Source::parse(&json!({"path":"/input/blank.xlsx"})).unwrap(),
            json!({"rows":[["编号","金额"],[null,null]],"cached_formulas":[[1,1]]}),
        )
        .unwrap();
        assert!(cached.details.is_empty());
        for bad in [
            make(json!("#DIV/0!")),
            make(json!({"formula":"1+1"})),
            cached,
        ] {
            let mut result = Combine::new(true);
            result.push(make(json!(1)), None).unwrap();
            result.push(make(json!(2)), None).unwrap();
            assert!(result.push(bad, None).is_err());
            assert!(result.finish().is_err());
        }
    }

    #[test]
    fn combine_preview_and_export_limits_are_independent() {
        let mut result = Combine::new(false);
        let header = (0..=SHOW_FIELDS)
            .map(|i| format!("字段{i}"))
            .collect::<Vec<_>>();
        for i in 0..=SHOW_SOURCES {
            result
                .push(
                    source(
                        &format!("/input/{i}.xlsx"),
                        1,
                        1,
                        json!([header, vec!["0007"; SHOW_FIELDS + 1]]),
                    ),
                    None,
                )
                .unwrap();
        }
        let (info, sheets) = result.finish().unwrap();
        assert!(sheets.is_none());
        assert_eq!(info["truncated"], true);
        assert_eq!(info["field_count"], SHOW_FIELDS + 1);
        assert_eq!(info["fields"].as_array().unwrap().len(), SHOW_FIELDS);
        assert_eq!(info["rows"], SHOW_SOURCES + 1);
        assert_eq!(info["mappings"].as_array().unwrap().len(), SHOW_SOURCES);
        let table = source(
            "/input/limit.xlsx",
            1,
            1,
            json!([["编号", "金额"], ["001", 2]]),
        );
        let mut out = Export::new();
        // Two four-cell rows, nine cells in the source list and two five-cell mappings.
        out.cells = MAX_XLSX_EXPORT_CELLS - (2 * 4 + 9 + 2 * 5);
        out.add(&table, 1, &table.layout.fields, &[0, 1], false)
            .unwrap();
        assert_eq!(out.cells, MAX_XLSX_EXPORT_CELLS);
        assert!(
            out.add(&table, 2, &table.layout.fields, &[0, 1], false)
                .is_err()
        );
    }

    #[test]
    fn combine_partition_counts_cover_large_sources_and_reject_partial_results() {
        let mut combined = Combine::new(false);
        for index in 0..3 {
            let mut rows = vec![json!(["订单编号", "金额"])];
            rows.extend((0..34_000).map(|i| json!([i, 100])));
            combined
                .push(
                    source(&format!("/input/{index}.csv"), 1, 1, Value::Array(rows)),
                    None,
                )
                .unwrap();
        }
        let (summary, export) = combined.finish().unwrap();
        assert!(export.is_none());
        assert_eq!(summary["rows"], 102000);
        assert_eq!(summary["partitioned_rows"], 102000);
        assert_eq!(summary["partitions"], 3);
        let mut combined = Combine::new(false);
        for i in 0..2 {
            combined
                .push(
                    source(
                        &format!("/input/{i}.csv"),
                        1,
                        1,
                        json!([["编号", "金额"], ["001", 10]]),
                    ),
                    None,
                )
                .unwrap();
        }
        combined.processed_rows -= 1;
        assert!(combined.finish().is_err());
    }
}
