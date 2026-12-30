//! Reuse immutable attachment work within one user turn. Every lookup first
//! opens the current authorized input and fingerprints its bytes. Workbook
//! state, file handles, approvals, delivery receipts and errors never enter
//! this cache. No cache lock is held during I/O, parsing or computation.
use super::*;
use crate::ai_agent::business::{Source, Table};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const MAX_ENTRIES: usize = 24;
const MAX_BYTES: usize = 16 * 1024 * 1024;
// Limit the temporary read-ahead used to validate a complete preview. Larger
// batches retain the streaming path and can still reuse individual tables.
pub(super) const MAX_PREFETCH: usize = 8 * 1024 * 1024;
pub(super) type Key = [u8; 32];

#[derive(Clone, Default)]
pub(super) struct TurnCache(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    entries: VecDeque<(Key, usize, Arc<Cached>)>,
    bytes: usize,
    #[cfg(test)]
    hits: usize,
}

enum Cached {
    Table(Table, bool),
    Json(JsonValue),
}

// Charge each cloned value with space for its container, nested allocations
// and allocator overhead. Parsed tables additionally retain row indexes,
// source parameters and layout labels. Avoid traversing huge trees to the end.
fn charge(value: &JsonValue, budget: &mut usize) -> Option<()> {
    *budget = budget.checked_sub(96)?;
    match value {
        JsonValue::String(s) => *budget = budget.checked_sub(s.len())?,
        JsonValue::Array(items) => {
            for item in items {
                charge(item, budget)?;
            }
        }
        JsonValue::Object(map) => {
            for (k, v) in map {
                *budget = budget.checked_sub(256 + k.len())?;
                charge(v, budget)?;
            }
        }
        _ => {}
    }
    Some(())
}

fn cost(value: &JsonValue, multiplier: usize) -> Option<usize> {
    let mut budget = MAX_BYTES;
    charge(value, &mut budget)?;
    let size = (MAX_BYTES - budget).saturating_mul(multiplier) + 8192;
    (size <= MAX_BYTES).then_some(size)
}

impl TurnCache {
    fn get(&self, key: &Key) -> Option<Arc<Cached>> {
        let mut state = self.0.lock().ok()?;
        let i = state.entries.iter().position(|e| &e.0 == key)?;
        let entry = state.entries.remove(i)?;
        let value = entry.2.clone();
        state.entries.push_back(entry);
        #[cfg(test)]
        {
            state.hits += 1;
        }
        Some(value)
    }

    fn put(&self, key: Key, size: usize, value: Cached) {
        let Ok(mut state) = self.0.lock() else {
            return;
        };
        if state.entries.iter().any(|e| e.0 == key) {
            return;
        }
        while state.entries.len() >= MAX_ENTRIES || state.bytes + size > MAX_BYTES {
            let Some((_, old, _)) = state.entries.pop_front() else {
                return;
            };
            state.bytes -= old;
        }
        state.bytes += size;
        state.entries.push_back((key, size, Arc::new(value)));
    }

    pub(super) fn json(&self, key: Key) -> Option<JsonValue> {
        match &*self.get(&key)? {
            Cached::Json(v) => Some(v.clone()),
            _ => None,
        }
    }

    pub(super) fn remember(&self, key: Key, value: &JsonValue) {
        if let Some(n) = cost(value, 1) {
            self.put(key, n, Cached::Json(value.clone()));
        }
    }
}

pub(super) struct Snapshot {
    bytes: Vec<u8>,
    pub(super) key: Key,
}

impl Snapshot {
    pub(super) fn len(&self) -> usize {
        self.bytes.len()
    }
}

// Serde length-delimits strings and arrays. The raw path encoding is used
// for host mount identity, including non-Unicode names, and never emitted.
pub(super) fn key(args: &impl serde::Serialize) -> Key {
    Sha256::digest(serde_json::to_vec(args).expect("JSON host arguments")).into()
}

impl WorkbookBridge {
    pub(super) fn snapshot_file(&mut self, path: &str) -> Result<Snapshot, HostResponse> {
        if self.is_cancelled() {
            return Err(HostResponse::runtime_error("operation cancelled"));
        }
        self.touch_progress();
        let bytes = self
            .mounts
            .read_bytes(path, io_helpers::MAX_TABLE_FILE_BYTES)
            .map_err(HostResponse::from)?;
        self.fingerprint(path, bytes)
    }

