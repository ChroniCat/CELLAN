use crate::ai_runtime::protocol::{ApprovalPolicy, ModelProviderConfig, ReasoningEffort, WireApi};
use crate::ai_runtime::traits::{McpServerConfig, SandboxBackendKind};
use crate::update;
use std::path::{Path, PathBuf};

const DEFAULT_PROVIDER_ID: &str = "deepseek-local";
const DEFAULT_DISPLAY_NAME: &str = "AI 助手";
const DEFAULT_BASE_URL: &str = "https://deepseek.hollantex.net/v1";
const DEFAULT_MODEL: &str = "deepseek-v4.1-flash";

const AI_KEY_DPAPI_ENTROPY: &[u8] = b"CELLAN-AI-CONFIG-V1";
const AI_MCP_DPAPI_ENTROPY: &[u8] = b"CELLAN-AI-MCP-V1";
const AI_KEY_DPAPI_PREFIX: &str = "dpapi:";

/// String SID of the account running this process.
#[cfg(windows)]
fn current_user_sid() -> Result<String, String> {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn ConvertSidToStringSidW(sid: *const std::ffi::c_void, out: *mut *mut u16) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(memory: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
    }
    let fail = || format!("无法读取当前用户标识：{}", std::io::Error::last_os_error());
    let mut token: HANDLE = std::ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(fail());
    }
    // `u64` elements keep the buffer aligned for `TOKEN_USER`.
    let mut buf = [0u64; 32];
    let mut needed = 0u32;
    let read = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr().cast(),
            std::mem::size_of_val(&buf) as u32,
            &mut needed,
        )
    };
    let read_err = (read == 0).then(fail);
    unsafe { CloseHandle(token) };
    if let Some(err) = read_err {
        return Err(err);
    }
    let user = unsafe { &*buf.as_ptr().cast::<TOKEN_USER>() };
    let mut raw: *mut u16 = std::ptr::null_mut();
    if unsafe { ConvertSidToStringSidW(user.User.Sid.cast(), &mut raw) } == 0 || raw.is_null() {
        return Err(fail());
    }
    let mut len = 0usize;
    while unsafe { *raw.add(len) } != 0 {
        len += 1;
    }
    let sid = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(raw, len) });
    unsafe { LocalFree(raw.cast()) };
    Ok(sid)
}

/// Restricts a sensitive config file's DACL to the current user, Owner (`OW`) and LocalSystem
/// (`SY`), blocking inherited ACEs so other local accounts cannot read `ai.ini`.
///
/// The user is named explicitly because a file written while elevated is owned by the
/// Administrators group: with `OW` alone, the same user could no longer read the settings
/// after starting CELLAN normally.
#[cfg(windows)]
fn restrict_owner_only_file(path: &Path) -> Result<(), String> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            input: *const u16,
            revision: u32,
            descriptor: *mut *mut c_void,
            size: *mut u32,
        ) -> i32;
        fn SetFileSecurityW(path: *const u16, information: u32, descriptor: *mut c_void) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
    }
    const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;
    const PROTECTED_DACL_SECURITY_INFORMATION: u32 = 0x8000_0000;
    let acl: Vec<u16> = format!("D:P(A;;FA;;;OW)(A;;FA;;;SY)(A;;FA;;;{})", current_user_sid()?)
        .encode_utf16()
        .chain([0])
        .collect();
    let mut descriptor = std::ptr::null_mut();
    let created = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            acl.as_ptr(),
            1,
            &mut descriptor,
            std::ptr::null_mut(),
        )
    };
    if created == 0 || descriptor.is_null() {
        return Err(format!(
            "无法创建配置文件安全描述符：{}",
            std::io::Error::last_os_error()
        ));
    }
    let path_w: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let assigned = unsafe {
        SetFileSecurityW(
            path_w.as_ptr(),
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            descriptor,
        )
    };
    let error = (assigned == 0).then(std::io::Error::last_os_error);
    unsafe { LocalFree(descriptor) };
    if let Some(error) = error {
        return Err(format!("设置配置文件仅所有者可读权限失败：{error}"));
    }
    Ok(())
}

#[cfg(not(windows))]
fn restrict_owner_only_file(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("设置配置文件权限失败：{e}"))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// AI 工具与 Python 沙箱执行确认模式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AiExecutionMode {
    /// 手动确认（默认）：覆盖、格式/结构变更与 Python 沙箱执行前均需用户确认。
    #[default]
    Confirm,
    /// 自动模式：可一键撤销的表内编辑、排版与不写外盘的 Python 脚本自动执行；
    /// 仅清空/去重/删行列/删批注/删分析对象与向 `/output` 外盘导出前确认。
    Auto,
    /// 跳过确认模式：所有工具调用与 Python 沙箱全程免确认自动执行（仍受只读目录、
    /// `/output` 仅新建、进程资源上限、工作表保护、协作锁与一键撤销约束；
    /// 取消或放宽工作表保护始终先询问）。
    Turbo,
}

