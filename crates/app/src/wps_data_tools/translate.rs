//! 「AI 智能翻译」弹窗：选区 / 整表收集、去重分批调用当前配置的 AI 模型、
//! 实时批次进度与中断、可编辑「原文 → 译文」校对预览，以及三种原子输出模式。
//!
//! 本模块不持有 `SheetApp` 或可变工作簿引用，全部落盘提交由宿主经统一事务入口执行。

use super::split::{POLL, SplitJob, SplitView};
use crate::ai_agent::AiConfig;
use crate::ai_runtime::provider::{self, ProviderError};
use crate::ai_runtime::traits::CancelToken;
use crate::i18n::{is_en, pick};
use crate::ui_kit;
use eframe::egui;
use sheetcore::model::cell_name;
use sheetcore::translate_cells::{
    self, AdjacentColumnPlan, LangPreset, LanguageSpec, NewSheetStyle, SheetTranslateStamp,
    SkipStats, TranslateBatch, TranslateCollectPlan, TranslateOptions, TranslateOutputMode,
    TranslateScope,
};
use std::sync::{Arc, mpsc};

pub(super) type Rect = (u32, u32, u32, u32);

/// 宿主响应事件。
pub(super) enum TranslateEvent {
    None,
    Close,
    OpenAiSettings,
    Commit(TranslateCommit),
}

/// 已构建并经过过期校验的原子写入载荷。
pub(super) enum TranslateCommit {
    InPlace {
        sheet_identity: u64,
        stamp: SheetTranslateStamp,
        writes: Vec<sheetcore::tx::CellWrite>,
        summary: String,
    },
    AdjacentColumns {
        sheet_identity: u64,
        stamp: SheetTranslateStamp,
        plan: AdjacentColumnPlan,
        summary: String,
    },
    NewSheet {
        sheet_identity: u64,
        sheet: sheetcore::model::Sheet,
        styles: sheetcore::style::StyleTable,
        summary: String,
    },
}

#[derive(Clone, PartialEq, Eq)]
struct CollectKey {
    stamp: SheetTranslateStamp,
    rects: Vec<Rect>,
    scope: TranslateScope,
    skip_codes: bool,
    skip_rich_text: bool,
    batch_max_items: usize,
    batch_max_chars: usize,
}

struct CollectCache {
    key: CollectKey,
    plan: Result<Arc<TranslateCollectPlan>, String>,
}

enum BatchUpdate {
    BatchDone {
        batch_index: usize,
        unique_indices: Vec<usize>,
        translations: Vec<Option<String>>,
        missing_count: usize,
        error: Option<String>,
    },
    Finished {
        cancelled: bool,
    },
}

struct TranslateJob {
    cancel: CancelToken,
    rx: mpsc::Receiver<BatchUpdate>,
    total_batches: usize,
    done_batches: usize,
}

impl Drop for TranslateJob {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// 当前翻译结果会话（绑定到特定工作表版本与收集计划，防止写回过期数据）。
struct TranslationSession {
    stamp: SheetTranslateStamp,
    // The panel may be suspended to edit AI settings while the grid selection moves.
    selection: Arc<[Rect]>,
    // A model reply cannot replace a review made since this run started.
    reviewed: Vec<bool>,
    plan: Arc<TranslateCollectPlan>,
    lang: LanguageSpec,
    /// 与 `plan.unique_texts` 等长的可编辑译文草稿。
    edits: Vec<String>,
    /// 对应条目是否已有有效译文（由模型返回或用户手填）。
    present: Vec<bool>,
    /// 源工作表快照已用最右列（结合 `stamp` 保证未变更时 O(1) 复用）。
    used_right: u32,
    /// 收集计划涉及的不同源列总数与最大列号（用于 O(1) 校验右侧对照列边界）。
    plan_col_count: u32,
    plan_max_col: u32,
    /// 增量维护计数，保证每帧 `check_can_apply` 为 O(1) 且不扫描/克隆工作表。
    translated_count: usize,
    changed_count: usize,
    oversized_count: usize,
    /// 失败的批次记录：`(batch_index, error_message)`。
    batch_errors: Vec<(usize, String)>,
    /// 模型漏译的唯一条目总数（最新一次运行）。
    missing_items: usize,
    cancelled: bool,
    finished: bool,
}

fn text_exceeds_cell_limit(text: &str) -> bool {
    text.len() > translate_cells::MAX_UTF16
        && text.encode_utf16().count() > translate_cells::MAX_UTF16
}

impl TranslationSession {
    fn new(
        stamp: SheetTranslateStamp,
        selection: Arc<[Rect]>,
        plan: Arc<TranslateCollectPlan>,
        lang: LanguageSpec,
        used_right: u32,
    ) -> Self {
        let n = plan.unique_texts.len();
        let mut cols = std::collections::HashSet::new();
        let mut max_col = 0u32;
        for t in &plan.targets {
            cols.insert(t.col);
            max_col = max_col.max(t.col);
        }
        Self {
            stamp,
            selection,
            reviewed: vec![false; n],
            plan,
            lang,
            edits: vec![String::new(); n],
            present: vec![false; n],
            used_right,
            plan_col_count: cols.len() as u32,
            plan_max_col: max_col,
            translated_count: 0,
            changed_count: 0,
            oversized_count: 0,
            batch_errors: Vec::new(),
            missing_items: 0,
            cancelled: false,
            finished: false,
        }
    }

    fn entry_flags(&self, idx: usize) -> (bool, bool, bool) {
        let present = self.present[idx];
        if !present {
            return (false, false, false);
        }
        let text = &self.edits[idx];
        let changed = text != &self.plan.unique_texts[idx];
        let oversized = text_exceeds_cell_limit(text);
        (true, changed, oversized)
    }

    fn apply_flag_delta(&mut self, old: (bool, bool, bool), new: (bool, bool, bool)) {
        if old.0 != new.0 {
            if new.0 {
                self.translated_count = self.translated_count.saturating_add(1);
            } else {
                self.translated_count = self.translated_count.saturating_sub(1);
            }
        }
        if old.1 != new.1 {
            if new.1 {
                self.changed_count = self.changed_count.saturating_add(1);
            } else {
                self.changed_count = self.changed_count.saturating_sub(1);
            }
        }
        if old.2 != new.2 {
            if new.2 {
                self.oversized_count = self.oversized_count.saturating_add(1);
            } else {
                self.oversized_count = self.oversized_count.saturating_sub(1);
            }
        }
    }

    fn set_entry(&mut self, idx: usize, present: bool, text: String) {
        if idx >= self.edits.len() {
            return;
        }
        let old = self.entry_flags(idx);
        self.present[idx] = present;
        self.edits[idx] = text;
        let new = self.entry_flags(idx);
        self.apply_flag_delta(old, new);
    }

    fn translated_unique_count(&self) -> usize {
        self.translated_count
    }

    fn missing_unique_indices(&self) -> Vec<usize> {
        self.present
            .iter()
            .enumerate()
            .filter_map(|(idx, &ok)| (!ok).then_some(idx))
            .collect()
    }