    pub(super) fn fingerprint(&self, path: &str, bytes: Vec<u8>) -> Result<Snapshot, HostResponse> {
        let mut h = Sha256::new();
        h.update(self.mounts.specs().len().to_le_bytes());
        for spec in self.mounts.specs() {
            for part in [
                spec.virtual_path.as_bytes(),
                spec.host_path.as_os_str().as_encoded_bytes(),
            ] {
                h.update(part.len().to_le_bytes());
                h.update(part);
            }
        }
        h.update(path.len().to_le_bytes());
        h.update(path.as_bytes());
        for chunk in bytes.chunks(256 * 1024) {
            if self.is_cancelled() {
                return Err(HostResponse::runtime_error("operation cancelled"));
            }
            self.touch_progress();
            h.update(chunk);
        }
        if self.is_cancelled() {
            return Err(HostResponse::runtime_error("operation cancelled"));
        }
        Ok(Snapshot {
            bytes,
            key: h.finalize().into(),
        })
    }

    pub(super) fn read_attachment(
        &mut self,
        path: &str,
        sheet: Option<&str>,
        rows: usize,
        cols: usize,
        page: io_helpers::TablePage,
    ) -> Result<JsonValue, HostResponse> {
        // Keep the existing validation order for invalid calls.
        if rows > io_helpers::HARD_TABLE_MAX_ROWS || cols > io_helpers::HARD_TABLE_MAX_COLS {
            return io_helpers::read_table_json_with_progress(
                &mut self.mounts,
                path,
                sheet,
                rows,
                cols,
                self.progress.as_deref(),
                self.cancel.as_ref(),
            )
            .map_err(HostResponse::from);
        }
        let file = self.snapshot_file(path)?;
        let k = key(&("read", file.key, sheet, rows, cols, page));
        let v = if let Some(v) = self.job_policy.reuse.json(k) {
            v
        } else {
            let v = io_helpers::read_table_impl_cached(
                &mut self.mounts,
                path,
                sheet,
                rows,
                cols,
                self.progress.as_deref(),
                self.cancel.as_ref(),
                Some(page),
                Some(&file.bytes),
                Some((&mut self.table_wb_cache, file.key)),
            )
            .map_err(HostResponse::from)?;
            self.job_policy.reuse.remember(k, &v);
            v
        };
        if self.is_cancelled() {
            return Err(HostResponse::runtime_error("operation cancelled"));
        }
        // A bounded preview that stops at the frame limit is not a complete read.
        self.file_usage.record_table_page(path, key(&(file.key, sheet, rows, cols)), page, &v);
        Ok(v)
    }

