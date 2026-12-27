//! 编辑审计面板的「操作记录」视图：每步操作一行，可展开看留下的净变更；
//! 以及时间、工作表、操作类型筛选与按设备区分同名用户。
//!
//! 「净变更明细」视图仍由 `audit_ui::build_unified_audit_rows` 逐格列出。

use crate::audit_ui::{audit_commit_context, push_commit_rows, AuditCommitContext, PendingStep, UnifiedAuditRow};
use sheetcore::audit::{AuditAuthor, AuditColdArchive, AuditCommit, AuditLog};
use sheetcore::audit_ops::{self, StepMeta};
use sheetcore::structural::Structural;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum AuditTimeRange {
    #[default]
    All,
    Today,
    Week,
    Month,
}

impl AuditTimeRange {
    pub(crate) const ALL: [Self; 4] = [Self::All, Self::Today, Self::Week, Self::Month];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::All => crate::i18n::pick("全部时间", "All time"),
            Self::Today => crate::i18n::pick("今天", "Today"),
            Self::Week => crate::i18n::pick("近 7 天", "Last 7 days"),
            Self::Month => crate::i18n::pick("近 30 天", "Last 30 days"),
        }
    }

    /// 起始时刻（本地零点）；同一天内保持不变，可直接作缓存键。
    pub(crate) fn since(self, now_ms: u64) -> u64 {
        const DAY: u64 = 86_400_000;
        let days_back = match self {
            Self::All => return 0,
            Self::Today => 0,
            Self::Week => 6,
            Self::Month => 29,
        };
        // `format_local_ms` 形如 `2026-12-23 09:08:07`，取时分秒反推本地零点。
        let text = sheetcore::audit::format_local_ms(now_ms);
        let clock = text.rsplit(' ').next().unwrap_or("");
        let secs = clock.split(':').fold(0u64, |acc, p| acc * 60 + p.parse::<u64>().unwrap_or(0));
        let midnight = (now_ms / 1000).saturating_sub(secs) * 1000;
        midnight.saturating_sub(days_back * DAY)
    }
}

/// 面板筛选条件；用户与关键词仍沿用原有字段。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct AuditFilter {
    /// 显示逐格净变更，而非操作步骤
    pub net_detail: bool,
    pub range: AuditTimeRange,
    pub sheet: String,
    pub action: String,
    /// 当前展开的操作（同时只展开一条）
    pub expanded: Option<OpRef>,
}

/// 指向审计链中的一步操作，或旧版本记录里某人在某张表的一组净变更。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OpRef {
    pub seq: u64,
    pub part: OpPart,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OpPart {
    Step(usize),
    Group { author: u16, sheet: u16 },
}

/// 筛选用的操作类型：撤销、重做各归为一类。
pub(crate) fn action_group(kind: &str) -> &str {
    ["撤销", "重做"].into_iter().find(|p| kind.starts_with(p)).unwrap_or(kind)
}

/// 统计各取值的条数，按条数降序。
pub(crate) fn count_values<'a>(values: impl Iterator<Item = &'a str>) -> Vec<(String, usize)> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for v in values.filter(|v| !v.is_empty()) {
        *counts.entry(v).or_default() += 1;
    }
    let mut list: Vec<(String, usize)> = counts.into_iter().map(|(k, n)| (k.to_string(), n)).collect();
    list.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    list
}