    fn effective_translations(&self) -> Vec<Option<String>> {
        self.edits
            .iter()
            .zip(&self.present)
            .map(|(text, &ok)| ok.then(|| text.clone()))
            .collect()
    }
}

pub(super) struct TranslatePanel {
    pub sheet_identity: u64,
    pub ai_config: AiConfig,
    pub lang: LanguageSpec,
    pub glossary: String,
    pub scope: TranslateScope,
    pub output_mode: TranslateOutputMode,
    pub new_sheet_style: NewSheetStyle,
    pub skip_codes: bool,
    pub skip_rich_text: bool,
    pub batch_max_items: usize,
    pub batch_max_chars: usize,
    user_touched_rich_opt: bool,
    collect_cache: Option<CollectCache>,
    collecting: Option<(CollectKey, SplitJob<TranslateCollectPlan>)>,
    session: Option<TranslationSession>,
    job: Option<TranslateJob>,
    pub error: String,
    #[cfg(test)]
    build_commit_calls: std::cell::Cell<usize>,
}

impl TranslatePanel {
    pub(super) fn new(sheet_identity: u64, ai_config: AiConfig) -> Self {
        Self {
            sheet_identity,
            ai_config,
            lang: LanguageSpec::default(),
            glossary: String::new(),
            scope: TranslateScope::Selection,
            output_mode: TranslateOutputMode::InPlace,
            new_sheet_style: NewSheetStyle::TranslatedCopy,
            skip_codes: true,
            skip_rich_text: true,
            batch_max_items: translate_cells::DEFAULT_BATCH_MAX_ITEMS,
            batch_max_chars: translate_cells::DEFAULT_BATCH_MAX_CHARS,
            user_touched_rich_opt: false,
            collect_cache: None,
            collecting: None,
            session: None,
            job: None,
            error: String::new(),
            #[cfg(test)]
            build_commit_calls: std::cell::Cell::new(0),
        }
    }

    /// 宿主在用户保存 AI 设置后同步最新配置，无需重开翻译弹窗。
    pub(super) fn update_ai_config(&mut self, ai_config: AiConfig) {
        if self.ai_config != ai_config {
            self.ai_config = ai_config;
            self.error.clear();
        }
    }

    fn options(&self) -> TranslateOptions {
        TranslateOptions {
            scope: self.scope,
            output_mode: self.output_mode,
            new_sheet_style: self.new_sheet_style,
            skip_codes: self.skip_codes,
            skip_rich_text: self.skip_rich_text,
            batch_max_items: self.batch_max_items,
            batch_max_chars: self.batch_max_chars,
        }
    }

    fn collect_key(&self, view: &SplitView<'_>, sheet_idx: usize, rects: &[Rect]) -> Option<CollectKey> {
        let sh = view.book.sheets.get(sheet_idx).filter(|sh| sh.identity == self.sheet_identity)?;
        Some(CollectKey {
            stamp: SheetTranslateStamp::capture(sh),
            rects: if self.scope == TranslateScope::ActiveSheet {
                Vec::new()
            } else {
                rects.to_vec()
            },
            scope: self.scope,
            skip_codes: self.skip_codes,
            skip_rich_text: self.skip_rich_text,
            batch_max_items: self.batch_max_items,
            batch_max_chars: self.batch_max_chars,
        })
    }

    fn refresh_collect(&mut self, view: &SplitView<'_>, sheet_idx: usize, rects: &[Rect]) {
        let wanted = self.collect_key(view, sheet_idx, rects);
        if let Some((key, res)) = SplitJob::take_preview(&mut self.collecting, wanted.as_ref()) {
            self.collect_cache = Some(CollectCache {
                key,
                plan: res.map(Arc::new),
            });
        } else if self.collecting.is_some() {
            return;
        }
        let Some(key) = wanted else {
            self.collect_cache = None;
            return;
        };
        if self.collect_cache.as_ref().is_some_and(|c| c.key == key) {
            return;
        }
        let book = view.book.clone();
        let rects_owned = rects.to_vec();
        let opts = self.options();
        let job = SplitJob::spawn(move |ctl| {
            let sh = book
                .sheets
                .get(sheet_idx)
                .ok_or_else(|| anyhow::anyhow!("工作表已被删除"))?;
            translate_cells::collect_translation_plan(
                sh,
                &book.styles,
                &rects_owned,
                &opts,
                &|| ctl.is_cancelled(),
            )
        });
        self.collecting = Some((key, job));
    }

    fn poll_translation_job(&mut self) {
        let mut finished = false;
        if let Some(job) = &mut self.job {
            loop {
                match job.rx.try_recv() {
                    Ok(BatchUpdate::BatchDone {
                        batch_index,
                        unique_indices,
                        translations,
                        missing_count,
                        error,
                    }) => {
                        job.done_batches = job.done_batches.saturating_add(1);
                        if let Some(session) = &mut self.session {
                            for (u_idx, tr) in unique_indices.into_iter().zip(translations) {
                                if let Some(val) = tr
                                    && u_idx < session.edits.len() && !session.reviewed[u_idx]
                                {
                                    session.set_entry(u_idx, !translate_cells::is_blank_translation(&val), val);
                                }
                            }
                            session.missing_items =
                                session.missing_items.saturating_add(missing_count);
                            if let Some(err) = error {
                                session.batch_errors.push((batch_index, err));
                            }
                        }
                    }
                    Ok(BatchUpdate::Finished { cancelled }) => {
                        if let Some(session) = &mut self.session {
                            session.cancelled = cancelled;
                            session.finished = true;
                        }
                        finished = true;
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        if let Some(session) = &mut self.session {
                            session.finished = true;
                            if session.translated_unique_count() == 0 && session.batch_errors.is_empty() {
                                self.error = pick("翻译后台任务意外中断", "Translation task stopped unexpectedly").to_owned();
                            }
                        }
                        finished = true;
                        break;
                    }
                }
            }
        }
        if finished {
            self.job = None;
        }
    }

    fn endpoint_check(&self) -> Result<(), String> {
        provider::validate_provider_endpoint(&self.ai_config.to_provider_config(), self.ai_config.wire_api)
            .map(|_| ())
            .map_err(|e| e.message().to_owned())
    }

    /// 取消正在进行的翻译任务。
    pub(super) fn stop_translation(&mut self) {
        if let Some(job) = &self.job {
            job.cancel.cancel();
        }
    }

    /// 启动新一轮全量翻译。
    pub(super) fn start_translation(
        &mut self,
        view: &SplitView<'_>,
        sheet_idx: usize,
        rects: &[Rect],
    ) -> Result<(), String> {
        self.endpoint_check()?;
        let system_prompt = translate_cells::build_system_prompt(&self.lang, &self.glossary)
            .map_err(|e| e.to_string())?;
        let key = self
            .collect_key(view, sheet_idx, rects)
            .ok_or_else(|| pick("工作表已被删除", "The sheet was deleted").to_owned())?;
        let plan = match self.collect_cache.as_ref().filter(|c| c.key == key) {
            Some(c) => c.plan.clone()?,
            None => {
                let sh = view
                    .book
                    .sheets
                    .get(sheet_idx)
                    .ok_or_else(|| pick("工作表已被删除", "The sheet was deleted").to_owned())?;
                Arc::new(
                    translate_cells::collect_translation_plan(
                        sh,
                        &view.book.styles,
                        rects,
                        &self.options(),
                        &|| false,
                    )
                    .map_err(|e| e.to_string())?,
                )
            }
        };
        if plan.is_empty() {
            return Err(pick("没有可翻译的文本单元格", "No translatable text cells").to_owned());
        }
        let used_right = view
            .book
            .sheets
            .get(sheet_idx)
            .and_then(|sh| sh.used_bounds())
            .map_or(0, |b| b.3);

        self.error.clear();
        let batches = plan.batches.clone();
        let session =
            TranslationSession::new(key.stamp, key.rects.into(), Arc::clone(&plan), self.lang.clone(), used_right);
        self.session = Some(session);
        self.spawn_batches(plan, batches, system_prompt);
        Ok(())
    }

