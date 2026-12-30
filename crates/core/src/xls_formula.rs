//! 把公式 AST 编译成 BIFF8 的 RPN 记号流（`rgce`）。
//!
//! 函数号是从 Excel 自己写出的样本里逐条读出来的（`work/make_probe2.ps1` →
//! `examples/fn_map.rs`），不是照记忆抄的。表里第二列是 iftab，第三列是「固定参数个数」
//! （0 表示可变参数，用 ptgFuncVar；非 0 且实参个数正好吻合时用 ptgFunc）。
//!
//! 三个 BIFF8 特有机制：
//! - 数组常量 `{1,2,3}`：ptgArray 只存行列数，值放在 FORMULA 记录尾部的 rgcb 里；
//! - 定义名称：ptgName 的索引是「第几条 NAME 记录」，1 起；
//! - 2007 之后才有的函数：先 ptgName 把 `_xlfn.名字` 压栈，再 ptgFuncVar(iftab=0xFF)。

use crate::Value;
use crate::formula::{BinOp, Node, RefExpr};
use anyhow::{bail, Result};
use std::collections::HashMap;

/// 名字 → (iftab, 固定参数个数)
const FUNC_SPEC_TABLE: &[(&str, u16, u8)] = &[
    ("ABS", 24, 1),
    ("ACOS", 99, 1),
    ("ACOSH", 233, 1),
    ("ADDRESS", 219, 0),
    ("AND", 36, 0),
    ("AREAS", 75, 1),
    ("ASC", 214, 1),
    ("ASIN", 98, 1),
    ("ASINH", 232, 1),
    ("ATAN", 18, 1),
    ("ATAN2", 97, 2),
    ("ATANH", 234, 1),
    ("AVEDEV", 269, 0),
    ("AVERAGE", 5, 0),
    ("AVERAGEA", 361, 0),
    ("BAHTTEXT", 368, 1),
    ("BETADIST", 270, 0),
    ("BETAINV", 272, 0),
    ("BINOMDIST", 273, 4),
    ("CEILING", 288, 2),
    ("CELL", 125, 0),
    ("CHAR", 111, 1),
    ("CHIDIST", 274, 2),
    ("CHIINV", 275, 2),
    ("CHITEST", 306, 2),
    ("CHOOSE", 100, 0),
    ("CLEAN", 162, 1),
    ("CODE", 121, 1),
    ("COLUMN", 9, 0),
    ("COLUMNS", 77, 1),
    ("COMBIN", 276, 2),
    ("CONCATENATE", 336, 0),
    ("CONFIDENCE", 277, 3),
    ("CORREL", 307, 2),
    ("COS", 16, 1),
    ("COSH", 230, 1),
    ("COUNT", 0, 0),
    ("COUNTA", 169, 0),
    ("COUNTBLANK", 347, 1),
    ("COUNTIF", 346, 2),
    ("COVAR", 308, 2),
    ("CRITBINOM", 278, 3),
    ("DATE", 65, 3),
    ("DATEDIF", 351, 3),
    ("DATESTRING", 352, 1),
    ("DATEVALUE", 140, 1),
    ("DAVERAGE", 42, 3),
    ("DAY", 67, 1),
    ("DAYS360", 220, 0),
    ("DB", 247, 0),
    ("DBCS", 215, 1),
    ("DCOUNT", 40, 3),
    ("DCOUNTA", 199, 3),
    ("DDB", 144, 0),
    ("DEGREES", 343, 1),
    ("DEVSQ", 318, 0),
    ("DGET", 235, 3),
    ("DMAX", 44, 3),
    ("DMIN", 43, 3),
    ("DOLLAR", 13, 0),
    ("DPRODUCT", 189, 3),
    ("DSTDEV", 45, 3),
    ("DSTDEVP", 195, 3),
    ("DSUM", 41, 3),
    ("DVAR", 47, 3),
    ("DVARP", 196, 3),
    ("ERROR.TYPE", 261, 1),
    ("EVEN", 279, 1),
    ("EXACT", 117, 2),
    ("EXP", 21, 1),
    ("EXPONDIST", 280, 3),
    ("FACT", 184, 1),
    ("FALSE", 35, 0),
    ("FDIST", 281, 3),
    ("FIND", 124, 0),
    ("FINDB", 205, 0),
    ("FINV", 282, 3),
    ("FISHER", 283, 1),
    ("FISHERINV", 284, 1),
    ("FIXED", 14, 0),
    ("FLOOR", 285, 2),
    ("FORECAST", 309, 3),
    ("FREQUENCY", 252, 2),
    ("FTEST", 310, 2),
    ("FV", 57, 0),
    ("GAMMADIST", 286, 4),
    ("GAMMAINV", 287, 3),
    ("GAMMALN", 271, 1),
    ("GEOMEAN", 319, 0),
    ("GETPIVOTDATA", 358, 0),
    ("GROWTH", 52, 0),
    ("HARMEAN", 320, 0),
    ("HLOOKUP", 101, 0),
    ("HOUR", 71, 1),
    ("HYPERLINK", 359, 0),
    ("HYPGEOMDIST", 289, 4),
    ("IF", 1, 0),
    ("INDEX", 29, 0),
    ("INDIRECT", 148, 0),
    ("INFO", 244, 1),
    ("INT", 25, 1),
    ("INTERCEPT", 311, 2),
    ("IPMT", 167, 0),
    ("IRR", 62, 0),
    ("ISBLANK", 129, 1),
    ("ISERR", 126, 1),
    ("ISERROR", 3, 1),
    ("ISLOGICAL", 198, 1),
    ("ISNA", 2, 1),
    ("ISNONTEXT", 190, 1),
    ("ISNUMBER", 128, 1),
    ("ISPMT", 350, 4),
    ("ISREF", 105, 1),
    ("ISTEXT", 127, 1),
    ("KURT", 322, 0),
    ("LARGE", 325, 2),
    ("LEFT", 115, 0),
    ("LEFTB", 208, 0),
    ("LEN", 32, 1),
    // LENB uses ptgFuncVar (fixed=0) so both Excel and calamine decode its 1 arg reliably.
    ("LENB", 211, 0),
    ("LINEST", 49, 0),
    ("LN", 22, 1),
    ("LOG", 109, 0),
    ("LOG10", 23, 1),
    ("LOGEST", 51, 0),
    ("LOGINV", 291, 3),
    ("LOGNORMDIST", 290, 3),
    ("LOOKUP", 28, 0),
    ("LOWER", 112, 1),
    ("MATCH", 64, 0),
    ("MAX", 7, 0),
    ("MAXA", 362, 0),
    ("MDETERM", 163, 1),
    ("MEDIAN", 227, 0),
    ("MID", 31, 3),
    ("MIDB", 210, 3),
    ("MIN", 6, 0),
    ("MINA", 363, 0),
    ("MINUTE", 72, 1),
    ("MINVERSE", 164, 1),
    ("MIRR", 61, 3),
    // MMULT uses ptgFuncVar (fixed=0) so both Excel and calamine decode its 2 args reliably.
    ("MMULT", 165, 0),
    ("MOD", 39, 2),
    ("MODE", 330, 0),
    ("MONTH", 68, 1),
    ("N", 131, 1),
    ("NA", 10, 0),
    ("NEGBINOMDIST", 292, 3),
    ("NORMDIST", 293, 4),
    ("NORMINV", 295, 3),
    ("NORMSDIST", 294, 1),
    ("NORMSINV", 296, 1),
    ("NOT", 38, 1),
    ("NOW", 74, 0),
    ("NPER", 58, 0),
    ("NPV", 11, 0),
    ("NUMBERSTRING", 353, 2),
    ("ODD", 298, 1),
    ("OFFSET", 78, 0),
    ("OR", 37, 0),
    ("PEARSON", 312, 2),
    ("PERCENTILE", 328, 2),
    ("PERCENTRANK", 329, 0),
    ("PERMUT", 299, 2),
    ("PHONETIC", 360, 1),
    ("PI", 19, 0),
    ("PMT", 59, 0),
    ("POISSON", 300, 3),
    ("POWER", 337, 2),
    ("PPMT", 168, 0),
    ("PROB", 317, 0),
    ("PRODUCT", 183, 0),
    ("PROPER", 114, 1),
    ("PV", 56, 0),
    ("QUARTILE", 327, 2),
    ("RADIANS", 342, 1),
    ("RAND", 63, 0),
    ("RANK", 216, 0),
    ("RATE", 60, 0),
    ("REPLACE", 119, 4),
    ("REPLACEB", 207, 4),
    ("REPT", 30, 2),
    ("RIGHT", 116, 0),
    ("RIGHTB", 209, 0),
    ("ROMAN", 354, 0),
    ("ROUND", 27, 2),
    ("ROUNDDOWN", 213, 2),
    ("ROUNDUP", 212, 2),
    ("ROW", 8, 0),
    ("ROWS", 76, 1),
    ("RSQ", 313, 2),
    ("SEARCH", 82, 0),
    ("SEARCHB", 206, 0),
    ("SECOND", 73, 1),
    ("SIGN", 26, 1),
    ("SIN", 15, 1),
    ("SINH", 229, 1),
    ("SKEW", 323, 0),
    ("SLN", 142, 3),
    ("SLOPE", 315, 2),
    ("SMALL", 326, 2),
    ("SQRT", 20, 1),
    ("STANDARDIZE", 297, 3),
    ("STDEV", 12, 0),
    ("STDEVA", 366, 0),
    ("STDEVP", 193, 0),
    ("STDEVPA", 364, 0),
    ("STEYX", 314, 2),
    ("SUBSTITUTE", 120, 0),
    ("SUBTOTAL", 344, 0),
    ("SUM", 4, 0),
    ("SUMIF", 345, 0),
    ("SUMPRODUCT", 228, 0),
    ("SUMSQ", 321, 0),
    ("SUMX2MY2", 304, 2),
    ("SUMX2PY2", 305, 2),
    ("SUMXMY2", 303, 2),
    ("SYD", 143, 4),
    ("T", 130, 1),
    ("TAN", 17, 1),
    ("TANH", 231, 1),
    ("TDIST", 301, 3),
    ("TEXT", 48, 2),
    ("TIME", 66, 3),
    ("TIMEVALUE", 141, 1),
    ("TINV", 332, 2),
    ("TODAY", 221, 0),
    ("TRANSPOSE", 83, 1),
    ("TREND", 50, 0),
    ("TRIM", 118, 1),
    ("TRIMMEAN", 331, 2),
    ("TRUE", 34, 0),
    ("TRUNC", 197, 0),
    ("TTEST", 316, 4),
    ("TYPE", 86, 1),
    ("UPPER", 113, 1),
    ("USDOLLAR", 204, 0),
    ("VALUE", 33, 1),
    ("VAR", 46, 0),
    ("VARA", 367, 0),
    ("VARP", 194, 0),
    ("VARPA", 365, 0),
    ("VDB", 222, 0),
    ("VLOOKUP", 102, 0),
    ("WEEKDAY", 70, 0),
    ("WEIBULL", 302, 4),
    ("YEAR", 69, 1),
    ("ZTEST", 324, 0),
];

pub(crate) fn func_spec(name: &str) -> Option<(u16, u8)> {
    FUNC_SPEC_TABLE
        .binary_search_by(|(n, _, _)| (*n).cmp(name))
        .ok()
        .map(|i| (FUNC_SPEC_TABLE[i].1, FUNC_SPEC_TABLE[i].2))
}

/// 外部工作簿的表清单（写进 SUPBOOK，Excel 靠它显示表名）
#[derive(Clone, Default)]
pub struct BookSheets {
    pub file: String,
    pub sheets: Vec<String>,
}

/// 全局簿级结构：SUPBOOK 序号、EXTERNSHEET 条目
#[derive(Default)]
pub struct Externs {
    /// ixti → (supbook, 起表, 止表)
    pub entries: Vec<(u16, u16, u16)>,
    map: HashMap<(u16, u16, u16), u16>,
    /// supbook 1.. 是外部簿（0 是本簿自引用）
    pub books: Vec<BookSheets>,
    /// 用到了 2007+ 的 _xlfn 函数
    pub addin: bool,
}

impl Externs {
    pub fn add(&mut self, supbook: u16, first: u16, last: u16) -> u16 {
        let key = (supbook, first, last);
        if let Some(i) = self.map.get(&key) {
            return *i;
        }
        let i = self.entries.len() as u16;
        self.entries.push(key);
        self.map.insert(key, i);
        i
    }

    /// 登记一本外部簿，返回它的 supbook 序号
    pub fn book(&mut self, file: &str, sheets: Vec<String>) -> u16 {
        if let Some(i) = self
            .books
            .iter()
            .position(|b| b.file.eq_ignore_ascii_case(file))
        {
            return i as u16 + 1;
        }
        self.books.push(BookSheets {
            file: file.to_string(),
            sheets,
        });
        self.books.len() as u16
    }

    /// 延迟解析 add-in SUPBOOK 哨兵值：编译完所有外部簿后在写 EXTERNSHEET 时统一映射到 `books.len() + 1`
    pub const ADDIN_SUPBOOK: u16 = u16::MAX;

    // MS-XLS §2.4.271 & §2.5.344. A same-sheet link is a separate SUPBOOK
    // with a one-character NUL path and an unscoped XTI (-2, -2). Resolve
    // its index only after the external workbook list is complete.
    const SAME_SHEET_SUPBOOK: u16 = u16::MAX - 1;

    fn same_sheet_ixti(&mut self) -> u16 {
        self.add(Self::SAME_SHEET_SUPBOOK, 0xfffe, 0xfffe)
    }

    pub(crate) fn uses_same_sheet(&self) -> bool {
        self.map.contains_key(&(Self::SAME_SHEET_SUPBOOK, 0xfffe, 0xfffe))
    }

    pub fn addin_index(&mut self) -> u16 {
        self.addin = true;
        Self::ADDIN_SUPBOOK
    }

    pub fn resolved_supbook(&self, sup: u16) -> u16 {
        if sup == Self::SAME_SHEET_SUPBOOK {
            self.books.len() as u16 + 1 + u16::from(self.addin)
        } else if sup == Self::ADDIN_SUPBOOK {
            self.books.len() as u16 + 1
        } else {
            sup
        }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// 名称空间：先用户名称（1..n），再 _xlfn 函数名（n+1..）
#[derive(Default)]
pub struct NameSpace {
    /// (名字, 作用表, 定义 rgce)
    pub user: Vec<(String, Option<usize>, Vec<u8>)>,
    /// 与 `user` 一一对应的尾部扩展数据 `rgcb`（例如定义名称里的数组常量 `PtgExtraArray`）
    user_rgcb: Vec<Vec<u8>>,
    /// 用到过但表里没有的函数，按出现顺序
    pub future: Vec<String>,
    defined: HashMap<(Option<usize>, String), u16>,
}

/// NAME 记录的编号从 1 起，只有 16 位。
pub(crate) const MAX_NAME_RECORDS: usize = u16::MAX as usize;

pub(crate) fn name_records_full() -> anyhow::Error {
    anyhow::anyhow!(
        "定义名称、打印区域、筛选区域和新版函数合计超过 .xls 的 {MAX_NAME_RECORDS} 个上限，请删除不用的名称，或另存为 .xlsx"
    )
}

impl NameSpace {
    /// 登记一个名称并返回编号，编号用完时不登记。
    pub fn push_user(&mut self, name: String, scope: Option<usize>) -> Option<u16> {
        let idx = u16::try_from(self.user.len() + 1).ok()?;
        self.defined.insert((scope, name.to_lowercase()), idx);
        self.user.push((name, scope, Vec::new()));
        self.user_rgcb.push(Vec::new());
        Some(idx)
    }

    pub fn set_rgce(&mut self, idx: u16, rgce: Vec<u8>) {
        if let Some(slot) = self.user.get_mut(idx as usize - 1) {
            slot.2 = rgce;
        }
    }

    pub(crate) fn set_rgcb(&mut self, idx: u16, rgcb: Vec<u8>) {
        if let Some(slot) = self.user_rgcb.get_mut(idx as usize - 1) {
            *slot = rgcb;
        }
    }

    pub(crate) fn user_rgcb(&self, pos: usize) -> &[u8] {
        self.user_rgcb.get(pos).map_or(&[], Vec::as_slice)
    }

    /// 优先查找当前工作表局部名称，未命中时回退工作簿全局名称。
    pub fn lookup_in_sheet(&self, name: &str, cur_sheet: usize) -> Option<u16> {
        let key = name.to_lowercase();
        self.defined
            .get(&(Some(cur_sheet), key.clone()))
            .or_else(|| self.defined.get(&(None, key)))
            .copied()
    }

    /// 仅查找工作簿级全局名称（`scope == None`）。
    pub fn lookup_workbook(&self, name: &str) -> Option<u16> {
        let key = name.to_lowercase();
        self.defined.get(&(None, key)).copied()
    }

    pub fn lookup(&self, name: &str) -> Option<u16> {
        let key = name.to_lowercase();
        if let Some(&idx) = self.defined.get(&(None, key.clone())) {
            return Some(idx);
        }
        self.defined
            .iter()
            .find_map(|((_, k), &idx)| (*k == key).then_some(idx))
    }

    /// 未来函数：没有就登记一个 `_xlfn.名字`（FILTER/SORT 登记为 `_xlfn._xlws.名字`）
    pub fn future_index(&mut self, name: &str) -> Result<u16> {
        let upper = name.to_ascii_uppercase();
        let tag = if upper.starts_with("_XLFN.") {
            upper
        } else if matches!(upper.as_str(), "FILTER" | "SORT") {
            format!("_xlfn._xlws.{upper}")
        } else {
            format!("_xlfn.{upper}")
        };
        let known = self.future.iter().position(|n| n.eq_ignore_ascii_case(&tag));
        let pos = known.unwrap_or(self.future.len());
        let idx = u16::try_from(self.user.len() + pos + 1).map_err(|_| name_records_full())?;
        if known.is_none() {
            self.future.push(tag);
        }
        Ok(idx)
    }
}

pub struct Compiler<'a> {
    pub sheets: &'a [String],
    pub cur_sheet: usize,
    pub externs: &'a mut Externs,
    pub names: &'a mut NameSpace,
    /// 外部簿表清单（来自 wb.links）
    pub books: &'a [BookSheets],
    /// 数组常量的值（FORMULA 记录尾部 rgcb）
    pub extra: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum TokenClass {
    /// Reference class (`0x2x` / `0x3x`): e.g. `ptgRefR (0x24)`, `ptgAreaR (0x25)`.
    Ref,
    /// Value class (`0x4x` / `0x5x`): e.g. `ptgRefV (0x44)`, `ptgAreaV (0x45)`.
    Value,
    /// Array class (`0x6x` / `0x7x`): e.g. `ptgRefA (0x64)`, `ptgAreaA (0x65)`, `ptgArea3dA (0x7B)`.
    Array,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FormulaContext {
    /// Regular worksheet/CF/DV formula: sheetless refs emit 2D `PtgRef` (0x24) / `PtgArea` (0x25).
    Worksheet,
    /// Sheet-scoped `NAME` (`itab = Some(sheet_idx + 1)`): sheetless refs emit 3D
    /// `PtgRef3d` / `PtgArea3d` bound to `cur_sheet`.
    SheetScopedName,
    /// Sheetless workbook names use 3D references to the caller's sheet.
    WorkbookScopedName,
    /// Worksheet formula stored in an `ARRAY (0x0221)` record: references are encoded as for
    /// `Worksheet`, but operands never intersect implicitly.
    ArrayFormula,
}

impl Compiler<'_> {
    pub fn compile(&mut self, node: &Node) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(32);
        self.compile_into(node, &mut out)?;
        Ok(out)
    }

    pub fn compile_into(&mut self, node: &Node, out: &mut Vec<u8>) -> Result<()> {
        out.clear();
        self.compile_root_into(node, TokenClass::Value, FormulaContext::Worksheet, out)
    }

    /// 编译工作表引用类公式（如 DV 列表引用；顶层采用 Reference 类 0x24/0x25，不强制 3D）。
    /// Compile the body of an `ARRAY (0x0221)` record.
    pub(crate) fn compile_array_into(&mut self, node: &Node, out: &mut Vec<u8>) -> Result<()> {
        self.compile_root_into(node, TokenClass::Array, FormulaContext::ArrayFormula, out)
    }

    pub fn compile_ref(&mut self, node: &Node) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(32);
        self.compile_root_into(node, TokenClass::Ref, FormulaContext::Worksheet, &mut out)?;
        Ok(out)
    }

    /// 编译工作表级定义名称公式（MS-XLS §2.5.198.21 NameParsedFormula：顶层采用 Reference 类，
    /// 且所有未限定单元格/区域引用绑定到 `self.cur_sheet` 的 3D `PtgRef3d`/`PtgArea3d`）。
    pub fn compile_name(&mut self, node: &Node) -> Result<Vec<u8>> {
        self.compile_name_scoped(node, Some(self.cur_sheet))
    }

    /// 工作簿级名称中的未限定引用指向调用公式所在工作表。
    pub fn compile_workbook_name(&mut self, node: &Node) -> Result<Vec<u8>> {
        self.compile_name_scoped(node, None)
    }

