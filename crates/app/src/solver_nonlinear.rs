//! Nonlinear objectives are evaluated by the spreadsheet engine on a private workbook.
use super::*;
use std::cell::RefCell;
use std::time::{Duration, Instant};

#[derive(Clone)]
struct Point {
    variables: Vec<f64>,
    target: f64,
    loss: f64,
    violations: Vec<f64>,
    infeasibility: f64,
}
impl Point {
    fn better_than(&self, other: &Self) -> bool {
        self.infeasibility < other.infeasibility
            || (self.infeasibility == other.infeasibility && self.loss < other.loss)
    }
}

struct Evaluator<'a> {
    book: &'a mut Workbook,
    sheet: usize,
    positions: &'a [Pos],
    checks: &'a [(Bound, ComparisonOp, Bound)],
    target: Bound,
    mode: Mode,
    goal: f64,
    best: Option<Point>,
    last: Option<Point>,
    deadline: Instant,
}
impl Evaluator<'_> {
    fn evaluate(&mut self, x: &[f64]) -> Option<&Point> {
        if self.last.as_ref().is_some_and(|p| p.variables == x) {
            return self.last.as_ref();
        }
        if Instant::now() >= self.deadline || !x.iter().all(|n| n.is_finite()) {
            return None;
        }
        for (&(r, c), &v) in self.positions.iter().zip(x) {
            self.book.sheet_mut(self.sheet).set(
                r,
                c,
                Cell {
                    value: Value::Number(v),
                    formula: None,
                },
            );
        }
        let mut calc = formula::Calc::new(self.book);
        let mut value = |b: Bound| match b {
            Bound::Number(n) => Some(n),
            Bound::Cell((r, c)) => match calc.cell_value(self.sheet, r, c) {
                formula::FValue::Number(n) if n.is_finite() => Some(n),
                formula::FValue::Empty => Some(0.),
                _ => None,
            },
        };
        let target = value(self.target)?;
        let loss = match self.mode {
            Mode::Max => -target,
            Mode::Min => target,
            Mode::Target => (target - self.goal).abs(),
        };
        let mut violations = Vec::with_capacity(self.checks.len() * 2);
        let mut infeasibility = 0.;
        for &(a, op, b) in self.checks {
            let (lhs, rhs) = (value(a)?, value(b)?);
            let tolerance = 1e-7 + 1e-10 * lhs.abs().max(rhs.abs());
            let mut inequality = |g: f64| {
                // The COBYLA wrapper expects g(x) >= 0. Accept only points that
                // will also pass the final full-workbook recalculation below.
                violations.push(g);
                if g < -tolerance {
                    infeasibility += -g / (1. + lhs.abs().max(rhs.abs()));
                }
            };
            match op {
                ComparisonOp::Le => inequality(rhs - lhs),
                ComparisonOp::Ge => inequality(lhs - rhs),
                ComparisonOp::Eq => {
                    inequality(lhs - rhs);
                    inequality(rhs - lhs);
                }
            }
        }
        if !loss.is_finite() || violations.iter().any(|v| !v.is_finite()) {
            return None;
        }
        let point = Point {
            variables: x.to_vec(),
            target,
            loss,
            violations,
            infeasibility,
        };
        if point.infeasibility == 0. && self.best.as_ref().is_none_or(|b| point.better_than(b)) {
            self.best = Some(point.clone());
        }
        self.last = Some(point);
        self.last.as_ref()
    }
}

#[derive(Clone, Copy)]
struct Interval {
    lower: f64,
    upper: f64,
    integer: bool,
}
impl Interval {
    fn fit(self, value: f64) -> f64 {
        let n = if self.integer { value.round() } else { value };
        n.clamp(self.lower, self.upper)
    }
}