/// 按签名公钥统一用户名称：同一设备改过名的归到最新名字，不同设备同名的附上设备名。
/// 没有公钥的记录（尚未签名或来自旧版本）按名字归属；名字对应多台设备时不猜测。
pub(crate) fn resolve_user_labels(rows: &mut [UnifiedAuditRow]) {
    struct Identity {
        names: Vec<String>,
        machine: String,
        fingerprint: String,
    }
    fn key(r: &UnifiedAuditRow) -> Option<&str> {
        r.author.as_ref().map(|a| a.pubkey_hex.as_str()).filter(|k| !k.is_empty())
    }
    // 行按时间由新到旧排列，首次出现的名字即最新名字。
    let mut ids: HashMap<String, Identity> = HashMap::new();
    for r in rows.iter() {
        let (Some(k), Some(a)) = (key(r), r.author.as_ref()) else { continue };
        let id = ids.entry(k.to_string()).or_insert_with(|| Identity {
            names: Vec::new(),
            machine: a.machine.clone(),
            fingerprint: a.fingerprint(),
        });
        if !id.names.contains(&r.user_name) {
            id.names.push(r.user_name.clone());
        }
    }
    if ids.is_empty() {
        return;
    }
    let mut same_latest: HashMap<&str, Vec<&Identity>> = HashMap::new();
    let mut owners: HashMap<&str, HashSet<&str>> = HashMap::new();
    for (k, id) in &ids {
        same_latest.entry(&id.names[0]).or_default().push(id);
        for n in &id.names {
            owners.entry(n).or_default().insert(k);
        }
    }
    let labels: HashMap<&str, (String, Option<Arc<str>>)> = ids
        .iter()
        .map(|(k, id)| {
            let name = &id.names[0];
            let peers = &same_latest[name.as_str()];
            let label = if peers.len() == 1 {
                name.clone()
            } else if !id.machine.is_empty()
                && peers.iter().filter(|p| p.machine == id.machine).count() == 1
            {
                format!("{name} ({})", id.machine)
            } else {
                format!("{name} ({})", id.fingerprint)
            };
            let aka = (id.names.len() > 1)
                .then(|| crate::i18n::format_ui!("曾用名：{}", "Previous names · {}", id.names[1..].join("、")).into());
            (k.as_str(), (label, aka))
        })
        .collect();
    for r in rows.iter_mut() {
        let owner = match key(r) {
            Some(k) => labels.get(k),
            None => match owners.get(r.user_name.as_str()) {
                Some(o) if o.len() == 1 => o.iter().next().and_then(|k| labels.get(k)),
                Some(_) => {
                    r.user_name.push_str(crate::i18n::pick(" (设备未知)", " (unknown device)"));
                    continue;
                }
                None => None,
            },
        };
        if let Some((label, aka)) = owner {
            if r.user_name != *label {
                // 改名后仍能用旧名字搜到。
                r.search_haystack.push(' ');
                r.search_haystack.push_str(&label.to_lowercase());
                r.user_name.clone_from(label);
            }
            r.aka.clone_from(aka);
        }
    }
}

/// 提交内按顺序记录的插删行列。
fn commit_structurals(commit: &AuditCommit) -> Vec<(u16, Structural)> {
    commit
        .bulk_ops
        .iter()
        .filter(|b| b.kind == audit_ops::KIND_STRUCTURAL)
        .filter_map(|b| Some((b.sheet_idx, audit_ops::parse_structural_summary(&b.summary)?)))
        .collect()
}

/// 步骤发生之后、同一提交之内又作用于该表的插删行列。
fn later_structurals<'a>(
    all: &'a [(u16, Structural)],
    meta: &StepMeta,
    sheet: u16,
) -> impl DoubleEndedIterator<Item = &'a Structural> {
    let from = (meta.structural_before as usize).min(all.len());
    all[from..].iter().filter(move |(s, _)| *s == sheet).map(|(_, op)| op)
}

fn area_location(sheet: &str, area: Option<(u32, u32, u32, u32)>) -> String {
    area.map_or_else(|| sheet.to_string(), |a| format!("{sheet}!{}", audit_ops::rect_label(a)))
}

fn haystack(parts: &[&str]) -> String {
    parts.join(" ").to_lowercase()
}

/// 不再单列的净变更摘要：对应的操作步骤已经说明。
fn is_net_summary(kind: &str) -> bool {
    kind == audit_ops::KIND_STRUCTURAL || kind == audit_ops::KIND_OVERFLOW || kind == "格式变更"
}

struct CommitView<'a> {
    log: &'a AuditLog,
    commit: &'a AuditCommit,
    authors: &'a [AuditAuthor],
    cx: AuditCommitContext,
}

