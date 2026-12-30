//! Read-only planning and explicit, per-script source reconciliation.
//! An expected list is supplied by the script: browsing a directory does not
//! imply that every file in that directory belongs in the workbook.

use super::*;
use io_helpers::MAX_LIST_FILES_ENTRIES;

const SAMPLE_LIMIT: usize = 10;

#[derive(Default)]
pub(super) struct FileUsage {
    floating: Vec<String>,
    embedded: BTreeMap<(usize, u32, u32), String>,
    // A first page is a successful preview, but only a complete read may
    // satisfy verify_files. Track distinct paths separately for the receipt.
    previewed: BTreeSet<String>,
    reads: BTreeSet<String>,
    reads_overflow: bool,
    // Each continuation is bound to the exact file snapshot, sheet, and page size.
    table_pages: BTreeMap<reuse::Key, (usize, usize)>,
    image_check: Option<JsonValue>,
    read_check: Option<JsonValue>,
}

impl FileUsage {
    fn invalidate(check: &mut Option<JsonValue>) {
        if let Some(report) = check
            && report["stale"] != true
        {
            *report = json!({
                "matched": false,
                "stale": true,
                "warning": "核对后文件处理结果已变化，请重新调用 verify_files。",
            });
        }
    }

    pub(super) fn record_table_page(
        &mut self,
        path: &str,
        key: reuse::Key,
        page: io_helpers::TablePage,
        value: &JsonValue,
    ) {
        self.record_preview(path);
        let pos = (page.offset, page.col_offset);
        if pos != (0, 0) && self.table_pages.get(&key) != Some(&pos) {
            return;
        }
        let next = if let Some(row) = value["next_offset"].as_u64() {
            (row as usize, page.col_offset)
        } else if let Some(col) = value["next_col_offset"].as_u64() {
            (0, col as usize)
        } else {
            self.table_pages.remove(&key);
            if pos != (0, 0) || value["truncated"] != true {
                self.record_read(path);
            }
            return;
        };
        if self.table_pages.len() < MAX_LIST_FILES_ENTRIES || self.table_pages.contains_key(&key) {
            self.table_pages.insert(key, next);
        }
    }

    fn record_preview(&mut self, path: &str) {
        if self.previewed.len() < MAX_LIST_FILES_ENTRIES {
            self.previewed.insert(monty_types::normalize_virtual_path(path).into_owned());
        }
    }

    pub(super) fn record_read(&mut self, path: &str) {
        self.record_preview(path);
        let path = monty_types::normalize_virtual_path(path);
        if self.reads.len() < MAX_LIST_FILES_ENTRIES {
            if self.reads.insert(path.into_owned()) {
                Self::invalidate(&mut self.read_check);
            }
        } else if !self.reads.contains::<str>(&path) {
            self.reads_overflow = true;
            Self::invalidate(&mut self.read_check);
        }
    }

    pub(super) fn record_image(&mut self, path: &str, embedded: Option<(usize, u32, u32)>) {
        let path = monty_types::normalize_virtual_path(path).into_owned();
        if let Some(cell) = embedded {
            self.embedded.insert(cell, path);
        } else {
            self.floating.push(path);
        }
        Self::invalidate(&mut self.image_check);
    }

    pub(super) fn remove_embedded(&mut self, cell: (usize, u32, u32)) {
        if self.embedded.remove(&cell).is_some() {
            Self::invalidate(&mut self.image_check);
        }
    }
}

#[derive(Default)]
struct Batch {
    start: usize,
    bytes: usize,
    estimated: bool,
}

impl Batch {
    fn finish(&self, end: usize) -> JsonValue {
        json!({
            "start": self.start,
            "end": end,
            "estimated_bytes": self.bytes,
            "estimated": self.estimated,
        })
    }
}

