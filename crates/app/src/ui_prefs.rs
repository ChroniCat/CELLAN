//! 界面偏好：写在 `%LOCALAPPDATA%\CELLAN\ui.ini`。
//!
//! 和错误检查选项一样是应用级设置（不跟文件走），只放「下次打开还想保持」的开关。

use sheetcore::zhconv::Variant;

pub fn variant_to_u8(v: Variant) -> u8 {
    match v {
        Variant::Generic => 0,
        Variant::Taiwan => 1,
        Variant::HongKong => 2,
    }
}

pub fn variant_from_u8(n: u8) -> Variant {
    match n {
        1 => Variant::Taiwan,
        2 => Variant::HongKong,
        _ => Variant::Generic,
    }
}

pub const UI_SCALE_MIN_PCT: u16 = 90;
pub const UI_SCALE_MAX_PCT: u16 = 150;
pub const UI_SCALE_DEFAULT_PCT: u16 = 100;
pub const UI_SCALE_PRESETS: [u16; 4] = [100, 110, 125, 150];

pub fn clamp_ui_scale_pct(pct: u16) -> u16 {
    pct.clamp(UI_SCALE_MIN_PCT, UI_SCALE_MAX_PCT)
}

// 每个窗口独立保存上次本地提交的快照。快照不是偏好值的一部分。
#[derive(Default, Debug)]
pub(crate) struct PrefOrigin(std::sync::Mutex<Option<(std::path::PathBuf, String)>>);

impl PartialEq for PrefOrigin {
    fn eq(&self, _: &Self) -> bool { true }
}

impl Clone for PrefOrigin {
    fn clone(&self) -> Self {
        Self(std::sync::Mutex::new(self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()))
    }
}

// 固定的旁路文件不会随原子替换更换身份。读改写重叠时短暂等待，异常时保留旧文件。
fn lock_settings(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::fs::{OpenOptions, TryLockError};
    let parent = path.parent().ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    std::fs::create_dir_all(parent)?;
    let file = OpenOptions::new().read(true).write(true).create(true).truncate(false)
        .open(parent.join(".cellan-settings.lock"))?;
    let start = std::time::Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if start.elapsed().as_millis() < 20 =>
                std::thread::sleep(std::time::Duration::from_millis(2)),
            Err(e) => return Err(e.into()),
        }
    }
}

fn read_settings(path: &std::path::Path) -> std::io::Result<String> {
    match std::fs::read_to_string(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        result => result,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct UiPrefs {
    pub(crate) origin: PrefOrigin,
    /// 上次用的简繁变体（0 通用 / 1 台湾 / 2 香港）
    pub zh_variant: u8,
    /// 校对结果按类型分组显示
    pub proof_group: bool,
    /// 状态栏统计项位掩码：1 平均、2 计数、4 数值计数、8 求和、16 最小、32 最大
    pub stat_mask: u8,
    /// 状态栏统计数值分隔方式：0 普通 / 1 带中文单位分隔（万、亿）/ 2 使用千位分隔符（,）
    pub stat_num_sep: u8,
    /// 本机在协作/修订里显示的名字；空表示用系统默认名
    pub user_name: String,
    /// WPS 聚光灯（阅读模式）开关
    pub spotlight: bool,
    /// 聚光灯高亮方式：0 行和列（十字交叉）/ 1 仅高亮行 / 2 仅高亮列
    pub spotlight_mode: u8,
    /// 聚光灯自定义 RGB 颜色；`None` 表示跟随当前主题强调色
    pub spotlight_color: Option<[u8; 3]>,
    /// 聚光灯不透明度百分比：`0` 表示自动随主题适配，显式值范围 `5..=50`
    pub spotlight_opacity: u8,
    /// 自动将已提交的编辑写回已有文件。
    pub autosave: bool,
    /// 默认开启后台自动恢复草稿（写入独立恢复区，含未命名工作簿，不覆盖原文件）。
    pub autorecover: bool,
    /// 后台自动恢复草稿间隔（秒），默认 60 秒。
    pub autorecover_secs: u32,
    pub local_history: bool,
    /// 本地备份中心：定时增量备份总开关（默认开启）
    pub backup_enabled: bool,
    /// 定时增量备份间隔（秒，默认 300 秒，范围 60..=3600）
    pub backup_interval_secs: u32,
    /// 保存工作簿时自动留存本地备份快照（默认开启）
    pub backup_on_save: bool,
    /// 本地备份总空间上限（MB，默认 1024 MB，范围 128..=10240）
    pub backup_max_mb: u32,
    /// 单文档最多保留快照版本数（默认 50，范围 5..=500）
    pub backup_max_versions: u32,
    /// 自动保留天数（默认 30 天；0 表示永久保留，上限 3650）
    pub backup_retain_days: u32,
    /// 界面语言：0 跟随系统 / 1 简体中文 / 2 English。
    pub lang: u8,
    /// 应用主题：0 浅色 / 1 护眼 / 2 深色 / 3 高对比 / 4 跟随系统。
    pub theme: u8,
    /// 品牌强调色：0 极光钴蓝 / 1 极光青碧 / 2 电光靛蓝 / 3 冷翠玉绿。
    pub accent: u8,
    /// 深色模式下保留亮色表格纸张画布（仅界面框架与对话框保持深色）。
    pub paper_canvas_in_dark: bool,
    /// 画布行高密度：0 紧凑 / 1 标准（默认）/ 2 舒适。
    pub grid_density: u8,
    /// 单行精简功能区模式开关。
    pub compact_ribbon: bool,
    /// 财务等宽数字排版开关（默认开启：纯数值/货币/百分比/日期单元格采用等宽数字纵向对齐）。
    pub tabular_nums: bool,
    /// Win11 原生云母（Mica）透明材质开关（默认开启；旧版 Windows、RDP 与高对比度自动安全降级）。
    pub mica_backdrop: bool,
    /// 全局界面缩放百分比（预设 100 / 110 / 125 / 150，安全夹紧 90..=150）。
    pub ui_scale_pct: u16,
    /// 记忆的窗口位置与尺寸（逻辑像素）及最大化状态。
    pub win_x: Option<f32>,
    pub win_y: Option<f32>,
    pub win_w: Option<f32>,
    pub win_h: Option<f32>,
    pub win_maximized: bool,
    /// 鼠标滚轮平滑滚动开关（默认开启）。
    pub smooth_scroll: bool,
    /// 列记忆式键入自动补全开关（默认开启）。
    pub autocomplete: bool,
    /// 仅预览按两条手填示例推断的结果，需用户另按 Enter 才提交。
    pub flash_fill_preview: bool,
    /// 智能填充是否读取源列纵向汇总的显示值，默认跳过。
    pub flash_fill_source_totals: bool,
    /// 在公式中点选透视表数值格时自动生成 GETPIVOTDATA（默认开启，对齐 WPS/Excel）。
    pub generate_getpivotdata: bool,
    /// 最近一次自动探测成功的图形后端（`wgpu` / `glow`；空表示尚未探测或已重置）
    pub gpu_backend: String,
    /// 与 `gpu_backend` 绑定的轻量环境特征（OS-架构 | 主机名 | console/rdp 会话类型）
    pub gpu_backend_env: String,
    /// 是否已完成或跳过首次协作/批注显示名引导
    pub name_onboarded: bool,
    /// 编辑区可视防泄密水印叠加开关（默认关闭；与打印水印共享 `sheet.page.watermark` 配置）
    pub grid_watermark: bool,
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self {
            origin: PrefOrigin::default(),
            zh_variant: 0,
            proof_group: true,
            stat_mask: 0b00_1011,
            stat_num_sep: 0,
            user_name: String::new(),
            spotlight: false,
            spotlight_mode: 0,
            spotlight_color: None,
            spotlight_opacity: 0,
            autosave: false,
            autorecover: true,
            autorecover_secs: 60,
            local_history: true,
            backup_enabled: true,
            backup_interval_secs: 300,
            backup_on_save: true,
            backup_max_mb: 1024,
            backup_max_versions: 50,
            backup_retain_days: 30,
            lang: crate::i18n::AppLang::Auto as u8,
            theme: crate::theme::AppTheme::System as u8,
            accent: crate::theme::AppAccent::Cobalt as u8,
            paper_canvas_in_dark: false,
            grid_density: 1,
            compact_ribbon: false,
            tabular_nums: true,
            mica_backdrop: true,
            ui_scale_pct: UI_SCALE_DEFAULT_PCT,
            win_x: None,
            win_y: None,
            win_w: None,
            win_h: None,
            win_maximized: false,
            smooth_scroll: true,
            autocomplete: true,
            flash_fill_preview: false,
            flash_fill_source_totals: false,
            generate_getpivotdata: true,
            gpu_backend: String::new(),
            gpu_backend_env: String::new(),
            name_onboarded: false,
            grid_watermark: false,
        }
    }
}

pub fn normalize_gpu_backend(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "wgpu" => Some("wgpu"),
        "glow" => Some("glow"),
        _ => None,
    }
}