impl AiExecutionMode {
    pub const ALL: [Self; 3] = [Self::Confirm, Self::Auto, Self::Turbo];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Confirm => "confirm",
            Self::Auto => "auto",
            Self::Turbo => "turbo",
        }
    }

    #[must_use]
    pub fn from_str_opt(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "confirm" | "manual" => Some(Self::Confirm),
            "auto" => Some(Self::Auto),
            "turbo" => Some(Self::Turbo),
            _ => None,
        }
    }

    #[must_use]
    pub const fn persisted_mode(self) -> Self {
        match self {
            Self::Confirm => Self::Confirm,
            Self::Auto | Self::Turbo => Self::Auto,
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Confirm => "手动",
            Self::Auto => "自动",
            Self::Turbo => "跳过确认",
        }
    }

    #[must_use]
    #[allow(dead_code)]
    pub const fn short_tip(self) -> &'static str {
        match self {
            Self::Confirm => "手动确认：覆盖单元格、格式/结构修改与 Python 脚本执行前逐项确认",
            Self::Auto => "自动模式：常规表内写入、排版与不写外盘的 Python 自动执行（均支持一键撤销）；批量覆盖已有数据（≥50 格）、清空/去重/删除或向 /output 外盘导出前确认",
            Self::Turbo => "高风险 · 仅本次会话。删除行列、清空内容、去重、批量覆盖及导出文件等高风险操作都将跳过确认直接执行（取消工作表保护仍会先询问；重启后自动恢复已保存的安全模式）",
        }
    }

    #[must_use]
    pub const fn to_approval_policy(self) -> ApprovalPolicy {
        match self {
            Self::Confirm => ApprovalPolicy::AskEveryMutation,
            Self::Auto => ApprovalPolicy::OnRequest,
            Self::Turbo => ApprovalPolicy::Never,
        }
    }

    #[must_use]
    #[allow(dead_code)]
    pub const fn switch_status_text(self) -> &'static str {
        match self {
            Self::Confirm => "已切换至手动模式",
            Self::Auto => "已切换至自动模式",
            Self::Turbo => "已开启跳过确认（仅本次会话）",
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct AiConfig {
    pub provider_id: String,
    pub display_name: String,
    pub base_url: String,
    /// 用户为当前模型服务配置的个人密钥。
    pub api_key: String,
    pub model: String,
    /// Exact private-network endpoint explicitly selected for keyless local inference.
    pub trusted_lan_endpoint: String,
    pub confirm_blank_writes: bool,
    pub execution_mode: AiExecutionMode,
    pub native_tools: bool,
    pub allow_unframed_text: bool,
    /// Wire protocol dialect: `Auto` (default) / `Responses` / `ChatCompletions`.
    pub wire_api: WireApi,
    /// Optional reasoning effort level (`None` = 默认/由模型决定).
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Python sandbox execution engine: `Monty` (default) / `OsPython`.
    pub code_backend: SandboxBackendKind,
    /// Optional explicit path to `python.exe` when `OsPython` backend is selected.
    pub python_exe_path: String,
    /// Automatically fall back to built-in Monty sandbox when OS Python is unavailable.
    pub fallback_to_monty: bool,
    /// Persist JSONL rollout logs for session audit and recovery (`TestEnv`-isolated).
    pub enable_rollout: bool,
    /// Configured external stdio MCP servers.
    pub mcp_servers: Vec<McpServerConfig>,
}

impl std::fmt::Debug for AiConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mcp_names: Vec<&str> = self.mcp_servers.iter().map(|s| s.name.as_str()).collect();
        f.debug_struct("AiConfig")
            .field("provider_id", &self.provider_id)
            .field("display_name", &self.display_name)
            .field("base_url", &self.base_url)
            .field(
                "api_key",
                if self.api_key.is_empty() {
                    &""
                } else {
                    &"<redacted>"
                },
            )
            .field("model", &self.model)
            .field("execution_mode", &self.execution_mode)
            .field("native_tools", &self.native_tools)
            .field("allow_unframed_text", &self.allow_unframed_text)
            .field("wire_api", &self.wire_api)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("code_backend", &self.code_backend)
            .field("python_exe_path", &self.python_exe_path)
            .field("fallback_to_monty", &self.fallback_to_monty)
            .field("enable_rollout", &self.enable_rollout)
            .field("mcp_servers", &mcp_names)
            .finish()
    }
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            provider_id: DEFAULT_PROVIDER_ID.into(),
            display_name: DEFAULT_DISPLAY_NAME.into(),
            base_url: DEFAULT_BASE_URL.into(),
            api_key: String::new(),
            model: DEFAULT_MODEL.into(),
            trusted_lan_endpoint: String::new(),
            confirm_blank_writes: true,
            execution_mode: AiExecutionMode::Confirm,
            native_tools: true,
            allow_unframed_text: false,
            wire_api: WireApi::Auto,
            reasoning_effort: None,
            code_backend: SandboxBackendKind::Monty,
            python_exe_path: String::new(),
            fallback_to_monty: true,
            enable_rollout: true,
            mcp_servers: Vec::new(),
        }
    }
}