impl CommitView<'_> {
    fn row(&self, author_idx: u16, sheet_idx: u16, kind: &str) -> UnifiedAuditRow {
        let author = self.authors.get(author_idx as usize).or(self.cx.committer.as_ref()).cloned();
        let user_name = author
            .as_ref()
            .map_or_else(|| self.cx.committer_name.clone(), |a| crate::audit_ui::normalize_user_name(&a.display_name));
        let sheet = self.log.sheet_of(sheet_idx).to_string();
        UnifiedAuditRow {
            ts_ms: self.commit.ts_ms,
            commit_seq: Some(self.commit.seq),
            sheet_slot: Some(sheet_idx),
            user_name,
            author,
            action: kind.to_string(),
            kind: kind.to_string(),
            location: sheet.clone(),
            sheet,
            hover_tip: self.cx.hover_tip.clone(),
            badge_text: self.cx.badge_text.clone(),
            badge_is_warn: self.cx.badge_is_warn,
            ..UnifiedAuditRow::default()
        }
    }

    fn seal(&self, mut row: UnifiedAuditRow) -> UnifiedAuditRow {
        let seq = format!("#{}", self.commit.seq);
        row.search_haystack =
            haystack(&[&seq, &row.action, &row.location, &row.detail, &row.user_name, &self.commit.action]);
        row
    }

    fn step_rows(&self, rows: &mut Vec<UnifiedAuditRow>) {
        let structurals = commit_structurals(self.commit);
        let mut covered: HashSet<u16> = HashSet::new();
        for (i, bo) in self.commit.bulk_ops.iter().enumerate().rev() {
            let Some(meta) = audit_ops::parse_step(&bo.range_digest) else { continue };
            covered.insert(bo.author_idx);
            let mut row = self.row(bo.author_idx, bo.sheet_idx, &bo.kind);
            row.ts_ms = meta.ts_ms;
            row.location = area_location(&row.sheet, meta.area);
            row.detail = match (meta.area, bo.summary.split_once('：')) {
                (Some(_), Some((_, rest))) => rest.to_string(),
                _ => bo.summary.clone(),
            };
            row.jump = meta.area.and_then(|(r, c, _, _)| {
                later_structurals(&structurals, &meta, bo.sheet_idx)
                    .try_fold((r, c), |(r, c), op| sheetcore::sync::shift_structural_coord(r, c, op))
                    .map(|(r, c)| (row.sheet.clone(), r, c))
            });
            let structural = audit_ops::parse_structural_summary(&bo.summary).is_some();
            row.op = (meta.cells > 1 || structural).then_some(OpRef {
                seq: self.commit.seq,
                part: OpPart::Step(i),
            });
            rows.push(self.seal(row));
        }
        self.group_rows(rows, &covered);
        for bo in &self.commit.bulk_ops {
            if audit_ops::is_step(&bo.range_digest)
                || (is_net_summary(&bo.kind) && covered.contains(&bo.author_idx))
                || bo.kind == audit_ops::KIND_OVERFLOW
            {
                continue;
            }
            let mut row = self.row(bo.author_idx, bo.sheet_idx, &bo.kind);
            row.detail.clone_from(&bo.summary);
            row.badge_is_warn |= bo.kind.contains("缺口");
            rows.push(self.seal(row));
        }
    }

    /// 没有步骤的净变更（旧版本保存、外部修改）：每人每表合并为一行。
    fn group_rows(&self, rows: &mut Vec<UnifiedAuditRow>, covered: &HashSet<u16>) {
        let mut groups: Vec<((u16, u16), Vec<&sheetcore::audit::AuditCellChange>)> = Vec::new();
        for ch in self.commit.cells.iter().filter(|c| !covered.contains(&c.author_idx)) {
            let k = (ch.author_idx, ch.sheet_idx);
            match groups.iter_mut().find(|(g, _)| *g == k) {
                Some((_, v)) => v.push(ch),
                None => groups.push((k, vec![ch])),
            }
        }
        for ((author, sheet), cells) in groups {
            let mut row = self.row(author, sheet, &self.commit.action);
            let area = cells.iter().fold((u32::MAX, u32::MAX, 0, 0), |a, c| {
                (a.0.min(c.row), a.1.min(c.col), a.2.max(c.row), a.3.max(c.col))
            });
            row.location = area_location(&row.sheet, Some(area));
            row.jump = Some((row.sheet.clone(), area.0, area.1));
            if let [only] = cells.as_slice() {
                let (b, a) = (only.before.summary(), only.after.summary());
                row.detail = format!("{b} → {a}");
                row.change = Some((b, a));
            } else {
                let over = self.overflow_of(author);
                row.detail = over.map_or_else(|| crate::i18n::format_ui!("修改 {} 格", "{} changed cells", cells.len()), str::to_string);
                row.op = Some(OpRef { seq: self.commit.seq, part: OpPart::Group { author, sheet } });
            }
            rows.push(self.seal(row));
        }
    }

    fn overflow_of(&self, author: u16) -> Option<&str> {
        self.commit
            .bulk_ops
            .iter()
            .find(|b| b.kind == audit_ops::KIND_OVERFLOW && b.author_idx == author)
            .map(|b| b.summary.as_str())
    }

    fn note(&self, text: impl Into<String>) -> UnifiedAuditRow {
        UnifiedAuditRow { detail: text.into(), ..UnifiedAuditRow::default() }
    }

    fn children(&self, part: OpPart) -> Vec<UnifiedAuditRow> {
        let (author, sheet, step) = match part {
            OpPart::Group { author, sheet } => (author, sheet, None),
            OpPart::Step(i) => {
                let Some(bo) = self.commit.bulk_ops.get(i) else { return Vec::new() };
                if audit_ops::parse_structural_summary(&bo.summary).is_some() {
                    let note = self.commit.bulk_ops.iter().find_map(|b| {
                        (b.kind == audit_ops::KIND_STRUCTURAL && b.sheet_idx == bo.sheet_idx)
                            .then(|| b.summary.strip_prefix(bo.summary.as_str()))
                            .flatten()
                            .filter(|rest| !rest.is_empty())
                    });
                    return vec![self.note(note.map_or(crate::i18n::pick("没有删除已有内容", "No existing content was deleted"), |n| n.trim_start_matches('，')))];
                }
                let Some(meta) = audit_ops::parse_step(&bo.range_digest) else { return Vec::new() };
                (bo.author_idx, bo.sheet_idx, Some(meta))
            }
        };
        let structurals = commit_structurals(self.commit);
        let name = self.log.sheet_of(sheet);
        let mut out: Vec<UnifiedAuditRow> = self
            .commit
            .cells
            .iter()
            .filter(|c| c.author_idx == author && c.sheet_idx == sheet)
            .filter(|c| {
                let Some(meta) = &step else { return true };
                let Some((r1, c1, r2, c2)) = meta.area else { return true };
                // 单元格记录的是提交后的坐标，先还原到操作当时。
                later_structurals(&structurals, meta, sheet)
                    .rev()
                    .try_fold((c.row, c.col), |(r, c), op| audit_ops::invert_structural_coord(r, c, op))
                    .is_some_and(|(r, c)| (r1..=r2).contains(&r) && (c1..=c2).contains(&c))
            })
            .map(|c| {
                let (b, a) = (c.before.summary(), c.after.summary());
                UnifiedAuditRow {
                    commit_seq: Some(self.commit.seq),
                    sheet_slot: Some(sheet),
                    location: format!("{name}!{}", sheetcore::model::cell_name(c.row, c.col)),
                    jump: Some((name.to_string(), c.row, c.col)),
                    detail: format!("{b} → {a}"),
                    ..UnifiedAuditRow::default()
                }
            })
            .collect();
        if out.is_empty() {
            out.push(self.note(if self.overflow_of(author).is_some() {
                crate::i18n::pick("这些单元格超出单次保存的明细上限，只留有汇总", "Only a summary is available because the per-save detail limit was exceeded.")
            } else {
                crate::i18n::pick("保存时这些单元格的内容没有净变化（只改了格式，或之后又被改回、覆盖）", "No net change on save. The cells were reformatted, restored or overwritten.")
            }));
        } else if let Some(over) = self.overflow_of(author) {
            out.push(self.note(over));
        }
        out
    }
}

