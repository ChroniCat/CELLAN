//! Multi-source business jobs execute entirely in the existing approved host call.
//! Keep the full detail on the host and send only a bounded receipt to the model.
use super::*;
use crate::ai_agent::business::{Source, combine::Combine, ledger::Ledger};
use crate::ai_sandbox::fs_guard::VirtualFileEntry;
use same_file::Handle;

const MAX_SOURCES: usize = 128;
const MAX_CELLS: usize = 2_000_000;
const MAX_ROWS: usize = 250_000;
pub(crate) const EXTENSIONS: &[&str] = &["xls", "xlsx", "xlsb", "xlsm", "ods", "csv", "tsv", "txt"];
type ResultOf<T> = Result<T, HostResponse>;
type Manifest = BTreeMap<String, VirtualFileEntry>;

#[derive(Default)]
struct Folders {
    roots: std::collections::BTreeSet<String>,
    files: Manifest,
}

#[derive(Default)]
pub(super) struct Jobs {
    ledger: Option<JsonValue>,
    combine: Option<JsonValue>,
}

impl Jobs {
    pub(super) fn invalidate(&mut self) {
        for v in [&mut self.ledger, &mut self.combine].into_iter().flatten() {
            if v["workbook"] == true {
                v["stale"] = json!(true);
            }
        }
    }
}

struct Input {
    source: Source,
    extra: Option<JsonValue>,
    right: bool,
}

struct Region {
    file: Option<Handle>,
    sheet: String,
    text_file: bool,
    row: usize,
    col: usize,
    height: usize,
    width: usize,
}

impl Region {
    fn overlaps(&self, other: &Self) -> bool {
        self.file == other.file
            && (self.text_file || other.text_file || self.sheet.eq_ignore_ascii_case(&other.sheet))
            && self.row < other.row + other.height
            && other.row < self.row + self.height
            && self.col < other.col + other.width
            && other.col < self.col + self.width
    }
}

fn flags(req: &HostRequest, pos: usize, name: &str) -> ResultOf<bool> {
    match req.param(pos, name) {
        None => Ok(false),
        Some(JsonValue::Bool(v)) => Ok(*v),
        _ => Err(HostResponse::type_error(format!("{name} 必须为布尔值"))),
    }
}

fn source_error(n: usize, e: HostResponse) -> HostResponse {
    match e {
        HostResponse::Err { exc_type, message } => {
            HostResponse::err(exc_type, format!("来源 {n}，{message}"))
        }
        other => other,
    }
}

impl WorkbookBridge {
    pub(crate) fn job_receipts(&self) -> [Option<JsonValue>; 2] {
        [self.jobs.ledger.clone(), self.jobs.combine.clone()]
    }

    fn scan_business_folder(&mut self, root: &str) -> ResultOf<Vec<VirtualFileEntry>> {
        let exts = EXTENSIONS.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let page = self
            .mounts
            .list_files_page(
                root,
                true,
                Some(&exts),
                MAX_SOURCES + 1,
                false,
                0,
                self.progress.as_deref(),
                self.cancel.as_ref(),
            )
            .map_err(HostResponse::from)?;
        if page.incomplete || page.has_more || page.entries.len() > MAX_SOURCES {
            return Err(HostResponse::value_error(
                "来源目录未完整读取或超过 128 份，请缩小范围，不能使用截断清单",
            ));
        }
        let mut entries = page.entries;
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(entries)
    }

    fn source_digest(&self, file: &mut std::fs::File) -> ResultOf<[u8; 32]> {
        use sha2::Digest;
        use std::io::Read;
        let mut hash = sha2::Sha256::new();
        let mut block = vec![0; 256 * 1024];
        loop {
            if self.is_cancelled() {
                return Err(HostResponse::runtime_error("已取消业务任务"));
            }
            let n = file
                .read(&mut block)
                .map_err(|_| HostResponse::value_error("来源读取失败，请重新核对"))?;
            if n == 0 {
                return Ok(hash.finalize().into());
            }
            hash.update(&block[..n]);
            self.touch_progress();
        }
    }

