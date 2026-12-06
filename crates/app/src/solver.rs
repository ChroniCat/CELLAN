//! Linear spreadsheet models for the planning solver. Compile references symbolically so
//! variable products and unsupported functions cannot silently produce a false optimum.
#[path = "solver_nonlinear.rs"]
mod nonlinear;

use super::{Cell, SheetApp, Value, Workbook};
use eframe::egui;
use microlp::{ComparisonOp, OptimizationDirection, Problem};
use sheetcore::formula::{self, BinOp, Node, RefExpr};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::mpsc;
type Pos = (u32, u32);
type Key = (usize, u32, u32);
type R<T> = Result<T, String>;

#[derive(Clone, Copy, PartialEq, Default)]
enum Mode {
    #[default]
    Max,
    Min,
    Target,
}
#[derive(Clone, Copy, PartialEq, Default)]
enum Method {
    #[default]
    Auto,
    Linear,
    Nonlinear,
    Evolutionary,
}
impl Method {
    fn title(self) -> &'static str {
        match self {
            Self::Auto => "自动",
            Self::Linear => "线性 / 混合整数",
            Self::Nonlinear => "连续非线性（COBYLA）",
            Self::Evolutionary => "进化搜索（支持整数）",
        }
    }
}
#[derive(Clone, Default, PartialEq)]
struct Model {
    target: String,
    variables: String,
    constraints: String,
    mode: Mode,
    method: Method,
    goal: String,
    nonnegative: bool,
}
struct Answer {
    method: Method,
    values: Vec<(Pos, f64)>,
    target: f64,
    optimal: bool,
}
#[derive(Default)]
pub(super) struct Dialog {
    model: Model,
    message: String,
    preview: Option<Answer>,
    pending: Option<mpsc::Receiver<R<Answer>>>,
    revision: (u64, u64, u64),
    source_revisions: Vec<(u64, u64, u64)>,
}
impl Dialog {
    pub fn new(target: String) -> Self {
        Self {
            model: Model {
                target,
                nonnegative: true,
                ..Default::default()
            },
            ..Default::default()
        }
    }
}