pub(crate) const fn wire_api_as_str(wire: WireApi) -> &'static str {
    match wire {
        WireApi::Auto => "auto",
        WireApi::Responses => "responses",
        WireApi::ChatCompletions => "chat_completions",
    }
}

pub(crate) fn wire_api_from_str(raw: &str) -> Option<WireApi> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Some(WireApi::Auto),
        "responses" => Some(WireApi::Responses),
        "chat_completions" | "chat" => Some(WireApi::ChatCompletions),
        _ => None,
    }
}

pub(crate) const fn code_backend_as_str(kind: SandboxBackendKind) -> &'static str {
    match kind {
        SandboxBackendKind::Monty => "monty",
        SandboxBackendKind::OsPython => "os_python",
    }
}

pub(crate) fn code_backend_from_str(raw: &str) -> Option<SandboxBackendKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "monty" => Some(SandboxBackendKind::Monty),
        "os_python" | "ospython" | "python" => Some(SandboxBackendKind::OsPython),
        _ => None,
    }
}

fn config_path() -> Option<PathBuf> {
    #[cfg(test)]
    {
        let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from)?;
        if !base.starts_with(crate::test_env::run_root()) {
            return None;
        }
    }
    Some(update::app_dir_opt()?.join("ai.ini"))
}

impl AiConfig {
    pub fn has_api_key(&self) -> bool {
        !self.api_key.trim().is_empty()
    }

    pub(crate) fn validate_endpoint(&self) -> Result<(), String> {
        self.endpoint().map(|_| ())
    }

    pub fn to_provider_config(&self) -> ModelProviderConfig {
        ModelProviderConfig {
            provider_id: self.provider_id.clone(),
            base_url: self.base_url.clone(),
            api_key: self.api_key.clone(),
            model: self.model.clone(),
            wire_api: self.wire_api,
            reasoning_effort: self.reasoning_effort,
            trusted_lan_endpoint: self.trusted_lan_endpoint.clone(),
            native_tools: self.native_tools,
            allow_unframed_text: self.allow_unframed_text,
            ..ModelProviderConfig::default()
        }
    }

    #[cfg(test)]
    pub fn load_from(path: &Path) -> Self {
        Self::read_config(path).0
    }

    #[cfg(test)]
    pub(super) fn evaluation_config(path: &Path) -> Result<Self, String> {
        // Evaluation is read-only, even when an older profile would be migrated on launch.
        let txt = std::fs::read_to_string(path).map_err(|_| "无法读取模型设置")?;
        let (cfg, _) = Self::parse_config(&txt, Self {
            base_url: String::new(),
            model: String::new(),
            ..Self::default()
        });
        cfg.endpoint()?;
        Ok(cfg)
    }

