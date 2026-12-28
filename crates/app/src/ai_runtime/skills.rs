//! Progressive-disclosure Skill registry replacing brittle Chinese keyword
//! narrow-rail routing (`business/plan.rs`, `native_plan.rs`, `dispatch.rs`).
//!
//! Owned by Wave-2 worker `tools-orch`.
//!
//! Design principles (modeled on Codex `SKILL.md` discovery):
//! - Only lightweight [`SkillMetadata`] (id, name, one-line trigger description)
//!   is advertised in the static system prompt catalog, keeping token budgets
//!   small and preserving KV Prompt Cache prefix invariance.
//! - Full domain playbooks (`ledger_reconcile`, `table_combine`,
//!   `image_batch_insert`, `sheet_split_export`, `data_clean_dedup`,
//!   `formula_audit`, plus optional local user skills under
//!   `%LOCALAPPDATA%\CELLAN\ai_skills\*.md`) are loaded on demand via
//!   `load_skill`, NEVER by restricting the model's toolset with keyword hacks.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Subdirectory under `%LOCALAPPDATA%\CELLAN\` searched for user Markdown skills.
pub const LOCAL_SKILLS_SUBDIR: &str = "ai_skills";
/// Maximum number of local user `.md` skill files loaded per registry.
pub const MAX_LOCAL_SKILL_FILES: usize = 32;
/// Maximum byte length accepted for a single local user `.md` skill file.
pub const MAX_LOCAL_SKILL_FILE_BYTES: usize = 32 * 1024;
/// Maximum combined byte budget loaded across all local user skill files.
pub const MAX_LOCAL_SKILL_TOTAL_BYTES: usize = 256 * 1024;
/// Maximum character length for auto-extracted one-line descriptions.
const MAX_SUMMARY_CHARS: usize = 160;

/// Compact catalog entry advertised for progressive disclosure.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillMetadata {
    pub id: String,
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub recommended_tools: Vec<String>,
}

/// Full skill playbook loaded on demand when activated via `load_skill`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillDocument {
    pub meta: SkillMetadata,
    pub instructions: String,
}

/// Registry holding built-in spreadsheet skills and optional user skills.
#[derive(Clone, Debug, Default)]
pub struct SkillRegistry {
    skills: BTreeMap<String, SkillDocument>,
}

impl SkillRegistry {
    /// Creates a registry populated with CELLAN's built-in domain playbooks.
    #[must_use]
    pub fn with_builtins() -> Self {
        let mut reg = Self::default();
        for doc in builtin_skills() {
            reg.register(doc);
        }
        reg
    }

    /// Resolves the default user skill directory (`%LOCALAPPDATA%\CELLAN\ai_skills`).
    ///
    /// Reads `LOCALAPPDATA` dynamically so test environments (`TestEnv`) remain
    /// strictly isolated from the developer's real profile directory.
    #[must_use]
    pub fn default_local_skills_dir() -> Option<PathBuf> {
        let base = std::env::var_os("LOCALAPPDATA")?;
        if base.is_empty() {
            return None;
        }
        Some(
            PathBuf::from(base)
                .join(crate::update::APP_NAME)
                .join(LOCAL_SKILLS_SUBDIR),
        )
    }

    /// Creates a registry with built-in playbooks plus any valid Markdown skills
    /// found in the user's `%LOCALAPPDATA%\CELLAN\ai_skills` directory.
    #[must_use]
    pub fn with_builtins_and_user_skills() -> Self {
        let mut reg = Self::with_builtins();
        if let Some(dir) = Self::default_local_skills_dir()
            && dir.is_dir()
        {
            let _ = reg.load_dir(&dir);
        }
        reg
    }

    /// Loads additional user-authored Markdown skill files (`*.md`) from `dir`.
    ///
    /// Files are read in deterministic lexical filename order with strict file
    /// count, per-file byte, and total byte caps. Symlinks, subdirectories,
    /// non-UTF-8 files, and empty playbooks are skipped safely.
    pub fn load_dir(&mut self, dir: &Path) -> Result<usize, String> {
        if !dir.exists() {
            return Ok(0);
        }
        if !dir.is_dir() {
            return Err(format!("技能目录不是文件夹：{}", dir.display()));
        }

        let mut entries: Vec<(String, PathBuf)> = Vec::new();
        let read_dir = fs::read_dir(dir)
            .map_err(|e| format!("无法读取技能目录 {}：{e}", dir.display()))?;
        for entry in read_dir {
            let Ok(entry) = entry else { continue };
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            // Skip directories and symlinks so local skill loading stays bounded.
            if !file_type.is_file() {
                continue;
            }
            let is_md = path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("md"));
            if !is_md {
                continue;
            }
            let sort_key = entry.file_name().to_string_lossy().to_ascii_lowercase();
            entries.push((sort_key, path));
        }

        entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        let mut loaded = 0usize;
        let mut total_bytes = 0usize;
        for (_, path) in entries {
            if loaded >= MAX_LOCAL_SKILL_FILES {
                break;
            }
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.file_type().is_file() {
                continue;
            }
            let file_len = usize::try_from(meta.len()).unwrap_or(usize::MAX);
            if file_len == 0 || file_len > MAX_LOCAL_SKILL_FILE_BYTES {
                continue;
            }
            if total_bytes.saturating_add(file_len) > MAX_LOCAL_SKILL_TOTAL_BYTES {
                break;
            }
            let Ok(content) = fs::read_to_string(&path) else {
                continue;
            };
            if content.len() > MAX_LOCAL_SKILL_FILE_BYTES
                || total_bytes.saturating_add(content.len()) > MAX_LOCAL_SKILL_TOTAL_BYTES
            {
                continue;
            }
            let Some(doc) = parse_markdown_skill(&path, &content) else {
                continue;
            };
            total_bytes = total_bytes.saturating_add(content.len());
            self.register(doc);
            loaded += 1;
        }

        Ok(loaded)
    }

    pub fn register(&mut self, doc: SkillDocument) {
        self.skills.insert(doc.meta.id.clone(), doc);
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.skills.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
    }

    #[must_use]
    pub fn catalog(&self) -> Vec<&SkillMetadata> {
        self.skills.values().map(|doc| &doc.meta).collect()
    }

    /// Resolves a skill by canonical ID, normalized ID (`-` / uppercase), or
    /// known built-in alias.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&SkillDocument> {
        let trimmed = id.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(doc) = self.skills.get(trimmed) {
            return Some(doc);
        }
        let normalized = normalize_skill_id(trimmed);
        if let Some(doc) = self.skills.get(&normalized) {
            return Some(doc);
        }
        let canonical = resolve_builtin_alias(&normalized)?;
        self.skills.get(canonical)
    }

    /// Renders a compact, deterministic catalog block suitable for the static
    /// system prompt prefix without blowing token budgets or mutating across turns.
    #[must_use]
    pub fn render_catalog_prompt(&self) -> String {
        self.render_catalog_for_enabled(&[])
    }

    /// Renders a deterministic catalog filtered to `enabled` skill IDs (or all
    /// registered skills when `enabled` is empty).
    #[must_use]
    pub fn render_catalog_for_enabled(&self, enabled: &[String]) -> String {
        let mut selected: Vec<&SkillMetadata> = if enabled.is_empty() {
            self.catalog()
        } else {
            let mut by_id: BTreeMap<&str, &SkillMetadata> = BTreeMap::new();
            for raw in enabled {
                if let Some(doc) = self.get(raw) {
                    by_id.insert(doc.meta.id.as_str(), &doc.meta);
                }
            }
            by_id.into_values().collect()
        };
        selected.sort_by(|a, b| a.id.cmp(&b.id));

        if selected.is_empty() {
            return String::new();
        }

        let mut out = String::from(
            "## 可按需加载的领域技能（Progressive Disclosure）\n\
             遇到对应专业场景时，先调用 `load_skill`（参数 `skill_id`）获取完整操作手册与核验清单，再执行具体工具：\n",
        );
        for meta in selected {
            out.push_str("- `");
            out.push_str(&meta.id);
            out.push_str("`（");
            out.push_str(&meta.name);
            out.push_str("）：");
            out.push_str(&meta.description);
            out.push('\n');
        }
        out
    }
}