fn difference(
    left: &BTreeMap<&str, usize>,
    right: &BTreeMap<&str, usize>,
) -> (usize, Vec<JsonValue>, bool) {
    let mut total = 0;
    let mut samples = Vec::new();
    let mut truncated = false;
    for (&path, &count) in left {
        let n = count.saturating_sub(right.get(path).copied().unwrap_or_default());
        if n > 0 {
            total += n;
            if samples.len() < SAMPLE_LIMIT {
                samples.push(json!({"path": path, "count": n}));
            } else {
                truncated = true;
            }
        }
    }
    (total, samples, truncated)
}

impl WorkbookBridge {
    /// Visible even if Python does not return its comparison as the final expression.
    /// Publish only with an authoritative successful workbook receipt.
    /// Distinct table/text sources successfully read in this script. Capped by the manifest.
    pub(crate) fn successful_file_reads(&self) -> usize {
        self.file_usage.previewed.len()
    }

    pub(crate) fn file_verification(&self) -> Option<JsonValue> {
        let usage = &self.file_usage;
        if usage.image_check.is_none() && usage.read_check.is_none() {
            return None;
        }
        let checks = usage.image_check.iter().chain(usage.read_check.iter());
        Some(json!({
            "matched": checks.clone().all(|check| check["matched"] == true),
            "stale": checks.clone().any(|check| check["stale"] == true),
            "images": usage.image_check,
            "reads": usage.read_check,
        }))
    }

    pub(super) fn op_file_workflow(&mut self, req: &HostRequest) -> HostResponse {
        let Some(entries) = req.param(0, "paths").and_then(JsonValue::as_array) else {
            return HostResponse::type_error(
                "paths must be a list of virtual paths or file entries",
            );
        };
        if entries.len() > MAX_LIST_FILES_ENTRIES {
            return HostResponse::value_error(format!(
                "paths exceeds {MAX_LIST_FILES_ENTRIES} entries; process one list_files_page at a time"
            ));
        }
        let mut paths = Vec::with_capacity(entries.len());
        for (idx, entry) in entries.iter().enumerate() {
            let Some(path) = entry.as_str().or_else(|| {
                entry
                    .get("virtual_path")
                    .or_else(|| entry.get("path"))
                    .and_then(JsonValue::as_str)
            }) else {
                return HostResponse::type_error(format!(
                    "paths[{idx}] must provide a virtual path"
                ));
            };
            if entry.get("is_dir") == Some(&JsonValue::Bool(true)) {
                return HostResponse::value_error(format!(
                    "paths[{idx}] is a directory; use include_dirs=False"
                ));
            }
            match self.mounts.manifest_path(path) {
                Ok(p) => paths.push(p),
                Err(e) => return e.into(),
            }
        }
        if req.name == "verify_files" {
            self.verify_files(req, &paths)
        } else {
            self.plan_image_batches(req, entries, &paths)
        }
    }

