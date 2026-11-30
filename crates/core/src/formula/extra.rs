//! 第二批函数：统计分布、工程、高级财务、数据库、杂项。
//! 由 `functions::call` 在未命中时转入，命中返回 Some。

use super::dist;
use super::functions::{
    arg, current_date_system, date_to_serial_in, first_numbers, flatten_values, int_arg,
    match_criteria, num, numbers, opt_num, r, range_dims, range_get, serial_to_date_in, text,
};
use super::{Arg, ErrKind, FValue};
use crate::model::DateSystem;
use std::sync::{Arc, LazyLock, RwLock};

type CompiledRegex = Result<Arc<regex::Regex>, ErrKind>;

static REGEX_CACHE: LazyLock<RwLock<std::collections::HashMap<String, CompiledRegex>>> =
    LazyLock::new(|| RwLock::new(std::collections::HashMap::new()));

thread_local! {
    static LAST_REGEX: std::cell::RefCell<Option<(String, CompiledRegex)>> =
        const { std::cell::RefCell::new(None) };
}

fn cached_regex(pat: &str) -> CompiledRegex {
    if pat.len() > 2048 {
        return regex::Regex::new(pat).map(Arc::new).map_err(|_| ErrKind::Value);
    }
    LAST_REGEX.with(|slot| {
        if let Some((last_pat, res)) = slot.borrow().as_ref()
            && last_pat == pat
        {
            return res.clone();
        }
        if let Some(res) = REGEX_CACHE.read().unwrap().get(pat).cloned() {
            *slot.borrow_mut() = Some((pat.to_owned(), res.clone()));
            return res;
        }
        let compiled = regex::Regex::new(pat).map(Arc::new).map_err(|_| ErrKind::Value);
        {
            let mut map = REGEX_CACHE.write().unwrap();
            if map.len() >= 256 {
                map.clear();
            }
            map.insert(pat.to_owned(), compiled.clone());
        }
        *slot.borrow_mut() = Some((pat.to_owned(), compiled.clone()));
        compiled
    })
}

/// 双参数分布的统一入口：Excel 的 cumulative 是第三个参数
fn cum(args: &[Arg], i: usize) -> Result<bool, ErrKind> {
    match args.get(i) {
        None => Ok(true),
        Some(a) => match a.first() {
            FValue::Empty => Ok(true),
            v => v.to_bool(),
        },
    }
}

fn check_p(p: f64) -> Result<f64, ErrKind> {
    if !(0.0..=1.0).contains(&p) {
        Err(ErrKind::Num)
    } else {
        Ok(p)
    }
}

pub fn call_extra(name: &str, args: &[Arg]) -> Option<FValue> {
    call_extra_in(current_date_system(), name, args)
}