    /// 按作用域编译定义名称公式（MS-XLS §2.5.198.21 `NameParsedFormula`）：
    /// - `scope = Some(sheet_idx)`：工作表级名称，未限定引用绑定到 `sheet_idx` 的 3D `PtgRef3d`/`PtgArea3d`；
    /// - 工作簿级名称使用 same-sheet SUPBOOK，不绑定到第一张表。
    pub fn compile_name_scoped(&mut self, node: &Node, scope: Option<usize>) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(32);
        let prev_sheet = self.cur_sheet;
        let fctx = match scope {
            Some(si) => {
                if si >= self.sheets.len() {
                    bail!("名称作用表索引越界");
                }
                self.cur_sheet = si;
                FormulaContext::SheetScopedName
            }
            None => FormulaContext::WorkbookScopedName,
        };
        let res = self.compile_root_into(node, TokenClass::Ref, fctx, &mut out);
        self.cur_sheet = prev_sheet;
        res?;
        Ok(out)
    }

    fn compile_root_into(
        &mut self,
        node: &Node,
        ctx: TokenClass,
        fctx: FormulaContext,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let without_operator;
        let node = if crate::implicit_cells::has_implicit(node) {
            let ordinary = (ctx == TokenClass::Value && fctx == FormulaContext::Worksheet)
                .then(|| crate::implicit_cells::ordinary_form(node))
                .flatten();
            without_operator = ordinary.unwrap_or_else(|| {
                let mut node = node.clone();
                crate::implicit_cells::with_single_calls(&mut node);
                node
            });
            &without_operator
        } else {
            node
        };
        self.emit_ctx(node, ctx, fctx, out)?;
        if matches!(node, Node::Binary(BinOp::Add | BinOp::Sub, ..)) {
            out.push(0x15); // A parenthesized root keeps the intermediate IEEE result.
        }
        Ok(())
    }

    fn emit_ctx(
        &mut self,
        node: &Node,
        ctx: TokenClass,
        fctx: FormulaContext,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let ctx = if fctx == FormulaContext::ArrayFormula {
            array_formula_class(node, ctx)
        } else {
            ctx
        };
        match node {
            Node::Number(n) => {
                if *n >= 0.0 && *n <= 65535.0 && n.fract() == 0.0 {
                    out.push(0x1E);
                    out.extend_from_slice(&(*n as u16).to_le_bytes());
                } else {
                    out.push(0x1F);
                    out.extend_from_slice(&n.to_le_bytes());
                }
            }
            Node::Text(t) => {
                let units: Vec<u16> = t.encode_utf16().collect();
                if units.len() > 255 {
                    bail!("字符串常量太长（>255 字符），.xls 写不了");
                }
                out.push(0x17);
                out.push(units.len() as u8);
                out.push(1);
                for u in units {
                    out.extend_from_slice(&u.to_le_bytes());
                }
            }
            Node::Bool(b) => {
                out.push(0x1D);
                out.push(if *b { 1 } else { 0 });
            }
            Node::Err(e) => {
                out.push(0x1C);
                out.push(err_code(*e));
            }
            Node::Empty => out.push(0x16),
            Node::Ref(r) => self.emit_ref(r, ctx, fctx, out)?,
            Node::Spill(_) => bail!("动态数组溢出引用 A1# 不能写入 .xls"),
            Node::Implicit(_) => bail!("隐式交集 @ 不能写入 .xls"),
            Node::Range(a, b) => self.emit_area(a, b, ctx, fctx, out)?,
            Node::Array(rows, cols, vals) => self.emit_array(*rows, *cols, vals, out)?,
            Node::Name(_) | Node::ScopedName { .. } => {
                let idx = match node {
                    // Use a self-book PtgNameX for an explicitly qualified
                    // worksheet name. A bare PtgName slot calculates in Excel
                    // but can rebind to the caller's local name on round-trip.
                    Node::ScopedName { book: None, sheet: Some(sheet), name }
                        if matches!(fctx, FormulaContext::Worksheet | FormulaContext::ArrayFormula) =>
                    {
                        let target = self.sheets.iter().position(|s| s.eq_ignore_ascii_case(sheet))
                            .ok_or_else(|| anyhow::anyhow!("名称作用表「{sheet}」不存在"))?;
                        let idx = *self.names.defined.get(&(Some(target), name.to_lowercase()))
                            .ok_or_else(|| anyhow::anyhow!("表「{sheet}」未定义局部名称「{name}」"))?;
                        let xti = self.externs.add(0, target as u16, target as u16);
                        out.push(match ctx {
                            TokenClass::Ref => 0x39,
                            TokenClass::Value => 0x59,
                            TokenClass::Array => 0x79,
                        });
                        out.extend_from_slice(&xti.to_le_bytes());
                        out.extend_from_slice(&u32::from(idx).to_le_bytes());
                        return Ok(());
                    }
                    Node::Name(n) => match fctx {
                    FormulaContext::WorkbookScopedName => match self.names.lookup_workbook(n) {
                        Some(idx) => idx,
                        None if self.names.lookup(n).is_some() => {
                            bail!("工作簿级名称不能直接引用工作表局部名称「{n}」，写不进 .xls")
                        }
                        None => bail!("名称「{n}」没有定义，写不进 .xls"),
                    },
                    FormulaContext::Worksheet
                    | FormulaContext::ArrayFormula
                    | FormulaContext::SheetScopedName => {
                        let Some(idx) = self.names.lookup_in_sheet(n, self.cur_sheet) else {
                            bail!("名称「{n}」没有定义，写不进 .xls");
                        };
                        idx
                    }
                    },
                    _ => bail!("作用域限定名称暂不支持写入 .xls"),
                };
                out.push(match ctx {
                    TokenClass::Ref => 0x23,
                    TokenClass::Value => 0x43,
                    TokenClass::Array => 0x63,
                });
                out.extend_from_slice(&idx.to_le_bytes());
                out.extend_from_slice(&[0, 0]);
            }
            Node::Unary(neg, inner) => {
                let op_ctx = if ctx == TokenClass::Array {
                    TokenClass::Array
                } else {
                    TokenClass::Value
                };
                self.emit_ctx(inner, op_ctx, fctx, out)?;
                if matches!(inner.as_ref(), Node::Binary(..)) {
                    out.push(0x15); // ptgParen preserves display precedence, e.g. --(A2:A6="x")
                }
                out.push(if *neg { 0x13 } else { 0x12 });
            }
            Node::Percent(inner) => {
                let op_ctx = if ctx == TokenClass::Array {
                    TokenClass::Array
                } else {
                    TokenClass::Value
                };
                self.emit_ctx(inner, op_ctx, fctx, out)?;
                if matches!(inner.as_ref(), Node::Binary(..) | Node::Unary(..)) {
                    out.push(0x15);
                }
                out.push(0x14);
            }
            Node::Binary(op, a, b) => {
                let op_ctx = if ctx == TokenClass::Array {
                    TokenClass::Array
                } else {
                    TokenClass::Value
                };
                self.emit_ctx(a, op_ctx, fctx, out)?;
                if lhs_needs_paren(*op, a) {
                    out.push(0x15);
                }
                self.emit_ctx(b, op_ctx, fctx, out)?;
                if rhs_needs_paren(*op, b) {
                    out.push(0x15);
                }
                out.push(binop_code(*op));
            }
            Node::Func(name, args) => {
                let upper = name.to_ascii_uppercase();
                let ret_cls = func_token_class(&upper, ctx);
                if let Some((idx, fixed)) = func_spec(&upper) {
                    for (i, a) in args.iter().enumerate() {
                        // Excel intersects array-class `CHOOSE` branches; it writes them as references.
                        let child_cls = if ctx == TokenClass::Array
                            && upper == "CHOOSE"
                            && i > 0
                            && is_reference_operand(a)
                        {
                            TokenClass::Ref
                        } else {
                            arg_class(&upper, i, ctx)
                        };
                        self.emit_ctx(a, child_cls, fctx, out)?;
                    }
                    if (fixed != 0 && args.len() == usize::from(fixed))
                        || (fixed == 0 && args.is_empty() && is_const_func(&upper))
                    {
                        out.push(match ret_cls {
                            TokenClass::Ref => 0x21,
                            TokenClass::Value => 0x41,
                            TokenClass::Array => 0x61,
                        });
                        out.extend_from_slice(&idx.to_le_bytes());
                    } else {
                        if args.len() > 250 {
                            bail!("函数 {name} 参数太多（{} 个），.xls 放不下", args.len());
                        }
                        out.push(match ret_cls {
                            TokenClass::Ref => 0x22,
                            TokenClass::Value => 0x42,
                            TokenClass::Array => 0x62,
                        });
                        out.push(args.len() as u8);
                        out.extend_from_slice(&idx.to_le_bytes());
                    }
                } else {
                    // 2007+ 的函数：名字压栈 + ptgFuncVar(iftab=0xFF)
                    if args.len() > 250 {
                        bail!("函数 {name} 参数太多（{} 个），.xls 放不下", args.len());
                    }
                    let idx = self.names.future_index(&upper)?;
                    let addin = self.externs.addin_index();
                    self.externs.add(addin, 0xFFFE, 0xFFFE);
                    out.push(0x23);
                    out.extend_from_slice(&idx.to_le_bytes());
                    out.extend_from_slice(&[0, 0]);
                    for (i, a) in args.iter().enumerate() {
                        let child_cls = arg_class(&upper, i, ctx);
                        self.emit_ctx(a, child_cls, fctx, out)?;
                    }
                    out.push(match ret_cls {
                        TokenClass::Ref => 0x22,
                        TokenClass::Value => 0x42,
                        TokenClass::Array => 0x62,
                    });
                    out.push(args.len() as u8 + 1);
                    out.extend_from_slice(&[0xFF, 0x00]);
                }
            }
            Node::DynRange(a, b) => {
                self.emit_ctx(a, TokenClass::Ref, fctx, out)?;
                self.emit_ctx(b, TokenClass::Ref, fctx, out)?;
                out.push(0x11); // tRange (:)
            }
            Node::Intersect(a, b) => {
                self.emit_ctx(a, TokenClass::Ref, fctx, out)?;
                self.emit_ctx(b, TokenClass::Ref, fctx, out)?;
                out.push(0x0F); // tIsect ( )
            }
            Node::Union(items) => {
                if let Some((first, rest)) = items.split_first() {
                    self.emit_ctx(first, TokenClass::Ref, fctx, out)?;
                    for item in rest {
                        self.emit_ctx(item, TokenClass::Ref, fctx, out)?;
                        out.push(0x10); // tUnion (,)
                    }
                    out.push(0x15); // tParen
                }
            }
        }
        Ok(())
    }

    /// 数组常量：token 里放行列数，值追加到 rgcb
    fn emit_array(
        &mut self,
        rows: usize,
        cols: usize,
        vals: &[Value],
        out: &mut Vec<u8>,
    ) -> Result<()> {
        if rows == 0 || cols == 0 || rows * cols > 0x40 {
            bail!("数组常量尺寸不支持（{rows}×{cols}）");
        }
        if vals.len() != rows * cols {
            bail!("数组常量元素个数不对（{rows}×{cols} 但给了 {} 个）", vals.len());
        }
        out.push(0x60);
        out.push((cols - 1) as u8);
        out.push((rows - 1) as u8);
        out.extend_from_slice(&[0, 0, 0, 0, 0]);
        self.extra.push((cols - 1) as u8);
        self.extra.push((rows - 1) as u8);
        self.extra.push(0);
        for v in vals {
            let (tag, payload): (u8, Vec<u8>) = match v {
                Value::Empty => (0x00, vec![0u8; 8]),
                Value::Number(n) => (0x01, n.to_le_bytes().to_vec()),
                Value::Bool(b) => {
                    let mut b8 = vec![0u8; 8];
                    b8[0] = if *b { 1 } else { 0 };
                    (0x04, b8)
                }
                Value::Error(e) => {
                    let mut b8 = vec![0u8; 8];
                    b8[0] = err_code(*e);
                    (0x10, b8)
                }
                Value::Text(_) => {
                    bail!("数组常量里的文本/嵌套数组暂时写不进 .xls")
                }
            };
            self.extra.push(tag);
            self.extra.extend_from_slice(&payload);
        }
        Ok(())
    }

    fn emit_ref(
        &mut self,
        r: &RefExpr,
        ctx: TokenClass,
        fctx: FormulaContext,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let (row, col) = self.check_coords(r)?;
        let ref3d_op = match ctx {
            TokenClass::Ref => 0x3A,
            TokenClass::Value => 0x5A,
            TokenClass::Array => 0x7A,
        };
        if let (Some(first), Some(last)) = (r.sheet.as_deref(), r.sheet2.as_deref()) {
            let ixti = match r.book.as_deref() {
                Some(book) => self.book_ixti_span(book, first, last)?,
                None => self.ixti_span(first, last)?,
            };
            out.push(ref3d_op);
            out.extend_from_slice(&ixti.to_le_bytes());
            out.extend_from_slice(&row.to_le_bytes());
            out.extend_from_slice(&self.col_word(col, r, fctx).to_le_bytes());
            return Ok(());
        }
        if let Some(book) = r.book.clone() {
            let ixti = self.book_ixti(&book, r.sheet.as_deref())?;
            out.push(ref3d_op);
            out.extend_from_slice(&ixti.to_le_bytes());
            out.extend_from_slice(&row.to_le_bytes());
            out.extend_from_slice(&self.col_word(col, r, fctx).to_le_bytes());
            return Ok(());
        }
        match &r.sheet {
            None => match fctx {
                FormulaContext::SheetScopedName => {
                    let sh = self
                        .sheets
                        .get(self.cur_sheet)
                        .ok_or_else(|| anyhow::anyhow!("名称作用表索引越界"))?
                        .clone();
                    let ixti = self.ixti(&sh)?;
                    out.push(ref3d_op);
                    out.extend_from_slice(&ixti.to_le_bytes());
                    out.extend_from_slice(&row.to_le_bytes());
                    out.extend_from_slice(&self.col_word(col, r, fctx).to_le_bytes());
                }
                FormulaContext::WorkbookScopedName => {
                    out.push(ref3d_op);
                    out.extend_from_slice(&self.externs.same_sheet_ixti().to_le_bytes());
                    out.extend_from_slice(&row.to_le_bytes());
                    out.extend_from_slice(&self.col_word(col, r, fctx).to_le_bytes());
                }
                FormulaContext::Worksheet | FormulaContext::ArrayFormula => {
                    out.push(match ctx {
                        TokenClass::Ref => 0x24,
                        TokenClass::Value => 0x44,
                        TokenClass::Array => 0x64,
                    });
                    out.extend_from_slice(&row.to_le_bytes());
                    out.extend_from_slice(&self.col_word(col, r, fctx).to_le_bytes());
                }
            },
            Some(sh) => {
                let ixti = self.ixti(sh)?;
                out.push(ref3d_op);
                out.extend_from_slice(&ixti.to_le_bytes());
                out.extend_from_slice(&row.to_le_bytes());
                out.extend_from_slice(&self.col_word(col, r, fctx).to_le_bytes());
            }
        }
        Ok(())
    }

    fn emit_area(
        &mut self,
        a: &RefExpr,
        b: &RefExpr,
        ctx: TokenClass,
        fctx: FormulaContext,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let mut a = a.clone();
        let mut b = b.clone();
        normalize_area(&mut a, &mut b);
        let (r1, c1) = self.check_coords(&a)?;
        let (r2, c2) = self.check_coords(&b)?;
        let book = a.book.clone().or_else(|| b.book.clone());
        let sheet = a.sheet.clone().or_else(|| b.sheet.clone());
        let end_sheet = b.sheet2.as_deref().or(a.sheet2.as_deref());
        let area3d_op = match ctx {
            TokenClass::Ref => 0x3B,
            TokenClass::Value => 0x5B,
            TokenClass::Array => 0x7B,
        };
        if let (Some(first), Some(last)) = (sheet.as_deref(), end_sheet) {
            let ixti = match book.as_deref() {
                Some(bk) => self.book_ixti_span(bk, first, last)?,
                None => self.ixti_span(first, last)?,
            };
            out.push(area3d_op);
            out.extend_from_slice(&ixti.to_le_bytes());
        } else if let Some(book) = book {
            let ixti = self.book_ixti(&book, sheet.as_deref())?;
            out.push(area3d_op);
            out.extend_from_slice(&ixti.to_le_bytes());
        } else if let Some(sh) = sheet {
            let ixti = self.ixti(&sh)?;
            out.push(area3d_op);
            out.extend_from_slice(&ixti.to_le_bytes());
        } else {
            match fctx {
                FormulaContext::SheetScopedName => {
                    let sh = self
                        .sheets
                        .get(self.cur_sheet)
                        .ok_or_else(|| anyhow::anyhow!("名称作用表索引越界"))?
                        .clone();
                    let ixti = self.ixti(&sh)?;
                    out.push(area3d_op);
                    out.extend_from_slice(&ixti.to_le_bytes());
                }
                FormulaContext::WorkbookScopedName => {
                    out.push(area3d_op);
                    out.extend_from_slice(&self.externs.same_sheet_ixti().to_le_bytes());
                }
                FormulaContext::Worksheet | FormulaContext::ArrayFormula => {
                    out.push(match ctx {
                        TokenClass::Ref => 0x25,
                        TokenClass::Value => 0x45,
                        TokenClass::Array => 0x65,
                    });
                }
            }
        }
        out.extend_from_slice(&r1.to_le_bytes());
        out.extend_from_slice(&r2.to_le_bytes());
        out.extend_from_slice(&self.col_word(c1, &a, fctx).to_le_bytes());
        out.extend_from_slice(&self.col_word(c2, &b, fctx).to_le_bytes());
        Ok(())
    }

    fn check_coords(&self, r: &RefExpr) -> Result<(u16, u16)> {
        if r.row < 0 || r.row > 65535 {
            bail!(".xls 最多 65536 行，公式引用了第 {} 行", r.row + 1);
        }
        if r.col < 0 || r.col > 255 {
            bail!(".xls 最多 256 列，公式引用了第 {} 列", r.col + 1);
        }
        Ok((r.row as u16, r.col as u16))
    }

    fn col_word(&self, col: u16, r: &RefExpr, context: FormulaContext) -> u16 {
        // CELLAN evaluates a defined name's A1 at A1 regardless of the calling
        // cell. Excel interprets relative NAME bits as offsets from that cell.
        // Anchor the coordinates independently of how the sheet is selected.
        if !matches!(context, FormulaContext::Worksheet | FormulaContext::ArrayFormula) {
            return col;
        }
        let mut w = col & 0x3FFF;
        if !r.col_abs {
            w |= 0x4000;
        }
        if !r.row_abs {
            w |= 0x8000;
        }
        w
    }

    fn ixti_span(&mut self, first: &str, last: &str) -> Result<u16> {
        let find = |s: &str| -> Result<usize> {
            self.sheets
                .iter()
                .position(|x| x.eq_ignore_ascii_case(s))
                .ok_or_else(|| anyhow::anyhow!("引用了不存在的工作表 {s}"))
        };
        let mut a = find(first)?;
        let mut b = find(last)?;
        if a > b { std::mem::swap(&mut a, &mut b); }
        Ok(self.externs.add(0, a as u16, b as u16))
    }

    fn ixti(&mut self, sheet: &str) -> Result<u16> {
        let Some(i) = self
            .sheets
            .iter()
            .position(|s| s == sheet)
            .or_else(|| {
                self.sheets
                    .iter()
                    .position(|s| s.eq_ignore_ascii_case(sheet))
            })
        else {
            bail!("引用了不存在的工作表 {sheet}");
        };
        Ok(self.externs.add(0, i as u16, i as u16))
    }

    fn resolve_book(&self, book: &str) -> Result<BookSheets> {
        let idx: Option<usize> = if let Ok(n) = book.parse::<usize>() {
            n.checked_sub(1)
        } else {
            self.books.iter().position(|b| {
                b.file.eq_ignore_ascii_case(book)
                    || b.file.eq_ignore_ascii_case(&format!("{book}.xls"))
                    || b.file.eq_ignore_ascii_case(&format!("{book}.xlsx"))
            })
            // A source written with its folder is still called by its file name, if that is unique.
            .or_else(|| {
                let mut named = self
                    .books
                    .iter()
                    .enumerate()
                    .filter(|(_, b)| clean_virtual_path(&b.file).eq_ignore_ascii_case(book));
                let (i, _) = named.next()?;
                named.next().is_none().then_some(i)
            })
        };
        idx.and_then(|i| self.books.get(i))
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("跨工作簿引用 [{book}] 找不到对应的外部链接"))
    }

    /// 跨簿三维引用：`[1]First:Third!A1` → 外部 supbook + 首尾表索引。
    fn book_ixti_span(&mut self, book: &str, first: &str, last: &str) -> Result<u16> {
        let entry = self.resolve_book(book)?;
        let find = |s: &str| -> Result<usize> {
            entry
                .sheets
                .iter()
                .position(|x| x.eq_ignore_ascii_case(s))
                .ok_or_else(|| anyhow::anyhow!("外部工作簿 [{}] 找不到工作表 {s}", entry.file))
        };
        let mut a = find(first)?;
        let mut b = find(last)?;
        if a > b {
            std::mem::swap(&mut a, &mut b);
        }
        let a = u16::try_from(a)
            .map_err(|_| anyhow::anyhow!("外部工作簿 [{}] 工作表索引超出 BIFF8 上限", entry.file))?;
        let b = u16::try_from(b)
            .map_err(|_| anyhow::anyhow!("外部工作簿 [{}] 工作表索引超出 BIFF8 上限", entry.file))?;
        let sup = self.externs.book(&entry.file, entry.sheets);
        Ok(self.externs.add(sup, a, b))
    }

    /// 跨簿引用：book 可能是 `[1]` 这样的序号，也可能是文件名
    fn book_ixti(&mut self, book: &str, sheet: Option<&str>) -> Result<u16> {
        let entry = self.resolve_book(book)?;
        let Some(sheet_name) = sheet else {
            bail!("跨工作簿引用 [{}] 缺少工作表名", entry.file);
        };
        let Some(pos) = entry
            .sheets
            .iter()
            .position(|x| x.eq_ignore_ascii_case(sheet_name))
        else {
            bail!("外部工作簿 [{}] 找不到工作表 {sheet_name}", entry.file);
        };
        let sheet_no = u16::try_from(pos)
            .map_err(|_| anyhow::anyhow!("外部工作簿 [{}] 工作表索引超出 BIFF8 上限", entry.file))?;
        let sup = self.externs.book(&entry.file, entry.sheets);
        Ok(self.externs.add(sup, sheet_no, sheet_no))
    }
}