/// 已签名提交的操作行（最新在前），折叠归档排在最后。
pub(crate) fn committed_operation_rows(rows: &mut Vec<UnifiedAuditRow>, log: &AuditLog, archives: &[Arc<AuditColdArchive>]) {
    let live = log.commits.iter().rev().map(|c| (c, &log.author_dict, false));
    let old = archives.iter().rev();
    let old = old.flat_map(|a| a.commits.iter().rev().map(|c| (c, &a.author_dict, true)));
    for (commit, authors, archived) in live.chain(old) {
        let before = rows.len();
        let Some(cx) = audit_commit_context(log, commit, authors, archived) else { continue };
        CommitView { log, commit, authors, cx }.step_rows(rows);
        if rows.len() == before {
            push_commit_rows(rows, log, commit, authors, archived);
        }
    }
}

/// 展开一条操作时显示的明细行。
pub(crate) fn operation_children(log: &AuditLog, archives: &[Arc<AuditColdArchive>], op: OpRef) -> Vec<UnifiedAuditRow> {
    let found = log
        .commits
        .iter()
        .map(|c| (c, &log.author_dict, false))
        .chain(archives.iter().flat_map(|a| a.commits.iter().map(|c| (c, &a.author_dict, true))))
        .find(|(c, _, _)| c.seq == op.seq);
    let Some((commit, authors, archived)) = found else { return Vec::new() };
    let Some(cx) = audit_commit_context(log, commit, authors, archived) else {
        return Vec::new();
    };
    CommitView { log, commit, authors, cx }.children(op.part)
}