    fn business_inventory(&mut self) -> ResultOf<Manifest> {
        let roots: Vec<_> = self
            .mounts
            .specs()
            .iter()
            .map(|m| m.virtual_path.clone())
            .collect();
        let mut manifest = Manifest::new();
        for root in roots {
            let info = self.mounts.stat(&root).map_err(HostResponse::from)?;
            let files = if info.is_dir {
                self.scan_business_folder(&root)?
            } else if EXTENSIONS.contains(&info.ext.to_ascii_lowercase().as_str()) {
                vec![info]
            } else {
                vec![]
            };
            for f in files {
                manifest.insert(f.path.clone(), f);
                if manifest.len() > MAX_SOURCES {
                    return Err(HostResponse::value_error(
                        "全部挂载超过 128 份表格，不能声明已全部覆盖",
                    ));
                }
            }
        }
        Ok(manifest)
    }

    fn expand_sources(
        &mut self,
        value: &JsonValue,
        right: bool,
        ledger: bool,
        inputs: &mut Vec<Input>,
        folders: &mut Folders,
    ) -> ResultOf<()> {
        let list = value
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_else(|| std::slice::from_ref(value));
        if list.is_empty() || list.len() > MAX_SOURCES {
            return Err(HostResponse::value_error(
                "每侧来源不能为空，合计最多 128 份",
            ));
        }
        for item in list {
            let mut spec = item
                .as_object()
                .cloned()
                .ok_or_else(|| HostResponse::type_error("每份来源须为字典"))?;
            let extra = spec.remove(if ledger { "party_col" } else { "columns" });
            if !ledger
                && ["key_col", "amount_col", "currency_col"]
                    .iter()
                    .any(|k| spec.contains_key(*k))
            {
                return Err(HostResponse::value_error(
                    "汇总需要 columns 或自动对应，不能传入核销列",
                ));
            }
            let folder = spec.remove("folder");
            let paths = if let Some(folder) = folder {
                if spec.contains_key("path") || spec.contains_key("range") {
                    return Err(HostResponse::value_error("folder、path 和 range 三选一"));
                }
                let root = folder
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| HostResponse::type_error("folder 需要已授权的虚拟目录"))?;
                folders.roots.insert(root.to_owned());
                let files = self.scan_business_folder(root)?;
                if files.is_empty() {
                    return Err(HostResponse::value_error("指定目录中没有可处理的表格"));
                }
                files
                    .into_iter()
                    .map(|file| {
                        let path = file.path.clone();
                        folders.files.insert(path.clone(), file);
                        Some(path)
                    })
                    .collect::<Vec<_>>()
            } else {
                vec![None]
            };
            for path in paths {
                if inputs.len() >= MAX_SOURCES {
                    return Err(HostResponse::value_error(
                        "一次最多处理 128 份来源，请保持同一编号在同一批",
                    ));
                }
                if let Some(path) = path {
                    spec.insert("path".into(), json!(path));
                }
                let source = Source::parse(&JsonValue::Object(spec.clone()))
                    .map_err(HostResponse::value_error)?;
                inputs.push(Input {
                    source,
                    extra: extra.clone(),
                    right,
                });
            }
        }
        Ok(())
    }

    fn run_job(
        &mut self,
        req: &HostRequest,
        ledger: bool,
        receipt: &mut JsonValue,
    ) -> ResultOf<JsonValue> {
        let params: &[&str] = if ledger {
            &["left", "right", "mode", "report", "limit", "verify_all"]
        } else {
            &["sources", "report", "verify_all"]
        };
        if req.args.len() > params.len()
            || req
                .kwargs
                .keys()
                .any(|k| !params[req.args.len()..].contains(&k.as_str()))
        {
            return Err(HostResponse::type_error(format!(
                "参数重复或未知，请按 {}({}) 调用",
                req.name,
                params.join(", ")
            )));
        }
        let required = |n: usize| {
            req.param(n, params[n])
                .ok_or_else(|| HostResponse::type_error(format!("缺少 {}", params[n])))
        };
        let verify_all = flags(req, params.len() - 1, "verify_all")?;
        let mode = if ledger {
            match req.param(2, "mode") {
                None => "strict",
                Some(v) => v
                    .as_str()
                    .filter(|s| matches!(*s, "strict" | "auto" | "one_to_many" | "many_to_one"))
                    .ok_or_else(|| {
                        HostResponse::value_error(
                            "核销 mode 需要 strict、one_to_many、many_to_one 或 auto",
                        )
                    })?,
            }
        } else {
            "combine"
        };
        let limit = match req.param(4, "limit") {
            None => 8,
            Some(v) => v
                .as_u64()
                .filter(|n| (1..=20).contains(n))
                .ok_or_else(|| HostResponse::value_error("limit 必须为 1 至 20"))?
                as usize,
        };
        let report = match req.param(if ledger { 3 } else { 1 }, "report") {
            None | Some(JsonValue::Null) => None,
            Some(v) => {
                let path = v
                    .as_str()
                    .filter(|p| p.to_ascii_lowercase().ends_with(".xlsx"))
                    .ok_or_else(|| HostResponse::value_error("报告须指定新的 .xlsx 相对路径"))?;
                let output = self.output_dir.as_ref().ok_or_else(|| {
                    HostResponse::permission_error("需要选择可新建文件的导出目录")
                })?;
                output.validate_new_path(path).map_err(HostResponse::from)?;
                Some(path)
            }
        };
        let mut inputs = Vec::new();
        let mut folders = Folders::default();
        self.expand_sources(required(0)?, false, ledger, &mut inputs, &mut folders)?;
        if ledger {
            self.expand_sources(required(1)?, true, true, &mut inputs, &mut folders)?;
        }
        if inputs.len() < 2 {
            return Err(HostResponse::value_error("请提供至少两份来源"));
        }
        let inventory = verify_all.then(|| self.business_inventory()).transpose()?;
        let mut manifest = Manifest::new();
        let count = inputs.len();
        // 大小和修改时间可以在换过内容后保持不变，所以交付前再核对一次内容。
        let mut contents: Vec<(String, [u8; 32])> = Vec::with_capacity(count);
        let mut prepared = Vec::with_capacity(count);
        let mut identities: Vec<Option<Handle>> = Vec::with_capacity(count);
        let mut remaining = reuse::MAX_PREFETCH;
        let mut cacheable = report.is_none() && inputs.iter().all(|i| i.source.path.is_some());
        let mut cells = 0usize;
        let mut rows = 0usize;
        let mut workbook = false;
        for (index, item) in inputs.into_iter().enumerate() {
            if self.is_cancelled() {
                return Err(HostResponse::runtime_error("已取消业务任务"));
            }
            let n = index + 1;
            let mut text_file = false;
            let mut snapshot = None;
            let file = if let Some(path) = &item.source.path {
                let info = self.mounts.stat(path).map_err(HostResponse::from)?;
                text_file = matches!(
                    info.ext.to_ascii_lowercase().as_str(),
                    "csv" | "tsv" | "txt"
                );
                if folders
                    .files
                    .get(&info.path)
                    .is_some_and(|original| original != &info)
                    || manifest.get(&info.path).is_some_and(|old| old != &info)
                {
                    return Err(HostResponse::value_error(
                        "目录扫描后来源已经变化，请重新核对",
                    ));
                }
                let size = info.size;
                manifest.insert(info.path.clone(), info);
                let (mut f, actual) = self
                    .mounts
                    .open_confined_file(path, io_helpers::MAX_TABLE_FILE_BYTES)
                    .map_err(HostResponse::from)?;
                if size != actual {
                    return Err(HostResponse::value_error("来源已变化，请重新核对"));
                }
                cacheable &= size <= remaining as u64;
                if cacheable {
                    use sha2::Digest;
                    use std::io::Read;
                    let mut bytes = vec![0; size as usize];
                    f.read_exact(&mut bytes)
                        .map_err(|_| HostResponse::value_error("来源读取失败，请重新核对"))?;
                    contents.push((path.clone(), sha2::Sha256::digest(&bytes).into()));
                    let data = self
                        .fingerprint(path, bytes)
                        .map_err(|e| source_error(n, e))?;
                    remaining -= data.len();
                    snapshot = Some(data);
                } else {
                    contents.push((path.clone(), self.source_digest(&mut f)?));
                }
                let handle = Handle::from_file(f)
                    .map_err(|_| HostResponse::value_error("无法确认附件身份"))?;
                // Do not shortcut overlap checks for aliases or several
                // sheets of one workbook. Only distinct mounted files can
                // qualify for an aggregate hit.
                cacheable &= !identities.iter().flatten().any(|old| old == &handle);
                Some(handle)
            } else {
                workbook = true;
                None
            };
            prepared.push((item, text_file, snapshot));
            identities.push(file);
        }
        let preview = cacheable.then(|| {
            let parts: Vec<_> = prepared
                .iter()
                .map(|(_, _, s)| s.as_ref().expect("all sources prefetched").key)
                .collect();
            reuse::key(&("preview", req, parts))
        });
        let cached = preview.and_then(|k| self.job_policy.reuse.json(k));
        let hit = cached.is_some();
        let (mut summary, sheets) = if let Some(saved) = cached {
            for (item, _, _) in &prepared {
                self.file_usage
                    .record_read(item.source.path.as_deref().expect("mounted source"));
            }
            (saved, None)
        } else {
            let mut regions: Vec<Region> = Vec::new();
            let mut union = Combine::new(report.is_some());
            let mut book = Ledger::default();
            for (index, ((item, text_file, snapshot), mut file)) in
                prepared.into_iter().zip(identities).enumerate()
            {
                let n = index + 1;
                let table = self
                    .business_source(item.source, true, snapshot, report.is_some())
                    .map_err(|e| source_error(n, e))?;
                if file.is_none()
                    && let Some(path) = self.working_wb.path.as_deref()
                {
                    // The active document can itself be mounted under a virtual alias.
                    file = Some(Handle::from_path(path).map_err(|_| {
                        HostResponse::value_error(
                            "当前工作簿文件身份无法核实，请确认来源文件仍可读取",
                        )
                    })?);
                }
                let (sheet, row, col, height, width) = table.bounds();
                let region = Region {
                    file,
                    sheet: sheet.to_owned(),
                    text_file,
                    row,
                    col,
                    height,
                    width,
                };
                if regions.iter().any(|prev| region.overlaps(prev)) {
                    return Err(HostResponse::value_error(format!(
                        "来源 {n} 与之前的区域重复或重叠，请核对文件和工作表"
                    )));
                }
                regions.push(region);
                cells += height.saturating_mul(width);
                rows += height;
                if cells > MAX_CELLS || rows > MAX_ROWS {
                    return Err(HostResponse::value_error(
                        "来源合计超过 25 万行或 200 万格，请按完整业务组分区处理",
                    ));
                }
                let result = if ledger {
                    book.push(table, item.right, item.extra)
                } else {
                    union.push(table, item.extra)
                };
                result.map_err(|e| HostResponse::value_error(format!("来源 {n}，{e}")))?;
            }
            if self.is_cancelled() {
                return Err(HostResponse::runtime_error("已取消业务任务"));
            }
            let result = if ledger {
                book.finish_with_progress(mode, limit, report.is_some(), || {
                    self.touch_progress();
                    !self.is_cancelled()
                })
            } else {
                union.finish()
            }
            .map_err(HostResponse::value_error)?;
            result
        };
        if summary["partitions"].as_u64().unwrap_or_default() == 0
            || summary["partitioned_rows"].as_u64().is_none()
            || summary["partitioned_rows"] != summary["rows"]
            || summary["sources"] != count
        {
            return Err(HostResponse::runtime_error(
                "分区归并数量与输入不一致，未生成汇总",
            ));
        }
        #[cfg(test)]
        if let Some(change) = tests::BEFORE_DELIVERY.with(|h| h.borrow_mut().take()) {
            change();
        }
        for (path, old) in &contents {
            let (mut f, _) = self
                .mounts
                .open_confined_file(path, io_helpers::MAX_TABLE_FILE_BYTES)
                .map_err(HostResponse::from)?;
            if self.source_digest(&mut f)? != *old {
                return Err(HostResponse::value_error(
                    "分析期间来源文件发生变化，请重新核对",
                ));
            }
        }
        for (path, old) in &manifest {
            if self.mounts.stat(path).map_err(HostResponse::from)? != *old {
                return Err(HostResponse::value_error(
                    "分析期间来源文件发生变化，请重新核对",
                ));
            }
        }
        let folder_verified = !folders.roots.is_empty();
        if folder_verified {
            let mut current = Manifest::new();
            for root in folders.roots {
                for f in self.scan_business_folder(&root)? {
                    current.insert(f.path.clone(), f);
                }
            }
            if folders.files != current || !current.iter().all(|(p, f)| manifest.get(p) == Some(f))
            {
                return Err(HostResponse::value_error(
                    "目录中的来源已变化，请重新核实清单",
                ));
            }
        }
        let coverage = if let Some(initial) = inventory {
            let current = self.business_inventory()?;
            if initial != current || current != manifest || current.is_empty() {
                return Err(HostResponse::value_error(
                    "来源清单不一致，不能确认已覆盖全部挂载表格，请重新核实范围",
                ));
            }
            true
        } else {
            false
        };
        if self.is_cancelled() {
            return Err(HostResponse::runtime_error("已取消业务任务，未交付报告"));
        }
        if !hit && let Some(k) = preview {
            self.job_policy.reuse.remember(k, &summary);
        }
        for k in [
            "sources",
            "rows",
            "mapped",
            "amount_flow",
            "tax_basis",
            "partitions",
            "partitioned_rows",
            "left_sources",
            "right_sources",
            "party",
            "party_right",
            "matched",
            "matched_groups",
            "blocked_groups",
            "totals_complete",
            "mode",
        ] {
            if let Some(v) = summary.get(k) {
                receipt[k] = v.clone();
            }
        }
        // Keep the receipt small enough to survive observation compaction.
        // Only validated currency codes and integer counters, never source text.
        if ledger && let Some(totals) = summary["totals_by_currency"].as_object() {
            receipt["currencies"] = json!(totals.len());
            receipt["balances"] = json!(
                totals
                    .iter()
                    .take(3)
                    .map(|(code, v)| {
                        json!([code, v["outstanding_cents"], v["unallocated_cents"]])
                    })
                    .collect::<Vec<_>>()
            );
        }
        receipt["folder_verified"] = json!(folder_verified);
        summary["folder_verified"] = json!(folder_verified);
        receipt["workbook"] = json!(workbook);
        receipt["coverage_verified"] = json!(coverage);
        receipt["compared"] = json!(ledger);
        receipt["issues"] = json!(summary["issue_count"].as_u64().unwrap_or_default());
        receipt["files"] = json!(manifest.len());
        summary["coverage_verified"] = json!(coverage);
        summary["files"] = json!(manifest.len());
        if self.is_cancelled() {
            return Err(HostResponse::runtime_error("已取消业务任务，未交付报告"));
        }
        if let Some(path) = report {
            let specs = sheets.ok_or_else(|| HostResponse::runtime_error("报告内容未生成"))?;
            let report_id = self.job_policy.validate_report(req, &summary, &specs)?;
            let output = self
                .output_dir
                .as_mut()
                .ok_or_else(|| HostResponse::permission_error("导出目录不可用"))?;
            let (file, names) = io_helpers::export_business_report(
                output,
                path,
                &JsonValue::Array(specs),
                self.progress.as_deref(),
                self.cancel.as_ref(),
            )
            .map_err(HostResponse::from)?;
            self.stats.files_exported += 1;
            if let Some(progress) = &self.progress {
                progress.inc_exported();
            }
            receipt["report_created"] = json!(true);
            receipt["report_verified"] = json!(true);
            self.job_policy.delivered(report_id);
            summary["report"] = json!({"path":file.virtual_path,"bytes":file.bytes_written,"sheets":names,"verified":true});
        }
        Ok(summary)
    }

    pub(super) fn op_business_job(&mut self, req: &HostRequest) -> HostResponse {
        let ledger = req.name == "reconcile_ledgers";
        let mut receipt = json!({"sources":0,"rows":0,"mapped":false,"compared":false,"matched":false,
            "left_sources":0,"right_sources":0,"mode":"strict","issues":0,"party":false,
            "coverage_verified":false,"report_created":false,"report_verified":false,
            "stale":false,"multiple":false,"failed":false,"complete":false});
        let result = self.run_job(req, ledger, &mut receipt);
        super::job_rules::annotate(req, &result, &mut receipt);
        receipt["complete"] = json!(result.is_ok());
        receipt["failed"] = json!(result.is_err());
        let slot = if ledger {
            &mut self.jobs.ledger
        } else {
            &mut self.jobs.combine
        };
        if slot.is_some() {
            receipt["multiple"] = json!(true);
        }
        *slot = Some(receipt);
        match result {
            Ok(report) => HostResponse::ok(report),
            Err(e) => e,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai_sandbox::fs_guard::mount_specs_from_paths;
    use crate::test_env::TestEnv;
    use std::fmt::Write;

    std::thread_local! {
        /// 汇总算完、交付核对之前执行一次，用来模拟其他程序改写来源。
        pub(super) static BEFORE_DELIVERY: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
    }

    #[test]
    fn m314x_a_report_is_refused_when_a_source_changed_but_kept_its_size_and_time() {
        let env = TestEnv::new("ledger-source-contents");
        let (root, out) = (env.path("input"), env.path("out"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        let write = |p: &std::path::Path, id: &str, amount: u32| {
            std::fs::write(p, format!("\u{feff}订单号,金额\n{id},{amount}\n")).unwrap();
        };
        // With a report name the sources are streamed. Without one they are kept in memory.
        for report in [true, false] {
            for changed in [false, true] {
                let (a, z) = (root.join("a.csv"), root.join("z.csv"));
                write(&a, "A", 10);
                write(&z, "Z", 20);
                let mounts = mount_specs_from_paths(std::slice::from_ref(&root));
                let mut bridge = WorkbookBridge::from_workbook(
                    &Workbook::new_blank(), 0, &mounts,
                    Some(crate::ai_sandbox::fs_guard::OutputDirSpec::new(out.clone())),
                )
                .unwrap();
                if changed {
                    BEFORE_DELIVERY.with(|h| {
                        *h.borrow_mut() = Some(Box::new(move || {
                            for (p, id, amount) in [(&a, "A", 11), (&z, "Z", 21)] {
                                let time = std::fs::metadata(p).unwrap().modified().unwrap();
                                write(p, id, amount);
                                std::fs::File::options().write(true).open(p).unwrap()
                                    .set_modified(time).unwrap();
                            }
                        }))
                    });
                }
                let file = format!("report-{report}-{changed}.xlsx");
                let mut args = vec![json!({"folder":"/input"})];
                if report {
                    args.push(json!(file));
                }
                let response = bridge.handle_call(HostRequest {
                    name: "combine_tables".into(),
                    args,
                    kwargs: [("verify_all".into(), json!(true))].into(),
                });
                let ok = matches!(response, HostResponse::Ok { .. });
                assert_eq!(ok, !changed, "report={report}: {response:?}");
                assert_eq!(out.join(&file).exists(), report && !changed);
            }
        }
    }

    #[test]
    fn ledger_host_partitions_all_rows_across_large_folder_inputs() {
        let env = TestEnv::new("ledger-large-folder");
        let root = env.path("fixtures");
        for (path, amount) in [
            ("orders/a.csv", 100),
            ("paid/b.csv", 30),
            ("paid/c.csv", 70),
        ] {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut csv = String::from("\u{feff}订单号,金额\n");
            for i in 0..40_001 {
                writeln!(csv, "A{i},{amount}").unwrap();
            }
            std::fs::write(path, csv).unwrap();
        }
        let mounts = mount_specs_from_paths(&[root]);
        let mut bridge =
            WorkbookBridge::from_workbook(&Workbook::new_blank(), 0, &mounts, None).unwrap();
        let response = bridge.handle_call(HostRequest {
            name: "reconcile_ledgers".into(),
            args: vec![
                json!({"folder":"/input/orders"}),
                json!({"folder":"/input/paid"}),
            ],
            kwargs: [
                ("verify_all".into(), json!(true)),
                ("mode".into(), json!("one_to_many")),
            ]
            .into(),
        });
        let HostResponse::Ok { value } = response else {
            panic!("{response:?}");
        };
        assert_eq!(value["coverage_verified"], true);
        assert_eq!(value["files"], 3);
        assert_eq!(value["rows"], 120_003);
        assert_eq!(value["partitioned_rows"], value["rows"]);
        assert!(value["partitions"].as_u64().unwrap() > 1);
        assert_eq!(value["matched_groups"], 40_001);
        assert_eq!(value["issue_count"], 0);
    }
}