    fn parse_config(txt: &str, mut cfg: Self) -> (Self, bool) {
        let mut legacy_key = false;
        for line in txt.lines() {
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let v = v.trim();
            match k.trim() {
                "provider_id" if !v.is_empty() => cfg.provider_id = v.to_string(),
                "display_name" if !v.is_empty() => {
                    cfg.display_name = if v == "DeepSeek Local H200" {
                        DEFAULT_DISPLAY_NAME.to_string()
                    } else {
                        v.to_string()
                    };
                }
                "base_url" if !v.is_empty() => cfg.base_url = v.to_string(),
                "trusted_lan_endpoint" => cfg.trusted_lan_endpoint = v.to_owned(),
                "confirm_blank_writes" => cfg.confirm_blank_writes = v != "0",
                "execution_mode" => {
                    if let Some(mode) = AiExecutionMode::from_str_opt(v) {
                        cfg.execution_mode = mode.persisted_mode();
                    }
                }
                // 旧版本用这个占位符指代随程序分发的密钥；新版使用 DPAPI 加密落盘。
                "api_key" => {
                    cfg.api_key = if v == "@builtin" || v.is_empty() {
                        String::new()
                    } else if let Some(hex_blob) = v.strip_prefix(AI_KEY_DPAPI_PREFIX) {
                        hex::decode(hex_blob)
                            .ok()
                            .and_then(|blob| {
                                sheetcore::audit::dpapi_unprotect(&blob, AI_KEY_DPAPI_ENTROPY).ok()
                            })
                            .and_then(|plain| String::from_utf8(plain).ok())
                            .unwrap_or_default()
                    } else {
                        legacy_key = true;
                        v.into()
                    };
                }
                "model" if !v.is_empty() => cfg.model = v.to_string(),
                "native_tools" => cfg.native_tools = v != "0",
                "allow_unframed_text" => cfg.allow_unframed_text = v == "1",
                "wire_api" => {
                    if let Some(wire) = wire_api_from_str(v) {
                        cfg.wire_api = wire;
                    }
                }
                "reasoning_effort" => {
                    let lower = v.to_ascii_lowercase();
                    if lower.is_empty() || lower == "default" {
                        cfg.reasoning_effort = None;
                    } else if let Some(effort) = ReasoningEffort::parse_str(&lower) {
                        cfg.reasoning_effort = Some(effort);
                    }
                }
                "code_backend" => {
                    if let Some(kind) = code_backend_from_str(v) {
                        cfg.code_backend = kind;
                    }
                }
                "enable_os_python" => {
                    cfg.code_backend = if v == "1" || v.eq_ignore_ascii_case("true") {
                        SandboxBackendKind::OsPython
                    } else {
                        SandboxBackendKind::Monty
                    };
                }
                "python_exe_path" => cfg.python_exe_path = v.to_string(),
                "fallback_to_monty" => cfg.fallback_to_monty = v != "0",
                "enable_rollout" => cfg.enable_rollout = v != "0",
                "mcp_servers_json" if !v.is_empty() => {
                    if let Some(hex_blob) = v.strip_prefix(AI_KEY_DPAPI_PREFIX) {
                        if let Some(parsed) = hex::decode(hex_blob)
                            .ok()
                            .and_then(|blob| {
                                sheetcore::audit::dpapi_unprotect(&blob, AI_MCP_DPAPI_ENTROPY).ok()
                            })
                            .and_then(|plain| String::from_utf8(plain).ok())
                            .and_then(|raw| serde_json::from_str::<Vec<McpServerConfig>>(&raw).ok())
                        {
                            cfg.mcp_servers = parsed;
                        }
                    } else if let Ok(parsed) = serde_json::from_str::<Vec<McpServerConfig>>(v) {
                        cfg.mcp_servers = parsed;
                        legacy_key = true;
                    }
                }
                _ => {}
            }
        }
        (cfg, legacy_key)
    }

    fn read_config(path: &Path) -> (Self, String) {
        let Ok(txt) = std::fs::read_to_string(path) else {
            return (Self::default(), String::new());
        };
        let (cfg, legacy_key) = Self::parse_config(&txt, Self::default());
        if legacy_key && let Err(error) = cfg.save_if_current(path, Some(&txt), cfg.execution_mode) {
            // A failed migration leaves the original file readable for the next launch.
            return (cfg, format!("旧配置的密钥尚未加密保存：{error}"));
        }
        (cfg, String::new())
    }

    #[cfg(test)]
    pub fn load() -> Self {
        Self::load_with_notice().0
    }

    pub(super) fn load_with_notice() -> (Self, String) {
        match config_path() {
            Some(p) => Self::read_config(&p),
            None => (Self::default(), String::new()),
        }
    }

    pub fn try_save_to(&self, path: &Path) -> Result<(), String> {
        self.save_if_current(path, None, self.execution_mode)
    }

    pub fn try_save_to_with_persisted_mode(
        &self,
        path: &Path,
        persisted_mode: AiExecutionMode,
    ) -> Result<(), String> {
        self.save_if_current(path, None, persisted_mode)
    }