#[derive(Default, Clone)]
struct Affine {
    offset: f64,
    terms: BTreeMap<usize, f64>,
}
impl Affine {
    fn constant(offset: f64) -> Self {
        Self {
            offset,
            ..Default::default()
        }
    }
    fn add(mut self, rhs: &Self, weight: f64) -> Self {
        self.offset += rhs.offset * weight;
        for (&i, &v) in &rhs.terms {
            let entry = self.terms.entry(i).or_default();
            *entry += weight * v;
            if *entry == 0.0 {
                self.terms.remove(&i);
            }
        }
        self
    }
    fn scaled(self, factor: f64) -> Self {
        Self::default().add(&self, factor)
    }
    fn mul(self, rhs: Self) -> R<Self> {
        if rhs.terms.is_empty() {
            Ok(self.scaled(rhs.offset))
        } else if self.terms.is_empty() {
            Ok(rhs.scaled(self.offset))
        } else {
            Err("模型含可变单元格相乘，请使用线性目标和约束".into())
        }
    }
}
fn address(text: &str) -> R<Pos> {
    let r = formula::parse_a1(text.trim()).ok_or_else(|| format!("无效单元格 {text}"))?;
    if r.book.is_some() || r.sheet.is_some() {
        return Err("请指定当前工作表内的单元格".into());
    }
    coords(&r)
}
fn coords(r: &RefExpr) -> R<Pos> {
    if !(0..sheetcore::sync::MAX_ROWS as i64).contains(&r.row)
        || !(0..sheetcore::sync::MAX_COLS as i64).contains(&r.col)
    {
        return Err("单元格地址超出工作表范围".into());
    }
    Ok((r.row as u32, r.col as u32))
}
struct Compiler<'a> {
    wb: &'a Workbook,
    variables: HashMap<Key, usize>,
    memo: HashMap<Key, Affine>,
    visiting: HashSet<Key>,
    remaining: usize,
}
impl Compiler<'_> {
    fn key(&self, si: usize, r: &RefExpr) -> R<Key> {
        if r.book.is_some() || r.sheet2.is_some() {
            return Err("线性模型暂不支持外部或三维引用".into());
        }
        let s = match &r.sheet {
            None => si,
            Some(n) => self
                .wb
                .sheets
                .iter()
                .position(|s| s.name.eq_ignore_ascii_case(n))
                .ok_or_else(|| format!("未找到工作表 {n}"))?,
        };
        let (row, col) = coords(r)?;
        Ok((s, row, col))
    }
    fn cell(&mut self, key: Key) -> R<Affine> {
        if let Some(&i) = self.variables.get(&key) {
            return Ok(Affine {
                offset: 0.,
                terms: BTreeMap::from([(i, 1.)]),
            });
        }
        if let Some(v) = self.memo.get(&key) {
            return Ok(v.clone());
        }
        if self.visiting.len() >= 100 || !self.visiting.insert(key) {
            return Err("模型公式存在循环或引用链过深".into());
        }
        let (si, r, c) = key;
        let cell = self
            .wb
            .sheet(si)
            .get(r, c)
            .map(|v| v.into_owned())
            .unwrap_or_default();
        let value = if let Some(f) = cell.formula {
            let body = f.trim_start_matches('=');
            let expanded =
                sheetcore::table::expand_structured_at(self.wb, si, Some(r), Some(c), body);
            let n = formula::parse(expanded.as_deref().unwrap_or(body))
                .map_err(|_| format!("无法解析公式 {f}"))?;
            self.scalar(si, &n)?
        } else {
            match cell.value {
                Value::Empty => Affine::default(),
                Value::Number(x) => Affine::constant(x),
                _ => {
                    return Err(format!(
                        "{} 必须引用数值",
                        sheetcore::model::cell_name(r, c)
                    ));
                }
            }
        };
        self.visiting.remove(&key);
        self.memo.insert(key, value.clone());
        Ok(value)
    }
    fn array(&mut self, si: usize, n: &Node) -> R<(u32, u32, Vec<Affine>)> {
        if let Node::Range(a, b) = n {
            let (s, r, c) = self.key(si, a)?;
            let (end, rr, cc) = self.key(s, b)?;
            if end != s {
                return Err("求和区域不能跨工作表".into());
            }
            let h = r.abs_diff(rr) + 1;
            let w = c.abs_diff(cc) + 1;
            let size = u64::from(h) * u64::from(w);
            if size > self.remaining as u64 {
                return Err("模型引用区域过大".into());
            }
            self.remaining -= size as usize;
            let mut out = Vec::with_capacity(size as usize);
            for row in r.min(rr)..=r.max(rr) {
                for col in c.min(cc)..=c.max(cc) {
                    out.push(self.cell((s, row, col))?)
                }
            }
            Ok((h, w, out))
        } else {
            Ok((1, 1, vec![self.scalar(si, n)?]))
        }
    }
    fn scalar(&mut self, si: usize, n: &Node) -> R<Affine> {
        match n {
            Node::Number(x) => Ok(Affine::constant(*x)),
            Node::Ref(r) => self.cell(self.key(si, r)?),
            Node::Unary(negative, v) => {
                Ok(self.scalar(si, v)?.scaled(if *negative { -1. } else { 1. }))
            }
            Node::Percent(v) => Ok(self.scalar(si, v)?.scaled(0.01)),
            Node::Binary(op, a, b) => {
                let a = self.scalar(si, a)?;
                let b = self.scalar(si, b)?;
                match op {
                    BinOp::Add | BinOp::FinalAdd => Ok(a.add(&b, 1.)),
                    BinOp::Sub | BinOp::FinalSub => Ok(a.add(&b, -1.)),
                    BinOp::Mul => a.mul(b),
                    BinOp::Div if b.terms.is_empty() && b.offset != 0. => {
                        Ok(a.scaled(1. / b.offset))
                    }
                    _ => Err("模型含非线性或非数值运算".into()),
                }
            }
            Node::Func(name, args) if name.as_str().eq_ignore_ascii_case("SUM") => {
                let mut total = Affine::default();
                for arg in args {
                    for v in self.array(si, arg)?.2 {
                        total = total.add(&v, 1.)
                    }
                }
                Ok(total)
            }
            Node::Func(name, args)
                if name.as_str().eq_ignore_ascii_case("SUMPRODUCT") && !args.is_empty() =>
            {
                let (h, w, mut vals) = self.array(si, &args[0])?;
                for arg in &args[1..] {
                    let (hh, ww, others) = self.array(si, arg)?;
                    if (h, w) != (hh, ww) {
                        return Err("SUMPRODUCT 数组形状不一致".into());
                    }
                    for (v, other) in vals.iter_mut().zip(others) {
                        *v = std::mem::take(v).mul(other)?
                    }
                }
                Ok(vals
                    .into_iter()
                    .fold(Affine::default(), |s, v| s.add(&v, 1.)))
            }
            _ => Err("线性规划支持数值引用、加减、常数乘除、SUM 和 SUMPRODUCT".into()),
        }
    }
}
#[derive(Clone, Copy)]
enum Bound {
    Cell(Pos),
    Number(f64),
}
impl Bound {
    fn parse(s: &str) -> R<Self> {
        match s.trim().parse::<f64>() {
            Ok(n) if n.is_finite() => Ok(Self::Number(n)),
            _ => address(s).map(Self::Cell),
        }
    }
    fn lin(self, c: &mut Compiler, si: usize) -> R<Affine> {
        match self {
            Self::Cell((r, col)) => c.cell((si, r, col)),
            Self::Number(n) => Ok(Affine::constant(n)),
        }
    }
    fn value(self, wb: &Workbook, si: usize) -> R<f64> {
        match self {
            Self::Number(n) => Ok(n),
            Self::Cell((r, c)) => match wb
                .sheet(si)
                .get(r, c)
                .map(|v| v.value.clone())
                .unwrap_or_default()
            {
                Value::Number(n) if n.is_finite() => Ok(n),
                Value::Empty => Ok(0.),
                _ => Err("求解后目标或约束未得到有限数值".into()),
            },
        }
    }
}
fn writable_variable(sheet: &sheetcore::Sheet, (r, c): Pos) -> bool {
    let key = sheetcore::model::CellRef::new(r, c);
    !sheet.spilled.contains(&key)
        && !sheet.spill_shapes.iter().any(|(a, &(height, width))| {
            r >= a.row && c >= a.col && r - a.row < height && c - a.col < width
        })
        && !sheet
            .arrays
            .iter()
            .any(|(_, (r1, c1, r2, c2))| (*r1..=*r2).contains(&r) && (*c1..=*c2).contains(&c))
        && sheet
            .merge_at(r, c)
            .is_none_or(|(r1, c1, _, _)| (r1, c1) == (r, c))
        && sheet.get(r, c).is_none_or(|cell| {
            cell.formula.is_none() && matches!(cell.value, Value::Number(_) | Value::Empty)
        })
}
fn sheet_revisions(wb: &Workbook) -> Vec<(u64, u64, u64)> {
    wb.sheets
        .iter()
        .map(|s| (s.identity, s.cell_revision(), s.coordinate_revision()))
        .collect()
}