    /// 仅重试当前预览中尚未获得译文的条目，保留已成功或已手改的译文。
    pub(super) fn retry_missing(&mut self) -> Result<(), String> {
        self.endpoint_check()?;
        let system_prompt = translate_cells::build_system_prompt(&self.lang, &self.glossary)
            .map_err(|e| e.to_string())?;
        let Some(session) = &mut self.session else {
            return Err(pick("没有可重试的翻译会话", "No active translation session").to_owned());
        };
        let missing = session.missing_unique_indices();
        if missing.is_empty() {
            return Err(pick("所有条目均已有译文", "All items already have translations").to_owned());
        }
        let missing_texts: Vec<String> = missing
            .iter()
            .map(|&idx| session.plan.unique_texts[idx].clone())
            .collect();
        let sub_batches = translate_cells::build_batches(
            &missing_texts,
            self.batch_max_items,
            self.batch_max_chars,
        );
        let mapped_batches: Vec<TranslateBatch> = sub_batches
            .into_iter()
            .enumerate()
            .map(|(bi, b)| TranslateBatch {
                batch_index: bi,
                unique_indices: b.unique_indices.into_iter().map(|local| missing[local]).collect(),
            })
            .collect();
        // An explicit retry is a new request for the still missing items.
        for &idx in &missing {
            session.reviewed[idx] = false;
        }
        session.batch_errors.clear();
        session.missing_items = 0;
        session.cancelled = false;
        session.finished = false;
        let plan = Arc::clone(&session.plan);
        self.error.clear();
        self.spawn_batches(plan, mapped_batches, system_prompt);
        Ok(())
    }

    fn spawn_batches(
        &mut self,
        plan: Arc<TranslateCollectPlan>,
        batches: Vec<TranslateBatch>,
        system_prompt: String,
    ) {
        let cancel = CancelToken::new();
        let worker_cancel = cancel.clone();
        let (tx, rx) = mpsc::channel();
        let total_batches = batches.len();
        let provider_cfg = self.ai_config.to_provider_config();

        crate::bg_gate::spawn_named("cellan-ai-translate-cells", move || {
            let mut was_cancelled = false;
            for batch in batches {
                if worker_cancel.is_cancelled() {
                    was_cancelled = true;
                    break;
                }
                let user_prompt =
                    translate_cells::build_batch_user_prompt(&plan.unique_texts, &batch);
                let expected = batch.unique_indices.len();
                match provider::complete_single_turn_with_token(
                    &provider_cfg,
                    &system_prompt,
                    &user_prompt,
                    &[],
                    worker_cancel.clone(),
                    |_| {},
                ) {
                    Ok(raw) => match translate_cells::parse_batch_response(&raw, expected) {
                        Ok(parsed) => {
                            let missing_count = parsed.missing_indices.len();
                            let err = if missing_count > 0 {
                                Some(format!("本批有 {missing_count} 条未返回译文"))
                            } else {
                                None
                            };
                            let _ = tx.send(BatchUpdate::BatchDone {
                                batch_index: batch.batch_index,
                                unique_indices: batch.unique_indices,
                                translations: parsed.translations,
                                missing_count,
                                error: err,
                            });
                        }
                        Err(e) => {
                            let _ = tx.send(BatchUpdate::BatchDone {
                                batch_index: batch.batch_index,
                                unique_indices: batch.unique_indices,
                                translations: vec![None; expected],
                                missing_count: expected,
                                error: Some(e.to_string()),
                            });
                        }
                    },
                    Err(ProviderError::Cancelled) => {
                        was_cancelled = true;
                        break;
                    }
                    Err(err @ ProviderError::Auth(_)) => {
                        let _ = tx.send(BatchUpdate::BatchDone {
                            batch_index: batch.batch_index,
                            unique_indices: batch.unique_indices,
                            translations: vec![None; expected],
                            missing_count: expected,
                            error: Some(err.message().to_owned()),
                        });
                        break;
                    }
                    Err(err) => {
                        let _ = tx.send(BatchUpdate::BatchDone {
                            batch_index: batch.batch_index,
                            unique_indices: batch.unique_indices,
                            translations: vec![None; expected],
                            missing_count: expected,
                            error: Some(err.message().to_owned()),
                        });
                    }
                }
            }
            let _ = tx.send(BatchUpdate::Finished {
                cancelled: was_cancelled || worker_cancel.is_cancelled(),
            });
        });

        self.job = Some(TranslateJob {
            cancel,
            rx,
            total_batches,
            done_batches: 0,
        });
    }

    /// 轻量 O(1) 应用前预检（供每帧 UI 渲染调用，严禁克隆工作表、样式表或分配写入计划）。
    pub(super) fn check_can_apply(
        &self,
        view: &SplitView<'_>,
        sheet_idx: usize,
    ) -> Result<(), String> {
        let session = self
            .session
            .as_ref()
            .ok_or_else(|| pick("请先执行翻译", "Run translation first").to_owned())?;
        let sh = view
            .book
            .sheets
            .get(sheet_idx)
            .ok_or_else(|| pick("工作表已被删除", "The sheet was deleted").to_owned())?;
        translate_cells::check_not_stale(session.stamp, sh).map_err(|e| e.to_string())?;
        if session.oversized_count > 0 {
            return Err(format!(
                "存在译文超过 {} 个字符，单元格放不下",
                translate_cells::MAX_UTF16
            ));
        }

        match self.output_mode {
            TranslateOutputMode::InPlace => {
                if session.changed_count == 0 {
                    return Err(
                        pick("没有需要写入的新译文", "No changed translations to apply").to_owned(),
                    );
                }
            }
            TranslateOutputMode::AdjacentRightColumn => {
                if session.translated_count == 0 {
                    return Err(
                        pick("没有可写入的译文", "No translations to write").to_owned(),
                    );
                }
                let upper_start = session
                    .used_right
                    .max(session.plan_max_col)
                    .saturating_add(1);
                if upper_start.saturating_add(session.plan_col_count) > sheetcore::sync::MAX_COLS {
                    // Only compute exact active column count in the rare edge case near MAX_COLS.
                    let mut active_cols = std::collections::HashSet::new();
                    let mut max_src_col = 0u32;
                    for t in &session.plan.targets {
                        #[cfg(test)]
                        m5p2b_calc::scanned_target();
                        if session.present[t.unique_idx] {
                            active_cols.insert(t.col);
                            max_src_col = max_src_col.max(t.col);
                        }
                    }
                    let needed = active_cols.len() as u32;
                    let start_col = session.used_right.max(max_src_col).saturating_add(1);
                    if start_col.saturating_add(needed) > sheetcore::sync::MAX_COLS {
                        return Err(format!("工作表右侧没有足够的空列（需要 {needed} 列）"));
                    }
                }
            }
            TranslateOutputMode::NewBilingualSheet => {
                if session.translated_count == 0 {
                    return Err("没有可写入的已翻译单元格".to_owned());
                }
                if self.new_sheet_style == NewSheetStyle::BilingualTable
                    && session.plan.targets.len() >= sheetcore::sync::MAX_ROWS as usize
                {
                    return Err("双语对照表行数超出单张工作表上限".to_owned());
                }
            }
        }
        Ok(())
    }

