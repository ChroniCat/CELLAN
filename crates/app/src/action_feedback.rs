//! 操作反馈：判断一条状态消息说的是「做成了」「没做成」还是「出错了」，并决定是否在表格上方弹出提示。
//!
//! 状态栏只适合放不打断人的信息。用户点了命令却没有得到结果时，提示要出现在视线内，
//! 同一条提示连续触发也要重新出现，否则看起来就是「点了没反应」。

use crate::app_state::{AppRuntimeState, StatusLevel};

/// 操作之后这么久内出现的提醒，才认为是这次操作引起的。协作、自动恢复等后台消息留在状态栏。
const WARN_FOLLOWS_INPUT_SECS: f64 = 5.0;
/// 打开、导出等后台任务可能过一阵才失败，给错误更长的归因时间。
const ERROR_FOLLOWS_INPUT_SECS: f64 = 60.0;

/// 操作确实失败，优先于其他判断。
const FAILED: &[&str] = &["失败", "异常", "冲突", "损坏"];

/// 条件不满足而没有执行。即使带「无法」，也不是程序出错。
const NOT_ALLOWED: &[&str] = &[
    "受保护", "保护未允许", "隐藏行", "边界", "太小", "太大", "过大", "过多", "超过", "超出", "上限", "至少", "没有",
    "不能", "不支持", "不允许", "不可", "暂未支持", "请先", "先选中", "先保存", "先切换", "先把", "才能", "锁定",
];

const ERRORS: &[&str] = &["错误", "无法"];

const NOT_DONE: &[&str] = &[
    "找不到", "没找到", "中断", "警告", "拒绝", "无效", "未能", "未写入", "未执行", "未完成", "未发出", "尚未",
    "未连接", "意外", "超时", "断开", "失效", "已撤回", "已停止", "已丢弃", "不存在", "不为空", "为空", "是空的",
    "已改变", "已变更", "已更改", "已变化", "已发生变化", "版本较旧", "旧版本", "正忙", "请重新", "重试", "稍后再",
    "稍候再", "请稍后", "请等待", "后再", "请选择", "请选中", "请选定", "请完成", "请缩小", "请分批", "请分组",
    "请改用", "请使用", "请通过", "请检查", "请输入有效", "请输入终止值", "请升级", "请在表格的数据区域", "必须",
    "须保留", "仅支持", "仅保留在本机", "只能", "再点一次", "，已取消", "不给整块", "不复制", "要写正整数",
];

/// 本身就是说明、进度或正常结束，不是对操作的拒绝。
const NEUTRAL_PREFIX: &[&str] = &[
    "正在等待", "正在准备", "正在请求", "正在查找", "正在识别", "松开鼠标", "格式刷（", "格式刷已取消", "点选引用",
    "请在表格中拖选", "确认汇总区域", "绘制「", "合并仅保留", "跨越合并每行仅保留", "等待", "手动计算", "计算选项",
    "切换文档，", "文档已切换，", "重算结果已过期", "签名已取消", "即将应用", "此笔协作编辑已排队", "编辑已排队",
    "此工作簿有待主持人确认", "历史快照已写回", "外部链接已自动", "所有已打开工作簿均已",
];

/// 操作有效但结果是「什么也没变」。级别只是提示，仍要让用户看到。
const NOTHING_CHANGED: &[&str] = &[
    "没有", "没找到", "无变化", "无需", "均已展开", "均已折叠", "已处于", "未改变", "未修改", "不在",
    "已是最新", "命中 0 处", "已经是", "未分组",
];

/// 去掉「」和引号里的名称，避免工作表名、文件名影响判断。
fn without_quoted_names(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut close: Option<char> = None;
    for ch in text.chars() {
        match close {
            Some(end) if ch == end => close = None,
            Some(_) => {}
            None => match ch {
                '「' => close = Some('」'),
                '“' => close = Some('”'),
                _ => out.push(ch),
            },
        }
    }
    // 引号不成对时按原文判断，不能把后半句丢掉。
    if close.is_some() { text.to_string() } else { out }
}

fn has(text: &str, words: &[&str]) -> bool {
    words.iter().any(|word| text.contains(word))
}