/// Operand class inside an array formula: nothing is value-class, and a reference-class slot
/// (`SUM(…)`) keeps `Ref` only for operands that really are references.
fn array_formula_class(node: &Node, ctx: TokenClass) -> TokenClass {
    if ctx == TokenClass::Ref && is_reference_operand(node) {
        TokenClass::Ref
    } else {
        TokenClass::Array
    }
}

fn is_reference_operand(node: &Node) -> bool {
    match node {
        Node::Ref(_)
        | Node::Range(..)
        | Node::Name(_)
        | Node::DynRange(..)
        | Node::Intersect(..)
        | Node::Union(_) => true,
        Node::Func(name, _) => {
            matches!(name.to_ascii_uppercase().as_str(), "INDEX" | "OFFSET" | "INDIRECT")
        }
        _ => false,
    }
}

/// Wrap every multi-cell operand that Excel would reduce to one cell when `node` is stored as an
/// ordinary (non-array) BIFF8 formula. Returns whether there was one: such a formula only keeps
/// its array result when it is stored in an `ARRAY` record.
pub(crate) fn intersect_operands(
    node: &mut Node,
    is_range_name: &dyn Fn(Option<&str>, &str) -> bool,
) -> bool {
    intersect_operand(node, TokenClass::Value, is_range_name)
}

pub(crate) fn bare_func_name(upper: &str) -> &str {
    upper
        .strip_prefix("_XLFN._XLWS.")
        .or_else(|| upper.strip_prefix("_XLFN."))
        .unwrap_or(upper)
}

/// Can this `INDEX`/`OFFSET` call return several cells, judging by its arguments?
fn returns_range(bare: &str, args: &[Node]) -> bool {
    match bare {
        "INDEX" => {
            args.len() >= 2
                && args[1..].iter().any(|arg| {
                    matches!(arg, Node::Empty) || matches!(arg, Node::Number(n) if *n == 0.0)
                })
        }
        "OFFSET" => args.len() >= 4,
        _ => false,
    }
}

fn intersect_operand(
    node: &mut Node,
    ctx: TokenClass,
    rules: &dyn Fn(Option<&str>, &str) -> bool,
) -> bool {
    let operator_ctx = if ctx == TokenClass::Array { ctx } else { TokenClass::Value };
    let multi_cell = |node: &Node| match node {
        Node::Range(a, b) => {
            a.row != b.row || a.col != b.col || a.sheet2.is_some() || b.sheet2.is_some()
        }
        Node::Name(name) => rules(None, name),
        Node::ScopedName { name, sheet: Some(sheet), book: None } => rules(Some(sheet), name),
        Node::DynRange(..) => true,
        _ => false,
    };
    if ctx == TokenClass::Value && multi_cell(node) {
        let operand = std::mem::replace(node, Node::Empty);
        *node = Node::Implicit(Box::new(operand));
        return true;
    }
    match node {
        Node::Unary(_, a) | Node::Percent(a) => intersect_operand(a, operator_ctx, rules),
        Node::Binary(_, a, b) => {
            // Both sides must be visited: no short circuit.
            intersect_operand(a, operator_ctx, rules)
                | intersect_operand(b, operator_ctx, rules)
        }
        Node::DynRange(a, b) | Node::Intersect(a, b) => {
            intersect_operand(a, TokenClass::Ref, rules)
                | intersect_operand(b, TokenClass::Ref, rules)
        }
        Node::Union(items) => items.iter_mut().fold(false, |hit, item| {
            intersect_operand(item, TokenClass::Ref, rules) | hit
        }),
        Node::Func(name, args) => {
            let upper = name.to_ascii_uppercase();
            let bare = bare_func_name(&upper);
            // These build an array themselves; an ordinary formula sees only its first element.
            let array_source = ctx != TokenClass::Array
                && (crate::is_native_dynamic_fn_name(bare)
                    || bare == "TRANSPOSE"
                    || (matches!(bare, "ROW" | "COLUMN") && args.first().is_some_and(multi_cell))
                    || (ctx == TokenClass::Value
                        && (func_returns_array(bare)
                            || returns_range(bare, args))));
            let mut hit = array_source;
            for (i, arg) in args.iter_mut().enumerate() {
                hit |= intersect_operand(arg, arg_class(bare, i, ctx), rules);
            }
            if array_source {
                let call = std::mem::replace(node, Node::Empty);
                *node = Node::Implicit(Box::new(call));
            }
            hit
        }
        _ => false,
    }
}

fn is_const_func(name: &str) -> bool {
    matches!(name, "PI" | "NOW" | "TODAY" | "TRUE" | "FALSE" | "NA" | "RAND")
}

/// BIFF8 functions capable of returning a Reference-class token (`0x21`/`0x22`) when
/// evaluated in a reference context (e.g. `SUM(A1:INDEX(A1:A5,3))` or `SUM(OFFSET(A1,1,0))`).
fn func_returns_ref(upper: &str) -> bool {
    matches!(
        upper,
        "INDEX" | "OFFSET" | "INDIRECT" | "CHOOSE" | "IF" | "IFERROR" | "IFNA"
    )
}

/// BIFF8 functions whose native return class is Array (`0x61`/`0x62`).
fn func_returns_array(upper: &str) -> bool {
    matches!(
        upper,
        "TRANSPOSE" | "MMULT" | "MINVERSE" | "FREQUENCY" | "LINEST" | "LOGEST" | "TREND" | "GROWTH"
    )
}

/// BIFF8 token class (`R`/`V`/`A`) for a function call token given the caller's expected `ctx`.
fn func_token_class(upper: &str, ctx: TokenClass) -> TokenClass {
    match ctx {
        TokenClass::Ref => {
            if func_returns_ref(upper) {
                TokenClass::Ref
            } else if func_returns_array(upper) {
                TokenClass::Array
            } else {
                TokenClass::Value
            }
        }
        TokenClass::Value => TokenClass::Value,
        TokenClass::Array => TokenClass::Array,
    }
}

/// BIFF8 operand class for parameter `idx` (0-based) of function `upper` under `parent_ctx`:
/// - Array-class params (`SUMPRODUCT`, `MMULT`, `TRANSPOSE`, `CORREL`, etc.) emit `Array` (`0x65`/`0x64`/`0x7B`).
/// - Reference-class params (`SUM`, `COUNTIF` arg 0, `INDEX` arg 0, etc.) stay `Ref` (`0x25`/`0x24`).
/// - Pass-through conditional branches (`IF`, `CHOOSE`, `IFERROR`, `IFNA`) inherit `parent_ctx`.
/// - Value-class params promote to `Array` when `parent_ctx == Array` so nested expressions and
///   scalar functions (`SEARCH`, `ISNUMBER`, `LEFT`, `COUNTIF` arg 1) evaluate element-wise inside
///   `SUMPRODUCT` without Excel injecting `@` implicit intersection.
pub(crate) fn arg_class(upper: &str, idx: usize, parent_ctx: TokenClass) -> TokenClass {
    let val_or_arr = if parent_ctx == TokenClass::Array {
        TokenClass::Array
    } else {
        TokenClass::Value
    };
    match upper {
        // BIFF8 Array-class parameters
        "SUMPRODUCT" => TokenClass::Array,
        "FVSCHEDULE" if idx == 1 => TokenClass::Ref,
        "SERIESSUM" if idx == 3 => TokenClass::Ref,
        "NETWORKDAYS" | "WORKDAY" if idx == 2 => TokenClass::Ref,
        "NETWORKDAYS.INTL" | "WORKDAY.INTL" if idx == 3 => TokenClass::Ref,
        "GCD" | "LCM" | "MULTINOMIAL" | "PERCENTOF" => TokenClass::Ref,
        "SINGLE" => TokenClass::Ref, // The `@` operator needs the range itself.
        "MDETERM" | "MINVERSE" | "TRANSPOSE" => {
            if idx == 0 {
                TokenClass::Array
            } else {
                val_or_arr
            }
        }
        "MMULT" | "CORREL" | "COVAR" | "PEARSON" | "RSQ" | "SLOPE" | "INTERCEPT" | "STEYX"
        | "FTEST" | "TTEST" | "CHITEST" | "SUMX2MY2" | "SUMX2PY2" | "SUMXMY2" | "PROB" => {
            if idx == 0 || idx == 1 {
                TokenClass::Array
            } else {
                val_or_arr
            }
        }
        "FORECAST" | "FORECAST.LINEAR" => {
            if idx == 1 || idx == 2 {
                TokenClass::Array
            } else {
                val_or_arr
            }
        }
        // Conditional pass-through branches inherit parent_ctx
        "IF" => {
            if idx == 1 || idx == 2 {
                parent_ctx
            } else {
                val_or_arr
            }
        }
        "CHOOSE" => {
            if idx >= 1 {
                parent_ctx
            } else {
                val_or_arr
            }
        }
        "IFERROR" | "IFNA" => {
            if idx == 0 || idx == 1 {
                parent_ctx
            } else {
                val_or_arr
            }
        }
        // BIFF8 Reference-class parameters
        "COUNTIF" | "OFFSET" | "INDEX" | "ROW" | "COLUMN" | "ROWS" | "COLUMNS" | "AREAS"
        | "ISREF" | "ISFORMULA" | "FORMULATEXT" | "SHEET" | "SHEETS" | "PHONETIC"
        | "COUNTBLANK" | "LARGE" | "SMALL" | "PERCENTILE" | "PERCENTILE.INC"
        | "PERCENTILE.EXC" | "QUARTILE" | "QUARTILE.INC" | "QUARTILE.EXC" | "PERCENTRANK"
        | "PERCENTRANK.INC" | "PERCENTRANK.EXC" | "TRIMMEAN" | "IRR" | "MIRR" => {
            if idx == 0 {
                TokenClass::Ref
            } else {
                val_or_arr
            }
        }
        "CELL" | "VLOOKUP" | "HLOOKUP" | "MATCH" | "XMATCH" | "RANK" | "RANK.EQ"
        | "RANK.AVG" | "GETPIVOTDATA" => {
            if idx == 1 {
                TokenClass::Ref
            } else {
                val_or_arr
            }
        }
        "SUMIF" | "AVERAGEIF" | "DSUM" | "DAVERAGE" | "DCOUNT" | "DCOUNTA" | "DMAX" | "DMIN"
        | "DPRODUCT" | "DSTDEV" | "DSTDEVP" | "DVAR" | "DVARP" | "DGET" => {
            if idx == 0 || idx == 2 {
                TokenClass::Ref
            } else {
                val_or_arr
            }
        }
        "SUMIFS" | "AVERAGEIFS" | "MAXIFS" | "MINIFS" => {
            if idx == 0 || idx % 2 == 1 {
                TokenClass::Ref
            } else {
                val_or_arr
            }
        }
        "COUNTIFS" => {
            if idx % 2 == 0 {
                TokenClass::Ref
            } else {
                val_or_arr
            }
        }
        "LOOKUP" | "XLOOKUP" | "XNPV" => {
            if idx == 1 || idx == 2 {
                TokenClass::Ref
            } else {
                val_or_arr
            }
        }
        "FREQUENCY" | "LINEST" | "LOGEST" | "TREND" | "GROWTH" | "XIRR" => {
            if idx == 0 || idx == 1 {
                TokenClass::Ref
            } else {
                val_or_arr
            }
        }
        "NPV" | "SUBTOTAL" => {
            if idx >= 1 {
                TokenClass::Ref
            } else {
                val_or_arr
            }
        }
        "AGGREGATE" | "TEXTJOIN" => {
            if idx >= 2 {
                TokenClass::Ref
            } else {
                val_or_arr
            }
        }
        "SUM" | "AVERAGE" | "AVERAGEA" | "COUNT" | "COUNTA" | "MAX" | "MAXA" | "MIN" | "MINA"
        | "PRODUCT" | "MEDIAN" | "MODE" | "MODE.SNGL" | "STDEV" | "STDEVA" | "STDEVP"
        | "STDEVPA" | "STDEV.S" | "STDEV.P" | "VAR" | "VARA" | "VARP" | "VARPA" | "VAR.S"
        | "VAR.P" | "AVEDEV" | "DEVSQ" | "GEOMEAN" | "HARMEAN" | "KURT" | "SKEW" | "SUMSQ"
        | "AND" | "OR" | "XOR" | "CONCAT" => TokenClass::Ref,
        _ => val_or_arr,
    }
}

fn binop_prec(op: BinOp) -> u8 {
    match op {
        BinOp::Lt | BinOp::Le | BinOp::Eq | BinOp::Ge | BinOp::Gt | BinOp::Ne => 1,
        BinOp::Concat => 2,
        BinOp::Add | BinOp::FinalAdd | BinOp::Sub | BinOp::FinalSub => 3,
        BinOp::Mul | BinOp::Div => 4,
        BinOp::Pow => 5,
    }
}

fn lhs_needs_paren(parent: BinOp, lhs: &Node) -> bool {
    matches!(lhs, Node::Binary(l_op, ..) if binop_prec(*l_op) < binop_prec(parent))
}

fn rhs_needs_paren(parent: BinOp, rhs: &Node) -> bool {
    // Equal-precedence operators parse left-to-right. Even + and * cannot
    // regroup the right subtree without changing IEEE rounding or overflow.
    matches!(rhs, Node::Binary(op, ..) if binop_prec(*op) <= binop_prec(parent))
}

fn binop_code(op: BinOp) -> u8 {
    match op {
        BinOp::Add | BinOp::FinalAdd => 0x03,
        BinOp::Sub | BinOp::FinalSub => 0x04,
        BinOp::Mul => 0x05,
        BinOp::Div => 0x06,
        BinOp::Pow => 0x07,
        BinOp::Concat => 0x08,
        BinOp::Lt => 0x09,
        BinOp::Le => 0x0A,
        BinOp::Eq => 0x0B,
        BinOp::Ge => 0x0C,
        BinOp::Gt => 0x0D,
        BinOp::Ne => 0x0E,
    }
}

fn err_code(e: crate::formula::ErrKind) -> u8 {
    use crate::formula::ErrKind::*;
    match e {
        Null => 0,
        Div0 => 7,
        Value => 15,
        Ref => 23,
        Name => 29,
        Num => 36,
        Na => 42,
        Circular => 15,
        Spill | Calc | Field => 15,
    }
}

/// NAME 记录（0x0018）的 body
pub fn name_record(name: &str, scope: Option<usize>, rgce: &[u8], future: bool) -> Vec<u8> {
    let mut b = Vec::new();
    let is_ascii = name.bytes().all(|x| x < 0x80);
    // 未来函数名带隐藏+函数标记，Excel 自己写的是 0x000B
    b.extend_from_slice(&(if future { 0x000Bu16 } else { 0x0000 }).to_le_bytes());
    b.push(0); // chKey
    if is_ascii {
        let len = name.len().min(255);
        b.push(len as u8);
        b.extend_from_slice(&(rgce.len() as u16).to_le_bytes());
        b.extend_from_slice(&0u16.to_le_bytes()); // ixals
        b.extend_from_slice(&(scope.unwrap_or(0) as u16).to_le_bytes());
        // 四个 cch* + 1 字节标志（fHighByte = 0，8-bit ASCII）
        b.extend_from_slice(&[0, 0, 0, 0, 0]);
        b.extend_from_slice(&name.as_bytes()[..len]);
    } else {
        let units: Vec<u16> = name.encode_utf16().take(255).collect();
        b.push(units.len() as u8);
        b.extend_from_slice(&(rgce.len() as u16).to_le_bytes());
        b.extend_from_slice(&0u16.to_le_bytes()); // ixals
        b.extend_from_slice(&(scope.unwrap_or(0) as u16).to_le_bytes());
        // 四个 cch* + 1 字节标志（fHighByte = 1，UTF-16LE）
        b.extend_from_slice(&[0, 0, 0, 0, 1]);
        for u in units {
            b.extend_from_slice(&u.to_le_bytes());
        }
    }
    b.extend_from_slice(rgce);
    b
}

/// `_xlfn.xxx` 名称的定义：默认 #NAME?
pub fn future_rgce() -> Vec<u8> {
    vec![0x1C, 29]
}

// ============================================================================
// BIFF8 RPN (rgce) Formula Decoder (MS-XLS §2.5.198)
// ============================================================================

#[inline]
fn dec_u16(b: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*b.get(i)?, *b.get(i + 1)?]))
}

#[inline]
fn dec_i16(b: &[u8], i: usize) -> Option<i16> {
    Some(i16::from_le_bytes([*b.get(i)?, *b.get(i + 1)?]))
}

#[inline]
fn dec_f64(b: &[u8], i: usize) -> Option<f64> {
    let slice = b.get(i..i + 8)?;
    Some(f64::from_le_bytes(slice.try_into().ok()?))
}

fn decode_biff_chars(raw: &[u8], wide: bool) -> Option<String> {
    if wide {
        if raw.len() % 2 != 0 {
            return None;
        }
        let mut units = Vec::with_capacity(raw.len() / 2);
        for chunk in raw.chunks_exact(2) {
            units.push(u16::from_le_bytes([chunk[0], chunk[1]]));
        }
        Some(String::from_utf16_lossy(&units))
    } else {
        // MS-XLS BIFF8 compressed 8-bit strings are ISO-8859-1 (zero-extended UTF-16 code units).
        let mut s = String::with_capacity(raw.len());
        for &ch in raw {
            s.push(char::from(ch));
        }
        Some(s)
    }
}

fn read_xl_unicode_string(b: &[u8], at: usize) -> Option<(String, usize)> {
    let cch = dec_u16(b, at)? as usize;
    let flags = *b.get(at + 2)?;
    let wide = flags & 1 != 0;
    let has_ext = flags & 4 != 0;
    let has_rich = flags & 8 != 0;
    let mut pos = at + 3;
    let rich_runs = if has_rich {
        let n = dec_u16(b, pos)? as usize;
        pos += 2;
        n
    } else {
        0
    };
    let ext_len = if has_ext {
        let n = u32::from_le_bytes(b.get(pos..pos + 4)?.try_into().ok()?) as usize;
        pos += 4;
        n
    } else {
        0
    };
    let char_bytes = cch.checked_mul(if wide { 2 } else { 1 })?;
    let raw = b.get(pos..pos.checked_add(char_bytes)?)?;
    let text = decode_biff_chars(raw, wide)?;
    pos = pos
        .checked_add(char_bytes)?
        .checked_add(rich_runs.checked_mul(4)?)?
        .checked_add(ext_len)?;
    if pos > b.len() {
        return None;
    }
    Some((text, pos - at))
}

fn read_short_xl_unicode_string(b: &[u8], at: usize) -> Option<(String, usize)> {
    let cch = usize::from(*b.get(at)?);
    let flags = *b.get(at + 1)?;
    let wide = flags & 1 != 0;
    let char_bytes = cch.checked_mul(if wide { 2 } else { 1 })?;
    let raw = b.get(at + 2..at + 2 + char_bytes)?;
    let text = decode_biff_chars(raw, wide)?;
    Some((text, 2 + char_bytes))
}