fn solve(mut wb: Workbook, si: usize, m: Model) -> R<Answer> {
    let target = Bound::Cell(address(&m.target)?);
    let mut positions = Vec::new();
    let mut unique = HashSet::new();
    for piece in m
        .variables
        .split([',', '，', ';', '；'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let (a, b) = piece.split_once(':').unwrap_or((piece, piece));
        let ((r1, c1), (r2, c2)) = (address(a)?, address(b)?);
        for r in r1.min(r2)..=r1.max(r2) {
            for c in c1.min(c2)..=c1.max(c2) {
                if !unique.insert((r, c)) {
                    continue;
                }
                if positions.len() >= 1024 {
                    return Err("单次求解支持最多 1024 个可变单元格".into());
                }
                if !writable_variable(wb.sheet(si), (r, c)) {
                    return Err(
                        "可变单元格须为独立可写的数值或空白，不能使用数组区域或合并从属格".into(),
                    );
                }
                positions.push((r, c))
            }
        }
    }
    if positions.is_empty() {
        return Err("请选择可变单元格".into());
    }
    let mut domains = HashMap::new();
    let mut checks = Vec::new();
    if m.mode == Mode::Target {
        let goal = m
            .goal
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
            .ok_or("请输入有限的目标值")?;
        checks.push((target, ComparisonOp::Eq, Bound::Number(goal)))
    }
    for line in m
        .constraints
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let (a, op, b) = [
            ("<=", ComparisonOp::Le),
            (">=", ComparisonOp::Ge),
            ("=", ComparisonOp::Eq),
        ]
        .into_iter()
        .find_map(|(s, op)| line.split_once(s).map(|(a, b)| (a, op, b)))
        .ok_or_else(|| format!("无效约束 {line}"))?;
        if b.trim().eq_ignore_ascii_case("int") || b.trim().eq_ignore_ascii_case("bin") {
            if !matches!(op, ComparisonOp::Eq) {
                return Err("整数、二元约束使用等号".into());
            }
            let position = address(a)?;
            if !unique.contains(&position) {
                return Err(format!("{a} 未列入可变单元格"));
            }
            let binary = b.trim().eq_ignore_ascii_case("bin");
            if domains
                .insert(position, binary)
                .is_some_and(|prior| prior != binary)
            {
                return Err(format!("{a} 的变量类型重复指定"));
            }
        } else {
            checks.push((Bound::parse(a)?, op, Bound::parse(b)?));
        }
    }
    let mut compiler = Compiler {
        wb: &wb,
        variables: positions
            .iter()
            .enumerate()
            .map(|(i, &(r, c))| ((si, r, c), i))
            .collect(),
        memo: HashMap::new(),
        visiting: HashSet::new(),
        remaining: 200_000,
    };
    let objective = target.lin(&mut compiler, si);
    let constraints: R<Vec<_>> = checks
        .iter()
        .map(|&(a, op, b)| {
            Ok((
                a.lin(&mut compiler, si)?
                    .add(&b.lin(&mut compiler, si)?, -1.),
                op,
            ))
        })
        .collect();
    let use_nonlinear = match m.method {
        Method::Auto => objective.is_err() || constraints.is_err(),
        Method::Linear => false,
        Method::Nonlinear | Method::Evolutionary => true,
    };
    if use_nonlinear {
        let result = nonlinear::optimize(&mut wb, si, &m, target, &positions, &checks, &domains)?;
        return verify(wb, si, &checks, target, result);
    }
    let obj = objective?;
    let mut p = Problem::new(if m.mode == Mode::Max {
        OptimizationDirection::Maximize
    } else {
        OptimizationDirection::Minimize
    });
    p.set_time_limit(std::time::Duration::from_secs(20));
    if !obj.offset.is_finite() || obj.terms.values().any(|n| !n.is_finite()) {
        return Err("目标公式的系数超出数值范围".into());
    }
    let vars: Vec<_> = positions
        .iter()
        .enumerate()
        .map(|(i, pos)| {
            let weight = if m.mode == Mode::Target {
                0.
            } else {
                obj.terms.get(&i).copied().unwrap_or(0.)
            };
            match domains.get(pos) {
                Some(true) => p.add_binary_var(weight),
                Some(false) => {
                    p.add_integer_var(weight, (if m.nonnegative { 0 } else { i32::MIN }, i32::MAX))
                }
                None => p.add_var(
                    weight,
                    (
                        if m.nonnegative { 0. } else { f64::NEG_INFINITY },
                        f64::INFINITY,
                    ),
                ),
            }
        })
        .collect();
    for (v, op) in constraints? {
        if !v.offset.is_finite() || v.terms.values().any(|n| !n.is_finite()) {
            return Err("约束公式的系数超出数值范围".into());
        }
        p.add_constraint(
            v.terms.iter().map(|(&i, &weight)| (vars[i], weight)),
            op,
            -v.offset,
        );
    }
    let result = p
        .solve()
        .map_err(|e| format!("求解失败：{e}"))?
        .into_solution()
        .map_err(|_| "求解已超时")?;
    let optimal = matches!(result.status(), microlp::SolutionStatus::Optimal);
    let values: Vec<_> = positions
        .into_iter()
        .zip(vars.iter())
        .map(|(pos, &var)| {
            let v = result.var_value(var);
            (
                pos,
                if domains.contains_key(&pos) {
                    v.round()
                } else {
                    v
                },
            )
        })
        .collect();
    let expected = obj
        .terms
        .iter()
        .fold(obj.offset, |n, (&i, &k)| n + k * values[i].1);
    verify(
        wb,
        si,
        &checks,
        target,
        Answer {
            method: Method::Linear,
            values,
            target: expected,
            optimal,
        },
    )
}