    fn save_if_current(
        &self,
        path: &Path,
        legacy: Option<&str>,
        persisted_mode: AiExecutionMode,
    ) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("创建配置目录失败：{e}"))?;
        }
        let name = path
            .file_name()
            .ok_or("模型配置文件名无效")?
            .to_string_lossy();
        let lock = std::fs::File::options()
            .create(true)
            .read(true)
            .write(true)
            .open(path.with_file_name(format!(".{name}.lock")))
            .map_err(|e| format!("打开模型配置文件锁失败：{e}"))?;
        lock.lock().map_err(|e| format!("锁定模型配置失败：{e}"))?;
        if let Some(original) = legacy
            && std::fs::read_to_string(path).ok().as_deref() != Some(original)
        {
            // A newer writer already replaced this legacy configuration.
            return Ok(());
        }
        let clean_line = |s: &str| s.replace(['\r', '\n'], " ").trim().to_string();
        let raw_key = clean_line(&self.api_key);
        let stored_key = if raw_key.is_empty() {
            String::new()
        } else {
            let enc = sheetcore::audit::dpapi_protect(raw_key.as_bytes(), AI_KEY_DPAPI_ENTROPY)
                .map_err(|e| format!("加密保存 API Key 失败：{e}"))?;
            format!("{AI_KEY_DPAPI_PREFIX}{}", hex::encode(enc))
        };
        let stored_mcp_json = if self.mcp_servers.is_empty() {
            String::new()
        } else {
            let raw_mcp = serde_json::to_string(&self.mcp_servers)
                .map_err(|e| format!("序列化 MCP 服务器配置失败：{e}"))?;
            let clean_mcp = clean_line(&raw_mcp);
            let enc = sheetcore::audit::dpapi_protect(clean_mcp.as_bytes(), AI_MCP_DPAPI_ENTROPY)
                .map_err(|e| format!("加密保存 MCP 服务器配置失败：{e}"))?;
            format!("{AI_KEY_DPAPI_PREFIX}{}", hex::encode(enc))
        };
        let body = if let Some(original) = legacy {
            // Retain comments and settings from other client versions while migrating
            // plaintext `api_key` and `mcp_servers_json` to DPAPI-encrypted storage.
            original
                .lines()
                .map(|line| {
                    if let Some((k, _)) = line.split_once('=') {
                        match k.trim() {
                            "api_key" => format!("api_key={stored_key}\n"),
                            "mcp_servers_json" => format!("mcp_servers_json={stored_mcp_json}\n"),
                            _ => format!("{line}\n"),
                        }
                    } else {
                        format!("{line}\n")
                    }
                })
                .collect::<String>()
        } else {
            let reasoning_effort_str = self
                .reasoning_effort
                .map_or("default", ReasoningEffort::as_wire_str);
            format!(
                "provider_id={}\ndisplay_name={}\nbase_url={}\napi_key={}\nmodel={}\ntrusted_lan_endpoint={}\nconfirm_blank_writes={}\nexecution_mode={}\nnative_tools={}\nallow_unframed_text={}\nwire_api={}\nreasoning_effort={}\ncode_backend={}\npython_exe_path={}\nfallback_to_monty={}\nenable_rollout={}\nmcp_servers_json={}\n",
                clean_line(&self.provider_id),
                clean_line(&self.display_name),
                clean_line(&self.base_url),
                stored_key,
                clean_line(&self.model),
                clean_line(&self.trusted_lan_endpoint),
                u8::from(self.confirm_blank_writes),
                persisted_mode.persisted_mode().as_str(),
                u8::from(self.native_tools),
                u8::from(self.allow_unframed_text),
                wire_api_as_str(self.wire_api),
                reasoning_effort_str,
                code_backend_as_str(self.code_backend),
                clean_line(&self.python_exe_path),
                u8::from(self.fallback_to_monty),
                u8::from(self.enable_rollout),
                stored_mcp_json,
            )
        };
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "ai.ini".into());
        static TEMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = TEMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = path.with_file_name(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));
        {
            use std::io::Write;
            let mut f = std::fs::File::options()
                .create_new(true)
                .write(true)
                .open(&tmp)
                .map_err(|e| format!("创建临时配置文件失败：{e}"))?;
            if let Err(err) = restrict_owner_only_file(&tmp) {
                drop(f);
                let _ = std::fs::remove_file(&tmp);
                return Err(err);
            }
            if let Err(e) = f.write_all(body.as_bytes()).and_then(|_| f.sync_all()) {
                drop(f);
                let _ = std::fs::remove_file(&tmp);
                return Err(format!("写入配置文件失败：{e}"));
            }
        }
        if let Err(e) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("替换配置文件失败：{e}"));
        }
        restrict_owner_only_file(path)?;
        Ok(())
    }

    #[cfg(test)]
    pub fn save_to(&self, path: &Path) {
        let _ = self.try_save_to(path);
    }

    pub fn try_save(&self) -> Result<(), String> {
        let Some(p) = config_path() else {
            return Err("无法定位配置目录".into());
        };
        self.try_save_to(&p)
    }

    pub fn try_save_with_persisted_mode(
        &self,
        persisted_mode: AiExecutionMode,
    ) -> Result<(), String> {
        let Some(p) = config_path() else {
            return Err("无法定位配置目录".into());
        };
        self.try_save_to_with_persisted_mode(&p, persisted_mode)
    }

    pub fn save(&self) {
        let _ = self.try_save();
    }

    pub(super) fn endpoint(&self) -> Result<ParsedUrl, String> {
        if self.api_key.chars().any(char::is_control) {
            return Err("访问密钥 (API Key) 包含无效控制字符".into());
        }
        if self.model.trim().is_empty() {
            return Err("请填写模型名称或 ID".into());
        }
        let mut ep = parse_endpoint(&self.base_url)?;
        let local = is_loopback_host(&ep.host);
        let trusted =
            self.trusted_lan_endpoint.trim() == self.base_url.trim() && ep.allows_lan_consent();
        if !ep.https && !local {
            if !trusted {
                return Err(
                    "远程服务需使用 https 安全连接；如为内网免密钥服务，可在设置中允许此内网地址"
                        .into(),
                );
            }
            if self.has_api_key() {
                return Err("内网明文连接仅允许免密钥服务；传送访问密钥请改用 https 地址".into());
            }
        }
        if !self.has_api_key() && !local && !trusted {
            return Err("请先在「设置」中填写访问密钥 (API Key)".into());
        }
        ep.pin_private_dns = trusted && !ep.https && !is_private_ip(&ep.host);
        Ok(ep)
    }
}

