//! UI-22 命令搜索：把功能区里所有可执行控件摊平成一张表，按名称/路径过滤后执行。
//! 不另建命令清单，避免和 customUI.xml 漂移。

use std::collections::HashMap;

use crate::ribbon::{Menu, MenuNode, Node};
use crate::ui_icons::Icon;
use crate::SheetApp;

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub action: String,
    pub ctl_id: String,
    pub label: String,
    pub group: String,
    pub tab: String,
    pub icon: Option<Icon>,
    pub shortcut: String,
    pub order: usize,
    pub enabled: bool,
    pub disabled_tip: Option<String>,
}

impl AsRef<str> for Entry {
    /// 使用频率按 action 记，不按显示名（改名不丢历史）
    fn as_ref(&self) -> &str {
        &self.action
    }
}

impl Entry {
    pub fn path(&self) -> String {
        format!("{} › {}", self.tab, self.group)
    }
    pub fn haystack(&self) -> String {
        format!("{} {} {} {}", self.label, self.action, self.group, self.tab)
    }
}

pub fn entries(app: &SheetApp) -> Vec<Entry> {
    let mut out = Vec::new();
    // 先遍历主功能区可见页签（开始/插入/页面布局/公式/数据/审阅/视图/帮助），再遍历 TabFile 与上下文页签
    for tab in app.chrome.ribbon.tabs.iter().filter(|t| t.id != "TabFile") {
        let t_lbl = crate::i18n::tr_ribbon_label(&tab.id, &tab.label, false);
        for g in &tab.groups {
            let g_lbl = crate::i18n::tr_ribbon_label(&g.id, &g.label, false);
            for n in &g.children {
                walk(app, n, t_lbl, g_lbl, &mut out);
            }
        }
    }
    for tab in app.chrome.ribbon.tabs.iter().filter(|t| t.id == "TabFile") {
        let t_lbl = crate::i18n::tr_ribbon_label(&tab.id, &tab.label, false);
        for g in &tab.groups {
            let g_lbl = crate::i18n::tr_ribbon_label(&g.id, &g.label, false);
            for n in &g.children {
                walk(app, n, t_lbl, g_lbl, &mut out);
            }
        }
    }
    for ctx_tab in &app.chrome.ribbon.context {
        if !crate::ribbon::ui::context_tab_visible(app, ctx_tab.set_id.as_str()) {
            continue;
        }
        let t_lbl = crate::i18n::tr_ribbon_label(&ctx_tab.tab.id, &ctx_tab.tab.label, false);
        for g in &ctx_tab.tab.groups {
            let g_lbl = crate::i18n::tr_ribbon_label(&g.id, &g.label, false);
            for n in &g.children {
                walk(app, n, t_lbl, g_lbl, &mut out);
            }
        }
    }
    // 同一动作只留第一条（功能区里可能有重复入口）
    let mut seen = std::collections::HashSet::new();
    out.retain(|e| seen.insert(e.action.clone()));
    for (idx, e) in out.iter_mut().enumerate() {
        e.order = idx;
    }
    out
}

fn walk(app: &SheetApp, n: &Node, tab: &str, group: &str, out: &mut Vec<Entry>) {
    match n {
        Node::Button(c) | Node::Toggle(c) => push(app, c, tab, group, out),
        Node::Split { ctl, menu } => {
            if ctl.on_action.is_some() {
                push(app, ctl, tab, group, out);
            }
            walk_menu_items(app, &menu.items, tab, group, out);
        }
        Node::Menu(m) => menu(app, m, tab, group, out),
        Node::DropDown { ctl, .. }
        | Node::Gallery { ctl, .. }
        | Node::ComboBox { ctl, .. }
        | Node::Slider { ctl, .. }
        | Node::EditBox { ctl, .. } => {
            if ctl.on_action.is_some() {
                push(app, ctl, tab, group, out);
            }
        }
        Node::Box { children, .. } => {
            for c in children {
                walk(app, c, tab, group, out);
            }
        }
        _ => {}
    }
}

fn walk_menu_items(
    app: &SheetApp,
    items: &[MenuNode],
    tab: &str,
    group: &str,
    out: &mut Vec<Entry>,
) {
    for it in items {
        match it {
            MenuNode::Button(c) | MenuNode::Toggle(c) => push(app, c, tab, group, out),
            MenuNode::Menu(sub) => menu(app, sub, tab, group, out),
            MenuNode::Separator => {}
        }
    }
}

fn menu(app: &SheetApp, m: &Menu, tab: &str, group: &str, out: &mut Vec<Entry>) {
    // 跳过无实际执行动作的父级菜单容器（消除 24 项点选后报“未接入”的空壳条目），
    // 直接展开其下属所有可执行子命令。
    if m.items.is_empty() && m.ctl.on_action.is_some() {
        push(app, &m.ctl, tab, group, out);
    }
    walk_menu_items(app, &m.items, tab, group, out);
}

fn fallback_label_from_tip(tip: &str) -> String {
    let t = tip.trim();
    // 去掉快捷键括号说明（如 "加粗（Ctrl+B）" -> "加粗"）
    let clean = t
        .split_once('（')
        .or_else(|| t.split_once('('))
        .map(|(head, _)| head.trim())
        .unwrap_or(t);
    clean.to_string()
}