    /// 构造当前选定输出模式的原子提交载荷（附带工作表过期版本检查）。
    pub(super) fn build_commit(
        &self,
        view: &SplitView<'_>,
        sheet_idx: usize,
    ) -> Result<TranslateCommit, String> {
        #[cfg(test)]
        self.build_commit_calls
            .set(self.build_commit_calls.get().saturating_add(1));
        let session = self
            .session
            .as_ref()
            .ok_or_else(|| pick("请先执行翻译", "Run translation first").to_owned())?;
        let sh = view
            .book
            .sheets
            .get(sheet_idx)
            .ok_or_else(|| pick("工作表已被删除", "The sheet was deleted").to_owned())?;
        translate_cells::check_not_stale(session.stamp, sh).map_err(|e| e.to_string())?;

        let translations = session.effective_translations();
        let target_label = session.lang.target_short_label();
        let en = is_en();

        match self.output_mode {
            TranslateOutputMode::InPlace => {
                let plan = translate_cells::build_in_place_writes(&session.plan, &translations)
                    .map_err(|e| e.to_string())?;
                if plan.writes.is_empty() {
                    return Err(pick("没有需要写入的新译文", "No changed translations to apply").to_owned());
                }
                let summary = if en {
                    format!("AI Translation: updated {} cells", plan.translated_cells)
                } else {
                    format!("AI 翻译：已原地替换 {} 个单元格", plan.translated_cells)
                };
                Ok(TranslateCommit::InPlace {
                    sheet_identity: sh.identity,
                    stamp: session.stamp,
                    writes: plan.writes,
                    summary,
                })
            }
            TranslateOutputMode::AdjacentRightColumn => {
                let plan = translate_cells::build_adjacent_column_plan(
                    sh,
                    &view.book.styles,
                    &session.plan,
                    &translations,
                    &target_label,
                )
                .map_err(|e| e.to_string())?;
                if plan.writes.is_empty() {
                    return Err(pick("没有可写入的译文", "No translations to write").to_owned());
                }
                let cols = plan.new_columns.len();
                let summary = if en {
                    format!(
                        "AI Translation: wrote {} cells into {} new column(s)",
                        plan.translated_cells, cols
                    )
                } else {
                    format!(
                        "AI 翻译：已在右侧新增 {cols} 列并写入 {} 个译文单元格",
                        plan.translated_cells
                    )
                };
                Ok(TranslateCommit::AdjacentColumns {
                    sheet_identity: sh.identity,
                    stamp: session.stamp,
                    plan,
                    summary,
                })
            }
            TranslateOutputMode::NewBilingualSheet => {
                let out = translate_cells::build_translated_sheet(
                    view.book,
                    sheet_idx,
                    &session.plan,
                    &translations,
                    self.new_sheet_style,
                    &target_label,
                )
                .map_err(|e| e.to_string())?;
                let summary = if en {
                    format!(
                        "AI Translation: created sheet \"{}\" ({} cells)",
                        out.sheet.name, out.translated_cells
                    )
                } else {
                    format!(
                        "AI 翻译：已生成工作表「{}」（{} 个译文单元格）",
                        out.sheet.name, out.translated_cells
                    )
                };
                Ok(TranslateCommit::NewSheet {
                    sheet_identity: sh.identity,
                    sheet: out.sheet,
                    styles: out.styles,
                    summary,
                })
            }
        }
    }