pub(crate) fn call_extra_in(sys: DateSystem, name: &str, args: &[Arg]) -> Option<FValue> {
    let v = match name {
        // ============================ 统计分布
        "NORM.DIST" | "NORMDIST" => r(|| {
            let x = num(args, 0)?;
            let mean = num(args, 1)?;
            let sd = num(args, 2)?;
            if sd <= 0.0 {
                return Err(ErrKind::Num);
            }
            let z = (x - mean) / sd;
            Ok(FValue::number(if cum(args, 3)? {
                dist::norm_cdf(z)
            } else {
                dist::norm_pdf(z) / sd
            }))
        }),
        "NORM.S.DIST" | "NORMSDIST" => r(|| {
            let z = num(args, 0)?;
            Ok(FValue::number(if cum(args, 1)? {
                dist::norm_cdf(z)
            } else {
                dist::norm_pdf(z)
            }))
        }),
        "NORM.INV" | "NORMINV" => r(|| {
            let p = check_p(num(args, 0)?)?;
            let mean = num(args, 1)?;
            let sd = num(args, 2)?;
            if sd <= 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(mean + sd * dist::norm_inv(p)))
        }),
        "NORM.S.INV" | "NORMSINV" => r(|| {
            let p = check_p(num(args, 0)?)?;
            Ok(FValue::number(dist::norm_inv(p)))
        }),
        "LOGNORM.DIST" | "LOGNORMDIST" => r(|| {
            let x = num(args, 0)?;
            let mean = num(args, 1)?;
            let sd = num(args, 2)?;
            if x <= 0.0 || sd <= 0.0 {
                return Err(ErrKind::Num);
            }
            let z = (x.ln() - mean) / sd;
            Ok(FValue::number(if cum(args, 3)? {
                dist::norm_cdf(z)
            } else {
                dist::norm_pdf(z) / (x * sd)
            }))
        }),
        "LOGNORM.INV" | "LOGINV" => r(|| {
            let p = check_p(num(args, 0)?)?;
            let mean = num(args, 1)?;
            let sd = num(args, 2)?;
            if sd <= 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number((mean + sd * dist::norm_inv(p)).exp()))
        }),
        "EXPON.DIST" | "EXPONDIST" => r(|| {
            let x = num(args, 0)?;
            let lambda = num(args, 1)?;
            if x < 0.0 || lambda <= 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(if cum(args, 2)? {
                1.0 - (-lambda * x).exp()
            } else {
                lambda * (-lambda * x).exp()
            }))
        }),
        "POISSON.DIST" | "POISSON" => r(|| {
            let x = num(args, 0)?.floor();
            let mean = num(args, 1)?;
            if x < 0.0 || mean < 0.0 {
                return Err(ErrKind::Num);
            }
            let pmf = (-mean + x * mean.ln() - dist::gamma_ln(x + 1.0)).exp();
            Ok(FValue::number(if cum(args, 2)? {
                1.0 - dist::gamma_p(x + 1.0, mean)
            } else {
                pmf
            }))
        }),
        "BINOM.DIST" | "BINOMDIST" => r(|| {
            let k = num(args, 0)?.floor();
            let n = num(args, 1)?.floor();
            let p = check_p(num(args, 2)?)?;
            if k < 0.0 || n < 0.0 || k > n {
                return Err(ErrKind::Num);
            }
            let ln_c = dist::gamma_ln(n + 1.0) - dist::gamma_ln(k + 1.0) - dist::gamma_ln(n - k + 1.0);
            let pmf = (ln_c + k * p.ln() + (n - k) * (1.0 - p).ln()).exp();
            Ok(FValue::number(if cum(args, 3)? {
                dist::ibeta(n - k, k + 1.0, 1.0 - p)
            } else {
                pmf
            }))
        }),
        "BINOM.INV" | "CRITBINOM" => r(|| {
            let n = num(args, 0)?.floor();
            let p = check_p(num(args, 1)?)?;
            let alpha = check_p(num(args, 2)?)?;
            let mut k = 0.0;
            while k <= n {
                let cdf = dist::ibeta(n - k, k + 1.0, 1.0 - p);
                if cdf >= alpha {
                    return Ok(FValue::number(k));
                }
                k += 1.0;
            }
            Ok(FValue::number(n))
        }),
        "NEGBINOM.DIST" | "NEGBINOMDIST" => r(|| {
            let f = num(args, 0)?.floor();
            let s = num(args, 1)?.floor();
            let p = check_p(num(args, 2)?)?;
            if f < 0.0 || s < 1.0 {
                return Err(ErrKind::Num);
            }
            let ln_c = dist::gamma_ln(f + s) - dist::gamma_ln(f + 1.0) - dist::gamma_ln(s);
            let pmf = (ln_c + s * p.ln() + f * (1.0 - p).ln()).exp();
            Ok(FValue::number(if cum(args, 3)? {
                dist::ibeta(s, f + 1.0, p)
            } else {
                pmf
            }))
        }),
        "HYPGEOM.DIST" | "HYPGEOMDIST" => r(|| {
            let x = num(args, 0)?.floor();
            let n = num(args, 1)?.floor();
            let k = num(args, 2)?.floor();
            let big = num(args, 3)?.floor();
            if x < 0.0 || x > n || k > big {
                return Err(ErrKind::Num);
            }
            let ln_c = |a: f64, b: f64| dist::gamma_ln(a + 1.0) - dist::gamma_ln(b + 1.0) - dist::gamma_ln(a - b + 1.0);
            let pmf = (ln_c(k, x) + ln_c(big - k, n - x) - ln_c(big, n)).exp();
            if !cum(args, 4)? {
                return Ok(FValue::number(pmf));
            }
            let mut s = 0.0;
            let mut i = x;
            while i >= 0.0 && i >= n - (big - k) {
                s += (ln_c(k, i) + ln_c(big - k, n - i) - ln_c(big, n)).exp();
                i -= 1.0;
            }
            Ok(FValue::number(s.min(1.0)))
        }),
        "GAMMA.DIST" | "GAMMADIST" => r(|| {
            let x = num(args, 0)?;
            let a = num(args, 1)?;
            let b = num(args, 2)?;
            if x < 0.0 || a <= 0.0 || b <= 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(if cum(args, 3)? {
                dist::gamma_p(a, x / b)
            } else {
                dist::gamma_pdf(x / b, a) / b
            }))
        }),
        "GAMMA.INV" | "GAMMAINV" => r(|| {
            let p = check_p(num(args, 0)?)?;
            let a = num(args, 1)?;
            let b = num(args, 2)?;
            if a <= 0.0 || b <= 0.0 {
                return Err(ErrKind::Num);
            }
            let hi = (a + 10.0 * a.sqrt() + 10.0) * 4.0;
            let x = dist::invert(|t| dist::gamma_p(a, t), p, 0.0, hi.max(10.0));
            Ok(FValue::number(x * b))
        }),
        "GAMMALN" | "GAMMALN.PRECISE" => r(|| {
            let x = num(args, 0)?;
            if x <= 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(dist::gamma_ln(x)))
        }),
        "BETA.DIST" | "BETADIST" => r(|| {
            let x = num(args, 0)?;
            let a = num(args, 1)?;
            let b = num(args, 2)?;
            if a <= 0.0 || b <= 0.0 || x < 0.0 || x > 1.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(if cum(args, 3)? {
                dist::ibeta(a, b, x)
            } else {
                dist::beta_pdf(x, a, b)
            }))
        }),
        "BETA.INV" | "BETAINV" => r(|| {
            let p = check_p(num(args, 0)?)?;
            let a = num(args, 1)?;
            let b = num(args, 2)?;
            if a <= 0.0 || b <= 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(dist::invert(|t| dist::ibeta(a, b, t), p, 0.0, 1.0)))
        }),
        "CHISQ.DIST" => r(|| {
            let x = num(args, 0)?;
            let df = num(args, 1)?;
            if x < 0.0 || df < 1.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(if cum(args, 2)? {
                dist::chisq_cdf(x, df)
            } else {
                dist::chisq_pdf(x, df)
            }))
        }),
        "CHISQ.DIST.RT" | "CHIDIST" => r(|| {
            let x = num(args, 0)?;
            let df = num(args, 1)?;
            if x < 0.0 || df < 1.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(1.0 - dist::chisq_cdf(x, df)))
        }),
        "CHISQ.INV" => r(|| {
            let p = check_p(num(args, 0)?)?;
            let df = num(args, 1)?;
            Ok(FValue::number(dist::invert(|t| dist::chisq_cdf(t, df), p, 0.0, df * 20.0 + 100.0)))
        }),
        "CHISQ.INV.RT" | "CHIINV" => r(|| {
            let p = check_p(num(args, 0)?)?;
            let df = num(args, 1)?;
            Ok(FValue::number(dist::invert(
                |t| 1.0 - dist::chisq_cdf(t, df),
                p,
                0.0,
                df * 20.0 + 100.0,
            )))
        }),
        "T.DIST" => r(|| {
            let t = num(args, 0)?;
            let df = num(args, 1)?;
            if df < 1.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(if cum(args, 2)? {
                dist::t_cdf(t, df)
            } else {
                dist::t_pdf(t, df)
            }))
        }),
        "T.DIST.RT" => r(|| {
            let t = num(args, 0)?;
            let df = num(args, 1)?;
            Ok(FValue::number(1.0 - dist::t_cdf(t, df)))
        }),
        "T.DIST.2T" => r(|| {
            let t = num(args, 0)?.abs();
            let df = num(args, 1)?;
            Ok(FValue::number(2.0 * (1.0 - dist::t_cdf(t, df))))
        }),
        "T.INV" => r(|| {
            let p = check_p(num(args, 0)?)?;
            let df = num(args, 1)?;
            Ok(FValue::number(dist::invert(|t| dist::t_cdf(t, df), p, -1e4, 1e4)))
        }),
        "T.INV.2T" | "TINV" => r(|| {
            let p = check_p(num(args, 0)?)?;
            let df = num(args, 1)?;
            let target = 1.0 - p / 2.0;
            Ok(FValue::number(dist::invert(|t| dist::t_cdf(t, df), target, -1e4, 1e4)))
        }),
        "F.DIST" => r(|| {
            let x = num(args, 0)?;
            let d1 = num(args, 1)?;
            let d2 = num(args, 2)?;
            if x < 0.0 || d1 < 1.0 || d2 < 1.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(if cum(args, 3)? {
                dist::f_cdf(x, d1, d2)
            } else {
                dist::f_pdf(x, d1, d2)
            }))
        }),
        "F.DIST.RT" | "FDIST" => r(|| {
            let x = num(args, 0)?;
            let d1 = num(args, 1)?;
            let d2 = num(args, 2)?;
            Ok(FValue::number(1.0 - dist::f_cdf(x, d1, d2)))
        }),
        "F.INV" => r(|| {
            let p = check_p(num(args, 0)?)?;
            let d1 = num(args, 1)?;
            let d2 = num(args, 2)?;
            Ok(FValue::number(dist::invert(|t| dist::f_cdf(t, d1, d2), p, 0.0, 1e5)))
        }),
        "F.INV.RT" | "FINV" => r(|| {
            let p = check_p(num(args, 0)?)?;
            let d1 = num(args, 1)?;
            let d2 = num(args, 2)?;
            Ok(FValue::number(dist::invert(
                |t| 1.0 - dist::f_cdf(t, d1, d2),
                p,
                0.0,
                1e5,
            )))
        }),
        "WEIBULL.DIST" | "WEIBULL" => r(|| {
            let x = num(args, 0)?;
            let alpha = num(args, 1)?;
            let beta = num(args, 2)?;
            if x < 0.0 || alpha <= 0.0 || beta <= 0.0 {
                return Err(ErrKind::Num);
            }
            let z = (x / beta).powf(alpha);
            Ok(FValue::number(if cum(args, 3)? {
                1.0 - (-z).exp()
            } else {
                alpha / beta * (x / beta).powf(alpha - 1.0) * (-z).exp()
            }))
        }),
        "CONFIDENCE.NORM" | "CONFIDENCE" => r(|| {
            let alpha = check_p(num(args, 0)?)?;
            let sd = num(args, 1)?;
            let n = num(args, 2)?;
            if sd <= 0.0 || n < 1.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(dist::norm_inv(1.0 - alpha / 2.0) * sd / n.sqrt()))
        }),
        "CONFIDENCE.T" => r(|| {
            let alpha = check_p(num(args, 0)?)?;
            let sd = num(args, 1)?;
            let n = num(args, 2)?;
            if sd <= 0.0 || n < 2.0 {
                return Err(ErrKind::Num);
            }
            let t = dist::invert(|t| dist::t_cdf(t, n - 1.0), 1.0 - alpha / 2.0, -1e4, 1e4);
            Ok(FValue::number(t * sd / n.sqrt()))
        }),
        "STANDARDIZE" => r(|| {
            let x = num(args, 0)?;
            let mean = num(args, 1)?;
            let sd = num(args, 2)?;
            if sd <= 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number((x - mean) / sd))
        }),
        "FISHER" => r(|| {
            let x = num(args, 0)?;
            if x <= -1.0 || x >= 1.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(0.5 * ((1.0 + x) / (1.0 - x)).ln()))
        }),
        "FISHERINV" => r(|| {
            let y = num(args, 0)?;
            let e = (2.0 * y).exp();
            Ok(FValue::number((e - 1.0) / (e + 1.0)))
        }),
        "SKEW" | "SKEW.P" => r(|| {
            let v = numbers(args, 0)?;
            let n = v.len() as f64;
            if n < 3.0 && name == "SKEW" || n < 1.0 {
                return Err(ErrKind::Div0);
            }
            let m = v.iter().sum::<f64>() / n;
            let denom = if name == "SKEW" { n - 1.0 } else { n };
            let s = (v.iter().map(|x| (x - m).powi(2)).sum::<f64>() / denom).sqrt();
            if s == 0.0 {
                return Err(ErrKind::Div0);
            }
            let sum3 = v.iter().map(|x| ((x - m) / s).powi(3)).sum::<f64>();
            Ok(FValue::number(if name == "SKEW" {
                n / ((n - 1.0) * (n - 2.0)) * sum3
            } else {
                sum3 / n
            }))
        }),
        "KURT" => r(|| {
            let v = numbers(args, 0)?;
            let n = v.len() as f64;
            if n < 4.0 {
                return Err(ErrKind::Div0);
            }
            let m = v.iter().sum::<f64>() / n;
            let s = (v.iter().map(|x| (x - m).powi(2)).sum::<f64>() / (n - 1.0)).sqrt();
            if s == 0.0 {
                return Err(ErrKind::Div0);
            }
            let sum4 = v.iter().map(|x| ((x - m) / s).powi(4)).sum::<f64>();
            Ok(FValue::number(
                n * (n + 1.0) / ((n - 1.0) * (n - 2.0) * (n - 3.0)) * sum4
                    - 3.0 * (n - 1.0).powi(2) / ((n - 2.0) * (n - 3.0)),
            ))
        }),
        "MINIFS" | "MAXIFS" => r(|| {
            let target = args.first().ok_or(ErrKind::Value)?.slice();
            let pairs = super::functions::criteria_pairs(&args[1..], range_dims(&args[0]))?;
            let mut best: Option<f64> = None;
            for (i, v) in target.iter().enumerate() {
                if !pairs.iter().all(|(rg, c)| rg.get(i).is_some_and(|x| c.matches(x))) {
                    continue;
                }
                match v {
                    FValue::Error(e) => return Err(*e),
                    FValue::Number(n) => {
                        best = Some(match best {
                            None => *n,
                            Some(b) => {
                                if name == "MINIFS" {
                                    b.min(*n)
                                } else {
                                    b.max(*n)
                                }
                            }
                        });
                    }
                    _ => {}
                }
            }
            match best {
                Some(b) => Ok(FValue::number(b)),
                None => Ok(FValue::number(0.0)),
            }
        }),
        "TRIMMEAN" => r(|| {
            let mut v = first_numbers(args)?;
            let p = check_p(num(args, 1)?)?;
            if v.is_empty() {
                return Err(ErrKind::Num);
            }
            v.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let drop_n = ((v.len() as f64 * p) / 2.0).floor() as usize;
            let slice = &v[drop_n..v.len() - drop_n];
            Ok(FValue::number(slice.iter().sum::<f64>() / slice.len() as f64))
        }),
        "Z.TEST" | "ZTEST" => r(|| {
            let v = first_numbers(args)?;
            let x = num(args, 1)?;
            let sigma = opt_num(args, 2, 0.0)?;
            let n = v.len() as f64;
            if n < 1.0 {
                return Err(ErrKind::Div0);
            }
            let mean = v.iter().sum::<f64>() / n;
            let s = if sigma > 0.0 {
                sigma
            } else {
                super::functions::std_dev(&v, true)?
            };
            Ok(FValue::number(1.0 - dist::norm_cdf((mean - x) / (s / n.sqrt()))))
        }),

        // ============================ 工程
        "BIN2DEC" | "BIN2HEX" | "BIN2OCT" | "OCT2DEC" | "OCT2HEX" | "OCT2BIN" | "HEX2DEC"
        | "HEX2BIN" | "HEX2OCT" | "DEC2BIN" | "DEC2HEX" | "DEC2OCT" => {
            r(|| base_convert(name, args))
        }
        "BITAND" => r(|| {
            let a = num(args, 0)? as i64;
            let b = num(args, 1)? as i64;
            if a < 0 || b < 0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number((a & b) as f64))
        }),
        "BITOR" => r(|| {
            let a = num(args, 0)? as i64;
            let b = num(args, 1)? as i64;
            if a < 0 || b < 0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number((a | b) as f64))
        }),
        "BITXOR" => r(|| {
            let a = num(args, 0)? as i64;
            let b = num(args, 1)? as i64;
            if a < 0 || b < 0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number((a ^ b) as f64))
        }),
        "BITLSHIFT" => r(|| {
            let a = num(args, 0)? as i64;
            let s = int_arg(args, 1)?;
            if a < 0 || s.abs() > 53 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(if s >= 0 {
                (a << s) as f64
            } else {
                (a >> (-s)) as f64
            }))
        }),
        "BITRSHIFT" => r(|| {
            let a = num(args, 0)? as i64;
            let s = int_arg(args, 1)?;
            if a < 0 || s.abs() > 53 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(if s >= 0 {
                (a >> s) as f64
            } else {
                (a << (-s)) as f64
            }))
        }),
        "DELTA" => r(|| {
            let a = num(args, 0)?;
            let b = opt_num(args, 1, 0.0)?;
            Ok(FValue::number(if (a - b).abs() < f64::EPSILON { 1.0 } else { 0.0 }))
        }),
        "GESTEP" => r(|| {
            let a = num(args, 0)?;
            let step = opt_num(args, 1, 0.0)?;
            Ok(FValue::number(if a >= step { 1.0 } else { 0.0 }))
        }),
        "ERF" | "ERF.PRECISE" => r(|| {
            let lo = num(args, 0)?;
            Ok(FValue::number(match args.len() {
                0 | 1 => dist::erf(lo),
                _ => {
                    let hi = num(args, 1)?;
                    dist::erf(hi) - dist::erf(lo)
                }
            }))
        }),
        "ERFC" | "ERFC.PRECISE" => r(|| Ok(FValue::number(dist::erfc(num(args, 0)?)))),
        "COMPLEX" | "IMREAL" | "IMAGINARY" | "IMABS" | "IMARGUMENT" | "IMCONJUGATE" | "IMADD"
        | "IMSUB" | "IMMUL" | "IMDIV" | "IMPOWER" | "IMSQRT" | "IMEXP" | "IMLN" | "IMLOG10"
        | "IMLOG2" | "IMSIN" | "IMCOS" | "IMTAN" | "IMSUM" | "IMPRODUCT" => {
            r(|| complex_fn(name, args))
        }
        "BASE" => r(|| {
            let n = num(args, 0)?.floor() as u64;
            let radix = int_arg(args, 1)?;
            if !(2..=36).contains(&radix) {
                return Err(ErrKind::Num);
            }
            Ok(FValue::Text(to_radix(n, radix as u32).into()))
        }),
        "DECIMAL" => r(|| {
            let s = text(args, 0)?;
            let radix = int_arg(args, 1)?;
            if !(2..=36).contains(&radix) {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(from_radix(&s, radix as u32)? as f64))
        }),

        // ============================ 高级财务
        "IRR" => r(|| {
            let flows = args.first().ok_or(ErrKind::Value)?.numbers()?;
            let guess = opt_num(args, 1, 0.1)?;
            let has_pos = flows.iter().any(|&v| v > 0.0);
            let has_neg = flows.iter().any(|&v| v < 0.0);
            if !has_pos || !has_neg {
                return Err(ErrKind::Num);
            }
            let f = |rate: f64| -> f64 {
                flows
                    .iter()
                    .enumerate()
                    .map(|(i, v)| v / (1.0 + rate).powi(i as i32))
                    .sum()
            };
            let df = |rate: f64| -> f64 {
                flows
                    .iter()
                    .enumerate()
                    .skip(1)
                    .map(|(i, v)| -(i as f64) * v / (1.0 + rate).powi(i as i32 + 1))
                    .sum()
            };
            solve_financial_root(f, df, guess).map(FValue::number)
        }),
        "MIRR" => r(|| {
            let flows = args.first().ok_or(ErrKind::Value)?.numbers()?;
            let fin = num(args, 1)?;
            let reinv = num(args, 2)?;
            let n = flows.len() as f64;
            if n < 2.0 {
                return Err(ErrKind::Div0);
            }
            let mut pv_neg = 0.0;
            let mut fv_pos = 0.0;
            for (i, v) in flows.iter().enumerate() {
                if *v < 0.0 {
                    pv_neg += v / (1.0 + fin).powi(i as i32);
                } else {
                    fv_pos += v * (1.0 + reinv).powf(n - 1.0 - i as f64);
                }
            }
            if pv_neg == 0.0 {
                return Err(ErrKind::Div0);
            }
            Ok(FValue::number((-fv_pos / pv_neg).powf(1.0 / (n - 1.0)) - 1.0))
        }),
        "XNPV" => r(|| {
            let rate = num(args, 0)?;
            let flows = args.get(1).ok_or(ErrKind::Value)?.numbers()?;
            let dates = args.get(2).ok_or(ErrKind::Value)?.numbers()?;
            if flows.len() != dates.len() || flows.is_empty() {
                return Err(ErrKind::Num);
            }
            let d0 = dates[0];
            let mut s = 0.0;
            for i in 0..flows.len() {
                s += flows[i] / (1.0 + rate).powf((dates[i] - d0) / 365.0);
            }
            Ok(FValue::number(s))
        }),
        "XIRR" => r(|| {
            let flows = args.get(0).ok_or(ErrKind::Value)?.numbers()?;
            let dates = args.get(1).ok_or(ErrKind::Value)?.numbers()?;
            let guess = opt_num(args, 2, 0.1)?;
            if flows.len() != dates.len() || flows.is_empty() {
                return Err(ErrKind::Num);
            }
            let has_pos = flows.iter().any(|&v| v > 0.0);
            let has_neg = flows.iter().any(|&v| v < 0.0);
            if !has_pos || !has_neg {
                return Err(ErrKind::Num);
            }
            let d0 = dates[0];
            let f = |rate: f64| -> f64 {
                flows
                    .iter()
                    .enumerate()
                    .map(|(i, v)| v / (1.0 + rate).powf((dates[i] - d0) / 365.0))
                    .sum()
            };
            let df = |rate: f64| -> f64 {
                flows
                    .iter()
                    .enumerate()
                    .map(|(i, v)| {
                        let t = (dates[i] - d0) / 365.0;
                        -t * v / (1.0 + rate).powf(t + 1.0)
                    })
                    .sum()
            };
            solve_financial_root(f, df, guess).map(FValue::number)
        }),
        "RATE" => r(|| {
            let nper = num(args, 0)?;
            let pmt_v = num(args, 1)?;
            let pv = num(args, 2)?;
            let fv_ = opt_num(args, 3, 0.0)?;
            let t = opt_num(args, 4, 0.0)?;
            let guess = opt_num(args, 5, 0.1)?;
            if nper <= 0.0 {
                return Err(ErrKind::Num);
            }
            let f = |rate: f64| -> f64 {
                if rate.abs() < 1e-12 {
                    return pv + pmt_v * nper + fv_;
                }
                let p = (1.0 + rate).powf(nper);
                pv * p + pmt_v * (1.0 + rate * t) * (p - 1.0) / rate + fv_
            };
            let df = |rate: f64| -> f64 {
                let h = 1e-7;
                (f(rate + h) - f(rate - h)) / (2.0 * h)
            };
            solve_financial_root(f, df, guess).map(FValue::number)
        }),
        "EFFECT" => r(|| {
            let nominal = num(args, 0)?;
            let n = int_arg(args, 1)?;
            if nominal <= 0.0 || n < 1 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number((1.0 + nominal / n as f64).powi(n as i32) - 1.0))
        }),
        "NOMINAL" => r(|| {
            let effect = num(args, 0)?;
            let n = int_arg(args, 1)?;
            if effect <= 0.0 || n < 1 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(n as f64 * ((1.0 + effect).powf(1.0 / n as f64) - 1.0)))
        }),
        "DDB" => r(|| {
            let cost = num(args, 0)?;
            let salvage = num(args, 1)?;
            let life = num(args, 2)?;
            let period = num(args, 3)?;
            let factor = opt_num(args, 4, 2.0)?;
            if life <= 0.0 || period <= 0.0 {
                return Err(ErrKind::Num);
            }
            let rate = (factor / life).min(1.0);
            let mut book = cost;
            let mut dep = 0.0;
            for p in 1..=(period.floor() as i64) {
                dep = (book * rate).min(book - salvage).max(0.0);
                if p as f64 == period.floor() {
                    break;
                }
                book -= dep;
            }
            Ok(FValue::number(dep))
        }),
        "DB" => r(|| {
            let cost = num(args, 0)?;
            let salvage = num(args, 1)?;
            let life = num(args, 2)?;
            let period = num(args, 3)?;
            let month = opt_num(args, 4, 12.0)?;
            if cost <= 0.0 || life <= 0.0 || period <= 0.0 {
                return Err(ErrKind::Num);
            }
            let rate = (1.0 - (salvage / cost).powf(1.0 / life)).round_to(3);
            let mut book = cost;
            let mut dep = 0.0;
            for p in 1..=(period.ceil() as i64) {
                dep = if p == 1 {
                    book * rate * month / 12.0
                } else if (p as f64) > life {
                    book * rate * (12.0 - month) / 12.0
                } else {
                    book * rate
                };
                if p as f64 >= period.ceil() {
                    break;
                }
                book -= dep;
            }
            Ok(FValue::number(dep))
        }),
        "CUMIPMT" | "CUMPRINC" => r(|| {
            let rate = num(args, 0)?;
            let nper = num(args, 1)?;
            let pv = num(args, 2)?;
            let start = num(args, 3)?;
            let end = num(args, 4)?;
            let timing = num(args, 5)?;
            if rate <= 0.0 || nper <= 0.0 || pv <= 0.0 || start < 1.0
                || end < start || end > nper || !matches!(timing, 0.0 | 1.0)
            {
                return Err(ErrKind::Num);
            }
            let first = start.ceil();
            let last = end.floor();
            if last < first { return Ok(FValue::number(0.0)); }
            let count = last - first + 1.0;
            let log_rate = rate.ln_1p();
            let annuity = -(-nper * log_rate).exp_m1();
            let pay = -pv * rate / (annuity * (1.0 + timing * rate));
            // Principal repayments form a geometric series. A payment made at
            // inception consists entirely of principal; subsequent periods lag by one.
            let at_inception = timing == 1.0 && first == 1.0;
            let accruing = if at_inception { count - 1.0 } else { count };
            let principal = if accruing == 0.0 { 0.0 } else {
                pv * ((last - timing - nper) * log_rate).exp()
                    * (-accruing * log_rate).exp_m1() / annuity
            };
            Ok(FValue::number(if name == "CUMIPMT" {
                accruing * pay - principal
            } else if at_inception {
                pay + principal
            } else {
                principal
            }))
        }),
        "PDURATION" => r(|| {
            let rate = num(args, 0)?;
            let pv = num(args, 1)?;
            let fv_ = num(args, 2)?;
            if rate <= 0.0 || pv <= 0.0 || fv_ <= 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(((fv_ / pv).ln()) / ((1.0 + rate).ln())))
        }),
        "RRI" => r(|| {
            let nper = num(args, 0)?;
            let pv = num(args, 1)?;
            let fv_ = num(args, 2)?;
            if nper <= 0.0 || pv <= 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number((fv_ / pv).powf(1.0 / nper) - 1.0))
        }),
        "FVSCHEDULE" => r(|| {
            let principal = num(args, 0)?;
            let rates = args.get(1).ok_or(ErrKind::Value)?.numbers()?;
            let mut v = principal;
            for r_ in rates {
                v *= 1.0 + r_;
            }
            Ok(FValue::number(v))
        }),
        "DOLLARDE" => r(|| {
            let frac = num(args, 0)?;
            let denom = int_arg(args, 1)?;
            if denom < 0 {
                return Err(ErrKind::Num);
            }
            if denom == 0 {
                return Err(ErrKind::Div0);
            }
            let int_part = frac.trunc();
            let frac_part = frac - int_part;
            let base = 10f64.powi((denom as f64).log10().ceil().max(1.0) as i32);
            Ok(FValue::number(int_part + frac_part * base / denom as f64))
        }),
        "DOLLARFR" => r(|| {
            let dec = num(args, 0)?;
            let denom = int_arg(args, 1)?;
            if denom < 0 {
                return Err(ErrKind::Num);
            }
            if denom == 0 {
                return Err(ErrKind::Div0);
            }
            let int_part = dec.trunc();
            let frac_part = dec - int_part;
            let base = 10f64.powi((denom as f64).log10().ceil().max(1.0) as i32);
            Ok(FValue::number(int_part + frac_part * denom as f64 / base))
        }),

        // ============================ 数据库函数
        "DSUM" | "DAVERAGE" | "DCOUNT" | "DCOUNTA" | "DGET" | "DMAX" | "DMIN" | "DPRODUCT"
        | "DSTDEV" | "DSTDEVP" | "DVAR" | "DVARP" => r(|| database_fn(name, args)),

        // ============================ 杂项数学 / 文本
        "CEILING.PRECISE" | "ISO.CEILING" => r(|| {
            let n = num(args, 0)?;
            let s = opt_num(args, 1, 1.0)?.abs();
            if s == 0.0 {
                return Ok(FValue::number(0.0));
            }
            Ok(FValue::number((n / s).ceil() * s))
        }),
        "FLOOR.PRECISE" => r(|| {
            let n = num(args, 0)?;
            let s = opt_num(args, 1, 1.0)?.abs();
            if s == 0.0 {
                return Ok(FValue::number(0.0));
            }
            Ok(FValue::number((n / s).floor() * s))
        }),
        "SUMX2MY2" | "SUMX2PY2" | "SUMXMY2" => r(|| {
            let x = args.first().ok_or(ErrKind::Value)?.numbers()?;
            let y = args.get(1).ok_or(ErrKind::Value)?.numbers()?;
            let n = x.len().min(y.len());
            let mut s = 0.0;
            for i in 0..n {
                s += match name {
                    "SUMX2MY2" => x[i] * x[i] - y[i] * y[i],
                    "SUMX2PY2" => x[i] * x[i] + y[i] * y[i],
                    _ => (x[i] - y[i]).powi(2),
                };
            }
            Ok(FValue::number(s))
        }),
        "SERIESSUM" => r(|| {
            let x = num(args, 0)?;
            let n = num(args, 1)?;
            let m = num(args, 2)?;
            let coeffs = args.get(3).ok_or(ErrKind::Value)?.numbers()?;
            let mut s = 0.0;
            for (i, a) in coeffs.iter().enumerate() {
                s += a * x.powf(n + i as f64 * m);
            }
            Ok(FValue::number(s))
        }),
        "MULTINOMIAL" => r(|| {
            let v = numbers(args, 0)?;
            let total: f64 = v.iter().sum();
            let mut ln = dist::gamma_ln(total + 1.0);
            for x in v {
                ln -= dist::gamma_ln(x + 1.0);
            }
            Ok(FValue::number(ln.exp().round()))
        }),
        "FACTDOUBLE" => r(|| {
            let n = int_arg(args, 0)?;
            if n < -1 {
                return Err(ErrKind::Num);
            }
            let mut v = 1.0;
            let mut i = n;
            while i > 1 {
                v *= i as f64;
                i -= 2;
            }
            Ok(FValue::number(v))
        }),
        "COMBINA" => r(|| {
            let n = int_arg(args, 0)?;
            let k = int_arg(args, 1)?;
            if n < 0 || k < 0 {
                return Err(ErrKind::Num);
            }
            let nn = n + k - 1;
            let mut v = 1.0f64;
            for i in 0..k {
                v = v * (nn - i) as f64 / (i + 1) as f64;
            }
            Ok(FValue::number(v.round()))
        }),
        "PERMUT" => r(|| {
            let n = int_arg(args, 0)?;
            let k = int_arg(args, 1)?;
            if n < 0 || k < 0 || k > n {
                return Err(ErrKind::Num);
            }
            let mut v = 1.0;
            for i in 0..k {
                v *= (n - i) as f64;
            }
            Ok(FValue::number(v))
        }),
        "SEC" => r(|| Ok(FValue::number(1.0 / num(args, 0)?.cos()))),
        "CSC" => r(|| Ok(FValue::number(1.0 / num(args, 0)?.sin()))),
        "COT" => r(|| Ok(FValue::number(1.0 / num(args, 0)?.tan()))),
        "SECH" => r(|| Ok(FValue::number(1.0 / num(args, 0)?.cosh()))),
        "CSCH" => r(|| Ok(FValue::number(1.0 / num(args, 0)?.sinh()))),
        "COTH" => r(|| Ok(FValue::number(1.0 / num(args, 0)?.tanh()))),
        "ACOT" => r(|| {
            let n = num(args, 0)?;
            Ok(FValue::number(std::f64::consts::FRAC_PI_2 - n.atan()))
        }),
        "ASINH" => r(|| Ok(FValue::number(num(args, 0)?.asinh()))),
        "ACOSH" => r(|| {
            let n = num(args, 0)?;
            if n < 1.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(n.acosh()))
        }),
        "ATANH" => r(|| {
            let n = num(args, 0)?;
            if n.abs() >= 1.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(n.atanh()))
        }),
        "TEXTBEFORE" | "TEXTAFTER" => r(|| {
            let s = text(args, 0)?;
            let delims: Vec<String> = {
                let d_arg = args.get(1).ok_or(ErrKind::Value)?;
                let mut out = Vec::new();
                for v in d_arg.slice() {
                    out.push(v.to_text()?);
                }
                if out.is_empty() {
                    return Err(ErrKind::Value);
                }
                out
            };
            let inst = match args.get(2) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => int_arg(args, 2)?,
                _ => 1,
            };
            if inst == 0 || (!s.is_empty() && inst > 0 && inst as usize > s.chars().count()) {
                return Err(ErrKind::Value);
            }
            if s.is_empty() && name == "TEXTBEFORE" {
                return Ok(FValue::Text("".into()));
            }
            let match_mode = match args.get(3) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => int_arg(args, 3)?,
                _ => 0,
            };
            let match_end = match args.get(4) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => int_arg(args, 4)?,
                _ => 0,
            };
            let fallback = |args: &[Arg]| -> Result<FValue, ErrKind> {
                if let Some(a) = args.get(5)
                    && !matches!(a, Arg::Val(FValue::Empty))
                {
                    Ok(a.first())
                } else {
                    Err(ErrKind::Na)
                }
            };
            if delims.iter().any(|d| d.is_empty()) {
                return Ok(FValue::Text(if (name == "TEXTBEFORE") == (inst > 0) {
                    "".into()
                } else {
                    s.into()
                }));
            }
            let ci = match_mode == 1;
            let matches = find_delim_matches(&s, &delims, ci);
            if inst > 0 {
                let k = inst as usize;
                if k <= matches.len() {
                    let (start, end) = matches[k - 1];
                    return Ok(FValue::Text(if name == "TEXTBEFORE" {
                        s[..start].into()
                    } else {
                        s[end..].into()
                    }));
                }
                if match_end == 1 && k == matches.len() + 1 {
                    return Ok(FValue::Text(if name == "TEXTBEFORE" {
                        s.into()
                    } else {
                        "".into()
                    }));
                }
                fallback(args)
            } else {
                let k = inst.unsigned_abs() as usize;
                if k <= matches.len() {
                    let (start, end) = matches[matches.len() - k];
                    return Ok(FValue::Text(if name == "TEXTBEFORE" {
                        s[..start].into()
                    } else {
                        s[end..].into()
                    }));
                }
                if match_end == 1 && k == matches.len() + 1 {
                    return Ok(FValue::Text(if name == "TEXTBEFORE" {
                        "".into()
                    } else {
                        s.into()
                    }));
                }
                fallback(args)
            }
        }),
        "UNICHAR" => r(|| {
            let n = int_arg(args, 0)?;
            let c = char::from_u32(n as u32).ok_or(ErrKind::Value)?;
            Ok(FValue::Text(c.to_string().into()))
        }),
        "UNICODE" => r(|| {
            let s = text(args, 0)?;
            let c = s.chars().next().ok_or(ErrKind::Value)?;
            Ok(FValue::number(c as u32 as f64))
        }),
        "ARRAYTOTEXT" | "VALUETOTEXT" => r(|| {
            let vals = flatten_values(args, 0);
            let parts: Vec<String> = vals.iter().map(|v| v.display()).collect();
            Ok(FValue::Text(parts.join(",").into()))
        }),
        "ROMAN" => r(|| {
            let n = int_arg(args, 0)?;
            if !(0..4000).contains(&n) {
                return Err(ErrKind::Value);
            }
            Ok(FValue::Text(to_roman(n as usize).into()))
        }),
        "ARABIC" => r(|| {
            let s = text(args, 0)?;
            Ok(FValue::number(from_roman(&s).ok_or(ErrKind::Value)? as f64))
        }),


        // ============================ 假设检验
        "T.TEST" | "TTEST" => r(|| {
            let a = first_numbers(args)?;
            let b = args.get(1).ok_or(ErrKind::Value)?.numbers()?;
            let tails = int_arg(args, 2)?.max(1);
            let kind = int_arg(args, 3)?.max(1);
            if tails != 1 && tails != 2 {
                return Err(ErrKind::Num);
            }
            let (t, df) = match kind {
                1 => {
                    if a.len() != b.len() || a.len() < 2 {
                        return Err(ErrKind::Num);
                    }
                    let d: Vec<f64> = a.iter().zip(b.iter()).map(|(x, y)| x - y).collect();
                    let n = d.len() as f64;
                    let m = d.iter().sum::<f64>() / n;
                    let var = d.iter().map(|x| (x - m).powi(2)).sum::<f64>() / (n - 1.0);
                    if var == 0.0 {
                        return Err(ErrKind::Div0);
                    }
                    (m / (var / n).sqrt(), n - 1.0)
                }
                2 | 3 => {
                    let n1 = a.len() as f64;
                    let n2 = b.len() as f64;
                    if n1 < 2.0 || n2 < 2.0 {
                        return Err(ErrKind::Num);
                    }
                    let m1 = a.iter().sum::<f64>() / n1;
                    let m2 = b.iter().sum::<f64>() / n2;
                    let v1 = a.iter().map(|x| (x - m1).powi(2)).sum::<f64>() / (n1 - 1.0);
                    let v2 = b.iter().map(|x| (x - m2).powi(2)).sum::<f64>() / (n2 - 1.0);
                    let se = (v1 / n1 + v2 / n2).sqrt();
                    if se == 0.0 {
                        return Err(ErrKind::Div0);
                    }
                    let t = (m1 - m2) / se;
                    let df = if kind == 2 {
                        n1 + n2 - 2.0
                    } else {
                        let num = (v1 / n1 + v2 / n2).powi(2);
                        let den = (v1 / n1).powi(2) / (n1 - 1.0) + (v2 / n2).powi(2) / (n2 - 1.0);
                        num / den
                    };
                    (t, df)
                }
                _ => return Err(ErrKind::Num),
            };
            let p = 1.0 - super::dist::t_cdf(t.abs(), df);
            Ok(FValue::number(if tails == 2 { 2.0 * p } else { p }))
        }),
        "F.TEST" | "FTEST" => r(|| {
            let a = first_numbers(args)?;
            let b = args.get(1).ok_or(ErrKind::Value)?.numbers()?;
            let v1 = super::functions::std_dev(&a, true)?.powi(2);
            let v2 = super::functions::std_dev(&b, true)?.powi(2);
            if v1 == 0.0 || v2 == 0.0 {
                return Err(ErrKind::Div0);
            }
            let (f, d1, d2) = if v1 >= v2 {
                (v1 / v2, (a.len() - 1) as f64, (b.len() - 1) as f64)
            } else {
                (v2 / v1, (b.len() - 1) as f64, (a.len() - 1) as f64)
            };
            let p = 1.0 - super::dist::f_cdf(f, d1, d2);
            Ok(FValue::number((2.0 * p).min(1.0)))
        }),
        "CHISQ.TEST" | "CHITEST" => r(|| {
            let (r1, c1, obs) = args.first().ok_or(ErrKind::Value)?.grid();
            let (r2, c2, exp) = args.get(1).ok_or(ErrKind::Value)?.grid();
            if r1 != r2 || c1 != c2 || r1 < 2 || c1 < 2 {
                return Err(ErrKind::Num);
            }
            let mut chi = 0.0;
            for i in 0..r1 * c1 {
                let o = obs[i].to_number()?;
                let e = exp[i].to_number()?;
                if e == 0.0 {
                    return Err(ErrKind::Div0);
                }
                chi += (o - e).powi(2) / e;
            }
            let df = ((r1 - 1) * (c1 - 1)) as f64;
            Ok(FValue::number(1.0 - super::dist::chisq_cdf(chi, df)))
        }),

        // ============================ 回归
        "RSQ" => r(|| {
            let y = first_numbers(args)?;
            let x = args.get(1).ok_or(ErrKind::Value)?.numbers()?;
            let r = pearson(&x, &y)?;
            Ok(FValue::number(r * r))
        }),
        "FORECAST" | "FORECAST.LINEAR" => r(|| {
            let x0 = num(args, 0)?;
            let y = args.get(1).ok_or(ErrKind::Value)?.numbers()?;
            let x = args.get(2).ok_or(ErrKind::Value)?.numbers()?;
            let (m, b) = linfit(&x, &y)?;
            Ok(FValue::number(m * x0 + b))
        }),
        "STEYX" => r(|| {
            let y = first_numbers(args)?;
            let x = args.get(1).ok_or(ErrKind::Value)?.numbers()?;
            let n = x.len().min(y.len());
            if n < 3 {
                return Err(ErrKind::Div0);
            }
            let (m, b) = linfit(&x[..n], &y[..n])?;
            let ss: f64 = (0..n).map(|i| (y[i] - (m * x[i] + b)).powi(2)).sum();
            Ok(FValue::number((ss / (n as f64 - 2.0)).sqrt()))
        }),
        "TREND" | "GROWTH" => r(|| {
            let log_mode = name == "GROWTH";
            let (yr, yc, y_raw) = args.first().ok_or(ErrKind::Value)?.grid_slice();
            let mut ys = Vec::with_capacity(y_raw.len());
            for v in y_raw.iter() {
                let n = v.to_number()?;
                if log_mode && n <= 0.0 {
                    return Err(ErrKind::Num);
                }
                ys.push(if log_mode { n.ln() } else { n });
            }
            let n = ys.len();
            if n == 0 {
                return Err(ErrKind::Value);
            }
            let horiz_y = yr == 1 && yc > 1;
            let with_const = match args.get(3) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => a.first().to_bool()?,
                _ => true,
            };
            let (xs_rows, k) = extract_ols_x(args.get(1), yr, yc, horiz_y)?;
            let fit = ols_fit(&ys, &xs_rows, k, with_const)?;
            let (new_rows, out_r, out_c) = match args.get(2) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => {
                    let (nr, nc, nd) = a.grid_slice();
                    if k == 1 {
                        let mut rows = Vec::with_capacity(nd.len());
                        for v in nd.iter() {
                            rows.push(vec![v.to_number()?]);
                        }
                        (rows, nr, nc)
                    } else if horiz_y {
                        if nr != k {
                            return Err(ErrKind::Ref);
                        }
                        let mut rows = Vec::with_capacity(nc);
                        for j in 0..nc {
                            let mut row = Vec::with_capacity(k);
                            for i in 0..k {
                                row.push(nd[i * nc + j].to_number()?);
                            }
                            rows.push(row);
                        }
                        (rows, 1, nc)
                    } else {
                        if nc != k {
                            return Err(ErrKind::Ref);
                        }
                        let mut rows = Vec::with_capacity(nr);
                        for i in 0..nr {
                            let mut row = Vec::with_capacity(k);
                            for j in 0..k {
                                row.push(nd[i * nc + j].to_number()?);
                            }
                            rows.push(row);
                        }
                        (rows, nr, 1)
                    }
                }
                _ => (xs_rows, yr, yc),
            };
            let mut out = Vec::with_capacity(new_rows.len());
            for xr in &new_rows {
                let mut pred = fit.intercept;
                for (j, &xv) in xr.iter().enumerate() {
                    pred += fit.slopes[j] * xv;
                }
                out.push(FValue::number(if log_mode { pred.exp() } else { pred }));
            }
            if out.len() == 1 {
                Ok(out.into_iter().next().unwrap())
            } else {
                Ok(FValue::Array(Arc::new(super::value::Array::new(
                    out_r.max(1),
                    out_c.max(1),
                    out,
                ))))
            }
        }),
        "LINEST" => r(|| {
            let (yr, yc, y_raw) = args.first().ok_or(ErrKind::Value)?.grid_slice();
            let mut ys = Vec::with_capacity(y_raw.len());
            for v in y_raw.iter() {
                ys.push(v.to_number()?);
            }
            if ys.is_empty() {
                return Err(ErrKind::Value);
            }
            let horiz_y = yr == 1 && yc > 1;
            let with_const = match args.get(2) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => a.first().to_bool()?,
                _ => true,
            };
            let stats = match args.get(3) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => a.first().to_bool()?,
                _ => false,
            };
            let (xs_rows, k) = extract_ols_x(args.get(1), yr, yc, horiz_y)?;
            let fit = ols_fit(&ys, &xs_rows, k, with_const)?;
            let cols = k + 1;
            // Excel 规则：斜率逆序输出 [m_k, ..., m_1, b]
            let mut row0 = Vec::with_capacity(cols);
            for j in (0..k).rev() {
                row0.push(FValue::number(fit.slopes[j]));
            }
            row0.push(FValue::number(fit.intercept));
            if !stats {
                return Ok(FValue::Array(Arc::new(super::value::Array::new(1, cols, row0))));
            }
            let mut data = Vec::with_capacity(5 * cols);
            data.extend(row0);
            // Row 1: 标准误 [se_k, ..., se_1, se_b]
            for j in (0..k).rev() {
                data.push(FValue::number(fit.se_slopes[j]));
            }
            data.push(if with_const {
                FValue::number(fit.se_intercept)
            } else {
                FValue::Error(ErrKind::Na)
            });
            // Row 2: [r2, sey, #N/A...]
            data.push(FValue::number(fit.r2));
            data.push(FValue::number(fit.sey));
            for _ in 2..cols {
                data.push(FValue::Error(ErrKind::Na));
            }
            // Row 3: [F, df, #N/A...]
            data.push(FValue::number(fit.f_stat));
            data.push(FValue::number(fit.df));
            for _ in 2..cols {
                data.push(FValue::Error(ErrKind::Na));
            }
            // Row 4: [ss_reg, ss_resid, #N/A...]
            data.push(FValue::number(fit.ss_reg));
            data.push(FValue::number(fit.ss_resid));
            for _ in 2..cols {
                data.push(FValue::Error(ErrKind::Na));
            }
            Ok(FValue::Array(Arc::new(super::value::Array::new(5, cols, data))))
        }),

        // ============================ 百分位 / 排名补充
        "PERCENTRANK" | "PERCENTRANK.INC" => r(|| {
            let mut v = first_numbers(args)?;
            let x = num(args, 1)?;
            v.sort_by(|a, b| a.partial_cmp(b).unwrap());
            if v.is_empty() || x < v[0] || x > *v.last().unwrap() {
                return Err(ErrKind::Na);
            }
            let pos = v.iter().position(|y| (*y - x).abs() < 1e-12);
            let frac = match pos {
                Some(i) => i as f64 / (v.len() - 1) as f64,
                None => {
                    let mut k = 0;
                    while k + 1 < v.len() && v[k + 1] < x {
                        k += 1;
                    }
                    let lo = v[k];
                    let hi = v[k + 1];
                    (k as f64 + (x - lo) / (hi - lo)) / (v.len() - 1) as f64
                }
            };
            Ok(FValue::number((frac * 1000.0).floor() / 1000.0))
        }),
        "PERCENTILE.EXC" => r(|| {
            let mut v = first_numbers(args)?;
            let p = check_p(num(args, 1)?)?;
            v.sort_by(|a, b| a.partial_cmp(b).unwrap());
            if p <= 0.0 || p >= 1.0 || v.is_empty() {
                return Err(ErrKind::Num);
            }
            let pos = p * (v.len() + 1) as f64 - 1.0;
            if pos < 0.0 || pos > (v.len() - 1) as f64 {
                return Err(ErrKind::Num);
            }
            let lo = pos.floor() as usize;
            let hi = pos.ceil() as usize;
            let frac = pos - lo as f64;
            Ok(FValue::number(v[lo] + (v[hi.min(v.len() - 1)] - v[lo]) * frac))
        }),
        "QUARTILE.EXC" => r(|| {
            let v = first_numbers(args)?;
            let q = int_arg(args, 1)?;
            if !(1..=3).contains(&q) || v.is_empty() {
                return Err(ErrKind::Num);
            }
            let mut sorted = v;
            sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let p = q as f64 / 4.0;
            let pos = p * (sorted.len() + 1) as f64 - 1.0;
            if pos < 0.0 || pos > (sorted.len() - 1) as f64 {
                return Err(ErrKind::Num);
            }
            let lo = pos.floor() as usize;
            let hi = pos.ceil() as usize;
            let frac = pos - lo as f64;
            Ok(FValue::number(sorted[lo] + (sorted[hi.min(sorted.len() - 1)] - sorted[lo]) * frac))
        }),
        "RANK.AVG" => r(|| {
            let x = num(args, 0)?;
            let v = args.get(1).ok_or(ErrKind::Value)?.numbers()?;
            let asc = opt_num(args, 2, 0.0)? != 0.0;
            let mut sorted = v.clone();
            sorted.sort_by(|a, b| if asc { a.partial_cmp(b).unwrap() } else { b.partial_cmp(a).unwrap() });
            let hits: Vec<usize> = sorted.iter().enumerate()
                .filter(|(_, y)| (**y - x).abs() < 1e-12)
                .map(|(i, _)| i + 1)
                .collect();
            if hits.is_empty() {
                return Err(ErrKind::Na);
            }
            let avg = hits.iter().sum::<usize>() as f64 / hits.len() as f64;
            Ok(FValue::number(avg))
        }),

        // ============================ 单位换算
        "CONVERT" => r(|| {
            let v = num(args, 0)?;
            let from = text(args, 1)?;
            let to = text(args, 2)?;
            convert_unit(v, &from, &to)
        }),

        // ============================ 财务补充
        "VDB" => r(|| {
            let cost = num(args, 0)?;
            let salvage = num(args, 1)?;
            let life = num(args, 2)?;
            let start = num(args, 3)?;
            let end = num(args, 4)?;
            let factor = opt_num(args, 5, 2.0)?;
            if cost <= 0.0 || life <= 0.0 || start < 0.0 || end < start {
                return Err(ErrKind::Num);
            }
            let rate = (factor / life).min(1.0);
            let mut book = cost;
            let mut total = 0.0;
            let mut period = 0.0f64;
            while period < end {
                let remaining_life = life - period;
                let straight = if remaining_life > 0.0 { (book - salvage) / remaining_life } else { 0.0 };
                let mut dep = (book * rate).min(book - salvage).max(0.0);
                if straight > dep {
                    dep = straight.max(0.0);
                }
                let frac_start = (start - period).max(0.0).min(1.0);
                let frac_end = (end - period).max(0.0).min(1.0);
                total += dep * (frac_end - frac_start);
                book -= dep;
                period += 1.0;
                if book <= salvage {
                    break;
                }
            }
            Ok(FValue::number(total))
        }),
        "DURATION" | "MDURATION" => r(|| {
            let settlement = num(args, 0)?.floor();
            let maturity = num(args, 1)?.floor();
            let coupon = num(args, 2)?;
            let yld = num(args, 3)?;
            let freq = int_arg(args, 4)?.max(1) as f64;
            let days = maturity - settlement;
            if days <= 0.0 {
                return Err(ErrKind::Num);
            }
            let n = (days / (365.0 / freq)).ceil().max(1.0);
            let c = coupon * 100.0 / freq;
            let y = yld / freq;
            let mut price = 0.0;
            let mut weighted = 0.0;
            for t in 1..=(n as i64) {
                let cf = c + if t as f64 == n { 100.0 } else { 0.0 };
                let pv = cf / (1.0 + y).powi(t as i32);
                price += pv;
                weighted += pv * (t as f64 / freq);
            }
            if price == 0.0 {
                return Err(ErrKind::Div0);
            }
            let dur = weighted / price;
            Ok(FValue::number(if name == "MDURATION" { dur / (1.0 + y) } else { dur }))
        }),
        "TBILLPRICE" => r(|| {
            let settlement = num(args, 0)?.floor();
            let maturity = num(args, 1)?.floor();
            let discount = num(args, 2)?;
            let days = maturity - settlement;
            if days <= 0.0 || days > 365.0 || discount <= 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(100.0 * (1.0 - discount * days / 360.0)))
        }),
        "TBILLYIELD" => r(|| {
            let settlement = num(args, 0)?.floor();
            let maturity = num(args, 1)?.floor();
            let price = num(args, 2)?;
            let days = maturity - settlement;
            if days <= 0.0 || price <= 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number((100.0 - price) / price * 360.0 / days))
        }),
        "TBILLEQ" => r(|| {
            let settlement = num(args, 0)?.floor();
            let maturity = num(args, 1)?.floor();
            let discount = num(args, 2)?;
            let days = maturity - settlement;
            if days <= 0.0 || days > 365.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(365.0 * discount / (360.0 - discount * days)))
        }),
        "AMORLINC" => r(|| {
            let cost = num(args, 0)?;
            let salvage = num(args, 3)?;
            let period = num(args, 4)?;
            let rate = num(args, 5)?;
            let first = cost * rate;
            if period == 0.0 {
                return Ok(FValue::number(first));
            }
            let depreciable = cost - salvage - first;
            let per_period = cost * rate;
            let n = (depreciable / per_period).ceil();
            Ok(FValue::number(if period <= n { per_period.min(cost - salvage) } else { 0.0 }))
        }),
        "AMORDEGRC" => r(|| {
            let cost = num(args, 0)?;
            let salvage = num(args, 3)?;
            let period = num(args, 4)?;
            let rate = num(args, 5)?;
            let life = 1.0 / rate;
            let coeff = if life < 3.0 { 1.0 } else if life < 5.0 { 1.5 } else if life <= 6.0 { 2.0 } else { 2.5 };
            let mut book = cost;
            let mut dep = 0.0;
            for p in 0..=(period as i64) {
                dep = (book * rate * coeff).min(book - salvage).max(0.0);
                if p as f64 == period {
                    break;
                }
                book -= dep;
            }
            Ok(FValue::number(dep))
        }),


        // ============================ 条件聚合补充
        "AVERAGEIFS" => r(|| {
            let avg = args.first().ok_or(ErrKind::Value)?.slice();
            let pairs = super::functions::criteria_pairs(&args[1..], range_dims(&args[0]))?;
            let len = pairs.iter().map(|(r, _)| r.len()).min().unwrap_or(0).min(avg.len());
            let mut sum = 0.0;
            let mut n = 0;
            for i in 0..len {
                if pairs.iter().all(|(rg, c)| rg.get(i).is_some_and(|x| c.matches(x))) {
                    match &avg[i] {
                        FValue::Number(v) => {
                            sum += v;
                            n += 1;
                        }
                        FValue::Error(e) => return Err(*e),
                        _ => {}
                    }
                }
            }
            if n == 0 {
                return Err(ErrKind::Div0);
            }
            Ok(FValue::number(sum / n as f64))
        }),
        "MODE.SNGL" => r(|| {
            let v = numbers(args, 0)?;
            let mut best: Option<(f64, usize)> = None;
            for x in &v {
                let c = v.iter().filter(|y| (**y - *x).abs() < 1e-12).count();
                if c > 1 && best.map(|(_, bc)| c > bc).unwrap_or(true) {
                    best = Some((*x, c));
                }
            }
            best.map(|(x, _)| FValue::number(x)).ok_or(ErrKind::Na)
        }),
        "MODE.MULT" => r(|| {
            let v = numbers(args, 0)?;
            let mut out: Vec<(f64, usize)> = Vec::new();
            for x in &v {
                let c = v.iter().filter(|y| (**y - *x).abs() < 1e-12).count();
                if c > 1 && !out.iter().any(|(y, _)| (*y - *x).abs() < 1e-12) {
                    out.push((*x, c));
                }
            }
            if out.is_empty() {
                return Err(ErrKind::Na);
            }
            let top = out.iter().map(|(_, c)| *c).max().unwrap();
            let vals: Vec<FValue> = out
                .into_iter()
                .filter(|(_, c)| *c == top)
                .map(|(x, _)| FValue::number(x))
                .collect();
            Ok(FValue::Array(Arc::new(super::value::Array::new(1, vals.len(), vals))))
        }),
        "AGGREGATE" => r(|| {
            const FUNCTIONS: [&str; 19] = [
                "AVERAGE", "COUNT", "COUNTA", "MAX", "MIN", "PRODUCT", "STDEV.S", "STDEV.P",
                "SUM", "VAR.S", "VAR.P", "MEDIAN", "MODE.SNGL", "LARGE", "SMALL",
                "PERCENTILE.INC", "QUARTILE.INC", "PERCENTILE.EXC", "QUARTILE.EXC",
            ];
            let func = int_arg(args, 0)?;
            let option = int_arg(args, 1)?;
            if !(1..=19).contains(&func) || !(0..=7).contains(&option) || args.len() < 3
                || (func >= 14 && args.len() != 4)
            {
                return Err(ErrKind::Value);
            }
            let operation = FUNCTIONS[func as usize - 1];
            let data = if func >= 14 { &args[2..3] } else { &args[2..] };
            for item in data {
                match item {
                    Arg::Val(FValue::Error(e)) => return Err(*e),
                    Arg::Val(_) if func < 14 => return Err(ErrKind::Value),
                    _ => {}
                }
            }
            let cleaned;
            let data = if matches!(option, 2 | 3 | 6 | 7) {
                cleaned = data.iter().map(|arg| {
                    if !arg.slice().iter().any(FValue::is_error) {
                        return arg.clone();
                    }
                    let values: Vec<_> = arg.slice().iter().filter(|v| !v.is_error()).cloned().collect();
                    Arg::Range { rows: values.len(), cols: 1, values: values.into() }
                }).collect::<Vec<_>>();
                cleaned.as_slice()
            } else {
                data
            };
            if func < 14 {
                return Ok(super::functions::call(operation, data));
            }
            // k is an argument to the statistic, never part of the data or error filtering.
            let k = &args[3];
            let compute = |k: &FValue| super::functions::call(operation, &[data[0].clone(), Arg::Val(k.clone())]);
            let (rows, cols) = range_dims(k);
            if rows * cols <= 1 {
                Ok(compute(&k.first()))
            } else {
                let values = k.slice().iter().map(compute).collect();
                Ok(FValue::Array(Arc::new(super::value::Array::new(rows, cols, values))))
            }
        }),

        // ============================ 统计补充
        "FREQUENCY" => r(|| {
            let data = args.first().ok_or(ErrKind::Value)?.numbers()?;
            let mut bins = args.get(1).ok_or(ErrKind::Value)?.numbers()?;
            bins.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let mut counts = vec![0f64; bins.len() + 1];
            for x in &data {
                let mut placed = false;
                for (i, b) in bins.iter().enumerate() {
                    if *x <= *b {
                        counts[i] += 1.0;
                        placed = true;
                        break;
                    }
                }
                if !placed {
                    counts[bins.len()] += 1.0;
                }
            }
            let vals: Vec<FValue> = counts.into_iter().map(FValue::number).collect();
            Ok(FValue::Array(Arc::new(super::value::Array::new(vals.len(), 1, vals))))
        }),
        "PROB" => r(|| {
            let xs = args.first().ok_or(ErrKind::Value)?.numbers()?;
            let ps = args.get(1).ok_or(ErrKind::Value)?.numbers()?;
            let lo = num(args, 2)?;
            let hi = opt_num(args, 3, lo)?;
            if xs.len() != ps.len() {
                return Err(ErrKind::Na);
            }
            let total: f64 = ps.iter().sum();
            if (total - 1.0).abs() > 1e-9 {
                return Err(ErrKind::Num);
            }
            let s: f64 = xs
                .iter()
                .zip(ps.iter())
                .filter(|(x, _)| **x >= lo && **x <= hi)
                .map(|(_, p)| *p)
                .sum();
            Ok(FValue::number(s))
        }),
        "STDEVA" | "VARA" => r(|| {
            let mut nums: Vec<f64> = Vec::new();
            for v in args.iter().flat_map(|a| a.values()) {
                match v {
                    FValue::Number(n) => nums.push(n),
                    FValue::Text(_) => nums.push(0.0),
                    FValue::Bool(b) => nums.push(if b { 1.0 } else { 0.0 }),
                    _ => {}
                }
            }
            let sd = super::functions::std_dev(&nums, true)?;
            Ok(FValue::number(if name == "VARA" { sd * sd } else { sd }))
        }),
        "COVARIANCE.P" | "COVARIANCE.S" | "COVARIANCE" => r(|| {
            let a = first_numbers(args)?;
            let b = args.get(1).ok_or(ErrKind::Value)?.numbers()?;
            let n = a.len().min(b.len());
            let denom = if name == "COVARIANCE.P" { n as f64 } else { (n as f64) - 1.0 };
            if n < 2 {
                return Err(ErrKind::Div0);
            }
            let ma = a[..n].iter().sum::<f64>() / n as f64;
            let mb = b[..n].iter().sum::<f64>() / n as f64;
            let s: f64 = (0..n).map(|i| (a[i] - ma) * (b[i] - mb)).sum();
            Ok(FValue::number(s / denom))
        }),
        "PEARSON" => r(|| {
            let a = first_numbers(args)?;
            let b = args.get(1).ok_or(ErrKind::Value)?.numbers()?;
            Ok(FValue::number(pearson(&a, &b)?))
        }),

        // ============================ 文本 / 链接
        "HYPERLINK" => r(|| {
            let _ = text(args, 0)?;
            match args.get(1) {
                Some(a) => Ok(FValue::Text(a.first().to_text().unwrap_or_default().into())),
                None => Ok(FValue::Text(text(args, 0)?.into())),
            }
        }),
        "ENCODEURL" => r(|| {
            let s = text(args, 0)?;
            let mut out = String::new();
            for b in s.bytes() {
                match b {
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                        out.push(b as char)
                    }
                    _ => out.push_str(&format!("%{b:02X}")),
                }
            }
            Ok(FValue::Text(out.into()))
        }),
        "TEXTSPLIT" => r(|| {
            let s = text(args, 0)?;
            let col_delims: Vec<String> = match args.get(1) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => {
                    let mut v = Vec::new();
                    for item in a.slice() {
                        let t = item.to_text()?;
                        if !t.is_empty() {
                            v.push(t);
                        }
                    }
                    v
                }
                _ => Vec::new(),
            };
            let row_delims: Vec<String> = match args.get(2) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => {
                    let mut v = Vec::new();
                    for item in a.slice() {
                        let t = item.to_text()?;
                        if !t.is_empty() {
                            v.push(t);
                        }
                    }
                    v
                }
                _ => Vec::new(),
            };
            if col_delims.is_empty() && row_delims.is_empty() {
                return Err(ErrKind::Value);
            }
            let ignore_empty = match args.get(3) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => a.first().to_bool()?,
                _ => false,
            };
            let match_mode = match args.get(4) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => int_arg(args, 4)?,
                _ => 0,
            };
            let pad_with = match args.get(5) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => a.first(),
                _ => FValue::Error(ErrKind::Na),
            };
            let ci = match_mode == 1;
            let mut rows_src: Vec<String> = if row_delims.is_empty() {
                vec![s]
            } else {
                split_by_delims(&s, &row_delims, ci)
            };
            if ignore_empty && !row_delims.is_empty() {
                rows_src.retain(|r| !r.is_empty());
            }
            let mut grid: Vec<Vec<FValue>> = Vec::with_capacity(rows_src.len());
            for line in &rows_src {
                let mut parts = if col_delims.is_empty() {
                    vec![line.clone()]
                } else {
                    split_by_delims(line, &col_delims, ci)
                };
                if ignore_empty {
                    parts.retain(|p| !p.is_empty());
                }
                if ignore_empty && parts.is_empty() {
                    continue;
                }
                grid.push(parts.into_iter().map(|c| FValue::Text(c.into())).collect());
            }
            if grid.is_empty() {
                return Err(ErrKind::Calc);
            }
            let cols = grid.iter().map(|r| r.len()).max().unwrap_or(0).max(1);
            let mut data = Vec::with_capacity(grid.len() * cols);
            for row in &grid {
                for c in 0..cols {
                    data.push(row.get(c).cloned().unwrap_or_else(|| pad_with.clone()));
                }
            }
            Ok(FValue::Array(Arc::new(super::value::Array::new(grid.len(), cols, data))))
        }),
        "WRAPROWS" | "WRAPCOLS" => r(|| {
            let vals = args.first().ok_or(ErrKind::Value)?.slice();
            let n = int_arg(args, 1)?;
            if n <= 0 {
                return Err(ErrKind::Num);
            }
            let pad = args.get(2).cloned().map(|a| a.first()).unwrap_or(FValue::Error(ErrKind::Na));
            let n = n as usize;
            let rows = vals.len().div_ceil(n);
            let mut data = Vec::with_capacity(rows * n);
            for i in 0..rows * n {
                data.push(vals.get(i).cloned().unwrap_or_else(|| pad.clone()));
            }
            if name == "WRAPROWS" {
                Ok(FValue::Array(Arc::new(super::value::Array::new(rows, n, data))))
            } else {
                // WRAPCOLS: 每列高 n，共 cols = rows 列；输出 n 行 × cols 列，(r, c) 取第 c 列的第 r 个元素 data[c * n + r]
                let cols_out = rows;
                let mut t = Vec::with_capacity(n * cols_out);
                for r in 0..n {
                    for c in 0..cols_out {
                        t.push(data[c * n + r].clone());
                    }
                }
                Ok(FValue::Array(Arc::new(super::value::Array::new(n, cols_out, t))))
            }
        }),

        // ============================ 数学 / 统计补充
        "ACOTH" => r(|| {
            let x = num(args, 0)?;
            if x.abs() <= 1.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(0.5 * ((x + 1.0) / (x - 1.0)).ln()))
        }),
        "GAMMA" => r(|| {
            let x = num(args, 0)?;
            if x <= 0.0 && x.fract() == 0.0 {
                return Err(ErrKind::Num);
            }
            let v = if x < 0.5 {
                std::f64::consts::PI / ((std::f64::consts::PI * x).sin() * super::dist::gamma_ln(1.0 - x).exp())
            } else {
                super::dist::gamma_ln(x).exp()
            };
            Ok(FValue::number(v))
        }),
        "GAUSS" => r(|| Ok(FValue::number(super::dist::norm_cdf(num(args, 0)?) - 0.5))),
        "PHI" => r(|| {
            let z = num(args, 0)?;
            Ok(FValue::number((-z * z / 2.0).exp() / (2.0 * std::f64::consts::PI).sqrt()))
        }),
        "PERMUTATIONA" => r(|| {
            let n = int_arg(args, 0)? as f64;
            let k = int_arg(args, 1)? as f64;
            if n < 0.0 || k < 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(n.powf(k)))
        }),
        "BINOM.DIST.RANGE" => r(|| {
            let n = int_arg(args, 0)?;
            let p = check_p(num(args, 1)?)?;
            let s1 = int_arg(args, 2)?;
            let s2 = match args.get(3) {
                Some(_) => int_arg(args, 3)?,
                None => s1,
            };
            if s1 > s2 || s2 > n {
                return Err(ErrKind::Num);
            }
            let mut acc = 0.0;
            for k in s1..=s2 {
                let c = binom_coef(n as usize, k as usize);
                acc += c * p.powi(k as i32) * (1.0 - p).powi((n - k) as i32);
            }
            Ok(FValue::number(acc))
        }),
        "TDIST" => r(|| {
            // 旧版：只给右尾/双尾，没有 cumulative 参数
            let x = num(args, 0)?.abs();
            let df = num(args, 1)?;
            let tails = int_arg(args, 2)?;
            let p = 1.0 - super::dist::t_cdf(x, df);
            Ok(FValue::number(if tails == 2 { 2.0 * p } else { p }))
        }),
        "COVAR" => r(|| {
            let a = first_numbers(args)?;
            let b = args.get(1).ok_or(ErrKind::Value)?.numbers()?;
            let n = a.len().min(b.len());
            if n == 0 {
                return Err(ErrKind::Div0);
            }
            let ma = a[..n].iter().sum::<f64>() / n as f64;
            let mb = b[..n].iter().sum::<f64>() / n as f64;
            let s: f64 = (0..n).map(|i| (a[i] - ma) * (b[i] - mb)).sum();
            Ok(FValue::number(s / n as f64))
        }),
        "PERCENTOF" => r(|| {
            let sub: f64 = first_numbers(args)?.iter().sum();
            let all: f64 = args.get(1).ok_or(ErrKind::Value)?.numbers()?.iter().sum();
            if all == 0.0 {
                return Err(ErrKind::Div0);
            }
            Ok(FValue::number(sub / all))
        }),
        "PERCENTRANK.EXC" => r(|| {
            let mut v = first_numbers(args)?;
            let x = num(args, 1)?;
            v.sort_by(|a, b| a.partial_cmp(b).unwrap());
            if v.is_empty() || x < v[0] || x > *v.last().unwrap() {
                return Err(ErrKind::Na);
            }
            let n = v.len() as f64;
            let frac = match v.iter().position(|y| (*y - x).abs() < 1e-12) {
                Some(i) => (i as f64 + 1.0) / (n + 1.0),
                None => {
                    let mut k = 0;
                    while k + 1 < v.len() && v[k + 1] < x {
                        k += 1;
                    }
                    let lo = v[k];
                    let hi = v[k + 1];
                    (k as f64 + 1.0 + (x - lo) / (hi - lo)) / (n + 1.0)
                }
            };
            Ok(FValue::number((frac * 1000.0).floor() / 1000.0))
        }),
        "LOGEST" => r(|| {
            let ys = first_numbers(args)?;
            let xs = args.get(1).map(|a| a.numbers()).transpose()?.unwrap_or_else(|| {
                (1..=ys.len()).map(|i| i as f64).collect()
            });
            let ln_y: Vec<f64> = ys.iter().map(|v| v.ln()).collect();
            let (m, b) = linfit(&xs, &ln_y)?;
            let out = vec![FValue::number(m.exp()), FValue::number(b.exp())];
            Ok(FValue::Array(Arc::new(super::value::Array::new(1, 2, out))))
        }),

        // ============================ 矩阵
        "MDETERM" | "MINVERSE" => r(|| {
            let (rows, cols, data) = args.first().ok_or(ErrKind::Value)?.grid_slice();
            if rows != cols || rows == 0 {
                return Err(ErrKind::Value);
            }
            let n = rows;
            let mut m: Vec<Vec<f64>> = (0..n)
                .map(|r| (0..n).map(|c| data[r * n + c].to_number().unwrap_or(0.0)).collect())
                .collect();
            if name == "MDETERM" {
                let mut det = 1.0;
                for i in 0..n {
                    let mut piv = i;
                    for r in i + 1..n {
                        if m[r][i].abs() > m[piv][i].abs() {
                            piv = r;
                        }
                    }
                    if m[piv][i].abs() < 1e-14 {
                        return Ok(FValue::number(0.0));
                    }
                    if piv != i {
                        m.swap(piv, i);
                        det = -det;
                    }
                    det *= m[i][i];
                    let d = m[i][i];
                    for r in i + 1..n {
                        let f = m[r][i] / d;
                        for c in i..n {
                            m[r][c] -= f * m[i][c];
                        }
                    }
                }
                return Ok(FValue::number(det));
            }
            // MINVERSE：高斯-约当
            let mut inv: Vec<Vec<f64>> = (0..n)
                .map(|r| (0..n).map(|c| if r == c { 1.0 } else { 0.0 }).collect())
                .collect();
            for i in 0..n {
                let mut piv = i;
                for r in i + 1..n {
                    if m[r][i].abs() > m[piv][i].abs() {
                        piv = r;
                    }
                }
                if m[piv][i].abs() < 1e-14 {
                    return Err(ErrKind::Num);
                }
                m.swap(i, piv);
                inv.swap(i, piv);
                let d = m[i][i];
                for c in 0..n {
                    m[i][c] /= d;
                    inv[i][c] /= d;
                }
                for r in 0..n {
                    if r == i {
                        continue;
                    }
                    let f = m[r][i];
                    if f != 0.0 {
                        for c in 0..n {
                            m[r][c] -= f * m[i][c];
                            inv[r][c] -= f * inv[i][c];
                        }
                    }
                }
            }
            let out: Vec<FValue> = inv.iter().flatten().map(|v| FValue::number(*v)).collect();
            Ok(FValue::Array(Arc::new(super::value::Array::new(n, n, out))))
        }),

        // ============================ 文本补充
        "CLEAN" => r(|| {
            let s = text(args, 0)?;
            Ok(FValue::Text(s.chars().filter(|c| (*c as u32) > 31).collect::<String>().into()))
        }),
        "ASC" => r(|| {
            let s = text(args, 0)?;
            let out: String = s
                .chars()
                .map(|c| {
                    let u = c as u32;
                    if (0xFF01..=0xFF5E).contains(&u) {
                        char::from_u32(u - 0xFEE0).unwrap_or(c)
                    } else if u == 0x3000 {
                        ' '
                    } else {
                        c
                    }
                })
                .collect();
            Ok(FValue::Text(out.as_str().into()))
        }),
        "DOLLAR" | "FIXED" => r(|| {
            let v = num(args, 0)?;
            let dec = match args.get(1) {
                Some(_) => int_arg(args, 1)? as i32,
                None => 2,
            };
            let no_commas = match args.get(2) {
                Some(a) => a.first().to_bool().unwrap_or(false),
                None => false,
            };
            let body = format!("{:.*}", dec.max(0) as usize, v.abs());
            let (int_part, frac) = match body.split_once('.') {
                Some((i, f)) => (i.to_string(), Some(f.to_string())),
                None => (body.clone(), None),
            };
            let mut grouped = String::new();
            let chars: Vec<char> = int_part.chars().collect();
            for (i, ch) in chars.iter().enumerate() {
                if i > 0 && !no_commas && (chars.len() - i) % 3 == 0 {
                    grouped.push(',');
                }
                grouped.push(*ch);
            }
            let mut out = String::new();
            if v < 0.0 {
                out.push('-');
            }
            if name == "DOLLAR" {
                out.push('¥');
            }
            out.push_str(&grouped);
            if let Some(f) = frac {
                out.push('.');
                out.push_str(&f);
            }
            Ok(FValue::Text(out.as_str().into()))
        }),
        "NUMBERVALUE" => r(|| {
            let s = text(args, 0)?;
            let dec = args.get(1).map(|a| a.first().to_text()).transpose()?.unwrap_or(".".into());
            let grp = args.get(2).map(|a| a.first().to_text()).transpose()?.unwrap_or(",".into());
            let mut t = s.trim().to_string();
            if !grp.is_empty() {
                t = t.replace(grp.as_str(), "");
            }
            let t = if dec != "." { t.replace(dec.as_str(), ".") } else { t };
            let pct = t.ends_with('%');
            let t = t.trim_end_matches('%');
            match t.parse::<f64>() {
                Ok(v) => Ok(FValue::number(if pct { v / 100.0 } else { v })),
                Err(_) => Err(ErrKind::Value),
            }
        }),

        // ============================ 日期补充
        "DAYS360" => r(|| {
            let (y1, m1, d1) = serial_to_date_in(sys, num(args, 0)?).ok_or(ErrKind::Num)?;
            let (y2, m2, d2) = serial_to_date_in(sys, num(args, 1)?).ok_or(ErrKind::Num)?;
            let european = match args.get(2) {
                Some(a) => a.first().to_bool().unwrap_or(false),
                None => false,
            };
            let mut dd1 = d1 as i64;
            let mut dd2 = d2 as i64;
            if european {
                dd1 = dd1.min(30);
                dd2 = dd2.min(30);
            } else {
                if dd1 == 31 {
                    dd1 = 30;
                }
                if dd2 == 31 && dd1 == 30 {
                    dd2 = 30;
                }
            }
            let diff = (y2 as i64 - y1 as i64) * 360
                + (m2 as i64 - m1 as i64) * 30
                + (dd2 - dd1);
            Ok(FValue::number(diff as f64))
        }),
        "DATEVALUE" => r(|| {
            let s = text(args, 0)?.trim().to_string();
            let cleaned = s
                .replace('年', "-")
                .replace('月', "-")
                .replace('日', "")
                .replace('/', "-");
            let parts: Vec<&str> = cleaned.split('-').filter(|p| !p.is_empty()).collect();
            if parts.len() != 3 {
                return Err(ErrKind::Value);
            }
            let a = parts[0].parse::<i32>().map_err(|_| ErrKind::Value)?;
            let b = parts[1].parse::<u32>().map_err(|_| ErrKind::Value)?;
            let c = parts[2].parse::<u32>().map_err(|_| ErrKind::Value)?;
            // 年份在最前 → ISO；否则按 月/日/年
            let (y, m, d): (i32, u32, u32) = if a > 31 { (a, b, c) } else { (c as i32, b, a as u32) };
            date_to_serial_in(sys, y, m, d).map(FValue::number).ok_or(ErrKind::Value)
        }),
        "TIMEVALUE" => r(|| {
            let s = text(args, 0)?.trim().to_ascii_uppercase();
            let pm = s.ends_with("PM");
            let am = s.ends_with("AM");
            let body = s.trim_end_matches("PM").trim_end_matches("AM").trim();
            let parts: Vec<&str> = body.split(':').collect();
            if parts.len() < 2 {
                return Err(ErrKind::Value);
            }
            let mut h: f64 = parts[0].parse().map_err(|_| ErrKind::Value)?;
            let m: f64 = parts[1].parse().map_err(|_| ErrKind::Value)?;
            let sec: f64 = if parts.len() > 2 { parts[2].parse().unwrap_or(0.0) } else { 0.0 };
            if pm && h < 12.0 {
                h += 12.0;
            }
            if am && h == 12.0 {
                h = 0.0;
            }
            Ok(FValue::number((h * 3600.0 + m * 60.0 + sec) / 86400.0))
        }),
        "ISOWEEKNUM" => r(|| {
            let serial = num(args, 0)?;
            let (y, m, d) = serial_to_date_in(sys, serial).ok_or(ErrKind::Num)?;
            Ok(FValue::number(iso_week(y, m, d) as f64))
        }),

        // ============================ 债券：票息日推算
        "COUPPCD" | "COUPNCD" | "COUPNUM" | "COUPDAYS" | "COUPDAYBS" | "COUPDAYSNC" => r(|| {
            let settlement = num(args, 0)?.floor();
            let maturity = num(args, 1)?.floor();
            let freq = int_arg(args, 2)?.max(1);
            if settlement >= maturity {
                return Err(ErrKind::Num);
            }
            let (d_prev, _, d_next, n) = coupon_frame(sys, settlement, maturity, freq)?;
            let period = d_next - d_prev;
            match name {
                "COUPPCD" => Ok(FValue::number(d_prev)),
                "COUPNCD" => Ok(FValue::number(d_next)),
                "COUPNUM" => Ok(FValue::number(n as f64)),
                "COUPDAYS" => Ok(FValue::number(period)),
                "COUPDAYBS" => Ok(FValue::number(settlement - d_prev)),
                _ => Ok(FValue::number(d_next - settlement)),
            }
        }),
        "PRICE" | "YIELD" => r(|| {
            let settlement = num(args, 0)?.floor();
            let maturity = num(args, 1)?.floor();
            let rate = num(args, 2)?;
            // PRICE/YIELD: (settlement, maturity, rate, yld|pr, redemption, frequency, [basis])
            let freq = int_arg(args, 5)?.max(1);
            if settlement >= maturity {
                return Err(ErrKind::Num);
            }
            let (pcd, s, ncd, n) = coupon_frame(sys, settlement, maturity, freq)?;
            let dsc = ncd - s;
            let a = s - pcd;
            let e_len = ncd - pcd;
            let frac = if e_len > 0.0 { dsc / e_len } else { 0.0 };
            let accrued_frac = if e_len > 0.0 { a / e_len } else { 0.0 };
            let c = rate * 100.0 / freq as f64;

            if name == "PRICE" {
                let yld = num(args, 3)?;
                let redemption = if args.len() > 4 { num(args, 4)? } else { 100.0 };
                let y = yld / freq as f64;
                if y <= -1.0 {
                    return Err(ErrKind::Num);
                }
                let mut pv = 0.0;
                for k in 1..=n {
                    let t = (k as f64 - 1.0) + frac;
                    pv += c / (1.0 + y).powf(t);
                }
                let red = redemption / (1.0 + y).powf((n as f64 - 1.0) + frac);
                return Ok(FValue::number(pv + red - c * accrued_frac));
            }

            // YIELD：用二分法反解
            let price = num(args, 3)?;
            let redemption = if args.len() > 4 { num(args, 4)? } else { 100.0 };
            let f = |yld: f64| -> f64 {
                let y = yld / freq as f64;
                let mut pv = 0.0;
                for k in 1..=n {
                    let t = (k as f64 - 1.0) + frac;
                    pv += c / (1.0 + y).powf(t);
                }
                pv + redemption / (1.0 + y).powf((n as f64 - 1.0) + frac) - c * accrued_frac
            };
            let mut lo = -0.99;
            let mut hi = 10.0;
            if (f(lo) - price) * (f(hi) - price) > 0.0 {
                return Err(ErrKind::Num);
            }
            for _ in 0..200 {
                let mid = (lo + hi) / 2.0;
                if f(mid) > price {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            Ok(FValue::number((lo + hi) / 2.0))
        }),
        "DISC" | "INTRATE" | "RECEIVED" | "PRICEDISC" | "YIELDDISC" => r(|| {
            let settlement = num(args, 0)?.floor();
            let maturity = num(args, 1)?.floor();
            let days = maturity - settlement;
            if days <= 0.0 {
                return Err(ErrKind::Num);
            }
            match name {
                "DISC" => {
                    let pr = num(args, 2)?;
                    let red = num(args, 3)?;
                    if red == 0.0 {
                        return Err(ErrKind::Div0);
                    }
                    Ok(FValue::number((red - pr) / red * 360.0 / days))
                }
                "INTRATE" => {
                    let inv = num(args, 2)?;
                    let red = num(args, 3)?;
                    if inv == 0.0 {
                        return Err(ErrKind::Div0);
                    }
                    Ok(FValue::number((red - inv) / inv * 360.0 / days))
                }
                "RECEIVED" => {
                    let inv = num(args, 2)?;
                    let disc = num(args, 3)?;
                    let denom = 1.0 - disc * days / 360.0;
                    if denom <= 0.0 {
                        return Err(ErrKind::Num);
                    }
                    Ok(FValue::number(inv / denom))
                }
                "PRICEDISC" => {
                    let red = num(args, 3)?;
                    let disc = num(args, 2)?;
                    Ok(FValue::number(red - disc * red * days / 360.0))
                }
                _ => {
                    // YIELDDISC(settlement, maturity, pr, redemption)
                    let pr = num(args, 2)?;
                    let red = num(args, 3)?;
                    if pr == 0.0 {
                        return Err(ErrKind::Div0);
                    }
                    Ok(FValue::number((red - pr) / pr * 360.0 / days))
                }
            }
        }),
        "PRICEMAT" | "YIELDMAT" => r(|| {
            let settlement = num(args, 0)?.floor();
            let maturity = num(args, 1)?.floor();
            let issue = num(args, 2)?.floor();
            let rate = num(args, 3)?;
            let dsm = maturity - settlement;
            let dim = maturity - issue;
            let a = settlement - issue;
            if dsm <= 0.0 || dim <= 0.0 || a < 0.0 {
                return Err(ErrKind::Num);
            }
            if name == "PRICEMAT" {
                let yld = num(args, 4)?;
                let price = (100.0 + dim * rate * 100.0 / 360.0) / (1.0 + dsm * yld / 360.0);
                Ok(FValue::number(price - a * rate * 100.0 / 360.0))
            } else {
                let price = num(args, 4)?;
                let num_ = (100.0 + dim * rate * 100.0 / 360.0) - (price + a * rate * 100.0 / 360.0);
                let den = price + a * rate * 100.0 / 360.0;
                if den == 0.0 {
                    return Err(ErrKind::Div0);
                }
                Ok(FValue::number(num_ / den * 360.0 / dsm))
            }
        }),

        // ============================ 正则（Excel 365 全可选参数）
        "REGEXTEST" => r(|| {
            let text_ = text(args, 0)?;
            let pat = text(args, 1)?;
            let ci = match args.get(2) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => int_arg(args, 2)? == 1,
                _ => false,
            };
            let eff_pat = if ci { format!("(?i){pat}") } else { pat };
            let re = cached_regex(&eff_pat)?;
            Ok(FValue::Bool(re.is_match(&text_)))
        }),
        "REGEXEXTRACT" => r(|| {
            let text_ = text(args, 0)?;
            let pat = text(args, 1)?;
            let return_mode = match args.get(2) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => int_arg(args, 2)?,
                _ => 0,
            };
            let ci = match args.get(3) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => int_arg(args, 3)? == 1,
                _ => false,
            };
            let eff_pat = if ci { format!("(?i){pat}") } else { pat };
            let re = cached_regex(&eff_pat)?;
            match return_mode {
                0 => match re.find(&text_) {
                    Some(m) => Ok(FValue::Text(m.as_str().into())),
                    None => Err(ErrKind::Na),
                },
                1 => {
                    let hits: Vec<FValue> = re
                        .find_iter(&text_)
                        .map(|m| FValue::Text(m.as_str().into()))
                        .collect();
                    if hits.is_empty() {
                        Err(ErrKind::Na)
                    } else if hits.len() == 1 {
                        Ok(hits.into_iter().next().unwrap())
                    } else {
                        Ok(FValue::Array(Arc::new(super::value::Array::new(1, hits.len(), hits))))
                    }
                }
                2 => match re.captures(&text_) {
                    Some(caps) => {
                        let start = if caps.len() > 1 { 1 } else { 0 };
                        let groups: Vec<FValue> = (start..caps.len())
                            .map(|i| FValue::Text(caps.get(i).map(|m| m.as_str()).unwrap_or_default().into()))
                            .collect();
                        if groups.len() == 1 {
                            Ok(groups.into_iter().next().unwrap())
                        } else {
                            Ok(FValue::Array(Arc::new(super::value::Array::new(
                                1,
                                groups.len(),
                                groups,
                            ))))
                        }
                    }
                    None => Err(ErrKind::Na),
                },
                _ => Err(ErrKind::Value),
            }
        }),
        "REGEXREPLACE" => r(|| {
            let text_ = text(args, 0)?;
            let pat = text(args, 1)?;
            let rep = text(args, 2)?;
            let occurrence = match args.get(3) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => int_arg(args, 3)?,
                _ => 0,
            };
            let ci = match args.get(4) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => int_arg(args, 4)? == 1,
                _ => false,
            };
            let eff_pat = if ci { format!("(?i){pat}") } else { pat };
            let re = cached_regex(&eff_pat)?;
            if occurrence == 0 {
                return Ok(FValue::Text(re.replace_all(&text_, rep.as_str()).as_ref().into()));
            }
            let caps_list: Vec<regex::Captures<'_>> = re.captures_iter(&text_).collect();
            let target_idx = if occurrence > 0 {
                let k = (occurrence - 1) as usize;
                (k < caps_list.len()).then_some(k)
            } else {
                let k = occurrence.unsigned_abs() as usize;
                (k > 0 && k <= caps_list.len()).then(|| caps_list.len() - k)
            };
            let Some(ti) = target_idx else {
                return Ok(FValue::Text(text_.into()));
            };
            let caps = &caps_list[ti];
            let m = caps.get(0).unwrap();
            let mut expanded = String::new();
            caps.expand(&rep, &mut expanded);
            let mut out = String::with_capacity(text_.len() + expanded.len());
            out.push_str(&text_[..m.start()]);
            out.push_str(&expanded);
            out.push_str(&text_[m.end()..]);
            Ok(FValue::Text(out.into()))
        }),

        // ============================ DBCS 双字节文本函数（中文财务常用）
        "LENB" => r(|| {
            let s = text(args, 0)?;
            let n: usize = s.chars().map(dbcs_char_bytes).sum();
            Ok(FValue::number(n as f64))
        }),
        "LEFTB" => r(|| {
            let s = text(args, 0)?;
            let n = match args.get(1) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => int_arg(args, 1)?,
                _ => 1,
            };
            if n < 0 {
                return Err(ErrKind::Value);
            }
            let mut budget = n as usize;
            let mut out = String::new();
            for ch in s.chars() {
                let w = dbcs_char_bytes(ch);
                if w > budget {
                    break;
                }
                out.push(ch);
                budget -= w;
            }
            Ok(FValue::Text(out.into()))
        }),
        "RIGHTB" => r(|| {
            let s = text(args, 0)?;
            let n = match args.get(1) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => int_arg(args, 1)?,
                _ => 1,
            };
            if n < 0 {
                return Err(ErrKind::Value);
            }
            let mut budget = n as usize;
            let mut rev = Vec::new();
            for ch in s.chars().rev() {
                let w = dbcs_char_bytes(ch);
                if w > budget {
                    break;
                }
                rev.push(ch);
                budget -= w;
            }
            rev.reverse();
            Ok(FValue::Text(rev.into_iter().collect::<String>().into()))
        }),
        "MIDB" => r(|| {
            let s = text(args, 0)?;
            let start = int_arg(args, 1)?;
            let count = int_arg(args, 2)?;
            if start < 1 || count < 0 {
                return Err(ErrKind::Value);
            }
            let start_b = (start - 1) as usize;
            let end_b = start_b.saturating_add(count as usize);
            let mut pos = 0usize;
            let mut out = String::new();
            for ch in s.chars() {
                let w = dbcs_char_bytes(ch);
                let next = pos + w;
                if pos >= start_b && next <= end_b {
                    out.push(ch);
                } else if pos < start_b && next > start_b && next <= end_b {
                    // 半个双字节字符起始：Excel 补一个空格
                    out.push(' ');
                }
                pos = next;
                if pos >= end_b {
                    break;
                }
            }
            Ok(FValue::Text(out.into()))
        }),
        "FINDB" | "SEARCHB" => r(|| {
            let needle = text(args, 0)?;
            let hay = text(args, 1)?;
            let start = match args.get(2) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => int_arg(args, 2)?,
                _ => 1,
            };
            if start < 1 {
                return Err(ErrKind::Value);
            }
            let start_b = (start - 1) as usize;
            let mut pos_b = 0usize;
            let mut byte_idx = hay.len();
            for (bi, ch) in hay.char_indices() {
                if pos_b >= start_b {
                    byte_idx = bi;
                    break;
                }
                pos_b += dbcs_char_bytes(ch);
            }
            if pos_b < start_b {
                return Err(ErrKind::Value);
            }
            let sub = &hay[byte_idx..];
            let found_rel = if name == "FINDB" {
                sub.find(&needle)
            } else {
                find_ci_wildcard(sub, &needle)
            };
            match found_rel {
                Some(rel) => {
                    let prefix_b: usize = hay[..byte_idx + rel].chars().map(dbcs_char_bytes).sum();
                    Ok(FValue::number((prefix_b + 1) as f64))
                }
                None => Err(ErrKind::Value),
            }
        }),

        // ============================ 中文数字转换（财务常用 NUMBERSTRING）
        "DATESTRING" => r(|| {
            if args.len() != 1 { return Err(ErrKind::Value); }
            let serial = num(args, 0)?;
            let (year, month, day) = serial_to_date_in(sys, serial).ok_or(ErrKind::Num)?;
            if !(1..=9999).contains(&year) { return Err(ErrKind::Num); }
            Ok(FValue::Text(format!("{}年{}月{}日", format_cn_digits(year as u64),
                format_cn_number(month as u64, false), format_cn_number(day as u64, false)).into()))
        }),
        "NUMBERSTRING" => r(|| {
            let n = num(args, 0)?;
            let kind = int_arg(args, 1)?;
            if n < 0.0 || !n.is_finite() {
                return Err(ErrKind::Num);
            }
            let iv = n.trunc() as u64;
            let s = match kind {
                1 => format_cn_number(iv, false),
                2 => format_cn_number(iv, true),
                3 => format_cn_digits(iv),
                _ => return Err(ErrKind::Value),
            };
            Ok(FValue::Text(s.into()))
        }),

        // ============================ 债券应计利息 ACCRINT / ACCRINTM
        "ACCRINT" => r(|| {
            let issue = num(args, 0)?.floor();
            let first_int = num(args, 1)?.floor();
            let settlement = num(args, 2)?.floor();
            let rate = num(args, 3)?;
            let par = match args.get(4) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => a.first().to_number()?,
                _ => 1000.0,
            };
            let freq = int_arg(args, 5)?;
            let basis = match args.get(6) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => int_arg(args, 6)? as i32,
                _ => 0,
            };
            let calc_method = match args.get(7) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => a.first().to_bool()?,
                _ => true,
            };
            if issue < 0.0
                || first_int < 0.0
                || settlement < 0.0
                || rate <= 0.0
                || par <= 0.0
                || !matches!(freq, 1 | 2 | 4)
                || !(0..=4).contains(&basis)
                || issue >= settlement
            {
                return Err(ErrKind::Num);
            }
            let accrued = accrint_excel(
                sys,
                issue,
                first_int,
                settlement,
                rate,
                par,
                freq,
                basis,
                calc_method,
            )?;
            Ok(FValue::number(accrued))
        }),
        "ACCRINTM" => r(|| {
            let issue = num(args, 0)?.floor();
            let settlement = num(args, 1)?.floor();
            let rate = num(args, 2)?;
            let par = match args.get(3) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => a.first().to_number()?,
                _ => 1000.0,
            };
            let basis = match args.get(4) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => int_arg(args, 4)? as i32,
                _ => 0,
            };
            if rate <= 0.0 || par <= 0.0 || !(0..=4).contains(&basis) || issue >= settlement {
                return Err(ErrKind::Num);
            }
            let yf = super::functions::year_fraction_in(sys, issue, settlement, basis)?;
            Ok(FValue::number(par * rate * yf))
        }),

        // ============================ 国际化工作日
        "NETWORKDAYS.INTL" | "WORKDAY.INTL" => r(|| {
            let weekend_mask = |a: Option<&Arg>| -> Result<[bool; 7], ErrKind> {
                let mut m = [false; 7]; // 0=周一 .. 6=周日
                match a.map(|x| x.first()) {
                    None => {
                        m[5] = true;
                        m[6] = true;
                    }
                    Some(FValue::Number(n)) => {
                        let code = n as i32;
                        let idx: Vec<usize> = match code {
                            1 => vec![5, 6],
                            2 => vec![6, 0],
                            3 => vec![0, 1],
                            4 => vec![1, 2],
                            5 => vec![2, 3],
                            6 => vec![3, 4],
                            7 => vec![4, 5],
                            11 => vec![6],
                            12 => vec![0],
                            13 => vec![1],
                            14 => vec![2],
                            15 => vec![3],
                            16 => vec![4],
                            17 => vec![5],
                            _ => return Err(ErrKind::Num),
                        };
                        for i in idx {
                            m[i] = true;
                        }
                    }
                    Some(v) => {
                        let s = v.to_text().map_err(|_| ErrKind::Value)?;
                        let chars: Vec<char> = s.chars().collect();
                        if chars.len() != 7 {
                            return Err(ErrKind::Value);
                        }
                        for (i, c) in chars.iter().enumerate() {
                            if *c == '1' {
                                m[i] = true;
                            } else if *c != '0' {
                                return Err(ErrKind::Value);
                            }
                        }
                    }
                }
                Ok(m)
            };
            let holidays: Vec<i64> = match args.get(3) {
                Some(a) => {
                    let mut hs = Vec::new();
                    for v in a.slice() {
                        match v {
                            FValue::Empty => {}
                            FValue::Error(e) => return Err(*e),
                            _ => {
                                let hf = v.to_number()?;
                                if !hf.is_finite() {
                                    return Err(ErrKind::Num);
                                }
                                hs.push(hf.floor() as i64);
                            }
                        }
                    }
                    hs
                }
                None => Vec::new(),
            };
            let m = weekend_mask(args.get(2))?;
            if name == "NETWORKDAYS.INTL" {
                let start = num(args, 0)?;
                let end = num(args, 1)?;
                super::functions::networkdays_core(sys, start, end, &m, &holidays).map(FValue::number)
            } else {
                let start = num(args, 0)?;
                let days = num(args, 1)?;
                super::functions::workday_core(sys, start, days, &m, &holidays).map(FValue::number)
            }
        }),

        // ============================ 不规则首/末期的债券
        "ODDFPRICE" | "ODDFYIELD" | "ODDLPRICE" | "ODDLYIELD" => r(|| {
            let settlement = num(args, 0)?.floor();
            let maturity = num(args, 1)?.floor();
            if settlement >= maturity {
                return Err(ErrKind::Num);
            }
            let odd_first = name.starts_with("ODDF");
            // 参数位置：ODDF 是 (s,m,issue,first_coupon,rate,y|pr,red,freq)，
            //           ODDL 是 (s,m,last_interest,rate,y|pr,red,freq)
            let rate = if odd_first { num(args, 4)? } else { num(args, 3)? };
            let y_or_price = if odd_first { num(args, 5)? } else { num(args, 4)? };
            let redemption = if odd_first { num(args, 6)? } else { num(args, 5)? };
            let freq = if odd_first { int_arg(args, 7)? } else { int_arg(args, 6)? }.max(1);
            let anchor = num(args, 2)?.floor(); // issue 或 last_interest

            let flows = odd_cashflows(sys, settlement, maturity, anchor, rate, freq, odd_first)?;
            if flows.items.is_empty() {
                return Err(ErrKind::Num);
            }
            let accrued = flows.accrued;
            let price_at = |yld: f64| -> f64 {
                let y = yld / freq as f64;
                let mut pv = 0.0;
                for (t, cf) in &flows.items {
                    pv += cf / (1.0 + y).powf(*t);
                }
                pv + redemption / (1.0 + y).powf(flows.last_t) - accrued
            };

            if name.ends_with("PRICE") {
                Ok(FValue::number(price_at(y_or_price)))
            } else {
                let target = y_or_price;
                let mut lo = -0.5;
                let mut hi = 5.0;
                let mut flo = price_at(lo) - target;
                let fhi = price_at(hi) - target;
                if flo * fhi > 0.0 {
                    return Err(ErrKind::Num);
                }
                for _ in 0..200 {
                    let mid = (lo + hi) / 2.0;
                    let fm = price_at(mid) - target;
                    if fm == 0.0 {
                        break;
                    }
                    if flo * fm < 0.0 {
                        hi = mid;
                    } else {
                        lo = mid;
                        flo = fm;
                    }
                }
                Ok(FValue::number((lo + hi) / 2.0))
            }
        }),

        // ============================ 贝塞尔函数
        "BESSELJ" | "BESSELI" => r(|| {
            let n = int_arg(args, 0)?;
            let x = num(args, 1)?;
            if n < 0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(bessel_ji(n as u32, x, name == "BESSELI")))
        }),
        "BESSELK" | "BESSELY" => r(|| {
            let n = int_arg(args, 0)?;
            let x = num(args, 1)?;
            if n < 0 || x <= 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(bessel_ky(n as u32, x, name == "BESSELK")?))
        }),

        // ============================ FORECAST.ETS 家族
        "FORECAST.ETS" | "FORECAST.ETS.CONFINT" | "FORECAST.ETS.SEASONALITY" | "FORECAST.ETS.STAT" => r(|| {
            // FORECAST.ETS / CONFINT 是 (target, values, timeline)，
            // SEASONALITY / STAT 是 (values, timeline, ...)
            let (vals, times) = if matches!(name, "FORECAST.ETS" | "FORECAST.ETS.CONFINT") {
                let v = args.get(1).ok_or(ErrKind::Value)?.numbers()?;
                let t = args.get(2).ok_or(ErrKind::Value)?.numbers()?;
                (v, t)
            } else {
                let v = first_numbers(args)?;
                let t = args.get(1).map(|a| a.numbers()).transpose()?.unwrap_or_else(|| {
                    (1..=v.len()).map(|i| i as f64).collect()
                });
                (v, t)
            };
            if vals.len() < 4 || times.len() != vals.len() {
                return Err(ErrKind::Num);
            }
            let step = if times.len() > 1 {
                let mut diffs: Vec<f64> = times.windows(2).map(|w| w[1] - w[0]).collect();
                diffs.sort_by(|a, b| a.partial_cmp(b).unwrap());
                diffs[diffs.len() / 2].max(1e-9)
            } else {
                1.0
            };
            let season_arg = match name {
                "FORECAST.ETS.SEASONALITY" => 0.0,
                "FORECAST.ETS.STAT" => match args.get(3) {
                    Some(a) => a.first().to_number().unwrap_or(0.0),
                    None => 0.0,
                },
                _ => match args.get(3) {
                    Some(a) => a.first().to_number().unwrap_or(0.0),
                    None => 0.0,
                },
            };
            let period = if season_arg >= 2.0 {
                season_arg as usize
            } else if season_arg == 1.0 {
                1
            } else {
                detect_seasonality(&vals)
            };

            if name == "FORECAST.ETS.SEASONALITY" {
                return Ok(FValue::number(period as f64));
            }

            let fit = ets_fit(&vals, period)?;

            if name == "FORECAST.ETS" {
                let target = num(args, 0)?;
                let h = ((target - times[times.len() - 1]) / step).round().max(0.0) as usize;
                return Ok(FValue::number(ets_predict(&fit, period, h)));
            }

            if name == "FORECAST.ETS.CONFINT" {
                let target = num(args, 0)?;
                let conf = match args.get(3) {
                    Some(a) => a.first().to_number().unwrap_or(0.95),
                    None => 0.95,
                };
                if !(0.0..1.0).contains(&conf) {
                    return Err(ErrKind::Num);
                }
                let z = super::dist::norm_inv(0.5 + conf / 2.0);
                let rmse = fit.rmse.max(0.0);
                let h = ((target - times[times.len() - 1]) / step).round().max(1.0);
                return Ok(FValue::number(z * rmse * h.sqrt()));
            }

            // FORECAST.ETS.STAT
            let which = int_arg(args, 2)?;
            Ok(FValue::number(match which {
                1 => fit.alpha,
                2 => fit.beta,
                3 => fit.gamma,
                4 => fit.mase,
                5 => fit.smape,
                6 => fit.mae,
                7 => fit.rmse,
                _ => return Err(ErrKind::Num),
            }))
        }),
        _ => return None,
    };
    Some(v)
}

