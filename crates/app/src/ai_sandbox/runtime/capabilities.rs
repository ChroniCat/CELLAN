//! Probes are closed, deterministic snippets. Never feed user or model text
//! here. No input values, files, clocks, host callbacks or live sessions.
use std::sync::LazyLock;

use monty::ReplProgress;
use monty_types::PrintWriter;

use super::{Capabilities, Features, VERSION, new_repl};

// Check observable semantics, not just whether the parser recognizes a token.
const SYNTAX: &[(&str, &str)] = &[
    ("yield", "def items():\n    yield 2\nlist(items()) == [2]"),
    ("del", "d = {'x': 1}\ndel d['x']\nd == {}"),
    ("list_comprehension", "[i*i for i in range(3)] == [0, 1, 4]"),
    ("dict_comprehension", "{i: i+1 for i in [1]} == {1: 2}"),
    ("generator_expression", "sum(i for i in [1, 2]) == 3"),
    ("lambda", "(lambda x: x+1)(2) == 3"),
    ("f_string", "value = 5\nf'{value:02d}' == '05'"),
    (
        "try_except",
        "try:\n    n = 1/0\nexcept ZeroDivisionError:\n    n = 1\nn == 1",
    ),
    (
        "Path.relative_to",
        "from pathlib import Path\nstr(Path('/a/b').relative_to('/a')) == 'b'",
    ),
    (
        "Path.is_relative_to",
        "from pathlib import Path\nPath('/a/b').is_relative_to('/a')",
    ),
    (
        "Path.parents",
        "from pathlib import Path\nstr(Path('/a/b').parents[0]) == '/a'",
    ),
    (
        "os.path.relpath",
        "import os\nos.path.relpath('/a/b', '/a') == 'b'",
    ),
];

const BUILTINS: &[(&str, &str)] = &[
    ("range", "list(range(2)) == [0, 1]"),
    ("len", "len('中文') == 2"),
    ("sum", "sum([1, 2]) == 3"),
    ("round", "round(1.25, 1) == 1.2"),
    ("enumerate", "list(enumerate(['x'], 1)) == [(1, 'x')]"),
    ("zip", "list(zip([1], [2])) == [(1, 2)]"),
    ("sorted", "sorted([3, 1, 2]) == [1, 2, 3]"),
    ("any", "any([False, True])"),
    ("all", "all([True, True])"),
    ("isinstance", "isinstance(1, int)"),
    ("map", "list(map(str, [1, 2])) == ['1', '2']"),
    ("filter", "list(filter(bool, [0, 1])) == [1]"),
];

const EXTRA_MODULES: &[&str] = &[
    "glob",
    "io",
    "shutil",
    "mimetypes",
    "PIL",
    "openpyxl",
    "pandas",
    "xlrd",
    "numpy",
    "xlsxwriter",
    "requests",
    "zipfile",
    "xml",
    "sys",
    "os",
    "os.path",
    "math",
    "csv",
    "json",
    "re",
    "pathlib",
    "datetime",
    "decimal",
    "collections",
    "itertools",
    "statistics",
];

fn probe(source: &str) -> bool {
    // Suspension is intentionally left unresolved. Even a future runtime
    // requesting a host import here cannot call into CELLAN or the OS.
    matches!(
        new_repl().feed_start(source, Vec::new(), PrintWriter::Disabled),
        Ok(ReplProgress::Complete { value, .. }) if value.as_ref().as_bool() == Some(true)
    )
}

fn probe_all(samples: &'static [(&str, &str)]) -> Features {
    samples
        .iter()
        .map(|&(key, code)| (key, probe(code)))
        .collect()
}

pub(crate) fn capabilities() -> &'static Capabilities {
    static REPORT: LazyLock<Capabilities> = LazyLock::new(|| {
        // Include new standard modules automatically. Retain previous names
        // and common third-party imports to detect changes in either direction.
        let mut modules = Features::new();
        for name in monty::builtin_module_names()
            .into_iter()
            .chain(EXTRA_MODULES.iter().copied())
        {
            modules
                .entry(name)
                .or_insert_with(|| probe(&format!("import {name}\nTrue")));
        }
        Capabilities {
            version: VERSION,
            modules,
            syntax: probe_all(SYNTAX),
            builtins: probe_all(BUILTINS),
        }
    });
    &REPORT
}

fn names(features: &Features, supported: bool) -> String {
    let items: Vec<_> = features
        .iter()
        .filter_map(|(&name, &ok)| (ok == supported).then_some(name))
        .collect();
    if items.is_empty() {
        "无".into()
    } else {
        items.join("/")
    }
}

pub(crate) fn prompt_hint() -> &'static str {
    static PROMPT: LazyLock<String> = LazyLock::new(|| {
        let c = capabilities();
        let mut hint = format!(
            "Monty {} 实测。可导入 {}。不可导入 {}。可用语法及方法 {}。未通过的语法及方法 {}。已测可用内置函数 {}。",
            c.version,
            names(&c.modules, true),
            names(&c.modules, false),
            names(&c.syntax, true),
            names(&c.syntax, false),
            names(&c.builtins, true)
        );
        if c.builtins.values().any(|&ok| !ok) {
            hint.push_str(&format!("未通过的内置函数 {}。", names(&c.builtins, false)));
        }
        if !c.syntax["yield"] {
            hint.push_str("生成器函数可改为收集列表再返回。");
        }
        if !c.syntax["del"] {
            hint.push_str("删除字典项用 dict.pop(key, None)。");
        }
        if !c.syntax["Path.relative_to"] && c.syntax["os.path.relpath"] {
            hint.push_str("相对路径用 os.path.relpath(str(p), '/input')。");
        }
        hint.push_str("仅代表所测用法，模块可导入不保证全部方法可用。表格和图片优先用宿主函数。");
        hint
    });
    &PROMPT
}
