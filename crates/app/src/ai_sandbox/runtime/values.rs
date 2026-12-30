//! Monty's graph representation is unstable. Keep that API and both conversion
//! budgets behind one boundary for host arguments, replies and script results.
use std::collections::BTreeMap;

use monty_types::unstable::{self, MontyGraph, MontyNode, NodeId};
use monty_types::{CallArgs, ExtFunctionResult, MontyException, MontyObject, ObjectRef};
use serde_json::{Map as JsonMap, Number as JsonNumber, Value as JsonValue};

use super::super::protocol::{HostRequest, HostResponse, RangeCellValue, RangeData};

const MAX_CONVERT_DEPTH: usize = 64;
const MAX_CONVERT_NODES: usize = 250_000;

pub(in crate::ai_sandbox) fn result_value(value: &MontyObject) -> JsonValue {
    let mut budget = MAX_CONVERT_NODES;
    object_ref_to_json(value.as_ref(), false, 0, &mut budget)
        .unwrap_or_else(|_| JsonValue::String(value.py_repr()))
}

pub(in crate::ai_sandbox) fn call_args_to_host_request(
    name: &str,
    args: &CallArgs,
) -> Result<HostRequest, String> {
    let mut budget = MAX_CONVERT_NODES;
    let mut pos_args = Vec::with_capacity(args.args().len());
    for arg in args.args() {
        pos_args.push(object_ref_to_json(arg, true, 0, &mut budget)?);
    }
    let mut kw_map = BTreeMap::new();
    for (k, v) in args.kwargs() {
        let key = k
            .as_str()
            .ok_or_else(|| format!("keyword argument name must be str, got {}", k.type_name()))?;
        let val = object_ref_to_json(v, true, 0, &mut budget)?;
        if kw_map.insert(key.to_owned(), val).is_some() {
            return Err(format!("{name} 重复指定了 {key}"));
        }
    }
    super::super::preflight::check_workbook_call(
        name,
        pos_args.len(),
        kw_map.keys().map(String::as_str),
    )?;
    Ok(HostRequest {
        name: name.to_owned(),
        args: pos_args,
        kwargs: kw_map,
    })
}

pub(in crate::ai_sandbox) fn host_response_to_ext_result(resp: HostResponse) -> ExtFunctionResult {
    match resp {
        HostResponse::Ok { value } => ExtFunctionResult::Return(json_to_monty(value)),
        HostResponse::RangeData(data) => ExtFunctionResult::Return(range_data_to_monty(*data)),
        HostResponse::Err { exc_type, message } => {
            ExtFunctionResult::Error(MontyException::new(exc_type.into_exc_type(), Some(message)))
        }
    }
}

