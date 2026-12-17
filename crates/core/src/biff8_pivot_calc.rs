//! Native BIFF8 calculated measures share the pivot engine's field expression
//! parser. Formula tokens refer to SxName records, never workbook names.
use super::*;
use crate::pivot_engine::{CalcBinOp, CalcExpr, CalcFunc, parse_calc_formula};

fn emit(
    node: &CalcExpr,
    first_calc: u16,
    refs: &mut Vec<u16>,
    bytes: &mut Vec<u8>,
    depth: u16,
) -> Result<()> {
    ensure!(
        depth < 128 && bytes.len() < 8200,
        "透视表计算公式超过 .xls 表达式上限"
    );
    match node {
        CalcExpr::Num(x) => {
            ensure!(x.is_finite(), "计算公式含无效数值");
            if *x >= 0. && *x <= 65535. && x.fract() == 0. {
                bytes.push(0x1e);
                word(bytes, *x as u16);
            } else {
                bytes.push(0x1f);
                bytes.extend_from_slice(&x.to_le_bytes());
            }
        }
        CalcExpr::Text(s) => {
            bytes.extend_from_slice(&[0x17, string_len(s)? as u8]);
            string_body(bytes, s);
        }
        CalcExpr::Bool(b) => bytes.extend_from_slice(&[0x1d, u8::from(*b)]),
        CalcExpr::Field(i) | CalcExpr::PrevCalc(i) => {
            let mut index = u16::try_from(*i)?;
            if matches!(node, CalcExpr::PrevCalc(_)) {
                index = first_calc
                    .checked_add(index)
                    .context("透视表计算字段编号超出范围")?;
            }
            let slot = refs.iter().position(|&v| v == index).unwrap_or_else(|| {
                refs.push(index);
                refs.len() - 1
            });
            bytes.extend_from_slice(&[0x18, 0x1d]);
            bytes.extend_from_slice(&(slot as u32).to_le_bytes());
        }
        CalcExpr::Neg(value) | CalcExpr::Percent(value) => {
            emit(value, first_calc, refs, bytes, depth + 1)?;
            bytes.push(if matches!(node, CalcExpr::Neg(_)) {
                0x13
            } else {
                0x14
            });
        }
        CalcExpr::Bin(op, left, right) => {
            emit(left, first_calc, refs, bytes, depth + 1)?;
            emit(right, first_calc, refs, bytes, depth + 1)?;
            bytes.push(match op {
                CalcBinOp::Add => 3,
                CalcBinOp::Sub => 4,
                CalcBinOp::Mul => 5,
                CalcBinOp::Div => 6,
                CalcBinOp::Pow => 7,
                CalcBinOp::Lt => 9,
                CalcBinOp::Le => 10,
                CalcBinOp::Eq => 11,
                CalcBinOp::Ge => 12,
                CalcBinOp::Gt => 13,
                CalcBinOp::Ne => 14,
            });
        }
        CalcExpr::Call(f, args) => {
            let function = match f {
                CalcFunc::If => "IF",
                CalcFunc::IfError => bail!("IFERROR 需要新版 Excel 公式"),
                CalcFunc::Abs => "ABS",
                CalcFunc::Round => "ROUND",
                CalcFunc::RoundUp => "ROUNDUP",
                CalcFunc::RoundDown => "ROUNDDOWN",
                CalcFunc::Int => "INT",
                CalcFunc::Trunc => "TRUNC",
                CalcFunc::Sign => "SIGN",
                CalcFunc::Sqrt => "SQRT",
                CalcFunc::Power => "POWER",
                CalcFunc::Max => "MAX",
                CalcFunc::Min => "MIN",
                CalcFunc::Sum => "SUM",
                CalcFunc::Average => "AVERAGE",
                CalcFunc::And => "AND",
                CalcFunc::Or => "OR",
                CalcFunc::Not => "NOT",
                CalcFunc::Mod => "MOD",
            };
            let (id, arity) =
                crate::xls_formula::func_spec(function).context("不支持的 .xls 计算函数")?;
            ensure!(
                args.len() <= 30 && (arity == 0 || arity as usize == args.len()),
                "计算函数参数个数不符合 .xls 规范"
            );
            for arg in args {
                emit(arg, first_calc, refs, bytes, depth + 1)?;
            }
            if arity == 0 {
                bytes.extend_from_slice(&[0x42, args.len() as u8]);
            } else {
                bytes.push(0x41);
            }
            word(bytes, id);
        }
    }
    Ok(())
}

fn formula(out: &mut Vec<u8>, expr: &CalcExpr, first_calc: u16) -> Result<()> {
    let mut refs = Vec::new();
    let mut data = vec![0; 4];
    emit(expr, first_calc, &mut refs, &mut data, 0)?;
    ensure!(data.len() <= 8224, "透视表计算公式超过 .xls 记录上限");
    let length = (data.len() - 4) as u16;
    data[..2].copy_from_slice(&length.to_le_bytes());
    data[2..4].copy_from_slice(&(refs.len() as u16).to_le_bytes());
    rec(out, 0xf9, &data);
    for i in refs {
        words(out, &[0xf6, 8, 0, i, 0xffff, 0]);
    }
    Ok(())
}

pub(super) fn append_fields(
    out: &mut Vec<u8>,
    model: &PivotTableModel,
    source: &Sheet,
    first: u16,
    count: u32,
) -> Result<()> {
    let fields = &model.options.calc_fields;
    if fields.is_empty() {
        return Ok(());
    }
    ensure!(
        usize::from(first) + fields.len() <= 256 && fields.len() + model.spec.values.len() <= 256,
        ".xls 透视表字段过多"
    );
    out[16..18].copy_from_slice(&(first + fields.len() as u16).to_le_bytes());
    let headers = pivot_engine::source_field_names(source, model.spec.source);
    let mut previous = Vec::new();
    for (i, (title, raw)) in fields.iter().enumerate() {
        ensure!(
            !headers
                .iter()
                .chain(&previous)
                .any(|s| s.eq_ignore_ascii_case(title)),
            "计算字段名称重复"
        );
        let expr = parse_calc_formula(raw, &headers, &previous)
            .context("计算字段公式不支持 .xls 原生表达式")?;
        let mut data = Vec::new();
        words(
            &mut data,
            &[0x8425, 0xffff, first + i as u16, count as u16, 0, 0, 0],
        );
        name(&mut data, title)?;
        rec(out, 0xc7, &data);
        rec(out, 0x1bb, &[0, 0]);
        formula(out, &expr, first)?;
        previous.push(title.clone());
    }
    Ok(())
}

pub(super) fn view_fields(out: &mut Vec<u8>, model: &PivotTableModel) -> Result<()> {
    for _ in &model.options.calc_fields {
        words(out, &[0xb1, 10, 8, 0, 0, 0, 0xffff]);
        words(
            out,
            &[
                0x100, 20, 0x3410, 0xa80, 0xffff, 0xffff, 0, 0xffff, 0, 0, 0, 0,
            ],
        );
    }
    Ok(())
}

pub(super) fn data_fields(out: &mut Vec<u8>, model: &PivotTableModel, first: usize) -> Result<()> {
    for (i, (title, _)) in model.options.calc_fields.iter().enumerate() {
        let mut data = Vec::new();
        words(&mut data, &[u16::try_from(first + i)?, 0, 0, 0, 0, 0]);
        name(&mut data, &format!("求和项:{title}"))?;
        rec(out, 0xc5, &data);
    }
    Ok(())
}
