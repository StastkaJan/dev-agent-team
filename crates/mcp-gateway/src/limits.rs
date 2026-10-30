//! Agent-call argument limits (spec §3.3): type check, defaults, clamp, notes.

use dat_core::mcp::{parse_duration, Limits, TimeUnit};
use serde_json::{Map, Value};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

#[derive(Debug)]
pub struct Applied {
    pub args: Map<String, Value>,
    pub notes: Vec<String>,
}

fn schema_type<'a>(schema: &'a Map<String, Value>, arg: &str) -> Option<&'a str> {
    schema.get("properties")?.get(arg)?.get("type")?.as_str()
}

fn unit_name(u: TimeUnit) -> &'static str {
    match u { TimeUnit::Rfc3339 => "RFC 3339", TimeUnit::S => "unix seconds", TimeUnit::Ms => "unix milliseconds", TimeUnit::Ns => "unix nanoseconds" }
}

fn per_unit(u: TimeUnit) -> i128 {
    match u { TimeUnit::Rfc3339 | TimeUnit::S => 1_000_000_000, TimeUnit::Ms => 1_000_000, TimeUnit::Ns => 1 }
}

/// Bounds the magnitude of an instant around the Unix epoch (about a year-9999 span either
/// way) so later i128 arithmetic cannot overflow.
const MAX_ABS_NS: i128 = 253_402_300_799 * 1_000_000_000;

fn read_time(v: &Value, unit: TimeUnit) -> Option<i128> {
    let ns = match unit {
        TimeUnit::Rfc3339 => OffsetDateTime::parse(v.as_str()?, &Rfc3339).ok()?.unix_timestamp_nanos(),
        _ => {
            let n: i128 = match v { Value::String(s) => s.parse().ok()?, Value::Number(n) => n.as_i64()? as i128, _ => return None };
            n.checked_mul(per_unit(unit))?
        }
    };
    (-MAX_ABS_NS..=MAX_ABS_NS).contains(&ns).then_some(ns)
}

fn write_time(arg: &str, ns: i128, unit: TimeUnit, ty: Option<&str>) -> Result<Value, String> {
    let bad = || format!("dat-mcp: '{arg}' must be {} (computed value is out of range).", unit_name(unit));
    match unit {
        TimeUnit::Rfc3339 => {
            let t = OffsetDateTime::from_unix_timestamp_nanos(ns).map_err(|_| bad())?;
            Ok(Value::String(t.format(&Rfc3339).map_err(|_| bad())?))
        }
        _ => {
            let n = ns / per_unit(unit);
            if matches!(ty, Some("integer" | "number")) {
                Ok(Value::from(i64::try_from(n).map_err(|_| bad())?))
            } else {
                Ok(Value::String(n.to_string()))
            }
        }
    }
}

fn human(ns: i128) -> String {
    let s = ns / 1_000_000_000;
    if s % 3600 == 0 { format!("{}h", s / 3600) } else { format!("{}m", s / 60) }
}