fn normalize_skill_id(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_sep = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if (ch == '_' || ch == '-' || ch.is_ascii_whitespace())
            && !out.is_empty()
            && !prev_sep
        {
            out.push('_');
            prev_sep = true;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    out
}

fn resolve_builtin_alias(normalized: &str) -> Option<&'static str> {
    match normalized {
        "ledger_reconciliation" | "reconcile_ledgers" | "reconcile" => Some("ledger_reconcile"),
        "multi_table_combine" | "combine_tables" | "consolidate" => Some("table_combine"),
        "batch_images" | "batch_image_insert" | "insert_images" => Some("image_batch_insert"),
        "split_export" | "group_split_export" | "export_split" => Some("sheet_split_export"),
        "workbook_cleanup" | "clean_dedup" | "data_clean" | "dedup" => Some("data_clean_dedup"),
        "audit_formulas" | "formula_check" | "amount_audit" => Some("formula_audit"),
        _ => None,
    }
}

fn parse_markdown_skill(path: &Path, content: &str) -> Option<SkillDocument> {
    let text = content.trim_start_matches('\u{feff}');
    let (frontmatter, body) = split_frontmatter(text);
    let body_trimmed = body.trim();
    if body_trimmed.is_empty() {
        return None;
    }

    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let mut id = frontmatter
        .get("id")
        .map(|s| normalize_skill_id(s))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| normalize_skill_id(stem));
    if id.is_empty() {
        return None;
    }
    if id.len() > 64 {
        id.truncate(64);
        while id.ends_with('_') {
            id.pop();
        }
        if id.is_empty() {
            return None;
        }
    }

    let heading = extract_first_heading(body_trimmed);
    let name = frontmatter
        .get("name")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or(heading)
        .unwrap_or_else(|| id.clone());

    let description = frontmatter
        .get("description")
        .map(|s| truncate_chars(s.trim(), MAX_SUMMARY_CHARS))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| extract_summary_line(body_trimmed, &name));

    let recommended_tools = frontmatter
        .get("recommended_tools")
        .map(|raw| {
            raw.trim_matches(|c| c == '[' || c == ']')
                .split([',', '，'])
                .map(|part| part.trim().trim_matches(|c| c == '"' || c == '\'' || c == '`'))
                .filter(|part| !part.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    Some(SkillDocument {
        meta: SkillMetadata {
            id,
            name,
            description,
            recommended_tools,
        },
        instructions: body_trimmed.to_owned(),
    })
}

fn split_frontmatter(text: &str) -> (BTreeMap<String, String>, &str) {
    let mut map = BTreeMap::new();
    let Some(rest) = text
        .strip_prefix("---\r\n")
        .or_else(|| text.strip_prefix("---\n"))
    else {
        return (map, text);
    };

    let mut offset = 0usize;
    for line in rest.split_inclusive('\n') {
        let stripped = line.trim_end_matches(['\r', '\n']);
        if stripped.trim() == "---" {
            let body = &rest[offset + line.len()..];
            return (map, body);
        }
        if let Some((key, value)) = stripped.split_once(':') {
            let k = key.trim().to_ascii_lowercase();
            let v = value
                .trim()
                .trim_matches(|c| c == '"' || c == '\'')
                .to_owned();
            if !k.is_empty() && !v.is_empty() {
                map.insert(k, v);
            }
        }
        offset += line.len();
    }

    (BTreeMap::new(), text)
}

fn extract_first_heading(body: &str) -> Option<String> {
    for line in body.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix('#') {
            let title = rest.trim_start_matches('#').trim();
            if !title.is_empty() {
                return Some(truncate_chars(title, 80));
            }
        }
    }
    None
}

fn extract_summary_line(body: &str, fallback: &str) -> String {
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("```") {
            continue;
        }
        let cleaned = trimmed.trim_start_matches(['-', '*', '>', ' ']).trim();
        if !cleaned.is_empty() {
            return truncate_chars(cleaned, MAX_SUMMARY_CHARS);
        }
    }
    truncate_chars(fallback, MAX_SUMMARY_CHARS)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in s.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn builtin_skills() -> Vec<SkillDocument> {
    vec![
        SkillDocument {
            meta: SkillMetadata {
                id: "ledger_reconcile".to_owned(),
                name: "财务对账与往来核销".to_owned(),
                description: "订单/发票与回款/付款逐笔核销、应收应付余额核对、含税口径与往来方差异审计。".to_owned(),
                recommended_tools: vec![
                    "run_python".to_owned(),
                    "profile_columns".to_owned(),
                    "verify_workbook_result".to_owned(),
                ],
            },
            instructions: concat!(
                "# 财务对账与往来核销操作手册（ledger_reconcile）\n\n",
                "1. **先定口径，再动计算**\n",
                "   - 明确收付方向（`amount_flow`：应收/实收 `receivable` vs 应付/实付 `payable`）与计税口径（`tax_basis`：含税/未税）。\n",
                "   - 严禁把税额、退款、冲销或红冲列当作普通收付款金额直接相加。\n",
                "   - 核查往来方列（`party_col`）与币种列（`currency_col`）；若两侧均未声明币种，必须在结论中明确注明“按同币种假设”。\n\n",
                "2. **精确到分，绝不猜测匹配**\n",
                "   - 所有金额核对严格按整数分（cent precision）计算，差额统一定义为左减右，禁止用浮点近似值强行凑平。\n",
                "   - 先用只读 `analyze_tables(left, right, reconcile=True, limit=8)` 识别表头、合计行与列映射；正式核销调用 `reconcile_ledgers(left, right, mode='strict'|'one_to_many'|'many_to_one'|'auto', report=None, limit=8, verify_all=False)`。\n",
                "   - 对 `ambiguous`、`blocked_groups`、双方多笔或往来方冲突必须保持“暂缓核销/待复核”，绝不臆测匹配。\n\n",
                "3. **宿主回执为唯一证据**\n",
                "   - 只依据宿主返回的 `ledger_check` / `business_check`（`complete`、`issues`、`stale`、`report_verified`、`totals_complete`、`partitions`、`partitioned_rows`、`balances`）下结论，不以脚本返回值或口头推断代替核验。\n",
                "   - 仅在用户明确要求导出新文件且已授权 `/output` 时才传 `report='核对.xlsx'`（同时将 `run_python` 的 `allow_disk_exports` 设为 `true`），严禁重复导出已创建文件。\n",
                "   - 写回工作簿后使用 `verify_workbook_result`（配置 `amount_col` 与来源预期 `expected_amount`）二次核验；若 `stale=True` 或 `needs_review`，必须重查或如实汇报差异。"
            )
            .to_owned(),
        },
        SkillDocument {
            meta: SkillMetadata {
                id: "table_combine".to_owned(),
                name: "多表多文件汇总合并".to_owned(),
                description: "合并多个挂载工作簿、CSV 或整个文件夹明细表，统一列映射并校验来源覆盖率。".to_owned(),
                recommended_tools: vec![
                    "run_python".to_owned(),
                    "verify_workbook_result".to_owned(),
                ],
            },
            instructions: concat!(
                "# 多表多文件汇总合并操作手册（table_combine）\n\n",
                "1. **优先使用宿主合并原语**\n",
                "   - 在 `run_python` 中调用 `combine_tables(sources, report=None, verify_all=False)` 对齐并合并多份表格。\n",
                "   - 支持 `{'folder': '/input/目录'}` 递归扫描及按文件显式指定 `sheet` 与 `columns={'标准列名': '原列字母'}`。\n",
                "   - 当用户要求合并“全部挂载文件”时必须传 `verify_all=True`，检查回执中的 `combine_check.complete`、`sources`、`rows`、`issues`、`stale` 与 `report_verified`。\n\n",
                "2. **自定义汇总时的全量扫描规范**\n",
                "   - 若规则超出 `combine_tables` 范围，先用 `list_files_page(..., offset=0, limit=5000)` 持续翻页直到 `next_offset is None`；若 `warning` 非空则分子目录复查并告知用户。\n",
                "   - 用 `read_table` 检查各表表头、列类型和 `truncated`。需要完整表格时固定 `max_rows` 与 `max_cols`，先把 `next_offset` 传给 `offset`，当前列段读完后将 `offset` 归零并按 `next_col_offset` 更新 `col_offset`。两个续读位置均为 None 才读完。按 `start_row` 和 `start_col` 对齐原表，再调用 `verify_files(paths, kind='reads')` 核验来源覆盖。\n\n",
                "3. **失败定位与交付核验**\n",
                "   - 映射报错时依据 `recovery.action` 与 `source_index` 精准查看对应来源并仅修正错误映射，不重复导出已交付文件。\n",
                "   - 写入工作簿后用 `verify_workbook_result` 校验总行数与关键金额列；分来源汇报行数、合计、缺列或截断缺口。"
            )
            .to_owned(),
        },
        SkillDocument {
            meta: SkillMetadata {
                id: "image_batch_insert".to_owned(),
                name: "批量图片匹配与插图".to_owned(),
                description: "按编号/SKU 将挂载目录图片分页扫描、精确匹配并批量插入单元格（内嵌或贴合）。".to_owned(),
                recommended_tools: vec![
                    "run_python".to_owned(),
                    "verify_workbook_result".to_owned(),
                ],
            },
            instructions: concat!(
                "# 批量图片匹配与插图操作手册（image_batch_insert）\n\n",
                "1. **分页扫描与精确编号匹配**\n",
                "   - 使用 `list_files_page(virtual_dir, recursive=True, exts=['jpg','jpeg','png','webp','bmp','gif'], include_dirs=False, offset=0, limit=5000)` 持续翻页直至 `next_offset is None`，跨页汇总全部候选图片并检查重名。\n",
                "   - 用 `wb_read_range` 读取目标编号列，按用户规则提取匹配键（文件名即编号时取 `stem`），调用 `match_keys(target_keys, image_keys)` 对齐。\n",
                "   - 保留前导零且区分大小写；仅对 `indices` 非 `None` 的双侧唯一匹配项插图，记录 `missing`、`ambiguous`、`duplicate_keys` 与 `duplicate_candidates`。\n\n",
                "2. **批量插图与自动分片**\n",
                "   - 超过 50 张图片时先调用 `plan_image_batches(paths, batch_size=100, max_dim_px=1200)` 评估批次和体积，并配合 `run_python` 的 `slice` 参数（`mode: \"workbook\"`, `unit: \"images\"`）批量执行 `wb_insert_images(items, sheet=..., fit='contain'|'embed'|'stretch', max_dim_px=1200)`。\n",
                "   - 协作房间中使用内嵌图片（`fit='embed'`）须按单表提交，行高、浮动图片和工作表结构变更另行执行。\n\n",
                "3. **双重核验**\n",
                "   - 每批插图结束后调用 `verify_files(paths, kind='images')`；全部落表后调用 `verify_workbook_result(..., image_col=..., expected_image_rows=...)` 核对实际图片行数，并如实报告未匹配及重名图片。"
            )
            .to_owned(),
        },
        SkillDocument {
            meta: SkillMetadata {
                id: "sheet_split_export".to_owned(),
                name: "按组拆分并保留样式导出".to_owned(),
                description: "按分组列将工作表拆分为多个保留样式、列宽、合并格和图片的独立 .xlsx 导出到 /output。".to_owned(),
                recommended_tools: vec![
                    "inspect_sheet".to_owned(),
                    "run_python".to_owned(),
                ],
            },
            instructions: concat!(
                "# 按组拆分并保留样式导出操作手册（sheet_split_export）\n\n",
                "1. **结构确认与分组盘点**\n",
                "   - 先用 `inspect_sheet` 或 `wb_read_range` 确定表头行数（`header_rows`）、分组列及每组对应的 1-based 原表数据行号。\n",
                "   - 预先清理非法文件名字符并检查分组名冲突或空组，确保所有数据行无遗漏、无重复分配。\n\n",
                "2. **保留原表样式与只新建导出**\n",
                "   - 必须通过 `run_python`（设置 `allow_disk_exports: true`）调用 `export_filtered_xlsx(rel_path, row_indices, sheet=None, header_rows=1, include_images=True, values_only=False)` 保留样式、列宽、行高、合并单元格与图片。\n",
                "   - `/output` 严格遵守仅新建（create-only）约束：严禁覆盖或删除已有文件，也禁止使用 `os`/`pathlib` 直接写文件。\n",
                "   - 分组较多时配合 `run_python` 的 `slice` 参数（`mode: \"export\"`, `unit: \"files\"`）分批导出。\n\n",
                "3. **导出结果与公式静态化披露**\n",
                "   - 核对各导出组行数之和与原表数据行数一致，并逐一检查 `exported_files` 清单。\n",
                "   - 凡 `export_filtered_xlsx` 返回的 `formulas_as_values > 0`，必须向用户明确披露转为静态值的公式数量及所在文件。"
            )
            .to_owned(),
        },
        SkillDocument {
            meta: SkillMetadata {
                id: "data_clean_dedup".to_owned(),
                name: "数据清洗、规范化与查重去重".to_owned(),
                description: "清理脏数据、保留文本编号前导零与现有公式、精准查重及安全去重。".to_owned(),
                recommended_tools: vec![
                    "inspect_sheet".to_owned(),
                    "apply_workbook_patch".to_owned(),
                    "run_python".to_owned(),
                    "verify_workbook_result".to_owned(),
                ],
            },
            instructions: concat!(
                "# 数据清洗与查重去重操作手册（data_clean_dedup）\n\n",
                "1. **保护前导零与已有公式**\n",
                "   - 清洗前先用 `inspect_sheet` 抽样确认原值、数字格式与公式分布。\n",
                "   - 编号类字段（订单号、货号、身份证号、银行账号、邮编等）必须保留纯文本与前导零，切勿误转数值导致前导零丢失或长整数精度截断。\n",
                "   - 批量清洗时在 `run_python` 中检查 `wb_read_range` 返回的公式位并跳过公式单元格，只对确需修正的常量格生成最小补丁或调用 `apply_workbook_patch`。\n\n",
                "2. **查重与去重边界**\n",
                "   - 单列判重优先使用 `match_keys(keys, [])` 获取 `duplicate_keys` 与 `blank` 下标，精确定位每一组重复行。\n",
                "   - 标记重复使用 `data_operation(highlight_duplicates)`；仅在用户明确要求删除重复行且确认按整行/选定区域全部列判重时，才执行 `data_operation(deduplicate)`。\n\n",
                "3. **行数与样本核验**\n",
                "   - 变更完成后用 `verify_workbook_result` 核对变更后行数与数据格数，分别汇报重复组数、重复行数、实际修改或移除行数以及保留/跳过规则。"
            )
            .to_owned(),
        },
        SkillDocument {
            meta: SkillMetadata {
                id: "formula_audit".to_owned(),
                name: "公式审计与数值精准核验".to_owned(),
                description: "排查公式错误值、全量精确列统计、无副作用试算公式并按分核验汇总结果。".to_owned(),
                recommended_tools: vec![
                    "inspect_sheet".to_owned(),
                    "search_cells".to_owned(),
                    "profile_columns".to_owned(),
                    "eval_preview".to_owned(),
                    "verify_workbook_result".to_owned(),
                ],
            },
            instructions: concat!(
                "# 公式审计与数值精准核验操作手册（formula_audit）\n\n",
                "1. **全量扫描与错误定位**\n",
                "   - 使用 `profile_columns` 且明确传 `mode: \"exact\"` 扫描完整数据区（输出含 `next_columns_range` 时按该范围续读），确认数据类型、空值、极值、汇总行与异常项。\n",
                "   - 使用 `search_cells` 排查 `#REF!`、`#DIV/0!`、`#VALUE!`、`#NAME?`、`#N/A`、`#NUM!` 等错误单元格，并结合 `inspect_sheet` 检视原公式。\n\n",
                "2. **先试算，再批量修复**\n",
                "   - 修改或新增公式前先用 `eval_preview` 无副作用试算，确认引用范围、绝对/相对引用与小计行无重复计入。\n",
                "   - 使用 `apply_workbook_patch`（`set_cells` / `fill_formula_range`）原子写入修复公式与数字格式。\n\n",
                "3. **按分核验**\n",
                "   - 修复完成后用 `verify_workbook_result`（金额列配置 `amount_col`，有独立预期时配置 `expected_amount`）确认 `matched=true` 且无残留错误行，异常时逐项披露差异。"
            )
            .to_owned(),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::TestEnv;

    #[test]
    fn builtins_cover_all_six_domain_playbooks_in_deterministic_order() {
        let reg = SkillRegistry::with_builtins();
        let ids: Vec<&str> = reg.catalog().iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "data_clean_dedup",
                "formula_audit",
                "image_batch_insert",
                "ledger_reconcile",
                "sheet_split_export",
                "table_combine",
            ]
        );

        let ledger = reg.get("ledger_reconcile").expect("ledger_reconcile");
        assert!(ledger.instructions.contains("reconcile_ledgers"));
        assert!(ledger.instructions.contains("analyze_tables"));
        assert!(ledger.instructions.contains("tax_basis"));
        assert!(ledger.instructions.contains("amount_flow"));

        // Alias / hyphenated lookup resolves cleanly to canonical doc.
        assert_eq!(
            reg.get("ledger-reconcile").map(|d| d.meta.id.as_str()),
            Some("ledger_reconcile")
        );
        assert_eq!(
            reg.get("LEDGER-RECONCILIATION")
                .map(|d| d.meta.id.as_str()),
            Some("ledger_reconcile")
        );
        assert!(reg.get("nonexistent_skill").is_none());
    }

    #[test]
    fn catalog_prompt_is_compact_deterministic_and_excludes_full_playbooks() {
        let reg = SkillRegistry::with_builtins();
        let first = reg.render_catalog_prompt();
        let second = reg.render_catalog_prompt();
        assert_eq!(first, second, "catalog prompt must be byte-deterministic");
        assert!(first.contains("load_skill"));
        assert!(first.contains("ledger_reconcile"));
        assert!(first.contains("formula_audit"));
        // Progressive disclosure: full instructions should NOT bloat the catalog.
        assert!(!first.contains("plan_image_batches"));
        assert!(
            first.len() < 2048,
            "static catalog should stay compact, got {} bytes",
            first.len()
        );

        let filtered =
            reg.render_catalog_for_enabled(&["formula_audit".to_owned(), "ledger-reconcile".to_owned()]);
        assert!(filtered.contains("formula_audit"));
        assert!(filtered.contains("ledger_reconcile"));
        assert!(!filtered.contains("image_batch_insert"));
    }

    #[test]
    fn local_user_skills_load_safely_within_isolated_test_env() {
        let env = TestEnv::new("ai-skills-local");
        let skills_dir = SkillRegistry::default_local_skills_dir()
            .expect("LOCALAPPDATA is set inside TestEnv");
        assert!(
            skills_dir.starts_with(env.profile()),
            "skills dir must stay inside TestEnv profile: {}",
            skills_dir.display()
        );
        fs::create_dir_all(&skills_dir).unwrap();

        // Skill with frontmatter.
        fs::write(
            skills_dir.join("01_tax_review.md"),
            "---\n\
             id: tax_review\n\
             name: 税务底稿复核\n\
             description: 核对增值税进销项台账与税率档位。\n\
             recommended_tools: [profile_columns, eval_preview]\n\
             ---\n\
             # 税务底稿复核\n\n\
             1. 检查税率列是否仅包含 0%、1%、3%、6%、9%、13%。\n",
        )
        .unwrap();

        // Skill without frontmatter (derived from filename + first heading/line).
        fs::write(
            skills_dir.join("Cash-Flow.md"),
            "# 现金流核对\n\n对比银行日记账与期初期末余额。\n",
        )
        .unwrap();

        // Non-markdown and empty files are skipped cleanly.
        fs::write(skills_dir.join("ignored.txt"), "not a skill").unwrap();
        fs::write(skills_dir.join("empty.md"), "   \n  ").unwrap();

        // Oversized file exceeding MAX_LOCAL_SKILL_FILE_BYTES is skipped cleanly.
        let oversized = "x".repeat(MAX_LOCAL_SKILL_FILE_BYTES + 128);
        fs::write(skills_dir.join("too_big.md"), oversized).unwrap();

        let reg = SkillRegistry::with_builtins_and_user_skills();
        assert_eq!(reg.len(), 8);

        let tax = reg.get("tax_review").expect("tax_review loaded");
        assert_eq!(tax.meta.name, "税务底稿复核");
        assert_eq!(
            tax.meta.recommended_tools,
            vec!["profile_columns".to_owned(), "eval_preview".to_owned()]
        );
        assert!(tax.instructions.contains("13%"));

        let cash = reg.get("cash_flow").expect("cash_flow loaded");
        assert_eq!(cash.meta.name, "现金流核对");
        assert!(cash.meta.description.contains("银行日记账"));
        assert!(reg.get("too_big").is_none());
        assert!(reg.get("empty").is_none());
    }
}
