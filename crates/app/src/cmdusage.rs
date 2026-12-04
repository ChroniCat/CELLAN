//! UI-22.1：命令使用频率。
//!
//! 存 `%LOCALAPPDATA%\CELLAN\cmdusage.txt`，一行 `action<TAB>count`。
//! 命令搜索结果按「用得多的在前、同频按名字」排，重启后仍然有效。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Condvar, Mutex, OnceLock};

/// 内存缓存 `(store_path, usage_map)`：消除命令搜索面板打开时每帧读盘；
/// 绑定文件路径使 `TestEnv` 切换 `LOCALAPPDATA` 后自动隔离重载。
static CACHE: OnceLock<Mutex<Option<(PathBuf, HashMap<String, u32>)>>> = OnceLock::new();

struct WriterState {
    pending: HashMap<PathBuf, HashMap<String, u32>>,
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
            .name("cellan-cmdusage-io".into())
            .spawn(move || loop {
                let batch = {
                    let mut st = w.state.lock().unwrap_or_else(|e| e.into_inner());
                    while st.pending.is_empty() {
                        st = w.cvar.wait(st).unwrap_or_else(|e| e.into_inner());
                    }
                    st.writing = true;
                    std::mem::take(&mut st.pending)
                };
                for (path, map) in batch {
                    save_to(&path, &map);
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

fn enqueue_write(path: PathBuf, map: HashMap<String, u32>) {
    let w = writer();
    let mut st = w.state.lock().unwrap_or_else(|e| e.into_inner());
    st.pending.insert(path, map);
    w.cvar.notify_all();
}

/// 等待后台写盘线程刷完所有挂起的 `cmdusage.txt` 更新（供测试与退出收尾使用）。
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
    crate::update::app_dir().join("cmdusage.txt")
}

fn load_from_disk(path: &PathBuf) -> HashMap<String, u32> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    let mut out = HashMap::new();
    for line in text.lines() {
        let Some((action, n)) = line.rsplit_once('\t') else {
            continue;
        };
        if action.is_empty() {
            continue;
        }
        if let Ok(n) = n.trim().parse::<u32>() {
            out.insert(action.to_string(), n);
        }
    }
    out
}

/// 读取 action → 次数（优先命中内存缓存，零每帧磁盘 I/O）；坏行直接跳过。
pub fn load() -> HashMap<String, u32> {
    let path = store();
    let lock = CACHE.get_or_init(|| Mutex::new(None));
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((ref cached_path, ref map)) = *guard {
        if *cached_path == path {
            return map.clone();
        }
    }
    let map = load_from_disk(&path);
    *guard = Some((path, map.clone()));
    map
}

fn save_to(path: &PathBuf, map: &HashMap<String, u32>) {
    let mut rows: Vec<(&String, &u32)> = map.iter().filter(|(_, n)| **n > 0).collect();
    rows.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    let mut text = String::new();
    for (action, n) in rows {
        text.push_str(action);
        text.push('\t');
        text.push_str(&n.to_string());
        text.push('\n');
    }
    let _ = std::fs::write(path, text);
}

/// 记一次执行；同步更新内存缓存并合并异步落盘，绝不阻塞 UI 线程，文件写失败不影响命令本身。
pub fn touch(action: &str) {
    if action.trim().is_empty() {
        return;
    }
    let path = store();
    let lock = CACHE.get_or_init(|| Mutex::new(None));
    let snapshot = {
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let map = match guard.as_mut() {
            Some((p, m)) if *p == path => m,
            _ => {
                let loaded = load_from_disk(&path);
                *guard = Some((path.clone(), loaded));
                &mut guard.as_mut().unwrap().1
            }
        };
        *map.entry(action.to_string()).or_insert(0) += 1;
        map.clone()
    };
    enqueue_write(path, snapshot);
}

/// 按使用次数降序、同频按名字排；没记录的排后面。
pub fn rank<T: AsRef<str>>(actions: &mut [T], usage: &HashMap<String, u32>) {
    actions.sort_by(|a, b| {
        let ca = usage.get(a.as_ref()).copied().unwrap_or(0);
        let cb = usage.get(b.as_ref()).copied().unwrap_or(0);
        cb.cmp(&ca).then_with(|| a.as_ref().cmp(b.as_ref()))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_survive_reload_and_rank_desc() {
        let env = crate::test_env::TestEnv::new("ui221-cmdusage");
        touch("Bold");
        touch("Bold");
        touch("CenterAlign");
        let m = load();
        assert_eq!(m.get("Bold"), Some(&2));
        assert_eq!(m.get("CenterAlign"), Some(&1));
        let mut acts = vec!["FreezePanes", "CenterAlign", "Bold"];
        rank(&mut acts, &m);
        assert_eq!(acts, vec!["Bold", "CenterAlign", "FreezePanes"]);
        flush();
        let disk = std::fs::read_to_string(env.profile().join("CELLAN").join("cmdusage.txt")).unwrap();
        assert!(disk.contains("Bold\t2"));
        assert!(disk.contains("CenterAlign\t1"));
    }

    #[test]
    fn touch_is_isolated_by_localappdata() {
        let _env = crate::test_env::TestEnv::new("ui221-iso");
        touch("Paste");
        assert_eq!(load().get("Paste"), Some(&1));
        // 换一个隔离目录后读不到上一个目录的计数
        drop(_env);
        let _env2 = crate::test_env::TestEnv::new("ui221-iso2");
        assert!(load().get("Paste").is_none());
    }
}