pub fn apply(limits: &Limits, schema: &Map<String, Value>, mut args: Map<String, Value>, now_ns: i128) -> Result<Applied, String> {
    let mut notes = vec![];
    for (name, l) in &limits.args {
        let v = match args.get(name) {
            None => match l.default { Some(d) => { notes.push(format!("{name} defaulted to {d}")); d } None => continue },
            Some(Value::Number(n)) if n.as_i64().is_some() => n.as_i64().unwrap(),
            Some(Value::String(s)) if schema_type(schema, name) == Some("string") => {
                s.parse().map_err(|_| format!("dat-mcp: '{name}' must be an integer (got {s:?})."))?
            }
            Some(other) => return Err(format!("dat-mcp: '{name}' must be an integer (got {other}).")),
        };
        let clamped = v.min(l.max);
        if clamped != v { notes.push(format!("{name} {v}→{}", l.max)); }
        let as_string = schema_type(schema, name) == Some("string");
        args.insert(name.clone(), if as_string { Value::String(clamped.to_string()) } else { Value::from(clamped) });
    }
    if let Some(t) = &limits.time_range {
        let max = parse_duration(&t.max).map_err(|e| format!("dat-mcp config: {e}"))? as i128 * 1_000_000_000;
        let default = parse_duration(&t.default).map_err(|e| format!("dat-mcp config: {e}"))? as i128 * 1_000_000_000;
        let read = |arg: &str| -> Result<Option<i128>, String> {
            match args.get(arg) {
                None => Ok(None),
                Some(v) => read_time(v, t.unit).map(Some)
                    .ok_or_else(|| format!("dat-mcp: '{arg}' must be {} (got {v}).", unit_name(t.unit))),
            }
        };
        let (start, end) = match (read(&t.start)?, read(&t.end)?) {
            (None, None) => {
                notes.push(format!("time range defaulted to last {}", human(default)));
                (now_ns - default, now_ns)
            }
            (None, Some(e)) => {
                notes.push(format!("{} defaulted to {} before {}", t.start, human(default), t.end));
                (e - default, e)
            }
            (Some(s), None) => {
                let e = (s + max).min(now_ns);
                notes.push(format!("{} defaulted to {}", t.end, if e == now_ns { "now".to_string() } else { format!("{} after {}", human(max), t.start) }));
                (s, e)
            }
            (Some(s), Some(e)) => (s, e),
        };
        if start > end { return Err("dat-mcp: start is after end.".into()); }
        let start = if end - start > max {
            notes.push(format!("time range {}→{} ending at end", human(end - start), human(max)));
            end - max
        } else { start };
        let sv = write_time(&t.start, start, t.unit, schema_type(schema, &t.start))?;
        let ev = write_time(&t.end, end, t.unit, schema_type(schema, &t.end))?;
        args.insert(t.start.clone(), sv);
        args.insert(t.end.clone(), ev);
    }
    Ok(Applied { args, notes })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: i128 = 1_800_000_000 * 1_000_000_000; // ns
    const H: i128 = 3600 * 1_000_000_000;

    fn lim() -> Limits {
        serde_json::from_value(json!({
            "args": {"limit": {"max": 500, "default": 100}},
            "time_range": {"start": "start", "end": "end", "unit": "ns", "max": "6h", "default": "1h"}
        })).unwrap()
    }
    fn schema() -> Map<String, Value> {
        json!({"properties": {"limit": {"type": "integer"}, "start": {"type": "string"}, "end": {"type": "string"}}})
            .as_object().unwrap().clone()
    }
    fn run(args: Value) -> Result<Applied, String> {
        apply(&lim(), &schema(), args.as_object().unwrap().clone(), NOW)
    }

    #[test]
    fn injects_defaults() {
        let a = run(json!({"query": "{app=\"x\"}"})).unwrap();
        assert_eq!(a.args["limit"], 100);
        assert_eq!(a.args["end"], NOW.to_string());
        assert_eq!(a.args["start"], (NOW - H).to_string());
        assert_eq!(a.args["query"], "{app=\"x\"}");
        assert!(a.notes.iter().any(|n| n == "time range defaulted to last 1h"), "{:?}", a.notes);
    }

    #[test]
    fn clamps_with_notes() {
        let a = run(json!({"limit": 2000, "start": (NOW - 24 * H).to_string(), "end": NOW.to_string()})).unwrap();
        assert_eq!(a.args["limit"], 500);
        assert_eq!(a.args["start"], (NOW - 6 * H).to_string());
        assert!(a.notes.iter().any(|n| n == "limit 2000→500"));
        assert!(a.notes.iter().any(|n| n.starts_with("time range 24h→6h")));
    }

    #[test]
    fn start_only_keeps_requested_window() {
        let start = NOW - 72 * H;
        let a = run(json!({"start": start.to_string()})).unwrap();
        assert_eq!(a.args["start"], start.to_string());
        assert_eq!(a.args["end"], (start + 6 * H).to_string());
        assert!(a.notes.iter().any(|n| n == "end defaulted to 6h after start"), "{:?}", a.notes);
        let recent = NOW - H;
        let a = run(json!({"start": recent.to_string()})).unwrap();
        assert_eq!(a.args["end"], NOW.to_string());
        assert!(a.notes.iter().any(|n| n == "end defaulted to now"), "{:?}", a.notes);
    }

    #[test]
    fn end_only_and_rejections() {
        let a = run(json!({"end": (NOW - 10 * H).to_string()})).unwrap();
        assert_eq!(a.args["start"], (NOW - 11 * H).to_string());
        assert!(a.notes.iter().any(|n| n == "start defaulted to 1h before end"), "{:?}", a.notes);
        assert!(run(json!({"end": "now-24h"})).unwrap_err().contains("'end' must be unix nanoseconds"));
        assert!(run(json!({"limit": "abc"})).unwrap_err().contains("'limit' must be an integer"));
        assert!(run(json!({"start": NOW.to_string(), "end": (NOW - H).to_string()})).unwrap_err().contains("start is after end"));
    }

    #[test]
    fn units_follow_schema_types() {
        let l: Limits = serde_json::from_value(json!({"time_range":
            {"start": "from", "end": "to", "unit": "s", "max": "6h", "default": "1h"}})).unwrap();
        let s = json!({"properties": {"from": {"type": "integer"}, "to": {"type": "integer"}}}).as_object().unwrap().clone();
        let a = apply(&l, &s, Map::new(), NOW).unwrap();
        assert_eq!(a.args["to"], json!(1_800_000_000));
        assert_eq!(a.args["from"], json!(1_800_000_000 - 3600));
        let l: Limits = serde_json::from_value(json!({"time_range":
            {"start": "a", "end": "b", "unit": "rfc3339", "max": "6h", "default": "1h"}})).unwrap();
        let a = apply(&l, &Map::new(), Map::new(), NOW).unwrap();
        assert_eq!(a.args["b"], "2027-01-15T08:00:00Z");
    }

    #[test]
    fn extreme_values_are_rejected_not_wrapped() {
        let huge = "170141183460469231731687303715884105727";
        let l: Limits = serde_json::from_value(json!({"time_range":
            {"start": "a", "end": "b", "unit": "s", "max": "6h", "default": "1h"}})).unwrap();
        let e = apply(&l, &Map::new(), json!({"a": huge}).as_object().unwrap().clone(), NOW).unwrap_err();
        assert!(e.contains("'a' must be unix seconds"), "{e}");
        let min = "-170141183460469231731687303715884105728";
        let e = run(json!({"start": min})).unwrap_err();
        assert!(e.contains("'start' must be unix nanoseconds"), "{e}");
        let e = run(json!({"start": huge})).unwrap_err();
        assert!(e.contains("'start' must be unix nanoseconds"), "{e}");
    }

    #[test]
    fn out_of_range_output_is_an_error() {
        let e = write_time("b", i128::MAX, TimeUnit::Rfc3339, None).unwrap_err();
        assert!(e.contains("'b'") && e.contains("out of range"), "{e}");
        // ns since epoch near year 9999 overflows i64 for an integer-typed arg.
        let l: Limits = serde_json::from_value(json!({"time_range":
            {"start": "a", "end": "b", "unit": "ns", "max": "6h", "default": "1h"}})).unwrap();
        let s = json!({"properties": {"a": {"type": "integer"}, "b": {"type": "integer"}}}).as_object().unwrap().clone();
        let e = apply(&l, &s, json!({"b": "253402300799000000000"}).as_object().unwrap().clone(), NOW).unwrap_err();
        assert!(e.contains("out of range"), "{e}");
    }
}