    pub(super) fn show(
        &mut self,
        ctx: &egui::Context,
        view: &SplitView<'_>,
        sheet_idx: usize,
        rects: &[Rect],
    ) -> TranslateEvent {
        self.poll_translation_job();
        let bound = self.session.as_ref().map(|s| Arc::clone(&s.selection));
        let rects = bound.as_deref().unwrap_or(rects);
        if self.job.is_none() {
            self.refresh_collect(view, sheet_idx, rects);
        }
        if self.job.is_some() || self.collecting.is_some() {
            ctx.request_repaint_after(POLL);
        }

        let mut open = true;
        let mut event = TranslateEvent::None;
        ui_kit::window(ctx, pick("AI 智能翻译", "AI Cell Translation"), 640.0_f32)
            .id_salt("translate_cells")
            .scrollable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0_f32;
                event = self.body(ui, view, sheet_idx, rects);
            });
        if open { event } else { TranslateEvent::Close }
    }

    fn body(
        &mut self,
        ui: &mut egui::Ui,
        view: &SplitView<'_>,
        sheet_idx: usize,
        rects: &[Rect],
    ) -> TranslateEvent {
        let mut event = TranslateEvent::None;
        let running = self.job.is_some();
        let endpoint_res = self.endpoint_check();
        let en = is_en();

        // 计算底部常驻区高度，外层 ScrollArea 自适应剩余高度，保证 1092x614 / 853x480 底部按钮始终完整可见。
        let has_error = !self.error.is_empty();
        let initial_apply_check = if running {
            None
        } else {
            self.session
                .as_ref()
                .map(|_| self.check_can_apply(view, sheet_idx))
        };
        let stale_hint = initial_apply_check
            .as_ref()
            .and_then(|res| res.as_ref().err().cloned());
        let has_hint = stale_hint.is_some()
            || (!running && self.session.is_none() && self.lang.target_prompt_name().is_none());
        let bottom_reserve = 56.0_f32
            + if running { 30.0_f32 } else { 0.0_f32 }
            + if has_error { 72.0_f32 } else { 0.0_f32 }
            + if has_hint { 24.0_f32 } else { 0.0_f32 };
        let screen_rem =
            (ui.ctx().screen_rect().bottom() - ui.cursor().top() - 24.0_f32).max(160.0_f32);
        let avail_h = ui.available_height().min(screen_rem);
        let body_scroll_max_h = (avail_h - bottom_reserve).clamp(110.0_f32, 480.0_f32);

        let before_lang = self.lang.clone();
        let before_collect = (self.scope, self.skip_codes, self.skip_rich_text);

        ui_kit::style_list_scrollbar(ui);
        egui::ScrollArea::vertical()
            .id_salt("translate_body_scroll")
            .max_height(body_scroll_max_h)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0_f32;

                // 1. 模型连接状态栏
                match &endpoint_res {
                    Err(msg) => {
                        ui_kit::state_banner(
                            ui,
                            ui_kit::StateKind::Warn,
                            pick("尚未配置可用的 AI 模型", "AI model is not configured"),
                            msg,
                        );
                        if ui_kit::compact_button(ui, pick("打开 AI 设置…", "Open AI Settings…"))
                            .clicked()
                        {
                            event = TranslateEvent::OpenAiSettings;
                        }
                    }
                    Ok(()) => {
                        let pal = crate::theme::palette();
                        ui.horizontal(|ui| {
                            let model_txt = if en {
                                format!("Model: {}", self.ai_config.model.trim())
                            } else {
                                format!("当前模型：{}", self.ai_config.model.trim())
                            };
                            ui.label(
                                egui::RichText::new(model_txt)
                                    .size(ui_kit::T_SMALL)
                                    .color(pal.text_weak),
                            );
                            if ui_kit::link_button(ui, pick("AI 设置…", "AI Settings…")).clicked() {
                                event = TranslateEvent::OpenAiSettings;
                            }
                        });
                    }
                }

                // 2. 翻译参数配置区（运行中禁用修改，防止中途改配置导致语义漂移）
                ui.add_enabled_ui(!running, |ui| {
                    self.language_rows(ui, en);
                    ui_kit::field(ui, pick("术语风格", "Glossary"), |ui| {
                        ui_kit::text_input(
                            ui,
                            &mut self.glossary,
                            pick(
                                "可选，例如：财务报表专业术语，简洁准确",
                                "Optional, e.g. concise financial reporting terms",
                            ),
                        );
                    });
                    self.scope_and_mode_rows(ui, view, sheet_idx, rects);
                    self.skip_rows(ui);
                });

                // 3. 预检统计横幅
                self.preflight_banner(ui, en);

                // 4. 可编辑「原文 → 译文」校对列表
                if self.session.is_some() {
                    let retry_clicked = self.preview_section(ui, running, en);
                    if retry_clicked && let Err(e) = self.retry_missing() {
                        self.error = e;
                    }
                }
            });

        if self.lang != before_lang {
            self.session = None;
            self.error.clear();
        }
        if (self.scope, self.skip_codes, self.skip_rich_text) != before_collect {
            self.session = None;
            self.error.clear();
        }

        // 5. 底部常驻进度 / 错误 / 操作按钮区
        if !self.error.is_empty() {
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Error,
                pick("翻译未能完成或写入", "Translation error"),
                &self.error,
            );
        } else if let Some(hint) = &stale_hint {
            ui.add(
                egui::Label::new(
                    egui::RichText::new(hint)
                        .size(ui_kit::T_SMALL)
                        .color(crate::theme::palette().warn_fg),
                )
                .wrap(),
            );
        } else if !running && self.session.is_none() && self.lang.target_prompt_name().is_none() {
            ui.label(
                egui::RichText::new(pick("请填写自定义目标语言", "Enter a custom target language"))
                    .size(ui_kit::T_SMALL)
                    .color(crate::theme::palette().text_weak),
            );
        }

        if let Some(job) = &self.job {
            let total = job.total_batches.max(1);
            let done = job.done_batches.min(total);
            let label = if job.cancel.is_cancelled() {
                pick("正在停止翻译…", "Stopping…").to_owned()
            } else if en {
                format!("Completed batch {done}/{total}")
            } else {
                format!("已完成 {done}/{total} 批")
            };
            ui_kit::progress_bar(ui, done as f32 / total as f32, &label);
            let stoppable = !job.cancel.is_cancelled();
            ui_kit::footer(ui, |ui| {
                let stop = ui.add_enabled_ui(stoppable, |ui| {
                    ui_kit::secondary_button(ui, pick("停止翻译", "Stop"))
                });
                if stop.inner.clicked() {
                    self.stop_translation();
                }
            });
            return event;
        }

        let plan_ready = self
            .collect_cache
            .as_ref()
            .and_then(|c| c.plan.as_ref().ok())
            .is_some_and(|p| !p.is_empty());
        let lang_ready = self.lang.target_prompt_name().is_some();
        let can_start = endpoint_res.is_ok() && plan_ready && lang_ready && self.collecting.is_none();

        let has_preview = self
            .session
            .as_ref()
            .is_some_and(|s| s.translated_unique_count() > 0);

        if has_preview {
            let can_apply = self.check_can_apply(view, sheet_idx).is_ok();
            let mut retranslate = false;
            let mut apply = false;
            let mut close = false;
            ui_kit::footer_split(
                ui,
                |ui| {
                    ui.add_enabled_ui(can_start, |ui| {
                        if ui_kit::secondary_button(ui, pick("重新翻译", "Retranslate")).clicked() {
                            retranslate = true;
                        }
                    });
                },
                |ui| {
                    ui.add_enabled_ui(can_apply, |ui| {
                        if ui_kit::primary_button(ui, pick("应用译文", "Apply")).clicked() {
                            apply = true;
                        }
                    });
                    if ui_kit::secondary_button(ui, pick("取消", "Cancel")).clicked() {
                        close = true;
                    }
                },
            );
            if close {
                return TranslateEvent::Close;
            }
            if retranslate {
                if let Err(e) = self.start_translation(view, sheet_idx, rects) {
                    self.error = e;
                }
                return event;
            }
            if apply {
                match self.build_commit(view, sheet_idx) {
                    Ok(commit) => {
                        self.error.clear();
                        return TranslateEvent::Commit(commit);
                    }
                    Err(e) => self.error = e,
                }
            }
        } else {
            let (ok, cancel) = ui_kit::footer_ok_cancel(
                ui,
                pick("开始翻译", "Translate"),
                can_start,
                pick("取消", "Cancel"),
            );
            if cancel {
                return TranslateEvent::Close;
            }
            if ok && let Err(e) = self.start_translation(view, sheet_idx, rects) {
                self.error = e;
            }
        }
        event
    }

    fn language_rows(&mut self, ui: &mut egui::Ui, en: bool) {
        let src_items: Vec<(LangPreset, &str)> = LangPreset::SOURCE_PRESETS
            .iter()
            .copied()
            .map(|p| (p, if en { p.label_en() } else { p.label_zh() }))
            .collect();
        let dst_items: Vec<(LangPreset, &str)> = LangPreset::TARGET_PRESETS
            .iter()
            .copied()
            .map(|p| (p, if en { p.label_en() } else { p.label_zh() }))
            .collect();

        ui_kit::field(ui, pick("语言方向", "Languages"), |ui| {
            let _ = ui_kit::combo_box(
                ui,
                "translate_src_lang",
                &mut self.lang.source,
                &src_items,
                148.0_f32,
            );
            if ui_kit::compact_button(ui, "⇄")
                .on_hover_text(pick("互换源语言与目标语言", "Swap source and target languages"))
                .clicked()
            {
                self.lang.swap();
            }
            let _ = ui_kit::combo_box(
                ui,
                "translate_dst_lang",
                &mut self.lang.target,
                &dst_items,
                156.0_f32,
            );
        });

        if self.lang.target == LangPreset::Custom {
            ui_kit::field(ui, pick("目标语言", "Target"), |ui| {
                ui_kit::text_input(
                    ui,
                    &mut self.lang.custom_target,
                    pick("例如：葡萄牙语、越南语、泰语", "e.g. Portuguese, Vietnamese, Thai"),
                );
            });
        }
    }

    fn scope_and_mode_rows(
        &mut self,
        ui: &mut egui::Ui,
        view: &SplitView<'_>,
        sheet_idx: usize,
        rects: &[Rect],
    ) {
        let pal = crate::theme::palette();
        ui_kit::field(ui, pick("翻译范围", "Scope"), |ui| {
            if let Some(scope) = ui_kit::dialog_segmented_pills(
                ui,
                Some(self.scope),
                &[
                    (TranslateScope::Selection, pick("当前选区", "Selection")),
                    (TranslateScope::ActiveSheet, pick("当前工作表", "Active Sheet")),
                ],
            ) {
                self.scope = scope;
            }
            let caption = match self.scope {
                TranslateScope::Selection => range_caption(rects),
                TranslateScope::ActiveSheet => view
                    .book
                    .sheets
                    .get(sheet_idx)
                    .map_or_else(String::new, |s| s.name.clone()),
            };
            ui.add(
                egui::Label::new(
                    egui::RichText::new(&caption)
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                )
                .truncate(),
            )
            .on_hover_text(&caption);
        });

        ui_kit::field(ui, pick("输出方式", "Output"), |ui| {
            if let Some(mode) = ui_kit::dialog_segmented_pills(
                ui,
                Some(self.output_mode),
                &[
                    (TranslateOutputMode::InPlace, pick("原地替换", "In Place")),
                    (
                        TranslateOutputMode::AdjacentRightColumn,
                        pick("右侧对照列", "Right Column"),
                    ),
                    (
                        TranslateOutputMode::NewBilingualSheet,
                        pick("新建译文工作表", "New Sheet"),
                    ),
                ],
            ) {
                if mode != self.output_mode {
                    self.output_mode = mode;
                    if !self.user_touched_rich_opt && self.session.is_none() {
                        self.skip_rich_text = mode == TranslateOutputMode::InPlace;
                    }
                    self.error.clear();
                }
            }
        });

        if self.output_mode == TranslateOutputMode::NewBilingualSheet {
            ui_kit::field(ui, pick("新表样式", "New Sheet"), |ui| {
                if let Some(style) = ui_kit::dialog_segmented_pills(
                    ui,
                    Some(self.new_sheet_style),
                    &[
                        (
                            NewSheetStyle::TranslatedCopy,
                            pick("保留原表布局（译文副本）", "Translated Copy"),
                        ),
                        (
                            NewSheetStyle::BilingualTable,
                            pick("三列对照表", "3-Column Bilingual"),
                        ),
                    ],
                ) {
                    self.new_sheet_style = style;
                }
            });
        }
    }

    fn skip_rows(&mut self, ui: &mut egui::Ui) {
        ui_kit::field(ui, pick("智能跳过", "Smart Skip"), |ui| {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 4.0_f32;
                ui_kit::checkbox(
                    ui,
                    &mut self.skip_codes,
                    pick(
                        "跳过纯编号/代码（如 E001、SKU-123、纯符号）",
                        "Skip pure codes/IDs (e.g. E001, SKU-123, symbols)",
                    ),
                );
                let prev_rich = self.skip_rich_text;
                ui_kit::checkbox(
                    ui,
                    &mut self.skip_rich_text,
                    pick(
                        "跳过含局部富文本的单元格（保护分段样式）",
                        "Skip cells with mixed rich-text runs",
                    ),
                )
                .on_hover_text(pick(
                    "原地替换会移除单元格内的局部字体/颜色分段；使用右侧对照列或新建工作表时可取消勾选以翻译其纯文本内容。",
                    "In-place replacement clears inline text runs; uncheck in Right Column or New Sheet mode to translate their plain text.",
                ));
                if self.skip_rich_text != prev_rich {
                    self.user_touched_rich_opt = true;
                }
            });
        });
    }

    fn preflight_banner(&self, ui: &mut egui::Ui, en: bool) {
        if self.collecting.as_ref().is_some_and(|(_, j)| j.slow()) {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(pick("正在统计待翻译单元格…", "Scanning cells…"));
            });
            return;
        }
        let Some(cache) = &self.collect_cache else {
            return;
        };
        match &cache.plan {
            Err(err) => {
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Warn,
                    pick("无法准备翻译范围", "Cannot prepare translation scope"),
                    err,
                );
            }
            Ok(plan) if plan.is_empty() => {
                let skip_desc = format_skip_summary(plan.skipped, en);
                let detail = if skip_desc.is_empty() {
                    pick(
                        "当前范围内没有纯文本单元格，请调整选区或切换为「当前工作表」。",
                        "No plain text cells found in this range. Adjust selection or switch to Active Sheet.",
                    )
                    .to_owned()
                } else if en {
                    format!("Skipped: {skip_desc}")
                } else {
                    format!("已跳过：{skip_desc}")
                };
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Empty,
                    pick("没有可翻译的文本单元格", "No translatable text cells"),
                    &detail,
                );
            }
            Ok(plan) => {
                let pal = crate::theme::palette();
                let banner = format_preflight_summary(plan, en);
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(banner)
                                .size(ui_kit::T_SMALL)
                                .color(pal.text),
                        )
                        .wrap(),
                    );
                });
            }
        }
    }

    fn preview_section(&mut self, ui: &mut egui::Ui, running: bool, en: bool) -> bool {
        let mut retry_clicked = false;
        let pal = crate::theme::palette();
        let Some(session) = &mut self.session else {
            return false;
        };
        let total = session.plan.unique_texts.len();
        let done_count = session.translated_unique_count();
        let missing_count = total.saturating_sub(done_count);

        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui_kit::dialog_section_title(
                    ui,
                    pick("译文校对预览（可直接编辑）", "Review & Edit Translations"),
                );
                let stat = if en {
                    format!("{done_count}/{total} translated")
                } else {
                    format!("已译 {done_count}/{total} 条")
                };
                ui.label(
                    egui::RichText::new(stat)
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                );
                if !running && missing_count > 0 {
                    let lbl = if en {
                        format!("Retry {missing_count} Missing")
                    } else {
                        format!("重试未译项 ({missing_count})")
                    };
                    if ui_kit::compact_button(ui, &lbl).clicked() {
                        retry_clicked = true;
                    }
                }
            });

            if !session.batch_errors.is_empty() {
                let detail = session
                    .batch_errors
                    .iter()
                    .take(3)
                    .map(|(bi, msg)| {
                        if en {
                            format!("Batch {}: {msg}", bi + 1)
                        } else {
                            format!("第 {} 批：{msg}", bi + 1)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("；");
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Warn,
                    pick("部分批次未能完成（已保留其余译文）", "Some batches failed (completed items kept)"),
                    &detail,
                );
            } else if session.cancelled {
                ui.label(
                    egui::RichText::new(pick(
                        "已停止剩余批次；你可以应用当前已译内容，或点击「重试未译项」继续。",
                        "Stopped remaining batches; you can apply completed items or retry missing ones.",
                    ))
                    .size(ui_kit::T_SMALL)
                    .color(pal.text_weak),
                );
            }

            let preview_h = (ui.ctx().screen_rect().height() - 420.0_f32).clamp(96.0_f32, 220.0_f32);
            let avail_w = ui.available_width();
            let loc_w = 72.0_f32;
            let arrow_w = 18.0_f32;
            let gap = ui.spacing().item_spacing.x * 3.0_f32 + 12.0_f32;
            let half_w = ((avail_w - loc_w - arrow_w - gap) * 0.5_f32).max(90.0_f32);
            let row_h = 28.0_f32;

            let plan = Arc::clone(&session.plan);
            ui_kit::style_list_scrollbar(ui);
            egui::ScrollArea::vertical()
                .id_salt("translate_preview_rows")
                .max_height(preview_h)
                .auto_shrink([false, false])
                .show_rows(ui, row_h, total, |ui, range| {
                    ui.spacing_mut().item_spacing.y = 4.0_f32;
                    for i in range {
                        let (r, c) = plan.unique_first_cell[i];
                        let occ = plan.unique_counts[i];
                        let loc = if occ > 1 {
                            format!("{} ×{occ}", cell_name(r, c))
                        } else {
                            cell_name(r, c)
                        };
                        let orig = &plan.unique_texts[i];
                        let orig_single = orig.replace(['\r', '\n'], "↵");
                        ui.horizontal(|ui| {
                            ui.allocate_ui_with_layout(
                                egui::vec2(loc_w, 24.0_f32),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(&loc)
                                                .size(ui_kit::T_SMALL)
                                                .color(pal.text_weak),
                                        )
                                        .truncate(),
                                    );
                                },
                            );
                            ui.allocate_ui_with_layout(
                                egui::vec2(half_w, 24.0_f32),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(&orig_single).size(ui_kit::T_BODY),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(orig);
                                },
                            );
                            ui.allocate_ui_with_layout(
                                egui::vec2(arrow_w, 24.0_f32),
                                egui::Layout::centered_and_justified(egui::Direction::LeftToRight),
                                |ui| {
                                    ui.label(
                                        egui::RichText::new("→")
                                            .size(ui_kit::T_SMALL)
                                            .color(pal.text_weak),
                                    );
                                },
                            );
                            let hint = if session.present[i] {
                                ""
                            } else if running {
                                pick("翻译中…", "Translating…")
                            } else {
                                pick("未译（可手填）", "Missing (editable)")
                            };
                            let edit_id = ui.make_persistent_id(("translate_edit_row", i));
                            let old_flags = session.entry_flags(i);
                            let resp = ui_kit::text_input_sized(
                                ui,
                                Some(edit_id),
                                &mut session.edits[i],
                                hint,
                                egui::vec2(half_w, 24.0_f32),
                            );
                            if resp.changed() {
                                session.reviewed[i] = true;
                                session.present[i] =
                                    !translate_cells::is_blank_translation(&session.edits[i]);
                                let new_flags = session.entry_flags(i);
                                session.apply_flag_delta(old_flags, new_flags);
                            }
                        });
                    }
                });
        });

        retry_clicked
    }
}