/// 未显式指定级别的消息，按句式判断严重级别。新代码请用 `set_status_warn` / `set_status_error`。
pub(crate) fn classify(raw: &str) -> StatusLevel {
    let text = without_quoted_names(raw.trim());
    // 协作者的结构改动会清空本机撤销记录，需要提醒。
    if text.contains("撤销记录已清空") {
        return StatusLevel::Warn;
    }
    if NEUTRAL_PREFIX.iter().any(|p| raw.trim().starts_with(p) || text.starts_with(p)) {
        return StatusLevel::Info;
    }
    let done = text.starts_with('已')
        && !["已到达", "已选中多类"].iter().any(|p| text.starts_with(p));
    if done {
        return if has(&text, &["没有加上", "未能", "失败"]) { StatusLevel::Warn } else { StatusLevel::Info };
    }
    if text.starts_with("正在") && !has(&text, &["后再", "稍后", "后重算", "已取消", "已停止", "失败"]) {
        return StatusLevel::Info;
    }
    if has(&text, FAILED) {
        StatusLevel::Error
    } else if has(&text, NOT_ALLOWED) {
        StatusLevel::Warn
    } else if has(&text, ERRORS) {
        StatusLevel::Error
    } else if has(&text, NOT_DONE) {
        StatusLevel::Warn
    } else {
        StatusLevel::Info
    }
}

fn is_nothing_changed(raw: &str) -> bool {
    let text = without_quoted_names(raw.trim());
    !text.starts_with("正在") && has(&text, NOTHING_CHANGED)
}

/// 提示上的下一步按钮，点击后执行功能区里已有的命令，不新增写入入口。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NextStep {
    pub(crate) label: (&'static str, &'static str),
    pub(crate) command: &'static str,
}

const UNPROTECT: NextStep = NextStep { label: ("撤销保护…", "Unprotect…"), command: "ProtectSheet" };
const CLEAR_FILTER: NextStep = NextStep { label: ("清除筛选", "Clear Filter"), command: "FilterClear" };

/// 只有当前工作表确实处于对应状态时才给出按钮，避免出现点了没用的按钮。
pub(crate) fn next_step(raw: &str, sheet: &sheetcore::Sheet) -> Option<NextStep> {
    let text = without_quoted_names(raw);
    // 工作簿结构保护不归这里解除，不能混为一谈。
    let sheet_protected = ["工作表受保护", "工作表已受保护", "工作表保护未允许"];
    if sheet.protection.is_some() && has(&text, &sheet_protected) {
        return Some(UNPROTECT);
    }
    let filter_blocks = text.contains("清除筛选") || text.contains("取消筛选") || text.contains("由筛选隐藏");
    (filter_blocks && !sheet.hidden_rows.is_empty()).then_some(CLEAR_FILTER)
}

/// 一条要在表格上方弹出的提示。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Notice {
    pub(crate) text: String,
    pub(crate) level: StatusLevel,
}

impl Notice {
    /// 越长、越严重的提示停留越久。
    pub(crate) fn seconds(&self, has_next_step: bool) -> f32 {
        let base = match self.level {
            StatusLevel::Info => 2.5,
            StatusLevel::Warn => 4.0,
            StatusLevel::Error => 6.0,
        };
        let reading = self.text.chars().count().saturating_sub(16) as f32 * 0.08;
        (base + reading + if has_next_step { 2.0 } else { 0.0 }).min(10.0)
    }
}

/// 跟踪「用户操作 → 状态消息」，判断哪些消息需要弹出。
#[derive(Clone, Debug, Default)]
pub(crate) struct FeedbackTracker {
    last_input_at: Option<f64>,
    /// 观察到新消息，但还没决定是否弹出。
    pending: bool,
    /// 上次看到的状态文本所在地址。文本相同而地址变了，说明又写入了一次同样的消息。
    text_ptr: usize,
}

impl FeedbackTracker {
    pub(crate) fn note_input(&mut self, now: f64) {
        self.last_input_at = Some(now);
    }

    pub(crate) fn note_new_message(&mut self) {
        self.pending = true;
    }
}

