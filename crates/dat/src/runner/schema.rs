/// OpenAI's strict structured output needs every property required, `additionalProperties:
/// false`, and no maps: optional properties become nullable, and a map (`additionalProperties`
/// schema) a list of `{key, value}`. `from_strict` turns the output back.
pub fn strict_schema(s: &serde_json::Value) -> serde_json::Value {
    use serde_json::{json, Value};
    let Some(o) = s.as_object() else { return s.clone() };
    if let (Some(v), None) = (o.get("additionalProperties").filter(|v| v.is_object()), o.get("properties")) {
        return json!({"type": "array", "items": {"type": "object", "additionalProperties": false, "required": ["key", "value"],
            "properties": {"key": {"type": "string"}, "value": strict_schema(v)}}});
    }
    let mut o = o.clone();
    if let Some(items) = o.get("items") {
        o.insert("items".into(), strict_schema(items));
    }
    if let Some(props) = o.get("properties").and_then(Value::as_object) {
        let required = |k: &str| s["required"].as_array().is_some_and(|r| r.iter().any(|x| x == k));
        let props: serde_json::Map<_, _> = props.iter().map(|(k, v)| {
            let mut v = strict_schema(v);
            if !required(k) {
                match v.get("type").cloned() {
                    Some(Value::String(t)) => v["type"] = json!([t, "null"]),
                    Some(Value::Array(mut t)) if !t.contains(&json!("null")) => { t.push(json!("null")); v["type"] = t.into() }
                    _ => {}
                }
                if let Some(e) = v.get_mut("enum").and_then(Value::as_array_mut).filter(|e| !e.contains(&Value::Null)) {
                    e.push(Value::Null);
                }
            }
            (k.clone(), v)
        }).collect();
        o.insert("required".into(), props.keys().cloned().collect());
        o.insert("properties".into(), props.into());
        o.insert("additionalProperties".into(), false.into());
    }
    o.into()
}

/// Output of a `strict_schema` back in the shape of `s`: no nulls for optional properties, maps
/// as objects.
pub fn from_strict(v: serde_json::Value, s: &serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match v {
        Value::Array(list) if s["additionalProperties"].is_object() && s.get("properties").is_none() => list.into_iter()
            .filter_map(|e| Some((e["key"].as_str()?.to_string(), from_strict(e["value"].clone(), &s["additionalProperties"]))))
            .collect::<serde_json::Map<_, _>>().into(),
        Value::Array(list) => list.into_iter().map(|e| from_strict(e, &s["items"])).collect(),
        Value::Object(o) => {
            let required = |k: &str| s["required"].as_array().is_some_and(|r| r.iter().any(|x| x == k));
            o.into_iter().filter(|(k, v)| !v.is_null() || required(k))
                .map(|(k, v)| { let v = from_strict(v, &s["properties"][&k]); (k, v) }).collect::<serde_json::Map<_, _>>().into()
        }
        v => v,
    }
}
