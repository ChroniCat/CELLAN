//! Explicit, local named templates. Read a fresh snapshot on each command.
//! Never serialize a turn, its inputs, or the full selectors in a host receipt.
use super::{Plan, Rules, Task, json};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const MAX_NAMES: usize = 64;
const MAX_BYTES: u64 = 64 * 1024;
const INVALID: &str = "本机业务模板文件损坏或版本不受支持，已保留原文件。";
const UNAVAILABLE: &str = "无法访问本机业务模板，请检查本地配置目录。";
const HELP: &str = "支持“保存为模板 月度回款”“列出模板”“使用模板 月度回款 处理本次附件”“删除模板 月度回款”。模板名限 1 至 32 个字母、汉字、数字、下划线或短横线。";
type Result<T> = std::result::Result<T, &'static str>;

pub(crate) enum TemplateAction {
    Reply(String),
    Use { prompt: String, rules: Rules },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Library {
    version: u8,
    templates: Vec<Entry>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: String,
    task: String,
    mode: String,
    flow: Option<String>,
    tax: Option<String>,
    party: bool,
    compare_parties: bool,
    columns: Vec<String>,
}

impl Entry {
    fn capture(name: &str, rules: &Rules) -> Result<Self> {
        let task = match rules.task {
            Task::Ledger => "ledger",
            Task::Combine => "combine",
            _ => return Err("仅支持保存已核验的核销或合并规则。"),
        };
        // A column number can refer to a different field next month. Keep
        // only approved destination labels, never ordinals or header rows.
        let columns = rules
            .selectors
            .as_ref()
            .and_then(|s| s["sources"]["columns"].as_object())
            .map(|map| map.keys().cloned().collect())
            .unwrap_or_default();
        let entry = Self {
            name: name.to_owned(),
            task: task.into(),
            mode: rules.mode.into(),
            flow: rules.flow.map(str::to_owned),
            tax: rules.tax.map(str::to_owned),
            party: rules.party,
            compare_parties: rules.compare_parties,
            columns,
        };
        entry
            .rules()
            .map_err(|_| "核验记录包含不支持的字段或规则，未保存模板。")?;
        Ok(entry)
    }

    // Validate every stored field before it can become model guidance.
    fn rules(&self) -> Result<Rules> {
        let task = match self.task.as_str() {
            "ledger" if self.columns.is_empty() => Task::Ledger,
            "combine"
                if self.mode == "strict"
                    && self.flow.is_none()
                    && self.tax.is_none()
                    && !self.party
                    && !self.compare_parties =>
            {
                Task::Combine
            }
            _ => return Err(INVALID),
        };
        if !valid_name(&self.name)
            || (self.compare_parties && !self.party)
            || self.columns.len() > 12
            || self.columns.iter().enumerate().any(|(i, s)| {
                !crate::ai_sandbox::host_ops::reusable_field_name(s)
                    || self.columns[..i].contains(s)
            })
        {
            return Err(INVALID);
        }
        let mode = ["strict", "one_to_many", "many_to_one", "auto"]
            .into_iter()
            .find(|m| *m == self.mode)
            .ok_or(INVALID)?;
        let flow = match self.flow.as_deref() {
            None => None,
            Some("receivable") => Some("receivable"),
            Some("payable") => Some("payable"),
            _ => return Err(INVALID),
        };
        let tax = match self.tax.as_deref() {
            None => None,
            Some("inclusive") => Some("inclusive"),
            Some("exclusive") => Some("exclusive"),
            _ => return Err(INVALID),
        };
        Ok(Rules {
            task,
            mode,
            flow,
            tax,
            party: self.party,
            compare_parties: self.compare_parties,
            selectors: (!self.columns.is_empty()).then(|| json!({"template_fields": self.columns})),
        })
    }
}

fn valid_name(name: &str) -> bool {
    (1..=32).contains(&name.chars().count())
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
}

fn path() -> Result<PathBuf> {
    let root = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or(UNAVAILABLE)?;
    #[cfg(test)]
    if !root.starts_with(crate::test_env::run_root()) {
        return Err(UNAVAILABLE);
    }
    Ok(root
        .join(crate::update::APP_NAME)
        .join("ai-business-templates.json"))
}

fn load(path: &Path) -> Result<Library> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Library {
                version: 1,
                templates: vec![],
            });
        }
        Err(_) => return Err(UNAVAILABLE),
    };
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| UNAVAILABLE)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(INVALID);
    }
    let lib: Library = serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
    if lib.version != 1 || lib.templates.len() > MAX_NAMES {
        return Err(INVALID);
    }
    for (i, entry) in lib.templates.iter().enumerate() {
        entry.rules()?;
        if lib.templates[..i]
            .iter()
            .any(|other| other.name.eq_ignore_ascii_case(&entry.name))
        {
            return Err(INVALID);
        }
    }
    Ok(lib)
}