// ---------------------------------------------------------------- 工程：进制

fn to_radix(mut n: u64, radix: u32) -> String {
    if n == 0 {
        return "0".into();
    }
    let digits = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let mut out = Vec::new();
    while n > 0 {
        out.push(digits[(n % radix as u64) as usize]);
        n /= radix as u64;
    }
    out.reverse();
    String::from_utf8(out).unwrap()
}

fn from_radix(s: &str, radix: u32) -> Result<u64, ErrKind> {
    let mut v: u64 = 0;
    for c in s.trim().chars() {
        let d = c.to_digit(radix).ok_or(ErrKind::Num)?;
        v = v.checked_mul(radix as u64).ok_or(ErrKind::Num)? + d as u64;
    }
    Ok(v)
}

fn base_convert(name: &str, args: &[Arg]) -> Result<FValue, ErrKind> {
    // Excel 限制：BIN 10 位、OCT 10 位、HEX 10 位，负数用补码
    let (from_radix_n, bits_of, to_radix_n): (u32, u32, u32) = match name {
        "BIN2DEC" => (2, 10, 10),
        "BIN2HEX" => (2, 10, 16),
        "BIN2OCT" => (2, 10, 8),
        "OCT2DEC" => (8, 30, 10),
        "OCT2HEX" => (8, 30, 16),
        "OCT2BIN" => (8, 30, 2),
        "HEX2DEC" => (16, 40, 10),
        "HEX2BIN" => (16, 40, 2),
        "HEX2OCT" => (16, 40, 8),
        "DEC2BIN" => (10, 0, 2),
        "DEC2HEX" => (10, 0, 16),
        "DEC2OCT" => (10, 0, 8),
        _ => return Err(ErrKind::Name),
    };

    if name.starts_with("DEC2") {
        let n = num(args, 0)?.trunc() as i64;
        let target_bits = match to_radix_n {
            2 => 10,
            8 => 30,
            _ => 40,
        };
        let max_pos = (1i64 << (target_bits - 1)) - 1;
        let min_neg = -(1i64 << (target_bits - 1));
        if n > max_pos || n < min_neg {
            return Err(ErrKind::Num);
        }
        let v = if n < 0 {
            ((1i64 << target_bits) + n) as u64
        } else {
            n as u64
        };
        let s = to_radix(v, to_radix_n);
        return Ok(if n == 0 { FValue::Text("0".into()) } else { FValue::Text(s.into()) });
    }

    let s = text(args, 0)?;
    let raw = from_radix(&s, from_radix_n)?;
    let negative = (raw >> (bits_of - 1)) & 1 == 1 && s.trim().len() as u32 >= bits_of / 4;
    let signed = if negative {
        raw as i64 - (1i64 << bits_of)
    } else {
        raw as i64
    };

    if to_radix_n == 10 {
        return Ok(FValue::number(signed as f64));
    }
    let bits_out = if to_radix_n == 2 { 10 } else { 30 };
    if signed < 0 && (-signed) > (1i64 << (bits_out - 1)) {
        return Err(ErrKind::Num);
    }
    let v = if signed < 0 {
        ((1i64 << bits_out) + signed) as u64
    } else {
        signed as u64
    };
    Ok(FValue::Text(to_radix(v, to_radix_n).into()))
}

