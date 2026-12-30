//! Resolve business sources with the existing virtual mounts and workbook read set.
use super::*;
use crate::ai_agent::business::{self, Source, Table};

impl WorkbookBridge {
    pub(crate) fn business_receipt(&self) -> Option<JsonValue> {
        self.business.summary().map(|mut v| {
            v["workbook"] = json!(self.analyzed_workbook);
            v
        })
    }

    pub(super) fn business_source(
        &mut self,
        source: Source,
        batch: bool,
        snapshot: Option<reuse::Snapshot>,
        fresh: bool,
    ) -> Result<Table, HostResponse> {
        if self.is_cancelled() {
            return Err(HostResponse::runtime_error("operation cancelled"));
        }
        let data = if source.path.is_some() {
            return self.parsed_attachment(source, batch, snapshot, fresh);
        } else {
            if self.working_wb.load_incomplete
                || self.working_wb.calc_pending
                || !self.cell_edits.is_empty()
                || !self.sheet_ops.is_empty()
            {
                return Err(HostResponse::value_error(
                    "工作簿未完整加载、待重算或本脚本有待提交修改，请待提交并重算后再次分析",
                ));
            }
            self.analyzed_workbook = true;
            let request = HostRequest {
                name: "wb_read_range".into(),
                args: vec![json!(source.sheet), json!(source.range), json!(true)],
                kwargs: Default::default(),
            };
            match self.op_wb_read_range(&request) {
                HostResponse::Ok { value } => value,
                HostResponse::RangeData(data) => data.into_json(),
                error => return Err(error),
            }
        };
        self.touch_progress();
        Table::new(source, data).map_err(HostResponse::value_error)
    }

    /// 当前工作簿在磁盘上的身份。没有保存过时为 `None`。
    pub(super) fn workbook_handle(&self) -> Result<Option<same_file::Handle>, HostResponse> {
        self.working_wb
            .path
            .as_deref()
            .map(|path| {
                same_file::Handle::from_path(path).map_err(|_| {
                    HostResponse::value_error(
                        "当前工作簿文件身份无法核实，请确认来源文件仍可读取",
                    )
                })
            })
            .transpose()
    }

    fn source_handle(
        &mut self,
        source: &Source,
    ) -> Result<Option<same_file::Handle>, HostResponse> {
        let Some(path) = &source.path else {
            return self.workbook_handle();
        };
        let (file, _) = self
            .mounts
            .open_confined_file(path, io_helpers::MAX_TABLE_FILE_BYTES)
            .map_err(HostResponse::from)?;
        same_file::Handle::from_file(file)
            .map(Some)
            .map_err(|_| HostResponse::value_error("无法核实附件来源"))
    }

    fn analyze(&mut self, req: &HostRequest) -> Result<JsonValue, HostResponse> {
        let names = ["left", "right", "reconcile", "limit"];
        if req.args.len() > names.len()
            || req
                .kwargs
                .keys()
                .any(|key| !names[req.args.len()..].contains(&key.as_str()))
        {
            return Err(HostResponse::type_error(
                "analyze_tables(left, right=None, reconcile=False, limit=8) 参数重复或未知",
            ));
        }
        let reconcile = match req.param(2, "reconcile") {
            None => false,
            Some(JsonValue::Bool(v)) => *v,
            _ => return Err(HostResponse::type_error("reconcile 必须为布尔值")),
        };
        let limit = match req.param(3, "limit") {
            None => 8,
            Some(n) => n
                .as_u64()
                .filter(|n| (1..=20).contains(n))
                .ok_or_else(|| HostResponse::value_error("limit 需要 1 到 20 的整数"))?
                as usize,
        };
        let parse = |v: &JsonValue| Source::parse(v).map_err(HostResponse::value_error);
        let left = parse(req.param(0, "left").unwrap_or(&JsonValue::Null))?;
        let right = req
            .param(1, "right")
            .filter(|v| !v.is_null())
            .map(parse)
            .transpose()?;
        if reconcile && right.is_none() {
            return Err(HostResponse::value_error("对账须指定左右两个来源"));
        }
        // Compare confined file handles. The same file can have more than
        // one virtual path (for example a folder and a separate attachment).
        // The active document can itself be attached, so a range and a path
        // may also name one file. An unsaved workbook has no file to compare.
        let same_file = if reconcile
            && let Some(right) = &right
            && (left.path.is_some() || right.path.is_some())
        {
            let a = self.source_handle(&left)?;
            a.is_some() && a == self.source_handle(right)?
        } else {
            false
        };
        let left = self.business_source(left, false, None, false)?;
        let right = right
            .map(|s| self.business_source(s, false, None, false))
            .transpose()?;
        business::analyze(left, right, reconcile, limit, same_file)
            .map_err(HostResponse::value_error)
    }

    pub(super) fn op_analyze_tables(&mut self, req: &HostRequest) -> HostResponse {
        let result = self.analyze(req);
        self.business.record(result.as_ref().ok());
        match result {
            Ok(report) => HostResponse::ok(report),
            Err(error) => error,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(b: &mut WorkbookBridge, name: &str, args: Vec<JsonValue>) -> HostResponse {
        b.handle_call(HostRequest {
            name: name.into(),
            args,
            kwargs: Default::default(),
        })
    }

    #[test]
    fn business_analysis_never_certifies_an_incomplete_or_changed_snapshot() {
        let _env = crate::test_env::TestEnv::new("business-snapshot");
        let mut wb = Workbook::new_blank();
        for (r, c, s) in [
            (0, 0, "编号"),
            (0, 1, "金额"),
            (1, 0, "01"),
            (1, 1, "12.00"),
        ] {
            wb.sheet_mut(0).set(
                r,
                c,
                Cell {
                    value: Value::Text(s.into()),
                    formula: None,
                },
            );
        }
        let analyze =
            |b: &mut WorkbookBridge| call(b, "analyze_tables", vec![json!({"range":"used"})]);
        for (pending, incomplete) in [(true, false), (false, true)] {
            wb.calc_pending = pending;
            wb.load_incomplete = incomplete;
            let mut b = WorkbookBridge::from_workbook(&wb, 0, &[], None).unwrap();
            assert!(matches!(analyze(&mut b), HostResponse::Err { .. }));
            assert_eq!(b.business_receipt().unwrap()["needs_review"], 1);
        }
        wb.load_incomplete = false;
        let mut b = WorkbookBridge::from_workbook(&wb, 0, &[], None).unwrap();
        assert!(matches!(analyze(&mut b), HostResponse::Ok { .. }));
        assert_eq!(b.business_receipt().unwrap()["stale"], false);
        assert!(matches!(
            call(&mut b, "wb_set_cell", vec![json!(2), json!(2), json!(20)]),
            HostResponse::Ok { .. }
        ));
        assert_eq!(b.business_receipt().unwrap()["stale"], true);
        assert!(matches!(analyze(&mut b), HostResponse::Err { .. }));
        assert_eq!(wb.sheet(0).value(1, 1), Value::Text("12.00".into()));
    }
}