pub fn parse_hex_rgb(raw: &str) -> Option<[u8; 3]> {
    let hex = raw.trim().strip_prefix('#').unwrap_or(raw.trim());
    if hex.len() != 6 || !hex.is_ascii() {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some([r, g, b])
}

fn sanitize_ini_value(raw: &str) -> String {
    raw.chars().filter(|c| !c.is_control()).collect()
}

/// Identifies the display session for renderer fallback and cache lookup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoRenderer {
    WgpuFirst,
    GlowFirst,
    ExplicitWgpuApi,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WgpuPresentStrategy {
    /// Local desktop: VSync with 1-frame queue depth for crisp input latency.
    VsyncLowLatency,
    /// Windows RDP session: non-VSync presentation avoids Vulkan FIFO compositor stalls (90–190 ms/frame).
    RemoteDesktopNoVsync,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WgpuPresentPolicy {
    pub strategy: WgpuPresentStrategy,
    pub desired_maximum_frame_latency: u32,
}

fn is_remote_desktop_from(os: &str, session: &str, remote: bool) -> bool {
    let sess_lower = session.trim().to_ascii_lowercase();
    os == "windows" && (remote || sess_lower.starts_with("rdp"))
}

pub fn is_remote_desktop_session() -> bool {
    let session = std::env::var("SESSIONNAME").unwrap_or_default();
    #[cfg(windows)]
    let remote = unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_REMOTESESSION};
        GetSystemMetrics(SM_REMOTESESSION) != 0
    };
    #[cfg(not(windows))]
    let remote = false;
    is_remote_desktop_from(std::env::consts::OS, &session, remote)
}

pub fn wgpu_present_policy(is_remote_desktop: bool) -> WgpuPresentPolicy {
    if is_remote_desktop {
        WgpuPresentPolicy {
            strategy: WgpuPresentStrategy::RemoteDesktopNoVsync,
            desired_maximum_frame_latency: 2,
        }
    } else {
        WgpuPresentPolicy {
            strategy: WgpuPresentStrategy::VsyncLowLatency,
            desired_maximum_frame_latency: 1,
        }
    }
}

pub fn gpu_environment(wgpu_api_requested: bool) -> (String, AutoRenderer) {
    let host = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_default();
    let session = std::env::var("SESSIONNAME").unwrap_or_default();
    #[cfg(windows)]
    let remote = unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_REMOTESESSION};
        GetSystemMetrics(SM_REMOTESESSION) != 0
    };
    #[cfg(not(windows))]
    let remote = false;
    gpu_environment_from(
        std::env::consts::OS,
        std::env::consts::ARCH,
        &host,
        &session,
        remote,
        wgpu_api_requested,
    )
}

fn gpu_environment_from(
    os: &str,
    arch: &str,
    host: &str,
    session: &str,
    remote: bool,
    wgpu_api_requested: bool,
) -> (String, AutoRenderer) {
    let clean_host: String = host
        .trim()
        .chars()
        .filter(|c| !c.is_control() && *c != '|')
        .take(48)
        .collect();
    let sess_lower = session.trim().to_ascii_lowercase();
    let is_rdp = is_remote_desktop_from(os, session, remote);
    let sess_kind = if is_rdp {
        // Earlier records only verified that wgpu could start. Re-probe once
        // under the RDP-specific policy, retaining future successful fallbacks.
        "rdp-glow-first"
    } else if sess_lower.is_empty() || sess_lower == "console" {
        "console"
    } else {
        "other"
    };
    let order = if wgpu_api_requested {
        AutoRenderer::ExplicitWgpuApi
    } else if os == "windows" && !is_rdp {
        AutoRenderer::WgpuFirst
    } else {
        AutoRenderer::GlowFirst
    };
    (format!("{os}-{arch}|{clean_host}|{sess_kind}"), order)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendPlan {
    pub candidates: Vec<&'static str>,
    pub is_auto: bool,
    pub used_cache: bool,
}

/// 解析图形后端请求：命令行 `--renderer=` 优先，其次环境变量 `SC_BACKEND`，再次兼容 `SC_RENDERER`，默认 `"auto"`。
pub fn resolve_backend_request(
    cli_renderer: Option<&str>,
    sc_backend: Option<&str>,
    sc_renderer: Option<&str>,
) -> String {
    for raw in [cli_renderer, sc_backend, sc_renderer]
        .into_iter()
        .flatten()
    {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return trimmed.to_ascii_lowercase();
        }
    }
    "auto".to_string()
}

/// 计算启动时尝试的图形后端顺序：
/// - 显式指定 `wgpu` / `glow` 时严格尊重覆盖，不依赖缓存；
/// - `auto` 模式下优先命中已验证缓存后端（避免重复双窗口冷启动）；
/// - Windows 本地桌面优先 wgpu，远程桌面优先 glow。显式指定 WGPU_BACKEND 时优先尝试该 API。
pub fn plan_gpu_backends(
    request: &str,
    cached: Option<&str>,
    has_wgpu: bool,
    has_glow: bool,
    order: AutoRenderer,
) -> BackendPlan {
    let req = request.trim().to_ascii_lowercase();
    let (mut candidates, is_auto, mut used_cache) = match req.as_str() {
        "wgpu" => (vec!["wgpu"], false, false),
        "glow" => (vec!["glow"], false, false),
        _ => {
            let default_order: Vec<&'static str> = if order != AutoRenderer::GlowFirst {
                vec!["wgpu", "glow"]
            } else {
                vec!["glow", "wgpu"]
            };
            if let Some(hit) = cached
                .filter(|_| order != AutoRenderer::ExplicitWgpuApi)
                .and_then(normalize_gpu_backend)
            {
                let mut ordered = vec![hit];
                for b in default_order {
                    if b != hit {
                        ordered.push(b);
                    }
                }
                (ordered, true, true)
            } else {
                (default_order, true, false)
            }
        }
    };
    let cached_first = candidates.first().copied();
    candidates.retain(|c| match *c {
        "wgpu" => has_wgpu,
        "glow" => has_glow,
        _ => false,
    });
    if candidates.is_empty() {
        if has_wgpu {
            candidates.push("wgpu");
        } else {
            candidates.push("glow");
        }
    }
    if used_cache && candidates.first().copied() != cached_first {
        used_cache = false;
    }
    BackendPlan {
        candidates,
        is_auto,
        used_cache,
    }
}

/// 在自动探测模式下持久化已验证成功的图形后端（保留其它 ui.ini 偏好）。
pub fn persist_probed_gpu_backend(backend: &str, env_fp: &str) {
    let Some(norm_backend) = normalize_gpu_backend(backend) else {
        return;
    };
    let mut prefs = UiPrefs::load();
    if prefs.cached_gpu_backend(env_fp) == Some(norm_backend) && prefs.gpu_backend_env == env_fp {
        return;
    }
    prefs.set_gpu_backend(norm_backend, env_fp);
    prefs.save();
}