// ---------------------------------------------------------------- 复数

#[derive(Clone, Copy, Debug)]
struct Complex {
    re: f64,
    im: f64,
}

fn parse_complex(s: &str) -> Result<Complex, ErrKind> {
    let t: String = s.trim().replace(' ', "");
    if t.is_empty() {
        return Ok(Complex { re: 0.0, im: 0.0 });
    }
    if !t.contains('i') && !t.contains('j') {
        return Ok(Complex { re: t.parse().map_err(|_| ErrKind::Num)?, im: 0.0 });
    }
    let body = t.trim_end_matches(['i', 'j']);
    // 找中间的分隔符（跳过开头的正负号）
    let chars: Vec<char> = body.chars().collect();
    let mut split = None;
    for i in (1..chars.len()).rev() {
        if chars[i] == '+' || chars[i] == '-' {
            split = Some(i);
            break;
        }
    }
    let (re_s, im_s) = match split {
        Some(i) => (chars[..i].iter().collect::<String>(), chars[i..].iter().collect::<String>()),
        None => ("0".to_string(), body.to_string()),
    };
    let re = if re_s.is_empty() || re_s == "+" { 0.0 } else { re_s.parse().map_err(|_| ErrKind::Num)? };
    let im = match im_s.as_str() {
        "" | "+" => 1.0,
        "-" => -1.0,
        _ => im_s.parse().map_err(|_| ErrKind::Num)?,
    };
    Ok(Complex { re, im })
}

