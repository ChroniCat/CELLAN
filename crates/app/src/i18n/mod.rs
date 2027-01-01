//! 应用界面多语言支持（简体中文 / English / 跟随系统）。
//!
//! 遵循与 `theme.rs` 一致的轻量全局状态模式：
//! - 生产环境通过全局原子槽保存当前生效语言，不侵入数百处渲染函数签名；
//! - 测试环境采用线程局部存储并默认固定为简体中文，确保并行单测互不干扰且既有断言零回归；
//! - 支持 `SC_LANG=en|zh` 环境变量覆盖，便于回归测试与英文截图验收。

mod ribbon_dict;
mod status_dict;
mod ui_dict;

use std::collections::HashMap;
#[cfg(not(test))]
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum AppLang {
    #[default]
    Auto = 0,
    ZhCn = 1,
    EnUs = 2,
}

impl AppLang {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::ZhCn,
            2 => Self::EnUs,
            _ => Self::Auto,
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "zh" | "zh-cn" | "zh_cn" | "cn" | "chinese" | "简体中文" | "中文" => Self::ZhCn,
            "en" | "en-us" | "en_us" | "english" | "英文" => Self::EnUs,
            _ => Self::Auto,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::ZhCn => "zh-CN",
            Self::EnUs => "en-US",
        }
    }

    /// 供「选项」界面展示的语言选项名称（保留各语言原生名称，避免切错语言后找不到入口）。
    pub fn choice_label(self) -> &'static str {
        match self {
            Self::Auto => pick("跟随系统", "Follow System"),
            Self::ZhCn => "简体中文",
            Self::EnUs => "English",
        }
    }

    /// 具体生效语言的展示名。
    pub fn resolved_label(self) -> &'static str {
        match self.resolve() {
            Self::EnUs => "English",
            Self::ZhCn | Self::Auto => "简体中文",
        }
    }

    pub fn resolve(self) -> Self {
        if let Some(forced) = env_override_lang() {
            return forced;
        }
        match self {
            Self::Auto => detect_system_lang(),
            concrete => concrete,
        }
    }

    pub const CHOICES: [Self; 3] = [Self::Auto, Self::ZhCn, Self::EnUs];
}

fn env_override_lang() -> Option<AppLang> {
    let raw = crate::debug_flags::var("SC_LANG")?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "en" | "en-us" | "en_us" | "english" => Some(AppLang::EnUs),
        "zh" | "zh-cn" | "zh_cn" | "cn" | "chinese" => Some(AppLang::ZhCn),
        _ => None,
    }
}

#[cfg(test)]
thread_local! {
    static TEST_SYSTEM_LANG: std::cell::Cell<Option<AppLang>> = const { std::cell::Cell::new(None) };
    static CURRENT_LANG_TLS: std::cell::Cell<u8> = const { std::cell::Cell::new(AppLang::ZhCn as u8) };
}

#[cfg(not(test))]
static CURRENT_LANG_ATOMIC: AtomicU8 = AtomicU8::new(AppLang::ZhCn as u8);

/// 测试专用：模拟当前线程的操作系统语言（`None` 时默认简体中文）。
#[cfg(test)]
pub fn set_test_system_lang(lang: Option<AppLang>) {
    TEST_SYSTEM_LANG.with(|c| c.set(lang));
}

#[cfg(all(windows, not(test)))]
fn detect_system_lang() -> AppLang {
    static DETECTED: OnceLock<AppLang> = OnceLock::new();
    *DETECTED.get_or_init(|| {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetUserDefaultUILanguage() -> u16;
        }
        let lid = unsafe { GetUserDefaultUILanguage() };
        // Win32 PRIMARYLANGID: 0x04 = LANG_CHINESE
        if (lid & 0x03FF) == 0x04 {
            AppLang::ZhCn
        } else {
            AppLang::EnUs
        }
    })
}

#[cfg(all(not(windows), not(test)))]
fn detect_system_lang() -> AppLang {
    let lang = std::env::var("LC_ALL")
        .or_else(|_| std::env::var("LANG"))
        .unwrap_or_default()
        .to_ascii_lowercase();
    if lang.starts_with("zh") || lang.is_empty() {
        AppLang::ZhCn
    } else {
        AppLang::EnUs
    }
}

