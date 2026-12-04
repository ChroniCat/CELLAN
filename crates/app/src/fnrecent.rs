//! UI-11.4：函数「最近使用」记录。
//!
//! 存 `%LOCALAPPDATA%\CELLAN\fnrecent.txt`，一行一个函数名，新的在上面。
//! 只有真的在公式里用过的函数才进榜（Excel「最近使用的函数」同款语义），
//! XML 里那五项只在还没有任何记录时兜底，免得菜单一开始是空的。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, OnceLock};

pub const MAX: usize = 10;

/// 还没有任何使用记录时的兜底菜单（与功能区 XML 原来的五项一致）。
pub const DEFAULTS: [&str; 5] = ["SUM", "IF", "VLOOKUP", "COUNTIF", "SUMIF"];

/// 内存缓存 `(store_path, recent_list)`：消除公式补全与提交路径上的同步读盘；
/// 绑定文件路径使 `TestEnv` 切换 `LOCALAPPDATA` 后自动隔离重载。
static CACHE: OnceLock<Mutex<Option<(PathBuf, Vec<String>)>>> = OnceLock::new();

/// 引擎已实现函数集合只构建一次，避免每次 `formula_functions()` 重建 450+ 项 `HashSet`。
static KNOWN_FUNCTIONS: OnceLock<HashSet<&'static str>> = OnceLock::new();

struct WriterState {
    pending: HashMap<PathBuf, String>,
    writing: bool,
}

struct AsyncWriter {
    state: Mutex<WriterState>,
    cvar: Condvar,
}

static WRITER: OnceLock<&'static AsyncWriter> = OnceLock::new();

fn writer() -> &'static AsyncWriter {
    WRITER.get_or_init(|| {
        let w: &'static AsyncWriter = Box::leak(Box::new(AsyncWriter {
            state: Mutex::new(WriterState {
                pending: HashMap::new(),
                writing: false,
            }),
            cvar: Condvar::new(),
        }));
        let _ = std::thread::Builder::new()
            .name("cellan-fnrecent-io".into())
            .spawn(move || loop {
                let batch = {
                    let mut st = w.state.lock().unwrap_or_else(|e| e.into_inner());
                    while st.pending.is_empty() {
                        st = w.cvar.wait(st).unwrap_or_else(|e| e.into_inner());
                    }
                    st.writing = true;
                    std::mem::take(&mut st.pending)
                };
                for (path, body) in batch {
                    let _ = std::fs::write(&path, body);
                }
                let mut st = w.state.lock().unwrap_or_else(|e| e.into_inner());
                st.writing = false;
                if st.pending.is_empty() {
                    w.cvar.notify_all();
                }
            });
        w
    })
}

fn enqueue_write(path: PathBuf, body: String) {
    let w = writer();
    let mut st = w.state.lock().unwrap_or_else(|e| e.into_inner());
    st.pending.insert(path, body);
    w.cvar.notify_all();
}

/// 等待后台写盘线程刷完所有挂起的 `fnrecent.txt` 更新（供测试与退出收尾使用）。
#[allow(dead_code)]
pub fn flush() {
    let Some(w) = WRITER.get() else {
        return;
    };
    let mut st = w.state.lock().unwrap_or_else(|e| e.into_inner());
    while !st.pending.is_empty() || st.writing {
        st = w.cvar.wait(st).unwrap_or_else(|e| e.into_inner());
    }
}

fn store() -> PathBuf {
    crate::update::app_dir().join("fnrecent.txt")
}

fn load_from_disk(path: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .map(|l| l.to_ascii_uppercase())
        .take(MAX)
        .collect()
}

fn format_list(list: &[String]) -> String {
    let mut body = String::with_capacity(list.len() * 12);
    for n in list {
        body.push_str(n);
        body.push('\n');
    }
    body
}

pub fn load() -> Vec<String> {
    let path = store();
    let lock = CACHE.get_or_init(|| Mutex::new(None));
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((ref cached_path, ref list)) = *guard {
        if *cached_path == path {
            return list.clone();
        }
    }
    let list = load_from_disk(&path);
    *guard = Some((path, list.clone()));
    list
}

/// 菜单项：有记录用记录，没记录用兜底五项。
pub fn menu_items() -> Vec<String> {
    let list = load();
    if list.is_empty() {
        DEFAULTS.iter().map(|s| s.to_string()).collect()
    } else {
        list
    }
}