fn fmt_complex(c: Complex) -> String {
    let n = |x: f64| crate::model::format_number(x);
    if c.im == 0.0 {
        return n(c.re);
    }
    if c.re == 0.0 {
        return format!("{}i", n(c.im));
    }
    if c.im > 0.0 {
        format!("{}+{}i", n(c.re), n(c.im))
    } else {
        format!("{}{}i", n(c.re), n(c.im))
    }
}

fn complex_fn(name: &str, args: &[Arg]) -> Result<FValue, ErrKind> {
    let get = |i: usize| -> Result<Complex, ErrKind> { parse_complex(&text(args, i)?) };
    let out = match name {
        "COMPLEX" => {
            let re = num(args, 0)?;
            let im = num(args, 1)?;
            let suffix = args.get(2).map(|a| a.first().to_text().unwrap_or_default()).unwrap_or_default();
            let mut s = fmt_complex(Complex { re, im });
            if suffix == "j" {
                s = s.replace('i', "j");
            }
            return Ok(FValue::Text(s.into()));
        }
        "IMREAL" => FValue::number(get(0)?.re),
        "IMAGINARY" => FValue::number(get(0)?.im),
        "IMABS" => FValue::number(get(0)?.re.hypot(get(0)?.im)),
        "IMARGUMENT" => {
            let c = get(0)?;
            if c.re == 0.0 && c.im == 0.0 {
                return Err(ErrKind::Div0);
            }
            FValue::number(c.im.atan2(c.re))
        }
        "IMCONJUGATE" => {
            let c = get(0)?;
            FValue::Text(fmt_complex(Complex { re: c.re, im: -c.im }).into())
        }
        "IMADD" | "IMSUB" | "IMMUL" | "IMDIV" => {
            let a = get(0)?;
            let b = get(1)?;
            let r = match name {
                "IMADD" => Complex { re: a.re + b.re, im: a.im + b.im },
                "IMSUB" => Complex { re: a.re - b.re, im: a.im - b.im },
                "IMMUL" => Complex {
                    re: a.re * b.re - a.im * b.im,
                    im: a.re * b.im + a.im * b.re,
                },
                _ => {
                    let d = b.re * b.re + b.im * b.im;
                    if d == 0.0 {
                        return Err(ErrKind::Num);
                    }
                    Complex {
                        re: (a.re * b.re + a.im * b.im) / d,
                        im: (a.im * b.re - a.re * b.im) / d,
                    }
                }
            };
            FValue::Text(fmt_complex(r).into())
        }
        "IMPOWER" => {
            let a = get(0)?;
            let n = num(args, 1)?;
            let r = a.re.hypot(a.im);
            let theta = a.im.atan2(a.re);
            let rn = r.powf(n);
            FValue::Text(fmt_complex(Complex {
                re: rn * (n * theta).cos(),
                im: rn * (n * theta).sin(),
            }).into())
        }
        "IMSQRT" => {
            let a = get(0)?;
            let r = a.re.hypot(a.im).sqrt();
            let theta = a.im.atan2(a.re) / 2.0;
            FValue::Text(fmt_complex(Complex { re: r * theta.cos(), im: r * theta.sin() }).into())
        }
        "IMEXP" => {
            let a = get(0)?;
            let e = a.re.exp();
            FValue::Text(fmt_complex(Complex { re: e * a.im.cos(), im: e * a.im.sin() }).into())
        }
        "IMLN" | "IMLOG10" | "IMLOG2" => {
            let a = get(0)?;
            let r = a.re.hypot(a.im);
            if r == 0.0 {
                return Err(ErrKind::Num);
            }
            let base = match name {
                "IMLOG10" => 10f64.ln(),
                "IMLOG2" => 2f64.ln(),
                _ => 1.0,
            };
            FValue::Text(fmt_complex(Complex {
                re: r.ln() / base,
                im: a.im.atan2(a.re) / base,
            }).into())
        }
        "IMSIN" | "IMCOS" | "IMTAN" => {
            let a = get(0)?;
            let (s_re, s_im) = (a.re.sin() * a.im.cosh(), a.re.cos() * a.im.sinh());
            let (c_re, c_im) = (a.re.cos() * a.im.cosh(), -a.re.sin() * a.im.sinh());
            let r = if name == "IMSIN" {
                Complex { re: s_re, im: s_im }
            } else if name == "IMCOS" {
                Complex { re: c_re, im: c_im }
            } else {
                let d = c_re * c_re + c_im * c_im;
                if d == 0.0 {
                    return Err(ErrKind::Num);
                }
                Complex {
                    re: (s_re * c_re + s_im * c_im) / d,
                    im: (s_im * c_re - s_re * c_im) / d,
                }
            };
            FValue::Text(fmt_complex(r).into())
        }
        "IMSUM" | "IMPRODUCT" => {
            let mut acc = if name == "IMSUM" {
                Complex { re: 0.0, im: 0.0 }
            } else {
                Complex { re: 1.0, im: 0.0 }
            };
            for a in args.iter() {
                for v in a.slice() {
                    let c = parse_complex(&v.display())?;
                    acc = if name == "IMSUM" {
                        Complex { re: acc.re + c.re, im: acc.im + c.im }
                    } else {
                        Complex {
                            re: acc.re * c.re - acc.im * c.im,
                            im: acc.re * c.im + acc.im * c.re,
                        }
                    };
                }
            }
            FValue::Text(fmt_complex(acc).into())
        }
        _ => return Err(ErrKind::Name),
    };
    Ok(out)
}