fn object_ref_to_json(
    val: ObjectRef<'_>,
    strict_args: bool,
    depth: usize,
    budget: &mut usize,
) -> Result<JsonValue, String> {
    if depth > MAX_CONVERT_DEPTH {
        return Err(format!(
            "value nesting depth exceeded limit ({MAX_CONVERT_DEPTH})"
        ));
    }
    if *budget == 0 {
        return Err("value size exceeded IPC node budget".into());
    }
    *budget -= 1;

    match unstable::node(val) {
        MontyNode::None => Ok(JsonValue::Null),
        MontyNode::Bool(b) => Ok(JsonValue::Bool(*b)),
        MontyNode::Int(i) => Ok(JsonValue::Number(JsonNumber::from(*i))),
        MontyNode::BigInt(bi) => {
            let text = bi.to_string();
            if let Ok(i) = text.parse::<i64>() {
                Ok(JsonValue::Number(JsonNumber::from(i)))
            } else if let Ok(u) = text.parse::<u64>() {
                Ok(JsonValue::Number(JsonNumber::from(u)))
            } else {
                Ok(JsonValue::String(text))
            }
        }
        MontyNode::Float(f) => {
            if let Some(num) = JsonNumber::from_f64(*f) {
                Ok(JsonValue::Number(num))
            } else if strict_args {
                Err("non-finite float (NaN/Infinity) cannot be passed to host function".into())
            } else {
                Ok(JsonValue::String(f.to_string()))
            }
        }
        MontyNode::Decimal(s)
            if strict_args && s.parse::<f64>().map_or(true, |n| !n.is_finite()) =>
        {
            Err("non-finite Decimal (NaN/Infinity) cannot be passed to host function".into())
        }
        MontyNode::String(s) | MontyNode::Path(s) | MontyNode::Decimal(s) => {
            Ok(JsonValue::String(s.clone()))
        }
        MontyNode::List(ids)
        | MontyNode::Tuple(ids)
        | MontyNode::Set(ids)
        | MontyNode::FrozenSet(ids) => {
            let mut out = Vec::with_capacity(ids.len());
            for &id in ids {
                out.push(object_ref_to_json(
                    unstable::child(val, id),
                    strict_args,
                    depth + 1,
                    budget,
                )?);
            }
            Ok(JsonValue::Array(out))
        }
        MontyNode::NamedTuple {
            field_names,
            values,
            ..
        } => {
            let mut map = JsonMap::with_capacity(field_names.len());
            for (name, &id) in field_names.iter().zip(values.iter()) {
                let item =
                    object_ref_to_json(unstable::child(val, id), strict_args, depth + 1, budget)?;
                map.insert(name.clone(), item);
            }
            Ok(JsonValue::Object(map))
        }
        MontyNode::Dict(pairs) => {
            let mut map = JsonMap::with_capacity(pairs.len());
            for &(k_id, v_id) in pairs {
                let k_ref = unstable::child(val, k_id);
                let key = if let Some(s) = k_ref.as_str() {
                    s.to_owned()
                } else if let Some(i) = k_ref.as_int() {
                    i.to_string()
                } else if let Some(b) = k_ref.as_bool() {
                    b.to_string()
                } else if strict_args {
                    return Err(format!(
                        "dict key must be str/int/bool for host call, got {}",
                        k_ref.type_name()
                    ));
                } else {
                    k_ref.py_repr()
                };
                let v_val =
                    object_ref_to_json(unstable::child(val, v_id), strict_args, depth + 1, budget)?;
                map.insert(key, v_val);
            }
            Ok(JsonValue::Object(map))
        }
        MontyNode::Bytes(bytes) => {
            if strict_args {
                Err("bytes arguments are not supported; pass virtual file paths instead".into())
            } else {
                Ok(JsonValue::String(format!("<bytes len={}>", bytes.len())))
            }
        }
        MontyNode::Date(_)
        | MontyNode::DateTime(_)
        | MontyNode::Time(_)
        | MontyNode::TimeDelta(_)
        | MontyNode::TimeZone(_) => Ok(JsonValue::String(val.py_repr())),
        _ => {
            if strict_args {
                Err(format!(
                    "unsupported argument type '{}' for host function",
                    val.type_name()
                ))
            } else {
                Ok(JsonValue::String(val.py_repr()))
            }
        }
    }
}