fn store(path: &Path, lib: &Library) -> Result<()> {
    let bytes = serde_json::to_vec(lib).map_err(|_| INVALID)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err("本机业务模板空间已满。");
    }
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!("{}.{}.tmp", std::process::id(), n));
    let mut file = File::create_new(&tmp).map_err(|_| UNAVAILABLE)?;
    let written = file.write_all(&bytes).and_then(|_| file.sync_all());
    drop(file);
    if written.and_then(|_| fs::rename(&tmp, path)).is_err() {
        let _ = fs::remove_file(&tmp);
        return Err("保存业务模板失败，原记录未更改。");
    }
    Ok(())
}

enum Command<'a> {
    Save(&'a str),
    Delete(&'a str),
    Use(&'a str, &'a str),
    List,
}

fn command(prompt: &str) -> Option<Result<Command<'_>>> {
    let text = prompt.trim().trim_end_matches(['。', '！', '!']).trim_end();
    if matches!(
        text,
        "列出模板" | "列出业务模板" | "查看模板" | "查看业务模板"
    ) {
        return Some(Ok(Command::List));
    }
    for verb in [
        "保存为模板",
        "保存为业务模板",
        "保存模板",
        "使用模板",
        "使用业务模板",
        "套用模板",
        "删除模板",
        "删除业务模板",
    ] {
        let Some(tail) = text.strip_prefix(verb) else {
            continue;
        };
        if !tail.starts_with(|c: char| c.is_whitespace() || matches!(c, ':' | '：' | '「' | '“'))
        {
            return tail.is_empty().then_some(Err(HELP));
        }
        let tail = tail.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ':' | '：'));
        let (name, rest) = if let Some(raw) = tail.strip_prefix('「') {
            let Some(pair) = raw.split_once('」') else {
                return Some(Err(HELP));
            };
            pair
        } else if let Some(raw) = tail.strip_prefix('“') {
            let Some(pair) = raw.split_once('”') else {
                return Some(Err(HELP));
            };
            pair
        } else {
            tail.split_once(|c: char| c.is_whitespace() || matches!(c, ',' | '，' | '。'))
                .unwrap_or((tail, ""))
        };
        let rest =
            rest.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ',' | '，' | '。'));
        return Some(if !valid_name(name) {
            Err(HELP)
        } else if verb.starts_with("使用") || verb.starts_with("套用") {
            Ok(Command::Use(name, rest))
        } else if !rest.is_empty() {
            Err(HELP)
        } else if verb.starts_with("删除") {
            Ok(Command::Delete(name))
        } else {
            Ok(Command::Save(name))
        });
    }
    None
}