#[cfg(test)]
fn detect_system_lang() -> AppLang {
    TEST_SYSTEM_LANG
        .with(|c| c.get())
        .unwrap_or(AppLang::ZhCn)
}

/// 同步运行时生效语言（接受 `Auto` / `ZhCn` / `EnUs`，内部解析为具体语言）。
pub fn set_current_lang(pref: AppLang) -> AppLang {
    let resolved = pref.resolve();
    #[cfg(not(test))]
    CURRENT_LANG_ATOMIC.store(resolved as u8, Ordering::Relaxed);
    #[cfg(test)]
    CURRENT_LANG_TLS.with(|c| c.set(resolved as u8));
    resolved
}

/// 同步运行时语言并返回「实际生效语言是否发生变化」（用于失效功能区组宽缓存）。
pub fn sync_current_lang(pref: AppLang) -> bool {
    let resolved = pref.resolve();
    #[cfg(not(test))]
    let prev = CURRENT_LANG_ATOMIC.swap(resolved as u8, Ordering::Relaxed);
    #[cfg(test)]
    let prev = CURRENT_LANG_TLS.with(|c| c.replace(resolved as u8));
    prev != resolved as u8
}

#[inline]
pub fn current_lang() -> AppLang {
    #[cfg(not(test))]
    let raw = CURRENT_LANG_ATOMIC.load(Ordering::Relaxed);
    #[cfg(test)]
    let raw = CURRENT_LANG_TLS.with(|c| c.get());
    match raw {
        2 => AppLang::EnUs,
        _ => AppLang::ZhCn,
    }
}

#[inline]
pub fn is_en() -> bool {
    current_lang() == AppLang::EnUs
}

#[inline]
pub fn pick<'a>(zh: &'a str, en: &'a str) -> &'a str {
    if is_en() { en } else { zh }
}

/// Keep both format strings compiler-checked, with the same values for either language.
macro_rules! format_ui {
    ($zh:literal, $en:literal $(, $value:expr)* $(,)?) => {
        if $crate::i18n::is_en() {
            format!($en $(, $value)*)
        } else {
            format!($zh $(, $value)*)
        }
    };
}
pub(crate) use format_ui;

fn en_text_map() -> &'static HashMap<&'static str, &'static str> {
    static MAP: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    MAP.get_or_init(|| {
        let mut m = HashMap::with_capacity(
            ribbon_dict::RIBBON_TEXT_EN.len() + ui_dict::UI_TEXT_EN.len() + 64,
        );
        for &(k, v) in ribbon_dict::RIBBON_TEXT_EN {
            m.insert(k, v);
        }
        for &(k, v) in ui_dict::UI_TEXT_EN {
            m.insert(k, v);
        }
        for &(k, v) in status_dict::STATUS_TEXT_EN {
            m.entry(k).or_insert(v);
        }
        m
    })
}

fn ribbon_id_label_map() -> &'static HashMap<&'static str, &'static str> {
    static MAP: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    MAP.get_or_init(|| {
        let mut m = HashMap::with_capacity(ribbon_dict::RIBBON_ID_LABEL_EN.len() + 1);
        for &(k, v) in ribbon_dict::RIBBON_ID_LABEL_EN {
            m.insert(k, v);
        }
        // Cell style "输入" ("Input") must not inherit status bar "输入" ("Enter") from UI_TEXT_EN.
        m.insert("StyleInput", "Input");
        m
    })
}

fn ribbon_id_mid_label_map() -> &'static HashMap<&'static str, &'static str> {
    static MAP: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    MAP.get_or_init(|| {
        let mut m = HashMap::with_capacity(ribbon_dict::RIBBON_ID_MID_EN.len());
        for &(k, v) in ribbon_dict::RIBBON_ID_MID_EN {
            m.insert(k, v);
        }
        m
    })
}

/// 静态中文文案翻译：简体中文模式零开销直接返回原文；英文模式查内嵌词典，未收录时安全回退原文。
#[inline]
pub fn tr(zh: &'static str) -> &'static str {
    if !is_en() {
        return zh;
    }
    en_text_map().get(zh).copied().unwrap_or(zh)
}

/// 动态借用字符串翻译（用于 XML/运行态字符串）。
#[inline]
pub fn tr_dyn<'a>(zh: &'a str) -> &'a str {
    if !is_en() {
        return zh;
    }
    en_text_map().get(zh).copied().unwrap_or(zh)
}