/// Strictly matches passive Excel 2007+ `_xlfn.*` future-function stub `NAME` (`0x0018`) records.
/// Mirrors `office_compat::is_future_function_name` so native BIFF8 preflight and `diagnose_biff`
/// do not falsely flag `SUMIFS`/`COUNTIFS`/`IFERROR`/`XLOOKUP` stubs as user-defined names.
pub fn is_passive_future_function_name(body: &[u8]) -> bool {
    if body.len() < 15 {
        return false;
    }
    let flags = u16::from_le_bytes([body[0], body[1]]);
    if flags & 0x0004 != 0 {
        return false;
    }
    let cch = usize::from(body[3]);
    let cce = usize::from(u16::from_le_bytes([body[4], body[5]]));
    let itab = u16::from_le_bytes([body[8], body[9]]);
    if itab != 0 {
        return false;
    }
    let wide = body[14] & 1 != 0;
    let Some(name_bytes) = cch.checked_mul(if wide { 2 } else { 1 }) else {
        return false;
    };
    let Some(name_slice) = body.get(15..15 + name_bytes) else {
        return false;
    };
    let Some(rgce) = body.get(15 + name_bytes..15 + name_bytes + cce) else {
        return false;
    };
    if !(rgce.is_empty() || rgce == [0x1C, 0x1D]) {
        return false;
    }
    let Some(name) = decode_biff_chars(name_slice, wide) else {
        return false;
    };
    let upper = name.to_ascii_uppercase();
    if !upper.starts_with("_XLFN.") {
        return false;
    }
    let probe = format!("{upper}(");
    !probe.contains('|')
        && ![
            "CALL(",
            "REGISTER(",
            "REGISTER.ID(",
            "EXEC(",
            "WEBSERVICE(",
            "RTD(",
            "SQL.REQUEST(",
            "RUN(",
            "EVALUATE(",
        ]
        .iter()
        .any(|k| probe.contains(k))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodedSupBook {
    SelfBook,
    SameSheet,
    AddIn,
    External { file: String, sheets: Vec<String> },
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedExternSheet {
    pub supbook: u16,
    pub first_sheet: i16,
    pub last_sheet: i16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedName {
    pub name: String,
    pub is_builtin: bool,
    pub scope_sheet: u16,
}

#[derive(Default, Debug)]
pub struct DecodeContext {
    /// Worksheet names in `BOUNDSHEET` file order (what `EXTERNSHEET` indexes).
    pub sheets: Vec<String>,
    pub supbooks: Vec<DecodedSupBook>,
    /// External names grouped per `SUPBOOK` index (1-based within each `SUPBOOK`).
    pub extern_names: Vec<Vec<String>>,
    pub extern_sheets: Vec<DecodedExternSheet>,
    /// `NAME` records in file order (1-based).
    pub names: Vec<DecodedName>,
}

pub(crate) fn clean_virtual_path(raw: &str) -> String {
    let out = decode_virtual_path(raw);
    // Extract leaf file name for standard Excel `[file.xls]Sheet!A1` reference syntax when path exists.
    out.rsplit(['\\', '/'])
        .next()
        .filter(|leaf| !leaf.is_empty())
        .unwrap_or(&out)
        .to_string()
}

pub(crate) fn decode_virtual_path(raw: &str) -> String {
    // MS-XLS §2.5.277 VirtualPath: optional 0x01 prefix followed by encoded drive/path markers.
    let mut s = raw;
    if let Some(rest) = s.strip_prefix('\u{0001}') {
        s = rest;
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\u{0001}' => {
                match chars.next() {
                    Some('@') => out.push_str("\\\\"),
                    Some(drive) => {
                        out.push(drive);
                        out.push_str(":\\");
                    }
                    None => {}
                }
            }
            '\u{0002}' => out.push('\\'),
            '\u{0003}' => out.push('\\'),
            '\u{0004}' => out.push_str("..\\"),
            '\u{0005}' => {}
            _ => out.push(ch),
        }
    }
    out
}

/// The `VirtualPath` (MS-XLS 2.5.277) of `file` for a workbook saved in `folder`, or `None` when it
/// has no such form.
///
/// Excel and WPS write a path below the folder as it is, and any other path of the same drive from
/// the root of that drive. Both read the parent marker `0x04` as the folder itself, so a path that
/// has to go up must never use it.
pub(crate) fn encode_virtual_path(file: &std::path::Path, folder: &std::path::Path) -> Option<String> {
    let parts = |p: &std::path::Path| -> Vec<String> {
        p.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect()
    };
    let file = crate::xlinks::normalize_link_path(&folder.join(file));
    let (at, base) = (parts(&file), parts(folder));
    let below = at.len() > base.len()
        && (!base.is_empty() || file.is_relative())
        && at.iter().zip(&base).all(|(a, b)| crate::path_norm::eq_nfc_case_insensitive(a, b));
    let mut out = String::from("\u{1}");
    let text = file.to_string_lossy().replace('\\', "/");
    let rest = if below {
        at[base.len()..].join("/")
    } else if let Some(share) = text.strip_prefix("//") {
        out.push_str("\u{1}@");
        share.to_owned()
    } else if text.as_bytes().first()?.is_ascii_alphabetic() && text.get(1..3) == Some(":/") {
        if base.first().is_some_and(|b| b.eq_ignore_ascii_case(&text[..2])) {
            out.push('\u{2}');
        } else {
            out.push('\u{1}');
            out.push_str(&text[..1]);
        }
        text[3..].to_owned()
    } else {
        out.push('\u{2}');
        text.strip_prefix('/')?.to_owned()
    };
    let bad = |s: &str| s.is_empty() || s == ".." || s.contains(|c: char| c == ':' || c.is_control());
    if rest.split('/').any(bad) {
        return None;
    }
    out.push_str(&rest.replace('/', "\u{3}"));
    Some(out)
}

pub(crate) fn is_same_sheet_supbook(body: &[u8]) -> bool {
    // XLUnicodeStringNoCch may be compressed or wide. Do not classify
    // arbitrary zero-sheet external links (e.g. DDE) as internal.
    matches!(body, [0, 0, 1, 0, 0, 0] | [0, 0, 1, 0, 1, 0, 0])
}

pub fn parse_supbook(body: &[u8]) -> DecodedSupBook {
    parse_supbook_using(body,clean_virtual_path)
}

pub(crate) fn parse_supbook_with_target(body: &[u8]) -> DecodedSupBook {
    parse_supbook_using(body,decode_virtual_path)
}

fn parse_supbook_using(body: &[u8], decode:fn(&str) -> String) -> DecodedSupBook {
    if is_same_sheet_supbook(body) {
        return DecodedSupBook::SameSheet;
    }
    if body.len() == 4 {
        if body[2..4] == [0x01, 0x04] {
            return DecodedSupBook::SelfBook;
        }
        if body[2..4] == [0x01, 0x3A] {
            return DecodedSupBook::AddIn;
        }
    }
    let Some(ctab) = dec_u16(body, 0) else {
        return DecodedSupBook::Unknown;
    };
    let Some((raw_path, consumed)) = read_xl_unicode_string(body, 2) else {
        return DecodedSupBook::Unknown;
    };
    let file = decode(&raw_path);
    let mut pos = 2 + consumed;
    let mut sheets = Vec::with_capacity(usize::from(ctab).min(256));
    for _ in 0..ctab {
        let Some((sh, used)) = read_xl_unicode_string(body, pos) else {
            break;
        };
        sheets.push(sh);
        pos += used;
    }
    DecodedSupBook::External { file, sheets }
}

/// Strict subset of MS-XLS 2.4.271 suitable for a non-modal preservation notice.
/// The formula decoder is intentionally more tolerant of partial sheet lists.
pub(crate) fn is_preservable_supbook(body: &[u8]) -> bool {
    if body == [1, 0, 1, 0x3a] {
        return true; // Add-in.
    }
    let Some(sheet_count) = dec_u16(body, 0) else { return false };
    if !matches!(dec_u16(body, 2), Some(1..=255)) || !matches!(body.get(4), Some(0 | 1)) {
        return false;
    }
    let Some((path, used)) = read_xl_unicode_string(body, 2) else { return false };
    // A single space denotes an unused link. DDE/OLE use a server/item path
    // (and no sheets). Do not classify these or ambiguous control sequences.
    if path != " " {
        let file = path.strip_prefix('\u{1}').unwrap_or(&path);
        if sheet_count == 0 || file.is_empty()
            || file.contains(['\0', '\u{fffd}', '|'])
            || file.chars().any(|c| c.is_control()
                && !(path.starts_with('\u{1}') && matches!(c, '\u{1}'..='\u{8}')))
        {
            return false;
        }
    }
    let mut offset = 2 + used;
    for _ in 0..sheet_count {
        if !matches!(body.get(offset + 2), Some(0 | 1)) {
            return false;
        }
        let Some((sheet, used)) = read_xl_unicode_string(body, offset) else { return false };
        if sheet.is_empty() || sheet.contains('\u{fffd}') || sheet.chars().any(char::is_control) {
            return false;
        }
        offset += used;
    }
    offset == body.len()
}

pub fn parse_externsheet(body: &[u8], out: &mut Vec<DecodedExternSheet>) {
    let Some(count) = dec_u16(body, 0) else {
        return;
    };
    let count = usize::from(count);
    out.reserve(count);
    for k in 0..count {
        let off = 2 + k * 6;
        let (Some(supbook), Some(first_sheet), Some(last_sheet)) =
            (dec_u16(body, off), dec_i16(body, off + 2), dec_i16(body, off + 4))
        else {
            break;
        };
        out.push(DecodedExternSheet {
            supbook,
            first_sheet,
            last_sheet,
        });
    }
}

pub fn parse_externname(body: &[u8]) -> Option<String> {
    if body.len() < 8 {
        return None;
    }
    let (name, _) = read_short_xl_unicode_string(body, 6)?;
    Some(name)
}

/// EXTERNNAME uses ExtPtgRef3D/Area3D, not worksheet tokens: the two
/// sheet indices refer directly to this SUPBOOK, not to the XTI table.
/// Keep unsupported, relative, broken and multi-sheet definitions unresolved.
pub(crate) fn external_name_range(body: &[u8], sheets: &[String]) -> Option<(String, Option<usize>, String)> {
    if dec_u16(body, 0)? & !1 != 0 {
        return None;
    }
    let scope = dec_u16(body, 2)?.checked_sub(1).map(usize::from);
    if scope.is_some_and(|si| si >= sheets.len()) {
        return None;
    }
    let (name, size) = read_short_xl_unicode_string(body, 6)?;
    let tail = body.get(6 + size..)?;
    let tokens = tail.get(2..)?;
    if name.is_empty() || usize::from(dec_u16(tail, 0)?) != tokens.len() {
        return None;
    }
    let first = dec_u16(tokens, 1)?;
    if dec_u16(tokens, 3)? != first {
        return None;
    }
    let sheet = sheets.get(usize::from(first))?;
    let mut text = String::new();
    push_sheet_name(sheet, &mut text);
    text.push('!');
    let mut cell = |r, c| -> Option<()> {
        let col = dec_u16(tokens, c)?;
        if col > 255 {
            return None;
        }
        push_cell_ref(dec_u16(tokens, r)?, col, true, true, &mut text);
        Some(())
    };
    match (tokens[0], tokens.len()) {
        (0x3a | 0x5a | 0x7a, 9) => cell(5, 7)?,
        (0x3b | 0x5b | 0x7b, 13) => {
            cell(5, 9)?;
            let last_col = dec_u16(tokens, 11)?;
            if last_col > 255 { return None; }
            text.push(':');
            push_cell_ref(dec_u16(tokens, 7)?, last_col, true, true, &mut text);
        }
        _ => return None,
    }
    Some((name, scope, text))
}

pub fn parse_name_record(body: &[u8]) -> Option<DecodedName> {
    if body.len() < 15 {
        return None;
    }
    let flags = dec_u16(body, 0)?;
    let is_builtin = (flags & 0x0020) != 0;
    let cch = usize::from(body[3]);
    let scope_sheet = dec_u16(body, 8)?;
    let wide = (body[14] & 1) != 0;
    let name_bytes = cch.checked_mul(if wide { 2 } else { 1 })?;
    let raw = body.get(15..15 + name_bytes)?;
    let name = if is_builtin && cch == 1 && !raw.is_empty() {
        let code = if wide {
            u16::from_le_bytes([raw[0], *raw.get(1).unwrap_or(&0)])
        } else {
            u16::from(raw[0])
        };
        match code {
            0x00 => "Consolidate_Area".to_string(),
            0x01 => "Auto_Open".to_string(),
            0x02 => "Auto_Close".to_string(),
            0x03 => "Extract".to_string(),
            0x04 => "Database".to_string(),
            0x05 => "Criteria".to_string(),
            0x06 => "Print_Area".to_string(),
            0x07 => "Print_Titles".to_string(),
            0x08 => "Recorder".to_string(),
            0x09 => "Data_Form".to_string(),
            0x0A => "Auto_Activate".to_string(),
            0x0B => "Auto_Deactivate".to_string(),
            0x0C => "Sheet_Title".to_string(),
            0x0D => "_FilterDatabase".to_string(),
            other => format!("_xlnm_builtin_{other}"),
        }
    } else {
        decode_biff_chars(raw, wide)?
    };
    Some(DecodedName {
        name,
        is_builtin,
        scope_sheet,
    })
}

#[derive(Clone, Copy)]
struct Operand {
    start: usize,
    precedence: u8,
}

impl Operand {
    fn atom(start: usize) -> Self {
        Self { start, precedence: u8::MAX }
    }
}

/// Reusable scratch buffers for zero-churn BIFF8 RPN formula decoding.
#[derive(Default)]
pub struct DecodeScratch {
    stack: Vec<Operand>,
    args: Vec<usize>,
    buf: String,
    tmp: String,
    /// Accumulated across decoded cell formulas, including expanded shared formulas.
    pub(crate) uses_external_operand: bool,
    pub(crate) uses_addin_operand: bool,
    pub(crate) owner_sheet: Option<String>,
}

impl DecodeScratch {
    pub fn new() -> Self {
        Self {
            stack: Vec::with_capacity(32),
            args: Vec::with_capacity(16),
            buf: String::with_capacity(128),
            tmp: String::with_capacity(128),
            uses_external_operand: false,
            uses_addin_operand: false,
            owner_sheet: None,
        }
    }
}

#[inline]
fn push_col_letters(col: u32, out: &mut String) {
    let mut digits = [0u8; 4];
    let mut num = col + 1;
    let mut n = 0usize;
    while num > 0 {
        digits[n] = b'A' + ((num - 1) % 26) as u8;
        n += 1;
        num = (num - 1) / 26;
    }
    for i in (0..n).rev() {
        out.push(digits[i] as char);
    }
}

#[inline]
fn push_u32_decimal(mut v: u32, out: &mut String) {
    let mut digits = [0u8; 10];
    let mut n = 0usize;
    if v == 0 {
        out.push('0');
        return;
    }
    while v > 0 {
        digits[n] = b'0' + (v % 10) as u8;
        n += 1;
        v /= 10;
    }
    for i in (0..n).rev() {
        out.push(digits[i] as char);
    }
}

#[inline]
fn push_cell_ref(row: u16, col: u16, row_abs: bool, col_abs: bool, out: &mut String) {
    if col_abs {
        out.push('$');
    }
    push_col_letters(u32::from(col), out);
    if row_abs {
        out.push('$');
    }
    push_u32_decimal(u32::from(row) + 1, out);
}

fn sheet_needs_quotes(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return true;
    };
    if first.is_ascii_digit() || !(first.is_alphabetic() || first == '_') {
        return true;
    }
    if !chars.all(|c| c.is_alphanumeric() || c == '_' || c == '.') {
        return true;
    }
    if name.eq_ignore_ascii_case("TRUE")
        || name.eq_ignore_ascii_case("FALSE")
        || name.eq_ignore_ascii_case("R")
        || name.eq_ignore_ascii_case("C")
    {
        return true;
    }
    let bytes = name.as_bytes();
    let letters = bytes.iter().take_while(|b| b.is_ascii_alphabetic()).count();
    (1..=3).contains(&letters)
        && letters < bytes.len()
        && bytes[letters..].iter().all(|b| b.is_ascii_digit())
}

fn push_escaped_quoted(s: &str, out: &mut String) {
    for ch in s.chars() {
        if ch == '\'' {
            out.push('\'');
        }
        out.push(ch);
    }
}

fn push_sheet_name(sheet: &str, out: &mut String) {
    if sheet_needs_quotes(sheet) {
        out.push('\'');
        push_escaped_quoted(sheet, out);
        out.push('\'');
    } else {
        out.push_str(sheet);
    }
}

fn push_quoted_str_literal(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        if ch == '"' {
            out.push('"');
        }
        out.push(ch);
    }
    out.push('"');
}

fn biff_err_str(code: u8) -> Option<&'static str> {
    Some(match code {
        0x00 => "#NULL!",
        0x07 => "#DIV/0!",
        0x0F => "#VALUE!",
        0x17 => "#REF!",
        0x1D => "#NAME?",
        0x24 => "#NUM!",
        0x2A => "#N/A",
        0x2B => "#GETTING_DATA",
        _ => return None,
    })
}

fn push_f64(n: f64, out: &mut String) -> Result<()> {
    use std::fmt::Write;
    if !n.is_finite() {
        bail!("BIFF8 公式包含非有限浮点数");
    }
    let _ = write!(out, "{n}");
    Ok(())
}

impl DecodeContext {
    fn push_name(&self, entry: &DecodedName, caller: Option<&str>, out: &mut String) -> Result<()> {
        if let Some(slot) = entry.scope_sheet.checked_sub(1) {
            let Some(owner) = self.sheets.get(usize::from(slot)) else {
                bail!("BIFF8 名称作用表越界");
            };
            if caller != Some(owner.as_str()) {
                push_sheet_name(owner, out);
                out.push('!');
            }
        }
        out.push_str(&entry.name);
        Ok(())
    }

    fn push_extern_sheet_prefix(&self, ixti: u16, out: &mut String, uses_external: &mut bool) -> Result<bool> {
        let Some(xti) = self.extern_sheets.get(usize::from(ixti)) else {
            return Ok(false);
        };
        let sup = self
            .supbooks
            .get(usize::from(xti.supbook))
            .unwrap_or(&DecodedSupBook::SelfBook);
        match sup {
            DecodedSupBook::SameSheet => Ok(xti.first_sheet == -2 && xti.last_sheet == -2),
            DecodedSupBook::SelfBook => {
                if xti.first_sheet < 0 || xti.last_sheet < 0 {
                    return Ok(false);
                }
                // Earlier versions wrote reversed spans after reordering tabs. A span has no direction.
                let (first, last) = (xti.first_sheet as usize, xti.last_sheet as usize);
                let (f, l) = (first.min(last), first.max(last));
                let Some(s1) = self.sheets.get(f) else {
                    return Ok(false);
                };
                if f == l {
                    push_sheet_name(s1, out);
                } else {
                    let Some(s2) = self.sheets.get(l) else {
                        return Ok(false);
                    };
                    if sheet_needs_quotes(s1) || sheet_needs_quotes(s2) {
                        out.push('\'');
                        push_escaped_quoted(s1, out);
                        out.push(':');
                        push_escaped_quoted(s2, out);
                        out.push('\'');
                    } else {
                        out.push_str(s1);
                        out.push(':');
                        out.push_str(s2);
                    }
                }
                out.push('!');
                Ok(true)
            }
            DecodedSupBook::External { file, sheets } => {
                *uses_external = true;
                if xti.first_sheet < 0 || xti.last_sheet < 0 {
                    return Ok(false);
                }
                let (first, last) = (xti.first_sheet as usize, xti.last_sheet as usize);
                let (f, l) = (first.min(last), first.max(last));
                let Some(s1) = sheets.get(f) else {
                    return Ok(false);
                };
                out.push('\'');
                out.push('[');
                push_escaped_quoted(file, out);
                out.push(']');
                push_escaped_quoted(s1, out);
                if f != l {
                    let Some(s2) = sheets.get(l) else {
                        return Ok(false);
                    };
                    out.push(':');
                    push_escaped_quoted(s2, out);
                }
                out.push('\'');
                out.push('!');
                Ok(true)
            }
            DecodedSupBook::AddIn | DecodedSupBook::Unknown => Ok(false),
        }
    }