pub(super) fn optimize(
    wb: &mut Workbook,
    si: usize,
    model: &Model,
    target: Bound,
    positions: &[Pos],
    checks: &[(Bound, ComparisonOp, Bound)],
    domains: &HashMap<Pos, bool>,
) -> R<Answer> {
    let mut ranges: Vec<_> = positions
        .iter()
        .map(|p| {
            let (lower, upper) = match domains.get(p) {
                Some(true) => (0., 1.),
                Some(false) => (i32::MIN as f64, i32::MAX as f64),
                None => (f64::NEG_INFINITY, f64::INFINITY),
            };
            Interval {
                lower: if model.nonnegative { 0. } else { lower },
                upper,
                integer: domains.contains_key(p),
            }
        })
        .collect();
    for &(a, op, b) in checks {
        let (cell, limit, reverse) = match (a, b) {
            (Bound::Cell(p), Bound::Number(n)) => (p, n, false),
            (Bound::Number(n), Bound::Cell(p)) => (p, n, true),
            _ => continue,
        };
        let Some(index) = positions.iter().position(|p| *p == cell) else {
            continue;
        };
        let rg = &mut ranges[index];
        match (op, reverse) {
            (ComparisonOp::Eq, _) => {
                rg.lower = rg.lower.max(limit);
                rg.upper = rg.upper.min(limit);
            }
            (ComparisonOp::Ge, false) | (ComparisonOp::Le, true) => rg.lower = rg.lower.max(limit),
            _ => rg.upper = rg.upper.min(limit),
        }
    }
    let mut initial = Vec::with_capacity(positions.len());
    for (&(r, c), rg) in positions.iter().zip(&mut ranges) {
        if rg.integer {
            rg.lower = rg.lower.ceil();
            rg.upper = rg.upper.floor();
        }
        if rg.lower > rg.upper {
            return Err("可变单元格的上下界没有可行交集".into());
        }
        let v = match wb.sheet(si).value(r, c) {
            Value::Number(n) if n.is_finite() => n,
            _ => 0.,
        };
        initial.push(rg.fit(v));
    }
    let goal = if model.mode == Mode::Target {
        model.goal.trim().parse::<f64>().map_err(|_| "无效目标值")?
    } else {
        0.
    };
    let mut evaluator = Evaluator {
        book: wb,
        sheet: si,
        positions,
        checks,
        target,
        mode: model.mode,
        goal,
        best: None,
        last: None,
        deadline: Instant::now() + Duration::from_secs(20),
    };
    evaluator.evaluate(&initial);
    if model.method == Method::Evolutionary || !domains.is_empty() {
        evolution(&mut evaluator, &initial, &ranges);
    } else {
        continuous(&mut evaluator, &initial, &ranges);
        // A zero-gradient saddle (for example x*y starting at 0,0) can stall
        // a single local solve. Restart from perturbed admissible initial points.
        for direction in [1., -1.] {
            if Instant::now() >= evaluator.deadline {
                break;
            }
            let next: Vec<_> = initial
                .iter()
                .zip(&ranges)
                .map(|(&v, r)| r.fit(v + direction * (1. + v.abs() * 0.25)))
                .collect();
            if next != initial {
                continuous(&mut evaluator, &next, &ranges);
            }
        }
    }
    let best = evaluator
        .best
        .ok_or("没有找到满足全部约束的非线性解；请调整初值或约束后重试")?;
    Ok(Answer {
        method: if model.method == Method::Evolutionary || !domains.is_empty() {
            Method::Evolutionary
        } else {
            Method::Nonlinear
        },
        values: positions.iter().copied().zip(best.variables).collect(),
        target: best.target,
        optimal: false,
        report: ReportData::default(),
    })
}