/// 已缓存后端启动失败时清除记录，确保回退与下次冷启动重新探测。
pub fn reset_cached_gpu_backend() {
    let mut prefs = UiPrefs::load();
    if prefs.gpu_backend.is_empty() && prefs.gpu_backend_env.is_empty() {
        return;
    }
    prefs.clear_gpu_backend();
    prefs.save();
}

fn path() -> Option<std::path::PathBuf> {
    Some(crate::update::app_dir_opt()?.join("ui.ini"))
}

impl UiPrefs {
    /// 若缓存的图形后端有效且与当前环境特征匹配，返回 `"wgpu"` 或 `"glow"`。
    pub fn cached_gpu_backend(&self, current_env: &str) -> Option<&'static str> {
        let backend = normalize_gpu_backend(&self.gpu_backend)?;
        if !self.gpu_backend_env.is_empty() && self.gpu_backend_env != current_env {
            return None;
        }
        Some(backend)
    }

    pub fn set_gpu_backend(&mut self, backend: &str, current_env: &str) {
        if let Some(b) = normalize_gpu_backend(backend) {
            self.gpu_backend = b.to_string();
            self.gpu_backend_env = sanitize_ini_value(current_env);
        }
    }

    pub fn clear_gpu_backend(&mut self) {
        self.gpu_backend.clear();
        self.gpu_backend_env.clear();
    }

    /// 从指定文件读（测试用，不碰环境变量）
    pub fn load_from(p: &std::path::Path) -> Self {
        let me = Self::parse_settings(&read_settings(p).unwrap_or_default());
        *me.origin.0.lock().unwrap_or_else(|e| e.into_inner()) = Some((p.to_owned(), me.ini_text()));
        me
    }

    fn parse_settings(text: &str) -> Self {
        let mut me = Self::default();
        for line in text.trim_start_matches('\u{FEFF}').lines() {
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let v = v.trim();
            match k.trim() {
                "zh_variant" => {
                    if let Ok(n) = v.parse::<u8>() {
                        me.zh_variant = n.min(2);
                    }
                }
                "proof_group" => me.proof_group = v == "1",
                "stat_mask" => {
                    if let Ok(n) = v.parse::<u8>() {
                        me.stat_mask = n & 0b11_1111;
                    }
                }
                "stat_num_sep" => {
                    if let Ok(n) = v.parse::<u8>() {
                        me.stat_num_sep = if n <= 2 { n } else { 0 };
                    }
                }
                "user_name" => me.user_name = v.to_string(),
                "spotlight" => me.spotlight = v == "1",
                "spotlight_mode" => {
                    if let Ok(n) = v.parse::<u8>() {
                        me.spotlight_mode = if n <= 2 { n } else { 0 };
                    }
                }
                "spotlight_color" => {
                    me.spotlight_color = parse_hex_rgb(v);
                }
                "spotlight_opacity" => {
                    if let Ok(n) = v.parse::<u8>() {
                        me.spotlight_opacity = if n == 0 { 0 } else { n.clamp(5, 50) };
                    }
                }
                "autosave" => me.autosave = v == "1",
                "autorecover" => me.autorecover = v == "1",
                "local_history" => me.local_history = v == "1",
                "backup_enabled" => me.backup_enabled = v == "1",
                "backup_interval_secs" => {
                    if let Ok(n) = v.parse::<u32>() {
                        me.backup_interval_secs = n.clamp(60, 3600);
                    }
                }
                "backup_on_save" => me.backup_on_save = v == "1",
                "backup_max_mb" => {
                    if let Ok(n) = v.parse::<u32>() {
                        me.backup_max_mb = n.clamp(128, 10240);
                    }
                }
                "backup_max_versions" => {
                    if let Ok(n) = v.parse::<u32>() {
                        me.backup_max_versions = n.clamp(5, 500);
                    }
                }
                "backup_retain_days" => {
                    if let Ok(n) = v.parse::<u32>() {
                        me.backup_retain_days = n.min(3650);
                    }
                }
                "autorecover_secs" => {
                    if let Ok(n) = v.parse::<u32>() {
                        me.autorecover_secs = n.clamp(10, 3600);
                    }
                }
                "lang" => {
                    if let Ok(n) = v.parse::<u8>() {
                        me.lang = if n <= 2 { n } else { 0 };
                    } else if !v.is_empty() {
                        me.lang = crate::i18n::AppLang::from_str(v) as u8;
                    }
                }
                "theme" => {
                    if let Ok(n) = v.parse::<u8>() {
                        me.theme = if n <= 4 { n } else { 0 };
                    } else if !v.is_empty() {
                        me.theme = crate::theme::AppTheme::from_str(v) as u8;
                    }
                }
                "accent" => {
                    if let Ok(n) = v.parse::<u8>() {
                        me.accent = crate::theme::AppAccent::from_u8(n) as u8;
                    } else if !v.is_empty() {
                        me.accent = crate::theme::AppAccent::from_str(v) as u8;
                    }
                }
                "paper_canvas_in_dark" => me.paper_canvas_in_dark = v == "1",
                "grid_density" => {
                    if let Ok(n) = v.parse::<u8>() {
                        me.grid_density = if n <= 2 { n } else { 1 };
                    } else if !v.is_empty() {
                        me.grid_density = match v.to_ascii_lowercase().as_str() {
                            "compact" | "紧凑" => 0,
                            "comfortable" | "舒适" => 2,
                            _ => 1,
                        };
                    }
                }
                "compact_ribbon" => me.compact_ribbon = v == "1",
                "tabular_nums" => me.tabular_nums = v == "1",
                "mica_backdrop" => me.mica_backdrop = v == "1",
                "ui_scale_pct" => {
                    if let Ok(n) = v.parse::<u16>() {
                        me.ui_scale_pct = clamp_ui_scale_pct(n);
                    }
                }
                "win_x" => me.win_x = v.parse::<f32>().ok().filter(|n| n.is_finite()),
                "win_y" => me.win_y = v.parse::<f32>().ok().filter(|n| n.is_finite()),
                "win_w" => me.win_w = v.parse::<f32>().ok().filter(|n| n.is_finite() && *n >= 400.0),
                "win_h" => me.win_h = v.parse::<f32>().ok().filter(|n| n.is_finite() && *n >= 300.0),
                "win_maximized" => me.win_maximized = v == "1",
                "smooth_scroll" => me.smooth_scroll = v == "1",
                "autocomplete" => me.autocomplete = v == "1",
                "flash_fill_source_totals" => me.flash_fill_source_totals = v == "1",
                "flash_fill_preview" => me.flash_fill_preview = v == "1",
                "generate_getpivotdata" => me.generate_getpivotdata = v == "1",
                "gpu_backend" => {
                    me.gpu_backend = normalize_gpu_backend(v).unwrap_or("").to_string();
                }
                "gpu_backend_env" => {
                    me.gpu_backend_env = sanitize_ini_value(v);
                }
                "name_onboarded" => me.name_onboarded = v == "1",
                "grid_watermark" => me.grid_watermark = v == "1",
                _ => {}
            }
        }
        me
    }

    pub fn load() -> Self {
        match path() {
            Some(p) => Self::load_from(&p),
            None => Self::default(),
        }
    }

    /// 写到指定文件（测试用）
    pub fn save_to(&self, p: &std::path::Path) {
        let Ok(_guard) = lock_settings(p) else { return };
        let mut origin = self.origin.0.lock().unwrap_or_else(|e| e.into_inner());
        let current = self.ini_text();
        let mut merged = current.clone();
        if let Some((source, previous)) = origin.as_ref() && source == p {
            let Ok(raw) = read_settings(p) else { return };
            let latest = Self::parse_settings(&raw).ini_text();
            // 以本窗口改变的键为准。未触碰的项取磁盘最新值，避免覆盖其他窗口。
            let old: std::collections::HashMap<_, _> = previous.lines().filter_map(|l| l.split_once('=')).collect();
            let local: std::collections::HashMap<_, _> = current.lines().filter_map(|l| l.split_once('=')).collect();
            merged.clear();
            for line in latest.lines() {
                let Some((key, value)) = line.split_once('=') else { continue };
                let chosen = local.get(key).filter(|v| Some(**v) != old.get(key).copied())
                    .copied().unwrap_or(value);
                merged.push_str(key);
                merged.push('=');
                merged.push_str(chosen);
                merged.push('\n');
            }
        }
        if sheetcore::atomic_file::write(p, merged.as_bytes()).is_ok() {
            *origin = Some((p.to_owned(), current));
        }
    }

    fn ini_text(&self) -> String {
        let fmt_opt = |v: Option<f32>| v.map(|n| format!("{n:.1}")).unwrap_or_default();
        let mut text = format!(
            "zh_variant={}\nproof_group={}\nstat_mask={}\nuser_name={}\nspotlight={}\nautosave={}\nautorecover={}\nautorecover_secs={}\ntheme={}\nui_scale_pct={}\nwin_x={}\nwin_y={}\nwin_w={}\nwin_h={}\nwin_maximized={}\nsmooth_scroll={}\nautocomplete={}\ngpu_backend={}\ngpu_backend_env={}\n",
            self.zh_variant,
            self.proof_group as u8,
            self.stat_mask,
            sanitize_ini_value(&self.user_name),
            self.spotlight as u8,
            self.autosave as u8,
            self.autorecover as u8,
            self.autorecover_secs,
            self.theme,
            clamp_ui_scale_pct(self.ui_scale_pct),
            fmt_opt(self.win_x),
            fmt_opt(self.win_y),
            fmt_opt(self.win_w),
            fmt_opt(self.win_h),
            self.win_maximized as u8,
            self.smooth_scroll as u8,
            self.autocomplete as u8,
            normalize_gpu_backend(&self.gpu_backend).unwrap_or(""),
            sanitize_ini_value(&self.gpu_backend_env),
        );
        text.push_str(if self.local_history { "local_history=1\n" } else { "local_history=0\n" });
        text.push_str(if self.backup_enabled { "backup_enabled=1\n" } else { "backup_enabled=0\n" });
        text.push_str(&format!("backup_interval_secs={}\n", self.backup_interval_secs.clamp(60, 3600)));
        text.push_str(if self.backup_on_save { "backup_on_save=1\n" } else { "backup_on_save=0\n" });
        text.push_str(&format!("backup_max_mb={}\n", self.backup_max_mb.clamp(128, 10240)));
        text.push_str(&format!("backup_max_versions={}\n", self.backup_max_versions.clamp(5, 500)));
        text.push_str(&format!("backup_retain_days={}\n", self.backup_retain_days.min(3650)));
        text.push_str(if self.flash_fill_source_totals { "flash_fill_source_totals=1\n" } else { "flash_fill_source_totals=0\n" });
        text.push_str(if self.flash_fill_preview { "flash_fill_preview=1\n" } else { "flash_fill_preview=0\n" });
        text.push_str(if self.generate_getpivotdata { "generate_getpivotdata=1\n" } else { "generate_getpivotdata=0\n" });
        text.push_str(if self.name_onboarded { "name_onboarded=1\n" } else { "name_onboarded=0\n" });
        text.push_str(if self.grid_watermark { "grid_watermark=1\n" } else { "grid_watermark=0\n" });
        text.push_str(&format!("lang={}\n", self.lang.min(2)));
        text.push_str(&format!("stat_num_sep={}\n", if self.stat_num_sep <= 2 { self.stat_num_sep } else { 0 }));
        text.push_str(&format!("accent={}\n", crate::theme::AppAccent::from_u8(self.accent) as u8));
        text.push_str(if self.paper_canvas_in_dark {
            "paper_canvas_in_dark=1\n"
        } else {
            "paper_canvas_in_dark=0\n"
        });
        text.push_str(&format!(
            "grid_density={}\n",
            if self.grid_density <= 2 { self.grid_density } else { 1 }
        ));
        text.push_str(if self.compact_ribbon {
            "compact_ribbon=1\n"
        } else {
            "compact_ribbon=0\n"
        });
        text.push_str(if self.tabular_nums {
            "tabular_nums=1\n"
        } else {
            "tabular_nums=0\n"
        });
        text.push_str(if self.mica_backdrop {
            "mica_backdrop=1\n"
        } else {
            "mica_backdrop=0\n"
        });
        text.push_str(&format!(
            "spotlight_mode={}\n",
            if self.spotlight_mode <= 2 { self.spotlight_mode } else { 0 }
        ));
        if let Some(rgb) = self.spotlight_color {
            text.push_str(&format!("spotlight_color={:02X}{:02X}{:02X}\n", rgb[0], rgb[1], rgb[2]));
        } else {
            text.push_str("spotlight_color=\n");
        }
        let op = if self.spotlight_opacity == 0 {
            0
        } else {
            self.spotlight_opacity.clamp(5, 50)
        };
        text.push_str(&format!("spotlight_opacity={op}\n"));
        text
    }

    pub fn save(&self) {
        if let Some(p) = path() {
            self.save_to(&p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variant_roundtrip() {
        for v in [Variant::Generic, Variant::Taiwan, Variant::HongKong] {
            assert_eq!(variant_from_u8(variant_to_u8(v)), v);
        }
    }

    #[test]
    fn prefs_roundtrip_via_file() {
        // 走纯路径接口：不动 LOCALAPPDATA，避免和其它用到它的测试并行时打架
        let dir = crate::test_env::scratch("ui-prefs");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("ui.ini");
        let p = UiPrefs {
            zh_variant: 2,
            proof_group: false,
            stat_mask: 0b10_1000,
            stat_num_sep: 1,
            user_name: "张三".into(),
            spotlight: true,
            spotlight_mode: 1,
            spotlight_color: Some([0x22, 0xC5, 0x5E]),
            spotlight_opacity: 24,
            autosave: true,
            local_history: false,
            gpu_backend: "wgpu".into(),
            gpu_backend_env: "windows-x86_64|DEVBOX|console".into(),
            lang: crate::i18n::AppLang::EnUs as u8,
            ..UiPrefs::default()
        };
        p.save_to(&file);
        let got = UiPrefs::load_from(&file);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(got.zh_variant, 2);
        assert!(!got.proof_group);
        assert_eq!(got.stat_mask, 0b10_1000);
        assert_eq!(got.stat_num_sep, 1);
        assert_eq!(got.user_name, "张三");
        assert!(got.spotlight);
        assert_eq!(got.spotlight_mode, 1);
        assert_eq!(got.spotlight_color, Some([0x22, 0xC5, 0x5E]));
        assert_eq!(got.spotlight_opacity, 24);
        assert!(got.autosave);
        assert!(!got.local_history);
        assert_eq!(got.gpu_backend, "wgpu");
        assert_eq!(got.gpu_backend_env, "windows-x86_64|DEVBOX|console");
        assert_eq!(got.lang, crate::i18n::AppLang::EnUs as u8);
    }

    #[test]
    fn legacy_update_snooze_is_ignored_and_dropped_on_save() {
        let dir = crate::test_env::scratch("ui-prefs-legacy-update");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("ui.ini");
        std::fs::write(
            &file,
            "win_maximized=1\nupdate_snoozed_version=9.99\nupdate_snoozed_until=4294967295\nsmooth_scroll=0\n",
        )
        .unwrap();

        let prefs = UiPrefs::load_from(&file);
        assert!(prefs.win_maximized);
        assert!(!prefs.smooth_scroll);
        prefs.save_to(&file);
        let saved = std::fs::read_to_string(&file).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!saved.contains("update_snoozed_"));
        assert!(saved.lines().any(|line| line == "win_maximized=1"));
        assert!(saved.lines().any(|line| line == "smooth_scroll=0"));
    }

    #[test]
    fn theme_system_and_ui_scale_pct_persistence_clamping_and_legacy_compat() {
        let dir = crate::test_env::scratch("ui-prefs-a11y");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("ui.ini");

        // 新用户默认跟随系统主题且界面缩放 100%
        let def = UiPrefs::default();
        assert_eq!(def.theme, crate::theme::AppTheme::System as u8);
        assert_eq!(def.ui_scale_pct, 100);

        // 兼容旧版 ui.ini（仅含 theme=0/1/2/3、无 ui_scale_pct 字段）
        for legacy in 0u8..=3 {
            std::fs::write(&file, format!("theme={legacy}\n")).unwrap();
            let got = UiPrefs::load_from(&file);
            assert_eq!(got.theme, legacy, "legacy theme={legacy} must stay compatible");
            assert_eq!(got.ui_scale_pct, 100, "missing ui_scale_pct must default to 100");
        }

        // System(4) 与合法缩放档位持久化往返
        let p = UiPrefs {
            theme: crate::theme::AppTheme::System as u8,
            ui_scale_pct: 125,
            ..UiPrefs::default()
        };
        p.save_to(&file);
        let got = UiPrefs::load_from(&file);
        assert_eq!(got.theme, 4);
        assert_eq!(got.ui_scale_pct, 125);

        // 越界缩放值在读盘与写盘均被安全夹紧到 90..=150，越界主题回退到 Light(0)
        std::fs::write(&file, "theme=99\nui_scale_pct=40\n").unwrap();
        let low = UiPrefs::load_from(&file);
        assert_eq!(low.theme, 0);
        assert_eq!(low.ui_scale_pct, 90);

        std::fs::write(&file, "theme=system\nui_scale_pct=260\n").unwrap();
        let high = UiPrefs::load_from(&file);
        assert_eq!(high.theme, crate::theme::AppTheme::System as u8);
        assert_eq!(high.ui_scale_pct, 150);

        let mut extreme = UiPrefs::default();
        extreme.ui_scale_pct = 999;
        extreme.save_to(&file);
        assert_eq!(UiPrefs::load_from(&file).ui_scale_pct, 150);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn accent_and_display_prefs_roundtrip_clamp_and_keep_legacy_ini_compat() {
        let dir = crate::test_env::scratch("ui-prefs-accent-display");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("ui.ini");

        // Verify defaults
        let def = UiPrefs::default();
        assert_eq!(def.accent, crate::theme::AppAccent::Cobalt as u8);
        assert!(!def.paper_canvas_in_dark);
        assert_eq!(def.grid_density, 1);
        assert!(!def.compact_ribbon);

        // Legacy ui.ini lacking new keys must fall back cleanly to defaults
        std::fs::write(&file, "theme=2\nui_scale_pct=110\n").unwrap();
        let legacy = UiPrefs::load_from(&file);
        assert_eq!(legacy.theme, 2);
        assert_eq!(legacy.ui_scale_pct, 110);
        assert_eq!(legacy.accent, 0);
        assert!(!legacy.paper_canvas_in_dark);
        assert_eq!(legacy.grid_density, 1);
        assert!(!legacy.compact_ribbon);

        // Full roundtrip for all new fields
        let custom = UiPrefs {
            accent: crate::theme::AppAccent::Indigo as u8,
            paper_canvas_in_dark: true,
            grid_density: 2,
            compact_ribbon: true,
            ..UiPrefs::default()
        };
        custom.save_to(&file);
        let back = UiPrefs::load_from(&file);
        assert_eq!(back.accent, crate::theme::AppAccent::Indigo as u8);
        assert!(back.paper_canvas_in_dark);
        assert_eq!(back.grid_density, 2);
        assert!(back.compact_ribbon);

        // String names and out-of-range numeric clamping
        std::fs::write(
            &file,
            "accent=jade\npaper_canvas_in_dark=1\ngrid_density=compact\ncompact_ribbon=1\n",
        )
        .unwrap();
        let named = UiPrefs::load_from(&file);
        assert_eq!(named.accent, crate::theme::AppAccent::Jade as u8);
        assert!(named.paper_canvas_in_dark);
        assert_eq!(named.grid_density, 0);
        assert!(named.compact_ribbon);

        std::fs::write(&file, "accent=99\ngrid_density=77\n").unwrap();
        let clamped = UiPrefs::load_from(&file);
        assert_eq!(clamped.accent, 0);
        assert_eq!(clamped.grid_density, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gpu_backend_windows_default_prefers_wgpu_with_glow_fallback() {
        let win = plan_gpu_backends("auto", None, true, true, AutoRenderer::WgpuFirst);
        assert_eq!(win.candidates, vec!["wgpu", "glow"]);
        assert!(win.is_auto);
        assert!(!win.used_cache);

        let non_win = plan_gpu_backends("auto", None, true, true, AutoRenderer::GlowFirst);
        assert_eq!(non_win.candidates, vec!["glow", "wgpu"]);
        assert!(non_win.is_auto);
        assert!(!non_win.used_cache);

        let glow_only =
            plan_gpu_backends("auto", Some("wgpu"), false, true, AutoRenderer::WgpuFirst);
        assert_eq!(glow_only.candidates, vec!["glow"]);
        assert!(!glow_only.used_cache);

        let wgpu_only =
            plan_gpu_backends("auto", Some("glow"), true, false, AutoRenderer::WgpuFirst);
        assert_eq!(wgpu_only.candidates, vec!["wgpu"]);
        assert!(!wgpu_only.used_cache);
    }

    #[test]
    fn gpu_backend_remote_desktop_recognizes_windows_metric_and_ignores_old_success_cache() {
        let (fingerprint, order) =
            gpu_environment_from("windows", "x86_64", "BOX", "", true, false);
        let (rdp_named, _) =
            gpu_environment_from("windows", "x86_64", "BOX", "RDP-Tcp#3", false, false);
        let (_, desktop) =
            gpu_environment_from("windows", "x86_64", "BOX", "Console", false, false);
        assert_eq!(fingerprint, rdp_named);
        assert_eq!(order, AutoRenderer::GlowFirst);
        assert_eq!(desktop, AutoRenderer::WgpuFirst);
        let mut prefs = UiPrefs::default();
        for legacy in ["windows-x86_64|BOX|rdp", "windows-x86_64|BOX|console"] {
            prefs.set_gpu_backend("wgpu", legacy);
            let plan = plan_gpu_backends(
                "auto",
                prefs.cached_gpu_backend(&fingerprint),
                true,
                true,
                order,
            );
            assert_eq!(plan.candidates, ["glow", "wgpu"]);
            assert!(!plan.used_cache);
        }
        // A successful fallback under the new session policy is reusable.
        prefs.set_gpu_backend("wgpu", &fingerprint);
        let fallback = plan_gpu_backends(
            "auto",
            prefs.cached_gpu_backend(&fingerprint),
            true,
            true,
            order,
        );
        assert_eq!(fallback.candidates, ["wgpu", "glow"]);
        assert!(fallback.used_cache);
        let (_, explicit_api) = gpu_environment_from("windows", "x86_64", "BOX", "", true, true);
        let api_plan = plan_gpu_backends("auto", Some("glow"), true, true, explicit_api);
        assert_eq!(api_plan.candidates, ["wgpu", "glow"]);
        assert!(!api_plan.used_cache);
        assert_eq!(
            plan_gpu_backends("glow", None, true, true, explicit_api).candidates,
            ["glow"]
        );
        assert_eq!(
            plan_gpu_backends("wgpu", None, true, true, order).candidates,
            ["wgpu"]
        );
        assert_eq!(
            plan_gpu_backends("auto", None, true, false, order).candidates,
            ["wgpu"]
        );
    }

    #[test]
    fn gpu_backend_env_and_cli_overrides_take_precedence() {
        assert_eq!(resolve_backend_request(None, None, None), "auto");
        assert_eq!(resolve_backend_request(None, None, Some("glow")), "glow");
        assert_eq!(
            resolve_backend_request(None, Some("wgpu"), Some("glow")),
            "wgpu"
        );
        assert_eq!(
            resolve_backend_request(Some("glow"), Some("wgpu"), Some("wgpu")),
            "glow"
        );

        let env_glow = plan_gpu_backends("glow", Some("wgpu"), true, true, AutoRenderer::WgpuFirst);
        assert_eq!(env_glow.candidates, vec!["glow"]);
        assert!(!env_glow.is_auto);
        assert!(!env_glow.used_cache);

        let env_wgpu = plan_gpu_backends("wgpu", Some("glow"), true, true, AutoRenderer::WgpuFirst);
        assert_eq!(env_wgpu.candidates, vec!["wgpu"]);
        assert!(!env_wgpu.is_auto);
        assert!(!env_wgpu.used_cache);
    }

    #[test]
    fn gpu_backend_persistence_env_invalidation_and_fallback_reset() {
        let _env = crate::test_env::TestEnv::new("gpu-backend-persist");
        let fp_console =
            gpu_environment_from("windows", "x86_64", "WORKSTATION", "Console", false, false).0;
        let fp_rdp_1 = gpu_environment_from(
            "windows",
            "x86_64",
            "WORKSTATION",
            "RDP-Tcp#1",
            false,
            false,
        )
        .0;
        let fp_rdp_42 = gpu_environment_from(
            "windows",
            "x86_64",
            "WORKSTATION",
            "RDP-Tcp#42",
            false,
            false,
        )
        .0;
        assert_eq!(fp_rdp_1, fp_rdp_42, "RDP 会话编号变化不应导致重复探测");
        assert_ne!(fp_console, fp_rdp_1, "本机桌面与 RDP 会话应区分缓存环境");

        // 保留其它用户偏好
        let mut init = UiPrefs::default();
        init.user_name = "李四".into();
        init.spotlight = true;
        init.save();

        persist_probed_gpu_backend("glow", &fp_console);
        let loaded = UiPrefs::load();
        assert_eq!(loaded.user_name, "李四");
        assert!(loaded.spotlight);
        assert_eq!(loaded.cached_gpu_backend(&fp_console), Some("glow"));
        assert_eq!(loaded.cached_gpu_backend(&fp_rdp_1), None);

        let hit_plan = plan_gpu_backends(
            "auto",
            loaded.cached_gpu_backend(&fp_console),
            true,
            true,
            AutoRenderer::WgpuFirst,
        );
        assert_eq!(hit_plan.candidates, vec!["glow", "wgpu"]);
        assert!(hit_plan.used_cache);

        let rdp_plan = plan_gpu_backends(
            "auto",
            loaded.cached_gpu_backend(&fp_rdp_1),
            true,
            true,
            AutoRenderer::GlowFirst,
        );
        assert_eq!(rdp_plan.candidates, vec!["glow", "wgpu"]);
        assert!(!rdp_plan.used_cache);

        // 模拟缓存后端失效后的回退清除
        reset_cached_gpu_backend();
        let after_reset = UiPrefs::load();
        assert_eq!(after_reset.user_name, "李四");
        assert!(after_reset.spotlight);
        assert!(after_reset.gpu_backend.is_empty());
        assert_eq!(after_reset.cached_gpu_backend(&fp_console), None);
    }

    #[test]
    fn wgpu_present_policy_avoids_vsync_lockstep_only_in_remote_desktop_sessions() {
        let local = wgpu_present_policy(is_remote_desktop_from("windows", "Console", false));
        assert_eq!(local.strategy, WgpuPresentStrategy::VsyncLowLatency);
        assert_eq!(local.desired_maximum_frame_latency, 1);

        let rdp_metric = wgpu_present_policy(is_remote_desktop_from("windows", "", true));
        assert_eq!(rdp_metric.strategy, WgpuPresentStrategy::RemoteDesktopNoVsync);
        assert_eq!(rdp_metric.desired_maximum_frame_latency, 2);

        let rdp_session = wgpu_present_policy(is_remote_desktop_from("windows", "RDP-Tcp#0", false));
        assert_eq!(rdp_session.strategy, WgpuPresentStrategy::RemoteDesktopNoVsync);
        assert_eq!(rdp_session.desired_maximum_frame_latency, 2);

        let linux = wgpu_present_policy(is_remote_desktop_from("linux", "rdp-like", true));
        assert_eq!(linux.strategy, WgpuPresentStrategy::VsyncLowLatency);
        assert_eq!(linux.desired_maximum_frame_latency, 1);
    }
}

// ---------------------------------------------------------------- 工作表视图

/// 一个保存下来的工作表视图（缩放 + 冻结 + 选区）
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SavedView {
    pub name: String,
    pub sheet_name: String,
    pub source_part: Option<String>,
    #[serde(skip)]
    pub sheet_identity: Option<u64>,
    pub zoom: f32,
    pub freeze: Option<(u32, u32)>,
    pub sel: (u32, u32),
}

pub(crate) fn views_path(key: &str) -> Option<std::path::PathBuf> {
    // 文件名用「路径的十六进制摘要」，避免中文/空格/超长路径出问题
    let mut h: u64 = 1469598103934665603;
    for b in key.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(1099511628211);
    }
    Some(
        crate::update::app_dir_opt()?
            .join("views")
            .join(format!("{h:016x}.ini")),
    )
}

impl SavedView {
    pub fn target(&self, wb: &sheetcore::Workbook) -> Option<usize> {
        let id = self.sheet_identity?;
        wb.sheets.iter().position(|sh| sh.identity == id)
    }

    fn to_line(&self) -> String {
        serde_json::to_string(self).expect("sheet view contains only scalar fields")
    }

    fn from_line(line: &str) -> Option<Self> {
        if let Ok(v) = serde_json::from_str(line) {
            return Some(v);
        }
        // Old ordinals cannot identify the original sheet. Keep the entry visible for replacement.
        let parts: Vec<&str> = line.split('|').collect();
        if parts.len() != 5 {
            return None;
        }
        let freeze = if parts[3] == "-" {
            None
        } else {
            let (a, b) = parts[3].split_once(',')?;
            Some((a.parse().ok()?, b.parse().ok()?))
        };
        let (sr, sc) = parts[4].split_once(',')?;
        Some(Self {
            name: parts[0].to_string(),
            sheet_name: String::new(),
            source_part: None,
            sheet_identity: None,
            zoom: parts[2].parse().ok()?,
            freeze,
            sel: (sr.parse().ok()?, sc.parse().ok()?),
        })
    }
}

/// Resolve once on open. Deleting and recreating the sheet under the same
/// name must not retarget an existing view.
pub fn bind_views(wb: &sheetcore::Workbook, mut views: Vec<SavedView>) -> Vec<SavedView> {
    for v in &mut views {
        v.sheet_identity = wb.sheets.iter().find(|s| {
            let binding = wb.committed_sheet_binding(s.identity)
                .or_else(|| s.source_part.as_deref().map(|part| (s.name(), part)));
            !v.sheet_name.is_empty()
                && binding.is_some_and(|(name, part)| name == v.sheet_name && v.source_part.as_deref() == Some(part))
        }).map(|s| s.identity);
    }
    views
}

/// The save receipt assigns worksheet parts by session identity. Refresh both
/// names and parts before a future open can mistake a replacement for the original.
pub(crate) fn refresh_views_after_save(
    wb: &sheetcore::Workbook,
    views: &mut [SavedView],
    new_path: bool,
) {
    if views.is_empty() || wb.biff8_source.is_some() { return; }
    let Some(path) = &wb.path else { return };
    let mut changed = new_path;
    let mut touched = std::collections::HashSet::new();
    // An unbound in-memory workbook can still supply its own explicit parts.
    // Once a package exists, only that receipt can confirm a restored tab.
    let fallback: std::collections::HashMap<_, _> = if wb.sheets.iter()
        .any(|s| wb.committed_sheet_binding(s.identity).is_some())
    {
        Default::default()
    } else {
        wb.sheets.iter().map(|sh| (sh.identity, sh)).collect()
    };
    for v in views.iter_mut() {
        // Failure to bind an old view is not proof of a saved sheet deletion.
        let Some(id) = v.sheet_identity else { continue };
        let (name, part) = wb.committed_sheet_binding(id)
            .map(|(name, part)| (name, Some(part)))
            .or_else(|| fallback.get(&id).map(|s| (s.name(), s.source_part.as_deref())))
            .unwrap_or(("", None));
        if v.sheet_name != name || v.source_part.as_deref() != part {
            // Keep the session identity for undo, but invalidate deleted sheets on disk.
            v.sheet_name = name.to_owned();
            v.source_part = part.map(str::to_owned);
            touched.insert(v.name.clone());
            changed = true;
        }
    }
    if changed {
        // 只提交发生工作表绑定变化的项目，保留其他窗口刚添加或修改的视图。
        let Some(p) = views_path(&path.to_string_lossy()) else { return };
        let Ok(_guard) = lock_settings(&p) else { return };
        let Ok(text) = read_settings(&p) else { return };
        let Some(mut saved): Option<Vec<_>> = text.lines().filter(|l| !l.trim().is_empty())
            .map(SavedView::from_line).collect() else { return };
        for v in views.iter().filter(|v| new_path || touched.contains(&v.name)) {
            if let Some(prev) = saved.iter_mut().find(|item| item.name == v.name) {
                prev.source_part = v.source_part.clone();
                prev.sheet_name.clone_from(&v.sheet_name);
            } else {
                saved.push(v.clone());
            }
        }
        let _ = write_views(&p, &saved);
    }
}

/// 读某个工作簿保存的视图
pub fn load_views(key: &str) -> Vec<SavedView> {
    if key.is_empty() { return Vec::new(); }
    let Some(p) = views_path(key) else {
        return Vec::new();
    };
    let Ok(text) = std::fs::read_to_string(p) else {
        return Vec::new();
    };
    text.lines().filter_map(SavedView::from_line).collect()
}

fn write_views(p: &std::path::Path, views: &[SavedView]) -> anyhow::Result<()> {
    if views.is_empty() {
        match std::fs::remove_file(p) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => return Ok(()),
        }
    }
    let text: String = views.iter().map(|v| format!("{}\n", v.to_line())).collect();
    sheetcore::atomic_file::write(p, text.as_bytes())?;
    Ok(())
}

/// 在同一个文件锁内合并一项命名视图。首次打开的辅助回包可能尚未到达。
/// 拒绝读写或解析失败时，不改变内存列表、选中项或磁盘内容。
pub(crate) fn edit_saved_view(
    wb: &sheetcore::Workbook,
    views: &mut Vec<SavedView>,
    active: &mut Option<usize>,
    name: &str,
    value: Option<SavedView>,
    persistent: bool,
) -> anyhow::Result<()> {
    let target = if persistent || (wb.path.is_some() && wb.biff8_source.is_none()) {
        let key = wb.path.as_ref().ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?.to_string_lossy();
        let p = views_path(&key).filter(|_| !key.is_empty()).ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?;
        let guard = lock_settings(&p)?;
        Some((p, guard))
    } else { None };
    let mut next = if let Some((p, _)) = &target {
        let text = read_settings(p)?;
        let saved: Vec<_> = text.lines().filter(|l| !l.trim().is_empty())
            .map(|l| SavedView::from_line(l).ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidData)))
            .collect::<Result<_, _>>()?;
        let mut merged = bind_views(wb, saved);
        for current in views.iter() {
            let found = merged.iter_mut().find(|v| v.name == current.name);
            if let Some(v) = found {
                // 同一份视图已经在本次会话绑定过，保留原身份，不能误指向重建的同名工作表。
                if v.sheet_name == current.sheet_name && v.source_part == current.source_part {
                    v.sheet_identity = current.sheet_identity;
                }
            } else if current.source_part.is_none() {
                merged.push(current.clone());
            }
        }
        merged
    } else {
        views.clone()
    };
    let index = next.iter().position(|v| v.name == name);
    let selected = if let Some(v) = value {
        let i = index.unwrap_or(next.len());
        if i == next.len() { next.push(v); } else { next[i] = v; }
        Some(i)
    } else {
        if let Some(i) = index { next.remove(i); }
        None
    };
    if persistent && let Some((p, _)) = &target {
        write_views(p, &next)?;
    }
    *views = next;
    *active = selected;
    Ok(())
}