    /// Decode BIFF8 `rgce` (+ optional `rgcb` extra data) into a canonical `'='`-prefixed Excel formula string.
    ///
    /// - `cell`: `(row, col)` of the cell owning this formula.
    /// - `shared_origin`: `Some((base_row, base_col))` when expanding a `SHRFMLA` body.
    pub fn decode_rgce(
        &self,
        rgce: &[u8],
        rgcb: &[u8],
        cell: (u32, u32),
        shared_origin: Option<(u32, u32)>,
        scratch: &mut DecodeScratch,
    ) -> Result<String> {
        let stack = &mut scratch.stack;
        let args = &mut scratch.args;
        let buf = &mut scratch.buf;
        let tmp = &mut scratch.tmp;
        stack.clear();
        args.clear();
        buf.clear();
        buf.push('=');

        let mut i = 0usize;
        let mut rgcb_pos = 0usize;

        while i < rgce.len() {
            let ptg = rgce[i];
            i += 1;
            match ptg {
                0x01 => {
                    bail!("PtgExp 必须在 FORMULA 层展开");
                }
                0x02 => {
                    bail!("不支持 BIFF8 模拟运算表 PtgTbl");
                }
                0x03..=0x11 => {
                    let Some(rhs) = stack.pop() else {
                        bail!("BIFF8 公式二元运算栈下溢");
                    };
                    let Some(lhs) = stack.last_mut() else {
                        bail!("BIFF8 公式二元运算缺少左操作数");
                    };
                    let op = match ptg {
                        0x03 => "+",
                        0x04 => "-",
                        0x05 => "*",
                        0x06 => "/",
                        0x07 => "^",
                        0x08 => "&",
                        0x09 => "<",
                        0x0A => "<=",
                        0x0B => "=",
                        0x0C => ">=",
                        0x0D => ">",
                        0x0E => "<>",
                        0x0F => " ",
                        0x10 => ",",
                        0x11 => ":",
                        _ => unreachable!(),
                    };
                    tmp.clear();
                    let precedence = match ptg {
                        0x09..=0x0e => 1, // comparison
                        0x08 => 2,        // concatenation
                        0x03 | 0x04 => 3, // add/subtract
                        0x05 | 0x06 => 4, // multiply/divide
                        0x07 => 5,        // power
                        0x10 => 8,        // union
                        0x0f => 9,        // intersection
                        _ => 10,          // range
                    };
                    tmp.push_str(&buf[rhs.start..]);
                    buf.truncate(rhs.start);
                    if lhs.precedence < precedence {
                        buf.insert(lhs.start, '(');
                        buf.push(')');
                    }
                    buf.push_str(op);
                    if rhs.precedence <= precedence {
                        buf.push('(');
                        buf.push_str(tmp);
                        buf.push(')');
                    } else {
                        buf.push_str(tmp);
                    }
                    lhs.precedence = precedence;
                }
                0x12..=0x15 => {
                    let Some(operand) = stack.last_mut() else {
                        bail!("BIFF8 公式一元运算栈下溢");
                    };
                    let precedence = match ptg {
                        0x12 | 0x13 => 6,
                        0x14 => 7, // postfix %
                        _ => u8::MAX, // explicit PtgParen
                    };
                    if ptg == 0x15 || operand.precedence < precedence {
                        buf.insert(operand.start, '(');
                        buf.push(')');
                    }
                    match ptg {
                        0x12 => buf.insert(operand.start, '+'),
                        0x13 => buf.insert(operand.start, '-'),
                        0x14 => buf.push('%'),
                        _ => {}
                    }
                    operand.precedence = precedence;
                }
                0x16 => {
                    // PtgMissArg: empty argument placeholder
                    stack.push(Operand::atom(buf.len()));
                }
                0x17 => {
                    // PtgStr: ShortXLUnicodeString
                    let Some((s, used)) = read_short_xl_unicode_string(rgce, i) else {
                        bail!("BIFF8 PtgStr 截断");
                    };
                    i += used;
                    stack.push(Operand::atom(buf.len()));
                    push_quoted_str_literal(&s, buf);
                }
                0x18 => {
                    // PtgExtend (rare/unused in standard worksheet BIFF8)
                    if i + 5 > rgce.len() {
                        bail!("BIFF8 PtgExtend 截断");
                    }
                    bail!("不支持 BIFF8 PtgExtend(0x18)");
                }
                0x19 => {
                    // PtgAttr
                    let Some(&grbit) = rgce.get(i) else {
                        bail!("BIFF8 PtgAttr 截断");
                    };
                    let Some(w_attr) = dec_u16(rgce, i + 1) else {
                        bail!("BIFF8 PtgAttr 截断");
                    };
                    i += 3;
                    if grbit & 0x04 != 0 {
                        // bitAttrChoose: jump table of (cCases + 1) u16 offsets
                        let jump_bytes = (usize::from(w_attr) + 1) * 2;
                        if i + jump_bytes > rgce.len() {
                            bail!("BIFF8 PtgAttrChoose 截断");
                        }
                        i += jump_bytes;
                    } else if grbit & 0x10 != 0 {
                        // bitAttrSum: single-arg SUM(...)
                        let Some(arg) = stack.last_mut() else {
                            bail!("BIFF8 PtgAttrSum 栈下溢");
                        };
                        arg.precedence = u8::MAX;
                        let start = arg.start;
                        tmp.clear();
                        tmp.push_str(&buf[start..]);
                        buf.truncate(start);
                        buf.push_str("SUM(");
                        buf.push_str(tmp);
                        buf.push(')');
                    }
                    // Other flags (Semi=0x01, If=0x02, Goto=0x08, Baxcel=0x20, Space=0x40/0x41) are no-ops.
                }
                0x1C => {
                    let Some(&code) = rgce.get(i) else {
                        bail!("BIFF8 PtgErr 截断");
                    };
                    i += 1;
                    let Some(err_s) = biff_err_str(code) else {
                        bail!("BIFF8 未知错误码 0x{code:02X}");
                    };
                    stack.push(Operand::atom(buf.len()));
                    buf.push_str(err_s);
                }
                0x1D => {
                    let Some(&b) = rgce.get(i) else {
                        bail!("BIFF8 PtgBool 截断");
                    };
                    i += 1;
                    stack.push(Operand::atom(buf.len()));
                    buf.push_str(if b == 0 { "FALSE" } else { "TRUE" });
                }
                0x1E => {
                    let Some(v) = dec_u16(rgce, i) else {
                        bail!("BIFF8 PtgInt 截断");
                    };
                    i += 2;
                    stack.push(Operand::atom(buf.len()));
                    push_u32_decimal(u32::from(v), buf);
                }
                0x1F => {
                    let Some(v) = dec_f64(rgce, i) else {
                        bail!("BIFF8 PtgNum 截断");
                    };
                    i += 8;
                    stack.push(Operand::atom(buf.len()));
                    push_f64(v, buf)?;
                }
                0x20 | 0x40 | 0x60 => {
                    // PtgArray: 7 unused bytes in rgce; values stored in rgcb (PtgExtraArray)
                    if i + 7 > rgce.len() {
                        bail!("BIFF8 PtgArray 截断");
                    }
                    i += 7;
                    let Some(&cols_m1) = rgcb.get(rgcb_pos) else {
                        bail!("BIFF8 PtgExtraArray 缺失");
                    };
                    let Some(rows_m1) = dec_u16(rgcb, rgcb_pos + 1) else {
                        bail!("BIFF8 PtgExtraArray 头截断");
                    };
                    rgcb_pos += 3;
                    let cols = usize::from(cols_m1) + 1;
                    let rows = usize::from(rows_m1) + 1;
                    stack.push(Operand::atom(buf.len()));
                    buf.push('{');
                    for r in 0..rows {
                        if r > 0 {
                            buf.push(';');
                        }
                        for c in 0..cols {
                            if c > 0 {
                                buf.push(',');
                            }
                            let Some(&tag) = rgcb.get(rgcb_pos) else {
                                bail!("BIFF8 PtgExtraArray 元素截断");
                            };
                            rgcb_pos += 1;
                            match tag {
                                0x00 => {
                                    if rgcb_pos + 8 > rgcb.len() {
                                        bail!("BIFF8 SerNil 截断");
                                    }
                                    rgcb_pos += 8;
                                }
                                0x01 => {
                                    let Some(v) = dec_f64(rgcb, rgcb_pos) else {
                                        bail!("BIFF8 SerNum 截断");
                                    };
                                    rgcb_pos += 8;
                                    push_f64(v, buf)?;
                                }
                                0x02 => {
                                    let Some((s, used)) = read_xl_unicode_string(rgcb, rgcb_pos) else {
                                        bail!("BIFF8 SerStr 截断");
                                    };
                                    rgcb_pos += used;
                                    push_quoted_str_literal(&s, buf);
                                }
                                0x04 => {
                                    if rgcb_pos + 8 > rgcb.len() {
                                        bail!("BIFF8 SerBool 截断");
                                    }
                                    buf.push_str(if rgcb[rgcb_pos] == 0 { "FALSE" } else { "TRUE" });
                                    rgcb_pos += 8;
                                }
                                0x10 => {
                                    if rgcb_pos + 8 > rgcb.len() {
                                        bail!("BIFF8 SerErr 截断");
                                    }
                                    let Some(es) = biff_err_str(rgcb[rgcb_pos]) else {
                                        bail!("BIFF8 SerErr 未知错误码");
                                    };
                                    buf.push_str(es);
                                    rgcb_pos += 8;
                                }
                                other => bail!("BIFF8 未知数组元素类型 0x{other:02X}"),
                            }
                        }
                    }
                    buf.push('}');
                }
                0x21 | 0x41 | 0x61 | 0x22 | 0x42 | 0x62 => {
                    // PtgFunc / PtgFuncVar
                    let is_var = matches!(ptg, 0x22 | 0x42 | 0x62);
                    let (iftab, argc) = if is_var {
                        let Some(&cparams) = rgce.get(i) else {
                            bail!("BIFF8 PtgFuncVar 截断");
                        };
                        let Some(ft) = dec_u16(rgce, i + 1) else {
                            bail!("BIFF8 PtgFuncVar 截断");
                        };
                        i += 3;
                        (usize::from(ft & 0x7FFF), usize::from(cparams))
                    } else {
                        let Some(ft) = dec_u16(rgce, i) else {
                            bail!("BIFF8 PtgFunc 截断");
                        };
                        i += 2;
                        let ft = usize::from(ft);
                        let Some(&arity) = BIFF8_FTAB_ARGC.get(ft) else {
                            bail!("BIFF8 未知函数索引 {ft}");
                        };
                        if arity >= 128 {
                            bail!("BIFF8 固定参数函数 {ft} 参数个数未定义");
                        }
                        (ft, usize::from(arity))
                    };
                    if stack.len() < argc {
                        bail!("BIFF8 函数调用栈下溢 (iftab={iftab}, argc={argc})");
                    }
                    if iftab == 0x00FF {
                        // User-defined / Add-in / Excel 2007+ `_xlfn.*` function:
                        // first stack item is the function name pushed by PtgName / PtgNameX.
                        if argc == 0 {
                            bail!("BIFF8 自定义函数缺少函数名");
                        }
                        let base = stack.len() - argc;
                        args.clear();
                        args.extend(stack[base..].iter().map(|operand| operand.start));
                        stack.truncate(base);
                        let start = args[0];
                        let total_len = buf.len() - start;
                        tmp.clear();
                        tmp.push_str(&buf[start..]);
                        buf.truncate(start);
                        stack.push(Operand::atom(buf.len()));
                        let fn_end = if argc > 1 { args[1] - start } else { total_len };
                        buf.push_str(&tmp[..fn_end]);
                        buf.push('(');
                        for k in 1..argc {
                            if k > 1 {
                                buf.push(',');
                            }
                            let a_start = args[k] - start;
                            let a_end = if k + 1 < argc {
                                args[k + 1] - start
                            } else {
                                total_len
                            };
                            buf.push_str(&tmp[a_start..a_end]);
                        }
                        buf.push(')');
                    } else {
                        let Some(&fn_name) = BIFF8_FTAB.get(iftab) else {
                            bail!("BIFF8 未知函数索引 {iftab}");
                        };
                        if fn_name.is_empty() {
                            bail!("BIFF8 空函数索引 {iftab}");
                        }
                        if argc == 0 {
                            stack.push(Operand::atom(buf.len()));
                            buf.push_str(fn_name);
                            buf.push_str("()");
                        } else {
                            let base = stack.len() - argc;
                            args.clear();
                            args.extend(stack[base..].iter().map(|operand| operand.start));
                            stack.truncate(base);
                            let start = args[0];
                            let total_len = buf.len() - start;
                            tmp.clear();
                            tmp.push_str(&buf[start..]);
                            buf.truncate(start);
                            stack.push(Operand::atom(buf.len()));
                            buf.push_str(fn_name);
                            buf.push('(');
                            for k in 0..argc {
                                if k > 0 {
                                    buf.push(',');
                                }
                                let a_start = args[k] - start;
                                let a_end = if k + 1 < argc {
                                    args[k + 1] - start
                                } else {
                                    total_len
                                };
                                buf.push_str(&tmp[a_start..a_end]);
                            }
                            buf.push(')');
                        }
                    }
                }
                0x23 | 0x43 | 0x63 => {
                    // PtgName: nameindex(2, 1-based) + reserved(2)
                    let Some(idx) = dec_u16(rgce, i) else {
                        bail!("BIFF8 PtgName 截断");
                    };
                    if i + 4 > rgce.len() {
                        bail!("BIFF8 PtgName 截断");
                    }
                    i += 4;
                    let Some(entry) = idx.checked_sub(1).and_then(|k| self.names.get(usize::from(k))) else {
                        bail!("BIFF8 PtgName 索引 {idx} 越界");
                    };
                    stack.push(Operand::atom(buf.len()));
                    self.push_name(entry, scratch.owner_sheet.as_deref(), buf)?;
                }
                0x39 | 0x59 | 0x79 => {
                    // PtgNameX: ixti(2) + nameindex(2, 1-based) + reserved(2)
                    let (Some(ixti), Some(name_idx)) = (dec_u16(rgce, i), dec_u16(rgce, i + 2)) else {
                        bail!("BIFF8 PtgNameX 截断");
                    };
                    if i + 6 > rgce.len() {
                        bail!("BIFF8 PtgNameX 截断");
                    }
                    i += 6;
                    let Some(xti) = self.extern_sheets.get(usize::from(ixti)) else {
                        bail!("BIFF8 PtgNameX ixti {ixti} 越界");
                    };
                    let sup_idx = usize::from(xti.supbook);
                    let sup = self.supbooks.get(sup_idx);
                    stack.push(Operand::atom(buf.len()));
                    match sup {
                        Some(DecodedSupBook::SelfBook) => {
                            let Some(entry) = name_idx
                                .checked_sub(1)
                                .and_then(|k| self.names.get(usize::from(k)))
                            else {
                                bail!("BIFF8 PtgNameX 本簿名称 {name_idx} 越界");
                            };
                            self.push_name(entry, scratch.owner_sheet.as_deref(), buf)?;
                        }
                        Some(DecodedSupBook::AddIn) => {
                            let Some(name) = name_idx
                                .checked_sub(1)
                                .and_then(|k| self.extern_names.get(sup_idx)?.get(usize::from(k)))
                            else {
                                bail!("BIFF8 PtgNameX AddIn 名称 {name_idx} 越界");
                            };
                            if !scratch.uses_addin_operand && !crate::formula::supports_biff_addin_name(name) {
                                scratch.uses_addin_operand = true;
                            }
                            buf.push_str(name);
                        }
                        Some(DecodedSupBook::External { file, .. }) => {
                            scratch.uses_external_operand = true;
                            let Some(name) = name_idx
                                .checked_sub(1)
                                .and_then(|k| self.extern_names.get(sup_idx)?.get(usize::from(k)))
                            else {
                                bail!("BIFF8 PtgNameX 外部名称 {name_idx} 越界");
                            };
                            buf.push('\'');
                            buf.push('[');
                            push_escaped_quoted(file, buf);
                            buf.push(']');
                            buf.push('\'');
                            buf.push('!');
                            buf.push_str(name);
                        }
                        _ => bail!("BIFF8 PtgNameX 未知 SUPBOOK {sup_idx}"),
                    }
                }
                0x24 | 0x44 | 0x64 => {
                    // PtgRef: rw(2) + col_word(2)
                    let (Some(rw_raw), Some(col_word)) = (dec_u16(rgce, i), dec_u16(rgce, i + 2)) else {
                        bail!("BIFF8 PtgRef 截断");
                    };
                    i += 4;
                    let col_rel = (col_word & 0x4000) != 0;
                    let row_rel = (col_word & 0x8000) != 0;
                    let (row, col) = if let Some((br, bc)) = shared_origin {
                        let r = if row_rel {
                            rw_raw.wrapping_add((cell.0 as u16).wrapping_sub(br as u16))
                        } else {
                            rw_raw
                        };
                        let c = if col_rel {
                            u16::from((col_word as u8).wrapping_add((cell.1 as u8).wrapping_sub(bc as u8)))
                        } else {
                            col_word & 0x00FF
                        };
                        (r, c)
                    } else {
                        (rw_raw, col_word & 0x3FFF)
                    };
                    stack.push(Operand::atom(buf.len()));
                    push_cell_ref(row, col, !row_rel, !col_rel, buf);
                }
                0x25 | 0x45 | 0x65 => {
                    // PtgArea: rwFirst(2) + rwLast(2) + colFirst_word(2) + colLast_word(2)
                    let (Some(r1_raw), Some(r2_raw), Some(c1_w), Some(c2_w)) = (
                        dec_u16(rgce, i),
                        dec_u16(rgce, i + 2),
                        dec_u16(rgce, i + 4),
                        dec_u16(rgce, i + 6),
                    ) else {
                        bail!("BIFF8 PtgArea 截断");
                    };
                    i += 8;
                    let (c1_rel, r1_rel) = ((c1_w & 0x4000) != 0, (c1_w & 0x8000) != 0);
                    let (c2_rel, r2_rel) = ((c2_w & 0x4000) != 0, (c2_w & 0x8000) != 0);
                    let (r1, c1, r2, c2) = if let Some((br, bc)) = shared_origin {
                        let dr = (cell.0 as u16).wrapping_sub(br as u16);
                        let dc = (cell.1 as u8).wrapping_sub(bc as u8);
                        (
                            if r1_rel { r1_raw.wrapping_add(dr) } else { r1_raw },
                            if c1_rel { u16::from((c1_w as u8).wrapping_add(dc)) } else { c1_w & 0x00FF },
                            if r2_rel { r2_raw.wrapping_add(dr) } else { r2_raw },
                            if c2_rel { u16::from((c2_w as u8).wrapping_add(dc)) } else { c2_w & 0x00FF },
                        )
                    } else {
                        (r1_raw, c1_w & 0x3FFF, r2_raw, c2_w & 0x3FFF)
                    };
                    stack.push(Operand::atom(buf.len()));
                    push_cell_ref(r1, c1, !r1_rel, !c1_rel, buf);
                    buf.push(':');
                    push_cell_ref(r2, c2, !r2_rel, !c2_rel, buf);
                }
                0x2C | 0x4C | 0x6C => {
                    // PtgRefN: relative/sheetless ref (SHRFMLA, CF, DV; tolerate legacy CELLAN names on read)
                    let (Some(rw_raw), Some(col_word)) = (dec_u16(rgce, i), dec_u16(rgce, i + 2)) else {
                        bail!("BIFF8 PtgRefN 截断");
                    };
                    i += 4;
                    let col_rel = (col_word & 0x4000) != 0;
                    let row_rel = (col_word & 0x8000) != 0;
                    let row = if row_rel {
                        (cell.0 as u16).wrapping_add(rw_raw)
                    } else {
                        rw_raw
                    };
                    let col = if col_rel {
                        u16::from((cell.1 as u8).wrapping_add(col_word as u8))
                    } else {
                        col_word & 0x00FF
                    };
                    stack.push(Operand::atom(buf.len()));
                    push_cell_ref(row, col, !row_rel, !col_rel, buf);
                }
                0x2D | 0x4D | 0x6D => {
                    // PtgAreaN: relative/sheetless area (SHRFMLA, CF, DV; tolerate legacy CELLAN names on read)
                    let (Some(r1_raw), Some(r2_raw), Some(c1_w), Some(c2_w)) = (
                        dec_u16(rgce, i),
                        dec_u16(rgce, i + 2),
                        dec_u16(rgce, i + 4),
                        dec_u16(rgce, i + 6),
                    ) else {
                        bail!("BIFF8 PtgAreaN 截断");
                    };
                    i += 8;
                    let (c1_rel, r1_rel) = ((c1_w & 0x4000) != 0, (c1_w & 0x8000) != 0);
                    let (c2_rel, r2_rel) = ((c2_w & 0x4000) != 0, (c2_w & 0x8000) != 0);
                    let r1 = if r1_rel { (cell.0 as u16).wrapping_add(r1_raw) } else { r1_raw };
                    let c1 = if c1_rel { u16::from((cell.1 as u8).wrapping_add(c1_w as u8)) } else { c1_w & 0x00FF };
                    let r2 = if r2_rel { (cell.0 as u16).wrapping_add(r2_raw) } else { r2_raw };
                    let c2 = if c2_rel { u16::from((cell.1 as u8).wrapping_add(c2_w as u8)) } else { c2_w & 0x00FF };
                    stack.push(Operand::atom(buf.len()));
                    push_cell_ref(r1, c1, !r1_rel, !c1_rel, buf);
                    buf.push(':');
                    push_cell_ref(r2, c2, !r2_rel, !c2_rel, buf);
                }
                0x2A | 0x4A | 0x6A => {
                    // PtgRefErr
                    if i + 4 > rgce.len() {
                        bail!("BIFF8 PtgRefErr 截断");
                    }
                    i += 4;
                    stack.push(Operand::atom(buf.len()));
                    buf.push_str("#REF!");
                }
                0x2B | 0x4B | 0x6B => {
                    // PtgAreaErr
                    if i + 8 > rgce.len() {
                        bail!("BIFF8 PtgAreaErr 截断");
                    }
                    i += 8;
                    stack.push(Operand::atom(buf.len()));
                    buf.push_str("#REF!");
                }
                0x3A | 0x5A | 0x7A => {
                    // PtgRef3d: ixti(2) + rw(2) + col_word(2)
                    let (Some(ixti), Some(rw_raw), Some(col_word)) =
                        (dec_u16(rgce, i), dec_u16(rgce, i + 2), dec_u16(rgce, i + 4))
                    else {
                        bail!("BIFF8 PtgRef3d 截断");
                    };
                    i += 6;
                    let col_rel = (col_word & 0x4000) != 0;
                    let row_rel = (col_word & 0x8000) != 0;
                    let (row, col) = if let Some((br, bc)) = shared_origin {
                        let r = if row_rel {
                            rw_raw.wrapping_add((cell.0 as u16).wrapping_sub(br as u16))
                        } else {
                            rw_raw
                        };
                        let c = if col_rel {
                            u16::from((col_word as u8).wrapping_add((cell.1 as u8).wrapping_sub(bc as u8)))
                        } else {
                            col_word & 0x00FF
                        };
                        (r, c)
                    } else {
                        (rw_raw, col_word & 0x3FFF)
                    };
                    stack.push(Operand::atom(buf.len()));
                    if self.push_extern_sheet_prefix(ixti, buf, &mut scratch.uses_external_operand)? {
                        push_cell_ref(row, col, !row_rel, !col_rel, buf);
                    } else {
                        buf.push_str("#REF!");
                    }
                }
                0x3B | 0x5B | 0x7B => {
                    // PtgArea3d: ixti(2) + rwFirst(2) + rwLast(2) + colFirst_w(2) + colLast_w(2)
                    let (Some(ixti), Some(r1_raw), Some(r2_raw), Some(c1_w), Some(c2_w)) = (
                        dec_u16(rgce, i),
                        dec_u16(rgce, i + 2),
                        dec_u16(rgce, i + 4),
                        dec_u16(rgce, i + 6),
                        dec_u16(rgce, i + 8),
                    ) else {
                        bail!("BIFF8 PtgArea3d 截断");
                    };
                    i += 10;
                    let (c1_rel, r1_rel) = ((c1_w & 0x4000) != 0, (c1_w & 0x8000) != 0);
                    let (c2_rel, r2_rel) = ((c2_w & 0x4000) != 0, (c2_w & 0x8000) != 0);
                    let (r1, c1, r2, c2) = if let Some((br, bc)) = shared_origin {
                        let dr = (cell.0 as u16).wrapping_sub(br as u16);
                        let dc = (cell.1 as u8).wrapping_sub(bc as u8);
                        (
                            if r1_rel { r1_raw.wrapping_add(dr) } else { r1_raw },
                            if c1_rel { u16::from((c1_w as u8).wrapping_add(dc)) } else { c1_w & 0x00FF },
                            if r2_rel { r2_raw.wrapping_add(dr) } else { r2_raw },
                            if c2_rel { u16::from((c2_w as u8).wrapping_add(dc)) } else { c2_w & 0x00FF },
                        )
                    } else {
                        (r1_raw, c1_w & 0x3FFF, r2_raw, c2_w & 0x3FFF)
                    };
                    stack.push(Operand::atom(buf.len()));
                    if self.push_extern_sheet_prefix(ixti, buf, &mut scratch.uses_external_operand)? {
                        push_cell_ref(r1, c1, !r1_rel, !c1_rel, buf);
                        buf.push(':');
                        push_cell_ref(r2, c2, !r2_rel, !c2_rel, buf);
                    } else {
                        buf.push_str("#REF!");
                    }
                }
                0x3C | 0x5C | 0x7C => {
                    // PtgRefErr3d: ixti(2) + unused(4)
                    if i + 6 > rgce.len() {
                        bail!("BIFF8 PtgRefErr3d 截断");
                    }
                    let ixti = dec_u16(rgce, i).unwrap();
                    i += 6;
                    stack.push(Operand::atom(buf.len()));
                    let _ = self.push_extern_sheet_prefix(ixti, buf, &mut scratch.uses_external_operand)?;
                    buf.push_str("#REF!");
                }
                0x3D | 0x5D | 0x7D => {
                    // PtgAreaErr3d: ixti(2) + unused(8)
                    if i + 10 > rgce.len() {
                        bail!("BIFF8 PtgAreaErr3d 截断");
                    }
                    let ixti = dec_u16(rgce, i).unwrap();
                    i += 10;
                    stack.push(Operand::atom(buf.len()));
                    let _ = self.push_extern_sheet_prefix(ixti, buf, &mut scratch.uses_external_operand)?;
                    buf.push_str("#REF!");
                }
                0x26 | 0x46 | 0x66 => {
                    // PtgMemArea (MS-XLS §2.5.198.71): 6 bytes in rgce + PtgExtraMem in rgcb (cref: u16 + cref * 8 bytes).
                    if i + 6 > rgce.len() {
                        bail!("BIFF8 PtgMemArea 截断");
                    }
                    i += 6;
                    if let Some(cref) = dec_u16(rgcb, rgcb_pos) {
                        let extra = 2 + usize::from(cref) * 8;
                        if rgcb_pos + extra <= rgcb.len() {
                            rgcb_pos += extra;
                        }
                    }
                }
                0x27 | 0x47 | 0x67 | 0x28 | 0x48 | 0x68 => {
                    // PtgMemErr / PtgMemNoMem: 6 bytes; subexpression follows inline.
                    if i + 6 > rgce.len() {
                        bail!("BIFF8 PtgMemErr 截断");
                    }
                    i += 6;
                }
                0x29 | 0x49 | 0x69 | 0x2E | 0x4E | 0x6E | 0x2F | 0x4F | 0x6F => {
                    // PtgMemFunc (MS-XLS §2.5.198.74) / PtgMemAreaN / PtgMemNoMemN: 2-byte cce hint; subexpression follows inline.
                    if i + 2 > rgce.len() {
                        bail!("BIFF8 PtgMemFunc 截断");
                    }
                    i += 2;
                }
                other => {
                    bail!("不支持 BIFF8 公式记号 0x{other:02X}");
                }
            }
        }

        if stack.len() != 1 || buf.len() <= 1 {
            bail!("BIFF8 公式栈不平衡 (len={})", stack.len());
        }
        Ok(crate::normalize_formula_cow(buf).into_owned())
    }
}