    fn plan_image_batches(
        &mut self,
        req: &HostRequest,
        entries: &[JsonValue],
        paths: &[String],
    ) -> HostResponse {
        let batch_size = match req.param(1, "batch_size") {
            None | Some(JsonValue::Null) => 100,
            Some(v) => match v.as_u64() {
                Some(n) if n > 0 => n.min(MAX_IMAGES_PER_SCRIPT as u64) as usize,
                _ => return HostResponse::value_error("batch_size must be a positive integer"),
            },
        };
        let default_dim =
            match Self::parse_max_dim_px_val(req.param(2, "max_dim_px"), DEFAULT_MAX_DIM_PX) {
                Ok(dim) => dim,
                Err(e) => return e,
            };
        let mut sizes = BTreeMap::new();
        let mut batches = Vec::new();
        let mut batch = Batch::default();
        let mut any_estimate = false;
        for (idx, (path, entry)) in paths.iter().zip(entries).enumerate() {
            if self.is_cancelled() {
                return HostResponse::runtime_error("operation cancelled");
            }
            self.touch_progress();
            let dim = match Self::parse_max_dim_px_val(entry.get("max_dim_px"), default_dim) {
                Ok(n) => n,
                Err(e) => return e,
            };
            let key = (path.as_str(), dim);
            let (bytes, estimated) = if let Some(&size) = sizes.get(&key) {
                size
            } else {
                let size = match io_helpers::image_placement_estimate(
                    &mut self.mounts,
                    path,
                    dim,
                    self.progress.as_deref(),
                    self.cancel.as_ref(),
                ) {
                    Ok(size) => size,
                    Err(e) => return e.into(),
                };
                sizes.insert(key, size);
                size
            };
            // A conservative estimate for one converted image can exceed
            // the entire budget. Isolate it; the encoder decides actual fit.
            let reserved = bytes.min(MAX_TOTAL_IMAGE_BYTES);
            if idx > batch.start
                && (idx - batch.start >= batch_size
                    || batch.bytes + reserved > MAX_TOTAL_IMAGE_BYTES)
            {
                batches.push(batch.finish(idx));
                batch = Batch {
                    start: idx,
                    ..Default::default()
                };
            }
            batch.bytes += reserved;
            batch.estimated |= estimated;
            any_estimate |= estimated;
        }
        if !paths.is_empty() {
            batches.push(batch.finish(paths.len()));
        }
        let mut result = json!({
            "count": paths.len(),
            "batch_size": batch_size,
            "batch_count": batches.len(),
            "max_images_per_script": MAX_IMAGES_PER_SCRIPT,
            "max_bytes_per_script": MAX_TOTAL_IMAGE_BYTES,
            "estimated": any_estimate,
            "separate_scripts": true,
            "warning": any_estimate.then_some("转码图片按目标像素估算，每批使用独立 run_python。实际超限时继续拆批或降低 max_dim_px。"),
        });
        result["batches"] = JsonValue::Array(batches);
        HostResponse::ok(result)
    }