fn continuous(e: &mut Evaluator<'_>, initial: &[f64], ranges: &[Interval]) {
    // Omit fixed variables from the interpolation simplex.
    let indices: Vec<_> = ranges
        .iter()
        .enumerate()
        .filter_map(|(i, r)| (r.lower < r.upper).then_some(i))
        .collect();
    if indices.is_empty() {
        return;
    }
    let bounds: Vec<_> = indices
        .iter()
        .map(|&i| (ranges[i].lower, ranges[i].upper))
        .collect();
    let start: Vec<_> = indices.iter().map(|&i| initial[i]).collect();
    let steps = indices
        .iter()
        .map(|&i| (1. + initial[i].abs() * 0.15).min((ranges[i].upper - ranges[i].lower) * 0.25))
        .collect();
    let count = e
        .checks
        .iter()
        .map(|(_, op, _)| if matches!(op, ComparisonOp::Eq) { 2 } else { 1 })
        .sum::<usize>();
    let cached = RefCell::new(e);
    let component = |x: &[f64], k: Option<usize>| -> f64 {
        let mut full = initial.to_vec();
        for (&i, &v) in indices.iter().zip(x) {
            full[i] = ranges[i].fit(v);
        }
        let mut evaluator = cached.borrow_mut();
        let Some(p) = evaluator.evaluate(&full) else {
            return if k.is_none() { 1e100 } else { -1e100 };
        };
        k.map_or(p.loss, |i| p.violations[i])
    };
    let constraints: Vec<_> = (0..count)
        .map(|i| {
            let callback = &component;
            move |x: &[f64], _: &mut ()| callback(x, Some(i))
        })
        .collect();
    let score = |x: &[f64], _: &mut ()| component(x, None);
    let _ = cobyla::minimize(
        score,
        &start,
        &bounds,
        &constraints,
        (),
        8000,
        cobyla::RhoBeg::Set(steps),
        Some(cobyla::StopTols {
            xtol_rel: 1e-9,
            xtol_abs: vec![1e-9; start.len()],
            ..Default::default()
        }),
    );
}