trait RoundTo {
    fn round_to(self, digits: i32) -> f64;
}

impl RoundTo for f64 {
    fn round_to(self, digits: i32) -> f64 {
        let f = 10f64.powi(digits);
        (self * f).round() / f
    }
}

// ---------------------------------------------------------------- 数据库函数

fn database_fn(name: &str, args: &[Arg]) -> Result<FValue, ErrKind> {
    let db = args.first().ok_or(ErrKind::Value)?;
    let (rows, cols) = range_dims(db);
    let field_arg = arg(args, 1);
    let field_idx = match &field_arg {
        FValue::Number(n) => (*n as usize).saturating_sub(1),
        FValue::Text(s) => {
            let mut found = None;
            for c in 0..cols {
                if range_get(db, 0, c).display().eq_ignore_ascii_case(s) {
                    found = Some(c);
                    break;
                }
            }
            found.ok_or(ErrKind::Value)?
        }
        _ => return Err(ErrKind::Value),
    };
    if field_idx >= cols {
        return Err(ErrKind::Value);
    }
    let crit = args.get(2).ok_or(ErrKind::Value)?;
    let (crows, ccols) = range_dims(crit);

    // 条件表头对应的数据库列
    let mut crit_cols: Vec<(usize, usize)> = Vec::new(); // (crit_col, db_col)
    for cc in 0..ccols {
        let header = range_get(crit, 0, cc).display();
        for dc in 0..cols {
            if range_get(db, 0, dc).display().eq_ignore_ascii_case(&header) {
                crit_cols.push((cc, dc));
                break;
            }
        }
    }
    if crit_cols.is_empty() {
        return Err(ErrKind::Value);
    }

    let row_matches = |r: usize| -> bool {
        // 条件行之间是 OR，同一行内是 AND
        for cr in 1..crows {
            let mut all = true;
            for (cc, dc) in &crit_cols {
                let cond = range_get(crit, cr, *cc);
                if matches!(cond, FValue::Empty) {
                    continue;
                }
                let target = range_get(db, r, *dc);
                if !match_criteria(&target, &cond.display()) {
                    all = false;
                    break;
                }
            }
            if all {
                return true;
            }
        }
        false
    };

    let mut vals: Vec<FValue> = Vec::new();
    for r in 1..rows {
        if row_matches(r) {
            vals.push(range_get(db, r, field_idx));
        }
    }

    match name {
        "DCOUNT" => Ok(FValue::number(
            vals.iter().filter(|v| matches!(v, FValue::Number(_))).count() as f64,
        )),
        "DCOUNTA" => Ok(FValue::number(
            vals.iter().filter(|v| !matches!(v, FValue::Empty)).count() as f64,
        )),
        "DGET" => {
            if vals.is_empty() {
                return Err(ErrKind::Value);
            }
            if vals.len() > 1 {
                return Err(ErrKind::Num);
            }
            Ok(vals[0].clone())
        }
        _ => {
            let nums: Vec<f64> = vals
                .iter()
                .filter_map(|v| match v {
                    FValue::Number(n) => Some(*n),
                    _ => None,
                })
                .collect();
            let out = match name {
                "DSUM" => nums.iter().sum(),
                "DPRODUCT" => {
                    if nums.is_empty() {
                        0.0
                    } else {
                        nums.iter().product()
                    }
                }
                "DAVERAGE" => {
                    if nums.is_empty() {
                        return Err(ErrKind::Div0);
                    }
                    nums.iter().sum::<f64>() / nums.len() as f64
                }
                "DMAX" => nums.iter().cloned().fold(f64::NEG_INFINITY, f64::max),
                "DMIN" => nums.iter().cloned().fold(f64::INFINITY, f64::min),
                "DSTDEV" | "DSTDEVP" | "DVAR" | "DVARP" => {
                    let sample = name == "DSTDEV" || name == "DVAR";
                    let sd = super::functions::std_dev(&nums, sample)?;
                    if name == "DVAR" || name == "DVARP" {
                        sd * sd
                    } else {
                        sd
                    }
                }
                _ => return Err(ErrKind::Name),
            };
            Ok(FValue::number(if out.is_infinite() { 0.0 } else { out }))
        }
    }
}