/// 写某个工作簿的视图（空列表 = 删文件）
pub fn save_views(key: &str, views: &[SavedView]) {
    let Some(p) = views_path(key).filter(|_| !key.is_empty()) else { return };
    let Ok(_guard) = lock_settings(&p) else { return };
    let _ = write_views(&p, views);
}

#[cfg(test)]
mod view_tests {
    use super::*;

    #[test]
    fn saved_view_line_roundtrip() {
        let v = SavedView {
            name: "看一季度".into(),
            sheet_name: "Sheet3".into(),
            source_part: None,
            sheet_identity: None,
            zoom: 1.25,
            freeze: Some((1, 2)),
            sel: (10, 3),
        };
        let line = v.to_line();
        assert_eq!(SavedView::from_line(&line).as_ref(), Some(&v));
        let none = SavedView {
            freeze: None,
            ..v.clone()
        };
        assert_eq!(SavedView::from_line(&none.to_line()), Some(none));
    }

    #[test]
    fn persisted_views_rebind_by_name_and_part_and_decline_legacy_ordinals() {
        let env = crate::test_env::TestEnv::new("sheet-view-reload");
        let mut wb = sheetcore::Workbook::new_blank();
        let path = env.root().join("views.xlsx");
        wb.path = Some(path.clone());
        wb.sheets[0].name = "Budget|2026".into();
        wb.sheets[0].source_part = Some("xl/worksheets/sheet3.xml".into());
        let v = SavedView {
            name: "Totals|USD".into(),
            sheet_name: wb.sheets[0].name.clone(),
            source_part: wb.sheets[0].source_part.clone(),
            sheet_identity: Some(wb.sheets[0].identity),
            zoom: 1.5,
            ..Default::default()
        };
        let reloaded = SavedView::from_line(&v.to_line()).unwrap();
        assert_eq!(reloaded.sheet_identity, None);
        wb.sheets.insert(0, sheetcore::Sheet::new("New"));
        let legacy = SavedView::from_line("Totals|0|1.5|-|0,0").unwrap();
        let views = bind_views(&wb, vec![reloaded.clone(), legacy]);
        assert_eq!(views[0].target(&wb), Some(1));
        assert_eq!(views[1].target(&wb), None);
        wb.sheets[1].source_part = None;
        assert_eq!(bind_views(&wb, vec![reloaded])[0].target(&wb), None);
        let mut fresh = vec![SavedView { source_part: None, ..v }];
        assert_eq!(bind_views(&wb, fresh.clone())[0].target(&wb), None);
        wb.sheets[1].name = "Renamed".into();
        wb.sheets[1].source_part = Some("xl/worksheets/sheet2.xml".into());
        wb.sheets.push(sheetcore::Sheet::new("Budget|2026"));
        refresh_views_after_save(&wb, &mut fresh, false);
        let key = path.to_string_lossy();
        assert_eq!(bind_views(&wb, load_views(&key))[0].target(&wb), Some(1));
        wb.sheets[1] = sheetcore::Sheet::new("Renamed");
        wb.sheets[1].source_part = Some("xl/worksheets/sheet2.xml".into());
        refresh_views_after_save(&wb, &mut fresh, false);
        assert_eq!(bind_views(&wb, load_views(&key))[0].target(&wb), None);
    }