/// Complete MS-XLS §2.5.198.17 `Ftab` function name table (indices 0..=484).
const BIFF8_FTAB: [&str; 485] = [
    "COUNT", "IF", "ISNA", "ISERROR", "SUM", "AVERAGE", "MIN", "MAX", "ROW", "COLUMN",
    "NA", "NPV", "STDEV", "DOLLAR", "FIXED", "SIN", "COS", "TAN", "ATAN", "PI",
    "SQRT", "EXP", "LN", "LOG10", "ABS", "INT", "SIGN", "ROUND", "LOOKUP", "INDEX",
    "REPT", "MID", "LEN", "VALUE", "TRUE", "FALSE", "AND", "OR", "NOT", "MOD",
    "DCOUNT", "DSUM", "DAVERAGE", "DMIN", "DMAX", "DSTDEV", "VAR", "DVAR", "TEXT", "LINEST",
    "TREND", "LOGEST", "GROWTH", "GOTO", "HALT", "RETURN", "PV", "FV", "NPER", "PMT",
    "RATE", "MIRR", "IRR", "RAND", "MATCH", "DATE", "TIME", "DAY", "MONTH", "YEAR",
    "WEEKDAY", "HOUR", "MINUTE", "SECOND", "NOW", "AREAS", "ROWS", "COLUMNS", "OFFSET", "ABSREF",
    "RELREF", "ARGUMENT", "SEARCH", "TRANSPOSE", "ERROR", "STEP", "TYPE", "ECHO", "SET.NAME", "CALLER",
    "DEREF", "WINDOWS", "SERIES", "DOCUMENTS", "ACTIVE.CELL", "SELECTION", "RESULT", "ATAN2", "ASIN", "ACOS",
    "CHOOSE", "HLOOKUP", "VLOOKUP", "LINKS", "INPUT", "ISREF", "GET.FORMULA", "GET.NAME", "SET.VALUE", "LOG",
    "EXEC", "CHAR", "LOWER", "UPPER", "PROPER", "LEFT", "RIGHT", "EXACT", "TRIM", "REPLACE",
    "SUBSTITUTE", "CODE", "NAMES", "DIRECTORY", "FIND", "CELL", "ISERR", "ISTEXT", "ISNUMBER", "ISBLANK",
    "T", "N", "FOPEN", "FCLOSE", "FSIZE", "FREADLN", "FREAD", "FWRITELN", "FWRITE", "FPOS",
    "DATEVALUE", "TIMEVALUE", "SLN", "SYD", "DDB", "GET.DEF", "REFTEXT", "TEXTREF", "INDIRECT", "REGISTER",
    "CALL", "ADD.BAR", "ADD.MENU", "ADD.COMMAND", "ENABLE.COMMAND", "CHECK.COMMAND", "RENAME.COMMAND", "SHOW.BAR", "DELETE.MENU", "DELETE.COMMAND",
    "GET.CHART.ITEM", "DIALOG.BOX", "CLEAN", "MDETERM", "MINVERSE", "MMULT", "FILES", "IPMT", "PPMT", "COUNTA",
    "CANCEL.KEY", "FOR", "WHILE", "BREAK", "NEXT", "INITIATE", "REQUEST", "POKE", "EXECUTE", "TERMINATE",
    "RESTART", "HELP", "GET.BAR", "PRODUCT", "FACT", "GET.CELL", "GET.WORKSPACE", "GET.WINDOW", "GET.DOCUMENT", "DPRODUCT",
    "ISNONTEXT", "GET.NOTE", "NOTE", "STDEVP", "VARP", "DSTDEVP", "DVARP", "TRUNC", "ISLOGICAL", "DCOUNTA",
    "DELETE.BAR", "UNREGISTER", "", "", "USDOLLAR", "FINDB", "SEARCHB", "REPLACEB", "LEFTB", "RIGHTB",
    "MIDB", "LENB", "ROUNDUP", "ROUNDDOWN", "ASC", "DBCS", "RANK", "", "", "ADDRESS",
    "DAYS360", "TODAY", "VDB", "ELSE", "ELSE.IF", "END.IF", "FOR.CELL", "MEDIAN", "SUMPRODUCT", "SINH",
    "COSH", "TANH", "ASINH", "ACOSH", "ATANH", "DGET", "CREATE.OBJECT", "VOLATILE", "LAST.ERROR", "CUSTOM.UNDO",
    "CUSTOM.REPEAT", "FORMULA.CONVERT", "GET.LINK.INFO", "TEXT.BOX", "INFO", "GROUP", "GET.OBJECT", "DB", "PAUSE", "",
    "", "RESUME", "FREQUENCY", "ADD.TOOLBAR", "DELETE.TOOLBAR", "User", "RESET.TOOLBAR", "EVALUATE", "GET.TOOLBAR", "GET.TOOL",
    "SPELLING.CHECK", "ERROR.TYPE", "APP.TITLE", "WINDOW.TITLE", "SAVE.TOOLBAR", "ENABLE.TOOL", "PRESS.TOOL", "REGISTER.ID", "GET.WORKBOOK", "AVEDEV",
    "BETADIST", "GAMMALN", "BETAINV", "BINOMDIST", "CHIDIST", "CHIINV", "COMBIN", "CONFIDENCE", "CRITBINOM", "EVEN",
    "EXPONDIST", "FDIST", "FINV", "FISHER", "FISHERINV", "FLOOR", "GAMMADIST", "GAMMAINV", "CEILING", "HYPGEOMDIST",
    "LOGNORMDIST", "LOGINV", "NEGBINOMDIST", "NORMDIST", "NORMSDIST", "NORMINV", "NORMSINV", "STANDARDIZE", "ODD", "PERMUT",
    "POISSON", "TDIST", "WEIBULL", "SUMXMY2", "SUMX2MY2", "SUMX2PY2", "CHITEST", "CORREL", "COVAR", "FORECAST",
    "FTEST", "INTERCEPT", "PEARSON", "RSQ", "STEYX", "SLOPE", "TTEST", "PROB", "DEVSQ", "GEOMEAN",
    "HARMEAN", "SUMSQ", "KURT", "SKEW", "ZTEST", "LARGE", "SMALL", "QUARTILE", "PERCENTILE", "PERCENTRANK",
    "MODE", "TRIMMEAN", "TINV", "", "MOVIE.COMMAND", "GET.MOVIE", "CONCATENATE", "POWER", "PIVOT.ADD.DATA", "GET.PIVOT.TABLE",
    "GET.PIVOT.FIELD", "GET.PIVOT.ITEM", "RADIANS", "DEGREES", "SUBTOTAL", "SUMIF", "COUNTIF", "COUNTBLANK", "SCENARIO.GET", "OPTIONS.LISTS.GET",
    "ISPMT", "DATEDIF", "DATESTRING", "NUMBERSTRING", "ROMAN", "OPEN.DIALOG", "SAVE.DIALOG", "VIEW.GET", "GETPIVOTDATA", "HYPERLINK",
    "PHONETIC", "AVERAGEA", "MAXA", "MINA", "STDEVPA", "VARPA", "STDEVA", "VARA", "BAHTTEXT", "THAIDAYOFWEEK",
    "THAIDIGIT", "THAIMONTHOFYEAR", "THAINUMSOUND", "THAINUMSTRING", "THAISTRINGLENGTH", "ISTHAIDIGIT", "ROUNDBAHTDOWN", "ROUNDBAHTUP", "THAIYEAR", "RTD",
    "CUBEVALUE", "CUBEMEMBER", "CUBEMEMBERPROPERTY", "CUBERANKEDMEMBER", "HEX2BIN", "HEX2DEC", "HEX2OCT", "DEC2BIN", "DEC2HEX", "DEC2OCT",
    "OCT2BIN", "OCT2HEX", "OCT2DEC", "BIN2DEC", "BIN2OCT", "BIN2HEX", "IMSUB", "IMDIV", "IMPOWER", "IMABS",
    "IMSQRT", "IMLN", "IMLOG2", "IMLOG10", "IMSIN", "IMCOS", "IMEXP", "IMARGUMENT", "IMCONJUGATE", "IMAGINARY",
    "IMREAL", "COMPLEX", "IMSUM", "IMPRODUCT", "SERIESSUM", "FACTDOUBLE", "SQRTPI", "QUOTIENT", "DELTA", "GESTEP",
    "ISEVEN", "ISODD", "MROUND", "ERF", "ERFC", "BESSELJ", "BESSELK", "BESSELY", "BESSELI", "XIRR",
    "XNPV", "PRICEMAT", "YIELDMAT", "INTRATE", "RECEIVED", "DISC", "PRICEDISC", "YIELDDISC", "TBILLEQ", "TBILLPRICE",
    "TBILLYIELD", "PRICE", "YIELD", "DOLLARDE", "DOLLARFR", "NOMINAL", "EFFECT", "CUMPRINC", "CUMIPMT", "EDATE",
    "EOMONTH", "YEARFRAC", "COUPDAYBS", "COUPDAYS", "COUPDAYSNC", "COUPNCD", "COUPNUM", "COUPPCD", "DURATION", "MDURATION",
    "ODDLPRICE", "ODDLYIELD", "ODDFPRICE", "ODDFYIELD", "RANDBETWEEN", "WEEKNUM", "AMORDEGRC", "AMORLINC", "CONVERT", "ACCRINT",
    "ACCRINTM", "WORKDAY", "NETWORKDAYS", "GCD", "MULTINOMIAL", "LCM", "FVSCHEDULE", "CUBEKPIMEMBER", "CUBESET", "CUBESETCOUNT",
    "IFERROR", "COUNTIFS", "SUMIFS", "AVERAGEIF", "AVERAGEIFS",
];

/// Fixed argument counts for `PtgFunc` (MS-XLS §2.5.198.17; >=128 indicates variadic `PtgFuncVar` only).
/// Note: `MMULT` (165) = 2 and `LENB` (211) = 1 per MS-XLS spec.
const BIFF8_FTAB_ARGC: [u8; 485] = [
    255, 3, 1, 1, 255, 255, 255, 255, 1, 1,
    0, 254, 255, 2, 3, 1, 1, 1, 1, 0,
    1, 1, 1, 1, 1, 1, 1, 2, 3, 4,
    2, 3, 1, 1, 0, 0, 255, 255, 1, 2,
    3, 3, 3, 3, 3, 3, 255, 3, 2, 4,
    4, 4, 4, 1, 1, 1, 5, 5, 5, 5,
    6, 3, 2, 0, 3, 3, 3, 1, 1, 1,
    2, 1, 1, 1, 0, 1, 1, 1, 5, 2,
    2, 3, 3, 1, 2, 0, 1, 1, 2, 0,
    1, 2, 2, 2, 0, 0, 1, 2, 1, 1,
    255, 4, 4, 2, 7, 1, 1, 2, 2, 2,
    4, 1, 1, 1, 1, 2, 2, 2, 1, 4,
    4, 1, 3, 1, 3, 2, 1, 1, 1, 1,
    1, 1, 2, 1, 1, 1, 2, 2, 2, 2,
    1, 1, 3, 4, 5, 3, 2, 2, 2, 255,
    255, 1, 4, 5, 5, 5, 5, 1, 3, 4,
    3, 1, 1, 1, 1, 2, 2, 6, 6, 255,
    2, 4, 1, 0, 0, 2, 2, 3, 2, 1,
    1, 1, 4, 255, 1, 2, 1, 2, 2, 3,
    1, 3, 4, 255, 255, 3, 3, 2, 1, 3,
    1, 1, 0, 0, 2, 3, 3, 4, 2, 2,
    3, 1, 2, 2, 1, 1, 3, 0, 0, 5,
    3, 0, 7, 0, 1, 0, 3, 255, 255, 1,
    1, 1, 1, 1, 1, 3, 11, 1, 0, 2,
    3, 5, 4, 4, 1, 0, 5, 5, 1, 0,
    0, 1, 2, 2, 1, 255, 1, 1, 2, 3,
    3, 1, 1, 1, 2, 3, 3, 3, 2, 255,
    5, 1, 5, 4, 2, 2, 2, 3, 3, 1,
    3, 3, 3, 1, 1, 2, 4, 3, 2, 4,
    3, 3, 3, 4, 1, 3, 1, 3, 1, 2,
    3, 3, 4, 2, 2, 2, 2, 2, 2, 3,
    2, 2, 2, 2, 2, 2, 4, 4, 255, 255,
    255, 255, 255, 255, 3, 2, 2, 2, 2, 3,
    255, 2, 2, 4, 4, 3, 255, 2, 9, 2,
    3, 4, 1, 1, 255, 3, 2, 1, 2, 1,
    4, 3, 1, 2, 2, 4, 5, 2, 128, 2,
    1, 255, 255, 255, 255, 255, 255, 255, 1, 1,
    1, 1, 1, 1, 1, 1, 1, 1, 1, 255,
    255, 3, 3, 4, 2, 1, 2, 2, 2, 2,
    2, 2, 1, 1, 2, 2, 2, 2, 2, 1,
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    1, 3, 255, 255, 4, 1, 1, 2, 2, 2,
    1, 1, 2, 2, 1, 2, 2, 2, 2, 3,
    3, 6, 6, 5, 5, 5, 5, 5, 3, 3,
    3, 7, 7, 2, 2, 2, 2, 6, 6, 2,
    2, 3, 4, 4, 4, 4, 4, 4, 6, 6,
    8, 8, 8, 8, 2, 2, 7, 7, 8, 8,
    5, 3, 3, 255, 255, 255, 2, 4, 5, 1,
    2, 128, 129, 3, 129,
];

/// A relative row inside a compiled formula, with the rows it may move to while the token stays
/// valid. An area whose other row is absolute must not be shifted past that row: BIFF8 needs
/// first <= last, so such a formula has to be compiled again with the two ends swapped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RelRowSlot {
    off: u16,
    row: u16,
    min: u16,
    max: u16,
}

impl RelRowSlot {
    fn free(off: u16, row: u16) -> Self {
        Self { off, row, min: 0, max: u16::MAX }
    }
}

/// `off` is the position of the first row; the last row follows it. The column words carry the
/// "row is relative" flag.
fn push_area_slots(slots: &mut Vec<RelRowSlot>, off: u16, first: (u16, u16), last: (u16, u16)) {
    let (first_rel, last_rel) = (first.1 & 0x8000 != 0, last.1 & 0x8000 != 0);
    if first_rel {
        let max = if last_rel { u16::MAX } else { last.0 };
        slots.push(RelRowSlot { max, ..RelRowSlot::free(off, first.0) });
    }
    if last_rel {
        let min = if first_rel { 0 } else { first.0 };
        slots.push(RelRowSlot { min, ..RelRowSlot::free(off + 2, last.0) });
    }
}

/// Walk a compiled BIFF8 `rgce` token stream produced by `Compiler` and collect
/// every `(byte_offset, orig_row_0based)` where a reference token carries `fRwRel (0x8000)`.
/// Returns `None` if the stream contains tokens unsupported by fast row-shifting (e.g. `PtgArray`).
pub(crate) fn extract_rel_row_slots(rgce: &[u8]) -> Option<Vec<RelRowSlot>> {
    let mut slots: Vec<RelRowSlot> = Vec::new();
    let mut p = 0usize;
    while p < rgce.len() {
        let ptg = rgce[p];
        match ptg {
            // 1-byte operators / parentheses / missing arg
            0x03..=0x16 => p += 1,
            // PtgStr: 1 + cch(1) + flags(1) + payload
            0x17 => {
                if p + 3 > rgce.len() {
                    return None;
                }
                let cch = usize::from(rgce[p + 1]);
                let wide = (rgce[p + 2] & 1) != 0;
                p += 3 + cch * if wide { 2 } else { 1 };
            }
            // PtgAttr: 4 bytes (reject tAttrChoose which has variable jump table)
            0x19 => {
                if p + 4 > rgce.len() || (rgce[p + 1] & 0x04) != 0 {
                    return None;
                }
                p += 4;
            }
            // PtgErr / PtgBool
            0x1C | 0x1D => p += 2,
            // PtgInt
            0x1E => p += 3,
            // PtgNum
            0x1F => p += 9,
            // PtgFunc
            0x21 | 0x41 | 0x61 => p += 3,
            // PtgFuncVar
            0x22 | 0x42 | 0x62 => p += 4,
            // PtgName
            0x23 | 0x43 | 0x63 => p += 5,
            // PtgRef: [op, rw:u16, colw:u16]
            0x24 | 0x44 | 0x64 => {
                if p + 5 > rgce.len() {
                    return None;
                }
                let rw = u16::from_le_bytes([rgce[p + 1], rgce[p + 2]]);
                let colw = u16::from_le_bytes([rgce[p + 3], rgce[p + 4]]);
                if (colw & 0x8000) != 0 {
                    slots.push(RelRowSlot::free(u16::try_from(p + 1).ok()?, rw));
                }
                p += 5;
            }
            // PtgArea: [op, r1:u16, r2:u16, c1:u16, c2:u16]
            0x25 | 0x45 | 0x65 => {
                if p + 9 > rgce.len() {
                    return None;
                }
                let r1 = u16::from_le_bytes([rgce[p + 1], rgce[p + 2]]);
                let r2 = u16::from_le_bytes([rgce[p + 3], rgce[p + 4]]);
                let c1 = u16::from_le_bytes([rgce[p + 5], rgce[p + 6]]);
                let c2 = u16::from_le_bytes([rgce[p + 7], rgce[p + 8]]);
                push_area_slots(&mut slots, u16::try_from(p + 1).ok()?, (r1, c1), (r2, c2));
                p += 9;
            }
            // PtgRefErr
            0x2A | 0x4A | 0x6A => p += 5,
            // PtgAreaErr
            0x2B | 0x4B | 0x6B => p += 9,
            // PtgNameX
            0x39 | 0x59 | 0x79 => p += 7,
            // PtgRef3d: [op, ixti:u16, rw:u16, colw:u16]
            0x3A | 0x5A | 0x7A => {
                if p + 7 > rgce.len() {
                    return None;
                }
                let rw = u16::from_le_bytes([rgce[p + 3], rgce[p + 4]]);
                let colw = u16::from_le_bytes([rgce[p + 5], rgce[p + 6]]);
                if (colw & 0x8000) != 0 {
                    slots.push(RelRowSlot::free(u16::try_from(p + 3).ok()?, rw));
                }
                p += 7;
            }
            // PtgArea3d: [op, ixti:u16, r1:u16, r2:u16, c1:u16, c2:u16]
            0x3B | 0x5B | 0x7B => {
                if p + 11 > rgce.len() {
                    return None;
                }
                let r1 = u16::from_le_bytes([rgce[p + 3], rgce[p + 4]]);
                let r2 = u16::from_le_bytes([rgce[p + 5], rgce[p + 6]]);
                let c1 = u16::from_le_bytes([rgce[p + 7], rgce[p + 8]]);
                let c2 = u16::from_le_bytes([rgce[p + 9], rgce[p + 10]]);
                push_area_slots(&mut slots, u16::try_from(p + 3).ok()?, (r1, c1), (r2, c2));
                p += 11;
            }
            // PtgRefErr3d / PtgAreaErr3d
            0x3C | 0x5C | 0x7C => p += 7,
            0x3D | 0x5D | 0x7D => p += 11,
            _ => return None,
        }
        if p > rgce.len() {
            return None;
        }
    }
    Some(slots)
}