/// 未保存的操作步骤。`rev_idx` 为可整步撤回的本机编辑记录。
pub(crate) fn pending_step_row(s: &PendingStep, sheet: &str, rev_idx: Option<usize>) -> UnifiedAuditRow {
    let location = area_location(sheet, s.step.area);
    let summary = s.step.summary();
    let detail = match (s.step.area, summary.split_once('：')) {
        (Some(_), Some((_, rest))) => rest.to_string(),
        _ => summary,
    };
    let user_name = crate::audit_ui::normalize_user_name(&s.step.author.display_name);
    UnifiedAuditRow {
        ts_ms: s.step.ts_ms,
        pending: true,
        search_haystack: haystack(&[crate::i18n::pick("待保存", "Pending"), &s.step.action, &location, &detail, &user_name]),
        user_name,
        author: (!s.step.author.pubkey_hex.is_empty()).then(|| s.step.author.clone()),
        action: s.step.action.clone(),
        kind: s.step.action.clone(),
        jump: s.step.area.map(|(r, c, _, _)| (sheet.to_string(), r, c)),
        location,
        sheet: sheet.to_string(),
        detail,
        hover_tip: crate::i18n::pick("尚未保存的操作；按 Ctrl+S 保存后随本次提交签名写入文件。", "Unsaved operation. Press Ctrl+S to sign and save this revision.").into(),
        revert_rev_idx: rev_idx,
        badge_text: Some(crate::i18n::pick("待保存", "Pending").into()),
        ..UnifiedAuditRow::default()
    }
}

/// 导出 CSV：单元格原值、新值单独成列，便于筛选统计。
pub(crate) fn export_audit_csv(rows: &[&UnifiedAuditRow]) -> String {
    use sheetcore::audit_ops::csv_field;
    let mut out = String::from("\u{FEFF}状态,版本,时间,用户,设备,动作,工作表,位置,原值,新值,说明\r\n");
    for r in rows {
        let seq = r.commit_seq.map_or_else(|| "-".into(), |s| format!("#{s}"));
        let device = r.author.as_ref().map_or("", |a| a.machine.as_str());
        let address = r.location.rsplit_once('!').map_or("", |(_, a)| a);
        let (before, after) = r.change.as_ref().map_or(("", ""), |(b, a)| (b.as_str(), a.as_str()));
        let note = if r.change.is_some() { "" } else { r.detail.as_str() };
        let fields = [
            r.badge_text.as_deref().unwrap_or(""),
            &seq,
            &sheetcore::audit::format_local_ms(r.ts_ms),
            &r.user_name,
            device,
            &r.kind,
            &r.sheet,
            address,
            before,
            after,
            note,
        ];
        out.push_str(&fields.map(csv_field).join(","));
        out.push_str("\r\n");
    }
    out
}