fn record_batch(names: &[String]) {
    if names.is_empty() {
        return;
    }
    let path = store();
    let lock = CACHE.get_or_init(|| Mutex::new(None));
    let body = {
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let list = match guard.as_mut() {
            Some((p, list)) if *p == path => list,
            _ => {
                let loaded = load_from_disk(&path);
                *guard = Some((path.clone(), loaded));
                &mut guard.as_mut().unwrap().1
            }
        };
        let mut changed = false;
        for raw in names {
            let name = raw.trim().to_ascii_uppercase();
            if name.is_empty() {
                continue;
            }
            if list.first().is_some_and(|first| first == &name) {
                continue;
            }
            list.retain(|n| n != &name);
            list.insert(0, name);
            list.truncate(MAX);
            changed = true;
        }
        if !changed {
            return;
        }
        format_list(list)
    };
    enqueue_write(path, body);
}

/// 把一个函数提到最前（公式提交时调用；同步更新内存缓存并合并异步落盘）。
pub fn record(name: &str) {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return;
    }
    record_batch(&[trimmed.to_ascii_uppercase()]);
}

/// 从一段公式里抽出所有「函数调用」名（`NAME(`，允许名字和括号之间有空格），
/// 只认引擎真实现了的函数，按出现顺序去重。
pub fn formula_functions(text: &str) -> Vec<String> {
    if !text.contains('(') {
        return Vec::new();
    }
    let known = KNOWN_FUNCTIONS.get_or_init(|| {
        sheetcore::formula::functions::implemented()
            .into_iter()
            .collect()
    });
    let b: Vec<char> = text.chars().collect();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < b.len() {
        let boundary = i == 0
            || !(b[i - 1].is_alphanumeric() || matches!(b[i - 1], '_' | '.' | '$'));
        if !boundary || !(b[i].is_ascii_alphabetic() || b[i] == '_') {
            i += 1;
            continue;
        }
        let s = i;
        while i < b.len() && (b[i].is_ascii_alphanumeric() || matches!(b[i], '_' | '.')) {
            i += 1;
        }
        let mut j = i;
        while j < b.len() && b[j] == ' ' {
            j += 1;
        }
        if j < b.len() && b[j] == '(' {
            let name = b[s..i].iter().collect::<String>().to_ascii_uppercase();
            if known.contains(name.as_str()) && !out.contains(&name) {
                out.push(name);
            }
        }
    }
    out
}

pub fn record_formula(text: &str) {
    let fns = formula_functions(text);
    record_batch(&fns);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::TestEnv;

    #[test]
    fn record_moves_to_front_and_dedupes() {
        let _env = TestEnv::new("fnrecent");
        record("SUM");
        record("IF");
        record("SUM");
        let list = load();
        assert_eq!(list, vec!["SUM".to_string(), "IF".to_string()]);
    }

    #[test]
    fn store_lives_under_isolated_profile() {
        let env = TestEnv::new("fnrecent-store");
        record("AVERAGE");
        flush();
        let store = env.profile().join("CELLAN").join("fnrecent.txt");
        assert!(store.is_file(), "fnrecent.txt 必须落在本次运行目录");
        assert!(std::fs::read_to_string(&store).unwrap().contains("AVERAGE"));
    }

    #[test]
    fn record_formula_batches_functions_and_persists_on_flush() {
        let env = TestEnv::new("fnrecent-batch");
        record_formula("=SUM(A1:A3)+IF(B1>0, VLOOKUP(C1,D:E,2,0), 0)");
        assert_eq!(load(), vec!["VLOOKUP", "IF", "SUM"]);
        flush();
        let store = env.profile().join("CELLAN").join("fnrecent.txt");
        let disk = std::fs::read_to_string(&store).unwrap();
        assert_eq!(disk, "VLOOKUP\nIF\nSUM\n");
    }

    #[test]
    fn formula_scan_only_keeps_real_calls_in_order() {
        let got = formula_functions("=sum(A1:A3)+IF(B1>0, VLOOKUP(C1,D:E,2,0), 0)");
        assert_eq!(got, vec!["SUM", "IF", "VLOOKUP"], "按出现顺序、去重、只认已实现函数");
        // 名字不是函数（后面没有括号）、未实现的函数名都不收
        let got = formula_functions("=NOTAFUNCTIONX(A1)+sum (B1)+MYMACRO(1)");
        assert_eq!(got, vec!["SUM"], "空格允许，引擎没实现的宏名不收");
    }

    #[test]
    fn menu_falls_back_to_defaults_until_something_is_recorded() {
        let _env = TestEnv::new("fnrecent-menu");
        assert_eq!(menu_items(), DEFAULTS.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        record("XLOOKUP");
        assert_eq!(menu_items().first().map(|s| s.as_str()), Some("XLOOKUP"));
    }
}
