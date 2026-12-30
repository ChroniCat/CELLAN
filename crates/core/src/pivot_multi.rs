//! 数据透视表多字段规格与共享类型（供 [`crate::pivot_engine`]、[`crate::pivot_parts2`]、[`crate::pivot_parse`] 复用）。

use crate::model::Value;
use crate::pivot::{Agg, GroupBy};

/// 行/列字段：列号 + 分组方式
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AxisField {
    pub col: u32,
    pub group: GroupBy,
}

impl AxisField {
    pub fn plain(col: u32) -> Self {
        Self { col, group: GroupBy::None }
    }
}

pub const PREVIOUS_ITEM: &str = "\0previous";
pub const NEXT_ITEM: &str = "\0next";

/// 显示值方式（Excel: showDataAs 属性）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum ShowAs {
    #[default]
    Normal,
    PercentOfRow,
    PercentOfColumn,
    PercentOfTotal,
    /// 占父行汇总百分比
    PercentOfParentRow,
    /// 占父列汇总百分比
    PercentOfParentCol,
    /// 占父级汇总百分比（自定义基准字段）
    PercentOfParent,
    /// 按行累计汇总
    RunningTotal,
    /// 按行占累计汇总百分比
    PercentRunningTotal,
    /// 降序排名（最大为 1）
    RankDesc,
    /// 升序排名（最小为 1）
    RankAsc,
    /// 与上一项（或基准项）的差
    DifferencePrev,
    /// 与上一项（或基准项）的百分比差
    PercentDifferencePrev,
    PercentOfItem,
    /// Excel 的「索引」：(值 × 总计) ÷ (行合计 × 列合计)
    Index,
}

impl ShowAs {
    pub const ALL: &'static [ShowAs] = &[
        ShowAs::Normal,
        ShowAs::PercentOfTotal,
        ShowAs::PercentOfRow,
        ShowAs::PercentOfColumn,
        ShowAs::PercentOfParentRow,
        ShowAs::PercentOfParentCol,
        ShowAs::PercentOfParent,
        ShowAs::RunningTotal,
        ShowAs::PercentRunningTotal,
        ShowAs::RankDesc,
        ShowAs::RankAsc,
        ShowAs::DifferencePrev,
        ShowAs::PercentDifferencePrev,
        ShowAs::PercentOfItem,
        ShowAs::Index,
    ];

    /// Excel 写在 `<dataField showDataAs="...">` 里的值
    pub fn xml(self) -> Option<&'static str> {
        match self {
            ShowAs::Normal => None,
            ShowAs::PercentOfRow => Some("percentOfRow"),
            ShowAs::PercentOfColumn => Some("percentOfCol"),
            ShowAs::PercentOfTotal => Some("percentOfTotal"),
            ShowAs::PercentOfParentRow => Some("percentOfParentRow"),
            ShowAs::PercentOfParentCol => Some("percentOfParentCol"),
            ShowAs::PercentOfParent => Some("percentOfParent"),
            ShowAs::RunningTotal => Some("runTotal"),
            ShowAs::PercentRunningTotal => Some("percentOfRunningTotal"),
            ShowAs::RankDesc => Some("rankDescending"),
            ShowAs::RankAsc => Some("rankAscending"),
            ShowAs::DifferencePrev => Some("difference"),
            ShowAs::PercentDifferencePrev => Some("percentDiff"),
            ShowAs::PercentOfItem => Some("percent"),
            ShowAs::Index => Some("index"),
        }
    }

    pub fn from_ooxml(s: Option<&str>) -> Self {
        match s {
            Some("percentOfRow") => ShowAs::PercentOfRow,
            // Earlier CELLAN versions wrote a spelling that Excel ignores.
            Some("percentOfCol" | "percentOfColumn") => ShowAs::PercentOfColumn,
            Some("percentOfTotal") => ShowAs::PercentOfTotal,
            Some("percentOfParentRow") => ShowAs::PercentOfParentRow,
            Some("percentOfParentCol") => ShowAs::PercentOfParentCol,
            Some("percentOfParent") => ShowAs::PercentOfParent,
            Some("runTotal") => ShowAs::RunningTotal,
            Some("percentOfRunningTotal") => ShowAs::PercentRunningTotal,
            Some("rankDescending") => ShowAs::RankDesc,
            Some("rankAscending") => ShowAs::RankAsc,
            Some("difference") => ShowAs::DifferencePrev,
            Some("percentDiff") => ShowAs::PercentDifferencePrev,
            Some("percent") => ShowAs::PercentOfItem,
            Some("index") => ShowAs::Index,
            _ => ShowAs::Normal,
        }
    }

    /// 这类显示值要不要套百分比格式（Excel 只给百分比类写 numFmtId="10"）
    pub fn percent_format(self) -> bool {
        matches!(
            self,
            ShowAs::PercentOfRow
                | ShowAs::PercentOfColumn
                | ShowAs::PercentOfTotal
                | ShowAs::PercentOfParentRow
                | ShowAs::PercentOfParentCol
                | ShowAs::PercentOfParent
                | ShowAs::PercentRunningTotal
                | ShowAs::PercentDifferencePrev
                | ShowAs::PercentOfItem
        )
    }

    /// 界面上的中文名（保留原有稳定标签，供既有测试与紧凑控件使用）
    pub fn label(self) -> &'static str {
        match self {
            ShowAs::Normal => "值",
            ShowAs::PercentOfRow => "占行合计%",
            ShowAs::PercentOfColumn => "占列合计%",
            ShowAs::PercentOfTotal => "占总计%",
            ShowAs::PercentOfParentRow => "占父行汇总%",
            ShowAs::PercentOfParentCol => "占父列汇总%",
            ShowAs::PercentOfParent => "占父级汇总%",
            ShowAs::RunningTotal => "累计汇总",
            ShowAs::PercentRunningTotal => "占累计汇总%",
            ShowAs::RankDesc => "降序排名",
            ShowAs::RankAsc => "升序排名",
            ShowAs::DifferencePrev => "与上一项差",
            ShowAs::PercentDifferencePrev => "与上一项差%",
            ShowAs::PercentOfItem => "占基准项百分比",
            ShowAs::Index => "索引",
        }
    }
}