impl AppRuntimeState {
    /// 帧末调用：返回本帧需要弹出的提示。
    pub(crate) fn take_action_notice(&mut self, current: &str, now: f64) -> Option<Notice> {
        let level = self.observe_status_text(current, now);
        let ptr = current.as_ptr() as usize;
        let rewritten = ptr != self.feedback.text_ptr;
        self.feedback.text_ptr = ptr;
        let input_at = self.feedback.last_input_at;
        // 必须在上次显示之后又有新操作。每帧重写同一条消息的调用方不会让提示一直重来。
        if !self.feedback.pending && rewritten && input_at.is_some_and(|t| t > self.status_at) {
            self.status_at = now;
            self.feedback.pending = true;
        }
        if !std::mem::take(&mut self.feedback.pending) {
            return None;
        }
        let since_input = now - input_at?;
        let due = match level {
            StatusLevel::Error => since_input <= ERROR_FOLLOWS_INPUT_SECS,
            StatusLevel::Warn => since_input <= WARN_FOLLOWS_INPUT_SECS,
            StatusLevel::Info => since_input <= WARN_FOLLOWS_INPUT_SECS && is_nothing_changed(current),
        };
        due.then(|| Notice { text: current.trim().to_string(), level })
    }
}

/// 计算 `set_notice` 为同一顶部横幅生成的等效状态栏文本。
pub(crate) fn banner_status_text(title: &str, detail: &str) -> String {
    let title = title.trim();
    let detail = detail.trim();
    if detail.is_empty() {
        title.to_string()
    } else if title.ends_with("保存失败") {
        let stripped = detail
            .strip_prefix("保存失败：")
            .or_else(|| detail.strip_prefix("保存失败:"))
            .map(str::trim)
            .unwrap_or(detail);
        if stripped.is_empty() {
            title.to_string()
        } else {
            format!("{title}：{stripped}")
        }
    } else if detail.starts_with(title) {
        detail.to_string()
    } else {
        format!("{title}：{detail}")
    }
}

/// 判断状态消息是否与当前可见的顶部常驻横幅内容一致（避免重复弹出浮窗或在状态栏渲染第三份长文）。
pub(crate) fn matches_notice_banner(text: &str, title: &str, detail: &str) -> bool {
    let msg = text.trim();
    if msg.is_empty() {
        return false;
    }
    let title = title.trim();
    let detail = detail.trim();
    if (!title.is_empty() && msg == title) || (!detail.is_empty() && msg == detail) {
        return true;
    }
    let combined = banner_status_text(title, detail);
    if !combined.is_empty() && msg == combined {
        return true;
    }
    if !title.is_empty()
        && !detail.is_empty()
        && let Some(rest) = msg
            .strip_prefix(title)
            .and_then(|s| s.strip_prefix('：').or_else(|| s.strip_prefix(':')))
    {
        let rest = rest.trim();
        if rest == detail {
            return true;
        }
        if title.ends_with("保存失败") {
            let stripped = detail
                .strip_prefix("保存失败：")
                .or_else(|| detail.strip_prefix("保存失败:"))
                .map(str::trim)
                .unwrap_or(detail);
            if rest == stripped {
                return true;
            }
        }
    }
    false
}

/// 点击、按键、输入和粘贴算一次操作。移动鼠标和滚动不算。
/// 快捷键处理后会从 `events` 里移除，因此还要看未经改动的 `raw`，否则 Delete、Ctrl+V 等都会漏掉。
pub(crate) fn has_user_action(input: &eframe::egui::InputState) -> bool {
    use eframe::egui;
    input.raw.events.iter().chain(&input.events).any(|event| {
        matches!(
            event,
            egui::Event::PointerButton { pressed: true, .. }
                | egui::Event::Key { pressed: true, .. }
                | egui::Event::Text(_)
                | egui::Event::Paste(_)
                | egui::Event::Copy
                | egui::Event::Cut
        )
    })
}

#[cfg(test)]
#[path = "action_feedback_tests.rs"]
mod tests;

#[cfg(test)]
mod m5p2c_n1183;

#[cfg(test)]
mod m5p2c_n1214;