fn verify(
    mut wb: Workbook,
    si: usize,
    checks: &[(Bound, ComparisonOp, Bound)],
    target: Bound,
    answer: Answer,
) -> R<Answer> {
    let Answer {
        method,
        values,
        target: expected,
        optimal,
    } = answer;
    for &((r, c), n) in &values {
        wb.sheet_mut(si).set(
            r,
            c,
            Cell {
                value: Value::Number(n),
                formula: None,
            },
        )
    }
    formula::recalc_all_force(&mut wb);
    for &((r, c), v) in &values {
        if !v.is_finite()
            || SheetApp::check_dv_for_cell_in(
                &wb,
                si,
                r,
                c,
                &v.to_string(),
                false,
                Some(Value::Number(v)),
                &mut None,
            )
            .is_err()
        {
            return Err(format!(
                "{} 的结果不符合单元格验证规则",
                sheetcore::model::cell_name(r, c)
            ));
        }
    }
    for &(lhs, op, rhs) in checks {
        let (a, b) = (lhs.value(&wb, si)?, rhs.value(&wb, si)?);
        let eps = 1e-7 + 1e-10 * a.abs().max(b.abs());
        if !match op {
            ComparisonOp::Le => a <= b + eps,
            ComparisonOp::Ge => a >= b - eps,
            ComparisonOp::Eq => (a - b).abs() <= eps,
        } {
            return Err("工作簿重算结果未通过约束校验".into());
        }
    }
    let actual = target.value(&wb, si)?;
    if (actual - expected).abs() > 1e-7 + 1e-10 * actual.abs() {
        return Err("工作簿重算的目标值与模型不一致".into());
    }
    Ok(Answer {
        method,
        values,
        target: actual,
        optimal,
    })
}
impl SheetApp {
    fn apply_solver_answer(
        &mut self,
        result: &Answer,
        revision: (u64, u64, u64),
        source_revisions: &[(u64, u64, u64)],
    ) -> R<()> {
        if !self.finish_pending_edit() {
            return Err("请先完成当前单元格编辑".into());
        }
        let sheet = self.sheet_idx;
        let keys: Vec<_> = result.values.iter().map(|item| item.0).collect();
        if revision != (self.doc_uid, self.doc_gen, self.wb.sheet(sheet).identity)
            || source_revisions != sheet_revisions(&self.wb)
            || keys
                .iter()
                .any(|&p| !writable_variable(self.wb.sheet(sheet), p))
        {
            return Err("工作簿或可变单元格已改变，请重新求解".into());
        }
        if !self.write_preflight(&keys, "写入规划求解结果") {
            return Err(self.status.clone());
        }
        let txn = self.txn_begin(&keys);
        for &((r, c), v) in &result.values {
            self.wb.sheet_mut(sheet).set(
                r,
                c,
                Cell {
                    value: Value::Number(v),
                    formula: None,
                },
            );
        }
        self.txn_end("规划求解", txn);
        self.recalc_and_broadcast(&keys.iter().map(|&(r, c)| (sheet, r, c)).collect::<Vec<_>>());
        Ok(())
    }
    pub(super) fn solver_window(&mut self, ctx: &egui::Context) {
        let Some(mut d) = self.dialogs.what_if.solver.take() else {
            return;
        };
        let rev = (
            self.doc_uid,
            self.doc_gen,
            self.wb.sheet(self.sheet_idx).identity,
        );
        if d.revision != rev {
            d.preview = None;
            d.pending = None;
            d.revision = rev;
        }
        if let Some(rx) = &d.pending {
            match rx.try_recv() {
                Ok(Ok(sol)) => {
                    d.preview = Some(sol);
                    d.pending = None;
                }
                Ok(Err(e)) => {
                    d.message = e;
                    d.pending = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    d.pending = None;
                    d.message = "求解任务已中断".into();
                }
                _ => ctx.request_repaint_after(std::time::Duration::from_millis(80)),
            }
        }
        let mut open = true;
        let mut want_solve = false;
        let mut want_apply = false;
        let pal = crate::theme::palette();
        crate::ui_kit::window(ctx, "规划求解", 460.0)
            .min_width(420.0)
            .block_background(false)
            .resizable(true)
            .open(&mut open)
            .show(ctx, |ui| {
                let before = d.model.clone();
                ui.add_enabled_ui(d.pending.is_none(), |ui| {
                    ui.horizontal(|ui| {
                        ui.label("求解方法");
                        let _ = crate::ui_kit::combo_box(
                            ui,
                            "solver_method",
                            &mut d.model.method,
                            &[
                                (Method::Auto, Method::Auto.title()),
                                (Method::Linear, Method::Linear.title()),
                                (Method::Nonlinear, Method::Nonlinear.title()),
                                (Method::Evolutionary, Method::Evolutionary.title()),
                            ],
                            220.0,
                        );
                    });
                    ui.label("目标单元格");
                    let target_resp = ui.add(
                        egui::TextEdit::singleline(&mut d.model.target)
                            .desired_width(ui.available_width()),
                    );
                    crate::ui_kit::autofocus(ui, &target_resp);
                    ui.horizontal(|ui| {
                        ui.selectable_value(&mut d.model.mode, Mode::Max, "最大值");
                        ui.selectable_value(&mut d.model.mode, Mode::Min, "最小值");
                        ui.selectable_value(&mut d.model.mode, Mode::Target, "指定值");
                    });
                    if d.model.mode == Mode::Target {
                        ui.add(
                            egui::TextEdit::singleline(&mut d.model.goal)
                                .desired_width(ui.available_width())
                                .hint_text("输入目标数值"),
                        );
                    }
                    ui.label("可变单元格（如 A1:B2,D4）");
                    ui.add(
                        egui::TextEdit::singleline(&mut d.model.variables)
                            .desired_width(ui.available_width()),
                    );
                    ui.label("每行一个约束，如 B5 <= 100、C4 = D4、A1 = int（32 位整数）或 A2 = bin（0/1）");
                    crate::ui_kit::style_list_scrollbar(ui);
                    egui::ScrollArea::vertical()
                        .id_salt("solver_constraints_scroll")
                        .max_height(120.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.add(
                                egui::TextEdit::multiline(&mut d.model.constraints)
                                    .desired_rows(4)
                                    .desired_width(f32::INFINITY),
                            );
                        });
                    ui.checkbox(&mut d.model.nonnegative, "可变单元格非负");
                });
                if before != d.model {
                    d.preview = None;
                    d.message.clear();
                }
                if d.pending.is_some() {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(egui::RichText::new("正在求解…").color(pal.text_weak));
                    });
                }
                if let Some(sol) = &d.preview {
                    egui::Frame::NONE
                        .fill(pal.header_bg)
                        .stroke(egui::Stroke::new(1.0_f32, pal.card_border))
                        .corner_radius(6.0)
                        .inner_margin(egui::Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                egui::RichText::new(format!(
                                    "{} · {}目标值 {}，{} 个可变单元格",
                                    sol.method.title(),
                                    if sol.optimal { "最优" } else { "可行" },
                                    sol.target,
                                    sol.values.len()
                                ))
                                .color(pal.text),
                            );
                        });
                }
                if !d.message.is_empty() {
                    let msg_col = if d.message == "已采用结果" {
                        pal.accent
                    } else {
                        pal.err_fg
                    };
                    ui.label(egui::RichText::new(&d.message).color(msg_col));
                }
                let has_preview = d.preview.is_some();
                let idle = d.pending.is_none();
                crate::ui_kit::footer(ui, |ui| {
                    if crate::ui_kit::secondary_button(ui, "关闭").clicked() {
                        open = false;
                    }
                    if has_preview {
                        ui.add_enabled_ui(idle, |ui| {
                            if crate::ui_kit::secondary_button(ui, "重新求解").clicked() {
                                want_solve = true;
                            }
                        });
                        if crate::ui_kit::primary_button(ui, "采用结果").clicked() {
                            want_apply = true;
                        }
                    } else {
                        ui.add_enabled_ui(idle, |ui| {
                            if crate::ui_kit::primary_button(ui, "求解").clicked() {
                                want_solve = true;
                            }
                        });
                    }
                });
            });
        if want_apply {
            if let Some(sol) = d.preview.take() {
                match self.apply_solver_answer(&sol, d.revision, &d.source_revisions) {
                    Ok(()) => {
                        d.message = "已采用结果".into();
                    }
                    Err(reason) => {
                        d.message = reason;
                    }
                }
            }
        } else if want_solve {
            if !self.finish_pending_edit() {
                d.message = "请先完成当前单元格编辑".into();
            } else {
                d.revision = (self.doc_uid, self.doc_gen, self.wb.sheet(self.sheet_idx).identity);
                d.source_revisions = sheet_revisions(&self.wb);
                let wb = self.wb.clone();
                let si = self.sheet_idx;
                let m = d.model.clone();
                let (tx, rx) = mpsc::channel();
                let repaint = ctx.clone();
                std::thread::spawn(move || {
                    let _ = tx.send(solve(wb, si, m));
                    repaint.request_repaint();
                });
                d.pending = Some(rx);
                d.preview = None;
                d.message.clear();
            }
        }
        if open {
            self.dialogs.what_if.solver = Some(d)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn workbench_review_solver_checks_true_optimum_and_rejects_nonlinear_models() {
        let _env = crate::test_env::TestEnv::new("linear-solver");
        let mut wb = Workbook::new_blank();
        for (c, n) in [4., 3.].into_iter().enumerate() {
            wb.sheet_mut(0).set(
                1,
                c as u32,
                Cell {
                    value: Value::Number(n),
                    formula: None,
                },
            );
        }
        for (r, s) in [(0, "=SUMPRODUCT(A1:B1,A2:B2)"), (1, "=SUM(A1:B1)")] {
            wb.sheet_mut(0).set(
                r,
                2,
                Cell {
                    value: Value::Empty,
                    formula: Some(s.into()),
                },
            );
        }
        let m = Model {
            target: "C1".into(),
            variables: "A1:B1".into(),
            constraints: "C2 <= 8\nA1 <= 5".into(),
            nonnegative: true,
            ..Default::default()
        };
        let s = solve(wb.clone(), 0, m.clone()).unwrap();
        assert!(s.optimal);
        let mut spill = wb.clone();
        spill.sheet_mut(0).set(
            0,
            5,
            Cell {
                value: Value::Empty,
                formula: Some("=SEQUENCE(2)".into()),
            },
        );
        formula::recalc_all_force(&mut spill);
        assert!(!writable_variable(spill.sheet(0), (1, 5)));
        assert!(
            solve(
                spill,
                0,
                Model {
                    variables: "A1:B1,F2".into(),
                    ..m.clone()
                }
            )
            .is_err()
        );
        let mixed = solve(
            wb.clone(),
            0,
            Model {
                constraints: "C2 <= 3.6\nA1 = bin\nB1 = int".into(),
                ..m.clone()
            },
        )
        .unwrap();
        assert_eq!(mixed.target, 10.);
        assert_eq!(mixed.values, vec![((0, 0), 1.), ((0, 1), 2.)]);
        assert_eq!(s.target, 29.);
        assert_eq!(s.values, vec![((0, 0), 5.), ((0, 1), 3.)]);
        assert!(
            solve(
                wb.clone(),
                0,
                Model {
                    constraints: "A1 <= -1".into(),
                    ..m.clone()
                }
            )
            .is_err()
        );
        wb.sheet_mut(0).set(
            0,
            2,
            Cell {
                value: Value::Empty,
                formula: Some("=A1*B1".into()),
            },
        );
        assert!(
            solve(
                wb,
                0,
                Model {
                    method: Method::Linear,
                    ..m
                }
            )
            .is_err()
        );
    }
}