    fn verify_files(&mut self, req: &HostRequest, paths: &[String]) -> HostResponse {
        let kind = match req.param(1, "kind") {
            None | Some(JsonValue::Null) => "images",
            Some(JsonValue::String(s)) if matches!(s.as_str(), "images" | "reads") => s.as_str(),
            _ => return HostResponse::value_error("kind must be 'images' or 'reads'"),
        };
        let mut expected = BTreeMap::new();
        let mut actual = BTreeMap::new();
        if kind == "images" {
            for path in paths {
                *expected.entry(path.as_str()).or_insert(0usize) += 1;
            }
            for path in self
                .file_usage
                .floating
                .iter()
                .chain(self.file_usage.embedded.values())
            {
                *actual.entry(path.as_str()).or_insert(0usize) += 1;
            }
        } else {
            if self.file_usage.reads_overflow {
                return HostResponse::value_error(format!(
                    "more than {MAX_LIST_FILES_ENTRIES} files read; verify smaller groups in separate scripts"
                ));
            }
            for path in paths {
                expected.insert(path.as_str(), 1usize);
            }
            for path in &self.file_usage.reads {
                actual.insert(path.as_str(), 1usize);
            }
        }
        let (missing_count, missing, missing_truncated) = difference(&expected, &actual);
        let (extra_count, extra, extra_truncated) = difference(&actual, &expected);
        let report = json!({
            "kind": kind,
            "scope": "current_script",
            "matched": missing_count == 0 && extra_count == 0,
            "expected_count": expected.values().sum::<usize>(),
            "actual_count": actual.values().sum::<usize>(),
            "missing_count": missing_count,
            "extra_count": extra_count,
            "missing": missing,
            "extra": extra,
            "samples_truncated": missing_truncated || extra_truncated,
        });
        if kind == "images" {
            self.file_usage.image_check = Some(report.clone());
        } else {
            self.file_usage.read_check = Some(report.clone());
        }
        HostResponse::ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai_sandbox::fs_guard::mount_specs_from_paths;
    use crate::ai_sandbox::{SandboxConfig, run_sandbox_subprocess};
    use crate::test_env::TestEnv;
    use std::io::Cursor;

    fn fixtures(env: &TestEnv) -> Vec<MountSpec> {
        let dir = env.path("input");
        std::fs::create_dir_all(&dir).unwrap();
        let mut bytes = Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(96, 32, image::Rgba([1, 2, 3, 255]))
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        std::fs::write(dir.join("a.png"), bytes.get_ref()).unwrap();
        std::fs::write(dir.join("b.png"), bytes.get_ref()).unwrap();
        // Padding a valid PNG after IEND gives a precise byte boundary with a
        // tiny pixel buffer. The original file is preserved for native PNGs.
        let mut padded = bytes.into_inner();
        padded.resize(1024 * 1024, 0);
        std::fs::write(dir.join("quota.png"), padded).unwrap();
        std::fs::write(dir.join("data.txt"), "hello").unwrap();
        std::fs::write(dir.join("sheet.csv"), "a,b\n1,2\n").unwrap();
        mount_specs_from_paths(&[dir])
    }

    fn run(mounts: &[MountSpec], code: &str) -> (JsonValue, WorkbookBridge) {
        let mut bridge =
            WorkbookBridge::from_workbook(&Workbook::new_blank(), 0, mounts, None).unwrap();
        let mut cfg = SandboxConfig::new(code);
        cfg.input_mounts = mounts.to_vec();
        let result = run_sandbox_subprocess(&cfg, &mut bridge, &SandboxCancel::new()).unwrap();
        (result.value, bridge)
    }

    #[test]
    fn python_image_plan_splits_count_and_bytes_and_verifies_real_placements() {
        let env = TestEnv::new("sbx-image-plan");
        let mounts = fixtures(&env);
        let (out, bridge) = run(
            &mounts,
            r#"
a = '/input/a.png'
b = '/input/b.png'
entries = list_files_page('/input', exts=['png'], limit=2)['entries']
count = plan_image_batches([a] * 501, batch_size=700)
quota = plan_image_batches([{'path': '/input/quota.png', 'size': 1}] * 129, batch_size=500)
resized = plan_image_batches([{'virtual_path': a, 'max_dim_px': 16}])
plan = plan_image_batches(entries, batch_size=2)
batch = plan['batches'][0]
paths = entries[batch['start']:batch['end']]
before = verify_files(paths)
try:
    wb_insert_images([{'cell': 'C1', 'path': a}] * 501)
except ValueError as e:
    assert 'IMAGE_COUNT_LIMIT' in str(e)
try:
    wb_insert_images([{'cell': 'C1', 'path': '/input/quota.png'}] * 129)
except ValueError as e:
    assert 'IMAGE_BYTES_LIMIT' in str(e)
assert verify_files([])['matched']
wb_insert_images([{'row': i + 1, 'col': 1, 'path': p['path']} for i,p in enumerate(paths)])
after = verify_files(paths)
wrong = verify_files([a, a])
{'count': count, 'quota': quota, 'resized': resized, 'before': before, 'after': after, 'wrong': wrong}
"#,
        );
        let count = &out["count"]["batches"];
        assert_eq!(count.as_array().unwrap().len(), 2);
        assert_eq!(count[0]["start"], 0);
        assert_eq!(count[0]["end"], 500);
        assert_eq!(count[1]["start"], 500);
        assert_eq!(count[1]["end"], 501);
        let quota = &out["quota"]["batches"];
        assert_eq!(quota[0]["estimated_bytes"], MAX_TOTAL_IMAGE_BYTES);
        assert_eq!(quota[0]["estimated"], false);
        assert_eq!(quota[0]["end"], 128);
        assert_eq!(quota[1]["start"], 128);
        assert_eq!(quota[1]["end"], 129);
        assert_eq!(out["resized"]["estimated"], true);
        assert!(out["resized"]["warning"].is_string());
        assert_eq!(out["before"]["actual_count"], 0);
        assert_eq!(out["before"]["missing_count"], 2);
        assert_eq!(out["after"]["matched"], true);
        assert_eq!(out["wrong"]["matched"], false);
        assert_eq!(
            out["wrong"]["missing"],
            json!([{"path":"/input/a.png", "count":1}])
        );
        assert_eq!(
            out["wrong"]["extra"],
            json!([{"path":"/input/b.png", "count":1}])
        );
        assert_eq!(bridge.stats().images_inserted, 2);
        assert_eq!(bridge.pictures[&0].len(), 2);
        let report = bridge.file_verification().unwrap();
        assert_eq!(report["matched"], false);
        assert_eq!(report["stale"], false);
        assert_eq!(report["images"], out["wrong"]);
    }

    #[test]
    fn python_file_check_counts_successes_overwrites_and_failed_batches() {
        let env = TestEnv::new("sbx-file-check");
        let mounts = fixtures(&env);
        let (out, bridge) = run(
            &mounts,
            r#"
a, b = '/input/a.png', '/input/b.png'
x, y = '/input/data.txt', '/input/sheet.csv'
image_info(a)
list_files('/input')
read_text(x)
read_text(x)
read_table(y)
try:
    read_text('/input/absent.txt')
except Exception:
    pass
reads = verify_files([x, y, x], kind='reads')
try:
    wb_insert_images([{'cell': 'A1', 'path': a}, {'cell': 'A2', 'path': '/input/absent.png'}])
except Exception:
    pass
empty = verify_files([])
wb_insert_image(1, 1, a, fit='embed')
wb_insert_image(1, 1, b, fit='embed')
wb_set_cell(1, 1, bold=True)
wb_insert_image(2, 1, b)
twice = verify_files([b, b])
wb_set_cell(1, 1, 'replacement')
final = verify_files([b])
many = verify_files(['/input/file_' + str(i) for i in range(12)], kind='reads')
{'reads': reads, 'empty': empty, 'twice': twice, 'final': final, 'many': many}
"#,
        );
        assert_eq!(out["reads"]["matched"], true);
        assert_eq!(out["reads"]["actual_count"], 2);
        assert_eq!(out["empty"]["matched"], true);
        assert_eq!(out["twice"]["matched"], true);
        assert_eq!(out["twice"]["actual_count"], 2);
        assert_eq!(out["final"]["matched"], true);
        assert_eq!(out["final"]["actual_count"], 1);
        assert_eq!(out["many"]["samples_truncated"], true);
        assert_eq!(out["many"]["missing_count"], 12);
        assert_eq!(
            out["many"]["missing"].as_array().unwrap().len(),
            SAMPLE_LIMIT
        );
        assert_eq!(bridge.stats().images_inserted, 3);
        assert_eq!(bridge.pictures[&0].len(), 1);
        let report = bridge.file_verification().unwrap();
        assert_eq!(report["images"]["matched"], true);
        assert_eq!(report["reads"]["matched"], false);
        assert_eq!(report["matched"], false);
        assert_eq!(report["stale"], false);

        let (_, stale) = run(
            &mounts,
            r#"
read_text('/input/data.txt')
verify_files(['/input/data.txt'], kind='reads')
wb_insert_image(1, 1, '/input/a.png', fit='embed')
verify_files(['/input/a.png'])
wb_set_cell(1, 1, 'replacement')
read_table('/input/sheet.csv')
'not the verification result'
"#,
        );
        let report = stale.file_verification().unwrap();
        assert_eq!(report["stale"], true);
        assert_eq!(report["matched"], false);
        assert_eq!(report["images"]["stale"], true);
        assert_eq!(report["reads"]["stale"], true);
        assert!(
            report["images"]["warning"]
                .as_str()
                .unwrap()
                .contains("verify_files")
        );
    }
}