fn execute(command: Command<'_>, previous: Option<&Rules>) -> Result<TemplateAction> {
    let file = path()?;
    let _writer = if matches!(command, Command::Save(_) | Command::Delete(_)) {
        fs::create_dir_all(file.parent().ok_or(UNAVAILABLE)?).map_err(|_| UNAVAILABLE)?;
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(file.with_extension("lock"))
            .map_err(|_| UNAVAILABLE)?;
        lock.try_lock()
            .map_err(|_| "本机业务模板正在更新，请稍后重试。")?;
        Some(lock)
    } else {
        None
    };
    let mut lib = load(&file)?;
    let find = |name: &str| {
        lib.templates
            .iter()
            .position(|e| e.name.eq_ignore_ascii_case(name))
    };
    let missing = "未找到该业务模板。请先输入“列出模板”查看本机模板。";
    let text = match command {
        Command::List if lib.templates.is_empty() => format!("本机尚无已保存的业务模板。{HELP}"),
        Command::List => {
            let mut names = lib
                .templates
                .iter()
                .map(|e| {
                    let kind = if e.task == "ledger" {
                        "核销"
                    } else {
                        "合并"
                    };
                    format!("{}（{kind}）", e.name)
                })
                .collect::<Vec<_>>();
            names.sort();
            format!("本机业务模板共 {} 个。\n{}", names.len(), names.join("\n"))
        }
        Command::Save(name) => {
            let rules =
                previous.ok_or("当前没有可保存的规则。请先完成一次核验通过的核销或合并任务。")?;
            if find(name).is_some() {
                return Err("同名业务模板已存在，未覆盖。请换一个名称。");
            }
            if lib.templates.len() >= MAX_NAMES {
                return Err("本机最多保存 64 个业务模板。");
            }
            lib.templates.push(Entry::capture(name, rules)?);
            store(&file, &lib)?;
            format!(
                "已在本机保存业务模板“{name}”。下次可输入“使用模板 {name} 处理本次附件”。默认只预览，导出需在当次明确提出。"
            )
        }
        Command::Delete(name) => {
            let i = find(name).ok_or(missing)?;
            lib.templates.remove(i);
            store(&file, &lib)?;
            format!("已删除本机业务模板“{name}”。")
        }
        Command::Use(name, rest) => {
            let rules = lib.templates[find(name).ok_or(missing)?].rules()?;
            let prompt = format!(
                "按刚才的规则，{}",
                if rest.is_empty() {
                    "先预览本次附件"
                } else {
                    rest
                }
            );
            // Reject a mismatched request rather than silently using chat history.
            if !Plan::with_rules(&prompt, Some(&rules)).reused {
                return Err("当前要求与模板任务不符，请确认模板和本次处理方式。");
            }
            return Ok(TemplateAction::Use { prompt, rules });
        }
    };
    Ok(TemplateAction::Reply(text))
}

