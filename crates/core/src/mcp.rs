//! Types shared by dat and the dat-mcp gateway (spec §3, §5.4).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayConfig {
    #[serde(default)]
    pub servers: BTreeMap<String, ServerCfg>,
    #[serde(default)]
    pub prefetch: BTreeMap<String, Vec<PrefetchEntry>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerCfg {
    pub url: String,
    #[serde(default)]
    pub auth: Auth,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default = "max_bytes")]
    pub max_result_bytes: usize,
    /// Per upstream call. The Claude CLI gives up on a tool call after ~60 s, so the default
    /// answers first.
    #[serde(default = "fifty")]
    pub timeout_secs: u64,
    /// Extra CA (PEM) for the upstream. In mcp.yaml: a path relative to the profile directory
    /// (or absolute); in gateway.json: the copy's file name inside `data/mcp/etc/`.
    #[serde(default)]
    pub ca_file: Option<String>,
    pub tools: BTreeMap<String, ToolCfg>,
}

fn max_bytes() -> usize { 65536 }
fn fifty() -> u64 { 50 }

/// Spec form is a single-key map (`{ bearer: KEY }` / `{ oauth: {...} }`); serde_yaml would
/// read a plain enum as a YAML tag, so go through `AuthWire`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "AuthWire", into = "AuthWire")]
pub enum Auth {
    #[default]
    None,
    /// Name of a `.env` key.
    Bearer(String),
    Oauth(OauthCfg),
}

/// Keeps "key present with null" distinct from "key absent", so `oauth:` with no value is an
/// error rather than silently becoming `Auth::None`.
fn present<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct AuthWire {
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    bearer: Option<Option<String>>,
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    oauth: Option<Option<OauthCfg>>,
}

impl TryFrom<AuthWire> for Auth {
    type Error = String;
    fn try_from(w: AuthWire) -> Result<Self, String> {
        let bearer = match w.bearer {
            None => None,
            Some(None) => return Err("auth.bearer must not be null (name a .env key)".into()),
            Some(Some(k)) => Some(k),
        };
        let oauth = match w.oauth {
            None => None,
            Some(None) => {
                return Err("auth.oauth must not be null (write `oauth: {}` for defaults)".into())
            }
            Some(Some(o)) => Some(o),
        };
        match (bearer, oauth) {
            (None, None) => Ok(Auth::None),
            (Some(k), None) => Ok(Auth::Bearer(k)),
            (None, Some(o)) => Ok(Auth::Oauth(o)),
            _ => Err("auth: set either bearer or oauth, not both".into()),
        }
    }
}

