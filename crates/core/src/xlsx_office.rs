//! Keep the normalized source private and verify changes against the provider's native re-open.
use super::*;
use crate::office_compat::{self as office, Source};
use std::sync::Arc;

type TestConvertHook =
    Box<dyn Fn(&Path, &Path, Option<&LoadControl>) -> std::result::Result<(), String> + Send + Sync>;

static TEST_CONVERT_HOOKS: std::sync::Mutex<Vec<(std::path::PathBuf, Arc<TestConvertHook>)>> =
    std::sync::Mutex::new(Vec::new());

/// RAII guard unregistering a path-scoped Office conversion hook installed by tests.
pub struct TestConvertHookGuard {
    key: std::path::PathBuf,
    hook: Arc<TestConvertHook>,
}

impl Drop for TestConvertHookGuard {
    fn drop(&mut self) {
        let mut hooks = TEST_CONVERT_HOOKS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        hooks.retain(|(k, h)| !(k == &self.key && Arc::ptr_eq(h, &self.hook)));
    }
}

pub(super) fn install_test_convert_hook(
    path: &Path,
    hook: impl Fn(&Path, &Path, Option<&LoadControl>) -> std::result::Result<(), String>
        + Send
        + Sync
        + 'static,
) -> TestConvertHookGuard {
    let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let hook: Arc<TestConvertHook> = Arc::new(Box::new(hook));
    TEST_CONVERT_HOOKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((key.clone(), Arc::clone(&hook)));
    TestConvertHookGuard { key, hook }
}

pub(super) fn has_test_convert_hook(path: &Path) -> bool {
    find_test_convert_hook(path).is_some()
}

fn find_test_convert_hook(path: &Path) -> Option<Arc<TestConvertHook>> {
    let hooks = TEST_CONVERT_HOOKS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if hooks.is_empty() {
        return None;
    }
    let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    hooks
        .iter()
        .rev()
        .find(|(k, _)| *k == key)
        .map(|(_, h)| Arc::clone(h))
}