/// 功能区标签翻译：优先按控件 id 匹配精准/紧凑英文，再回退通用词典。
#[inline]
pub fn tr_ribbon_label<'a>(id: &str, zh: &'a str, mid: bool) -> &'a str {
    if !is_en() {
        return zh;
    }
    if mid && let Some(&v) = ribbon_id_mid_label_map().get(id) {
        return v;
    }
    if let Some(&v) = ribbon_id_label_map().get(id) {
        return v;
    }
    en_text_map().get(zh).copied().unwrap_or(zh)
}

/// 功能区提示语翻译。
#[inline]
pub fn tr_ribbon_tip<'a>(zh: &'a str) -> &'a str {
    tr_dyn(zh)
}

/// 翻译透视表与功能区常见动态字符串（如 `名称：数据透视表1`、`源 销售明细!A1:H19`、`纸张：A4`、`页边距：常规`）。
pub fn tr_dynamic_label(raw: &str) -> String {
    if !is_en() {
        return raw.to_string();
    }
    if let Some(&exact) = en_text_map().get(raw) {
        return exact.to_string();
    }
    if let Some(rest) = raw.strip_prefix("名称：").or_else(|| raw.strip_prefix("名称: ")) {
        if let Some(inner) = rest.strip_suffix("（外部）") {
            return format!("Name: {inner} (External)");
        }
        return format!("Name: {rest}");
    }
    if let Some(rest) = raw.strip_prefix("源 ") {
        let translated = if rest == "工作簿数据模型 / 外部数据源" {
            "Workbook Data Model / External"
        } else {
            rest
        };
        return format!("Source: {translated}");
    }
    if let Some(rest) = raw.strip_prefix("表名：") {
        return format!("Table: {rest}");
    }
    if let Some(rest) = raw.strip_prefix("区域 ") {
        return format!("Range: {rest}");
    }
    if let Some(rest) = raw.strip_prefix("纸张：") {
        return format!("Size: {}", tr_dyn(rest));
    }
    if let Some(rest) = raw.strip_prefix("页边距：") {
        return format!("Margins: {}", tr_dyn(rest));
    }
    if let Some(rest) = raw.strip_prefix("方向：") {
        return format!("Orientation: {}", tr_dyn(rest));
    }
    if let Some(rest) = raw.strip_prefix("在线 ") {
        return format!("Online {rest}");
    }
    if let Some(rest) = raw.strip_prefix("外部链接 ") {
        return format!("Workbook Links {rest}");
    }
    if let Some(rest) = raw.strip_prefix("链接 ") {
        return format!("Links {rest}");
    }
    if let Some(rest) = raw.strip_prefix("货币 (") {
        return format!("Currency ({rest}");
    }
    if let Some(rest) = raw.strip_prefix("会计 (") {
        return format!("Accounting ({rest}");
    }
    if let Some(num) = raw.strip_suffix(" 页") {
        if num.trim() == "1" {
            return "1 page".to_string();
        }
        return format!("{} pages", num.trim());
    }
    if let Some(prefix) = raw.strip_suffix(" 系列") {
        let parts: Vec<&str> = prefix.split(" · ").collect();
        if parts.len() == 3 {
            return format!(
                "{} · {} · {} series",
                tr_dyn(parts[0]),
                tr_dyn(parts[1]),
                parts[2]
            );
        }
    }
    if let Some(rest) = raw.strip_prefix("当前纸张 ") {
        if let Some(paper) = rest.strip_suffix("，点击打开页面设置选择纸张大小") {
            return format!("Current paper size: {paper}. Click to open Page Setup.");
        }
    }
    if let Some(rest) = raw.strip_prefix("当前") {
        if let Some(kind) = rest.strip_suffix("页边距，点击打开页面设置调整") {
            return format!("Current margins: {}. Click to open Page Setup.", tr_dyn(kind));
        }
    }
    raw.to_string()
}

