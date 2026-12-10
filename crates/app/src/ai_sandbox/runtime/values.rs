//! Monty's graph representation is unstable. Keep that API and both conversion
//! budgets behind one boundary for host arguments, replies and script results.
use std::collections::BTreeMap;

use monty_types::unstable::{self, MontyNode};
use monty_types::{CallArgs, ExtFunctionResult, MontyException, MontyObject, ObjectRef};
use serde_json::{Map as JsonMap, Number as JsonNumber, Value as JsonValue};

use super::super::protocol::{HostRequest, HostResponse};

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
        kw_map.insert(key.to_owned(), val);
    }
    Ok(HostRequest {
        name: name.to_owned(),
        args: pos_args,
        kwargs: kw_map,
    })
}

pub(in crate::ai_sandbox) fn host_response_to_ext_result(resp: HostResponse) -> ExtFunctionResult {
    match resp {
        HostResponse::Ok { value } => ExtFunctionResult::Return(json_to_monty(&value, 0)),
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

fn json_to_monty(val: &JsonValue, depth: usize) -> MontyObject {
    if depth > MAX_CONVERT_DEPTH {
        return MontyObject::none();
    }
    match val {
        JsonValue::Null => MontyObject::none(),
        JsonValue::Bool(b) => MontyObject::bool(*b),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                MontyObject::int(i)
            } else if let Some(u) = n.as_u64() {
                if let Ok(i) = i64::try_from(u) {
                    MontyObject::int(i)
                } else {
                    MontyObject::float(u as f64)
                }
            } else {
                MontyObject::float(n.as_f64().unwrap_or(0.0))
            }
        }
        JsonValue::String(s) => MontyObject::string(s.clone()),
        JsonValue::Array(items) => {
            MontyObject::list(items.iter().map(|item| json_to_monty(item, depth + 1)))
        }
        JsonValue::Object(map) => MontyObject::dict(
            map.iter()
                .map(|(k, v)| (MontyObject::string(k.clone()), json_to_monty(v, depth + 1))),
        ),
    }
}