// Differential evolution (DE/rand/1/bin). Integer and binary candidates are projected before evaluation.
fn evolution(e: &mut Evaluator<'_>, initial: &[f64], ranges: &[Interval]) {
    let mut state = 0x25a8_f901_34e8_712bu64;
    let mut random = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 11) as f64 / (1u64 << 53) as f64
    };
    let size = (initial.len() * 8).clamp(32, 128);
    let mut points = Vec::with_capacity(size);
    for i in 0..size {
        let x = initial
            .iter()
            .zip(ranges)
            .map(|(&v, &r)| {
                let radius = (1. + v.abs()) * 8.;
                // Keep unconstrained integer searches local; the machine
                // limits are feasibility bounds, not a useful initial radius.
                let lo = if !r.lower.is_finite() || (r.integer && r.lower == i32::MIN as f64) {
                    (v - radius).max(r.lower)
                } else {
                    r.lower
                };
                let hi = if !r.upper.is_finite() || (r.integer && r.upper == i32::MAX as f64) {
                    (v + radius).min(r.upper)
                } else {
                    r.upper
                };
                if i == 0 {
                    v
                } else {
                    r.fit(lo + random() * (hi - lo))
                }
            })
            .collect::<Vec<_>>();
        let point = e.evaluate(&x).cloned();
        points.push((x, point));
    }
    for _ in 0..250 {
        for i in 0..size {
            if Instant::now() >= e.deadline {
                return;
            }
            let mut donors = Vec::with_capacity(3);
            while donors.len() < 3 {
                let next = (random() * size as f64) as usize;
                if next != i && !donors.contains(&next) {
                    donors.push(next);
                }
            }
            let forced = (random() * initial.len() as f64) as usize;
            let mut next = points[i].0.clone();
            for (j, rg) in ranges.iter().enumerate() {
                if j == forced || random() < 0.85 {
                    next[j] = rg.fit(
                        points[donors[0]].0[j]
                            + 0.8 * (points[donors[1]].0[j] - points[donors[2]].0[j]),
                    );
                }
            }
            let Some(q) = e.evaluate(&next).cloned() else {
                continue;
            };
            if points[i]
                .1
                .as_ref()
                .is_none_or(|prior| q.better_than(prior))
            {
                points[i] = (next, Some(q));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn model(target: &str, variables: &str, constraints: &str, mode: Mode) -> Model {
        Model {
            target: target.into(),
            variables: variables.into(),
            constraints: constraints.into(),
            mode,
            nonnegative: true,
            ..Default::default()
        }
    }
    fn formula(book: &mut Workbook, r: u32, c: u32, expr: &str) {
        book.sheet_mut(0).set(
            r,
            c,
            Cell {
                value: Value::Empty,
                formula: Some(expr.into()),
            },
        );
    }
    #[test]
    fn nonlinear_solver_solves_quadratic_equality_and_maximum_with_live_constraints() {
        let _env = crate::test_env::TestEnv::new("nonlinear-solver-continuous");
        let mut wb = Workbook::new_blank();
        formula(&mut wb, 0, 2, "=(A1-2)^2+(B1-3)^2");
        formula(&mut wb, 0, 3, "=A1+B1");
        let a = solve(wb.clone(), 0, model("C1", "A1:B1", "D1 = 4", Mode::Min)).unwrap();
        assert!(!a.optimal);
        assert!((a.target - 0.5).abs() < 1e-5, "{}", a.target);
        assert!((a.values[0].1 - 1.5).abs() < 1e-3);
        formula(&mut wb, 0, 2, "=A1*B1");
        let b = solve(wb.clone(), 0, model("C1", "A1:B1", "D1 <= 8", Mode::Max)).unwrap();
        assert!((b.target - 16.).abs() < 1e-5, "{}", b.target);
        formula(&mut wb, 0, 2, "=A1^2");
        let mut m = model("C1", "A1", "A1 <= 8", Mode::Target);
        m.goal = "25".into();
        assert!((solve(wb.clone(), 0, m).unwrap().values[0].1 - 5.).abs() < 1e-6);
        assert!(solve(wb, 0, model("C1", "A1", "C1 <= -9", Mode::Min)).is_err());
    }
    #[test]
    fn nonlinear_solver_rejects_stale_preview_and_applies_one_undoable_batch() {
        let _env = crate::test_env::TestEnv::new("apply-nonlinear");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        formula(&mut app.wb, 0, 2, "=(A1-2)^2+(B1-3)^2");
        let model = model("C1", "A1:B1", "", Mode::Min);
        let snapshot = (app.doc_uid, app.doc_gen, app.wb.sheet(0).identity);
        let answer = solve(app.wb.clone(), 0, model.clone()).unwrap();
        let before = sheet_revisions(&app.wb);
        app.wb.sheet_mut(0).set(
            4,
            0,
            Cell {
                value: Value::Number(9.),
                formula: None,
            },
        );
        assert!(app.apply_solver_answer(&answer, snapshot, &before).is_err());
        assert!(app.wb.sheet(0).get(0, 0).is_none());
        let now = sheet_revisions(&app.wb);
        let answer = solve(app.wb.clone(), 0, model).unwrap();
        app.apply_solver_answer(&answer, snapshot, &now).unwrap();
        assert!(matches!(app.wb.sheet(0).value(0,0), Value::Number(x) if (x-2.).abs()<1e-4));
        assert!(app.apply_undo(false));
        assert!(app.wb.sheet(0).get(0, 0).is_none() && app.wb.sheet(0).get(0, 1).is_none());
    }
    #[test]
    fn nonlinear_solver_mixed_integer_binary_search_and_rechecks_inputs() {
        let _env = crate::test_env::TestEnv::new("nonlinear-solver-mixed");
        let mut wb = Workbook::new_blank();
        formula(&mut wb, 0, 2, "=(A1-3.7)^2+(B1-0.8)^2");
        let answer = solve(
            wb.clone(),
            0,
            model("C1", "A1:B1", "A1 = int\nA1 <= 15\nB1 = bin", Mode::Min),
        )
        .unwrap();
        assert!(!answer.optimal);
        assert_eq!(answer.values, vec![((0, 0), 4.), ((0, 1), 1.)]);
        let mut m = model("C1", "A1:B1", "A1 <= 10\nB1 <= 2", Mode::Min);
        m.method = Method::Evolutionary;
        assert!(solve(wb.clone(), 0, m).unwrap().target < 1e-6);
        assert!(wb.sheet(0).get(0, 0).is_none());
    }
}