/// Brings a range into the form a BIFF8 area token can hold. The writer and the check that
/// compares a reopened file with memory both use it, so they agree on every range.
pub(crate) fn normalize_area(a: &mut RefExpr, b: &mut RefExpr) {
    let max_row = (crate::sync::MAX_ROWS - 1) as i64;
    let max_col = (crate::sync::MAX_COLS - 1) as i64;
    // Whole-column reference (`A:A` -> `$A$1:$A$1048576`) clamps to BIFF8 65536 rows.
    if a.row == 0 && b.row == max_row {
        b.row = 65535;
    } else if b.row == 0 && a.row == max_row {
        a.row = 65535;
    }
    // Whole-row reference (`1:3` -> `$A1:$XFD3`) clamps to BIFF8 256 columns.
    if a.col == 0 && b.col == max_col {
        b.col = 255;
    } else if b.col == 0 && a.col == max_col {
        a.col = 255;
    }
    // MS-XLS RgceArea requires rwFirst <= rwLast and colFirst <= colLast.
    if a.row > b.row {
        std::mem::swap(&mut a.row, &mut b.row);
        std::mem::swap(&mut a.row_abs, &mut b.row_abs);
    }
    if a.col > b.col {
        std::mem::swap(&mut a.col, &mut b.col);
        std::mem::swap(&mut a.col_abs, &mut b.col_abs);
    }
}

/// Fast, bit-for-bit exact row-shift compilation from a previously compiled formula template
/// on the same worksheet. Succeeds ONLY when `cur_text` is identical to `base_text` (delta=0)
/// OR differs strictly at every relative-row BIFF8 cell reference (`[A..IV]<row>`) by the
/// exact same non-zero row offset `delta`, with zero ambiguity against literals/names/sheet refs.
pub(crate) fn try_shift_formula_rpn(
    base_text: &str,
    cur_text: &str,
    base_rgce: &[u8],
    rel_rows: &[RelRowSlot],
    out: &mut Vec<u8>,
) -> bool {
    if base_text == cur_text {
        out.clear();
        out.extend_from_slice(base_rgce);
        return true;
    }
    if rel_rows.is_empty() {
        return false;
    }

    let b = base_text.as_bytes();
    let c = cur_text.as_bytes();
    let mut i = 0usize;
    let mut j = 0usize;
    let mut in_dquote = false;
    let mut in_squote = false;
    let mut slot_idx = 0usize;
    let mut expected_delta: Option<i32> = None;

    while i < b.len() || j < c.len() {
        if i < b.len() && j < c.len() && b[i] == c[j] {
            let ch = b[i];
            if !in_squote && ch == b'"' {
                in_dquote = !in_dquote;
            } else if !in_dquote && ch == b'\'' {
                in_squote = !in_squote;
            }
            i += 1;
            j += 1;
            continue;
        }

        if in_dquote || in_squote {
            return false;
        }

        // Rewind over any already-matched prefix digits of the row integer (e.g. A10 vs A11, A2 vs A20).
        while i > 0 && j > 0 && b[i - 1].is_ascii_digit() && c[j - 1].is_ascii_digit() {
            i -= 1;
            j -= 1;
        }

        // Verify a valid BIFF8 column prefix (1..=2 ASCII letters in A..=IV, optional leading '$',
        // preceded by start-of-string or an ASCII non-identifier delimiter) in `b[..i]`.
        let mut col_start = i;
        while col_start > 0 && b[col_start - 1].is_ascii_alphabetic() {
            col_start -= 1;
        }
        let col_len = i - col_start;
        if col_len == 0 || col_len > 2 {
            return false;
        }
        if col_len == 2 {
            let c0 = b[col_start].to_ascii_uppercase();
            let c1 = b[col_start + 1].to_ascii_uppercase();
            if c0 > b'I' || (c0 == b'I' && c1 > b'V') {
                return false;
            }
        }
        let prefix_end = if col_start > 0 && b[col_start - 1] == b'$' {
            col_start - 1
        } else {
            col_start
        };
        if prefix_end > 0 {
            let prev = b[prefix_end - 1];
            if prev >= 0x80
                || prev.is_ascii_alphanumeric()
                || prev == b'_'
                || prev == b'.'
                || prev == b'$'
            {
                return false;
            }
        }

        // Parse 1..=5 digit positive row integers (no leading zeros) from both strings.
        let i0 = i;
        let mut n0: u32 = 0;
        while i < b.len() && b[i].is_ascii_digit() {
            if i == i0 && b[i] == b'0' {
                return false;
            }
            n0 = n0 * 10 + u32::from(b[i] - b'0');
            i += 1;
            if i - i0 > 5 {
                return false;
            }
        }
        let j0 = j;
        let mut n1: u32 = 0;
        while j < c.len() && c[j].is_ascii_digit() {
            if j == j0 && c[j] == b'0' {
                return false;
            }
            n1 = n1 * 10 + u32::from(c[j] - b'0');
            j += 1;
            if j - j0 > 5 {
                return false;
            }
        }
        if i == i0 || j == j0 || !(1..=65536).contains(&n0) || !(1..=65536).contains(&n1) {
            return false;
        }

        // Verify valid ASCII delimiter after the digits in both strings (rejects S1!, LOG10(, A1B, A1.5).
        let is_bad_after = |byte: u8| {
            byte >= 0x80
                || byte.is_ascii_alphanumeric()
                || byte == b'_'
                || byte == b'.'
                || byte == b'('
                || byte == b'!'
        };
        if (i < b.len() && is_bad_after(b[i])) || (j < c.len() && is_bad_after(c[j])) {
            return false;
        }

        // In [1]S1:S3!A1 the digits in S1 identify a sheet, not a
        // relative row. Let the normal compiler choose the XTI in that case.
        if (b.get(i) == Some(&b':') && crate::refs::consume_3d_qualifier(b, prefix_end).is_some())
            || (c.get(j) == Some(&b':') && crate::refs::consume_3d_qualifier(c, j0 - (i0 - prefix_end)).is_some())
            || crate::call_follows(&base_text[i..])
            || crate::call_follows(&cur_text[j..])
        {
            return false;
        }
        let delta = n1 as i32 - n0 as i32;
        if delta == 0 {
            return false;
        }
        match expected_delta {
            None => expected_delta = Some(delta),
            Some(d) if d != delta => return false,
            _ => {}
        }

        let Some(slot) = rel_rows.get(slot_idx) else {
            return false;
        };
        if slot.row != (n0 - 1) as u16 {
            return false;
        }
        slot_idx += 1;
    }

    let Some(delta) = expected_delta else {
        return false;
    };
    if slot_idx != rel_rows.len() {
        return false;
    }

    out.clear();
    out.extend_from_slice(base_rgce);
    for slot in rel_rows {
        let shifted = i32::from(slot.row) + delta;
        if !(i32::from(slot.min)..=i32::from(slot.max)).contains(&shifted) {
            return false;
        }
        let pos = usize::from(slot.off);
        out[pos..pos + 2].copy_from_slice(&(shifted as u16).to_le_bytes());
    }
    true
}