impl From<Auth> for AuthWire {
    fn from(a: Auth) -> Self {
        match a {
            Auth::None => AuthWire::default(),
            Auth::Bearer(k) => AuthWire { bearer: Some(Some(k)), oauth: None },
            Auth::Oauth(o) => AuthWire { bearer: None, oauth: Some(Some(o)) },
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OauthCfg {
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub client_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolCfg {
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub write: bool,
    /// Operator asserts the tool is read-only when the upstream lacks or denies `readOnlyHint`.
    #[serde(default)]
    pub read_only: bool,
    /// Argument names stripped from the tool's schema and refused in agent calls.
    #[serde(default)]
    pub deny_args: Vec<String>,
    #[serde(default)]
    pub limits: Limits,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    #[serde(default)]
    pub args: BTreeMap<String, NumLimit>,
    #[serde(default)]
    pub time_range: Option<TimeRange>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NumLimit {
    pub max: i64,
    #[serde(default)]
    pub default: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimeRange {
    pub start: String,
    pub end: String,
    pub unit: TimeUnit,
    pub max: String,
    pub default: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TimeUnit { Rfc3339, S, Ms, Ns }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrefetchEntry {
    #[serde(rename = "as")]
    pub name: String,
    pub server: String,
    pub tool: String,
    #[serde(default)]
    pub args: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Grant {
    pub job: String,
    pub role: String,
    pub tools: BTreeMap<String, Vec<String>>,
    pub max_calls: u32,
    /// Unix seconds.
    pub expires: u64,
}

/// Grant keys, job ids and server names end up in file names.
pub fn valid_key(k: &str) -> bool {
    !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// `45s`, `30m`, `6h`, `7d` → seconds.
pub fn parse_duration(s: &str) -> Result<u64, String> {
    let (n, unit) = s.split_at(s.len().saturating_sub(1));
    let n: u64 = n.parse().map_err(|_| format!("bad duration {s:?} (use e.g. 30m, 6h, 7d)"))?;
    match unit {
        "s" => Ok(n),
        "m" => Ok(n * 60),
        "h" => Ok(n * 3600),
        "d" => Ok(n * 86400),
        _ => Err(format!("bad duration {s:?} (use e.g. 30m, 6h, 7d)")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_spec_example() {
        let c: GatewayConfig = serde_yaml::from_str(r#"
servers:
  loki:
    url: https://mcp.example.com/loki
    auth: { bearer: MCP_LOKI_TOKEN }
    headers: { X-Scope-OrgID: prod }
    tools:
      list_labels: {}
      query_logs:
        read_only: true
        deny_args: [url, token, password]
        limits:
          args: { limit: { max: 500, default: 100 } }
          time_range: { start: start, end: end, unit: ns, max: 6h, default: 1h }
  aym:
    url: https://aym.r2b2.cz/api/mcp
    auth: { oauth: { scopes: [read] } }
    tools: { some_read_tool: {} }
prefetch:
  log_snapshot:
    - { as: now, server: loki, tool: query_logs, args: { query: x } }
"#).unwrap();
        let loki = &c.servers["loki"];
        assert_eq!(loki.auth, Auth::Bearer("MCP_LOKI_TOKEN".into()));
        assert_eq!((loki.max_result_bytes, loki.timeout_secs), (65536, 50));
        let ql = &loki.tools["query_logs"];
        assert!(ql.read_only);
        assert_eq!(ql.deny_args, ["url", "token", "password"]);
        let q = &ql.limits;
        assert_eq!(q.args["limit"], NumLimit { max: 500, default: Some(100) });
        assert_eq!(q.time_range.as_ref().unwrap().unit, TimeUnit::Ns);
        let ll = &loki.tools["list_labels"];
        assert!(!ll.read_only);
        assert!(ll.deny_args.is_empty());
        assert!(matches!(&c.servers["aym"].auth, Auth::Oauth(o) if o.scopes == ["read"]));
        assert_eq!(c.prefetch["log_snapshot"][0].name, "now");
        let none: ServerCfg = serde_yaml::from_str("url: http://x\ntools: {}").unwrap();
        assert_eq!(none.auth, Auth::None);
        assert!(serde_yaml::from_str::<ServerCfg>("url: http://x\ntools: {}\ntypo: 1").is_err());
    }

    #[test]
    fn keys_and_durations() {
        assert!(valid_key("ab12-CD"));
        for bad in ["", "../x", "a/b", "a b", "a.b"] { assert!(!valid_key(bad), "{bad}"); }
        assert_eq!(parse_duration("6h"), Ok(21600));
        assert_eq!(parse_duration("30m"), Ok(1800));
        assert_eq!(parse_duration("7d"), Ok(604800));
        assert_eq!(parse_duration("45s"), Ok(45));
        assert!(parse_duration("6").is_err() && parse_duration("h").is_err());
    }

    fn server(auth: Auth) -> ServerCfg {
        ServerCfg {
            url: "http://x".into(),
            auth,
            headers: BTreeMap::new(),
            max_result_bytes: 65536,
            timeout_secs: 50,
            ca_file: None,
            tools: BTreeMap::new(),
        }
    }

    #[test]
    fn auth_round_trips_through_json() {
        for auth in [
            Auth::None,
            Auth::Bearer("MCP_LOKI_TOKEN".into()),
            Auth::Oauth(OauthCfg { scopes: vec!["read".into()], client_id: Some("c1".into()) }),
        ] {
            let s = server(auth.clone());
            let json = serde_json::to_string(&s).unwrap();
            let back: ServerCfg = serde_json::from_str(&json).unwrap();
            assert_eq!(back.auth, auth, "{json}");
            assert_eq!(back, s);
        }
    }

    #[test]
    fn gateway_config_round_trips_through_json() {
        let c: GatewayConfig = serde_yaml::from_str(r#"
servers:
  loki:
    url: https://mcp.example.com/loki
    auth: { bearer: MCP_LOKI_TOKEN }
    tools:
      query_logs:
        read_only: true
        deny_args: [url]
        limits:
          args: { limit: { max: 500, default: 100 } }
          time_range: { start: start, end: end, unit: ns, max: 6h, default: 1h }
  aym:
    url: https://aym.r2b2.cz/api/mcp
    auth: { oauth: { scopes: [read] } }
    tools: { some_read_tool: {} }
prefetch:
  log_snapshot:
    - { as: now, server: loki, tool: query_logs, args: { query: x } }
"#).unwrap();
        let json = serde_json::to_string(&c).unwrap();
        let back: GatewayConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back, c);
    }

    #[test]
    fn auth_rejects_both_bearer_and_oauth() {
        let y = serde_yaml::from_str::<ServerCfg>("url: http://x\ntools: {}\nauth: { bearer: A, oauth: {} }");
        assert!(y.is_err());
        let j = serde_json::from_str::<ServerCfg>(r#"{"url":"http://x","tools":{},"auth":{"bearer":"A","oauth":{}}}"#);
        assert!(j.is_err());
    }

    #[test]
    fn auth_rejects_null_values() {
        for yaml in ["auth: { oauth: }", "auth: { oauth: ~ }", "auth: { bearer: }", "auth: { bearer: ~ }"] {
            let src = format!("url: http://x\ntools: {{}}\n{yaml}");
            let err = serde_yaml::from_str::<ServerCfg>(&src).unwrap_err().to_string();
            assert!(err.contains("must not be null"), "{yaml}: {err}");
        }
        let err = serde_json::from_str::<ServerCfg>(r#"{"url":"http://x","tools":{},"auth":{"oauth":null}}"#)
            .unwrap_err()
            .to_string();
        assert!(err.contains("oauth") && err.contains("must not be null"), "{err}");
    }
}