/// 值字段：列号 + 汇总方式 + 可选显示名 + 显示值方式
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ValueField {
    pub col: u32,
    pub agg: Agg,
    pub label: Option<String>,
    pub show_as: ShowAs,
    /// 自定义基准（显示值方式用）：(源列, 项标签)；None = 与上一项/默认基准
    pub base: Option<(u32, String)>,
}

/// 筛选字段：keep 为空表示全部
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FilterField {
    pub col: u32,
    pub keep: Vec<String>,
}

/// 行/列标签的排序口径
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum AxisSort {
    /// 拼音序（Excel 新建数据透视表的默认行为）
    Pinyin,
    /// 数据源出现顺序（Excel 打开既有文件时按 cache 的 rowItems 顺序）
    Source,
}

impl Default for AxisSort {
    fn default() -> Self {
        AxisSort::Pinyin
    }
}

/// 布局
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PivotLayout {
    /// true = 表格形式（每层行标签都重复），false = 压缩形式（只在组首显示）
    pub tabular: bool,
    /// 是否显示一级小计行（行字段 ≥ 2 时）
    pub subtotals: bool,
    /// 是否显示总计行
    pub grand_totals: bool,
    /// 标签排序口径
    pub sort: AxisSort,
}

impl Default for PivotLayout {
    fn default() -> Self {
        Self {
            tabular: true,
            subtotals: true,
            grand_totals: true,
            sort: AxisSort::Pinyin,
        }
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PivotSpec2 {
    pub source: (u32, u32, u32, u32),
    pub rows: Vec<AxisField>,
    pub cols: Vec<AxisField>,
    pub values: Vec<ValueField>,
    pub filters: Vec<FilterField>,
    pub layout: PivotLayout,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PivotGrid {
    /// 表头块：每行等长（行字段名占左侧，列标签在右侧）
    pub headers: Vec<Vec<String>>,
    /// 数据行：左侧 `row_depth` 格是行标签，其余是值
    pub rows: Vec<Vec<Value>>,
    pub row_depth: usize,
    pub value_cols: usize,
    /// 列的叶子标签
    pub col_labels: Vec<String>,
    /// 列叶子的逐层路径（与 col_labels 一一对应）
    pub col_paths: Vec<Vec<String>>,
    pub grand_total_row: Option<usize>,
    /// 页筛选标题区：(字段名, 选中值)。Excel 会把它们渲染在透视表上方
    pub page_filters: Vec<(String, String)>,
}

/// 计算项表达式里的运算符。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemOp {
    Add,
    Sub,
    Mul,
    Div,
}

/// 按表达式算一行计算项（支持 + - * /，先乘除后加减）。
///
/// `terms` 第一项之前的运算符忽略。任一来源项找不到就返回 None，不改网格。
pub fn append_calc_item_expr(
    grid: &mut PivotGrid,
    name: &str,
    terms: &[(ItemOp, String)],
) -> Option<usize> {
    let rd = grid.row_depth.max(1);
    // 两层行字段时同名项既有明细行也有「<项> 汇总」行：优先取汇总行，
    // 否则「华东*2」只会算出第一条明细（Excel 里计算项是对整组求和）。
    let find = |item: &str| -> Option<usize> {
        let sub_label = format!("{item} 汇总");
        let is_live = |r: usize, _row: &Vec<Value>| Some(r) != grid.grand_total_row;
        if let Some(r) = grid.rows.iter().enumerate().position(|(r, row)| {
            is_live(r, row) && row.first().is_some_and(|v| v.display() == sub_label)
        }) {
            return Some(r);
        }
        grid.rows.iter().enumerate().position(|(r, row)| {
            is_live(r, row) && row.first().is_some_and(|v| v.display() == item)
        })
    };
    let rows: Vec<usize> = terms.iter().map(|(_, it)| find(it)).collect::<Option<Vec<_>>>()?;
    if rows.is_empty() {
        return None;
    }
    let width = grid.rows.first().map(|r| r.len()).unwrap_or(0);
    let mut line = vec![Value::Empty; width];
    if !line.is_empty() {
        line[0] = Value::Text(name.into());
    }
    for c in rd..width {
        let vals: Vec<Option<f64>> = rows
            .iter()
            .map(|&r| match grid.rows[r][c] {
                Value::Number(n) => Some(n),
                _ => None,
            })
            .collect();
        if vals.iter().all(|v| v.is_none()) {
            continue;
        }
        // 第一遍：乘除合并（缺失值当 0 处理，除零保留 0 避免 NaN 落盘）
        let mut folded: Vec<(ItemOp, f64)> = Vec::new();
        for (i, (op, _)) in terms.iter().enumerate() {
            let v = vals[i].unwrap_or(0.0);
            if i > 0 && matches!(op, ItemOp::Mul | ItemOp::Div) {
                if let Some(last) = folded.last_mut() {
                    last.1 = if matches!(op, ItemOp::Mul) {
                        last.1 * v
                    } else if v == 0.0 {
                        0.0
                    } else {
                        last.1 / v
                    };
                    continue;
                }
            }
            folded.push((*op, v));
        }
        let mut acc = folded[0].1;
        for (op, v) in folded.iter().skip(1) {
            acc = match op {
                ItemOp::Sub => acc - v,
                _ => acc + v,
            };
        }
        line[c] = Value::Number(acc);
    }
    let at = grid.grand_total_row.unwrap_or(grid.rows.len());
    grid.rows.insert(at, line);
    if let Some(g) = grid.grand_total_row.as_mut() {
        *g += 1;
    }
    Some(at)
}

#[derive(Clone, Debug)]
pub(crate) enum CalcItemAst {
    Num(f64),
    Item(usize),
    Neg(Box<CalcItemAst>),
    Bin(ItemOp, Box<CalcItemAst>, Box<CalcItemAst>),
}

/// Resolves an item, given the field name written in front of it if there is one.
pub(crate) type FindItem<'a> = dyn Fn(Option<&str>, &str) -> Option<usize> + 'a;

fn unquote(name: &str) -> String {
    let name = name.trim();
    name.strip_prefix('\'').and_then(|n| n.strip_suffix('\''))
        .map_or_else(|| name.to_owned(), |n| n.replace("''", "'"))
}

/// 解析计算项公式（支持括号、正负号、数字常量、带单引号项名、`字段[项]` 及 `+ - * /` 优先级）。
pub(crate) fn parse_item_formula(expr: &str, find: &FindItem<'_>) -> Option<CalcItemAst> {
    let expr = expr.trim().trim_start_matches('=').trim();
    #[derive(Clone, Debug)]
    enum Tok {
        LParen,
        RParen,
        Op(ItemOp),
        Num(f64),
        Ident(Option<String>, String),
    }

    let mut toks = Vec::new();
    let chars: Vec<char> = expr.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        match ch {
            '(' => {
                toks.push(Tok::LParen);
                i += 1;
            }
            ')' => {
                toks.push(Tok::RParen);
                i += 1;
            }
            '+' => {
                toks.push(Tok::Op(ItemOp::Add));
                i += 1;
            }
            '-' => {
                toks.push(Tok::Op(ItemOp::Sub));
                i += 1;
            }
            '*' => {
                toks.push(Tok::Op(ItemOp::Mul));
                i += 1;
            }
            '/' => {
                toks.push(Tok::Op(ItemOp::Div));
                i += 1;
            }
            '\'' | '[' => {
                let end_ch = if ch == '\'' { '\'' } else { ']' };
                i += 1;
                let mut buf = String::new();
                while i < chars.len() {
                    if chars[i] == end_ch {
                        if ch == '\'' && i + 1 < chars.len() && chars[i + 1] == '\'' {
                            buf.push('\'');
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    buf.push(chars[i]);
                    i += 1;
                }
                // `Field[Item]`: the bracket names an item of the field in front of it.
                match toks.pop() {
                    Some(Tok::Ident(None, owner)) if end_ch == ']' => toks.push(Tok::Ident(Some(owner), unquote(&buf))),
                    before => {
                        toks.extend(before);
                        toks.push(Tok::Ident(None, buf));
                    }
                }
            }
            _ => {
                let start = i;
                while i < chars.len() && !matches!(chars[i], '+' | '-' | '*' | '/' | '(' | ')' | '[') {
                    i += 1;
                }
                let raw: String = chars[start..i].iter().collect();
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                // Only quoted names or Field[Item] disambiguate a numeric member from a literal.
                // Do not probe find() for literals: binding a reference has side effects.
                if chars.get(i) == Some(&'[') {
                    toks.push(Tok::Ident(None, trimmed.to_owned()));
                } else if let Ok(n) = trimmed.parse::<f64>()
                    && n.is_finite()
                {
                    toks.push(Tok::Num(n));
                } else if let Some(stripped) = trimmed.strip_suffix('%')
                    && let Ok(n) = stripped.trim().parse::<f64>()
                    && n.is_finite()
                {
                    toks.push(Tok::Num(n / 100.0));
                } else {
                    toks.push(Tok::Ident(None, trimmed.to_owned()));
                }
            }
        }
    }
    if toks.is_empty() {
        return None;
    }

    fn parse_add(toks: &[Tok], pos: &mut usize, find: &FindItem<'_>) -> Option<CalcItemAst> {
        let mut lhs = parse_mul(toks, pos, find)?;
        while let Some(Tok::Op(op @ (ItemOp::Add | ItemOp::Sub))) = toks.get(*pos) {
            *pos += 1;
            let rhs = parse_mul(toks, pos, find)?;
            lhs = CalcItemAst::Bin(*op, Box::new(lhs), Box::new(rhs));
        }
        Some(lhs)
    }
    fn parse_mul(toks: &[Tok], pos: &mut usize, find: &FindItem<'_>) -> Option<CalcItemAst> {
        let mut lhs = parse_unary(toks, pos, find)?;
        while let Some(Tok::Op(op @ (ItemOp::Mul | ItemOp::Div))) = toks.get(*pos) {
            *pos += 1;
            let rhs = parse_unary(toks, pos, find)?;
            lhs = CalcItemAst::Bin(*op, Box::new(lhs), Box::new(rhs));
        }
        Some(lhs)
    }
    fn parse_unary(toks: &[Tok], pos: &mut usize, find: &FindItem<'_>) -> Option<CalcItemAst> {
        match toks.get(*pos) {
            Some(Tok::Op(ItemOp::Add)) => {
                *pos += 1;
                parse_unary(toks, pos, find)
            }
            Some(Tok::Op(ItemOp::Sub)) => {
                *pos += 1;
                Some(CalcItemAst::Neg(Box::new(parse_unary(toks, pos, find)?)))
            }
            _ => parse_atom(toks, pos, find),
        }
    }
    fn parse_atom(toks: &[Tok], pos: &mut usize, find: &FindItem<'_>) -> Option<CalcItemAst> {
        match toks.get(*pos)? {
            Tok::LParen => {
                *pos += 1;
                let inner = parse_add(toks, pos, find)?;
                if !matches!(toks.get(*pos), Some(Tok::RParen)) {
                    return None;
                }
                *pos += 1;
                Some(inner)
            }
            Tok::Num(n) => {
                *pos += 1;
                Some(CalcItemAst::Num(*n))
            }
            Tok::Ident(owner, s) => {
                *pos += 1;
                Some(CalcItemAst::Item(find(owner.as_deref(), s)?))
            }
            _ => None,
        }
    }

    let mut pos = 0;
    let ast = parse_add(&toks, &mut pos, find)?;
    if pos != toks.len() {
        return None;
    }
    Some(ast)
}

/// The formula in Excel's notation, with only the parentheses it needs.
pub(crate) fn native_item_formula(ast: &CalcItemAst, outer: u8, item: &dyn Fn(usize) -> String) -> String {
    match ast {
        CalcItemAst::Num(n) => n.to_string(),
        CalcItemAst::Item(i) => item(*i),
        CalcItemAst::Neg(inner) => format!("(-{})", native_item_formula(inner, 3, item)),
        CalcItemAst::Bin(op, a, b) => {
            let (sign, level, right) = match op {
                // Keep equal-precedence right operands grouped: even addition and
                // multiplication are not associative in floating-point arithmetic.
                ItemOp::Add => ("+", 1, 2),
                ItemOp::Sub => ("-", 1, 2),
                ItemOp::Mul => ("*", 2, 3),
                ItemOp::Div => ("/", 2, 3),
            };
            let text = format!("{}{sign}{}", native_item_formula(a, level, item), native_item_formula(b, right, item));
            if level < outer { format!("({text})") } else { text }
        }
    }
}

pub(crate) fn eval_item_formula(
    ast: &CalcItemAst,
    item: &dyn Fn(usize) -> Result<f64, crate::formula::ErrKind>,
) -> Result<f64, crate::formula::ErrKind> {
    match ast {
        CalcItemAst::Num(n) => Ok(*n),
        CalcItemAst::Item(i) => item(*i),
        CalcItemAst::Neg(inner) => Ok(-eval_item_formula(inner, item)?),
        CalcItemAst::Bin(op, a, b) => {
            let x = eval_item_formula(a, item)?;
            let y = eval_item_formula(b, item)?;
            let out = match op {
                ItemOp::Add => x + y,
                ItemOp::Sub => x - y,
                ItemOp::Mul => x * y,
                ItemOp::Div if y == 0.0 => return Err(crate::formula::ErrKind::Div0),
                ItemOp::Div => x / y,
            };
            if out.is_finite() {
                Ok(if out == 0.0 { 0.0 } else { out })
            } else {
                Err(crate::formula::ErrKind::Num)
            }
        }
    }
}

/// 按公式追加一行计算项。
///
/// 项查找优先匹配一级分类汇总行（`"<项> 汇总"`），找不到则返回 `None`。
/// 除零输出 `#DIV/0!` 错误值（对齐 Excel / WPS）。
pub fn append_calc_item_formula(
    grid: &mut PivotGrid,
    name: &str,
    expr: &str,
) -> Option<usize> {
    let rd = grid.row_depth.max(1);
    let trimmed_name = name.trim();
    if trimmed_name.is_empty() {
        return None;
    }
    let folded_new = crate::pivot::fold_case(trimmed_name);
    if grid.rows.iter().enumerate().any(|(r, row)| {
        Some(r) != grid.grand_total_row
            && row
                .first()
                .is_some_and(|v| crate::pivot::fold_case(&v.display()) == folded_new)
    }) {
        return None;
    }
    let has_item_ref = std::cell::Cell::new(false);
    let find = |_: Option<&str>, item: &str| -> Option<usize> {
        let item = item.trim();
        let sub_label = format!("{item} 汇总");
        let labelled = |label: &str| grid.rows.iter().enumerate().position(|(r, row)| {
            Some(r) != grid.grand_total_row && row.first().is_some_and(|v| v.display() == label)
        });
        let row = labelled(&sub_label).or_else(|| labelled(item))?;
        has_item_ref.set(true);
        Some(row)
    };
    let ast = parse_item_formula(expr, &find)?;

    let width = grid.rows.first().map(|r| r.len()).unwrap_or(0);
    let mut line = vec![Value::Empty; width];
    if !line.is_empty() {
        line[0] = Value::Text(name.trim().into());
    }
    for c in rd..width {
        let seen = std::cell::Cell::new(!has_item_ref.get());
        let result = eval_item_formula(&ast, &|r| match grid.rows[r].get(c) {
            Some(Value::Number(n)) if n.is_finite() => {
                seen.set(true);
                Ok(*n)
            }
            Some(Value::Error(e)) => {
                seen.set(true);
                Err(*e)
            }
            _ => Ok(0.0),
        });
        match result {
            Ok(v) if seen.get() && v.is_finite() => line[c] = Value::Number(v),
            Err(e) if seen.get() => line[c] = Value::Error(e),
            _ => {}
        }
    }
    let at = grid.grand_total_row.unwrap_or(grid.rows.len());
    grid.rows.insert(at, line);
    if let Some(g) = grid.grand_total_row.as_mut() {
        *g += 1;
    }
    Some(at)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn show_as_xml_roundtrip() {
        for &mode in ShowAs::ALL {
            assert_eq!(ShowAs::from_ooxml(mode.xml()), mode);
        }
    }

    #[test]
    fn calc_item_expr_respects_operator_precedence() {
        let mut grid = PivotGrid {
            headers: vec![vec!["部门".into(), "金额".into()]],
            rows: vec![
                vec![Value::Text("华东".into()), Value::Number(10.0)],
                vec![Value::Text("华北".into()), Value::Number(4.0)],
                vec![Value::Text("华南".into()), Value::Number(2.0)],
                vec![Value::Text("总计".into()), Value::Number(16.0)],
            ],
            row_depth: 1,
            value_cols: 1,
            col_labels: vec!["金额".into()],
            col_paths: vec![],
            grand_total_row: Some(3),
            page_filters: vec![],
        };
        let at = append_calc_item_expr(
            &mut grid,
            "组合",
            &[
                (ItemOp::Add, "华东".into()),
                (ItemOp::Add, "华北".into()),
                (ItemOp::Mul, "华南".into()),
            ],
        )
        .unwrap();
        assert_eq!(at, 3);
        assert_eq!(grid.grand_total_row, Some(4));
        assert_eq!(grid.rows[3][0], Value::Text("组合".into()));
        assert_eq!(grid.rows[3][1], Value::Number(18.0));
    }
}