#[cfg(test)]
#[path = "../tests/support/stress.rs"]
mod stress;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formula::parse;

    struct Fix {
        sheets: Vec<String>,
        externs: Externs,
        names: NameSpace,
        books: Vec<BookSheets>,
    }

    impl Fix {
        fn new() -> Self {
            Self {
                sheets: vec!["S".into(), "T".into()],
                externs: Externs::default(),
                names: NameSpace::default(),
                books: Vec::new(),
            }
        }
        fn go(&mut self, src: &str) -> Result<Vec<u8>> {
            let node = parse(src).unwrap();
            let mut c = Compiler {
                sheets: &self.sheets,
                cur_sheet: 0,
                externs: &mut self.externs,
                names: &mut self.names,
                books: &self.books,
                extra: Vec::new(),
            };
            c.compile(&node)
        }
    }

    #[test]
    fn arithmetic_becomes_rpn() {
        let mut f = Fix::new();
        let t = f.go("1+2*3").unwrap();
        assert_eq!(t, vec![0x1E, 1, 0, 0x1E, 2, 0, 0x1E, 3, 0, 0x05, 0x03]);
    }

    #[test]
    fn refs_carry_relative_flags() {
        let mut f = Fix::new();
        let t = f.go("A1").unwrap();
        assert_eq!(t[0], 0x44);
        let col = u16::from_le_bytes([t[3], t[4]]);
        assert_eq!(col & 0x3FFF, 0);
        assert_eq!(col & 0xC000, 0xC000);
    }

    #[test]
    fn absolute_ref_clears_flags() {
        let mut f = Fix::new();
        let t = f.go("$B$2").unwrap();
        let col = u16::from_le_bytes([t[3], t[4]]);
        assert_eq!(col & 0x3FFF, 1);
        assert_eq!(col & 0xC000, 0);
    }

    #[test]
    fn function_uses_verified_index() {
        let mut f = Fix::new();
        let t = f.go("SUM(A1:A2)").unwrap();
        assert_eq!(&t[t.len() - 4..], &[0x42, 1, 4, 0], "SUM 可变参数 iftab=4");
    }

    #[test]
    fn fixed_arity_function_uses_ptgfunc() {
        let mut f = Fix::new();
        let t = f.go("ABS(-1)").unwrap();
        assert_eq!(&t[t.len() - 3..], &[0x41, 24, 0], "ABS 走 ptgFunc");
    }

    #[test]
    fn future_function_gets_xlfn_name() {
        let mut f = Fix::new();
        let t = f.go("XLOOKUP(1,A1:A2,B1:B2)").unwrap();
        assert_eq!(t[0], 0x23, "先把 _xlfn.XLOOKUP 压栈");
        assert_eq!(&t[t.len() - 4..], &[0x42, 4, 0xFF, 0x00], "3 个参数 + 名字");
        assert_eq!(f.names.future, vec!["_xlfn.XLOOKUP"]);
        assert!(f.externs.addin);
    }

    #[test]
    fn array_constant_fills_extra() {
        let mut f = Fix::new();
        let node = parse("SUM({1,2;3,4})").unwrap();
        let mut c = Compiler {
            sheets: &f.sheets,
            cur_sheet: 0,
            externs: &mut f.externs,
            names: &mut f.names,
            books: &f.books,
            extra: Vec::new(),
        };
        let t = c.compile(&node).unwrap();
        assert_eq!(&t[..8], &[0x60, 1, 1, 0, 0, 0, 0, 0], "2×2 的 ptgArray");
        assert_eq!(c.extra.len(), 3 + 4 * 9, "3 字节头 + 4 个 9 字节值");
        assert_eq!(&c.extra[..3], &[1, 1, 0]);
    }

    #[test]
    fn cross_sheet_and_cross_book() {
        let mut f = Fix::new();
        // Root Value-class cross-sheet ref emits PtgRef3dV (0x5A); Ref-class inside SUM emits 0x3A.
        let t = f.go("T!A1").unwrap();
        assert_eq!(t[0], 0x5A);
        assert_eq!(u16::from_le_bytes([t[1], t[2]]), 0);

        let t_sum = f.go("SUM(T!A1:B2)").unwrap();
        assert_eq!(t_sum[0], 0x3B);

        f.books.push(BookSheets {
            file: "book_b.xls".into(),
            sheets: vec!["Sheet1".into()],
        });
        let t = f.go("[book_b.xls]Sheet1!A1").unwrap();
        assert_eq!(t[0], 0x5A);
        assert_eq!(u16::from_le_bytes([t[1], t[2]]), 1, "第一条外部簿");
        assert_eq!(f.externs.books.len(), 1);

        let mut f2 = Fix::new();
        f2.books.push(BookSheets {
            file: "book_b.xls".into(),
            sheets: vec!["First".into(), "Second".into(), "Third".into()],
        });
        let t = f2.go("SUM([book_b.xls]First:Third!A1)").unwrap();
        assert_eq!(t[0], 0x3A);
        let ixti = u16::from_le_bytes([t[1], t[2]]) as usize;
        assert_eq!(f2.externs.entries[ixti], (1, 0, 2), "外部三维引用必须覆盖 First..Third");
        let t = f2.go("SUM([book_b.xls]First:Third!A1:B2)").unwrap();
        assert_eq!(t[0], 0x3B);
        let ixti = u16::from_le_bytes([t[1], t[2]]) as usize;
        assert_eq!(f2.externs.entries[ixti], (1, 0, 2), "外部三维区域同样覆盖 First..Third");
    }

    #[test]
    fn three_d_ref_emits_ref3d_and_span_ixti() {
        let mut f = Fix::new();
        f.sheets = vec!["First".into(), "Second".into(), "Third".into()];
        let t = f.go("SUM(First:Third!A1)").unwrap();
        // 0x3A = Ref3DPtg；不能用 0x5A（Excel 会显示 @ 并算 #REF!）。
        assert_eq!(t[0], 0x3A);
        let ixti = u16::from_le_bytes([t[1], t[2]]) as usize;
        assert_eq!(f.externs.entries[ixti], (0, 0, 2), "ixti 必须覆盖 First..Third");
        let t = f.go("SUM(First:Third!A1:B1)").unwrap();
        assert_eq!(t[0], 0x3B);
        let ixti = u16::from_le_bytes([t[1], t[2]]) as usize;
        assert_eq!(f.externs.entries[ixti], (0, 0, 2), "Area3D 同样保留首尾表");
    }

    #[test]
    fn defined_name_uses_ptgname_and_3d_refs_with_scope_lookup() {
        let mut f = Fix::new();
        f.names.push_user("Total".into(), None);
        f.names.push_user("Rate".into(), Some(0));
        f.names.push_user("Rate".into(), Some(1));

        // Value-class PtgNameV (0x43) in arithmetic/root, Ref-class PtgNameR (0x23) in SUM()
        let t = f.go("Total*2").unwrap();
        assert_eq!(t[0], 0x43);
        assert_eq!(u16::from_le_bytes([t[1], t[2]]), 1, "第 1 条 NAME 记录");

        let t_ref = f.go("SUM(Total)").unwrap();
        assert_eq!(t_ref[0], 0x23);
        assert_eq!(u16::from_le_bytes([t_ref[1], t_ref[2]]), 1);

        // Scope-aware lookup: sheet 0 gets Rate(idx=2), sheet 1 gets Rate(idx=3)
        let node = parse("SUM(Rate)").unwrap();
        let rgce_s0 = Compiler {
            sheets: &f.sheets,
            cur_sheet: 0,
            externs: &mut f.externs,
            names: &mut f.names,
            books: &f.books,
            extra: Vec::new(),
        }
        .compile(&node)
        .unwrap();
        assert_eq!(u16::from_le_bytes([rgce_s0[1], rgce_s0[2]]), 2);

        let rgce_s1 = Compiler {
            sheets: &f.sheets,
            cur_sheet: 1,
            externs: &mut f.externs,
            names: &mut f.names,
            books: &f.books,
            extra: Vec::new(),
        }
        .compile(&node)
        .unwrap();
        assert_eq!(u16::from_le_bytes([rgce_s1[1], rgce_s1[2]]), 3);

        // compile_name MUST emit 3D PtgArea3dR (0x3B) / PtgRef3dR (0x3A) bound to cur_sheet!
        let area_node = parse("$B$2:$B$3").unwrap();
        let name_rgce = Compiler {
            sheets: &f.sheets,
            cur_sheet: 1,
            externs: &mut f.externs,
            names: &mut f.names,
            books: &f.books,
            extra: Vec::new(),
        }
        .compile_name(&area_node)
        .unwrap();
        assert_eq!(name_rgce[0], 0x3B, "NAME record must emit PtgArea3dR (0x3B), never 2D 0x25");
        let ixti = u16::from_le_bytes([name_rgce[1], name_rgce[2]]) as usize;
        assert_eq!(f.externs.entries[ixti], (0, 1, 1), "ixti must point to owning sheet 1");

        let cell_node = parse("$B$2").unwrap();
        let cell_rgce = Compiler {
            sheets: &f.sheets,
            cur_sheet: 1,
            externs: &mut f.externs,
            names: &mut f.names,
            books: &f.books,
            extra: Vec::new(),
        }
        .compile_name(&cell_node)
        .unwrap();
        assert_eq!(cell_rgce[0], 0x3A, "NAME record must emit PtgRef3dR (0x3A), never 2D 0x24");
    }

    #[test]
    fn workbook_scoped_name_uses_same_sheet_xti_for_3d_references() {
        let mut f = Fix::new();
        f.sheets = vec!["First".into(), "Second".into()];
        f.names.push_user("Rate".into(), Some(0)); // idx 1 (sheet 0 local)
        f.names.push_user("Rate".into(), None); // idx 2 (workbook global)
        f.names.push_user("LocalOnly".into(), Some(0)); // idx 3 (sheet 0 only)

        let compile_wb = |f: &mut Fix, src: &str| -> Result<Vec<u8>> {
            let node = parse(src).unwrap();
            let mut c = Compiler {
                sheets: &f.sheets,
                cur_sheet: 0,
                externs: &mut f.externs,
                names: &mut f.names,
                books: &f.books,
                extra: Vec::new(),
            };
            c.compile_workbook_name(&node)
        };

        let decode = |rgce: &[u8]| -> String {
            let ctx = DecodeContext {
                sheets: vec!["First".into(), "Second".into()],
                supbooks: vec![DecodedSupBook::SelfBook, DecodedSupBook::SameSheet],
                extern_names: vec![Vec::new()],
                extern_sheets: vec![
                    DecodedExternSheet { supbook: 1, first_sheet: -2, last_sheet: -2 },
                    DecodedExternSheet { supbook: 0, first_sheet: 1, last_sheet: 1 },
                ],
                names: vec![
                    DecodedName { name: "Rate".into(), is_builtin: false, scope_sheet: 1 },
                    DecodedName { name: "Rate".into(), is_builtin: false, scope_sheet: 0 },
                    DecodedName { name: "LocalOnly".into(), is_builtin: false, scope_sheet: 1 },
                ],
            };
            let mut scratch = DecodeScratch::new();
            ctx.decode_rgce(rgce, &[], (0, 0), None, &mut scratch).unwrap()
        };

        // 1. Ref class (0x3A / 0x3B): absolute, relative, mixed cell & area
        let abs_ref = compile_wb(&mut f, "$A$1").unwrap();
        assert_eq!(abs_ref, vec![0x3A, 0, 0, 0x00, 0x00, 0x00, 0x00]);
        assert_eq!(decode(&abs_ref), "=$A$1");

        let rel_ref = compile_wb(&mut f, "B3").unwrap();
        assert_eq!(rel_ref, vec![0x3A, 0, 0, 0x02, 0x00, 0x01, 0x00]);
        assert_eq!(decode(&rel_ref), "=$B$3");

        let mixed_ref = compile_wb(&mut f, "$A2").unwrap();
        assert_eq!(mixed_ref, vec![0x3A, 0, 0, 0x01, 0x00, 0x00, 0x00]);
        assert_eq!(decode(&mixed_ref), "=$A$2");

        let abs_area = compile_wb(&mut f, "$A$1:$B$2").unwrap();
        assert_eq!(abs_area[0], 0x3B);
        assert_eq!(decode(&abs_area), "=$A$1:$B$2");

        let rel_area = compile_wb(&mut f, "A1:B2").unwrap();
        assert_eq!(rel_area[0], 0x3B);
        assert_eq!(decode(&rel_area), "=$A$1:$B$2");

        let sum_area = compile_wb(&mut f, "SUM($A$1:$A$2)").unwrap();
        assert_eq!(sum_area[0], 0x3B, "SUM arg0 must emit PtgArea3dR (0x3B)");
        assert_eq!(decode(&sum_area), "=SUM($A$1:$A$2)");

        // 2. Value class (0x5A / 0x5B)
        let val_ref = compile_wb(&mut f, "$A$1*2").unwrap();
        assert_eq!(val_ref[0], 0x5A, "arithmetic operand must emit PtgRef3dV (0x5A)");
        assert_eq!(decode(&val_ref), "=$A$1*2");

        let val_area = compile_wb(&mut f, "($A$1:$A$2)*2").unwrap();
        assert_eq!(val_area[0], 0x5B, "arithmetic area operand must emit PtgArea3dV (0x5B)");
        assert_eq!(decode(&val_area), "=$A$1:$A$2*2");

        // 3. Array class (0x7A / 0x7B)
        let arr_area = compile_wb(&mut f, "SUMPRODUCT($A$1:$A$2,$B$1:$B$2)").unwrap();
        assert_eq!(arr_area[0], 0x7B, "SUMPRODUCT area arg must emit PtgArea3dA (0x7B)");
        assert_eq!(arr_area[11], 0x7B);
        assert_eq!(decode(&arr_area), "=SUMPRODUCT($A$1:$A$2,$B$1:$B$2)");

        let arr_ref = compile_wb(&mut f, "SUMPRODUCT($A$1*2)").unwrap();
        assert_eq!(arr_ref[0], 0x7A, "SUMPRODUCT scalar ref arg must emit PtgRef3dA (0x7A)");
        assert_eq!(decode(&arr_ref), "=SUMPRODUCT($A$1*2)");

        assert_eq!(f.externs.entries, [(Externs::SAME_SHEET_SUPBOOK, 0xfffe, 0xfffe)]);
        assert_eq!(f.externs.resolved_supbook(Externs::SAME_SHEET_SUPBOOK), 1);
        // External workbooks and add-ins registered later must keep distinct indices.
        let addin = f.externs.addin_index();
        assert_eq!(f.externs.book("Other.xls", vec!["Data".into()]), 1);
        assert_eq!(f.externs.resolved_supbook(addin), 2);
        assert_eq!(f.externs.resolved_supbook(Externs::SAME_SHEET_SUPBOOK), 3);

        // 4. Workbook-scoped NAME referencing another name picks workbook-scoped Rate (idx=2),
        //    never Sheet 0's local Rate (idx=1), and refuses sheet-local-only names.
        let use_rate = compile_wb(&mut f, "Rate*2").unwrap();
        assert_eq!(use_rate[0], 0x43);
        assert_eq!(u16::from_le_bytes([use_rate[1], use_rate[2]]), 2);
        assert!(compile_wb(&mut f, "LocalOnly*2").is_err());

        // 5. Explicitly sheet-qualified refs inside workbook-scoped NAME still emit 3D tokens.
        let qual_ref = compile_wb(&mut f, "Second!$A$1").unwrap();
        assert_eq!(qual_ref[0], 0x3A);
        let ixti = u16::from_le_bytes([qual_ref[1], qual_ref[2]]) as usize;
        assert_eq!(f.externs.entries[ixti], (0, 1, 1));

        assert_eq!(compile_wb(&mut f, "Second!A1").unwrap(), qual_ref);
        let qual_area = compile_wb(&mut f, "Second!$A$1:$B$2").unwrap();
        assert_eq!(compile_wb(&mut f, "Second!A1:B2").unwrap(), qual_area);
        assert_eq!(qual_area[0], 0x3B);

        // 6. Out-of-bounds sheet scope fails cleanly instead of silently clamping.
        let node = parse("$A$1").unwrap();
        let oob = Compiler {
            sheets: &f.sheets,
            cur_sheet: 0,
            externs: &mut f.externs,
            names: &mut f.names,
            books: &f.books,
            extra: Vec::new(),
        }
        .compile_name_scoped(&node, Some(5));
        assert!(oob.is_err());
    }

    #[test]
    fn name_record_layout() {
        let b = name_record("Total", None, &[0x1E, 1, 0], false);
        assert_eq!(u16::from_le_bytes([b[0], b[1]]), 0);
        assert_eq!(b[3], 5, "名字长度");
        assert_eq!(u16::from_le_bytes([b[4], b[5]]), 3, "cce");
        assert_eq!(&b[15..20], b"Total");
        assert_eq!(&b[20..], &[0x1E, 1, 0]);
    }

    #[test]
    fn func_spec_table_is_strictly_sorted() {
        for pair in FUNC_SPEC_TABLE.windows(2) {
            assert!(
                pair[0].0 < pair[1].0,
                "FUNC_SPEC_TABLE out of order: {:?} >= {:?}",
                pair[0].0,
                pair[1].0
            );
        }
    }

    #[test]
    fn func_spec_table_matches_biff8_ftab() {
        for &(name, iftab, fixed) in FUNC_SPEC_TABLE {
            assert_eq!(
                BIFF8_FTAB[usize::from(iftab)],
                name,
                "BIFF8_FTAB mismatch at iftab={iftab}"
            );
            if fixed != 0 {
                assert_eq!(
                    BIFF8_FTAB_ARGC[usize::from(iftab)],
                    fixed,
                    "BIFF8_FTAB_ARGC mismatch for {name} (iftab={iftab})"
                );
            }
        }
        assert_eq!(BIFF8_FTAB[165], "MMULT");
        assert_eq!(BIFF8_FTAB_ARGC[165], 2);
        assert_eq!(BIFF8_FTAB[211], "LENB");
        assert_eq!(BIFF8_FTAB_ARGC[211], 1);
    }

    #[test]
    fn randomized_row_shifts_match_recompilation() {
        let mut fix = Fix::new();
        let mut shifted = Vec::new();
        for seed in 0..stress::count("CELLAN_STRESS_SEEDS", 8) {
            let mut rng = stress::Rng::new(seed);
            for step in 0..stress::count("CELLAN_STRESS_STEPS", 28) {
                let first = 2 + rng.below(65_000);
                let amount = 1 + rng.below(127);
                let next = if step % 2 == 0 || first <= amount { first + amount } else { first - amount };
                let col = crate::model::col_label(rng.below(256) as u32);
                let formula = |r| format!("=SUM(T!${col}{r}:${col}{},${col}$1)", r + 1);
                let base = formula(first);
                let moved = formula(next);
                let compiled = fix.go(&base[1..]).unwrap();
                let slots = extract_rel_row_slots(&compiled).unwrap();
                assert!(try_shift_formula_rpn(&base, &moved, &compiled, &slots, &mut shifted), "seed {seed} step {step}");
                assert_eq!(shifted, fix.go(&moved[1..]).unwrap(), "seed {seed} step {step}");
            }
        }
    }

    /// Filling `=SUM(A$5:A1)` down moves the relative end past the fixed one. The shifted token
    /// would then hold a reversed area, which Excel treats as damage.
    #[test]
    fn row_shift_never_moves_an_area_end_past_its_fixed_end() {
        let mut f = Fix::new();
        f.sheets = vec!["Sheet1".into(), "S1".into()];
        let mut out = Vec::new();
        for (base, cur, fast) in [
            ("=SUM(A$5:A1)", "=SUM(A$5:A6)", false),
            ("=SUM(A1:A$5)", "=SUM(A6:A$5)", false),
            ("=SUM(A$5:A9)", "=SUM(A$5:A4)", false),
            ("=SUM(S1!A$5:A1)", "=SUM(S1!A$5:A6)", false),
            ("=SUM(A$1:A5)", "=SUM(A$1:A6)", true),
            ("=SUM(S1!A$1:A5)", "=SUM(S1!A$1:A900)", true),
        ] {
            let compiled = f.go(&base[1..]).unwrap();
            let slots = extract_rel_row_slots(&compiled).unwrap();
            assert_eq!(try_shift_formula_rpn(base, cur, &compiled, &slots, &mut out), fast, "{base} -> {cur}");
            if fast {
                assert_eq!(out, f.go(&cur[1..]).unwrap(), "{base} -> {cur}");
            }
        }
        // Both ends on the fixed row name one cell, whichever is written first.
        let compiled = f.go("SUM(A$5:A1)").unwrap();
        let slots = extract_rel_row_slots(&compiled).unwrap();
        assert!(try_shift_formula_rpn("=SUM(A$5:A1)", "=SUM(A$5:A5)", &compiled, &slots, &mut out));
        assert_eq!(out, f.go("SUM(A5:A$5)").unwrap());
    }

    #[test]
    fn row_shift_rpn_matches_full_compile_bit_for_bit_and_rejects_hazards() {
        let mut f = Fix::new();
        f.sheets = vec!["Sheet1".into(), "S1".into(), "S2".into(), "-2026.05".into()];

        // Positive cases: must hit fast shift and match full parse+compile byte-for-byte.
        let positive = [
            ("=E2*F2", "=E3*F3"),
            ("=E2*F2", "=E20*F20"),
            ("=E2*F2", "=E35000*F35000"),
            ("=SUM(B2:H2)", "=SUM(B10:H10)"),
            ("=SUM(B2:H2)", "=SUM(B200:H200)"),
            ("=IF(A2>0,$B$1*C2,\"A2\")", "=IF(A19>0,$B$1*C19,\"A2\")"),
            ("=VLOOKUP($A2,'-2026.05'!$A$2:$D$500,3,FALSE)", "=VLOOKUP($A42,'-2026.05'!$A$2:$D$500,3,FALSE)"),
            ("=SUMIFS(S1!$C$2:$C$100,S1!$A$2:$A$100,A2)", "=SUMIFS(S1!$C$2:$C$100,S1!$A$2:$A$100,A99)"),
            ("=A2+B$2", "=A15+B$2"),
            ("=SUM($A$1:$A$10)", "=SUM($A$1:$A$10)"),
            ("=SUM(B10:H10)", "=SUM(B2:H2)"),
        ];
        let mut out = Vec::new();
        for (base, cur) in positive {
            let base_rgce = f.go(base.trim_start_matches('=')).unwrap();
            let slots = extract_rel_row_slots(&base_rgce).unwrap();
            assert!(
                try_shift_formula_rpn(base, cur, &base_rgce, &slots, &mut out),
                "expected fast shift hit for {base} -> {cur}"
            );
            let full_rgce = f.go(cur.trim_start_matches('=')).unwrap();
            assert_eq!(out, full_rgce, "bit-for-bit mismatch for {base} -> {cur}");
        }

        // Negative / hazardous cases: must reject and fall back to full parse+compile.
        let negative = [
            ("=1E2+A2", "=1E3+A3"),
            ("=S1!A2", "=S2!A3"),
            ("=A2+B2", "=A3+B2"),
            ("=A2+B2", "=A3+B4"),
            ("=A2+B2", "=A3+C3"),
            ("=A2+B$2", "=A2+B$3"),
            ("=A2+\"A2\"", "=A3+\"A3\""),
            ("=A2+10", "=A3+11"),
            ("=SUM(A2:A10)", "=SUM(A3:A10)"),
            ("=A65535", "=A65537"),
        ];
        for (base, cur) in negative {
            let base_rgce = f.go(base.trim_start_matches('=')).unwrap();
            let slots = extract_rel_row_slots(&base_rgce).unwrap();
            assert!(
                !try_shift_formula_rpn(base, cur, &base_rgce, &slots, &mut out),
                "hazardous pair MUST be rejected: {base} -> {cur}"
            );
        }
    }

    #[test]
    fn h15_decode_ptg_mem_area_and_ptg_mem_func_use_spec_token_lengths_and_rgcb() {
        let ctx = DecodeContext {
            sheets: vec!["Sheet1".into()],
            ..Default::default()
        };
        let mut scratch = DecodeScratch::new();

        // PtgExtraArray for `{10, 20}` (1x2 numeric array): cols_m1=1, rows_m1=0, two 0x01 f64 items
        let mut extra_array = vec![1u8, 0, 0];
        for n in [10.0f64, 20.0] {
            extra_array.push(0x01);
            extra_array.extend_from_slice(&n.to_le_bytes());
        }

        // 1) PtgMemArea (0x26 / 0x46 / 0x66): 6-byte rgce payload + PtgExtraMem in rgcb
        //    (cref = 2 -> 2 + 2*8 = 18 bytes), followed by PtgArray whose PtgExtraArray follows PtgExtraMem.
        let mut rgcb_mem_area = Vec::new();
        rgcb_mem_area.extend_from_slice(&2u16.to_le_bytes()); // cref = 2
        rgcb_mem_area.extend_from_slice(&[0u8; 16]); // two 8-byte Ref8U entries
        rgcb_mem_area.extend_from_slice(&extra_array);

        for op in [0x26u8, 0x46, 0x66] {
            let mut rgce = Vec::new();
            rgce.push(op); // PtgMemArea
            rgce.extend_from_slice(&[0u8; 4]); // unused (4)
            rgce.extend_from_slice(&5u16.to_le_bytes()); // cce = 5 (PtgRef A1)
            rgce.extend_from_slice(&[0x24, 0, 0, 0, 0xC0]); // PtgRef A1 (relative)
            rgce.push(0x40); // PtgArray (V)
            rgce.extend_from_slice(&[0u8; 7]);
            rgce.extend_from_slice(&[0x42, 2, 4, 0]); // PtgFuncVar(argc=2, SUM=4)
            let got = ctx
                .decode_rgce(&rgce, &rgcb_mem_area, (0, 0), None, &mut scratch)
                .unwrap_or_else(|e| panic!("PtgMemArea 0x{op:02X} decode failed: {e:#}"));
            assert_eq!(got, "=SUM(A1,{10,20})");
        }

        // 2) PtgMemFunc (0x29 / 0x49 / 0x69): 2-byte rgce payload and ZERO rgcb consumed,
        //    even when rgcb starts with bytes that would look like a valid PtgExtraMem cref=1.
        for op in [0x29u8, 0x49, 0x69] {
            let mut rgce = Vec::new();
            rgce.push(op); // PtgMemFunc
            rgce.extend_from_slice(&5u16.to_le_bytes()); // cce = 5 (PtgRef A1)
            rgce.extend_from_slice(&[0x24, 0, 0, 0, 0xC0]); // PtgRef A1
            rgce.push(0x40); // PtgArray (V)
            rgce.extend_from_slice(&[0u8; 7]);
            rgce.extend_from_slice(&[0x42, 2, 4, 0]); // PtgFuncVar(argc=2, SUM=4)
            let got = ctx
                .decode_rgce(&rgce, &extra_array, (0, 0), None, &mut scratch)
                .unwrap_or_else(|e| panic!("PtgMemFunc 0x{op:02X} decode failed: {e:#}"));
            assert_eq!(got, "=SUM(A1,{10,20})");
        }
    }

    #[test]
    fn h19_decode_reads_reversed_externsheet_3d_span_in_tab_order() {
        let ctx = DecodeContext {
            sheets: vec!["S1".into(), "S2".into(), "S3".into()],
            supbooks: vec![
                DecodedSupBook::SelfBook,
                DecodedSupBook::External {
                    file: "ext.xls".into(),
                    sheets: vec!["E1".into(), "E2".into(), "E3".into()],
                },
            ],
            extern_sheets: vec![
                DecodedExternSheet { supbook: 0, first_sheet: 2, last_sheet: 0 },
                DecodedExternSheet { supbook: 1, first_sheet: 2, last_sheet: 0 },
            ],
            ..Default::default()
        };
        let mut scratch = DecodeScratch::new();
        // PtgRef3d(ixti=0, A1)
        let rgce_self = [0x3Au8, 0, 0, 0, 0, 0, 0];
        let own = ctx.decode_rgce(&rgce_self, &[], (0, 0), None, &mut scratch).unwrap();
        assert!(format!("{own:?}").contains("'S1:S3'!"), "{own:?}");

        // PtgRef3d(ixti=1, A1)
        let rgce_ext = [0x3Au8, 1, 0, 0, 0, 0, 0];
        let linked = ctx.decode_rgce(&rgce_ext, &[], (0, 0), None, &mut scratch).unwrap();
        assert!(format!("{linked:?}").contains("E1:E3"), "{linked:?}");
    }

    #[test]
    fn h12_external_book_and_sheet_validation_rejects_invalid_refs() {
        let mut f = Fix::new();
        f.books.push(BookSheets {
            file: "ext.xls".into(),
            sheets: vec!["Summary".into(), "Detail".into()],
        });

        // [0] must not alias [1]; out-of-range [99] must not fabricate a ctab=0 SUPBOOK;
        // missing external sheet must not silently alias sheet 0 ("Summary").
        for bad in [
            "[0]Summary!A1",
            "SUM([0]Summary:Detail!A1)",
            "[99]Summary!A1",
            "SUM([99]Summary:Detail!A1)",
            "[1]Missing!A1",
            "[ext.xls]Missing!A1",
            "SUM([1]Summary:Missing!A1)",
        ] {
            assert!(
                f.go(bad).is_err(),
                "invalid external reference `{bad}` must return Err"
            );
        }
        // Programmatic external cell ref with sheet == None must also be rejected.
        let sheetless_ext = Node::Ref(RefExpr {
            book: Some("1".into()),
            sheet: None,
            sheet2: None,
            row: 0,
            col: 0,
            row_abs: true,
            col_abs: true,
        });
        let mut c = Compiler {
            sheets: &f.sheets,
            cur_sheet: 0,
            externs: &mut f.externs,
            names: &mut f.names,
            books: &f.books,
            extra: Vec::new(),
        };
        assert!(
            c.compile(&sheetless_ext).is_err(),
            "external cell reference without sheet name must return Err"
        );
        assert!(
            f.externs.books.is_empty() && f.externs.entries.is_empty(),
            "rejected references must not register any SUPBOOK or XTI entries"
        );

        // Valid 1-based book and sheet references still compile accurately.
        let t_single = f.go("[1]Detail!A1").unwrap();
        assert_eq!(t_single[0], 0x5A);
        let ixti_single = u16::from_le_bytes([t_single[1], t_single[2]]) as usize;
        assert_eq!(f.externs.entries[ixti_single], (1, 1, 1));

        let t_span = f.go("SUM([1]Summary:Detail!A1)").unwrap();
        assert_eq!(t_span[0], 0x3A);
        let ixti_span = u16::from_le_bytes([t_span[1], t_span[2]]) as usize;
        assert_eq!(f.externs.entries[ixti_span], (1, 0, 1));

        // Workbook-scoped internal names continue using same-sheet 0xFFFE XTI.
        let node = parse("A1").unwrap();
        let mut c2 = Compiler {
            sheets: &f.sheets,
            cur_sheet: 0,
            externs: &mut f.externs,
            names: &mut f.names,
            books: &f.books,
            extra: Vec::new(),
        };
        let wb_name = c2.compile_workbook_name(&node).unwrap();
        assert_eq!(wb_name[0], 0x3A);
        let ixti_wb = u16::from_le_bytes([wb_name[1], wb_name[2]]) as usize;
        assert_eq!(f.externs.entries[ixti_wb].1, 0xFFFE);
        assert_eq!(f.externs.entries[ixti_wb].2, 0xFFFE);
    }

    #[test]
    fn m10_emit_area_normalizes_reversed_ranges_and_preserves_abs_flags() {
        let mut f = Fix::new();
        let cases = [
            ("SUM(A10:A2)", "=SUM(A2:A10)", false, 1u16, 9u16, 0xC000u16, 0xC000u16),
            ("SUM(B5:A1)", "=SUM(A1:B5)", false, 0, 4, 0xC000, 0xC001),
            ("SUM($B10:A$2)", "=SUM(A$2:$B10)", false, 1, 9, 0x4000, 0x8001),
            ("SUM(B$5:$A1)", "=SUM($A1:B$5)", false, 0, 4, 0x8000, 0x4001),
            ("SUM(T!$C10:A$2)", "=SUM(T!A$2:$C10)", true, 1, 9, 0x4000, 0x8002),
        ];

        for (src, want_decoded, is_3d, want_r1, want_r2, want_c1, want_c2) in cases {
            let rgce = f.go(src).unwrap_or_else(|e| panic!("compile `{src}` failed: {e:#}"));
            let off = if is_3d {
                assert_eq!(rgce[0], 0x3B, "{src} must emit PtgArea3dR");
                3usize
            } else {
                assert_eq!(rgce[0], 0x25, "{src} must emit PtgAreaR");
                1usize
            };
            let r1 = u16::from_le_bytes([rgce[off], rgce[off + 1]]);
            let r2 = u16::from_le_bytes([rgce[off + 2], rgce[off + 3]]);
            let c1 = u16::from_le_bytes([rgce[off + 4], rgce[off + 5]]);
            let c2 = u16::from_le_bytes([rgce[off + 6], rgce[off + 7]]);
            assert!(r1 <= r2 && (c1 & 0x3FFF) <= (c2 & 0x3FFF), "{src}: unsorted area");
            assert_eq!((r1, r2, c1, c2), (want_r1, want_r2, want_c1, want_c2), "{src}");

            let ctx = DecodeContext {
                sheets: f.sheets.clone(),
                supbooks: vec![DecodedSupBook::SelfBook],
                extern_sheets: f
                    .externs
                    .entries
                    .iter()
                    .map(|&(sup, first, last)| DecodedExternSheet {
                        supbook: f.externs.resolved_supbook(sup),
                        first_sheet: first as i16,
                        last_sheet: last as i16,
                    })
                    .collect(),
                ..Default::default()
            };
            let mut scratch = DecodeScratch::new();
            let decoded = ctx.decode_rgce(&rgce, &[], (0, 0), None, &mut scratch).unwrap();
            assert_eq!(decoded, want_decoded, "roundtrip for `{src}`");
        }
    }
}

#[cfg(test)]
#[test]
fn three_d_sheet_tail_is_never_a_row_delta_for_an_external_sum() {
    let mut out = Vec::new();
    // PtgRef3d(ixti 2, A1 relative), PtgAttrSum. Only the row bytes may be translated.
    let from = [0x3a, 2, 0, 0, 0, 0, 0xc0, 0x19, 0x10, 0, 0];
    if let Some(slots) = extract_rel_row_slots(&from) {
        assert!(!try_shift_formula_rpn(
            "=SUM([1]S1:S3!A1)",
            "=SUM([1]S2:S3!A1)",
            &from,
            &slots,
            &mut out
        ));
        // 允许三维输入回退。命中快路时只允许移动真正的地址。
        if try_shift_formula_rpn(
            "=SUM([1]S1:S3!A1)",
            "=SUM([1]S1:S3!A2)",
            &from,
            &slots,
            &mut out,
        ) {
            let mut expected = from;
            expected[3] = 1;
            assert_eq!(out, expected);
        }
    }
    let local = [0x44, 0, 0, 0, 0xc0];
    let rows = extract_rel_row_slots(&local).unwrap();
    assert!(try_shift_formula_rpn("=A1", "=A2", &local, &rows, &mut out));
    assert_eq!(out, [0x44, 1, 0, 0, 0xc0]);
}