fn binom_coef(n: usize, k: usize) -> f64 {
    if k > n {
        return 0.0;
    }
    let k = k.min(n - k);
    let mut acc = 1.0f64;
    for i in 0..k {
        acc = acc * (n - i) as f64 / (i + 1) as f64;
    }
    acc
}

/// ISO 8601 周数（基于纯公历日序计算，避免 1904 体系年初跨回 1903 时出现负序列号）
fn iso_week(y: i32, m: u32, d: u32) -> u32 {
    let days = super::functions::days_from_civil(y, m, d);
    // 1970-01-01 (days = 0) 为周四；映射到 ISO 星期 1=周一 .. 7=周日
    let iso_wd = (days + 3).rem_euclid(7) + 1;
    let thursday = days + (4 - iso_wd);
    let (ty, _, _) = super::functions::civil_from_days(thursday);
    let jan1 = super::functions::days_from_civil(ty, 1, 1);
    ((thursday - jan1) / 7 + 1) as u32
}


/// 票息框架：返回 (上一票息日, 结算日, 下一票息日, 剩余票息次数)
/// 从到期日按 12/freq 个月往前推，票息日序列 d_j = maturity - j*step。
fn coupon_frame(sys: DateSystem, settlement: f64, maturity: f64, freq: i64) -> Result<(f64, f64, f64, usize), ErrKind> {
    let step = (12 / freq.max(1)) as u32;
    if step == 0 {
        return Err(ErrKind::Num);
    }
    let (my, mm, md) = serial_to_date_in(sys, maturity).ok_or(ErrKind::Num)?;
    let at = |j: u32| -> Option<f64> {
        let (y, m, d) = months_back(my, mm, md, j * step);
        date_to_serial_in(sys, y, m, d)
    };
    // 票息日随时间递减，找到第一个不晚于结算日的下标 jp
    let mut jp: u32 = 0;
    loop {
        let d = at(jp).ok_or(ErrKind::Num)?;
        if d <= settlement {
            break;
        }
        jp += 1;
        if jp > 2000 {
            return Err(ErrKind::Num);
        }
    }
    if jp == 0 {
        return Err(ErrKind::Num);
    }
    let pcd = at(jp).ok_or(ErrKind::Num)?;
    let ncd = at(jp - 1).ok_or(ErrKind::Num)?;
    if ncd <= pcd {
        return Err(ErrKind::Num);
    }
    Ok((pcd, settlement, ncd, jp as usize))
}

/// 往前推 n 个月，日取不超过原日的最小值
fn months_back(y: i32, m: u32, d: u32, n: u32) -> (i32, u32, u32) {
    let total = (y as i64) * 12 + (m as i64 - 1) - n as i64;
    let ny = total.div_euclid(12) as i32;
    let nm = (total.rem_euclid(12) + 1) as u32;
    let maxd = days_in_month(ny, nm);
    (ny, nm, d.min(maxd))
}

/// 按月偏移（正数向后、负数向前），若原日期是月末则保持月末（Excel 债券准付息日规则）
fn shift_months_eom(y: i32, m: u32, d: u32, delta_months: i64, eom: bool) -> (i32, u32, u32) {
    let total = (y as i64) * 12 + (m as i64 - 1) + delta_months;
    let ny = total.div_euclid(12) as i32;
    let nm = (total.rem_euclid(12) + 1) as u32;
    let maxd = days_in_month(ny, nm);
    let nd = if eom { maxd } else { d.min(maxd) };
    (ny, nm, nd)
}

/// 按 Excel / ODFF 准付息期（quasi-coupon period）规范计算 ACCRINT：
/// `par * (rate / freq) * sum(A_i / NL_i)`。
/// - `calc_method == false && settlement > first_int` 时仅从 `first_int` 计息至 `settlement`；
/// - 否则从 `issue` 计息至 `settlement`（按以 `first_int` 为锚点的准付息期分段累计）。
#[allow(clippy::too_many_arguments)]
fn accrint_excel(
    sys: DateSystem,
    issue: f64,
    first_int: f64,
    settlement: f64,
    rate: f64,
    par: f64,
    freq: i64,
    basis: i32,
    calc_method: bool,
) -> Result<f64, ErrKind> {
    let start = if !calc_method && settlement > first_int {
        first_int
    } else {
        issue
    };
    if start >= settlement {
        return Ok(0.0);
    }
    let step = (12 / freq) as i64;
    let (fy, fm, fd) = serial_to_date_in(sys, first_int).ok_or(ErrKind::Num)?;
    let is_eom = fd == days_in_month(fy, fm);
    let quasi_date = |k: i64| -> Result<f64, ErrKind> {
        let (y, m, d) = shift_months_eom(fy, fm, fd, k * step, is_eom);
        date_to_serial_in(sys, y, m, d).ok_or(ErrKind::Num)
    };

    // 找到包含 `start` 的准付息期下标 k，满足 quasi_date(k) <= start < quasi_date(k + 1)
    let mut k: i64 = 0;
    if start < first_int {
        while quasi_date(k)? > start {
            k -= 1;
            if k < -4000 {
                return Err(ErrKind::Num);
            }
        }
    } else {
        while quasi_date(k + 1)? <= start {
            k += 1;
            if k > 4000 {
                return Err(ErrKind::Num);
            }
        }
    }

    let freq_f = freq as f64;
    let mut sum_ratio = 0.0;
    let mut steps = 0usize;
    loop {
        let p_start = quasi_date(k)?;
        let p_end = quasi_date(k + 1)?;
        if p_end <= p_start {
            return Err(ErrKind::Num);
        }
        let seg_start = start.max(p_start);
        let seg_end = settlement.min(p_end);
        if seg_end > seg_start {
            let (a_days, nl_days) = match basis {
                0 | 4 => {
                    // US 30/360 (0) 或 Euro 30/360 (4)：直接复用 year_fraction_in 的 30/360 天数口径
                    let days = super::functions::year_fraction_in(sys, seg_start, seg_end, basis)? * 360.0;
                    (days, 360.0 / freq_f)
                }
                1 => (seg_end - seg_start, p_end - p_start),
                2 => (seg_end - seg_start, 360.0 / freq_f),
                3 => (seg_end - seg_start, 365.0 / freq_f),
                _ => return Err(ErrKind::Num),
            };
            if nl_days > 0.0 {
                sum_ratio += a_days / nl_days;
            }
        }
        if p_end >= settlement {
            break;
        }
        k += 1;
        steps += 1;
        if steps > 4000 {
            return Err(ErrKind::Num);
        }
    }
    Ok(par * (rate / freq_f) * sum_ratio)
}

fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ => {
            if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 {
                29
            } else {
                28
            }
        }
    }
}


// ---------------------------------------------------------------- 不规则票息

struct Cashflows {
    /// (距今期数, 现金流)
    items: Vec<(f64, f64)>,
    /// 最后一笔本金的折现期数
    last_t: f64,
    /// 应计利息
    accrued: f64,
}

/// 生成现金流。odd_first=true 表示首个付息期不规则（issue → first_coupon），
/// 否则表示最后一个付息期不规则（last_interest → maturity）。
fn odd_cashflows(
    sys: DateSystem,
    settlement: f64,
    maturity: f64,
    anchor: f64,
    rate: f64,
    freq: i64,
    odd_first: bool,
) -> Result<Cashflows, ErrKind> {
    let step = (12 / freq.max(1)) as u32;
    if step == 0 {
        return Err(ErrKind::Num);
    }
    let (ay, am, ad) = serial_to_date_in(sys, anchor).ok_or(ErrKind::Num)?;
    let date_at = |j: i64| -> Option<f64> {
        let (y, m, d) = if j >= 0 {
            months_fwd(ay, am, ad, (j as u32) * step)
        } else {
            months_back(ay, am, ad, ((-j) as u32) * step)
        };
        date_to_serial_in(sys, y, m, d)
    };

    // 常规期长度（按锚点后一个周期算）
    let normal = date_at(1).ok_or(ErrKind::Num)? - anchor;
    if normal <= 0.0 {
        return Err(ErrKind::Num);
    }

    let mut dates: Vec<f64> = Vec::new();
    if odd_first {
        // 付息日从 first_coupon 起算，一直排到到期
        let mut j = 0i64;
        loop {
            let d = date_at(j).ok_or(ErrKind::Num)?;
            if d > maturity + 0.5 {
                break;
            }
            if d >= maturity - 0.5 {
                dates.push(maturity);
                break;
            }
            dates.push(d);
            j += 1;
            if j > 2000 {
                return Err(ErrKind::Num);
            }
        }
    } else {
        // 常规票息排到 last_interest，再补一个到期日（末期不规则）
        let mut back = 0i64;
        while date_at(-back).map(|d| d > settlement).unwrap_or(false) {
            back += 1;
            if back > 2000 {
                return Err(ErrKind::Num);
            }
        }
        // 结算日之后的票息日：从 -back+1 到 0
        let mut j = -(back - 1);
        while j <= 0 {
            if let Some(d) = date_at(j) {
                if d > settlement + 0.5 {
                    dates.push(d);
                }
            }
            j += 1;
        }
        dates.push(maturity);
    }

    let mut items = Vec::new();
    let mut accrued = 0.0;
    let mut t_acc = 0.0;
    let mut prev = if odd_first { anchor } else { settlement };
    for (i, d) in dates.iter().enumerate() {
        let period_days = d - prev;
        // 与标准期等长（±3 天）时按整期计，避免天数取整造成的漂移
        let frac = if (period_days - normal).abs() <= 3.0 {
            1.0
        } else {
            period_days / normal
        };
        t_acc += frac;
        let coupon = 100.0 * rate / freq as f64 * frac;
        if odd_first && i == 0 && settlement < *d {
            accrued = coupon * ((settlement - anchor).max(0.0) / period_days.max(1.0));
        }
        items.push((t_acc, coupon));
        prev = *d;
    }

    let last_t = t_acc;
    Ok(Cashflows { items, last_t, accrued })
}

fn months_fwd(y: i32, m: u32, d: u32, n: u32) -> (i32, u32, u32) {
    let total = (y as i64) * 12 + (m as i64 - 1) + n as i64;
    let ny = total.div_euclid(12) as i32;
    let nm = (total.rem_euclid(12) + 1) as u32;
    let maxd = days_in_month(ny, nm);
    (ny, nm, d.min(maxd))
}

// ---------------------------------------------------------------- 贝塞尔

/// I_n / J_n：级数展开
fn bessel_ji(n: u32, x: f64, is_i: bool) -> f64 {
    let half = x / 2.0;
    let mut term = 1.0f64;
    for k in 1..=n {
        term *= half / k as f64;
    }
    let mut sum = term;
    let mut k = 0u32;
    loop {
        k += 1;
        term *= half * half / ((k as f64) * (k + n) as f64);
        let add = if is_i || k % 2 == 0 { term } else { -term };
        sum += add;
        if term.abs() < 1e-17 * sum.abs().max(1e-300) || k > 500 {
            break;
        }
    }
    sum
}

/// K_n / Y_n：用积分表示，Simpson 求积
/// K_n(x) = ∫₀^∞ e^{-x·cosh t}·cosh(n t) dt
/// Y_n(x) = (1/π)∫₀^π sin(x·sinθ − nθ)dθ − (1/π)∫₀^∞ [e^{nt} + (−1)^n e^{-nt}]·e^{-x·sinh t} dt
fn bessel_ky(n: u32, x: f64, is_k: bool) -> Result<f64, ErrKind> {
    let nn = n as f64;
    if is_k {
        let f = |t: f64| -> f64 {
            let ch = t.cosh();
            (-x * ch).exp() * (nn * t).cosh()
        };
        // 找到积分上限：被积函数足够小
        let mut tmax = 2.0;
        while f(tmax) > 1e-15 && tmax < 40.0 {
            tmax += 0.5;
        }
        Ok(simpson(&f, 0.0, tmax, 4000))
    } else {
        let f1 = |theta: f64| -> f64 { (x * theta.sin() - nn * theta).sin() };
        let i1 = simpson(&f1, 0.0, std::f64::consts::PI, 4000);
        let sign = if n % 2 == 0 { 1.0 } else { -1.0 };
        let f2 = |t: f64| -> f64 {
            let e = (nn * t).exp() + sign * (-nn * t).exp();
            e * (-x * t.sinh()).exp()
        };
        let mut tmax = 2.0;
        while (f2(tmax) > 1e-15 || !f2(tmax).is_finite()) && tmax < 30.0 {
            tmax += 0.5;
        }
        let i2 = simpson(&f2, 0.0, tmax, 4000);
        Ok((i1 - i2) / std::f64::consts::PI)
    }
}

fn simpson<F: Fn(f64) -> f64>(f: &F, a: f64, b: f64, n: usize) -> f64 {
    let n = if n % 2 == 0 { n } else { n + 1 };
    let h = (b - a) / n as f64;
    let mut s = f(a) + f(b);
    for i in 1..n {
        let x = a + h * i as f64;
        s += if i % 2 == 0 { 2.0 * f(x) } else { 4.0 * f(x) };
    }
    s * h / 3.0
}


// ---------------------------------------------------------------- ETS

struct EtsFit {
    alpha: f64,
    beta: f64,
    gamma: f64,
    level: f64,
    trend: f64,
    season: Vec<f64>,
    mae: f64,
    rmse: f64,
    mase: f64,
    smape: f64,
    n: usize,
}

/// 用自相关找季节长度：先去掉线性趋势，再取第一个显著局部峰
fn detect_seasonality(vals: &[f64]) -> usize {
    let n = vals.len();
    if n < 8 {
        return 1;
    }
    // 最小二乘去趋势
    let xs: Vec<f64> = (0..n).map(|i| i as f64).collect();
    let mx = xs.iter().sum::<f64>() / n as f64;
    let my = vals.iter().sum::<f64>() / n as f64;
    let mut num = 0.0;
    let mut den = 0.0;
    for i in 0..n {
        num += (xs[i] - mx) * (vals[i] - my);
        den += (xs[i] - mx).powi(2);
    }
    let slope = if den > 0.0 { num / den } else { 0.0 };
    let dev: Vec<f64> = (0..n).map(|i| vals[i] - (my + slope * (xs[i] - mx))).collect();
    let total: f64 = dev.iter().map(|d| d * d).sum();
    if total <= 1e-12 {
        return 1;
    }
    let max_lag = (n / 2).max(3);
    let mut r = vec![0.0; max_lag + 2];
    for lag in 2..=max_lag {
        let mut acc = 0.0;
        for i in 0..(n - lag) {
            acc += dev[i] * dev[i + lag];
        }
        r[lag] = acc / total;
    }
    for lag in 3..=max_lag {
        let left = r[lag - 1];
        let right = if lag + 1 <= max_lag { r[lag + 1] } else { -1.0 };
        if r[lag] >= left && r[lag] > right && r[lag] > 0.3 {
            return lag;
        }
    }
    1
}

fn ets_run(vals: &[f64], period: usize, alpha: f64, beta: f64, gamma: f64) -> (Vec<f64>, f64, f64, Vec<f64>) {
    let m = period.max(1);
    let n = vals.len();
    let init_level = if n >= m {
        vals[..m].iter().sum::<f64>() / m as f64
    } else {
        vals[0]
    };
    let init_trend = if n >= 2 * m {
        (vals[m..2 * m].iter().sum::<f64>() - vals[..m].iter().sum::<f64>()) / (m * m) as f64
    } else {
        0.0
    };
    let mut season = vec![0.0; m];
    if m > 1 {
        // 按整周期去均值初始化，避免把趋势混进季节项
        let mut acc = vec![0.0; m];
        let mut cnt = vec![0.0; m];
        let cycles = n / m;
        for c in 0..cycles.max(1) {
            let lo = c * m;
            let hi = ((c + 1) * m).min(n);
            if hi <= lo {
                break;
            }
            let cm = vals[lo..hi].iter().sum::<f64>() / (hi - lo) as f64;
            for i in lo..hi {
                acc[i % m] += vals[i] - cm;
                cnt[i % m] += 1.0;
            }
        }
        for i in 0..m {
            season[i] = if cnt[i] > 0.0 { acc[i] / cnt[i] } else { 0.0 };
        }
        // 季节项均值归零
        let sm = season.iter().sum::<f64>() / m as f64;
        for x in season.iter_mut() {
            *x -= sm;
        }
    }
    let mut level = init_level;
    let mut trend = init_trend;
    let mut fitted = Vec::with_capacity(n);
    for t in 0..n {
        let s = if m > 1 { season[t % m] } else { 0.0 };
        let pred = level + trend + s;
        fitted.push(pred);
        let err = vals[t] - pred;
        let new_level = alpha * (vals[t] - s) + (1.0 - alpha) * (level + trend);
        let new_trend = beta * (new_level - level) + (1.0 - beta) * trend;
        if m > 1 {
            season[t % m] = gamma * (vals[t] - new_level) + (1.0 - gamma) * s;
        }
        level = new_level;
        trend = new_trend;
    }
    (fitted, level, trend, season)
}

fn ets_fit(vals: &[f64], period: usize) -> Result<EtsFit, ErrKind> {
    let m = period.max(1);
    if vals.len() < m + 2 {
        return Err(ErrKind::Num);
    }
    // 粗网格搜索平滑系数，目标是 SSE 最小
    let mut best = (f64::INFINITY, 0.3, 0.1, 0.3);
    let grid: Vec<f64> = (1..=19).map(|i| i as f64 * 0.05).collect();
    for a in grid.iter().copied() {
        for b in grid.iter().copied() {
            for g in if m > 1 { grid.clone() } else { vec![0.0] } {
                let (fitted, _, _, _) = ets_run(vals, m, a, b, g);
                let sse: f64 = fitted.iter().zip(vals).map(|(f, v)| (v - f).powi(2)).sum();
                if sse < best.0 {
                    best = (sse, a, b, g);
                }
            }
        }
    }
    let (_, alpha, beta, gamma) = best;
    let (fitted, level, trend, season) = ets_run(vals, m, alpha, beta, gamma);

    // 误差指标：跳过前 m 期（季节初始化不准）
    let start = m.min(vals.len() - 1);
    let errs: Vec<f64> = (start..vals.len()).map(|i| vals[i] - fitted[i]).collect();
    let n = errs.len().max(1) as f64;
    let mae = errs.iter().map(|e| e.abs()).sum::<f64>() / n;
    let rmse = (errs.iter().map(|e| e * e).sum::<f64>() / n).sqrt();
    let smape = (start..vals.len())
        .map(|i| {
            let denom = (vals[i].abs() + fitted[i].abs()).max(1e-9);
            2.0 * (vals[i] - fitted[i]).abs() / denom
        })
        .sum::<f64>()
        / n;
    // MASE：相对于「上一步预测」的朴素误差
    let naive: f64 = (1..vals.len())
        .map(|i| (vals[i] - vals[i - 1]).abs())
        .sum::<f64>()
        / (vals.len() - 1).max(1) as f64;
    let mase = if naive > 0.0 { mae / naive } else { 0.0 };
    Ok(EtsFit { alpha, beta, gamma, level, trend, season, mae, rmse, mase, smape, n: vals.len() })
}