pub(super) struct ParsedUrl {
    pub(super) https: bool,
    pub(super) host: String,
    pub(super) port: u16,
    #[allow(dead_code)]
    pub(super) base_path: String,
    pub(super) pin_private_dns: bool,
}

impl ParsedUrl {
    pub(super) fn allows_lan_consent(&self) -> bool {
        if is_private_ip(&self.host) {
            return true;
        }
        let host = self.host.trim_end_matches('.');
        !self.https
            && !is_loopback_host(host)
            && host.len() <= 253
            && host.bytes().any(|b| b.is_ascii_alphabetic())
            && host.parse::<std::net::IpAddr>().is_err()
            && host.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
    }
}

pub(super) fn parse_endpoint(base_url: &str) -> Result<ParsedUrl, String> {
    let trimmed = base_url.trim();
    if trimmed
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return Err("接口地址包含无效字符".into());
    }
    let without_frag = trimmed.split('#').next().unwrap_or(trimmed).trim();
    let (https, rest) = if let Some(r) = without_frag.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = without_frag.strip_prefix("http://") {
        (false, r)
    } else {
        return Err("接口地址需以 https:// 或 http:// 开头".into());
    };
    let (before_query, query_part) = match rest.split_once('?') {
        Some((b, q)) => (b, Some(q)),
        None => (rest, None),
    };
    let (host_port, raw_path) = match before_query.find('/') {
        Some(idx) => (&before_query[..idx], &before_query[idx..]),
        None => (before_query, ""),
    };
    let path_part = raw_path.trim_end_matches('/');
    if host_port.is_empty() {
        return Err("接口地址缺少主机名".into());
    }
    let default_port = if https { 443 } else { 80 };
    let (host, port) = if let Some(after_bracket) = host_port.strip_prefix('[') {
        let end = after_bracket
            .find(']')
            .ok_or_else(|| "IPv6 主机地址缺少右括号".to_string())?;
        let h = &after_bracket[..end];
        if h.is_empty() {
            return Err("接口地址缺少主机名".into());
        }
        let tail = &after_bracket[end + 1..];
        let p = if tail.is_empty() {
            default_port
        } else if let Some(ps) = tail.strip_prefix(':') {
            ps.parse::<u16>()
                .map_err(|_| format!("接口端口无效：{ps}"))?
        } else {
            return Err(format!("接口主机格式无效：{host_port}"));
        };
        (h.to_string(), p)
    } else if let Some((h, p)) = host_port.rsplit_once(':') {
        if h.contains(':') {
            return Err("IPv6 地址请使用方括号包裹，例如 http://[::1]:8080/v1".into());
        }
        let parsed = p.parse::<u16>().map_err(|_| format!("接口端口无效：{p}"))?;
        (h.to_string(), parsed)
    } else {
        (host_port.to_string(), default_port)
    };
    if host.is_empty() || host.contains('@') || port == 0 {
        return Err("接口地址主机或端口无效".into());
    }
    let mut completions_path = if path_part.ends_with("/chat/completions") {
        path_part.to_string()
    } else if path_part.is_empty() {
        "/v1/chat/completions".to_string()
    } else {
        format!("{path_part}/chat/completions")
    };
    if let Some(q) = query_part
        && !q.is_empty()
    {
        completions_path.push('?');
        completions_path.push_str(q);
    }
    Ok(ParsedUrl {
        https,
        host,
        port,
        base_path: completions_path,
        pin_private_dns: false,
    })
}