fn range_caption(rects: &[Rect]) -> String {
    match rects {
        &[(r, c, rr, cc)] if (r, c) == (rr, cc) => cell_name(r, c),
        &[(r, c, rr, cc)] => crate::range_label((r, c), (rr, cc)),
        _ if is_en() => format!("{} selections", rects.len()),
        _ => format!("{} 个选区", rects.len()),
    }
}

fn format_skip_summary(s: SkipStats, en: bool) -> String {
    let parts: Vec<String> = [
        (s.formulas + s.spilled, "公式/溢出", "formulas"),
        (s.numbers_and_dates(), "数值/日期", "numbers/dates"),
        (s.bools_and_errors, "布尔/错误", "bools/errors"),
        (s.codes, "编号/代码", "codes"),
        (s.hidden_rows, "隐藏行", "hidden rows"),
        (s.rich_text, "富文本", "rich text"),
    ]
    .into_iter()
    .filter(|(n, ..)| *n > 0)
    .map(|(n, zh, eng)| {
        if en {
            format!("{n} {eng}")
        } else {
            format!("{n} 个{zh}")
        }
    })
    .collect();
    parts.join(if en { ", " } else { "、" })
}

fn format_preflight_summary(plan: &TranslateCollectPlan, en: bool) -> String {
    let cells = plan.cell_count();
    let unique = plan.unique_count();
    let batches = plan.batch_count();
    let skip_str = format_skip_summary(plan.skipped, en);
    if en {
        if skip_str.is_empty() {
            format!("Will translate {cells} cells ({unique} unique texts in {batches} batch(es))")
        } else {
            format!(
                "Will translate {cells} cells ({unique} unique texts in {batches} batch(es)); skipped {skip_str}"
            )
        }
    } else if skip_str.is_empty() {
        format!("将翻译 {cells} 个单元格（去重后 {unique} 条唯一文本，分 {batches} 批）")
    } else {
        format!(
            "将翻译 {cells} 个单元格（去重后 {unique} 条唯一文本，分 {batches} 批）；已跳过 {skip_str}"
        )
    }
}