/// 翻译状态栏与消息历史中的常见运行态提示（简体中文模式零开销返回原文，保持内部状态字符串与既有测试零回归）。
pub fn tr_status(raw: &str) -> String {
    if !is_en() {
        return raw.to_string();
    }
    match raw {
        "" | "就绪" => return "Ready".to_string(),
        "已连接" => return "Connected".to_string(),
        "已保存" => return "Saved".to_string(),
        "正在保存…" => return "Saving…".to_string(),
        "已保存并重新签名" => return "Saved & re-signed".to_string(),
        "原文件已同步保存" => return "Shared workbook saved".to_string(),
        "共享原件已保存，正在输入的内容还没有保存" => {
            return "Shared original saved. Text still being edited has not been saved yet.".to_string();
        }
        "正在保存共享原件，仅包含已提交的内容，正在输入的内容不会写入" => {
            return "Saving committed changes to the shared original. Text still being edited is excluded.".to_string();
        }
        "共享原件已保存" => return "Shared original saved".to_string(),
        "共享原件已保存，之后的改动尚未保存" => return "Shared original saved. Newer edits are still unsaved.".to_string(),
        "共享原件已保存，本机仍有未同步的改动，请使用「另存为」保留副本" => {
            return "Shared original saved. Use Save As to keep a copy of your unsynced changes.".to_string();
        }
        "正在保存共享原件…" => return "Saving shared original…".to_string(),
        "协作连接尚未就绪，原文件未保存。请重连后保存或使用「另存为」保留副本" => {
            return "The shared original was not saved. Reconnect and save again or use Save As to keep a copy.".to_string();
        }
        "已退出局域网协作会话" => return "Left LAN collaboration session".to_string(),
        "已另存本地副本，正在重新加载原文件并加入协作…" => {
            return "Local copy saved; reloading original file to join collaboration…".to_string();
        }
        "结束当前输入后，将先撤销再自动保存" => {
            return "Finish the current entry. The undo runs first, then the save".to_string();
        }
        "已取消保存" => return "Save cancelled".to_string(),
        "已取消打开" => return "Open cancelled".to_string(),
        "正在取消重算…" => return "Cancelling recalculation…".to_string(),
        "已取消重算（未写回，保持原值）" => return "Recalculation cancelled".to_string(),
        "正在检测协作会话并开启共享…" => return "Detecting session and starting share…".to_string(),
        "另一个窗口正在建立共享会话，稍后将自动连入" => {
            return "Another window is starting the share session; joining shortly".to_string();
        }
        "已打开，已复用公式缓存" => return "Opened (reused formula cache)".to_string(),
        "当前已是协作主持人，请直接按 Ctrl+S 保存" => {
            return "You are the host — press Ctrl+S to save".to_string();
        }
        "所有已打开工作簿均已保存" => return "All open workbooks saved".to_string(),
        "协作会话已关闭，已保留输入" => {
            return "Collaboration session closed — local edits kept".to_string();
        }
        "工作表已受保护，该单元格已锁定，无法编辑" => {
            return "Sheet is protected — cell is locked".to_string();
        }
        "当前单元格位于筛选隐藏行，无法编辑（筛选隐藏行已保留）" => {
            return "Cannot edit a filtered hidden row".to_string();
        }
        "不能直接修改数据透视表的局部内容（请通过右侧字段列表或更改数据源调整）" => {
            return "Cannot edit PivotTable cells directly — use the Field List".to_string();
        }
        "所选行或列中有其他人正在编辑，格式修改已撤回" => {
            return "Peer is editing selected rows/columns — formatting reverted".to_string();
        }
        "排序区域有协作者正在编辑，本次排序已撤回" => {
            return "Peer is editing the sort range — sort reverted".to_string();
        }
        _ => {}
    }
    if let Some((holder, rest)) = raw.split_once(" 正在编辑 ") {
        if let Some(cell) = rest.strip_suffix("，当前单元格已锁定禁用") {
            return format!("{holder} is editing {cell} — cell locked");
        }
        if let Some(cell) = rest.strip_suffix("，请稍后") {
            return format!("{holder} is editing {cell}, please wait");
        }
        if let Some(cell) = rest.strip_suffix("，同一格只能一个人改") {
            return format!("{holder} is editing {cell} — one editor per cell");
        }
        if let Some(cell) = rest.strip_suffix("，不能设置格式") {
            return format!("{holder} is editing {cell} — cannot format");
        }
        if let Some(cell) = rest.strip_suffix("，无法移动行或列") {
            return format!("{holder} is editing {cell} — cannot move rows/columns");
        }
        if let Some((cell, _)) = rest.split_once("，请待其完成后再") {
            return format!("{holder} is editing {cell} — wait until finished");
        }
        if let Some((cell, _)) = rest.split_once("，不能") {
            return format!("{holder} is editing {cell} — cell locked");
        }
        return format!("{holder} is editing {rest}");
    }
    if let Some(n) = raw.strip_prefix("正在保存 ").and_then(|s| s.strip_suffix(" 个工作簿…")) {
        return format!("Saving {n} workbooks…");
    }
    if let Some(n) = raw.strip_prefix("在线 ").and_then(|s| s.strip_suffix(" 人")) {
        return format!("{n} online");
    }
    if let Some(n) = raw.strip_prefix("已加入，在线 ").and_then(|s| s.strip_suffix(" 人")) {
        return format!("Joined · {n} online");
    }
    if let Some(n) = raw.strip_prefix("成员离开，当前在线 ").and_then(|s| s.strip_suffix(" 人")) {
        return format!("Peer left · {n} online");
    }
    if let Some(cell) = raw.strip_prefix("正在编辑 ") {
        return format!("Editing {cell}");
    }
    if let Some((who, cell)) = raw.split_once(" 开始编辑 ") {
        return format!("{who} is editing {cell}");
    }
    if let Some(who) = raw.strip_suffix(" 更新了显示名称") {
        return format!("{who} updated display name");
    }
    if let Some(n) = raw
        .strip_prefix("已打开（")
        .and_then(|s| s.strip_suffix(" 个非空单元格，手动计算：按 F9 重算）"))
    {
        return format!("Opened ({n} cells, manual calc: press F9)");
    }
    if let Some(n) = raw
        .strip_prefix("已打开（")
        .and_then(|s| s.strip_suffix(" 个非空单元格），正在更新公式…"))
    {
        return format!("Opened ({n} cells), updating formulas…");
    }
    if let Some(n) = raw
        .strip_prefix("已打开（")
        .and_then(|s| s.strip_suffix(" 个非空单元格）"))
    {
        return format!("Opened ({n} cells)");
    }
    if let Some(n) = raw
        .strip_prefix("已打开并重算完成（")
        .and_then(|s| s.strip_suffix(" 个非空单元格）"))
    {
        return format!("Opened and recalculated ({n} cells)");
    }
    if let Some((files, n)) = raw
        .strip_prefix("已打开并自动同步外部链接：")
        .and_then(|s| s.strip_suffix(" 个非空单元格）"))
        .and_then(|s| s.rsplit_once("（共 "))
    {
        return format!("Opened, external links updated: {files} ({n} cells)");
    }
    if let Some(rest) = raw.strip_prefix("正在打开 ").and_then(|s| s.strip_suffix('…')) {
        return format!("Opening {rest}…");
    }
    if let Some(rest) = raw.strip_prefix("正在重算 ").and_then(|s| s.strip_suffix("（Esc 取消）")) {
        return format!("Recalculating {rest} (Esc to cancel)");
    }
    if raw.contains("正在主持此文件的实时协作") {
        let trimmed = raw
            .strip_prefix("保存失败：")
            .or_else(|| raw.strip_prefix("保存失败:"))
            .unwrap_or(raw)
            .trim();
        if let Some((who, host)) = crate::document_tasks::parse_foreign_host_save_error(trimmed) {
            let who_host = match (who.is_empty(), host.is_empty()) {
                (false, false) => format!("{who} ({host})"),
                (false, true) => who,
                (true, false) => host,
                (true, true) => "another user".to_string(),
            };
            return format!(
                "Save blocked: {who_host} is hosting live collaboration for this file. Join collaboration or Save As a copy."
            );
        }
    }
    let text = tr_dynamic_label(raw);
    match status_dict::protected_text(raw) {
        Some(en) if text == raw => en.to_string(),
        _ => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has_cjk(s: &str) -> bool {
        s.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c))
    }

    #[test]
    fn app_lang_auto_resolves_system_and_override() {
        let orig = current_lang();
        set_test_system_lang(Some(AppLang::EnUs));
        assert_eq!(set_current_lang(AppLang::Auto), AppLang::EnUs);
        assert!(is_en());
        assert_eq!(tr("开始"), "Home");

        set_test_system_lang(Some(AppLang::ZhCn));
        assert_eq!(set_current_lang(AppLang::Auto), AppLang::ZhCn);
        assert!(!is_en());
        assert_eq!(tr("开始"), "开始");

        set_test_system_lang(None);
        set_current_lang(orig);
    }

    #[test]
    fn app_lang_roundtrip_and_env_override() {
        for lang in AppLang::CHOICES {
            assert_eq!(AppLang::from_u8(lang as u8), lang);
            assert_eq!(AppLang::from_str(lang.key()), lang);
        }
        let env = crate::test_env::TestEnv::new("i18n-sc-lang");
        env.sc("SC_LANG", "en");
        assert_eq!(AppLang::ZhCn.resolve(), AppLang::EnUs);
        env.sc("SC_LANG", "zh");
        assert_eq!(AppLang::EnUs.resolve(), AppLang::ZhCn);
    }

    #[test]
    fn drawing_alignment_distinguishes_text_from_shapes_in_both_layouts() {
        let _env = crate::test_env::TestEnv::new("i18n-drawing-alignment");
        let orig = current_lang();
        let ribbon = crate::ribbon::load();
        for (menu_id, action, expected) in [
            ("DrawAlignHMenu", "DrawTextAlign:1", "Center Text"),
            ("DrawAlignMenu", "DrawAlign:Center", "Align Center"),
        ] {
            let menu = ribbon.find_menu(menu_id).unwrap();
            let ctl = menu.items.iter().find_map(|item| match item {
                crate::ribbon::MenuNode::Button(c) if c.action() == action => Some(c),
                _ => None,
            }).unwrap_or_else(|| panic!("missing {action} in {menu_id}"));
            let zh = ctl.label.as_deref().unwrap();
            assert_eq!(zh, "水平居中");
            for mid in [false, true] {
                set_current_lang(AppLang::EnUs);
                assert_eq!(tr_ribbon_label(&ctl.id, zh, mid), expected);
                set_current_lang(AppLang::ZhCn);
                assert_eq!(tr_ribbon_label(&ctl.id, zh, mid), zh);
            }
        }
        set_current_lang(orig);
    }

    #[test]
    fn custom_ui_xml_has_complete_english_coverage() {
        let _env = crate::test_env::TestEnv::new("i18n-ribbon-coverage");
        let orig = current_lang();
        set_current_lang(AppLang::EnUs);

        let ribbon = crate::ribbon::load();
        let mut missing = Vec::new();

        fn check_label(missing: &mut Vec<String>, id: &str, zh: &str) {
            if !has_cjk(zh) {
                return;
            }
            let en = tr_ribbon_label(id, zh, false);
            if en.trim().is_empty() || has_cjk(en) {
                missing.push(format!("label[{id}]: {zh} -> {en}"));
            }
        }
        fn check_tip(missing: &mut Vec<String>, id: &str, zh: &str) {
            if !has_cjk(zh) {
                return;
            }
            let en = tr_ribbon_tip(zh);
            if en.trim().is_empty() || has_cjk(en) {
                missing.push(format!("tip[{id}]: {zh} -> {en}"));
            }
        }
        fn check_ctl(missing: &mut Vec<String>, c: &crate::ribbon::Ctl) {
            if let Some(l) = c.label.as_deref() {
                check_label(missing, &c.id, l);
            }
            if let Some(t) = c.screentip.as_deref() {
                check_tip(missing, &c.id, t);
            }
            if let Some(t) = c.supertip.as_deref() {
                check_tip(missing, &c.id, t);
            }
        }
        fn check_menu(missing: &mut Vec<String>, m: &crate::ribbon::Menu) {
            check_ctl(missing, &m.ctl);
            for item in &m.items {
                match item {
                    crate::ribbon::MenuNode::Button(c) | crate::ribbon::MenuNode::Toggle(c) => {
                        check_ctl(missing, c);
                    }
                    crate::ribbon::MenuNode::Menu(sub) => check_menu(missing, sub),
                    crate::ribbon::MenuNode::Separator => {}
                }
            }
        }
        fn check_nodes(missing: &mut Vec<String>, nodes: &[crate::ribbon::Node]) {
            for n in nodes {
                match n {
                    crate::ribbon::Node::Button(c)
                    | crate::ribbon::Node::Toggle(c)
                    | crate::ribbon::Node::Slider { ctl: c, .. } => check_ctl(missing, c),
                    crate::ribbon::Node::Split { ctl, menu } => {
                        check_ctl(missing, ctl);
                        check_menu(missing, menu);
                    }
                    crate::ribbon::Node::Menu(m) => check_menu(missing, m),
                    crate::ribbon::Node::DropDown { ctl, items }
                    | crate::ribbon::Node::Gallery { ctl, items, .. }
                    | crate::ribbon::Node::ComboBox { ctl, items, .. } => {
                        check_ctl(missing, ctl);
                        for it in items {
                            check_label(missing, &it.id, &it.label);
                            if let Some(t) = it.screentip.as_deref() {
                                check_tip(missing, &it.id, t);
                            }
                        }
                    }
                    crate::ribbon::Node::EditBox { ctl, hint, .. } => {
                        check_ctl(missing, ctl);
                        check_tip(missing, &ctl.id, hint);
                    }
                    crate::ribbon::Node::Label(l) => {
                        if let Some(t) = l.label.as_deref() {
                            check_label(missing, &l.id, t);
                        }
                    }
                    crate::ribbon::Node::Box { children, .. } => check_nodes(missing, children),
                    crate::ribbon::Node::Spacer(_) | crate::ribbon::Node::Separator => {}
                }
            }
        }
        fn check_tab(missing: &mut Vec<String>, tab: &crate::ribbon::Tab) {
            check_label(missing, &tab.id, &tab.label);
            for g in &tab.groups {
                check_label(missing, &g.id, &g.label);
                if let Some(l) = g.launcher.as_ref() {
                    check_ctl(missing, l);
                }
                check_nodes(missing, &g.children);
            }
        }

        for tab in &ribbon.tabs {
            check_tab(&mut missing, tab);
        }
        for ct in &ribbon.context {
            check_label(&mut missing, &ct.set_id, &ct.set_label);
            check_tab(&mut missing, &ct.tab);
        }

        set_current_lang(orig);
        assert!(
            missing.is_empty(),
            "Untranslated customUI.xml entries ({}):\n{}",
            missing.len(),
            missing.join("\n")
        );
    }

    #[test]
    fn tr_status_translates_collab_and_save_messages_in_english() {
        let orig = current_lang();
        set_current_lang(AppLang::EnUs);
        assert_eq!(tr_status("在线 2 人"), "2 online");
        assert_eq!(tr_status("已加入，在线 3 人"), "Joined · 3 online");
        assert_eq!(tr_status("成员离开，当前在线 1 人"), "Peer left · 1 online");
        assert_eq!(tr_status("正在编辑 C7"), "Editing C7");
        assert_eq!(tr_status("Alice 开始编辑 C7"), "Alice is editing C7");
        assert_eq!(
            tr_status("Bob 正在编辑 C5，当前单元格已锁定禁用"),
            "Bob is editing C5 — cell locked"
        );
        assert_eq!(
            tr_status("Alice 正在编辑 C7，请稍后"),
            "Alice is editing C7, please wait"
        );
        assert_eq!(
            tr_status("Bob 正在编辑 C5，同一格只能一个人改"),
            "Bob is editing C5 — one editor per cell"
        );
        assert_eq!(tr_status("已保存"), "Saved");
        assert_eq!(tr_status("原文件已同步保存"), "Shared workbook saved");
        assert_eq!(tr_status("正在保存共享原件…"), "Saving shared original…");
        assert_eq!(tr_status("共享原件已保存"), "Shared original saved");
        assert_eq!(tr_status("已打开（42 个非空单元格）"), "Opened (42 cells)");

        set_current_lang(AppLang::ZhCn);
        assert_eq!(tr_status("在线 2 人"), "在线 2 人");
        set_current_lang(orig);
    }
}