pub(super) fn is_loopback_host(host: &str) -> bool {
    let h = host.trim().trim_start_matches('[').trim_end_matches(']');
    if h.eq_ignore_ascii_case("localhost") {
        return true;
    }
    h.parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

pub(super) fn is_private_ip(host: &str) -> bool {
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => ip.is_private(),
        Ok(std::net::IpAddr::V6(ip)) => ip.is_unique_local(),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasoning_effort_all_8_modes_roundtrip_and_legacy_compat() {
        let env = crate::test_env::TestEnv::new("ai-cfg-reasoning-effort");
        let path = env.path("ai.ini");

        // Verify enum metadata & parsing invariants across all 7 explicit variants.
        assert_eq!(ReasoningEffort::ALL.len(), 7);
        assert_eq!(ReasoningEffort::display_label_for(None), "默认");
        assert_eq!(ReasoningEffort::parse_str(""), None);
        assert_eq!(ReasoningEffort::parse_str("default"), None);
        assert_eq!(ReasoningEffort::parse_str("bogus"), None);

        let expected_wires = [
            (ReasoningEffort::None, "none", false),
            (ReasoningEffort::Minimal, "minimal", true),
            (ReasoningEffort::Low, "low", true),
            (ReasoningEffort::Medium, "medium", true),
            (ReasoningEffort::High, "high", true),
            (ReasoningEffort::XHigh, "xhigh", true),
            (ReasoningEffort::Max, "max", true),
        ];
        for (variant, wire, thinking) in expected_wires {
            assert_eq!(variant.as_wire_str(), wire);
            assert_eq!(variant.to_string(), wire);
            assert_eq!(ReasoningEffort::parse_str(wire), Some(variant));
            assert_eq!(
                ReasoningEffort::parse_str(&wire.to_ascii_uppercase()),
                Some(variant)
            );
            assert_eq!(variant.enables_thinking(), thinking);
            assert!(!variant.display_label().is_empty());
            assert_eq!(
                ReasoningEffort::display_label_for(Some(variant)),
                variant.display_label()
            );
            let encoded = serde_json::to_string(&variant).unwrap();
            assert_eq!(encoded, format!("\"{wire}\""));
            let decoded: ReasoningEffort = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, variant);
        }

        // Roundtrip all 8 modes (`None` + 7 variants) through ai.ini while
        // preserving Turbo non-persistence.
        let mut all_modes: Vec<Option<ReasoningEffort>> = vec![None];
        all_modes.extend(ReasoningEffort::ALL.into_iter().map(Some));
        assert_eq!(all_modes.len(), 8);

        for mode in all_modes {
            let cfg = AiConfig {
                provider_id: "effort-test".into(),
                display_name: "思考强度测试".into(),
                base_url: "https://api.openai.com/v1".into(),
                api_key: String::new(),
                model: "gpt-5-codex".into(),
                execution_mode: AiExecutionMode::Turbo,
                wire_api: WireApi::Responses,
                reasoning_effort: mode,
                ..AiConfig::default()
            };
            cfg.try_save_to_with_persisted_mode(&path, AiExecutionMode::Confirm)
                .unwrap();

            let raw = std::fs::read_to_string(&path).unwrap();
            let expected_line = format!(
                "reasoning_effort={}",
                mode.map_or("default", ReasoningEffort::as_wire_str)
            );
            assert!(
                raw.lines().any(|line| line == expected_line),
                "expected `{expected_line}` in ai.ini:\n{raw}"
            );
            assert!(
                !raw.contains("execution_mode=turbo"),
                "Turbo mode must never persist to ai.ini:\n{raw}"
            );

            let loaded = AiConfig::load_from(&path);
            assert_eq!(loaded.reasoning_effort, mode);
            assert_eq!(loaded.execution_mode, AiExecutionMode::Confirm);
            assert_eq!(loaded.to_provider_config().reasoning_effort, mode);
        }

        // Legacy ai.ini without `reasoning_effort` key defaults to `None`.
        std::fs::write(
            &path,
            "provider_id=legacy\nbase_url=https://api.openai.com/v1\nmodel=gpt-5\nexecution_mode=auto\n",
        )
        .unwrap();
        let legacy = AiConfig::load_from(&path);
        assert_eq!(legacy.reasoning_effort, None);
        assert_eq!(legacy.execution_mode, AiExecutionMode::Auto);

        // Explicit empty or unrecognized value degrades safely to `None`, while mixed-case parses.
        std::fs::write(&path, "reasoning_effort=\n").unwrap();
        assert_eq!(AiConfig::load_from(&path).reasoning_effort, None);

        std::fs::write(&path, "reasoning_effort=future_unknown\n").unwrap();
        assert_eq!(AiConfig::load_from(&path).reasoning_effort, None);

        std::fs::write(&path, "reasoning_effort=XHIGH\n").unwrap();
        assert_eq!(
            AiConfig::load_from(&path).reasoning_effort,
            Some(ReasoningEffort::XHigh)
        );
    }

    #[test]
    #[cfg(windows)]
    fn mcp_servers_json_dpapi_encrypts_migrates_legacy_and_sets_owner_only_acl() {
        use std::collections::BTreeMap;

        let env = crate::test_env::TestEnv::new("ai-cfg-mcp-dpapi-acl");
        let path = env.path("ai.ini");

        let mut env_map = BTreeMap::new();
        env_map.insert("ERP_SECRET_TOKEN".to_owned(), "tok-super-secret-999".to_owned());
        let srv = McpServerConfig {
            name: "erp".to_owned(),
            command: "erp-mcp.exe".to_owned(),
            args: vec!["--token=tok-arg-888".to_owned()],
            env: env_map,
            cwd: None,
            startup_timeout_ms: 15_000,
            request_timeout_ms: 60_000,
            default_read_only: false,
        };
        let cfg = AiConfig {
            api_key: "sk-key-777".to_owned(),
            mcp_servers: vec![srv.clone()],
            ..AiConfig::default()
        };
        cfg.try_save_to(&path).unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("api_key=dpapi:"), "api_key must be DPAPI encrypted");
        assert!(
            raw.contains("mcp_servers_json=dpapi:"),
            "mcp_servers_json must be DPAPI encrypted:\n{raw}"
        );
        for secret in ["sk-key-777", "tok-super-secret-999", "tok-arg-888", "erp-mcp.exe"] {
            assert!(
                !raw.contains(secret),
                "plaintext secret `{secret}` leaked in ai.ini:\n{raw}"
            );
        }
        let loaded = AiConfig::load_from(&path);
        assert_eq!(loaded.api_key, "sk-key-777");
        assert_eq!(loaded.mcp_servers, vec![srv.clone()]);

        // Verify the protected DACL on ai.ini: current user, owner and SYSTEM only.
        {
            use std::ffi::c_void;
            use std::os::windows::ffi::OsStrExt;
            #[link(name = "advapi32")]
            unsafe extern "system" {
                fn GetFileSecurityW(
                    lp_file_name: *const u16,
                    requested_information: u32,
                    p_security_descriptor: *mut c_void,
                    n_length: u32,
                    lpn_length_needed: *mut u32,
                ) -> i32;
                fn ConvertSecurityDescriptorToStringSecurityDescriptorW(
                    security_descriptor: *const c_void,
                    requested_string_sd_revision: u32,
                    security_information: u32,
                    string_security_descriptor: *mut *mut u16,
                    string_security_descriptor_len: *mut u32,
                ) -> i32;
            }
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn LocalFree(memory: *mut c_void) -> *mut c_void;
            }
            let path_w: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
            let mut needed = 0u32;
            unsafe {
                GetFileSecurityW(path_w.as_ptr(), 4, std::ptr::null_mut(), 0, &mut needed);
            }
            assert!(needed > 0);
            let mut buf = vec![0u8; needed as usize];
            let ok = unsafe {
                GetFileSecurityW(path_w.as_ptr(), 4, buf.as_mut_ptr().cast(), needed, &mut needed)
            };
            assert_ne!(ok, 0);
            let mut sddl_ptr: *mut u16 = std::ptr::null_mut();
            let ok_s = unsafe {
                ConvertSecurityDescriptorToStringSecurityDescriptorW(
                    buf.as_ptr().cast(),
                    1,
                    4,
                    &mut sddl_ptr,
                    std::ptr::null_mut(),
                )
            };
            assert_ne!(ok_s, 0);
            let mut len = 0usize;
            while unsafe { *sddl_ptr.add(len) } != 0 {
                len += 1;
            }
            let sddl = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(sddl_ptr, len) });
            unsafe { LocalFree(sddl_ptr.cast()) };
            assert!(
                sddl.starts_with("D:P") && sddl.contains(";;;OW)") && !sddl.contains(";;;WD)") && !sddl.contains(";;;BU)"),
                "ai.ini DACL must be owner-only protected, got: {sddl}"
            );
            // Well-known accounts print as an alias (`LA`), so compare by entry count and access.
            assert_eq!(
                sddl.matches("(A;;FA;;;").count(),
                3,
                "the current user needs an explicit entry even when a group owns the file: {sddl}"
            );
        }

        // Legacy plaintext `mcp_servers_json` migrates transparently to `dpapi:` on load.
        let legacy_json = serde_json::to_string(&vec![srv.clone()]).unwrap();
        let legacy_path = env.path("legacy_ai.ini");
        std::fs::write(
            &legacy_path,
            format!("# keep comment\nprovider_id=legacy\nmcp_servers_json={legacy_json}\n"),
        )
        .unwrap();
        let migrated = AiConfig::load_from(&legacy_path);
        assert_eq!(migrated.mcp_servers, vec![srv]);
        let after_raw = std::fs::read_to_string(&legacy_path).unwrap();
        assert!(after_raw.contains("# keep comment"));
        assert!(after_raw.contains("mcp_servers_json=dpapi:"));
        assert!(!after_raw.contains("tok-super-secret-999"));
    }
}