fn push(app: &SheetApp, c: &crate::ribbon::Ctl, tab: &str, group: &str, out: &mut Vec<Entry>) {
    let st = app.ctl_state(&c.id);
    if !st.visible {
        return;
    }
    let label = if let Some(l) = st.label.as_deref().filter(|s| !s.trim().is_empty()) {
        crate::i18n::tr_dynamic_label(l)
    } else if let Some(l) = c.label.as_deref().filter(|s| !s.trim().is_empty()) {
        crate::i18n::tr_ribbon_label(&c.id, l, false).replace('\n', " ")
    } else if let Some(t) = c.screentip.as_deref() {
        fallback_label_from_tip(crate::i18n::tr_ribbon_tip(t))
    } else {
        String::new()
    };
    if label.trim().is_empty() {
        return;
    }
    let action = c.action();
    // 排除需配合输入值才能生效的非无参组合框伪命令（点击后无行为）
    if action.is_empty() || matches!(action, "FontApply" | "FontSizeApply" | "NumberFormatApply") {
        return;
    }
    let icon = c.image.as_deref().and_then(crate::ribbon::ui::icon_of);
    let shortcut = crate::command::shortcut_for_action(action).unwrap_or_default();
    let action_st = if action == c.id {
        None
    } else {
        Some(app.ctl_state(action))
    };
    let enabled = st.enabled && action_st.as_ref().is_none_or(|a| a.enabled);
    let disabled_tip = if enabled {
        None
    } else {
        st.tip
            .clone()
            .or_else(|| action_st.and_then(|a| a.tip))
    };
    let order = out.len();
    out.push(Entry {
        action: action.to_string(),
        ctl_id: c.id.clone(),
        label,
        group: group.to_string(),
        tab: tab.to_string(),
        icon,
        shortcut,
        order,
        enabled,
        disabled_tip,
    });
}

/// 命令面板相关性排序：精确标签 > 前缀标签 > 标签包含 > 路径/动作包含，同档按历史使用次数降序，再按功能区自然顺序。
pub fn rank_entries(entries: &mut [Entry], query: &str, usage: &HashMap<String, u32>) {
    let q = query.trim().to_lowercase();
    let match_tier = |e: &Entry| -> u8 {
        if q.is_empty() {
            return 0;
        }
        let lbl = e.label.to_lowercase();
        if lbl == q {
            0
        } else if lbl.starts_with(&q) {
            1
        } else if lbl.contains(&q) {
            2
        } else {
            3
        }
    };
    entries.sort_by(|a, b| {
        let ta = match_tier(a);
        let tb = match_tier(b);
        let ua = usage.get(&a.action).copied().unwrap_or(0);
        let ub = usage.get(&b.action).copied().unwrap_or(0);
        ta.cmp(&tb)
            .then_with(|| ub.cmp(&ua))
            .then_with(|| a.order.cmp(&b.order))
    });
}

/// 过滤：空格分词，全部命中才算（中文按子串，英文不区分大小写）。
pub fn filter(entries: &[Entry], query: &str) -> Vec<Entry> {
    let terms: Vec<String> = query
        .split_whitespace()
        .map(|t| t.to_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    entries
        .iter()
        .filter(|e| {
            let hay = e.haystack().to_lowercase();
            terms.iter().all(|t| hay.contains(t))
        })
        .cloned()
        .collect()
}

/// 方向键移动命中下标：空结果固定在 0，越界钳制，不环绕。
pub fn step_index(current: usize, len: usize, delta: isize) -> usize {
    if len == 0 {
        return 0;
    }
    (current as isize + delta).clamp(0, len as isize - 1) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<Entry> {
        vec![
            Entry { action: "Bold".into(), ctl_id: "Bold".into(), label: "加粗".into(), group: "字体".into(), tab: "开始".into(), icon: None, shortcut: "Ctrl+B".into(), order: 0, enabled: true, disabled_tip: None },
            Entry { action: "CenterAlign".into(), ctl_id: "CenterAlign".into(), label: "居中".into(), group: "对齐方式".into(), tab: "开始".into(), icon: None, shortcut: String::new(), order: 1, enabled: true, disabled_tip: None },
            Entry { action: "FreezePanes".into(), ctl_id: "FreezePanes".into(), label: "冻结窗格".into(), group: "窗口".into(), tab: "视图".into(), icon: None, shortcut: String::new(), order: 2, enabled: true, disabled_tip: None },
        ]
    }

    #[test]
    fn filters_by_label_path_and_action() {
        assert_eq!(filter(&sample(), "加粗").len(), 1);
        assert_eq!(filter(&sample(), "开始 居中")[0].action, "CenterAlign");
        assert_eq!(filter(&sample(), "freeze")[0].label, "冻结窗格");
        assert_eq!(filter(&sample(), "视图 窗口").len(), 1);
        assert_eq!(filter(&sample(), "").len(), 3);
        assert!(filter(&sample(), "不存在").is_empty());
    }

    #[test]
    fn arrow_index_clamps_and_empty_stays_zero() {
        assert_eq!(step_index(0, 4, 1), 1);
        assert_eq!(step_index(0, 4, -1), 0);
        assert_eq!(step_index(3, 4, 1), 3);
        assert_eq!(step_index(0, 0, 1), 0);
        assert_eq!(step_index(0, 0, -1), 0);
    }
}