fn range_data_to_monty(data: RangeData) -> MontyObject {
    let rows = data.rows;
    let cols = data.cols;
    // Pre-size one flat arena: all `None` cells and non-formula formula slots share a
    // single `MontyNode::None` node, avoiding 50k per-cell graph allocations and merges.
    let estimated_nodes = rows
        .saturating_mul(cols)
        .saturating_add(rows.saturating_mul(if data.include_formulas { 2 } else { 1 }))
        .saturating_add(data.sparse_formulas.len())
        .saturating_add(24);
    let mut graph = MontyGraph::with_capacity(estimated_nodes);
    let none_id = graph.push(MontyNode::None);
    let mut true_id = None;
    let mut false_id = None;

    let mut value_row_ids = Vec::with_capacity(data.values.len());
    for row in data.values {
        let mut cell_ids = Vec::with_capacity(row.len());
        for cell in row {
            let id = match cell {
                RangeCellValue::Null => none_id,
                RangeCellValue::Bool(true) => {
                    *true_id.get_or_insert_with(|| graph.push(MontyNode::Bool(true)))
                }
                RangeCellValue::Bool(false) => {
                    *false_id.get_or_insert_with(|| graph.push(MontyNode::Bool(false)))
                }
                RangeCellValue::Int(i) => graph.push(MontyNode::Int(i)),
                RangeCellValue::Float(f) => graph.push(MontyNode::Float(f)),
                RangeCellValue::Str(s) => graph.push(MontyNode::String(s)),
            };
            cell_ids.push(id);
        }
        value_row_ids.push(graph.push(MontyNode::List(cell_ids)));
    }
    let values_id = graph.push(MontyNode::List(value_row_ids));

    let formulas_id = if data.include_formulas {
        let mut formula_rows: Vec<Vec<NodeId>> =
            (0..rows).map(|_| vec![none_id; cols]).collect();
        for (r, c, formula) in data.sparse_formulas {
            if let Some(slot) = formula_rows.get_mut(r).and_then(|row| row.get_mut(c)) {
                *slot = graph.push(MontyNode::String(formula));
            }
        }
        let mut formula_row_ids = Vec::with_capacity(rows);
        for row in formula_rows {
            // Each row is its own `MontyNode::List` so mutating one row in Python
            // never aliases another row.
            formula_row_ids.push(graph.push(MontyNode::List(row)));
        }
        Some(graph.push(MontyNode::List(formula_row_ids)))
    } else {
        None
    };

    let mut pairs = Vec::with_capacity(if formulas_id.is_some() { 8 } else { 7 });
    let sheet_id = graph.push(MontyNode::String(data.sheet));
    pairs.push((graph.push(MontyNode::String("sheet".into())), sheet_id));
    let range_id = graph.push(MontyNode::String(data.range));
    pairs.push((graph.push(MontyNode::String("range".into())), range_id));
    let start_row_id = graph.push(MontyNode::Int(i64::from(data.start_row)));
    pairs.push((graph.push(MontyNode::String("start_row".into())), start_row_id));
    let start_col_id = graph.push(MontyNode::Int(i64::from(data.start_col)));
    pairs.push((graph.push(MontyNode::String("start_col".into())), start_col_id));
    let rows_id = graph.push(MontyNode::Int(rows as i64));
    pairs.push((graph.push(MontyNode::String("rows".into())), rows_id));
    let cols_id = graph.push(MontyNode::Int(cols as i64));
    pairs.push((graph.push(MontyNode::String("cols".into())), cols_id));
    pairs.push((graph.push(MontyNode::String("values".into())), values_id));
    if let Some(f_id) = formulas_id {
        pairs.push((graph.push(MontyNode::String("formulas".into())), f_id));
    }

    let root = graph.push(MontyNode::Dict(pairs));
    unstable::object_from_graph(graph, root)
        .expect("range_data_to_monty produces a valid post-order MontyGraph")
}

fn json_to_monty(val: JsonValue) -> MontyObject {
    let mut graph = MontyGraph::new();
    let mut none_id = None;
    let root = push_json_into_graph(val, 0, &mut graph, &mut none_id);
    unstable::object_from_graph(graph, root)
        .expect("json_to_monty produces a valid post-order MontyGraph")
}

fn push_json_into_graph(
    val: JsonValue,
    depth: usize,
    graph: &mut MontyGraph,
    none_id: &mut Option<NodeId>,
) -> NodeId {
    if depth > MAX_CONVERT_DEPTH {
        return *none_id.get_or_insert_with(|| graph.push(MontyNode::None));
    }
    match val {
        JsonValue::Null => *none_id.get_or_insert_with(|| graph.push(MontyNode::None)),
        JsonValue::Bool(b) => graph.push(MontyNode::Bool(b)),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                graph.push(MontyNode::Int(i))
            } else if let Some(u) = n.as_u64() {
                if let Ok(i) = i64::try_from(u) {
                    graph.push(MontyNode::Int(i))
                } else {
                    graph.push(MontyNode::Float(u as f64))
                }
            } else {
                graph.push(MontyNode::Float(n.as_f64().unwrap_or(0.0)))
            }
        }
        JsonValue::String(s) => graph.push(MontyNode::String(s)),
        JsonValue::Array(items) => {
            let mut ids = Vec::with_capacity(items.len());
            for item in items {
                ids.push(push_json_into_graph(item, depth + 1, graph, none_id));
            }
            graph.push(MontyNode::List(ids))
        }
        JsonValue::Object(map) => {
            let mut pairs = Vec::with_capacity(map.len());
            for (k, v) in map {
                let k_id = graph.push(MontyNode::String(k));
                let v_id = push_json_into_graph(v, depth + 1, graph, none_id);
                pairs.push((k_id, v_id));
            }
            graph.push(MontyNode::Dict(pairs))
        }
    }
}