fn ets_predict(fit: &EtsFit, period: usize, h: usize) -> f64 {
    let m = period.max(1);
    let s = if m > 1 {
        // 观测索引是 0..n-1，第 h 步对应索引 n-1+h
        fit.season[(fit.n + h - 1) % m]
    } else {
        0.0
    };
    fit.level + (h as f64) * fit.trend + s
}

// ---------------------------------------------------------------- 回归辅助

fn pearson(x: &[f64], y: &[f64]) -> Result<f64, ErrKind> {
    let n = x.len().min(y.len());
    if n < 2 {
        return Err(ErrKind::Div0);
    }
    let mx = x[..n].iter().sum::<f64>() / n as f64;
    let my = y[..n].iter().sum::<f64>() / n as f64;
    let mut num = 0.0;
    let mut dx = 0.0;
    let mut dy = 0.0;
    for i in 0..n {
        num += (x[i] - mx) * (y[i] - my);
        dx += (x[i] - mx).powi(2);
        dy += (y[i] - my).powi(2);
    }
    if dx == 0.0 || dy == 0.0 {
        return Err(ErrKind::Div0);
    }
    Ok(num / (dx.sqrt() * dy.sqrt()))
}

fn linfit(x: &[f64], y: &[f64]) -> Result<(f64, f64), ErrKind> {
    let n = x.len().min(y.len());
    if n < 2 {
        return Err(ErrKind::Div0);
    }
    let mx = x[..n].iter().sum::<f64>() / n as f64;
    let my = y[..n].iter().sum::<f64>() / n as f64;
    let mut num = 0.0;
    let mut den = 0.0;
    for i in 0..n {
        num += (x[i] - mx) * (y[i] - my);
        den += (x[i] - mx).powi(2);
    }
    if den == 0.0 {
        return Err(ErrKind::Div0);
    }
    let m = num / den;
    Ok((m, my - m * mx))
}

// ---------------------------------------------------------------- 单位换算

fn convert_unit(v: f64, from: &str, to: &str) -> Result<FValue, ErrKind> {
    let f = from.trim();
    let t = to.trim();
    if f == t {
        return Ok(FValue::number(v));
    }
    let temp = |u: &str| -> Option<char> {
        match u {
            "C" | "cel" => Some('C'),
            "F" | "fah" => Some('F'),
            "K" | "kel" => Some('K'),
            _ => None,
        }
    };
    if let (Some(a), Some(b)) = (temp(f), temp(t)) {
        let celsius = match a {
            'C' => v,
            'F' => (v - 32.0) * 5.0 / 9.0,
            _ => v - 273.15,
        };
        return Ok(FValue::number(match b {
            'C' => celsius,
            'F' => celsius * 9.0 / 5.0 + 32.0,
            _ => celsius + 273.15,
        }));
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Dim {
        Length,
        Mass,
        Time,
        Volume,
        Area,
    }
    let ratio = |u: &str| -> Option<(Dim, f64)> {
        Some(match u {
            "m" => (Dim::Length, 1.0),
            "km" => (Dim::Length, 1000.0),
            "cm" => (Dim::Length, 0.01),
            "mm" => (Dim::Length, 0.001),
            "mi" => (Dim::Length, 1609.344),
            "yd" => (Dim::Length, 0.9144),
            "ft" => (Dim::Length, 0.3048),
            "in" => (Dim::Length, 0.0254),
            "Nmi" => (Dim::Length, 1852.0),
            "g" => (Dim::Mass, 0.001),
            "kg" => (Dim::Mass, 1.0),
            "lbm" => (Dim::Mass, 0.45359237),
            "ozm" => (Dim::Mass, 0.028349523125),
            "ton" => (Dim::Mass, 907.18474),
            "sec" | "s" => (Dim::Time, 1.0),
            "min" => (Dim::Time, 60.0),
            "hr" => (Dim::Time, 3600.0),
            "day" => (Dim::Time, 86400.0),
            "yr" => (Dim::Time, 31_557_600.0),
            "l" | "L" => (Dim::Volume, 1.0),
            "ml" => (Dim::Volume, 0.001),
            "gal" => (Dim::Volume, 3.785411784),
            "qt" => (Dim::Volume, 0.946352946),
            "pt" => (Dim::Volume, 0.473176473),
            "cup" => (Dim::Volume, 0.2365882365),
            "tsp" => (Dim::Volume, 0.00492892159),
            "tbs" => (Dim::Volume, 0.0147867648),
            "m2" => (Dim::Area, 1.0),
            "km2" => (Dim::Area, 1_000_000.0),
            "ha" => (Dim::Area, 10_000.0),
            "ft2" => (Dim::Area, 0.09290304),
            "in2" => (Dim::Area, 0.00064516),
            _ => return None,
        })
    };
    match (ratio(f), ratio(t)) {
        (Some((da, a)), Some((db, b))) if da == db => Ok(FValue::number(v * a / b)),
        _ => Err(ErrKind::Na),
    }
}

/// 财务收益率求根（IRR / XIRR / RATE）：先从 `guess` 出发跑 Newton-Raphson，
/// 不收敛时在分段区间内搜索变号区间并二分，无根则返回 `#NUM!`。
fn solve_financial_root(f: impl Fn(f64) -> f64, df: impl Fn(f64) -> f64, guess: f64) -> Result<f64, ErrKind> {
    let mut x = if guess.is_finite() && guess > -0.9999 { guess } else { 0.1 };
    for _ in 0..80 {
        let fx = f(x);
        if fx.is_finite() && fx.abs() < 1e-10 {
            return Ok(x);
        }
        let d = df(x);
        if !fx.is_finite() || !d.is_finite() || d.abs() < 1e-15 {
            break;
        }
        let next = x - fx / d;
        if !next.is_finite() || next <= -0.999999 || next > 1e6 {
            break;
        }
        if (next - x).abs() < 1e-12 * (1.0 + x.abs()) {
            if f(next).abs() < 1e-5 {
                return Ok(next);
            }
            break;
        }
        x = next;
    }
    // 扫描分段网格寻找变号区间再二分
    const GRID: &[f64] = &[
        -0.999, -0.99, -0.95, -0.9, -0.75, -0.5, -0.25, -0.1, -0.05, 0.0,
        0.05, 0.1, 0.2, 0.5, 1.0, 2.0, 5.0, 10.0, 50.0, 100.0, 1000.0,
    ];
    for w in GRID.windows(2) {
        let (mut a, mut b) = (w[0], w[1]);
        let (mut fa, mut fb) = (f(a), f(b));
        if !fa.is_finite() || !fb.is_finite() {
            continue;
        }
        if fa.abs() < 1e-10 {
            return Ok(a);
        }
        if fb.abs() < 1e-10 {
            return Ok(b);
        }
        if fa * fb < 0.0 {
            for _ in 0..100 {
                let mid = 0.5 * (a + b);
                let fm = f(mid);
                if !fm.is_finite() {
                    break;
                }
                if fm.abs() < 1e-10 || (b - a).abs() < 1e-13 * (1.0 + mid.abs()) {
                    return Ok(mid);
                }
                if fa * fm <= 0.0 {
                    b = mid;
                    fb = fm;
                } else {
                    a = mid;
                    fa = fm;
                }
            }
            let mid = 0.5 * (a + b);
            if f(mid).abs() < 1e-4 {
                return Ok(mid);
            }
        }
    }
    Err(ErrKind::Num)
}

// ---------------------------------------------------------------- 罗马数字

fn to_roman(mut n: usize) -> String {
    const TABLE: &[(usize, &str)] = &[
        (1000, "M"), (900, "CM"), (500, "D"), (400, "CD"), (100, "C"), (90, "XC"),
        (50, "L"), (40, "XL"), (10, "X"), (9, "IX"), (5, "V"), (4, "IV"), (1, "I"),
    ];
    let mut out = String::new();
    for (v, s) in TABLE {
        while n >= *v {
            out.push_str(s);
            n -= v;
        }
    }
    out
}

fn from_roman(s: &str) -> Option<i64> {
    let val = |c: char| -> Option<i64> {
        Some(match c.to_ascii_uppercase() {
            'I' => 1,
            'V' => 5,
            'X' => 10,
            'L' => 50,
            'C' => 100,
            'D' => 500,
            'M' => 1000,
            _ => return None,
        })
    };
    let chars: Vec<char> = s.chars().collect();
    let mut total = 0;
    let mut prev = 0;
    for c in chars.iter().rev() {
        let v = val(*c)?;
        if v < prev {
            total -= v;
        } else {
            total += v;
            prev = v;
        }
    }
    Some(total)
}

// ---------------------------------------------------------------- Gap #6 辅助：多分隔符 / 多元 OLS / DBCS / 中文数字

fn find_delim_matches(s: &str, delims: &[String], ci: bool) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut i = 0usize;
    let s_low = ci.then(|| s.to_lowercase());
    let d_lows: Vec<String> = if ci {
        delims.iter().map(|d| d.to_lowercase()).collect()
    } else {
        Vec::new()
    };
    while i < s.len() {
        let mut best_len = 0usize;
        if ci {
            // 按字符边界定位，避免 Unicode 大小写字节长度不一致
            let rem = &s[i..];
            for (di, d) in delims.iter().enumerate() {
                if d.is_empty() {
                    continue;
                }
                let dc = d.chars().count();
                let mut end_b = 0usize;
                let mut cnt = 0usize;
                for (bi, ch) in rem.char_indices() {
                    if cnt == dc {
                        break;
                    }
                    end_b = bi + ch.len_utf8();
                    cnt += 1;
                }
                if cnt == dc && rem[..end_b].to_lowercase() == d_lows[di] && end_b > best_len {
                    best_len = end_b;
                }
            }
            let _ = &s_low;
        } else {
            let rem = &s[i..];
            for d in delims {
                if !d.is_empty() && rem.starts_with(d.as_str()) && d.len() > best_len {
                    best_len = d.len();
                }
            }
        }
        if best_len > 0 {
            out.push((i, i + best_len));
            i += best_len;
        } else if let Some(ch) = s[i..].chars().next() {
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn split_by_delims(s: &str, delims: &[String], ci: bool) -> Vec<String> {
    let matches = find_delim_matches(s, delims, ci);
    let mut out = Vec::with_capacity(matches.len() + 1);
    let mut pos = 0usize;
    for (a, b) in matches {
        out.push(s[pos..a].to_string());
        pos = b;
    }
    out.push(s[pos..].to_string());
    out
}

#[inline]
fn dbcs_char_bytes(c: char) -> usize {
    if (c as u32) <= 0x7F { 1 } else { 2 }
}

fn find_ci_wildcard(hay: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    let h_chars: Vec<(usize, char)> = hay.char_indices().collect();
    let n_low: Vec<char> = needle.to_lowercase().chars().collect();
    if !needle.contains('*') && !needle.contains('?') && !needle.contains('~') {
        let h_low: Vec<char> = h_chars
            .iter()
            .map(|(_, c)| c.to_lowercase().next().unwrap_or(*c))
            .collect();
        if n_low.len() > h_low.len() {
            return None;
        }
        for i in 0..=h_low.len() - n_low.len() {
            if h_low[i..i + n_low.len()] == n_low[..] {
                return Some(h_chars[i].0);
            }
        }
        return None;
    }
    // 通配符匹配：从每个起始字符尝试
    for i in 0..=h_chars.len() {
        let bi = h_chars.get(i).map_or(hay.len(), |(b, _)| *b);
        let suffix = &hay[bi..];
        let pat_any = format!("{needle}*");
        if super::functions::wildcard_match_ci(&pat_any, suffix) {
            return Some(bi);
        }
    }
    None
}

fn format_cn_digits(n: u64) -> String {
    const DIG: [char; 10] = ['〇', '一', '二', '三', '四', '五', '六', '七', '八', '九'];
    n.to_string()
        .bytes()
        .map(|b| DIG[(b - b'0') as usize])
        .collect()
}

fn format_cn_number(n: u64, upper: bool) -> String {
    let digs: [char; 10] = if upper {
        ['零', '壹', '贰', '叁', '肆', '伍', '陆', '柒', '捌', '玖']
    } else {
        ['零', '一', '二', '三', '四', '五', '六', '七', '八', '九']
    };
    let units: [&str; 4] = if upper {
        ["", "拾", "佰", "仟"]
    } else {
        ["", "十", "百", "千"]
    };
    let bigs: [&str; 5] = ["", "万", "亿", "兆", "京"];
    if n == 0 {
        return digs[0].to_string();
    }
    let mut groups = Vec::new();
    let mut v = n;
    while v > 0 {
        groups.push((v % 10000) as usize);
        v /= 10000;
    }
    let mut out = String::new();
    let mut need_zero = false;
    for (gi, &g) in groups.iter().enumerate().rev() {
        if g == 0 {
            if !out.is_empty() {
                need_zero = true;
            }
            continue;
        }
        if need_zero || (!out.is_empty() && g < 1000) {
            out.push(digs[0]);
        }
        need_zero = false;
        let ds = [g / 1000, (g / 100) % 10, (g / 10) % 10, g % 10];
        let mut group_started = false;
        let mut inner_zero = false;
        for (pos, &d) in ds.iter().enumerate() {
            let u = 3 - pos;
            if d == 0 {
                if group_started {
                    inner_zero = true;
                }
            } else {
                if inner_zero {
                    out.push(digs[0]);
                    inner_zero = false;
                }
                if !upper && d == 1 && u == 1 && out.is_empty() {
                    out.push_str(units[u]);
                } else {
                    out.push(digs[d]);
                    out.push_str(units[u]);
                }
                group_started = true;
            }
        }
        out.push_str(bigs[gi.min(bigs.len() - 1)]);
    }
    out
}

struct OlsResult {
    slopes: Vec<f64>,
    intercept: f64,
    se_slopes: Vec<f64>,
    se_intercept: f64,
    r2: f64,
    sey: f64,
    f_stat: f64,
    df: f64,
    ss_reg: f64,
    ss_resid: f64,
}

fn extract_ols_x(
    x_arg: Option<&Arg>,
    yr: usize,
    yc: usize,
    horiz_y: bool,
) -> Result<(Vec<Vec<f64>>, usize), ErrKind> {
    let n = yr * yc;
    let Some(a) = x_arg.filter(|a| !matches!(a, Arg::Val(FValue::Empty))) else {
        let rows: Vec<Vec<f64>> = (1..=n).map(|i| vec![i as f64]).collect();
        return Ok((rows, 1));
    };
    let (xr, xc, xd) = a.grid_slice();
    if xr == yr && xc == yc {
        let mut rows = Vec::with_capacity(n);
        for v in xd.iter() {
            rows.push(vec![v.to_number()?]);
        }
        return Ok((rows, 1));
    }
    if horiz_y {
        if xc != yc {
            return Err(ErrKind::Ref);
        }
        let k = xr;
        let mut rows = Vec::with_capacity(xc);
        for j in 0..xc {
            let mut row = Vec::with_capacity(k);
            for i in 0..k {
                row.push(xd[i * xc + j].to_number()?);
            }
            rows.push(row);
        }
        Ok((rows, k))
    } else {
        if xr != yr {
            return Err(ErrKind::Ref);
        }
        let k = xc;
        let mut rows = Vec::with_capacity(xr);
        for i in 0..xr {
            let mut row = Vec::with_capacity(k);
            for j in 0..k {
                row.push(xd[i * xc + j].to_number()?);
            }
            rows.push(row);
        }
        Ok((rows, k))
    }
}

fn ols_fit(ys: &[f64], xs_rows: &[Vec<f64>], k: usize, with_const: bool) -> Result<OlsResult, ErrKind> {
    let n = ys.len();
    if n == 0 || xs_rows.len() != n || k == 0 {
        return Err(ErrKind::Value);
    }
    let p = k + usize::from(with_const);
    // 构建正规方程 X^T X 和 X^T y
    let mut xtx = vec![0.0f64; p * p];
    let mut xty = vec![0.0f64; p];
    for i in 0..n {
        let row = &xs_rows[i];
        for a in 0..p {
            let xa = if a < k { row[a] } else { 1.0 };
            xty[a] += xa * ys[i];
            for b in a..p {
                let xb = if b < k { row[b] } else { 1.0 };
                xtx[a * p + b] += xa * xb;
            }
        }
    }
    for a in 0..p {
        for b in 0..a {
            xtx[a * p + b] = xtx[b * p + a];
        }
    }
    // Gauss-Jordan 求 (X^T X)^-1，同时求解 beta = (X^T X)^-1 X^T y
    let mut aug = vec![0.0f64; p * (2 * p)];
    for i in 0..p {
        for j in 0..p {
            aug[i * 2 * p + j] = xtx[i * p + j];
        }
        aug[i * 2 * p + p + i] = 1.0;
    }
    for col in 0..p {
        let mut piv = col;
        let mut best = aug[col * 2 * p + col].abs();
        for r in (col + 1)..p {
            let v = aug[r * 2 * p + col].abs();
            if v > best {
                best = v;
                piv = r;
            }
        }
        if best < 1e-15 {
            return Err(ErrKind::Num);
        }
        if piv != col {
            for j in 0..(2 * p) {
                aug.swap(col * 2 * p + j, piv * 2 * p + j);
            }
        }
        let diag = aug[col * 2 * p + col];
        for j in 0..(2 * p) {
            aug[col * 2 * p + j] /= diag;
        }
        for r in 0..p {
            if r == col {
                continue;
            }
            let factor = aug[r * 2 * p + col];
            if factor != 0.0 {
                for j in 0..(2 * p) {
                    aug[r * 2 * p + j] -= factor * aug[col * 2 * p + j];
                }
            }
        }
    }
    let mut inv = vec![0.0f64; p * p];
    let mut beta = vec![0.0f64; p];
    for i in 0..p {
        for j in 0..p {
            inv[i * p + j] = aug[i * 2 * p + p + j];
            beta[i] += inv[i * p + j] * xty[j];
        }
    }
    let slopes = beta[..k].to_vec();
    let intercept = if with_const { beta[k] } else { 0.0 };
    let y_mean = ys.iter().sum::<f64>() / n as f64;
    let mut ss_resid = 0.0f64;
    let mut ss_tot = 0.0f64;
    for i in 0..n {
        let mut pred = intercept;
        for j in 0..k {
            pred += slopes[j] * xs_rows[i][j];
        }
        ss_resid += (ys[i] - pred).powi(2);
        ss_tot += if with_const {
            (ys[i] - y_mean).powi(2)
        } else {
            ys[i].powi(2)
        };
    }
    let ss_reg = (ss_tot - ss_resid).max(0.0);
    let r2 = if ss_tot > 0.0 {
        (1.0 - ss_resid / ss_tot).clamp(0.0, 1.0)
    } else {
        1.0
    };
    let df = n.saturating_sub(p) as f64;
    let mse = if df > 0.0 { ss_resid / df } else { 0.0 };
    let sey = mse.sqrt();
    let se_slopes: Vec<f64> = (0..k)
        .map(|j| (mse * inv[j * p + j].max(0.0)).sqrt())
        .collect();
    let se_intercept = if with_const {
        (mse * inv[k * p + k].max(0.0)).sqrt()
    } else {
        0.0
    };
    let f_stat = if df > 0.0 && mse > 0.0 {
        (ss_reg / k as f64) / mse
    } else {
        0.0
    };
    Ok(OlsResult {
        slopes,
        intercept,
        se_slopes,
        se_intercept,
        r2,
        sey,
        f_stat,
        df,
        ss_reg,
        ss_resid,
    })
}