pub(crate) fn template_action(prompt: &str, previous: Option<&Rules>) -> Option<TemplateAction> {
    let parsed = command(prompt)?;
    Some(
        parsed
            .and_then(|cmd| execute(cmd, previous))
            .unwrap_or_else(|error| TemplateAction::Reply(error.to_owned())),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::TestEnv;

    fn reply(prompt: &str, previous: Option<&Rules>) -> String {
        match template_action(prompt, previous).unwrap() {
            TemplateAction::Reply(message) => message,
            TemplateAction::Use { .. } => panic!("unexpected execution"),
        }
    }

    fn apply(prompt: &str) -> Plan {
        let TemplateAction::Use { prompt, rules } = template_action(prompt, None).unwrap() else {
            panic!("template not available")
        };
        Plan::with_rules(&prompt, Some(&rules))
    }

    fn ledger() -> Rules {
        let mut plan = Plan::from_prompt("按含税应收和实收核销，允许分次付款，先预览");
        plan.observe(
            "run_python",
            &json!({"ok":true,"ledger_check":{
                "sources":2,"rows":3,"left_sources":1,"right_sources":1,
                "matched":true,"issues":0,"mode":"one_to_many","mapped":true,
                "amount_flow":"receivable","tax_basis":"inclusive","compared":true,
                "failed":false,"stale":false,"multiple":false,"complete":true,
                "selectors":{"left":{"amount_col":32,"header_row":10}},
                "path":"/input/private.csv"
            }}),
        );
        plan.confirmed_rules().unwrap()
    }

    #[test]
    fn business_templates_reopen_only_confirmed_rules_without_old_authority() {
        let _env = TestEnv::new("business-template-reopen");
        assert!(reply("保存为模板 月度回款", None).contains("没有可保存"));
        assert!(!path().unwrap().exists());
        assert!(reply("保存为模板 月度回款", Some(&ledger())).contains("已在本机保存"));
        let saved = fs::read_to_string(path().unwrap()).unwrap();
        for token in [
            "private",
            "amount_col",
            "header_row",
            "report",
            "export",
            "path",
            "prompt",
        ] {
            assert!(!saved.contains(token));
        }
        assert!(reply("列出模板", None).contains("月度回款（核销）"));
        let new = apply("使用模板 月度回款 处理所有附件");
        assert!(new.needs_ledger());
        assert_eq!(new.mode, "one_to_many");
        assert!(new.requirements().allow_export().is_err());
        assert!(new.prior_selectors.is_none());
        assert!(new.confirmed_rules().is_none());
        assert_eq!(new.context().unwrap()["completed_steps"], 0);
        let current = apply("使用模板「月度回款」改成未税、一对一，核销所有附件并导出 Excel");
        let requirements = current.requirements();
        let mut proof = json!({"mode":"strict","amount_flow":"receivable","tax_basis":"exclusive"});
        assert!(requirements.validate("reconcile_ledgers", &proof).is_err());
        proof["coverage_verified"] = json!(true);
        assert!(requirements.validate("reconcile_ledgers", &proof).is_ok());
        proof["amount_flow"] = json!("payable");
        assert!(requirements.validate("reconcile_ledgers", &proof).is_err());
        assert!(reply("使用模板 月度回款 合并所有附件", None).contains("任务不符"));
    }

    #[test]
    fn business_templates_remap_changed_columns_and_preserve_unrelated_entries() {
        let _env = TestEnv::new("business-template-columns");
        let mut plan = Plan::from_prompt("合并所有附件，先预览");
        plan.observe(
            "run_python",
            &json!({"ok":true,"combine_check":{
                "sources":2,"files":2,"rows":10,"mapped":true,"coverage_verified":true,
                "failed":false,"stale":false,"multiple":false,"complete":true,
                "selectors":{"sources":{"header_row":3,"columns":{"订单号":27,"金额":42}}}
            }}),
        );
        let rules = plan.confirmed_rules().unwrap();
        assert!(reply("保存为模板 汇总表", Some(&rules)).contains("已在本机保存"));
        let current = apply("使用模板 汇总表，列顺序已变化，先预览");
        assert!(current.needs_combine());
        assert!(current.requirements().allow_export().is_err());
        let guidance = current.prior_guidance().unwrap();
        assert!(guidance.contains("订单号") && guidance.contains("金额"));
        assert!(
            !guidance.contains("27")
                && !guidance.contains("42")
                && !guidance.contains("header_row\":3")
        );
        let overridden = apply("使用模板 汇总表 这次用单号和数量重新映射");
        assert!(overridden.prior_selectors.is_none());
        assert!(reply("保存为模板 收款", Some(&ledger())).contains("已在本机保存"));
        let before = fs::read(path().unwrap()).unwrap();
        assert!(reply("保存为模板 汇总表", Some(&ledger())).contains("未覆盖"));
        assert_eq!(fs::read(path().unwrap()).unwrap(), before);
        assert!(reply("删除模板 汇总表", None).contains("已删除"));
        assert!(reply("使用模板 汇总表", None).contains("未找到"));
        assert!(apply("使用模板 收款").needs_ledger());
    }

    #[test]
    fn business_templates_reject_corruption_and_conflicting_writers() {
        let _env = TestEnv::new("business-template-invalid");
        for text in ["不要删除模板 收款", "讨论如何保存为模板", "删除模板数据"]
        {
            assert!(template_action(text, None).is_none());
        }
        for text in [
            "删除模板",
            "删除模板 A 并执行",
            "保存为模板 ../A",
            "使用模板「错误",
        ] {
            assert_eq!(reply(text, None), HELP);
        }
        reply("保存为模板 收款", Some(&ledger()));
        let file = path().unwrap();
        let lock = File::options()
            .read(true)
            .write(true)
            .open(file.with_extension("lock"))
            .unwrap();
        lock.lock().unwrap();
        assert!(reply("删除模板 收款", None).contains("正在更新"));
        drop(lock);
        let valid = fs::read_to_string(&file).unwrap();
        for bytes in [
            "not json".to_owned(),
            valid.replace("\"version\":1", "\"version\":2"),
            valid.replace("\"task\":", "\"path\":\"/input/private.csv\",\"task\":"),
            valid.replace("\"receivable\"", "\"use another account\""),
            valid.replace("\"columns\":[]", "\"columns\":[\"unexpected\"]"),
            "x".repeat(MAX_BYTES as usize + 1),
        ] {
            fs::write(&file, &bytes).unwrap();
            assert_eq!(reply("使用模板 收款", None), INVALID);
            assert_eq!(reply("保存为模板 新模板", Some(&ledger())), INVALID);
            assert_eq!(reply("删除模板 收款", None), INVALID);
            assert_eq!(fs::read_to_string(&file).unwrap(), bytes);
        }
    }
}