#[cfg(test)]
impl TranslatePanel {
    pub(super) fn settle_collect(&mut self, view: &SplitView<'_>, sheet_idx: usize, rects: &[Rect]) {
        let start = std::time::Instant::now();
        loop {
            self.refresh_collect(view, sheet_idx, rects);
            if self.collecting.is_none() {
                return;
            }
            assert!(start.elapsed().as_secs() < 30, "翻译范围收集超时");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    pub(super) fn wait_translation(&mut self) {
        let start = std::time::Instant::now();
        loop {
            self.poll_translation_job();
            if self.job.is_none() {
                return;
            }
            assert!(start.elapsed().as_secs() < 30, "翻译后台任务超时");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    pub(super) fn set_preview_edit(&mut self, unique_idx: usize, text: impl Into<String>) {
        let s = self.session.as_mut().expect("session must exist");
        let val = text.into();
        s.reviewed[unique_idx] = true;
        s.set_entry(unique_idx, !translate_cells::is_blank_translation(&val), val);
    }

    pub(super) fn build_commit_calls(&self) -> usize {
        self.build_commit_calls.get()
    }

    pub(super) fn translated_unique_count(&self) -> usize {
        self.session
            .as_ref()
            .map_or(0, TranslationSession::translated_unique_count)
    }

    pub(super) fn batch_error_count(&self) -> usize {
        self.session.as_ref().map_or(0, |s| s.batch_errors.len())
    }

    pub(super) fn is_running(&self) -> bool {
        self.job.is_some()
    }
}

#[cfg(test)]
#[test]
fn preview_aba_retries_cancelled_translation_collection() {
    let env = crate::test_env::TestEnv::new("preview-retry");
    let _display_guard = env.chinese_controls();

    env.sc("SC_AUTO_SHARE", "0");
    let ctx = eframe::egui::Context::default();
    let mk = || {
        let mut a = crate::SheetApp::new_with_context(&ctx, None);
        a.workspace.detached_canvas = false;
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.app.autosave = false;
        a.doc.collab.auto_share = false;
        a
    };
    use sheetcore::{Cell, Value};

    let text = |s: &str| Cell {
        value: Value::text(s),
        formula: None,
    };
    let mut a = mk();
    for r in 0..5000 {
        a.wb.sheet_mut(0).set(r, 0, text("sample text"));
    }
    let v = a.split_view();
    let rects = [(0, 0, 4999, 0)];
    let mut p = TranslatePanel::new(a.wb.sheet(0).identity, AiConfig::default());
    let key = p.collect_key(&v, 0, &rects).unwrap();
    let opts = p.options();
    let book = a.wb.clone();
    let (tx, rx) = mpsc::channel();
    let job = SplitJob::spawn(move |ctl| {
        rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        translate_cells::collect_translation_plan(
            &book.sheets[0],
            &book.styles,
            &rects,
            &opts,
            &|| ctl.is_cancelled(),
        )
    });
    p.collecting = Some((key, job));
    p.skip_codes = false;
    p.refresh_collect(&v, 0, &rects);
    p.skip_codes = true;
    p.refresh_collect(&v, 0, &rects);
    tx.send(()).unwrap();
    p.settle_collect(&v, 0, &rects);
    for _ in 0..10 {
        p.refresh_collect(&v, 0, &rects);
    }

    assert!(p.collecting.is_none());
    let original = p
        .collect_cache
        .as_ref()
        .unwrap()
        .plan
        .as_ref()
        .unwrap()
        .clone();
    assert_eq!(original.targets.len(), 5000);
    assert_eq!(original.unique_texts.len(), 1);
    for skip in [false, true] {
        p.skip_codes = skip;
        p.settle_collect(&v, 0, &rects);
        let ready = p.collect_cache.as_ref().unwrap().plan.as_ref().unwrap();
        assert_eq!(ready.targets.len(), 5000);
        assert_eq!(ready.unique_texts, original.unique_texts);
    }
    assert!(p.job.is_none());
    assert_eq!(a.undo.depth(), (0, 0));
}

#[cfg(test)]
mod translate_handoff {
    use super::*;
    use crate::SheetApp;
    use eframe::egui;
    use egui::{Event as E, Pos2};

    fn base(ctx: &egui::Context) -> Box<SheetApp> {
        let mut a = SheetApp::new_with_context(ctx, None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.doc.collab.auto_share = false;
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        a.app.prefs.user_name = "测试甲".into();
        a.app.my_name = "测试甲".into();
        a.app.prefs.name_onboarded = true;
        a
    }
    fn frame(a: &mut SheetApp, ctx: &egui::Context, mode: u8, events: Vec<E>) -> egui::FullOutput {
        let mut f = eframe::Frame::_new_kittest();
        let modifiers = events
            .iter()
            .find_map(|e| match e {
                E::PointerButton { modifiers, .. } | E::Key { modifiers, .. } => Some(*modifiers),
                _ => None,
            })
            .unwrap_or_default();
        ctx.run(
            egui::RawInput {
                modifiers,
                events,
                screen_rect: Some(egui::Rect::from_min_size(
                    Pos2::ZERO,
                    egui::vec2(2040., 1520.),
                )),
                ..Default::default()
            },
            |ctx| {
                assert_eq!(mode, 2);
                eframe::App::update(a, ctx, &mut f);
            },
        )
    }
    fn click(a: &mut SheetApp, ctx: &egui::Context, mode: u8, s: &str) -> Option<egui::FullOutput> {
        for _ in 0..4 {
            let _ = frame(a, ctx, mode, vec![]);
        }
        let mut out = frame(a, ctx, mode, vec![]);
        let nodes = &out.platform_output.accesskit_update.as_ref().unwrap().nodes;
        let names = nodes
            .iter()
            .filter_map(|(_, n)| n.label())
            .filter(|s| {
                s.contains("删除") || s.contains("选项") || s.contains("上移") || s.contains("插入")
            })
            .collect::<Vec<_>>();
        let _ = names;
        let pos = out
            .platform_output
            .accesskit_update
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .find_map(|(_, n)| {
                if n.label() == Some(s) {
                    n.bounds()
                        .map(|b| egui::pos2((b.x0 + b.x1) as f32 / 2., (b.y0 + b.y1) as f32 / 2.))
                } else {
                    None
                }
            })
            .or_else(|| {
                out.shapes.iter().find_map(|v| match &v.shape {
                    egui::Shape::Text(t) if t.galley.text() == s => {
                        Some(t.galley.rect.translate(t.pos.to_vec2()).center())
                    }
                    _ => None,
                })
            })?;
        let _ = frame(a, ctx, mode, vec![E::PointerMoved(pos)]);
        for pressed in [true, false] {
            out = frame(
                a,
                ctx,
                mode,
                vec![
                    E::PointerMoved(pos),
                    E::PointerButton {
                        pressed,
                        pos,
                        button: egui::PointerButton::Primary,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        Some(out)
    }

    fn text(s: &str) -> sheetcore::Cell {
        sheetcore::Cell {
            value: sheetcore::Value::text(s),
            formula: None,
        }
    }
    fn settle(a: &mut SheetApp, c: &egui::Context, n: usize) {
        for _ in 0..n {
            let _ = frame(a, c, 2, vec![]);
        }
    }
    fn labels(out: &egui::FullOutput) -> Vec<String> {
        out.shapes
            .iter()
            .filter_map(|x| match &x.shape {
                egui::Shape::Text(t) => Some(t.galley.text().to_owned()),
                _ => None,
            })
            .filter(|s| {
                s.contains("翻译")
                    || s.contains("译文")
                    || s.contains("Alpha")
                    || s.contains("Beta")
                    || s.contains("设置…")
                    || s == "收起"
                    || s == "A1"
                    || s == "B1"
            })
            .collect()
    }
    fn panel(a: &mut SheetApp) -> &mut TranslatePanel {
        a.dialogs
            .data
            .wps_data_dialog
            .as_mut()
            .unwrap()
            .translate
            .as_mut()
            .unwrap()
            .as_mut()
    }
    #[test]
    fn reviewed_entry_and_visible_range_own_the_commit() {
        let env = crate::test_env::TestEnv::new("qctransind");
        let _display_guard = env.chinese_controls();
        env.sc("SC_AUTO_SHARE", "0");

        use sheetcore::Value;
        for mode in ["pending", "direct", "change", "unchanged", "no_edit"] {
            let mut expected = String::from("本地译文");
            let c = egui::Context::default();
            c.enable_accesskit();
            let mut a = base(&c);
            a.ai.cfg = AiConfig::default();
            a.app.prefs.autorecover = false;
            let sh = a.wb.sheet_mut(0);
            sh.set(0, 0, text("Alpha data"));
            sh.set(0, 1, text("Beta data"));
            a.sel = (0, 0);
            a.sel_end = a.sel;
            settle(&mut a, &c, 6);
            a.open_data_tool("TranslateCells");
            let mut d = a.dialogs.data.wps_data_dialog.take().unwrap();
            let p = d.translate.as_mut().unwrap();
            p.skip_codes = false;
            p.settle_collect(&a.split_view(), 0, &a.sel_rects());
            let plan = p
                .collect_cache
                .as_ref()
                .unwrap()
                .plan
                .as_ref()
                .unwrap()
                .clone();
            p.session = Some(TranslationSession::new(
                SheetTranslateStamp::capture(a.wb.sheet(0)),
                a.sel_rects().into(),
                plan,
                p.lang.clone(),
                1,
            ));
            let (tx, rx) = mpsc::channel();
            p.job = Some(TranslateJob {
                cancel: CancelToken::new(),
                rx,
                total_batches: 1,
                done_batches: 0,
            });
            a.dialogs.data.wps_data_dialog = Some(d);
            settle(&mut a, &c, 10);
            println!(
                "mode={mode} initial={:?}",
                labels(&frame(&mut a, &c, 2, vec![]))
            );
            let mut edit = |a: &mut SheetApp, label: &str| {
                let touched = click(a, &c, 2, label).is_some();
                let _ = frame(a, &c, 2, vec![E::Text("人工校对".into())]);
                settle(a, &c, 3);

                assert!(touched);
                expected = panel(a).session.as_ref().unwrap().edits[0].clone();
                assert!(expected.contains("人工校对"));
            };
            if mode == "pending" {
                edit(&mut a, "翻译中…");
            }
            tx.send(BatchUpdate::BatchDone {
                batch_index: 0,
                unique_indices: vec![0],
                translations: vec![Some("本地译文".into())],
                missing_count: 0,
                error: None,
            })
            .unwrap();
            tx.send(BatchUpdate::Finished { cancelled: false }).unwrap();
            settle(&mut a, &c, 10);
            if mode == "direct" {
                edit(&mut a, "本地译文");
            }
            if mode == "change" || mode == "unchanged" {
                let opened = click(&mut a, &c, 2, "打开 AI 设置…").is_some()
                    || click(&mut a, &c, 2, "AI 设置…").is_some();
                settle(&mut a, &c, 8);
                let suspended = !a.data_tool_modal_open();
                let settings = a.ai.settings_open;
                if mode == "change" {
                    let pos = a.interaction.last_pane
                        + egui::vec2(
                            crate::HEAD_W + a.wb.sheet(0).cols.pos(1) + 14.,
                            crate::HEAD_H + 10.,
                        );
                    let _ = frame(&mut a, &c, 2, vec![E::PointerMoved(pos)]);
                    for pressed in [true, false] {
                        let _ = frame(
                            &mut a,
                            &c,
                            2,
                            vec![E::PointerButton {
                                pos,
                                button: egui::PointerButton::Primary,
                                pressed,
                                modifiers: Default::default(),
                            }],
                        );
                    }
                }
                settle(&mut a, &c, 5);
                let close = click(&mut a, &c, 2, "收起").is_some();
                settle(&mut a, &c, 15);
                assert!(opened && suspended && settings && close && !a.ai.settings_open);
                assert_eq!(a.sel, if mode == "change" { (0, 1) } else { (0, 0) });
            }
            let drawn = labels(&frame(&mut a, &c, 2, vec![]));
            let range = drawn.iter().position(|s| s == "翻译范围").unwrap();
            assert_eq!(
                drawn[range + 1],
                "A1",
                "range must match the still-active A1 session {drawn:?}"
            );
            {
                let p = panel(&mut a);
                let current = p.session.as_ref().unwrap();
                assert_eq!(current.plan.unique_texts, ["Alpha data"]);
                assert_eq!(current.edits[0], expected);
                assert_eq!(
                    p.collect_cache
                        .as_ref()
                        .unwrap()
                        .plan
                        .as_ref()
                        .unwrap()
                        .unique_texts,
                    current.plan.unique_texts
                );
                assert!(p.job.is_none());
            }
            assert_eq!(a.undo.depth(), (0, 0));
            let apply = click(&mut a, &c, 2, "应用译文").is_some();
            settle(&mut a, &c, 5);
            let file = env.path(&format!("trans-{mode}.xlsx"));
            sheetcore::xlsx::save_atomic(&file, &a.wb).unwrap();
            let w = sheetcore::xlsx::load(&file).unwrap();
            let v = [w.sheet(0).value(0, 0), w.sheet(0).value(0, 1)];
            assert!(apply && a.dialogs.data.wps_data_dialog.is_none());
            assert_eq!(a.undo.depth(), (1, 0));
            assert_eq!(
                v,
                [Value::text(expected.as_str()), Value::text("Beta data")],
                "{mode}"
            );
            a.do_undo(false);
            assert_eq!(a.wb.sheet(0).value(0, 0), Value::text("Alpha data"));
            a.do_undo(true);
            assert_eq!(a.wb.sheet(0).value(0, 0), v[0]);
            assert_eq!(a.wb.sheet(0).value(0, 1), v[1]);
        }
    }
}

#[cfg(test)]
mod m5p2b_calc;