    pub(super) fn parsed_attachment(
        &mut self,
        source: Source,
        batch: bool,
        snapshot: Option<Snapshot>,
        fresh: bool,
    ) -> Result<Table, HostResponse> {
        let path = source.path.as_deref().expect("attachment source");
        let file = match snapshot {
            Some(s) => Some(s),
            None if !fresh => Some(self.snapshot_file(path)?),
            None => None,
        };
        let k = file.as_ref().map(|s| key(&("layout", &source, s.key)));
        let check = |multi: bool| {
            if batch && source.sheet.is_none() && multi {
                return Err(HostResponse::value_error(
                    "附件含多张工作表，请为各目标表明确指定 sheet，不能默认只核对第一张",
                ));
            }
            Ok(())
        };
        if let Some(entry) = k.and_then(|k| self.job_policy.reuse.get(&k))
            && let Cached::Table(table, multi) = &*entry
        {
            check(*multi)?;
            self.file_usage.record_read(path);
            return Ok(table.clone());
        }
        let wb_cache = file.as_ref().map(|s| (&mut self.table_wb_cache, s.key));
        let data = io_helpers::read_table_impl_cached(
            &mut self.mounts,
            path,
            source.sheet.as_deref(),
            io_helpers::HARD_TABLE_MAX_ROWS,
            io_helpers::HARD_TABLE_MAX_COLS,
            self.progress.as_deref(),
            self.cancel.as_ref(),
            None,
            file.as_ref().map(|s| s.bytes.as_slice()),
            wb_cache,
        )
        .map_err(HostResponse::from)?;
        let multi = data["sheets"].as_array().is_some_and(|s| s.len() > 1);
        check(multi)?;
        self.file_usage.record_read(path);
        self.touch_progress();
        let size = k.and_then(|_| cost(&data, 3));
        let table = Table::new(source, data).map_err(HostResponse::value_error)?;
        if let (Some(k), Some(n)) = (k, size) {
            // Include expanded two-row labels even when an inherited group
            // title appears just once in the source.
            let n = n + table.bounds().4 * 832;
            if n <= MAX_BYTES {
                self.job_policy
                    .reuse
                    .put(k, n, Cached::Table(table.clone(), multi));
            }
        }
        Ok(table)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai_sandbox::fs_guard::mount_specs_from_paths;
    use crate::test_env::TestEnv;

    fn call(
        bridge: &mut WorkbookBridge,
        name: &str,
        args: Vec<JsonValue>,
    ) -> Result<JsonValue, String> {
        match bridge.handle_call(HostRequest {
            name: name.into(),
            args,
            kwargs: Default::default(),
        }) {
            HostResponse::Ok { value } => Ok(value),
            HostResponse::RangeData(data) => Ok(data.into_json()),
            HostResponse::Err { message, .. } => Err(message),
        }
    }
    fn mounted(turn: &JobPolicy, dir: &std::path::Path, output: Option<PathBuf>) -> WorkbookBridge {
        WorkbookBridge::from_workbook(
            &Workbook::new_blank(),
            0,
            &mount_specs_from_paths(&[dir.to_owned()]),
            output.map(OutputDirSpec::new_lazy),
        )
        .unwrap()
        .with_job_policy(turn.for_attempt())
    }
    fn hits(turn: &JobPolicy) -> usize {
        turn.reuse.0.lock().unwrap().hits
    }
    fn fixture(env: &TestEnv) -> PathBuf {
        let dir = env.path("input");
        std::fs::create_dir_all(&dir).unwrap();
        for (name, amount) in [("a", 10), ("b", 10)] {
            std::fs::write(
                dir.join(format!("{name}.csv")),
                format!("\u{feff}订单号,金额\nA,{amount}\n"),
            )
            .unwrap();
        }
        dir
    }

    #[test]
    fn read_table_real_frame_stops_at_escaped_row_and_can_retry_by_column() {
        use crate::ai_sandbox::{
            protocol::{MAX_IPC_LINE_BYTES, ParentMsg, read_frame},
            send_host_reply,
        };
        let env = TestEnv::new("m20-915-frame");
        let input = env.path("input");
        std::fs::create_dir_all(&input).unwrap();
        // 23,200 个字符，单元格在正常 XLSX 范围内。只在 JSON 转义引号后整行才越限。
        let text = format!("{}{}", "财".repeat(21_000), "\"".repeat(2_200));
        let plain = text.len() * 500;
        let escaped = serde_json::to_vec(&text).unwrap().len() * 500;
        assert!(plain + 65_536 < MAX_IPC_LINE_BYTES && escaped > MAX_IPC_LINE_BYTES);
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(17.0),
                formula: None,
            },
        );
        let cell = Cell {
            value: Value::Text(text.clone().into()),
            formula: None,
        };
        for col in 0..500 {
            wb.sheets[0].set(1, col, cell.clone());
        }
        let path = input.join("quoted.xlsx");
        sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
        drop(wb);
        let on_disk = std::fs::metadata(&path).unwrap().len();
        assert!(on_disk < io_helpers::MAX_TABLE_FILE_BYTES as u64);
        let turn = JobPolicy::default();
        let mut bridge = mounted(&turn, &input, None);
        let mut page = |offset: u64, col: u64, width: u64| {
            let reply = bridge.handle_call(HostRequest {
                name: "read_table".into(),
                args: vec![json!("/input/quoted.xlsx")],
                kwargs: BTreeMap::from([
                    ("max_rows".into(), json!(2)),
                    ("max_cols".into(), json!(width)),
                    ("offset".into(), json!(offset)),
                    ("col_offset".into(), json!(col)),
                ]),
            });
            let mut bytes = Vec::new();
            send_host_reply(&mut bytes, u64::MAX, reply, &bridge.mounts).unwrap();
            eprintln!(
                "915 offset={offset} col={col} width={width} disk={on_disk} plain={plain} escaped={escaped} frame={}",
                bytes.len()
            );
            assert!(bytes.len() <= MAX_IPC_LINE_BYTES);
            let mut input = bytes.as_slice();
            let Some(ParentMsg::HostReply { id, result }) =
                read_frame::<_, ParentMsg>(&mut input, false).unwrap()
            else {
                panic!("expected one host reply")
            };
            assert!(input.is_empty());
            assert_eq!(id, u64::MAX);
            result
        };
        let HostResponse::Ok { value } = page(0, 0, 500) else {
            panic!("expected a complete first row")
        };
        assert_eq!(value["rows"].as_array().unwrap().len(), 1);
        assert_eq!(value["rows"][0].as_array().unwrap().len(), 500);
        assert_eq!(value["rows"][0][0], 17);
        assert_eq!(value["total_rows"], 2);
        assert_eq!(value["total_cols"], 500);
        assert_eq!(value["truncated"], true);
        assert_eq!(value["next_offset"], 1);
        let HostResponse::Err { message, .. } = page(1, 0, 500) else {
            panic!("expected explicit column guidance")
        };
        // 只看 send 成功会误把超长后回退的通用错误消息当通过。
        assert!(
            message.contains("offset=1")
                && message.contains("max_cols")
                && message.contains("col_offset")
                && !message.contains("IPC frame limit"),
            "{message}"
        );
        for col in [0, 499] {
            let HostResponse::Ok { value } = page(1, col, 1) else {
                panic!("retry failed")
            };
            assert_eq!(value["start_row"], 2);
            assert_eq!(value["start_col"], col + 1);
            assert!(value["rows"][0][0].as_str() == Some(text.as_str()));
            assert!(value["next_offset"].is_null());
            assert_eq!(value["next_col_offset"], json!((col == 0).then_some(1)));
        }
    }

    #[test]
    fn read_table_pages_keep_origin_and_recheck_authorized_input_before_reuse() {
        let env = TestEnv::new("read-table-pages");
        let root = fixture(&env);
        let mut wb = Workbook::new_blank();
        for (r, c, n) in [(5, 7, 11.0), (5, 8, 12.0), (6, 7, 21.0), (6, 8, 22.0)] {
            wb.sheets[0].set(r, c, Cell { value: Value::Number(n), formula: None });
        }
        let path = root.join("page.xlsx");
        sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
        let original = std::fs::read(&path).unwrap();
        let turn = JobPolicy::default();
        let mut bridge = mounted(&turn, &root, None);
        let request = |offset: i64, col_offset: i64| HostRequest {
            name: "read_table".into(),
            args: vec![json!("/input/page.xlsx")],
            kwargs: BTreeMap::from([
                ("max_rows".into(), json!(1)), ("max_cols".into(), json!(1)),
                ("offset".into(), json!(offset)), ("col_offset".into(), json!(col_offset)),
            ]),
        };
        assert!(!bridge.handle_call(request(-1, 0)).is_ok());
        assert!(!bridge.handle_call(request(0, -1)).is_ok());
        assert_eq!(bridge.successful_file_reads(), 0);
        let mut page = |offset, col_offset| {
            let HostResponse::Ok { value } = bridge.handle_call(request(offset, col_offset)) else {
                panic!("failed to read page {offset}/{col_offset}");
            };
            value
        };
        let first = page(0, 0);
        assert_eq!(first["rows"], json!([[11]]));
        assert_eq!(first["start_row"], 6);
        assert_eq!(first["start_col"], 8);
        assert_eq!(first["next_offset"], 1);
        assert_eq!(first["next_col_offset"], 1);
        assert_eq!(page(1, 0)["rows"], json!([[21]]));
        assert_eq!(page(0, 1)["rows"], json!([[12]]));
        let last = page(1, 1);
        assert_eq!(last["rows"], json!([[22]]));
        assert_eq!(last["truncated"], true);
        assert_eq!(last["start_row"], 7);
        assert_eq!(last["start_col"], 9);
        assert!(last["next_offset"].is_null() && last["next_col_offset"].is_null());
        assert_eq!(hits(&turn), 0);
        assert_eq!(page(1, 1), last);
        assert_eq!(hits(&turn), 1);
        assert_eq!(page(i64::MAX, 0)["rows"], json!([]));
        assert_eq!(page(0, i64::MAX)["rows"], json!([]));
        assert_eq!(std::fs::read(&path).unwrap(), original);
        let mut revoked = WorkbookBridge::from_workbook(&Workbook::new_blank(), 0, &[], None)
            .unwrap()
            .with_job_policy(turn.for_attempt());
        assert!(!revoked.handle_call(request(1, 1)).is_ok());
        assert_eq!(hits(&turn), 1);
        let mut amount = || call(&mut bridge, "read_table", vec![
            json!("/input/a.csv"), json!(null), json!(1), json!(1), json!(1), json!(1),
        ]).unwrap();
        assert_eq!(amount()["rows"], json!([["10"]]));
        std::fs::write(root.join("a.csv"), "\u{feff}订单号,金额\nA,20\n").unwrap();
        assert_eq!(amount()["rows"], json!([["20"]]));
        assert_eq!(hits(&turn), 1);
    }

    #[test]
    fn business_reuse_validates_content_limits_and_mounts() {
        let env = TestEnv::new("reuse-reads");
        let root = fixture(&env);
        let turn = JobPolicy::default();
        let read = |root: &std::path::Path, limit: usize| {
            let mut bridge = mounted(&turn, root, None);
            let result = call(
                &mut bridge,
                "read_table",
                vec![json!("/input/a.csv"), json!(null), json!(limit)],
            );
            if result.is_ok() {
                assert_eq!(bridge.successful_file_reads(), 1);
            }
            result
        };
        assert_eq!(read(&root, 10).unwrap()["rows"][1][1], "10");
        assert_eq!(read(&root, 10).unwrap()["rows"][1][1], "10");
        assert_eq!(hits(&turn), 1);
        assert_eq!(read(&root, 1).unwrap()["truncated"], true);
        assert_eq!(hits(&turn), 1);
        let file = root.join("a.csv");
        let original = std::fs::metadata(&file).unwrap().modified().unwrap();
        std::fs::write(&file, "\u{feff}订单号,金额\nA,20\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(original)
            .unwrap();
        assert_eq!(read(&root, 10).unwrap()["rows"][1][1], "20");
        let other = env.path("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::copy(&file, other.join("a.csv")).unwrap();
        assert_eq!(read(&other, 10).unwrap()["rows"][1][1], "20");
        assert_eq!(hits(&turn), 1);
        let mut revoked = WorkbookBridge::from_workbook(&Workbook::new_blank(), 0, &[], None)
            .unwrap()
            .with_job_policy(turn.for_attempt());
        assert!(
            call(
                &mut revoked,
                "read_table",
                vec![json!("/input/a.csv"), json!(null), json!(10)]
            )
            .is_err()
        );
        assert_eq!(hits(&turn), 1);
    }

    #[test]
    fn business_reuse_rechecks_manifests_and_never_reuses_deliveries() {
        let env = TestEnv::new("reuse-preview");
        let root = fixture(&env);
        let out = env.path("out");
        let turn = JobPolicy::default();
        let preview = |report: JsonValue| {
            let mut bridge = mounted(&turn, &root, Some(out.clone()));
            let r = call(
                &mut bridge,
                "reconcile_ledgers",
                vec![
                    json!({"path":"/input/a.csv"}),
                    json!({"path":"/input/b.csv"}),
                    json!("strict"),
                    report,
                    json!(8),
                    json!(true),
                ],
            );
            if r.is_ok() {
                assert_eq!(bridge.successful_file_reads(), 2);
                let receipt = bridge.job_receipts()[0].clone().unwrap();
                assert_eq!(receipt["complete"], true);
                assert_eq!(receipt["coverage_verified"], true);
                assert_eq!(receipt["multiple"], false);
                assert_eq!(
                    receipt["report_verified"],
                    r.as_ref().unwrap().get("report").is_some()
                );
            }
            r
        };
        assert_eq!(preview(json!(null)).unwrap()["matched"], true);
        assert_eq!(hits(&turn), 0);
        assert_eq!(preview(json!(null)).unwrap()["matched"], true);
        assert_eq!(hits(&turn), 1);
        assert!(preview(json!("result.xlsx")).is_ok());
        assert!(out.join("result.xlsx").is_file());
        assert!(preview(json!("result.xlsx")).is_err());
        assert_eq!(hits(&turn), 1);
        std::fs::write(root.join("b.csv"), "\u{feff}订单号,金额\nA,11\n").unwrap();
        assert_eq!(preview(json!(null)).unwrap()["matched"], false);
        std::fs::write(root.join("new.csv"), "\u{feff}订单号,金额\nB,21\n").unwrap();
        assert!(preview(json!(null)).is_err());
        let combine = || {
            call(
                &mut mounted(&turn, &root, None),
                "combine_tables",
                vec![json!({"folder":"/input"})],
            )
        };
        assert_eq!(combine().unwrap()["rows"], 3);
        let prior = hits(&turn);
        assert_eq!(combine().unwrap()["rows"], 3);
        assert_eq!(hits(&turn), prior + 1);
        std::fs::write(root.join("c.csv"), "\u{feff}订单号,金额\nC,22\n").unwrap();
        assert_eq!(combine().unwrap()["rows"], 4);
    }

    #[test]
    fn business_reuse_preserves_layout_arguments_and_cancellation() {
        let env = TestEnv::new("reuse-layout");
        let root = fixture(&env);
        let turn = JobPolicy::default();
        let args = vec![json!({"path":"/input/a.csv","header_row":1,"header_depth":1})];
        let analyze = || {
            call(
                &mut mounted(&turn, &root, None),
                "analyze_tables",
                args.clone(),
            )
            .unwrap()
        };
        assert_eq!(analyze()["left"]["detail_rows"], 1);
        assert_eq!(analyze()["left"]["header_row"], 1);
        assert_eq!(hits(&turn), 1);
        assert!(
            call(
                &mut mounted(&turn, &root, None),
                "analyze_tables",
                vec![json!({"path":"/input/a.csv","header_row":10})]
            )
            .is_err()
        );
        assert_eq!(hits(&turn), 1);
        let token = SandboxCancel::new();
        let mut cancelled = mounted(&turn, &root, None).with_cancel(token.clone());
        token.cancel();
        assert!(call(&mut cancelled, "analyze_tables", args.clone()).is_err());
        assert_eq!(hits(&turn), 1);
        let next = JobPolicy::default();
        assert!(call(&mut mounted(&next, &root, None), "analyze_tables", args).is_ok());
        assert_eq!(hits(&next), 0);
    }

    #[test]
    fn business_reuse_bounds_memory_and_does_not_cache_workbook_state() {
        let _env = TestEnv::new("reuse-workbook");
        let turn = JobPolicy::default();
        let mut wb = Workbook::new_blank();
        for (r, c, s) in [(0, 0, "编号"), (0, 1, "金额"), (1, 0, "A"), (1, 1, "12")] {
            wb.sheet_mut(0).set(
                r,
                c,
                Cell {
                    value: Value::Text(s.into()),
                    formula: None,
                },
            );
        }
        for _ in 0..2 {
            let mut bridge = WorkbookBridge::from_workbook(&wb, 0, &[], None)
                .unwrap()
                .with_job_policy(turn.for_attempt());
            assert!(call(&mut bridge, "analyze_tables", vec![json!({"range":"used"})]).is_ok());
            assert!(bridge.range_reads().next().is_some());
        }
        assert!(turn.reuse.0.lock().unwrap().entries.is_empty());
        let payload = json!("a".repeat(1024 * 1024));
        for i in 0..=MAX_ENTRIES {
            turn.reuse.remember(key(&i), &payload);
        }
        let state = turn.reuse.0.lock().unwrap();
        assert!(state.bytes <= MAX_BYTES);
        assert!(state.entries.len() < MAX_ENTRIES);
        assert!(!state.entries.iter().any(|e| e.0 == key(&0usize)));
    }
}