#[cfg(windows)]
fn verify_open_report(
    wb: &Workbook,
    normalized: &Path,
    has_vba: bool,
    report: &office::ConvertReport,
) -> Result<()> {
    anyhow::ensure!(
        wb.sheets.len() == report.sheets.len(),
        "原生转换后工作表数量变化（期望 {}，实际 {}）",
        report.sheets.len(),
        wb.sheets.len()
    );
    let bindings = if has_vba {
        Some(vba_bindings(normalized)?)
    } else {
        None
    };
    if let Some(map) = &bindings {
        let actual_book = map
            .get("xl/workbook.xml")
            .and_then(|v| v.as_deref())
            .unwrap_or_default();
        anyhow::ensure!(
            actual_book == report.book_code_name,
            "VBA 工作簿 CodeName 发生变化"
        );
    }
    for (sh, com_sh) in wb.sheets.iter().zip(&report.sheets) {
        anyhow::ensure!(sh.name == com_sh.name, "原生转换后工作表名变化：{}", com_sh.name);
        let vis_ok = match com_sh.visible {
            -1 => !sh.hidden && !sh.very_hidden,
            0 => sh.hidden && !sh.very_hidden,
            2 => sh.very_hidden,
            _ => true,
        };
        anyhow::ensure!(vis_ok, "原生转换后工作表可见性改变：{}", sh.name);
        let sh_protected = sh.protection.as_ref().is_some_and(|p| p.sheet);
        anyhow::ensure!(
            sh_protected == com_sh.protect,
            "原生转换后工作表保护状态改变：{}",
            sh.name
        );
        anyhow::ensure!(
            sh.charts.len() == com_sh.charts_count.max(0) as usize,
            "原生转换后图表数量变化：{}",
            sh.name
        );
        anyhow::ensure!(
            sh.notes.len() + sh.threads.len() == com_sh.comments_count.max(0) as usize,
            "原生转换后批注数量变化：{}",
            sh.name
        );
        anyhow::ensure!(
            sh.tables.len() == com_sh.tables_count.max(0) as usize,
            "原生转换后表格对象数量变化：{}",
            sh.name
        );
        if com_sh.cf_count > 0 {
            anyhow::ensure!(
                !sh.cf.blocks.is_empty() || sh.cf.unknown_ext,
                "原生转换后条件格式丢失：{}",
                sh.name
            );
        }
        if com_sh.hyperlinks_count > 0 {
            anyhow::ensure!(
                !sh.hyperlinks.is_empty(),
                "原生转换后超链接丢失：{}",
                sh.name
            );
        }
        if com_sh.autofilter {
            anyhow::ensure!(
                sh.filter.is_some(),
                "原生转换后自动筛选丢失：{}",
                sh.name
            );
        }
        if let Some(map) = &bindings {
            let part = sh.source_part.as_deref().unwrap_or_default();
            let actual_code = map
                .get(part)
                .and_then(|v| v.as_deref())
                .unwrap_or_default();
            anyhow::ensure!(
                actual_code == com_sh.code_name,
                "VBA 工作表 CodeName 发生变化：{}",
                sh.name
            );
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn verify_open_report(_: &Workbook, _: &Path, _: bool, _: &office::ConvertReport) -> Result<()> {
    Ok(())
}

/// Fast preflighted Office load for BIFF8 files (`.xls`, `.et`, `.ett`):
/// avoids throwaway `load_rust`, redundant digests, redundant CFB opens,
/// and redundant full-stream `inspect` scans.
pub(super) fn load_preflighted(
    path: &Path,
    pf: &office::BiffPreflight,
    ctrl: Option<Arc<LoadControl>>,
) -> Result<(Workbook, LoadDiag)> {
    anyhow::ensure!(pf.inspect_stream.is_ok(), "{}", pf.inspect_stream.as_ref().unwrap_err());
    anyhow::ensure!(
        !pf.has_file_sharing,
        "转换不能核验修改密码或允许编辑区域，请保留原件"
    );
    anyhow::ensure!(!pf.has_unsafe_formula, "工作簿包含外部调用公式");

    let directory = Arc::new(private_workbook_dir()?);
    let input = directory
        .path()
        .join("input")
        .with_extension(path.extension().unwrap_or_default());
    if let Some(raw_bytes) = &pf.raw_bytes {
        std::fs::write(&input, raw_bytes)?;
    } else {
        std::fs::copy(path, &input)?;
    }
    #[cfg(windows)]
    {
        let mut permissions = std::fs::metadata(&input)?.permissions();
        if permissions.readonly() {
            permissions.set_readonly(false);
            std::fs::set_permissions(&input, permissions)?;
        }
    }

    let attachments = office::attachments::prepare_preflighted(
        &input,
        &directory,
        pf.format,
        pf.has_vba,
        pf.has_extra_streams,
    )?;
    let normalized = directory.path().join(if pf.has_vba {
        "source.xlsm"
    } else {
        "source.xlsx"
    });
    if let Some(c) = ctrl.as_deref() {
        c.set_stage(LOAD_STAGE_OFFICE_CONVERT);
    }
    let report = if let Some(hook) = find_test_convert_hook(path) {
        hook(&input, &normalized, ctrl.as_deref()).map_err(anyhow::Error::msg)?;
        None
    } else {
        Some(office::convert_with_report(
            &input,
            &normalized,
            None,
            pf.format,
            if pf.has_vba { 52 } else { 51 },
            "",
            pf.calc_manual,
            pf.has_vba,
            pf.has_wps_ext,
            ctrl.as_deref(),
        )?)
    };
    if let Some(c) = ctrl.as_deref() {
        c.set_stage(LOAD_STAGE_PARSING);
    }
    let (mut wb, mut diag) = load_rust(&normalized, ctrl.clone())?;
    if let Some(c) = ctrl.as_deref() {
        c.set_stage(LOAD_STAGE_VERIFYING);
    }
    anyhow::ensure!(
        !diag.has_fatal(),
        "中间工作簿无法完整读取：{}",
        diag.summary()
    );
    // Restore original BIFF8 calc_manual (COM stayed in xlCalculationManual on open
    // to skip redundant Excel recalculation), guard against synthetic calcId, and
    // re-run `mark_uncalculated_import` under the restored calc mode so empty cached
    // formula cells are never missed.
    wb.calc_manual = pf.calc_manual;
    if pf.is_biff8 {
        crate::xls_read::apply_iteration_settings(&pf.wb_stream, &mut wb);
    }
    if !pf.biff_cache_current {
        diag.open_formula_cache.declared_current = false;
    }
    mark_uncalculated_import(&mut wb, pf.has_uncalced);
    if let Some(report) = &report {
        verify_open_report(&wb, &normalized, pf.has_vba, report)?;
    }
    if pf.is_biff8 && pf.has_character_resources {
        let cancelled = || ctrl.as_deref().is_some_and(LoadControl::is_cancelled);
        let source = crate::xls_read::load_biff_fast_stream(path, &pf.wb_stream, pf.has_vba, Some(&cancelled))?;
        anyhow::ensure!(source.text_complete, "来源 BIFF 字符数据不完整，需保留原包");
        biff_text_io::attach(&source.workbook, &mut wb)?;
    }
    anyhow::ensure!(
        binary::native::digest(path)? == pf.digest,
        "打开期间来源已变化，请重新打开"
    );
    office::check_project_model(&wb, pf.has_vba)?;
    if let Some(parts) = &attachments {
        diag.push(
            None,
            "Workbook",
            "原生格式附属部件",
            format!(
                "已保留 {}。专有部件内的地址不随行列移动。",
                parts.description()?
            ),
            false,
        );
    }
    let _ = std::fs::remove_file(input);
    wb.path = Some(path.to_path_buf());
    wb.office_source = Some(Arc::new(Source {
        original_digest: pf.digest,
        native_properties: None,
        attachments: attachments.clone(),
        simple_biff_source: false,
        wps_origin: pf.has_wps_ext,
        password_mode: None,
        delegated_full_rewrite: false,
        normalized,
        has_normalized: true,
        _directory: Some(directory),
    }));
    Ok((wb, diag))
}

pub(super) fn load(
    path: &Path,
    raw: &Workbook,
    ctrl: Option<Arc<LoadControl>>,
) -> Result<(Workbook, LoadDiag)> {
    let format = office::format(path).context("不支持的原生格式")?;
    office::check_project_model(raw, raw.has_vba)?;
    let directory = Arc::new(private_workbook_dir()?);
    let input = directory
        .path()
        .join("input")
        .with_extension(path.extension().unwrap_or_default());
    std::fs::copy(path, &input)?;
    #[cfg(windows)]
    {
        let mut permissions = std::fs::metadata(&input)?.permissions();
        if permissions.readonly() {
            permissions.set_readonly(false);
            std::fs::set_permissions(&input, permissions)?;
        }
    }
    let digest = binary::native::digest(&input)?;
    let wps_origin = office::has_wps_extension(&input);
    let keep_validation_properties = format == 56 && raw.sheets.iter().any(|s| !s.dv.is_empty())
        && office::attachments::has_document_property_streams(&input)?;
    let attachments = if keep_validation_properties {
        office::attachments::prepare_preflighted(&input, &directory, format, raw.has_vba, true)?
    } else {
        office::attachments::prepare(&input, &directory, format, raw.has_vba)?
    };
    if attachments.is_none() && raw.has_vba {
        office::inspect_project(&input, raw.has_vba)?;
    }
    let normalized = directory.path().join(if raw.has_vba {
        "source.xlsm"
    } else {
        "source.xlsx"
    });
    if let Some(c) = ctrl.as_deref() {
        c.set_stage(LOAD_STAGE_OFFICE_CONVERT);
    }
    let report = if let Some(hook) = find_test_convert_hook(path) {
        hook(&input, &normalized, ctrl.as_deref()).map_err(anyhow::Error::msg)?;
        None
    } else {
        Some(office::convert_with_report(
            &input,
            &normalized,
            None,
            format,
            if raw.has_vba { 52 } else { 51 },
            "",
            raw.calc_manual,
            raw.has_vba,
            wps_origin,
            ctrl.as_deref(),
        )?)
    };
    if let Some(c) = ctrl.as_deref() {
        c.set_stage(LOAD_STAGE_PARSING);
    }
    let (mut wb, mut diag) = load_rust(&normalized, ctrl.clone())?;
    if let Some(c) = ctrl.as_deref() {
        c.set_stage(LOAD_STAGE_VERIFYING);
    }
    anyhow::ensure!(
        !diag.has_fatal(),
        "中间工作簿无法完整读取：{}",
        diag.summary()
    );
    wb.calc_manual = raw.calc_manual;
    (wb.calc_iterate, wb.calc_max_iterations, wb.calc_max_change) =
        (raw.calc_iterate, raw.calc_max_iterations, raw.calc_max_change);
    mark_uncalculated_import(&mut wb, false);
    if let Some(report) = &report {
        verify_open_report(&wb, &normalized, raw.has_vba, report)?;
    }
    biff_text_io::attach(raw, &mut wb)?;
    anyhow::ensure!(
        binary::native::digest(path)? == digest,
        "打开期间来源已变化，请重新打开"
    );
    office::check_project_model(&wb, raw.has_vba)?;
    if let Some(parts) = &attachments {
        diag.push(
            None,
            "Workbook",
            "原生格式附属部件",
            format!(
                "已保留 {}。专有部件内的地址不随行列移动。",
                parts.description()?
            ),
            false,
        );
    }
    std::fs::remove_file(input)?;
    wb.path = Some(path.to_path_buf());
    wb.office_source = Some(Arc::new(Source {
        original_digest: digest,
        native_properties: None,
        attachments: attachments.clone(),
        simple_biff_source: attachments.is_none()
            && format == 56
            && !raw.load_incomplete
            && crate::xls_write::lossy_features(raw).is_empty(),
        wps_origin,
        password_mode: None,
        delegated_full_rewrite: false,
        normalized,
        has_normalized: true,
        _directory: Some(directory),
    }));
    Ok((wb, diag))
}

pub(super) fn uses_provider(wb: &Workbook, target: &Path) -> bool {
    let Some(fmt) = office::format(target) else {
        return false;
    };
    if fmt == 56
        && (biff8::objects::patch_source(wb, target).is_some()
            || (biff8::objects::has_reports(wb) && biff8::objects::can_create(wb)))
    {
        return false;
    }
    if !office::enabled() || wb.load_incomplete {
        return false;
    }
    if let Some(source) = &wb.office_source {
        if fmt == 56
            && source.simple_biff_source
            && source.attachments.is_none()
            && wb.names.is_empty()
            && wb.links.is_empty()
            && wb.sources.is_empty()
            && wb.external_pivots.is_empty()
            && crate::xls_write::lossy_features(wb).is_empty()
        {
            return false;
        }
        return true;
    }
    if wb
        .path
        .as_deref()
        .is_some_and(|p| office::format(p).is_some() && same_file(p, target))
    {
        return false;
    }
    fmt != 56
        || !crate::xls_write::lossy_features(wb).is_empty()
        || !wb.names.is_empty()
        || !wb.links.is_empty()
        || !wb.sources.is_empty()
        || !wb.external_pivots.is_empty()
}

// Excel assigns a fresh revision UID to a hyperlink when exporting the BIFF
// representation to OOXML. All navigation, tooltip and range fields remain significant.
fn equivalent_link(a: &crate::hyperlinks::Hyperlink, b: &crate::hyperlinks::Hyperlink) -> bool {
    let without_revision = |link: &crate::hyperlinks::Hyperlink| {
        let mut link = link.clone();
        let prefix = link.attributes.iter().find_map(|(name, value)| {
            (value == "http://schemas.microsoft.com/office/spreadsheetml/2014/revision")
                .then(|| name.strip_prefix("xmlns:"))
                .flatten()
                .map(str::to_owned)
        });
        if let Some(prefix) = prefix {
            link.attributes.retain(|(name, _)| {
                name != &format!("{prefix}:uid") && name != &format!("xmlns:{prefix}")
            });
        }
        link.attributes.sort();
        link
    };
    without_revision(a) == without_revision(b)
}

fn resolved_rich_run(
    run: &crate::richtext::RichRun,
    style: &crate::style::CellStyle,
) -> crate::richtext::RichRun {
    crate::richtext::resolved_run(run, style)
}

fn equivalent_rich_maps(
    expected: &Workbook,
    a: &crate::model::Sheet,
    actual: &Workbook,
    b: &crate::model::Sheet,
) -> bool {
    if a.rich.len() != b.rich.len() {
        return false;
    }
    a.rich.iter().all(|(&(r, c), runs_a)| {
        let Some(runs_b) = b.rich.get(&(r, c)) else {
            return false;
        };
        if runs_a.len() != runs_b.len() {
            return false;
        }
        let style_a = expected.styles.get(a.style_of(r, c));
        let style_b = actual.styles.get(b.style_of(r, c));
        runs_a
            .iter()
            .zip(runs_b)
            .all(|(ra, rb)| resolved_rich_run(ra, style_a) == resolved_rich_run(rb, style_b))
    })
}

fn normalize_number_format(fmt: &str) -> String {
    let mut out = String::with_capacity(fmt.len());
    let mut chars = fmt.chars().peekable();
    let mut in_quotes = false;
    while let Some(ch) = chars.next() {
        if ch == '"' {
            in_quotes = !in_quotes;
            out.push(ch);
        } else if !in_quotes && ch == '\\' {
            if let Some(&next) = chars.peek() {
                // WPS escapes literal punctuation like `-` as `\-` when roundtripping BIFF8.
                if matches!(next, '-' | '+' | ' ' | '(' | ')' | '/' | ':' | '$') {
                    out.push(chars.next().unwrap());
                    continue;
                }
            }
            out.push(ch);
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn equivalent_dxf(a: &crate::cf::Dxf, b: &crate::cf::Dxf) -> bool {
    if a == b {
        return true;
    }
    let mut na = a.clone();
    let mut nb = b.clone();
    na.num_fmt = na.num_fmt.as_deref().map(normalize_number_format);
    nb.num_fmt = nb.num_fmt.as_deref().map(normalize_number_format);
    na == nb
}

fn cf_kind_without_dxf(kind: &crate::cf::CfKind) -> crate::cf::CfKind {
    use crate::cf::CfKind;
    let mut out = kind.clone();
    // Normalize the raw workbook-wide <dxfs> table index to 0; the actual resolved
    // Dxf style is compared directly by value so benign <dxfs> deduplication/reordering
    // across `.xlsx -> .xls -> .xlsx` roundtrips does not cause false mismatches.
    match &mut out {
        CfKind::CellIs { dxf, .. }
        | CfKind::Text { dxf, .. }
        | CfKind::TextMatch { dxf, .. }
        | CfKind::TimePeriod { dxf, .. }
        | CfKind::Blanks { dxf, .. }
        | CfKind::Errors { dxf, .. }
        | CfKind::Dup { dxf, .. }
        | CfKind::Top { dxf, .. }
        | CfKind::Avg { dxf, .. }
        | CfKind::Expr { dxf, .. } => *dxf = 0,
        CfKind::Scale { .. } | CfKind::Bar { .. } | CfKind::IconSet { .. } => {}
    }
    out
}

fn equivalent_cf_sheets(a: &crate::cf::CfSheet, b: &crate::cf::CfSheet) -> bool {
    if a.blocks.len() != b.blocks.len() {
        return false;
    }
    a.blocks.iter().zip(&b.blocks).all(|(ba, bb)| {
        ba.ranges == bb.ranges
            && ba.rules.len() == bb.rules.len()
            && ba.rules.iter().zip(&bb.rules).all(|(ra, rb)| {
                if ra.stop != rb.stop
                    || ra.priority != rb.priority
                    || cf_kind_without_dxf(&ra.kind) != cf_kind_without_dxf(&rb.kind)
                {
                    return false;
                }
                match (ra.kind.dxf_id(), rb.kind.dxf_id()) {
                    (Some(ia), Some(ib)) => match (a.dxfs.get(ia), b.dxfs.get(ib)) {
                        (Some(da), Some(db)) => equivalent_dxf(da, db),
                        (None, None) => true,
                        _ => false,
                    },
                    (None, None) => true,
                    _ => false,
                }
            })
    })
}

fn equivalent_style(a: &crate::style::CellStyle, b: &crate::style::CellStyle) -> bool {
    if a == b {
        return true;
    }
    let mut na = a.clone();
    let mut nb = b.clone();
    na.format = normalize_number_format(&a.format);
    nb.format = normalize_number_format(&b.format);
    na == nb
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DvMetaKey {
    kind: crate::dv::DvKind,
    op: crate::dv::DvOp,
    allow_blank: bool,
    show_dropdown: bool,
    multi_select: bool,
    pill_style: bool,
    option_colors: Vec<(String, [u8; 3])>,
    cascade_clear: bool,
    error_style: crate::dv::DvStyle,
    show_error: bool,
    show_prompt: bool,
    error_title: String,
    error_msg: String,
    prompt_title: String,
    prompt_msg: String,
}

#[derive(Clone, Debug)]
struct NormalizedDvGroup {
    meta: DvMetaKey,
    f1: String,
    f2: String,
    shift_invariant: bool,
    anchor: (u32, u32),
    ranges: Vec<(u32, u32, u32, u32)>,
}

fn normalize_dv_range(rect: (u32, u32, u32, u32), biff8: bool) -> (u32, u32, u32, u32) {
    if !biff8 {
        return rect;
    }
    let (r1, c1, r2, c2) = rect;
    let c2_clamped = if c1 <= 255 && c2 == 16_383 { 255 } else { c2 };
    let r2_clamped = if r1 <= 65535 && r2 == 1_048_575 {
        65535
    } else {
        r2
    };
    if r1 <= 65535 && r2_clamped <= 65535 && c1 <= 255 && c2_clamped <= 255 {
        (r1, c1, r2_clamped, c2_clamped)
    } else {
        rect
    }
}

fn canonicalize_rects(rects: &[(u32, u32, u32, u32)]) -> Vec<(u32, u32, u32, u32)> {
    let mut v: Vec<(u32, u32, u32, u32)> = rects.to_vec();
    v.sort_unstable_by_key(|&(r1, c1, r2, c2)| (c1, c2, r1, r2));
    let mut vert: Vec<(u32, u32, u32, u32)> = Vec::with_capacity(v.len());
    for (r1, c1, r2, c2) in v {
        if let Some(last) = vert.last_mut()
            && last.1 == c1
            && last.3 == c2
            && r1 <= last.2.saturating_add(1)
        {
            last.2 = last.2.max(r2);
        } else {
            vert.push((r1, c1, r2, c2));
        }
    }
    vert.sort_unstable_by_key(|&(r1, c1, r2, c2)| (r1, r2, c1, c2));
    let mut out: Vec<(u32, u32, u32, u32)> = Vec::with_capacity(vert.len());
    for (r1, c1, r2, c2) in vert {
        if let Some(last) = out.last_mut()
            && last.0 == r1
            && last.2 == r2
            && c1 <= last.3.saturating_add(1)
        {
            last.3 = last.3.max(c2);
        } else {
            out.push((r1, c1, r2, c2));
        }
    }
    out
}

fn strip_col_intervals(
    rects: &[(u32, u32, u32, u32)],
    y0: u64,
    y1: u64,
    buf: &mut Vec<(u32, u32)>,
) {
    buf.clear();
    for &(r1, c1, r2, c2) in rects {
        if u64::from(r1) <= y0 && u64::from(r2) + 1 >= y1 {
            buf.push((c1, c2));
        }
    }
    buf.sort_unstable();
    let mut write = 0usize;
    for i in 0..buf.len() {
        let (c1, c2) = buf[i];
        if write > 0 && c1 <= buf[write - 1].1.saturating_add(1) {
            buf[write - 1].1 = buf[write - 1].1.max(c2);
        } else {
            buf[write] = (c1, c2);
            write += 1;
        }
    }
    buf.truncate(write);
}

fn equivalent_rect_sets(a: &[(u32, u32, u32, u32)], b: &[(u32, u32, u32, u32)]) -> bool {
    let ca = canonicalize_rects(a);
    let cb = canonicalize_rects(b);
    if ca == cb {
        return true;
    }
    let mut ys: Vec<u64> = Vec::with_capacity((ca.len() + cb.len()) * 2);
    for &(r1, _, r2, _) in ca.iter().chain(&cb) {
        ys.push(u64::from(r1));
        ys.push(u64::from(r2) + 1);
    }
    ys.sort_unstable();
    ys.dedup();
    let mut cols_a = Vec::new();
    let mut cols_b = Vec::new();
    for win in ys.windows(2) {
        let (y0, y1) = (win[0], win[1]);
        strip_col_intervals(&ca, y0, y1, &mut cols_a);
        strip_col_intervals(&cb, y0, y1, &mut cols_b);
        if cols_a != cols_b {
            return false;
        }
    }
    true
}

fn formulas_shift_equivalent(
    a_anchor: (u32, u32),
    a_f1: &str,
    a_f2: &str,
    b_anchor: (u32, u32),
    b_f1: &str,
    b_f2: &str,
) -> bool {
    if a_anchor == b_anchor {
        return a_f1 == b_f1 && a_f2 == b_f2;
    }
    if b_anchor.0 >= a_anchor.0 && b_anchor.1 >= a_anchor.1 {
        let (dr, dc) = (b_anchor.0 - a_anchor.0, b_anchor.1 - a_anchor.1);
        return crate::cf::shift_formula(a_f1, dr, dc) == b_f1
            && crate::cf::shift_formula(a_f2, dr, dc) == b_f2;
    }
    if a_anchor.0 >= b_anchor.0 && a_anchor.1 >= b_anchor.1 {
        let (dr, dc) = (a_anchor.0 - b_anchor.0, a_anchor.1 - b_anchor.1);
        return crate::cf::shift_formula(b_f1, dr, dc) == a_f1
            && crate::cf::shift_formula(b_f2, dr, dc) == a_f2;
    }
    false
}

fn normalized_dv_groups(
    rules: &[crate::dv::DataValidation],
    biff8: bool,
) -> Option<Vec<NormalizedDvGroup>> {
    let mut items: Vec<(DvMetaKey, String, String, bool, (u32, u32), Vec<(u32, u32, u32, u32)>)> =
        Vec::with_capacity(rules.len());
    for rule in rules {
        let first_range = *rule.ranges.first()?;
        let anchor = (first_range.0, first_range.1);
        let inline_lit = (rule.kind == crate::dv::DvKind::List)
            .then(|| crate::dv::inline_list_literal(&rule.f1))
            .flatten();
        let f1 = if let Some(lit) = &inline_lit {
            crate::dv::quoted_inline_list(&lit.replace('，', ","))
        } else {
            rule.f1.trim().trim_start_matches('=').trim().to_string()
        };
        let f2 = rule.f2.trim().trim_start_matches('=').trim().to_string();
        let shift_invariant = inline_lit.is_some()
            || (crate::cf::shift_formula(&f1, 1, 1) == f1
                && crate::cf::shift_formula(&f2, 1, 1) == f2);
        let meta = DvMetaKey {
            kind: rule.kind,
            op: rule.op,
            allow_blank: rule.allow_blank,
            show_dropdown: rule.show_dropdown,
            multi_select: rule.multi_select,
            pill_style: rule.pill_style,
            option_colors: rule.option_colors.clone(),
            cascade_clear: rule.cascade_clear,
            error_style: rule.error_style,
            show_error: rule.show_error,
            show_prompt: rule.show_prompt,
            error_title: rule.error_title.clone(),
            error_msg: rule.error_msg.clone(),
            prompt_title: rule.prompt_title.clone(),
            prompt_msg: rule.prompt_msg.clone(),
        };
        let ranges: Vec<_> = rule
            .ranges
            .iter()
            .copied()
            .map(|rect| normalize_dv_range(rect, biff8))
            .collect();
        if shift_invariant || ranges.len() == 1 {
            items.push((meta, f1, f2, shift_invariant, anchor, ranges));
        } else {
            // Each disjoint area restarts the formula at its own top-left cell.
            // Only splitting a single area requires translating the formula.
            for rect in ranges {
                items.push((meta.clone(), f1.clone(), f2.clone(), false, (rect.0, rect.1), vec![rect]));
            }
        }
    }
    items.sort_by_key(|item| item.4);
    let mut groups: Vec<NormalizedDvGroup> = Vec::new();
    for (meta, f1, f2, shift_invariant, anchor, ranges) in items {
        if let Some(group) = groups.iter_mut().find(|g| {
            g.meta == meta
                && g.shift_invariant == shift_invariant
                && if shift_invariant {
                    g.f1 == f1 && g.f2 == f2
                } else {
                    formulas_shift_equivalent(g.anchor, &g.f1, &g.f2, anchor, &f1, &f2)
                }
        }) {
            group.ranges.extend(ranges);
        } else {
            groups.push(NormalizedDvGroup {
                meta,
                f1,
                f2,
                shift_invariant,
                anchor,
                ranges,
            });
        }
    }
    Some(groups)
}

fn equivalent_dv_lists(
    a: &[crate::dv::DataValidation],
    b: &[crate::dv::DataValidation],
    biff8: bool,
) -> bool {
    if a == b {
        return true;
    }
    // Native BIFF8 splitting preserves area order and formulas. Avoid comparing
    // every pair of relative anchors for a fragmented rule in that common case.
    let mut actual = b.iter().flat_map(|rule| rule.ranges.iter().map(move |&r| (rule, r)));
    if b.iter().all(|rule| !rule.ranges.is_empty())
        && a.iter().all(|left| {
            !left.ranges.is_empty() && left.ranges.iter().all(|&r| {
                actual.next().is_some_and(|(right, other)| {
                    left.same_rule(right)
                        && normalize_dv_range(r, biff8) == normalize_dv_range(other, biff8)
                })
            })
        })
        && actual.next().is_none()
    {
        return true;
    }
    let (Some(ga), Some(gb)) = (normalized_dv_groups(a, biff8), normalized_dv_groups(b, biff8))
    else {
        return false;
    };
    if ga.len() != gb.len() {
        return false;
    }
    let mut matched = vec![false; gb.len()];
    for left in &ga {
        let Some(pos) = gb.iter().enumerate().position(|(idx, right)| {
            !matched[idx]
                && left.meta == right.meta
                && left.shift_invariant == right.shift_invariant
                && if left.shift_invariant {
                    left.f1 == right.f1 && left.f2 == right.f2
                } else {
                    formulas_shift_equivalent(
                        left.anchor,
                        &left.f1,
                        &left.f2,
                        right.anchor,
                        &right.f1,
                        &right.f2,
                    )
                }
                && equivalent_rect_sets(&left.ranges, &right.ranges)
        }) else {
            return false;
        };
        matched[pos] = true;
    }
    true
}

/// Verify layout geometry that Office providers must preserve across native roundtrips:
/// - Outline summary direction (`outline_summary_below` / `outline_summary_right`),
/// - Representable row/column outline levels (`row_levels` / `col_levels`),
/// - Representable manual custom row heights and custom column widths, allowing
///   documented XLS/XLSX unit quantization tolerances:
///   - Row heights: `±2.0 px` (~1.5 pt) absorbs BIFF8 twip (1/20 pt), Excel 0.25 pt step,
///     and 96-DPI integer-pixel rounding; Excel max row height is 409.5 pt (546 px).
///   - Column widths: `±8.0 px` (~1.0 char) for BIFF8 (`.xls`, 1/256 char `COLINFO` +
///     5 px padding / 7-vs-8 px MDW conversion) and `±4.0 px` (~0.5 char) for XLSB/OOXML;
///     Excel max column width is 255 chars (2045 px).
fn verify_sheet_layout(a: &Sheet, b: &Sheet, biff8: bool) -> Result<()> {
    const ROW_HEIGHT_TOL_PX: f32 = 2.0;
    const MAX_EXCEL_ROW_H_PX: f32 = 546.0; // 409.5 pt * 96 / 72
    const MAX_EXCEL_COL_W_PX: f32 = 2045.0; // 255 chars * 8 + 5
    let col_width_tol_px: f32 = if biff8 { 8.0 } else { 4.0 };
    let max_row = if biff8 {
        u16::MAX as u32
    } else {
        crate::sync::MAX_ROWS - 1
    };
    let max_col = if biff8 {
        u8::MAX as u32
    } else {
        crate::sync::MAX_COLS - 1
    };

    anyhow::ensure!(
        a.outline_summary_below == b.outline_summary_below
            && a.outline_summary_right == b.outline_summary_right,
        "原生复开工作表分级汇总方向改变：{}",
        a.name
    );

    let levels_eq = |la: &crate::model::CellMetadata<u32, u8>,
                     lb: &crate::model::CellMetadata<u32, u8>,
                     max_idx: u32|
     -> bool {
        la.iter()
            .filter(|&(&idx, &lv)| idx <= max_idx && lv > 0)
            .all(|(&idx, &lv)| lb.get(&idx).copied().unwrap_or(0) == lv)
            && lb
                .iter()
                .filter(|&(&idx, &lv)| idx <= max_idx && lv > 0)
                .all(|(&idx, &lv)| la.get(&idx).copied().unwrap_or(0) == lv)
    };
    anyhow::ensure!(
        levels_eq(&a.row_levels, &b.row_levels, max_row),
        "原生复开工作表行分级改变：{}",
        a.name
    );
    anyhow::ensure!(
        levels_eq(&a.col_levels, &b.col_levels, max_col),
        "原生复开工作表列分级改变：{}",
        a.name
    );

    let row_hidden = |r: u32| a.hidden_rows.contains(&r) || a.hidden_rows_user.contains(&r);
    let row_auto = |r: u32| a.auto_row_heights.contains(&r) || b.auto_row_heights.contains(&r);
    let mut checked_rows = std::collections::BTreeSet::new();
    for (r, _) in a.rows.custom_pairs().into_iter().chain(b.rows.custom_pairs()) {
        if r > max_row || row_hidden(r) || row_auto(r) || !checked_rows.insert(r) {
            continue;
        }
        let exp_h = a.rows.size(r).clamp(0.0, MAX_EXCEL_ROW_H_PX);
        let act_h = b.rows.size(r).clamp(0.0, MAX_EXCEL_ROW_H_PX);
        anyhow::ensure!(
            (exp_h - act_h).abs() <= ROW_HEIGHT_TOL_PX,
            "原生复开工作表行高改变：{} R{}（期望 {:.1}px，实际 {:.1}px，容差 {:.1}px）",
            a.name,
            r + 1,
            exp_h,
            act_h,
            ROW_HEIGHT_TOL_PX
        );
    }

    let mut checked_cols = std::collections::BTreeSet::new();
    for (c, _) in a.cols.custom_pairs().into_iter().chain(b.cols.custom_pairs()) {
        if c > max_col || a.hidden_cols.contains(&c) || !checked_cols.insert(c) {
            continue;
        }
        let exp_w = a.cols.size(c).clamp(0.0, MAX_EXCEL_COL_W_PX);
        let act_w = b.cols.size(c).clamp(0.0, MAX_EXCEL_COL_W_PX);
        anyhow::ensure!(
            (exp_w - act_w).abs() <= col_width_tol_px,
            "原生复开工作表列宽改变：{} C{}（期望 {:.1}px，实际 {:.1}px，容差 {:.1}px）",
            a.name,
            c + 1,
            exp_w,
            act_w,
            col_width_tol_px
        );
    }
    Ok(())
}

fn verify_cells(expected: &Workbook, actual: &Workbook, biff8: bool) -> Result<()> {
    anyhow::ensure!(
        expected.sheets.len() == actual.sheets.len()
            && expected.protection == actual.protection
            && expected.date_system == actual.date_system,
        "原生复开工作表数不一致"
    );
    for (a, b) in expected.sheets.iter().zip(&actual.sheets) {
        anyhow::ensure!(
            a.name == b.name
                && a.hidden == b.hidden
                && a.very_hidden == b.very_hidden
                && a.freeze == b.freeze,
            "原生复开工作表或冻结状态改变：{}",
            a.name
        );
        anyhow::ensure!(
            a.hidden_rows.iter().eq(b.hidden_rows.iter())
                && a.hidden_cols.iter().eq(b.hidden_cols.iter())
                && a.hidden_rows_user.iter().eq(b.hidden_rows_user.iter()),
            "原生复开隐藏行列改变：{}",
            a.name
        );
        verify_sheet_layout(a, b, biff8)?;
        anyhow::ensure!(
            a.iter().count() == b.iter().count(),
            "原生复开单元格数量改变：{}",
            a.name
        );
        for (pos, av) in a.iter() {
            let other = b.get(pos.row, pos.col);
            anyhow::ensure!(
                other.is_some_and(|v| av.same_input(&v)),
                "原生复开单元格内容或公式改变：{} R{}C{}",
                a.name,
                pos.row + 1,
                pos.col + 1
            );
        }
        anyhow::ensure!(a.notes == b.notes, "原生复开工作表批注属性改变：{}", a.name);
        anyhow::ensure!(
            a.charts.len() == b.charts.len(),
            "原生复开工作表图表数量改变：{}",
            a.name
        );
        anyhow::ensure!(
            equivalent_dv_lists(&a.dv, &b.dv, biff8),
            "原生复开工作表数据验证属性改变：{}",
            a.name
        );
        anyhow::ensure!(
            a.hyperlinks.len() == b.hyperlinks.len()
                && a.hyperlinks.iter().all(|(key, link)| b
                    .hyperlinks
                    .get(key)
                    .is_some_and(|other| equivalent_link(link, other))),
            "原生复开工作表超链接属性改变：{}",
            a.name
        );
        anyhow::ensure!(a.filter == b.filter, "原生复开工作表筛选属性改变：{}", a.name);
        anyhow::ensure!(
            equivalent_cf_sheets(&a.cf, &b.cf),
            "原生复开工作表条件格式属性改变：{}",
            a.name
        );
        anyhow::ensure!(a.merges == b.merges, "原生复开工作表合并区域改变：{}", a.name);
        anyhow::ensure!(
            a.protection == b.protection,
            "原生复开工作表保护属性改变：{}",
            a.name
        );
        anyhow::ensure!(
            equivalent_rich_maps(expected, a, actual, b),
            "原生复开工作表富文本属性改变：{}",
            a.name
        );
        for (pos, _, style) in a.iter_with_styles() {
            let Some(id) = style else { continue };
            let old = expected.styles.get(id);
            let new = actual.styles.get(b.style_of(pos.row, pos.col));
            anyhow::ensure!(
                equivalent_style(old, new),
                "原生复开格式改变：{} R{}C{}",
                a.name,
                pos.row + 1,
                pos.col + 1
            );
        }
    }
    Ok(())
}

fn vba_bindings(path: &Path) -> Result<std::collections::BTreeMap<String, Option<String>>> {
    let mut zip = zip::ZipArchive::new(std::fs::File::open(path)?)?;
    let parts: Vec<String> = zip
        .file_names()
        .flatten()
        .filter(|n| {
            n.as_ref() == "xl/workbook.xml"
                || (n.starts_with("xl/worksheets/")
                    && !n["xl/worksheets/".len()..].contains('/')
                    && n.ends_with(".xml"))
        })
        .map(|n| n.into_owned())
        .collect();
    let mut bindings = std::collections::BTreeMap::new();
    for part in parts {
        // The code name lives in the early worksheet properties, before sheetData.
        let mut xml = quick_xml::Reader::from_reader(std::io::BufReader::new(zip.by_name(&part)?));
        let mut buf = Vec::new();
        let value = loop {
            match xml.read_event_into(&mut buf)? {
                quick_xml::events::Event::Start(e) | quick_xml::events::Event::Empty(e) => {
                    match e.local_name().as_ref() {
                        "workbookPr" | "sheetPr" => {
                            break e
                                .try_get_attribute("codeName")?
                                .map(|a| {
                                    a.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                                        .map(|v| v.into_owned())
                                })
                                .transpose()?;
                        }
                        "sheetData" | "sheets" => break None,
                        _ => {}
                    }
                }
                quick_xml::events::Event::Eof => break None,
                _ => {}
            }
            buf.clear();
        };
        bindings.insert(part, value);
    }
    Ok(bindings)
}

fn verify_biff_output_cipher(
    password: &str,
    source: Option<crate::crypto::biff::PasswordMode>,
    actual_cipher: Option<crate::crypto::biff::PasswordMode>,
) -> Result<()> {
    if password.is_empty() {
        anyhow::ensure!(
            actual_cipher.is_none(),
            "原生软件未能取消原文件的打开密码，请保留原件并另存为未加密的 XLSX"
        );
        Ok(())
    } else {
        crate::crypto::biff::verify_native_cipher(source, actual_cipher)
    }
}

pub(super) fn stage(path: &Path, wb: &Workbook) -> Result<SaveReceipt> {
    let format = office::format(path).context("不支持的原生格式")?;
    office::check_model(wb)?;
    let directory = Arc::new(private_workbook_dir()?);
    let attachments = wb
        .office_source
        .as_ref()
        .and_then(|s| s.attachments.clone());
    if let Some(original) = &attachments {
        anyhow::ensure!(
            original.same_format(format),
            "此副本含原格式私有部件，请选择原文件格式"
        );
    }
    if attachments.is_some() {
        let source = wb
            .office_source
            .as_ref()
            .context("缺少原格式工作簿的来源")?;
        let norm_path = source.normalized_path().context("缺少原格式工作簿的来源")?;
        let (baseline, diag) = load_rust_unretained(norm_path)?;
        anyhow::ensure!(!diag.has_fatal(), "无法验证原工作簿保护");
        if let Some(protection) = &baseline.protection {
            anyhow::ensure!(
                wb.protection.as_ref() == Some(protection),
                "不能在附属部件写回时移除或更改工作簿保护"
            );
            if protection.lock_structure {
                anyhow::ensure!(
                    baseline
                        .sheets
                        .iter()
                        .map(|s| (&s.name, s.visibility()))
                        .eq(wb.sheets.iter().map(|s| (&s.name, s.visibility()))),
                    "工作簿结构受保护"
                );
            }
        }
        for before in baseline
            .sheets
            .iter()
            .filter(|s| s.protection.as_ref().is_some_and(|p| p.sheet))
        {
            let after = wb
                .sheets
                .iter()
                .find(|s| s.name == before.name)
                .context("不能删除或重命名受保护的工作表")?;
            anyhow::ensure!(
                biff8::same_sheet_metadata(before, after)
                    && before.len() == after.len()
                    && before
                        .iter()
                        .all(|(p, c)| after.get(p.row, p.col).is_some_and(|v| v.same_input(&c))),
                "工作表「{}」受保护",
                before.name
            );
        }
    }
    let normalized = directory.path().join(if wb.has_vba {
        "edited.xlsm"
    } else {
        "edited.xlsx"
    });
    let output = directory
        .path()
        .join("output")
        .with_extension(path.extension().unwrap_or_default());
    let echo = directory.path().join(if wb.has_vba {
        "reopened.xlsm"
    } else {
        "reopened.xlsx"
    });
    let mut copy = wb.clone();
    if let Some(source) = &wb.office_source {
        copy.path = source.normalized_path().map(Path::to_path_buf);
        if source.delegated_full_rewrite {
            copy.names_dirty = true;
            copy.protection_dirty = true;
            copy.file_sharing_dirty = true;
            for sheet in &mut copy.sheets {
                sheet.saved_cells = None;
                sheet.source_cells = None;
                rewrite_shared_sheet(sheet);
            }
        }
    } else if let Some(base) = wb
        .path
        .as_deref()
        .filter(|p| p.exists() && crate::crypto::has_magic(p, b"PK"))
    {
        office::inspect(base)?;
    }
    copy.office_source = None;
    if copy.source_encryption.is_some() && wb.office_source.is_none() {
        anyhow::bail!("请先另存已验证的 XLSX 副本再转换此加密底稿");
    }
    copy.encryption = None;
    copy.source_encryption = None;
    copy.xlsb_source = None;
    copy.xlsb_baseline = None;
    copy.biff8_source = None;
    let mut copy = Cow::Owned(copy);
    let write = save_plain_base(&normalized, &mut copy, None)?;
    if format == 56 {
        biff_office_strings::restore(&normalized, wb)?;
    }
    // The next save must use the final normalized worksheet and style table as its baseline.
    let mut receipt = package_receipt(&normalized, &copy, write)?;
    office::inspect_project(&normalized, wb.has_vba)?;
    if wb.has_vba {
        let before = wb
            .office_source
            .as_ref()
            .and_then(|s| s.normalized_path())
            .context("缺少 VBA 工作簿的来源")?;
        anyhow::ensure!(
            vba_bindings(before)? == vba_bindings(&normalized)?,
            "VBA 工程所绑定的工作簿或工作表 CodeName 发生变化"
        );
    }
    let (expected, diag) = load_rust_unretained(&normalized)?;
    anyhow::ensure!(!diag.has_fatal(), "暂存模型含读取错误");
    let password = wb
        .encryption
        .as_ref()
        .map(|e| e.password.as_str())
        .unwrap_or_default();
    let wps_origin = wb
        .office_source
        .as_ref()
        .is_some_and(|s| s.wps_origin);
    office::convert(
        &normalized,
        &output,
        Some(&echo),
        format,
        format,
        if format == 50 { "" } else { password },
        wb.calc_manual,
        wb.has_vba,
        wps_origin,
        None,
    )?;
    // WPS keeps the native workbook's open password on this verification copy
    // even when SaveAs explicitly requests an empty password.
    if crate::crypto::is_encrypted(&echo) {
        let plain = crate::crypto::decrypt(&echo, password).context("解密原生复开验证副本失败")?;
        std::fs::write(&echo, plain)?;
    }
    let (actual, diag) = load_rust_unretained(&echo)?;
    anyhow::ensure!(!diag.has_fatal(), "原生复开模型无法完整读取");
    verify_cells(&expected, &actual, format == 56)?;
    let biff_password = matches!(format, 56 | 65521 | 65522);
    let actual_cipher = if biff_password {
        crate::crypto::biff::password_mode(&output)?
    } else {
        None
    };
    if biff_password {
        let source = wb.office_source.as_ref().and_then(|s| s.password_mode);
        verify_biff_output_cipher(password, source, actual_cipher)?;
        if password.is_empty() {
            anyhow::ensure!(
                !crate::crypto::needs_password(&output),
                "原生软件未能取消原文件的打开密码，请保留原件并另存为未加密的 XLSX"
            );
        }
    }
    if let Some(original) = &attachments {
        original.restore(&output)?;
    }
    let native_properties = wb.office_source.as_ref().and_then(|s| s.native_properties.clone())
        .filter(|p| p.same_format(format));
    if let Some(properties) = &native_properties {
        properties.restore_properties_to_provider(&output)?;
    }
    if format == 56 {
        biff_text_io::finish_provider_output(&output, wb)?;
    }
    if format == 50
        && let Some(key) = &wb.encryption
    {
        // The XLSB attachment graph lives inside the OPC package. Encrypt only
        // after restoring its relationships, declarations, project and payloads.
        let plain = std::fs::read(&output)?;
        crate::crypto::encrypt(&output, &plain, key)?;
        anyhow::ensure!(
            crate::crypto::decrypt(&output, &key.password)? == plain,
            "加密后的 XLSB 包与已核验的原格式内容不一致"
        );
    } else if !password.is_empty() {
        anyhow::ensure!(
            actual_cipher.is_some(),
            "原生工作簿未以可验证的打开密码加密"
        );
        // Verify the assembled native document, including the actual FILEPASS /
        // Workbook stream written into the original compound container.
        crate::crypto::verify_password(&output, password)?;
    }
    let output_bytes = std::fs::read(&output)?;
    let output_digest: [u8; 32] = {
        use sha2::{Digest, Sha256};
        Sha256::digest(&output_bytes).into()
    };
    std::fs::write(path, &output_bytes)?;
    receipt.office_source = Some(Arc::new(Source {
        original_digest: output_digest,
        native_properties,
        attachments,
        simple_biff_source: false,
        wps_origin,
        password_mode: actual_cipher,
        delegated_full_rewrite: false,
        normalized,
        has_normalized: true,
        _directory: Some(directory),
    }));
    std::fs::remove_file(output)?;
    std::fs::remove_file(echo)?;
    receipt.source_encryption = wb.encryption.clone();
    Ok(receipt)
}

pub(super) fn simple_biff_receipt(
    staged: &Path,
    target_path: &Path,
    wb: &Workbook,
) -> Result<SaveReceipt> {
    let mut receipt = SaveReceipt {
        source_encryption: wb.encryption.clone(),
        cleared_audit: true,
        ..Default::default()
    };
    if let Some(source) = &wb.office_source {
        if let Some(properties) = &source.native_properties {
            anyhow::ensure!(crate::xls_write::lossy_features(wb).is_empty()
                && wb.names.is_empty() && wb.links.is_empty() && wb.sources.is_empty() && wb.external_pivots.is_empty(),
                "无法将当前内容无损写回含 OLE 文档属性的工作簿");
            properties.restore(staged)?;
        }
        // Lazy native simple-BIFF receipt: no throwaway `edited.xlsx` OOXML write needed!
        // If a later edit adds rich objects (notes/CF/DV/charts), `office::stage` builds
        // `edited.xlsx` directly from the in-memory `Workbook`.
        receipt.office_source = Some(Arc::new(Source {
            original_digest: binary::native::digest(staged)?,
            native_properties: source.native_properties.clone(),
            normalized: target_path.to_path_buf(),
            has_normalized: false,
            attachments: None,
            simple_biff_source: true,
            wps_origin: source.wps_origin,
            password_mode: crate::crypto::biff::password_mode(staged)?,
            delegated_full_rewrite: false,
            _directory: None,
        }));
        receipt.source_encryption = wb.encryption.clone();
        receipt.cleared_audit = true;
    }
    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{richtext::RichRun, style::CellStyle};

    #[test]
    fn equivalent_rich_maps_matches_inherited_run0_and_rejects_real_diffs() {
        let mut expected = Workbook::new_blank();
        let mut actual = Workbook::new_blank();
        let mut base = CellStyle::default();
        base.bold = true;
        base.size = 11.0;
        base.font = "宋体".into();
        base.color = [0x11, 0x22, 0x33];
        let sid_a = expected.styles.intern(base.clone());
        let sid_b = actual.styles.intern(base.clone());
        expected.sheet_mut(0).set_style(0, 0, sid_a);
        actual.sheet_mut(0).set_style(0, 0, sid_b);

        // Expected run 0 omits <rPr> (inherits base font), actual materializes it.
        expected.sheet_mut(0).rich.insert(
            (0, 0),
            vec![
                RichRun::plain("合并"),
                RichRun {
                    color: Some([0xFF, 0x00, 0x00]),
                    ..RichRun::plain("标题")
                },
            ],
        );
        actual.sheet_mut(0).rich.insert(
            (0, 0),
            vec![
                RichRun {
                    bold: true,
                    size: Some(11.0),
                    font: Some("宋体".into()),
                    color: Some([0x11, 0x22, 0x33]),
                    ..RichRun::plain("合并")
                },
                RichRun {
                    color: Some([0xFF, 0x00, 0x00]),
                    size: Some(11.0),
                    font: Some("宋体".into()),
                    ..RichRun::plain("标题")
                },
            ],
        );
        assert!(equivalent_rich_maps(
            &expected,
            expected.sheet(0),
            &actual,
            actual.sheet(0),
        ));

        // Actual color change must fail.
        actual.sheet_mut(0).rich.get_mut(&(0, 0)).unwrap()[0].color = Some([0x00, 0xFF, 0x00]);
        assert!(!equivalent_rich_maps(
            &expected,
            expected.sheet(0),
            &actual,
            actual.sheet(0),
        ));
    }

    #[test]
    fn equivalent_style_normalizes_wps_escaped_number_format_punctuation() {
        let mut a = CellStyle::default();
        let mut b = CellStyle::default();
        a.format = r#"yyyy"年"m"月"d"日";-;-;@"#.into();
        b.format = r#"yyyy"年"m"月"d"日";\-;\-;@"#.into();
        assert!(equivalent_style(&a, &b));

        // Real format changes must not match.
        b.format = r#"yyyy"年"m"月"d"日";0.00;\-;@"#.into();
        assert!(!equivalent_style(&a, &b));

        // Escapes inside quoted literals are preserved verbatim.
        a.format = r#""a-b"0"#.into();
        b.format = r#""a\-b"0"#.into();
        assert!(!equivalent_style(&a, &b));

        // Non-punctuation escapes like \0 vs 0 must not match.
        a.format = "0".into();
        b.format = r"\0".into();
        assert!(!equivalent_style(&a, &b));
    }

    #[test]
    fn equivalent_cf_sheets_resolves_reordered_dxfs_and_rejects_style_changes() {
        use crate::cf::{CfBlock, CfKind, CfOp, CfRule, CfSheet, Dxf};
        let red = Dxf {
            fill: Some([0xFF, 0xCC, 0xCC]),
            bold: true,
            ..Default::default()
        };
        let green = Dxf {
            fill: Some([0xCC, 0xFF, 0xCC]),
            ..Default::default()
        };
        let a = CfSheet {
            blocks: vec![CfBlock {
                ranges: vec![(0, 0, 10, 0)],
                rules: vec![CfRule {
                    kind: CfKind::CellIs {
                        op: CfOp::Greater,
                        a: "100".into(),
                        b: String::new(),
                        dxf: 1,
                    },
                    stop: false,
                    priority: 1,
                }],
                pivot: false,
            }],
            dxfs: vec![green.clone(), red.clone()],
            ..Default::default()
        };
        let mut b = CfSheet {
            blocks: vec![CfBlock {
                ranges: vec![(0, 0, 10, 0)],
                rules: vec![CfRule {
                    kind: CfKind::CellIs {
                        op: CfOp::Greater,
                        a: "100".into(),
                        b: String::new(),
                        dxf: 0,
                    },
                    stop: false,
                    priority: 1,
                }],
                pivot: false,
            }],
            dxfs: vec![red.clone()],
            ..Default::default()
        };
        assert!(equivalent_cf_sheets(&a, &b));
        // Actual fill color change in resolved Dxf must fail!
        b.dxfs[0].fill = Some([0x00, 0x00, 0xFF]);
        assert!(!equivalent_cf_sheets(&a, &b));
    }

    #[test]
    fn equivalent_dv_lists_handles_biff8_clamping_coalescing_splitting_and_rejects_real_diffs() {
        use crate::dv::{DataValidation, DvKind};

        // 1. Whole-column & tail clamping on `.xls` (biff8 = true) + rule coalescing + list quoting.
        let expected = vec![
            DataValidation {
                ranges: vec![(11, 14, 11, 14)],
                kind: DvKind::List,
                f1: "普通常规,普通常规1".into(),
                ..Default::default()
            },
            DataValidation {
                ranges: vec![(12, 14, 1_048_575, 14)],
                kind: DvKind::List,
                f1: r#""普通常规,普通常规1""#.into(),
                ..Default::default()
            },
        ];
        let actual_coalesced = vec![DataValidation {
            ranges: vec![(11, 14, 65535, 14)],
            kind: DvKind::List,
            f1: r#""普通常规,普通常规1""#.into(),
            ..Default::default()
        }];
        assert!(equivalent_dv_lists(&expected, &actual_coalesced, true));
        // On non-BIFF8 (.xlsb), clamping 1_048_575 -> 65535 must fail.
        assert!(!equivalent_dv_lists(&expected, &actual_coalesced, false));

        // 2. Whole-row (`12:12`) and sheet-wide (`Ctrl+A`) clamping on `.xls`, while genuine
        //    mid-sheet truncation (70000 -> 65535 or 300 -> 255) must still fail even for BIFF8.
        let whole_row_expected = vec![DataValidation {
            ranges: vec![(11, 0, 11, 16_383), (0, 0, 1_048_575, 16_383)],
            kind: DvKind::List,
            f1: r#""甲,乙""#.into(),
            ..Default::default()
        }];
        let whole_row_actual = vec![DataValidation {
            ranges: vec![(11, 0, 11, 255), (0, 0, 65535, 255)],
            kind: DvKind::List,
            f1: r#""甲,乙""#.into(),
            ..Default::default()
        }];
        assert!(equivalent_dv_lists(&whole_row_expected, &whole_row_actual, true));
        assert!(!equivalent_dv_lists(&whole_row_expected, &whole_row_actual, false));

        let truncated_expected = vec![DataValidation {
            ranges: vec![(0, 14, 70_000, 14)],
            kind: DvKind::List,
            f1: r#""甲,乙""#.into(),
            ..Default::default()
        }];
        let truncated_actual = vec![DataValidation {
            ranges: vec![(0, 14, 65535, 14)],
            kind: DvKind::List,
            f1: r#""甲,乙""#.into(),
            ..Default::default()
        }];
        assert!(!equivalent_dv_lists(&truncated_expected, &truncated_actual, true));
        let col_trunc_expected = vec![DataValidation {
            ranges: vec![(0, 0, 0, 300)],
            kind: DvKind::List,
            f1: r#""甲,乙""#.into(),
            ..Default::default()
        }];
        let col_trunc_actual = vec![DataValidation {
            ranges: vec![(0, 0, 0, 255)],
            kind: DvKind::List,
            f1: r#""甲,乙""#.into(),
            ..Default::default()
        }];
        assert!(!equivalent_dv_lists(&col_trunc_expected, &col_trunc_actual, true));

        // 3. Separate areas restart the same A1 formula even across BIFF8 records.
        let rel_one = vec![DataValidation {
            ranges: vec![(4, 2, 6, 2), (10, 2, 12, 2)],
            kind: DvKind::Custom,
            f1: "MOD(B5,2)=0".into(),
            ..Default::default()
        }];
        let rel_split = vec![
            DataValidation {
                ranges: vec![(4, 2, 6, 2)],
                kind: DvKind::Custom,
                f1: "MOD(B5,2)=0".into(),
                ..Default::default()
            },
            DataValidation {
                ranges: vec![(10, 2, 12, 2)],
                kind: DvKind::Custom,
                f1: "MOD(B5,2)=0".into(),
                ..Default::default()
            },
        ];
        assert!(equivalent_dv_lists(&rel_one, &rel_split, true));
        // A shift is only valid when an originally continuous area is split.
        let mut rel_wrong = rel_split.clone();
        rel_wrong[1].f1 = "MOD(B11,2)=0".into();
        assert!(!equivalent_dv_lists(&rel_one, &rel_wrong, true));
        let mut continuous = rel_one.clone();
        continuous[0].ranges = vec![(4, 2, 12, 2)];
        rel_wrong[0].ranges[0].2 = 9;
        assert!(equivalent_dv_lists(&continuous, &rel_wrong, true));
        rel_wrong[1].f1 = "MOD(B5,2)=0".into();
        assert!(!equivalent_dv_lists(&continuous, &rel_wrong, true));

        // 4. L-shape horizontal vs vertical decomposition is equivalent; missing cell fails.
        let l_vert = vec![DataValidation {
            ranges: vec![(0, 0, 1, 0), (0, 1, 0, 1)],
            kind: DvKind::List,
            f1: r#""A,B""#.into(),
            ..Default::default()
        }];
        let l_horiz = vec![DataValidation {
            ranges: vec![(0, 0, 0, 1), (1, 0, 1, 0)],
            kind: DvKind::List,
            f1: r#""A,B""#.into(),
            ..Default::default()
        }];
        assert!(equivalent_dv_lists(&l_vert, &l_horiz, true));
        let mut l_missing = l_horiz;
        l_missing[0].ranges = vec![(0, 0, 0, 0), (1, 0, 1, 0)];
        assert!(!equivalent_dv_lists(&l_vert, &l_missing, true));
    }

    #[test]
    fn h5_verify_biff_output_cipher_allows_password_removal_and_fails_closed_on_residual_cipher() {
        use crate::crypto::biff::PasswordMode;

        // Removing open password (`password == ""`) on an encrypted `.xls`/`.et`/`.ett` succeeds
        // when the Office/WPS output is genuinely unencrypted (`actual_cipher == None`).
        for src in [
            None,
            Some(PasswordMode::Xor),
            Some(PasswordMode::Standard),
            Some(PasswordMode::CryptoApi(40)),
            Some(PasswordMode::CryptoApi(128)),
        ] {
            verify_biff_output_cipher("", src, None).unwrap_or_else(|e| {
                panic!("removing password from source={src:?} must succeed when actual_cipher=None: {e:#}")
            });
        }

        // Fail closed when `password == ""` yet Office/WPS unexpectedly preserved encryption.
        for residual in [
            PasswordMode::Xor,
            PasswordMode::Standard,
            PasswordMode::CryptoApi(128),
        ] {
            let err = verify_biff_output_cipher("", Some(PasswordMode::CryptoApi(128)), Some(residual))
                .expect_err("residual cipher on empty password must fail closed");
            assert!(err.to_string().contains("未能取消"), "{err:#}");
            let err2 = verify_biff_output_cipher("", None, Some(residual))
                .expect_err("unexpected cipher on empty password must fail closed");
            assert!(err2.to_string().contains("未能取消"), "{err2:#}");
        }

        // When a password IS requested, `verify_native_cipher` still prevents silent downgrade or stripping.
        verify_biff_output_cipher(
            "secret",
            Some(PasswordMode::CryptoApi(128)),
            Some(PasswordMode::CryptoApi(128)),
        )
        .unwrap();
        assert!(
            verify_biff_output_cipher("secret", Some(PasswordMode::CryptoApi(128)), None).is_err(),
            "stripping cipher when password is non-empty must fail"
        );
        assert!(
            verify_biff_output_cipher(
                "secret",
                Some(PasswordMode::CryptoApi(128)),
                Some(PasswordMode::CryptoApi(40)),
            )
            .is_err(),
            "downgrading cipher strength when password is non-empty must fail"
        );
    }

    #[test]
    fn m5p3d2_185_verify_cells_accepts_quantized_layout_within_tolerance() {
        let mut expected = Workbook::new_blank();
        {
            let sh = expected.sheet_mut(0);
            sh.cols.set(0, 140.0);
            sh.cols.set(2, 96.0);
            sh.rows.set(1, 36.0);
            sh.rows.set(4, 50.0);
            sh.row_levels.insert(1, 1);
            sh.row_levels.insert(2, 2);
            sh.col_levels.insert(1, 1);
            sh.outline_summary_below = false;
            sh.outline_summary_right = false;
            // Beyond BIFF8 grid bounds (255 cols / 65535 rows): ignored for BIFF8, enforced for non-BIFF8.
            sh.cols.set(300, 160.0);
            sh.col_levels.insert(300, 1);
        }

        // 1. Non-BIFF8 (.xlsb): slight unit quantization within tolerance (col <= 4px, row <= 2px) passes.
        let mut actual_xlsb = expected.clone();
        actual_xlsb.sheet_mut(0).cols.set(0, 143.5);
        actual_xlsb.sheet_mut(0).cols.set(2, 93.0);
        actual_xlsb.sheet_mut(0).rows.set(1, 37.5);
        actual_xlsb.sheet_mut(0).rows.set(4, 48.5);
        verify_cells(&expected, &actual_xlsb, false)
            .expect("non-BIFF8 layout within quantization tolerance must pass");

        // 2. BIFF8 (.xls): larger COLINFO padding quantization (<= 8px) passes and out-of-range col 300 is ignored.
        let mut actual_biff = expected.clone();
        actual_biff.sheet_mut(0).cols.set(0, 146.0);
        actual_biff.sheet_mut(0).rows.set(1, 34.5);
        actual_biff.sheet_mut(0).cols.set(300, crate::layout::DEFAULT_COL_W);
        actual_biff.sheet_mut(0).col_levels.remove(&300);
        verify_cells(&expected, &actual_biff, true)
            .expect("BIFF8 layout within COLINFO/twip tolerance must pass");
        // Same dropped col 300 must FAIL for non-BIFF8!
        assert!(
            verify_cells(&expected, &actual_biff, false).is_err(),
            "non-BIFF8 must not ignore dropped col 300 width/outline"
        );
    }

    #[test]
    fn m5p3d2_185_verify_cells_rejects_mutated_col_width_row_height_outlines_and_summary_direction()
    {
        let mut expected = Workbook::new_blank();
        {
            let sh = expected.sheet_mut(0);
            sh.cols.set(0, 140.0);
            sh.rows.set(2, 38.0);
            sh.row_levels.insert(2, 2);
            sh.col_levels.insert(1, 1);
            sh.outline_summary_below = true;
            sh.outline_summary_right = true;
        }
        verify_cells(&expected, &expected, true).unwrap();
        verify_cells(&expected, &expected, false).unwrap();

        // 1. Mutated / dropped custom column width rejected in both modes.
        let mut bad_col = expected.clone();
        bad_col.sheet_mut(0).cols.set(0, 72.0);
        assert!(verify_cells(&expected, &bad_col, true).is_err());
        assert!(verify_cells(&expected, &bad_col, false).is_err());

        // 2. Spurious custom column width added on default column rejected.
        let mut extra_col = expected.clone();
        extra_col.sheet_mut(0).cols.set(3, 130.0);
        assert!(verify_cells(&expected, &extra_col, true).is_err());
        assert!(verify_cells(&expected, &extra_col, false).is_err());

        // 3. Mutated / dropped custom row height rejected in both modes.
        let mut bad_row = expected.clone();
        bad_row.sheet_mut(0).rows.set(2, 20.0);
        assert!(verify_cells(&expected, &bad_row, true).is_err());
        assert!(verify_cells(&expected, &bad_row, false).is_err());

        let mut drifted_row = expected.clone();
        drifted_row.sheet_mut(0).rows.set(2, 43.0);
        assert!(verify_cells(&expected, &drifted_row, true).is_err());

        // 4. Mutated / dropped / spurious row outline level rejected.
        let mut bad_rlv = expected.clone();
        bad_rlv.sheet_mut(0).row_levels.insert(2, 1);
        assert!(verify_cells(&expected, &bad_rlv, true).is_err());
        let mut drop_rlv = expected.clone();
        drop_rlv.sheet_mut(0).row_levels.remove(&2);
        assert!(verify_cells(&expected, &drop_rlv, false).is_err());
        let mut extra_rlv = expected.clone();
        extra_rlv.sheet_mut(0).row_levels.insert(5, 1);
        assert!(verify_cells(&expected, &extra_rlv, true).is_err());

        // 5. Mutated / dropped / spurious column outline level rejected.
        let mut bad_clv = expected.clone();
        bad_clv.sheet_mut(0).col_levels.insert(1, 3);
        assert!(verify_cells(&expected, &bad_clv, true).is_err());
        let mut drop_clv = expected.clone();
        drop_clv.sheet_mut(0).col_levels.remove(&1);
        assert!(verify_cells(&expected, &drop_clv, false).is_err());

        // 6. Mutated outline_summary_below or outline_summary_right rejected.
        let mut bad_below = expected.clone();
        bad_below.sheet_mut(0).outline_summary_below = false;
        assert!(verify_cells(&expected, &bad_below, true).is_err());
        assert!(verify_cells(&expected, &bad_below, false).is_err());

        let mut bad_right = expected.clone();
        bad_right.sheet_mut(0).outline_summary_right = false;
        assert!(verify_cells(&expected, &bad_right, true).is_err());
        assert!(verify_cells(&expected, &bad_right, false).is_err());
    }
}