    #[test]
    fn views_file_roundtrip() {
        let dir = crate::test_env::scratch("views");
        std::fs::create_dir_all(&dir).unwrap();
        // 直接测文件格式（不经过 LOCALAPPDATA）
        let file = dir.join("v.ini");
        let views = vec![
            SavedView {
                name: "A".into(),
                sheet_name: "Sheet1".into(),
                source_part: None,
                sheet_identity: None,
                zoom: 1.0,
                freeze: None,
                sel: (0, 0),
            },
            SavedView {
                name: "B".into(),
                sheet_name: "Sheet2".into(),
                source_part: None,
                sheet_identity: None,
                zoom: 1.5,
                freeze: Some((0, 1)),
                sel: (3, 4),
            },
        ];
        let text: String = views.iter().map(|v| format!("{}\n", v.to_line())).collect();
        std::fs::write(&file, &text).unwrap();
        let back: Vec<SavedView> = std::fs::read_to_string(&file)
            .unwrap()
            .lines()
            .filter_map(SavedView::from_line)
            .collect();
        assert_eq!(back, views);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn name_onboarded_roundtrips_and_defaults_false() {
        assert!(!UiPrefs::default().name_onboarded);
        let dir = crate::test_env::scratch("ui-prefs-name-onboarded");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("ui.ini");
        let p = UiPrefs {
            name_onboarded: true,
            ..UiPrefs::default()
        };
        p.save_to(&file);
        let got = UiPrefs::load_from(&file);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(got.name_onboarded);
    }

    #[test]
    fn tabular_nums_and_mica_backdrop_roundtrip_and_keep_legacy_ini_compat() {
        let dir = crate::test_env::scratch("ui-prefs-mica-tnum");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("ui.ini");

        // Defaults must be enabled for both financial tabular numerals and Win11 Mica backdrop.
        let def = UiPrefs::default();
        assert!(def.tabular_nums);
        assert!(def.mica_backdrop);

        // Legacy ui.ini lacking the new keys must default both flags to `true`.
        std::fs::write(&file, "theme=2\ncompact_ribbon=1\n").unwrap();
        let legacy = UiPrefs::load_from(&file);
        assert_eq!(legacy.theme, 2);
        assert!(legacy.compact_ribbon);
        assert!(legacy.tabular_nums);
        assert!(legacy.mica_backdrop);

        // Roundtrip all four boolean combinations.
        for (tnum, mica) in [(false, false), (true, false), (false, true), (true, true)] {
            let prefs = UiPrefs {
                tabular_nums: tnum,
                mica_backdrop: mica,
                ..UiPrefs::default()
            };
            prefs.save_to(&file);
            let loaded = UiPrefs::load_from(&file);
            assert_eq!(loaded.tabular_nums, tnum);
            assert_eq!(loaded.mica_backdrop, mica);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backup_center_prefs_roundtrip_clamp_and_keep_legacy_ini_compat() {
        let dir = crate::test_env::scratch("ui-prefs-backup-center");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("ui.ini");

        let def = UiPrefs::default();
        assert!(def.backup_enabled);
        assert_eq!(def.backup_interval_secs, 300);
        assert!(def.backup_on_save);
        assert_eq!(def.backup_max_mb, 1024);
        assert_eq!(def.backup_max_versions, 50);
        assert_eq!(def.backup_retain_days, 30);

        // Legacy ui.ini lacking backup keys falls back to defaults.
        std::fs::write(&file, "theme=1\nautorecover=1\nlocal_history=1\n").unwrap();
        let legacy = UiPrefs::load_from(&file);
        assert!(legacy.backup_enabled);
        assert_eq!(legacy.backup_interval_secs, 300);
        assert!(legacy.backup_on_save);
        assert_eq!(legacy.backup_max_mb, 1024);
        assert_eq!(legacy.backup_max_versions, 50);
        assert_eq!(legacy.backup_retain_days, 30);

        let custom = UiPrefs {
            backup_enabled: false,
            backup_interval_secs: 600,
            backup_on_save: false,
            backup_max_mb: 2048,
            backup_max_versions: 120,
            backup_retain_days: 0,
            ..UiPrefs::default()
        };
        custom.save_to(&file);
        let back = UiPrefs::load_from(&file);
        assert!(!back.backup_enabled);
        assert_eq!(back.backup_interval_secs, 600);
        assert!(!back.backup_on_save);
        assert_eq!(back.backup_max_mb, 2048);
        assert_eq!(back.backup_max_versions, 120);
        assert_eq!(back.backup_retain_days, 0);

        // Out-of-range values are clamped on load and save.
        std::fs::write(
            &file,
            "backup_interval_secs=5\nbackup_max_mb=16\nbackup_max_versions=1\nbackup_retain_days=99999\n",
        )
        .unwrap();
        let clamped = UiPrefs::load_from(&file);
        assert_eq!(clamped.backup_interval_secs, 60);
        assert_eq!(clamped.backup_max_mb, 128);
        assert_eq!(clamped.backup_max_versions, 5);
        assert_eq!(clamped.backup_retain_days, 3650);

        let high = UiPrefs {
            backup_interval_secs: 99999,
            backup_max_mb: 99999,
            backup_max_versions: 9999,
            backup_retain_days: 99999,
            ..UiPrefs::default()
        };
        high.save_to(&file);
        let back_high = UiPrefs::load_from(&file);
        assert_eq!(back_high.backup_interval_secs, 3600);
        assert_eq!(back_high.backup_max_mb, 10240);
        assert_eq!(back_high.backup_max_versions, 500);
        assert_eq!(back_high.backup_retain_days, 3650);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn l6_ui_prefs_save_to_is_atomic_replaces_existing_and_leaves_no_temp_files() {
        let env = crate::test_env::TestEnv::new("save-ocr-l6-ui-prefs");
        let dir = env.path("prefs_atomic");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("ui.ini");

        let p1 = UiPrefs {
            user_name: "甲会计".into(),
            autosave: true,
            backup_interval_secs: 180,
            ..UiPrefs::default()
        };
        p1.save_to(&file);
        assert_eq!(UiPrefs::load_from(&file).user_name, "甲会计");

        let p2 = UiPrefs {
            user_name: "乙复核".into(),
            autosave: false,
            backup_interval_secs: 600,
            ..UiPrefs::default()
        };
        p2.save_to(&file);
        let got = UiPrefs::load_from(&file);
        assert_eq!(got.user_name, "乙复核");
        assert!(!got.autosave);
        assert_eq!(got.backup_interval_secs, 600);

        // Concurrent saves from multiple threads must leave a complete, parseable `ui.ini`
        // and zero leftover `.tmp-*` sibling files.
        let mut handles = Vec::new();
        for tid in 0..4usize {
            let f = file.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..10usize {
                    let prefs = UiPrefs {
                        user_name: format!("并发用户{tid}_{i}"),
                        autosave: (tid + i) % 2 == 0,
                        backup_interval_secs: 120 + (tid as u32) * 60,
                        ..UiPrefs::default()
                    };
                    prefs.save_to(&f);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let final_prefs = UiPrefs::load_from(&file);
        assert!(
            final_prefs.user_name.starts_with("并发用户"),
            "ui.ini must remain complete and uncorrupted: {:?}",
            final_prefs.user_name
        );
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "L6: temp files leaked: {leftovers:?}");
    }
}

#[cfg(test)]
mod m5p2c_o_prefs;
