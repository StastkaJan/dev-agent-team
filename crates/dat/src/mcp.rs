//! dat side of the MCP gateway (spec §4.3): mcp.yaml, validation, gateway lifecycle, grants, prefetch, login.

use crate::config::Agent;
use anyhow::{bail, Context, Result};
use dat_core::mcp::{Auth, GatewayConfig};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

/// The gateway as flow uses it at job start. Tests swap in a fake (`worker::testing::FakeGateway`).
pub trait Gateway: Send + Sync {
    /// Starts or updates the gateway with `cfg`, then the health of `need` (`needed_health`).
    fn ready<'a>(&'a self, root: &'a Path, cfg: &'a GatewayConfig, need: &'a [&'a String])
        -> crate::executor::BoxFut<'a, BTreeMap<String, String>>;
    fn prefetch<'a>(&'a self, root: &'a Path, cfg: &'a GatewayConfig, set: &'a str, job: &'a str, role: &'a str)
        -> crate::executor::BoxFut<'a, serde_json::Value>;
}

/// The `dat-mcp` container on this machine.
pub struct Docker;

impl Gateway for Docker {
    fn ready<'a>(&'a self, root: &'a Path, cfg: &'a GatewayConfig, need: &'a [&'a String])
        -> crate::executor::BoxFut<'a, BTreeMap<String, String>> {
        Box::pin(async move {
            ensure_gateway(root, cfg).await?;
            needed_health(root, need).await
        })
    }

    fn prefetch<'a>(&'a self, root: &'a Path, cfg: &'a GatewayConfig, set: &'a str, job: &'a str, role: &'a str)
        -> crate::executor::BoxFut<'a, serde_json::Value> {
        Box::pin(prefetch(root, cfg, set, job, role))
    }
}

/// Job start for a role with MCP (flow's `App::mcp_prepare`, `dat run`): validates the role's MCP
/// references, makes sure the gateway runs and every needed server is healthy (`on_health` gets
/// each one's state), and runs the prefetch into `input`. Returns the config it loaded with the
/// tools of the role's live calls: `None` for a role without `mcp:` entries (prefetch only). Such a
/// role gets no grant, no key and no MCP config, on any machine (run host spec §6.1).
pub async fn prepare(gw: &dyn Gateway, root: &Path, profile: &str, agent: &Agent, job_id: &str, input: &mut serde_json::Value,
    on_health: &mut (dyn FnMut(&str, &str) -> Result<()> + Send)) -> Result<Option<(GatewayConfig, BTreeMap<String, Vec<String>>)>> {
    if agent.mcp.is_empty() && agent.prefetch.is_none() { return Ok(None); }
    let cfg = load(root, profile)?;
    let tools = resolve_tools(&cfg, agent)?;
    let mut need: Vec<&String> = tools.keys().collect();
    let pre = agent.prefetch.as_ref().map(|p| &cfg.prefetch[p]);
    need.extend(pre.into_iter().flatten().map(|e| &e.server));
    need.sort(); need.dedup();
    let health = gw.ready(root, &cfg, &need).await?;
    for s in &need {
        on_health(s, health.get(s.as_str()).map(String::as_str).unwrap_or("unknown"))?;
    }
    let bad = unhealthy(&need, &health);
    if !bad.is_empty() { return Err(crate::flow::McpUnavailable(bad.join(", ")).into()); }
    if let (Some(set), Some(obj)) = (&agent.prefetch, input.as_object_mut()) {
        obj.insert("mcp_prefetch".into(), gw.prefetch(root, &cfg, set, job_id, &agent.role).await?);
    }
    Ok((!agent.mcp.is_empty()).then_some((cfg, tools)))
}

/// The profile's merged mcp.yaml. A relative `ca_file` is resolved against the profile
/// directory: `config/local/<p>/<file>` if it exists, else `profiles/<p>/<file>`; afterwards
/// every `ca_file` is an absolute path on the host (dat copies it into `data/mcp/etc/`).
pub fn load(root: &Path, profile: &str) -> Result<GatewayConfig> {
    let (_, merged) = crate::profile::layered(root, profile, "mcp.yaml")?;
    let mut cfg: GatewayConfig = serde_yaml::from_value(merged)?;
    for s in cfg.servers.values_mut() {
        let Some(f) = &s.ca_file else { continue };
        if Path::new(f).is_absolute() { continue; }
        let local = crate::profile::overlay_dir(root, profile).join(f);
        let p = if local.exists() { local } else { root.join("profiles").join(profile).join(f) };
        s.ca_file = Some(p.display().to_string());
    }
    Ok(cfg)
}

/// Role references checked at job start (spec §5): `*` expands to every listed tool.
pub fn resolve_tools(cfg: &GatewayConfig, a: &Agent) -> Result<BTreeMap<String, Vec<String>>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (s, t) in &a.mcp {
        let Some(sc) = cfg.servers.get(s) else { bail!("{}: unknown MCP server/tool {s}:{t}", a.role) };
        let tools: Vec<String> = if t == "*" { sc.tools.keys().cloned().collect() }
            else if sc.tools.contains_key(t) { vec![t.clone()] }
            else { bail!("{}: unknown MCP server/tool {s}:{t}", a.role) };
        let e = out.entry(s.clone()).or_default();
        e.extend(tools);
        e.sort();
        e.dedup();
    }
    if let Some(p) = &a.prefetch {
        if !cfg.prefetch.contains_key(p) { bail!("{}: unknown prefetch set {p}", a.role) }
    }
    Ok(out)
}

/// Adds `name` to the profile's personal mcp.yaml (`config/local/<p>/`). `tools` starts empty:
/// an agent can use only tools listed there. A bearer token goes to `.env` as `MCP_<NAME>_TOKEN`.
pub fn add(root: &Path, profile: &str, name: &str, url: &str, auth: &str, token: Option<&str>) -> Result<()> {
    use serde_yaml::{Mapping, Value};
    if !dat_core::mcp::valid_key(name) { bail!("server name: letters, digits and - only"); }
    if !(url.starts_with("https://") || url.starts_with("http://")) { bail!("url must start with http:// or https://"); }
    if load(root, profile)?.servers.contains_key(name) { bail!("MCP server {name} already exists"); }
    let mut server = Mapping::new();
    server.insert("url".into(), url.into());
    match auth {
        "none" => {}
        "oauth" => { server.insert("auth".into(), serde_yaml::from_str("{oauth: {}}")?); }
        "bearer" => {
            let key = format!("MCP_{}_TOKEN", name.to_uppercase().replace('-', "_"));
            let Some(t) = token.filter(|t| !t.is_empty()) else { bail!("bearer auth needs a token") };
            crate::settings::save_secret(root, &key, t)?;
            server.insert("auth".into(), serde_yaml::from_str(&format!("{{bearer: {key}}}"))?);
        }
        _ => bail!("auth is none, bearer or oauth"),
    }
    server.insert("tools".into(), Value::Mapping(Mapping::new()));
    let path = crate::profile::overlay_dir(root, profile).join("mcp.yaml");
    let mut doc: Value = if path.exists() { serde_yaml::from_str(&std::fs::read_to_string(&path)?)? } else { Value::Mapping(Mapping::new()) };
    let Some(top) = doc.as_mapping_mut() else { bail!("{}: not a mapping", path.display()) };
    let servers = top.entry("servers".into()).or_insert_with(|| Value::Mapping(Mapping::new()));
    let Some(servers) = servers.as_mapping_mut() else { bail!("{}: servers is not a mapping", path.display()) };
    servers.insert(name.into(), Value::Mapping(server));
    mkdir_private(path.parent().unwrap())?;
    write_atomic(&path, serde_yaml::to_string(&doc)?.as_bytes())
}

/// Tools the upstream offers: name, description, `read_only_hint` (true, false or null).
pub async fn upstream_tools(root: &Path, server: &str) -> Result<serde_json::Value> {
    host_call(root, reqwest::Method::GET, &format!("/tools/{server}"), None).await
}

/// Lists `tools` under `server` in the personal mcp.yaml (the server must already be configured
/// there). `read_only` marks tools the upstream does not declare read-only; it replaces the whole list.
pub fn allow_tools(root: &Path, profile: &str, server: &str, tools: &[(String, bool)]) -> Result<()> {
    use serde_yaml::{Mapping, Value};
    let path = crate::profile::overlay_dir(root, profile).join("mcp.yaml");
    let mut doc: Value = if path.exists() { serde_yaml::from_str(&std::fs::read_to_string(&path)?)? } else { Value::Null };
    let Some(srv) = doc.get_mut("servers").and_then(|s| s.get_mut(server)).and_then(Value::as_mapping_mut)
        else { bail!("{server} is not in {} (only servers added from the app can be edited)", path.display()) };
    let mut m = Mapping::new();
    for (t, assert_read_only) in tools {
        let mut cfg = Mapping::new();
        if *assert_read_only { cfg.insert("read_only".into(), true.into()); }
        m.insert(t.as_str().into(), Value::Mapping(cfg));
    }
    srv.insert("tools".into(), Value::Mapping(m));
    write_atomic(&path, serde_yaml::to_string(&doc)?.as_bytes())
}

/// Grant for one chat turn: every tool listed for `servers`, 10 minutes (the chat timeout) plus slack.
pub fn chat_grant(root: &Path, cfg: &GatewayConfig, servers: &[String]) -> Result<crate::runner::McpJob> {
    let mut tools = BTreeMap::new();
    for s in servers {
        let Some(sc) = cfg.servers.get(s) else { bail!("unknown MCP server {s}") };
        if sc.tools.is_empty() { bail!("{s}: no tools chosen yet (MCP menu → Tools…)") }
        tools.insert(s.clone(), sc.tools.keys().cloned().collect::<Vec<_>>());
    }
    let key = crate::runner::random_key()?;
    write_grant(root, &key, &dat_core::mcp::Grant { job: format!("chat-{}", &key[..8]), role: "chat".into(), tools,
        max_calls: 100, expires: crate::db::now() as u64 + 900 })?;
    Ok(crate::runner::McpJob::local(key, servers.to_vec()))
}

pub fn grant_path(root: &Path, key: &str) -> std::path::PathBuf {
    dir(root, "grants").join(format!("{key}.json"))
}

pub fn validate(cfg: &GatewayConfig, secrets: &HashMap<String, String>) -> Vec<String> {
    let mut problems = vec![];
    for (name, s) in &cfg.servers {
        if !dat_core::mcp::valid_key(name) { problems.push(format!("server name {name:?}: letters, digits and - only")); }
        if let Auth::Bearer(k) = &s.auth {
            if secrets.get(k).is_none_or(|v| v.is_empty()) { problems.push(format!("{name}: {k} missing in .env")); }
        }
        if s.timeout_secs >= 60 {
            problems.push(format!("{name}: timeout_secs {} must be below the Claude CLI's ~60 s tool timeout", s.timeout_secs));
        }
        if let Some(f) = &s.ca_file {
            match std::fs::read(f) {
                Err(e) => problems.push(format!("{name}: ca_file {f}: {e}")),
                Ok(b) if !reqwest::Certificate::from_pem_bundle(&b).is_ok_and(|c| !c.is_empty()) =>
                    problems.push(format!("{name}: ca_file {f}: no PEM certificate")),
                Ok(_) => {}
            }
        }
    }
    for (set, entries) in &cfg.prefetch {
        for e in entries {
            if !cfg.servers.get(&e.server).is_some_and(|s| s.tools.contains_key(&e.tool)) {
                problems.push(format!("prefetch {set}.{}: unknown {}:{}", e.name, e.server, e.tool));
            }
        }
    }
    problems
}

const GATEWAY: &str = "dat-mcp";
const OUT_NET: &str = "dat-mcp-out";
const HOST: &str = "http://127.0.0.1:8781";

/// The gateway's agent listener as this machine reaches it: worker jobs' calls only (run host
/// spec §6.2). Loopback only. 8781 (host control) never carries worker traffic.
pub const AGENT_PORT: u16 = 8782;

pub fn agent_endpoint() -> String {
    format!("http://127.0.0.1:{AGENT_PORT}")
}

/// The gateway container's layout. Another one (an older dat's) is recreated like a new image.
/// 2: the agent listener is published on 127.0.0.1:8782.
pub const LAYOUT: &str = "2";

/// `docker inspect -f '<image label>|<layout label>|<running>'` of the gateway.
fn parse_inspect(s: &str) -> (String, String, bool) {
    let mut f = s.trim().splitn(3, '|');
    let (image, layout, running) = (f.next().unwrap_or_default(), f.next().unwrap_or_default(), f.next().unwrap_or_default());
    (image.into(), layout.into(), running == "true")
}

/// A gateway that exists but runs another image or layout.
fn outdated(have_image: &str, have_layout: &str, image: &str) -> bool {
    !have_image.is_empty() && (have_image != image || have_layout != LAYOUT)
}

fn dir(root: &Path, sub: &str) -> std::path::PathBuf {
    root.join("data/mcp").join(sub)
}

pub fn gateway_args(root: &Path, uid_gid: &str, image_id: &str) -> Vec<String> {
    let v = |sub: &str, target: &str, mode: &str| ["-v".to_string(), format!("{}:{target}:{mode}", dir(root, sub).display())];
    let mut a: Vec<String> = ["run", "-d", "--name", GATEWAY, "--restart", "unless-stopped", "--read-only", "--cap-drop", "ALL",
        "--security-opt", "no-new-privileges", "--memory", "512m", "--cpus", "1", "--user", uid_gid,
        "--label", &format!("dat.mcp.image={image_id}"), "--label", &format!("dat.mcp.layout={LAYOUT}"),
        "--network", OUT_NET, "-p", "127.0.0.1:8781:8781", "-p", &format!("127.0.0.1:{AGENT_PORT}:8080")]
        .map(String::from).to_vec();
    a.extend(v("etc", "/etc/dat-mcp", "ro"));
    a.extend(v("grants", "/grants", "ro"));
    a.extend(v("oauth", "/oauth", "rw"));
    a.extend(v("audit", "/audit", "rw"));
    a.push("dat/mcp".into());
    a
}

fn mkdir_private(d: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(d)?;
    Ok(())
}

fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    f.write_all(data)?;
    drop(f);
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// The host token if `ensure_gateway` created one; never creates it.
pub fn read_host_token(root: &Path) -> Option<String> {
    std::fs::read_to_string(dir(root, "etc/host.token")).ok().map(|t| t.trim().to_string()).filter(|t| !t.is_empty())
}

pub fn host_token(root: &Path) -> Result<String> {
    let p = dir(root, "etc/host.token");
    if let Ok(t) = std::fs::read_to_string(&p) {
        return Ok(t.trim().to_string());
    }
    mkdir_private(p.parent().unwrap())?;
    let t = crate::runner::random_key()?;
    write_atomic(&p, t.as_bytes())?;
    Ok(t)
}

pub fn write_grant(root: &Path, key: &str, g: &dat_core::mcp::Grant) -> Result<()> {
    if !dat_core::mcp::valid_key(key) {
        bail!("bad grant key");
    }
    let d = dir(root, "grants");
    mkdir_private(&d)?;
    write_atomic(&d.join(format!("{key}.json")), &serde_json::to_vec(g)?)
}

/// Per-attempt grant for a job: fresh key, expires after the job timeout plus slack.
pub fn grant_for(root: &Path, job_id: &str, a: &Agent, tools: &BTreeMap<String, Vec<String>>) -> Result<crate::runner::McpJob> {
    let key = crate::runner::random_key()?;
    write_grant(root, &key, &dat_core::mcp::Grant {
        job: job_id.into(), role: a.role.clone(), tools: tools.clone(), max_calls: a.mcp_max_calls,
        expires: crate::db::now() as u64 + a.timeout_secs + 300 })?;
    Ok(crate::runner::McpJob::local(key, tools.keys().cloned().collect()))
}

/// A worker job's grant, as this laptop keeps it (run host spec §6.2), in
/// `data/mcp/worker/<id>.json` (0600). The run's record names only `id`. The key goes neither
/// there nor to the worker's disk. The grant file the gateway reads exists only from the job's
/// start (`activate_worker_grant`) until `revoke_worker_op`.
#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct WorkerGrant {
    pub key: String,
    pub job: String,
    pub role: String,
    pub tools: BTreeMap<String, Vec<String>>,
    pub max_calls: u32,
    /// The job's limit; the grant lasts this plus 300 s from the job's start.
    pub timeout_secs: u64,
    /// Per server: its `timeout_secs` + 30 s, how long the laptop waits for the gateway.
    pub deadlines: BTreeMap<String, u64>,
    /// The agent op it went with, bound before Start.
    #[serde(default)]
    pub op: Option<String>,
    /// When the grant file expires; `None` until the worker reports the job started.
    #[serde(default)]
    pub expires: Option<u64>,
    pub created: u64,
}

/// `key` is a credential: `Debug` leaves it out.
impl std::fmt::Debug for WorkerGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerGrant").field("job", &self.job).field("role", &self.role).field("tools", &self.tools)
            .field("op", &self.op).field("expires", &self.expires).finish_non_exhaustive()
    }
}

/// The record of a job that never started is swept after this long.
const NEVER_STARTED: u64 = 7 * 86400;

pub fn valid_grant_id(id: &str) -> bool {
    id.len() == 17 && id.starts_with('g') && id[1..].bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn worker_grant_path(root: &Path, id: &str) -> Result<std::path::PathBuf> {
    if !valid_grant_id(id) {
        bail!("bad worker grant id");
    }
    Ok(dir(root, "worker").join(format!("{id}.json")))
}

fn save_worker_grant(root: &Path, id: &str, g: &WorkerGrant) -> Result<()> {
    let p = worker_grant_path(root, id)?;
    mkdir_private(p.parent().unwrap())?;
    write_atomic(&p, &serde_json::to_vec(g)?)
}

pub fn load_worker_grant(root: &Path, id: &str) -> Result<WorkerGrant> {
    let p = worker_grant_path(root, id)?;
    Ok(serde_json::from_slice(&std::fs::read(&p).with_context(|| format!("worker grant {id}: gone (revoked or swept)"))?)?)
}

/// A worker job attempt's grant: a new key and record, and no grant file until the job starts.
pub fn worker_grant(root: &Path, cfg: &GatewayConfig, job_id: &str, a: &Agent, tools: &BTreeMap<String, Vec<String>>)
    -> Result<crate::runner::McpJob> {
    new_worker_grant(root, cfg, job_id, &a.role, tools, a.mcp_max_calls, a.timeout_secs)
}

/// A short grant for `dat worker check`'s probe of `server`: every listed tool, one call, and
/// live at once (the probe starts right away).
pub fn probe_grant(root: &Path, cfg: &GatewayConfig, server: &str) -> Result<crate::runner::McpJob> {
    let Some(sc) = cfg.servers.get(server) else { bail!("unknown MCP server {server}") };
    let tools = [(server.to_string(), sc.tools.keys().cloned().collect::<Vec<_>>())].into();
    let job = format!("probe-{}", &crate::runner::random_key()?[..8]);
    let m = new_worker_grant(root, cfg, &job, "probe", &tools, 1, 60)?;
    let id = m.grant.as_deref().expect("a worker grant");
    if let Err(e) = activate_worker_grant(root, id, crate::db::now() as u64) {
        revoke_worker_grant(root, id);
        return Err(e);
    }
    Ok(m)
}

/// A new key and its grant record, unactivated: no grant file until the caller activates it.
fn new_worker_grant(root: &Path, cfg: &GatewayConfig, job_id: &str, role: &str, tools: &BTreeMap<String, Vec<String>>,
    max_calls: u32, timeout_secs: u64) -> Result<crate::runner::McpJob> {
    let key = crate::runner::random_key()?;
    let id = format!("g{}", &crate::runner::random_key()?[..16]);
    let deadlines = tools.keys()
        .map(|s| Ok((s.clone(), cfg.servers.get(s).with_context(|| format!("MCP server {s}: not configured"))?.timeout_secs + 30)))
        .collect::<Result<_>>()?;
    save_worker_grant(root, &id, &WorkerGrant { key: key.clone(), job: job_id.into(), role: role.into(), tools: tools.clone(),
        max_calls, timeout_secs, deadlines, op: None, expires: None, created: crate::db::now() as u64 })?;
    Ok(crate::runner::McpJob { key, servers: tools.keys().cloned().collect(), endpoint: None, grant: Some(id) })
}

pub fn bind_worker_grant(root: &Path, id: &str, op: &str) -> Result<WorkerGrant> {
    let mut g = load_worker_grant(root, id)?;
    match &g.op {
        Some(o) if o == op => {}
        Some(_) => bail!("worker grant {id} serves another op"),
        None => {
            g.op = Some(op.into());
            save_worker_grant(root, id, &g)?;
        }
    }
    Ok(g)
}

pub fn activate_worker_grant(root: &Path, id: &str, now: u64) -> Result<WorkerGrant> {
    let mut g = load_worker_grant(root, id)?;
    let expires = match g.expires {
        Some(e) => e,
        None => {
            let e = now + g.timeout_secs + 300;
            g.expires = Some(e);
            save_worker_grant(root, id, &g)?;
            e
        }
    };
    if expires > now && !grant_path(root, &g.key).exists() {
        write_grant(root, &g.key, &dat_core::mcp::Grant { job: g.job.clone(), role: g.role.clone(), tools: g.tools.clone(),
            max_calls: g.max_calls, expires })?;
    }
    Ok(g)
}

/// Ends every grant bound to `op`: the gateway refuses its key from now on. A record whose grant
/// file could not be deleted stays, so a later revoke retries; it is not counted.
pub fn revoke_worker_op(root: &Path, op: &str) -> usize {
    let mut n = 0;
    for e in std::fs::read_dir(dir(root, "worker")).into_iter().flatten().flatten() {
        if e.path().extension().is_none_or(|x| x != "json") {
            continue; // in-flight .tmp writes
        }
        let Some(g) = std::fs::read(e.path()).ok().and_then(|b| serde_json::from_slice::<WorkerGrant>(&b).ok()) else { continue };
        if g.op.as_deref() != Some(op) {
            continue;
        }
        if remove_worker_grant(root, &e.path(), &g, &format!("op {op}")) {
            n += 1;
        }
    }
    n
}

/// Ends worker grant `id` whatever op it serves (or none): its grant file, then its record.
/// Synchronous, for a `Drop`. Same rule as `revoke_worker_op`: a record whose grant file could
/// not be deleted stays. False when nothing was removed.
pub fn revoke_worker_grant(root: &Path, id: &str) -> bool {
    let Ok(p) = worker_grant_path(root, id) else { return false };
    let Some(g) = std::fs::read(&p).ok().and_then(|b| serde_json::from_slice::<WorkerGrant>(&b).ok()) else { return false };
    remove_worker_grant(root, &p, &g, &format!("grant {id}"))
}

/// The grant file of `g`, then its record at `record`; the record stays if the file won't go.
fn remove_worker_grant(root: &Path, record: &Path, g: &WorkerGrant, what: &str) -> bool {
    // A key `write_grant` refuses never had a grant file.
    if dat_core::mcp::valid_key(&g.key) {
        match std::fs::remove_file(grant_path(root, &g.key)) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                eprintln!("dat-mcp: revoking {what}: grant of {} not deleted: {err}", record.display());
                return false;
            }
        }
    }
    std::fs::remove_file(record).is_ok()
}

pub fn sweep_expired_grants(root: &Path, now: u64) -> Result<usize> {
    let mut n = 0;
    for e in std::fs::read_dir(dir(root, "grants")).into_iter().flatten().flatten() {
        if e.path().extension().is_none_or(|x| x != "json") {
            continue; // in-flight .tmp writes
        }
        let g: Option<dat_core::mcp::Grant> = std::fs::read(e.path()).ok().and_then(|b| serde_json::from_slice(&b).ok());
        if g.is_none_or(|g| g.expires <= now) {
            match std::fs::remove_file(e.path()) {
                Ok(()) => n += 1,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => eprintln!("dat-mcp: sweeping {}: {err}", e.path().display()),
            }
        }
    }
    for e in std::fs::read_dir(dir(root, "worker")).into_iter().flatten().flatten() {
        if e.path().extension().is_none_or(|x| x != "json") {
            continue; // in-flight .tmp writes
        }
        let g: Option<WorkerGrant> = std::fs::read(e.path()).ok().and_then(|b| serde_json::from_slice(&b).ok());
        let done = g.is_none_or(|g| match g.expires {
            Some(x) => x <= now,
            None => g.created + NEVER_STARTED <= now,
        });
        if done {
            match std::fs::remove_file(e.path()) {
                Ok(()) => n += 1,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => eprintln!("dat-mcp: sweeping {}: {err}", e.path().display()),
            }
        }
    }
    Ok(n)
}

fn unexpired_grants(root: &Path, now: u64) -> bool {
    std::fs::read_dir(dir(root, "grants")).into_iter().flatten().flatten().any(|e| {
        std::fs::read(e.path()).ok().and_then(|b| serde_json::from_slice::<dat_core::mcp::Grant>(&b).ok()).is_some_and(|g| g.expires > now)
    })
}

/// Unix seconds to `YYYY-MM-DDTHH:MM:SSZ` (Howard Hinnant's civil_from_days).
fn time_rfc3339(secs: i128) -> String {
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i128::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

pub fn resolve_relative(args: &serde_json::Map<String, serde_json::Value>, l: &dat_core::mcp::Limits, now: u64) -> serde_json::Map<String, serde_json::Value> {
    let mut out = args.clone();
    let Some(t) = &l.time_range else { return out };
    for name in [&t.start, &t.end] {
        let Some(s) = args.get(name).and_then(|v| v.as_str()) else { continue };
        let secs = if s == "now" {
            Some(now as i128)
        } else {
            s.strip_prefix('-').and_then(|d| dat_core::mcp::parse_duration(d).ok()).map(|d| now as i128 - d as i128)
        };
        if let Some(secs) = secs {
            let v = match t.unit {
                dat_core::mcp::TimeUnit::Ns => (secs * 1_000_000_000).to_string(),
                dat_core::mcp::TimeUnit::Ms => (secs * 1_000).to_string(),
                dat_core::mcp::TimeUnit::S => secs.to_string(),
                dat_core::mcp::TimeUnit::Rfc3339 => time_rfc3339(secs),
            };
            out.insert(name.clone(), v.into());
        }
    }
    out
}

fn docker(args: &[&str]) -> Result<std::process::Output> {
    Ok(std::process::Command::new("docker").args(args).output()?)
}

/// Cross-process lock: dat serve, dat run, dat mcp login and the app are separate processes.
/// The blocking flock runs on the blocking pool so it never stalls a runtime worker.
async fn lock(root: &Path) -> Result<std::fs::File> {
    for sub in ["etc", "grants", "oauth", "audit"] {
        mkdir_private(&dir(root, sub))?;
    }
    let path = dir(root, ".lock");
    tokio::task::spawn_blocking(move || -> Result<std::fs::File> {
        let f = std::fs::File::create(path)?;
        f.lock()?; // released on drop
        Ok(f)
    }).await?
}

/// Whether `docker network connect` failed only because the container is already attached.
fn connect_benign(stderr: &str) -> bool {
    stderr.contains("already exists")
}

fn ensure_connected() -> Result<()> {
    let out = docker(&["network", "connect", "--alias", GATEWAY, crate::runner::NETWORK, GATEWAY])?;
    let err = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() && !connect_benign(&err) {
        bail!("connecting dat-mcp to {}: {err}", crate::runner::NETWORK);
    }
    Ok(())
}

fn docker_ok(args: &[&str]) -> Result<()> {
    let out = docker(args)?;
    if !out.status.success() {
        bail!("docker {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr));
    }
    Ok(())
}

fn pending_path(root: &Path) -> std::path::PathBuf {
    dir(root, "restart_pending")
}

/// New image id waiting for running jobs to finish before the gateway is recreated.
pub fn restart_pending(root: &Path) -> Option<String> {
    std::fs::read_to_string(pending_path(root)).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// The file name a server's `ca_file` is copied to in `data/mcp/etc/`.
fn ca_name(server: &str) -> String {
    format!("{server}.ca.pem")
}

/// gateway.json always holds every prefetch set with relative times resolved, and `ca_file`
/// as the copy's file name in etc/.
fn resolved_config(cfg: &GatewayConfig, now: u64) -> GatewayConfig {
    let mut c = cfg.clone();
    for (name, s) in c.servers.iter_mut() {
        if s.ca_file.is_some() { s.ca_file = Some(ca_name(name)); }
    }
    for e in c.prefetch.values_mut().flatten() {
        if let Some(t) = cfg.servers.get(&e.server).and_then(|s| s.tools.get(&e.tool)) {
            e.args = resolve_relative(&e.args, &t.limits, now);
        }
    }
    c
}

pub async fn ensure_gateway(root: &Path, cfg: &GatewayConfig) -> Result<()> {
    let _lock = lock(root).await?;
    crate::runner::ensure_network(root)?;
    if !docker(&["network", "inspect", OUT_NET])?.status.success() {
        docker(&["network", "create", OUT_NET])?;
    }
    // etc/: config and secrets (only the names cfg references)
    let env = crate::config::secrets(root)?;
    let secrets: BTreeMap<&str, &str> = cfg.servers.values().filter_map(|s| match &s.auth {
        Auth::Bearer(k) => env.get(k).map(|v| (k.as_str(), v.as_str())),
        _ => None,
    }).collect();
    let now = crate::db::now() as u64;
    for (name, s) in &cfg.servers {
        if let Some(f) = &s.ca_file {
            let pem = std::fs::read(f).with_context(|| format!("{name}: ca_file {f}"))?;
            write_atomic(&dir(root, &format!("etc/{}", ca_name(name))), &pem)?;
        }
    }
    write_atomic(&dir(root, "etc/gateway.json"), &serde_json::to_vec(&resolved_config(cfg, now))?)?;
    write_atomic(&dir(root, "etc/secrets.json"), &serde_json::to_vec(&secrets)?)?;
    host_token(root)?;
    let image = String::from_utf8(docker(&["image", "inspect", "-f", "{{.Id}}", "dat/mcp"])?.stdout)?.trim().to_string();
    if image.is_empty() {
        bail!("image dat/mcp missing (see `dat doctor`)");
    }
    let inspect = String::from_utf8(docker(&["inspect", "-f",
        "{{index .Config.Labels \"dat.mcp.image\"}}|{{index .Config.Labels \"dat.mcp.layout\"}}|{{.State.Running}}", GATEWAY])?.stdout)?;
    let (have, layout, running) = parse_inspect(&inspect);
    if outdated(&have, &layout, &image) {
        if unexpired_grants(root, now) {
            if restart_pending(root).as_deref() != Some(image.as_str()) {
                write_atomic(&pending_path(root), image.as_bytes())?;
                eprintln!("dat-mcp: restart pending (new image), jobs still running");
            }
        } else {
            docker(&["rm", "-f", GATEWAY])?;
        }
    }
    let exists = docker(&["inspect", GATEWAY])?.status.success();
    if !exists {
        let uid_gid = format!("{}:{}", crate::runner::id("-u")?, crate::runner::id("-g")?);
        let out = std::process::Command::new("docker").args(gateway_args(root, &uid_gid, &image)).output()?;
        if !out.status.success() && !String::from_utf8_lossy(&out.stderr).contains("is already in use") {
            bail!("starting dat-mcp: {}", String::from_utf8_lossy(&out.stderr));
        }
        let _ = std::fs::remove_file(pending_path(root));
    } else if !running {
        docker_ok(&["start", GATEWAY])?;
    }
    ensure_connected()?;
    reload(root).await?;
    if !unexpired_grants(root, now) && !docker(&["exec", GATEWAY, "getent", "hosts", "example.com"])?.status.success() {
        docker_ok(&["restart", GATEWAY])?;
        ensure_connected()?;
        reload(root).await?;
    }
    Ok(())
}

/// Request timeout: 10 s for /reload and /healthz, 60 s for the OAuth token exchange. Prefetch runs upstream calls (up to ~50 s each),
/// so it gets a flat 300 s.
fn call_timeout(path: &str) -> std::time::Duration {
    std::time::Duration::from_secs(if path.starts_with("/prefetch/") { 300 } else if path.starts_with("/oauth/") { 60 } else { 10 })
}

async fn host_call(root: &Path, method: reqwest::Method, path: &str, body: Option<serde_json::Value>) -> Result<serde_json::Value> {
    host_call_with(&host_token(root)?, method, path, body).await
}

async fn host_call_with(token: &str, method: reqwest::Method, path: &str, body: Option<serde_json::Value>) -> Result<serde_json::Value> {
    let client = reqwest::Client::builder().connect_timeout(std::time::Duration::from_secs(2)).timeout(call_timeout(path)).build()?;
    let mut r = client.request(method, format!("{HOST}{path}")).bearer_auth(token);
    if let Some(b) = body {
        r = r.json(&b);
    }
    let resp = r.send().await?;
    let status = resp.status();
    let v: serde_json::Value = resp.json().await.unwrap_or_default();
    if !status.is_success() {
        bail!("dat-mcp {path}: {status} {}", v["error"].as_str().unwrap_or_default());
    }
    Ok(v)
}

async fn reload(root: &Path) -> Result<()> {
    let mut last = None;
    for _ in 0..20 {
        match host_call(root, reqwest::Method::POST, "/reload", None).await {
            Ok(_) => return Ok(()),
            Err(e) => {
                last = Some(e);
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        }
    }
    Err(last.unwrap())
}

pub async fn health(root: &Path) -> Result<BTreeMap<String, String>> {
    Ok(serde_json::from_value(host_call(root, reqwest::Method::GET, "/healthz", None).await?)?)
}

/// The label a fresh upstream has until its first probe finishes.
const NOT_CONNECTED: &str = "down: not connected yet";
const GATEWAY_DOWN: &str = "down: gateway not running";

/// Needed servers that are not `ok`, as `name (label)`.
pub fn unhealthy(need: &[&String], health: &BTreeMap<String, String>) -> Vec<String> {
    need.iter().filter(|s| health.get(s.as_str()).map(String::as_str) != Some("ok"))
        .map(|s| format!("{s} ({})", health.get(s.as_str()).map(String::as_str).unwrap_or("unknown"))).collect()
}

/// Poll `fetch` every `every`, up to `max`, while a needed server is still "not connected yet"
/// (the gateway probes new upstreams right after a reload; this waits for that probe).
async fn settle<F, Fut>(need: &[&String], mut fetch: F, every: std::time::Duration, max: std::time::Duration)
    -> Result<BTreeMap<String, String>>
where F: FnMut() -> Fut, Fut: std::future::Future<Output = Result<BTreeMap<String, String>>> {
    let until = tokio::time::Instant::now() + max;
    loop {
        let h = fetch().await?;
        let pending = need.iter().any(|s| h.get(s.as_str()).map(String::as_str) == Some(NOT_CONNECTED));
        if !pending || tokio::time::Instant::now() + every > until { return Ok(h); }
        tokio::time::sleep(every).await;
    }
}

/// Health of the gateway's servers once every needed one has finished its first probe
/// (500 ms polls, up to 15 s). Shared by job start (flow) and `dat run`.
pub async fn needed_health(root: &Path, need: &[&String]) -> Result<BTreeMap<String, String>> {
    settle(need, || health(root), std::time::Duration::from_millis(500), std::time::Duration::from_secs(15)).await
}

/// `dat mcp status`: one label per configured server. Never starts the gateway or creates
/// files; a gateway that isn't set up or doesn't answer reports every server as not running.
pub async fn status(root: &Path, cfg: &GatewayConfig) -> BTreeMap<String, String> {
    if cfg.servers.is_empty() { return BTreeMap::new(); }
    let live: Option<BTreeMap<String, String>> = match read_host_token(root) {
        None => None,
        Some(t) => host_call_with(&t, reqwest::Method::GET, "/healthz", None).await.ok()
            .and_then(|v| serde_json::from_value(v).ok()),
    };
    status_labels(cfg, live.as_ref())
}

fn status_labels(cfg: &GatewayConfig, live: Option<&BTreeMap<String, String>>) -> BTreeMap<String, String> {
    cfg.servers.keys().map(|s| {
        let label = match live {
            None => GATEWAY_DOWN.to_string(),
            Some(h) => h.get(s).cloned().unwrap_or_else(|| "down: not loaded by the gateway yet".into()),
        };
        (s.clone(), label)
    }).collect()
}

pub async fn prefetch(root: &Path, cfg: &GatewayConfig, set: &str, job: &str, role: &str) -> Result<serde_json::Value> {
    // Relative times are resolved here, in each tool's unit; the gateway passes prefetch args through.
    // The lock covers only write + reload, never the long /prefetch call.
    {
        let _lock = lock(root).await?;
        let now = crate::db::now() as u64;
        write_atomic(&dir(root, "etc/gateway.json"), &serde_json::to_vec(&resolved_config(cfg, now))?)?;
        reload(root).await?;
    }
    host_call(root, reqwest::Method::POST, &format!("/prefetch/{set}"), Some(serde_json::json!({"job": job, "role": role}))).await
}

#[derive(Debug, PartialEq)]
pub enum Callback {
    /// `iss` is the RFC 9207 issuer some servers add; the gateway checks it.
    Code { code: String, state: String, iss: Option<String> },
    Error { error: String, description: Option<String> },
}

/// Classifies the first request line of the OAuth redirect; None for anything but `/cb?...`.
pub fn parse_cb(head: &str) -> Option<Callback> {
    let path = head.lines().next()?.split(' ').nth(1)?;
    let q = path.strip_prefix("/cb?")?;
    let get = |k: &str| q.split('&').find_map(|kv| kv.strip_prefix(&format!("{k}="))).map(pct_decode);
    if let Some(error) = get("error") {
        return Some(Callback::Error { error, description: get("error_description") });
    }
    Some(Callback::Code { code: get("code")?, state: get("state")?, iss: get("iss") })
}

/// Parses `GET /cb?code=..&state=..` from the first request line of the OAuth redirect.
pub fn parse_callback(head: &str) -> Option<(String, String)> {
    match parse_cb(head)? {
        Callback::Code { code, state, .. } => Some((code, state)),
        Callback::Error { .. } => None,
    }
}

fn hex(b: u8) -> Option<u8> {
    match b { b'0'..=b'9' => Some(b - b'0'), b'a'..=b'f' => Some(b - b'a' + 10), b'A'..=b'F' => Some(b - b'A' + 10), _ => None }
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) { out.push(h * 16 + l); i += 3; continue; }
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Starts an OAuth login: returns the origins to confirm, the authorize URL and the loopback listener.
pub async fn login_start(root: &Path, server: &str) -> Result<(Vec<String>, String, tokio::net::TcpListener)> {
    let cfg = load(root, &crate::profile::active_name(root))?;
    ensure_gateway(root, &cfg).await?;
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let redirect = format!("http://127.0.0.1:{}/cb", l.local_addr()?.port());
    let v = host_call(root, reqwest::Method::POST, &format!("/oauth/{server}/start"), Some(serde_json::json!({"redirect_uri": redirect}))).await?;
    Ok((serde_json::from_value(v["origins"].clone())?, v["authorize_url"].as_str().unwrap_or_default().into(), l))
}

/// Waits for the browser callback (5 min) and completes the exchange with the confirmed origins.
pub async fn login_finish(root: &Path, server: &str, l: tokio::net::TcpListener, accepted: Vec<String>) -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (code, state, iss) = tokio::time::timeout(std::time::Duration::from_secs(300), async {
        loop {
            let Ok((mut s, _)) = l.accept().await else { continue };
            let mut buf = vec![0u8; 8192];
            let n = match tokio::time::timeout(std::time::Duration::from_secs(5), s.read(&mut buf)).await {
                Ok(Ok(n)) => n,
                _ => continue,
            };
            let reply = |body: &str, status: &str| format!("HTTP/1.1 {status}\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n{body}");
            match parse_cb(&String::from_utf8_lossy(&buf[..n])) {
                Some(Callback::Code { code, state, iss }) => {
                    let _ = s.write_all(reply("<p>Logged in. You can close this tab.</p>", "200 OK").as_bytes()).await;
                    return anyhow::Ok((code, state, iss));
                }
                Some(Callback::Error { error, description }) => {
                    let _ = s.write_all(reply("<p>Login failed. You can close this tab.</p>", "200 OK").as_bytes()).await;
                    bail!("authorization failed: {error}{}", description.map(|d| format!(" ({d})")).unwrap_or_default());
                }
                None => { let _ = s.write_all(reply("", "404 Not Found").as_bytes()).await; }
            }
        }
    }).await.context("no browser callback within 5 minutes")??;
    host_call(root, reqwest::Method::POST, &format!("/oauth/{server}/finish"),
        Some(serde_json::json!({"code": code, "state": state, "iss": iss, "accepted_origins": accepted}))).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_writes_overlay_and_token_and_refuses_duplicates() {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        add(r, "p", "my-srv", "https://x.test/mcp", "bearer", Some("tok")).unwrap();
        let cfg = load(r, "p").unwrap();
        assert_eq!(cfg.servers["my-srv"].auth, Auth::Bearer("MCP_MY_SRV_TOKEN".into()));
        assert!(std::fs::read_to_string(r.join(".env")).unwrap().contains("MCP_MY_SRV_TOKEN=tok"));
        assert!(add(r, "p", "my-srv", "https://x.test/mcp", "none", None).is_err());
        add(r, "p", "o", "http://y.test/mcp", "oauth", None).unwrap();
        assert!(matches!(load(r, "p").unwrap().servers["o"].auth, Auth::Oauth(_)));
        assert!(add(r, "p", "b", "ftp://x", "none", None).is_err());
    }

    #[test]
    fn allow_replaces_tool_list_of_app_servers_only() {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        add(r, "p", "s", "https://x.test/mcp", "none", None).unwrap();
        allow_tools(r, "p", "s", &[("a".into(), false), ("b".into(), true)]).unwrap();
        let tools = load(r, "p").unwrap().servers["s"].tools.clone();
        assert!(!tools["a"].read_only && tools["b"].read_only);
        let g = chat_grant(r, &load(r, "p").unwrap(), &["s".into()]).unwrap();
        assert!(grant_path(r, &g.key).exists());
        allow_tools(r, "p", "s", &[]).unwrap();
        assert!(load(r, "p").unwrap().servers["s"].tools.is_empty());
        assert!(chat_grant(r, &load(r, "p").unwrap(), &["s".into()]).is_err());
        assert!(allow_tools(r, "p", "other", &[]).is_err());
        assert!(chat_grant(r, &load(r, "p").unwrap(), &["nope".into()]).is_err());
    }

    #[test]
    fn callback_decoding_is_byte_safe() {
        assert_eq!(parse_callback("GET /cb?code=%a\u{e9}&state=x HTTP/1.1"), Some(("%a\u{e9}".into(), "x".into())));
        assert_eq!(parse_callback("GET /cb?code=%zz&state=x HTTP/1.1"), Some(("%zz".into(), "x".into())));
        assert_eq!(parse_callback("GET /cb?code=%+1&state=x HTTP/1.1"), Some(("% 1".into(), "x".into())));
    }

    #[test]
    fn callback_error_is_classified() {
        assert_eq!(parse_cb("GET /cb?error=access_denied&error_description=No+thanks&state=s HTTP/1.1"),
            Some(Callback::Error { error: "access_denied".into(), description: Some("No thanks".into()) }));
        assert_eq!(parse_cb("GET /cb?code=c&state=s HTTP/1.1"), Some(Callback::Code { code: "c".into(), state: "s".into(), iss: None }));
        assert_eq!(parse_cb("GET /cb?code=c&state=s&iss=https%3A%2F%2Fa.test HTTP/1.1"),
            Some(Callback::Code { code: "c".into(), state: "s".into(), iss: Some("https://a.test".into()) }));
    }

    #[test]
    fn parses_callback() {
        assert_eq!(parse_callback("GET /cb?code=abc&state=x%2Fy HTTP/1.1\r\n"), Some(("abc".into(), "x/y".into())));
        assert_eq!(parse_callback("GET /other HTTP/1.1\r\n"), None);
        assert_eq!(parse_callback("GET /cb?code=a%2&state=s HTTP/1.1\r\n"), Some(("a%2".into(), "s".into())));
    }

    fn cfg() -> GatewayConfig {
        serde_yaml::from_str("servers:\n  loki:\n    url: http://x\n    auth: {bearer: MCP_LOKI_TOKEN}\n    tools: {q: {}, l: {}}\nprefetch:\n  snap: [{as: a, server: loki, tool: q}]").unwrap()
    }

    #[test]
    fn resolves_and_validates() {
        let mut a = crate::config::test_agent("log_checker");
        a.mcp = vec![("loki".into(), "*".into())];
        a.prefetch = Some("snap".into());
        assert_eq!(resolve_tools(&cfg(), &a).unwrap()["loki"], ["l", "q"]);
        a.mcp = vec![("loki".into(), "nope".into())];
        assert!(resolve_tools(&cfg(), &a).unwrap_err().to_string().contains("log_checker: unknown MCP server/tool loki:nope"));
        a.mcp = vec![];
        a.prefetch = Some("missing".into());
        assert!(resolve_tools(&cfg(), &a).is_err());
        let problems = validate(&cfg(), &Default::default());
        assert!(problems.iter().any(|p| p.contains("MCP_LOKI_TOKEN")));
    }

    #[test]
    fn layered_mcp_yaml() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("profiles/p")).unwrap();
        std::fs::create_dir_all(d.path().join("config/local/p")).unwrap();
        std::fs::write(d.path().join("profiles/p/mcp.yaml"), "servers:\n  loki: {url: http://team, tools: {q: {}}}").unwrap();
        std::fs::write(d.path().join("config/local/p/mcp.yaml"), "servers:\n  loki: {url: http://mine}").unwrap();
        assert_eq!(load(d.path(), "p").unwrap().servers["loki"].url, "http://mine");
        assert!(load(d.path(), "none").unwrap().servers.is_empty());
    }

    #[test]
    fn gateway_args_are_hardened() {
        let a = gateway_args(Path::new("/r"), "1000:1000", "sha256:abc").join(" ");
        for want in ["--user 1000:1000", "--read-only", "--cap-drop ALL", "--security-opt no-new-privileges",
            "--memory 512m", "--cpus 1", "--network dat-mcp-out", "-p 127.0.0.1:8781:8781", "-v /r/data/mcp/etc:/etc/dat-mcp:ro",
            "-v /r/data/mcp/grants:/grants:ro", "-v /r/data/mcp/oauth:/oauth:rw", "-v /r/data/mcp/audit:/audit:rw",
            "--label dat.mcp.image=sha256:abc", "--restart unless-stopped", "-p 127.0.0.1:8782:8080",
            "--label dat.mcp.layout=2"] {
            assert!(a.contains(want), "{want}");
        }
        assert!(!a.contains(" -e "), "no env: secrets live in etc/");
        assert!(!a.contains("0.0.0.0:"), "loopback only");
    }

    #[test]
    fn an_older_gateway_layout_is_outdated() {
        assert_eq!(parse_inspect("sha256:a|2|true\n"), ("sha256:a".into(), "2".into(), true));
        assert_eq!(parse_inspect("sha256:a||false"), ("sha256:a".into(), String::new(), false));
        assert_eq!(parse_inspect(""), (String::new(), String::new(), false));
        assert!(!outdated("", "", "sha256:a"), "no gateway yet: nothing to replace");
        assert!(!outdated("sha256:a", "2", "sha256:a"));
        assert!(outdated("sha256:a", "", "sha256:a"), "a gateway without the 8782 port");
        assert!(outdated("sha256:old", "2", "sha256:a"));
    }

    #[test]
    fn grants_and_sweep() {
        let d = tempfile::tempdir().unwrap();
        let g = |exp| dat_core::mcp::Grant { job: "j".into(), role: "r".into(), tools: Default::default(), max_calls: 1, expires: exp };
        write_grant(d.path(), "live", &g(200)).unwrap();
        write_grant(d.path(), "dead", &g(50)).unwrap();
        assert!(write_grant(d.path(), "../x", &g(200)).is_err());
        assert_eq!(sweep_expired_grants(d.path(), 100).unwrap(), 1);
        assert!(d.path().join("data/mcp/grants/live.json").exists());
        assert!(!d.path().join("data/mcp/grants/dead.json").exists());
    }

    #[test]
    fn relative_prefetch_times() {
        let l: dat_core::mcp::Limits = serde_json::from_value(serde_json::json!({"time_range":
            {"start": "start", "end": "end", "unit": "ns", "max": "6h", "default": "1h"}})).unwrap();
        let args = serde_json::json!({"start": "-7d", "end": "now", "query": "q"}).as_object().unwrap().clone();
        let r = resolve_relative(&args, &l, 1_000_000);
        assert_eq!(r["end"], "1000000000000000");
        assert_eq!(r["start"], ((1_000_000 - 7 * 86400) as i128 * 1_000_000_000).to_string());
        assert_eq!(r["query"], "q");
    }

    #[test]
    fn rfc3339_formatting() {
        assert_eq!(time_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(time_rfc3339(1_800_000_000), "2027-01-15T08:00:00Z");
    }

    #[test]
    fn host_token_is_created_once_with_0600() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let t = host_token(d.path()).unwrap();
        assert_eq!(t.len(), 32);
        assert_eq!(host_token(d.path()).unwrap(), t);
        let m = std::fs::metadata(d.path().join("data/mcp/etc/host.token")).unwrap().permissions().mode();
        assert_eq!(m & 0o777, 0o600);
    }

    #[test]
    fn connect_errors_benign_only_when_already_attached() {
        assert!(connect_benign("Error response from daemon: endpoint with name dat-mcp already exists in network dat-agents"));
        assert!(!connect_benign("Error response from daemon: No such container: dat-mcp"));
    }

    #[test]
    fn resolved_config_covers_every_set() {
        let c: GatewayConfig = serde_yaml::from_str("servers:\n  l:\n    url: http://x\n    tools:\n      q: {limits: {time_range: {start: s, end: e, unit: s, max: 6h, default: 1h}}}\nprefetch:\n  a: [{as: x, server: l, tool: q, args: {s: -1h, e: now}}]\n  b: [{as: y, server: l, tool: q, args: {s: -2h}}]").unwrap();
        let r = resolved_config(&c, 10_000);
        assert_eq!(r.prefetch["a"][0].args["s"], "6400");
        assert_eq!(r.prefetch["a"][0].args["e"], "10000");
        assert_eq!(r.prefetch["b"][0].args["s"], "2800");
    }

    #[test]
    fn validate_reports_timeout_and_ca_file() {
        let d = tempfile::tempdir().unwrap();
        let mut c = cfg();
        let secrets: HashMap<String, String> = [("MCP_LOKI_TOKEN".to_string(), "t".to_string())].into();
        assert!(validate(&c, &secrets).is_empty());
        let loki = c.servers.get_mut("loki").unwrap();
        loki.timeout_secs = 60;
        loki.ca_file = Some(d.path().join("missing.pem").display().to_string());
        let p = validate(&c, &secrets).join("; ");
        assert!(p.contains("loki: timeout_secs 60 must be below the Claude CLI's ~60 s tool timeout"), "{p}");
        assert!(p.contains("loki: ca_file") && p.contains("missing.pem"), "{p}");
        std::fs::write(d.path().join("missing.pem"), "not pem").unwrap();
        assert!(validate(&c, &secrets).join("; ").contains("no PEM certificate"));
    }

    #[test]
    fn ca_file_is_profile_relative_and_copied_by_name() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("profiles/p")).unwrap();
        std::fs::create_dir_all(d.path().join("config/local/p")).unwrap();
        std::fs::write(d.path().join("profiles/p/mcp.yaml"),
            "servers:\n  a: {url: http://a, ca_file: team.pem, tools: {q: {}}}\n  b: {url: http://b, ca_file: mine.pem, tools: {q: {}}}\n  c: {url: http://c, ca_file: /etc/ssl/x.pem, tools: {q: {}}}").unwrap();
        std::fs::write(d.path().join("config/local/p/mine.pem"), "x").unwrap();
        let c = load(d.path(), "p").unwrap();
        assert_eq!(c.servers["a"].ca_file.as_deref(), Some(d.path().join("profiles/p/team.pem").to_str().unwrap()));
        assert_eq!(c.servers["b"].ca_file.as_deref(), Some(d.path().join("config/local/p/mine.pem").to_str().unwrap()));
        assert_eq!(c.servers["c"].ca_file.as_deref(), Some("/etc/ssl/x.pem"));
        let r = resolved_config(&c, 0);
        assert_eq!(r.servers["a"].ca_file.as_deref(), Some("a.ca.pem"));
        assert_eq!(r.servers["c"].ca_file.as_deref(), Some("c.ca.pem"));
    }

    #[tokio::test]
    async fn settle_waits_only_for_not_connected_yet() {
        let (loki, other) = ("loki".to_string(), "other".to_string());
        let ms = std::time::Duration::from_millis;
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let labels = |n: usize| -> BTreeMap<String, String> {
            let l = if n < 2 { NOT_CONNECTED } else { "ok" };
            [("loki".to_string(), l.to_string()), ("other".to_string(), NOT_CONNECTED.to_string())].into()
        };
        let fetch = || { let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst); async move { Ok(labels(n)) } };
        let h = settle(&[&loki], fetch, ms(1), ms(1000)).await.unwrap();
        assert_eq!(h["loki"], "ok");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 3);
        // an unneeded server never delays; a real down reason is final at once
        calls.store(5, std::sync::atomic::Ordering::SeqCst);
        let fetch = || { let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst); async move { Ok(labels(n)) } };
        settle(&[&loki], fetch, ms(1), ms(1000)).await.unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 6);
        // gives up after max with the last answer
        let fetch = || async { Ok(labels(0)) };
        let h = settle(&[&other], fetch, ms(5), ms(20)).await.unwrap();
        assert_eq!(h["other"], NOT_CONNECTED);
        assert_eq!(unhealthy(&[&loki, &other], &labels(0)), [format!("loki ({NOT_CONNECTED})"), format!("other ({NOT_CONNECTED})")]);
    }

    #[tokio::test]
    async fn status_without_servers_or_gateway_touches_nothing() {
        let d = tempfile::tempdir().unwrap();
        assert!(status(d.path(), &GatewayConfig::default()).await.is_empty());
        // servers but no host token: the gateway was never set up
        let s = status(d.path(), &cfg()).await;
        assert_eq!(s["loki"], GATEWAY_DOWN);
        assert!(!d.path().join("data").exists(), "status must not create files");
        let live: BTreeMap<String, String> = [("loki".to_string(), "ok".to_string()), ("gone".to_string(), "ok".to_string())].into();
        let l = status_labels(&cfg(), Some(&live));
        assert_eq!(l.len(), 1);
        assert_eq!(l["loki"], "ok");
    }

    #[test]
    fn sweep_skips_tmp_and_pending_marker_reads() {
        let d = tempfile::tempdir().unwrap();
        let gd = d.path().join("data/mcp/grants");
        std::fs::create_dir_all(&gd).unwrap();
        std::fs::write(gd.join("x.tmp"), "partial").unwrap();
        assert_eq!(sweep_expired_grants(d.path(), 100).unwrap(), 0);
        assert!(gd.join("x.tmp").exists());
        assert_eq!(restart_pending(d.path()), None);
        std::fs::write(d.path().join("data/mcp/restart_pending"), "sha256:n\n").unwrap();
        assert_eq!(restart_pending(d.path()).as_deref(), Some("sha256:n"));
    }

    fn grant_agent() -> crate::config::Agent {
        let mut a = crate::config::test_agent("lead");
        a.timeout_secs = 600;
        a.mcp_max_calls = 7;
        a
    }

    #[test]
    fn a_worker_grant_is_recorded_first_and_lives_only_from_the_jobs_start() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let tools: BTreeMap<String, Vec<String>> = [("loki".to_string(), vec!["q".to_string()])].into();
        let m = worker_grant(d.path(), &cfg(), "K-1-lead-ab", &grant_agent(), &tools).unwrap();
        let id = m.grant.clone().unwrap();
        assert!(valid_grant_id(&id) && m.endpoint.is_none() && m.servers == ["loki"]);
        let rec = d.path().join(format!("data/mcp/worker/{id}.json"));
        assert_eq!(std::fs::metadata(&rec).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(!grant_path(d.path(), &m.key).exists(), "no live grant while the job is queued");
        let timeout = cfg().servers["loki"].timeout_secs;
        let g = load_worker_grant(d.path(), &id).unwrap();
        assert!(!format!("{g:?}").contains(&m.key), "Debug leaves out the key");
        assert_eq!((g.expires, g.max_calls, g.deadlines["loki"]), (None, 7, timeout + 30));
        bind_worker_grant(d.path(), &id, "op1").unwrap();
        bind_worker_grant(d.path(), &id, "op1").unwrap();
        assert!(bind_worker_grant(d.path(), &id, "op2").is_err(), "a grant serves one op");
        let started = 1_000_000;
        let g = activate_worker_grant(d.path(), &id, started).unwrap();
        assert_eq!(g.expires, Some(started + 600 + 300), "expiry runs from the start, not the creation");
        let file: dat_core::mcp::Grant = serde_json::from_slice(&std::fs::read(grant_path(d.path(), &m.key)).unwrap()).unwrap();
        assert_eq!((file.job.as_str(), file.max_calls, file.expires), ("K-1-lead-ab", 7, started + 900));
        // Again (a restart, a second call): the same expiry, and a lost grant file comes back.
        std::fs::remove_file(grant_path(d.path(), &m.key)).unwrap();
        assert_eq!(activate_worker_grant(d.path(), &id, started + 50).unwrap().expires, Some(started + 900));
        assert!(grant_path(d.path(), &m.key).exists());
        assert_eq!(revoke_worker_op(d.path(), "op1"), 1);
        assert!(!grant_path(d.path(), &m.key).exists() && !rec.exists());
        assert_eq!(revoke_worker_op(d.path(), "op1"), 0);
    }

    #[test]
    fn a_revoke_that_cannot_delete_the_grant_file_keeps_the_record() {
        use std::os::unix::fs::PermissionsExt;
        if rustix::process::geteuid().is_root() {
            eprintln!("skipped: root deletes from a 0500 directory");
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let tools: BTreeMap<String, Vec<String>> = [("loki".to_string(), vec!["q".to_string()])].into();
        let m = worker_grant(d.path(), &cfg(), "j1", &grant_agent(), &tools).unwrap();
        let id = m.grant.clone().unwrap();
        bind_worker_grant(d.path(), &id, "op1").unwrap();
        activate_worker_grant(d.path(), &id, crate::db::now() as u64).unwrap();
        // An in-flight write of the same op is not a record.
        let rec = d.path().join(format!("data/mcp/worker/{id}.json"));
        std::fs::copy(&rec, rec.with_extension("tmp")).unwrap();
        let grants = d.path().join("data/mcp/grants");
        std::fs::set_permissions(&grants, std::fs::Permissions::from_mode(0o500)).unwrap();
        assert_eq!(revoke_worker_op(d.path(), "op1"), 0);
        assert!(rec.exists() && rec.with_extension("tmp").exists(), "the record stays so a later revoke retries");
        std::fs::set_permissions(&grants, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(revoke_worker_op(d.path(), "op1"), 1);
        assert!(!grant_path(d.path(), &m.key).exists() && !rec.exists());
    }

    #[test]
    fn a_worker_grant_for_an_unknown_server_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let tools: BTreeMap<String, Vec<String>> = [("nope".to_string(), vec!["q".to_string()])].into();
        assert!(worker_grant(d.path(), &cfg(), "j1", &grant_agent(), &tools).is_err());
    }

    #[test]
    fn worker_grant_records_are_swept() {
        let d = tempfile::tempdir().unwrap();
        let tools: BTreeMap<String, Vec<String>> = [("loki".to_string(), vec!["q".to_string()])].into();
        let live = worker_grant(d.path(), &cfg(), "j1", &grant_agent(), &tools).unwrap().grant.unwrap();
        let ended = worker_grant(d.path(), &cfg(), "j2", &grant_agent(), &tools).unwrap().grant.unwrap();
        let queued = worker_grant(d.path(), &cfg(), "j3", &grant_agent(), &tools).unwrap().grant.unwrap();
        let now = crate::db::now() as u64;
        activate_worker_grant(d.path(), &live, now).unwrap();
        activate_worker_grant(d.path(), &ended, now - 2000).unwrap();
        sweep_expired_grants(d.path(), now).unwrap();
        assert!(load_worker_grant(d.path(), &live).is_ok() && load_worker_grant(d.path(), &queued).is_ok());
        assert!(load_worker_grant(d.path(), &ended).is_err());
        // Created over 7 days ago but started and unexpired: kept.
        let old = worker_grant(d.path(), &cfg(), "j4", &grant_agent(), &tools).unwrap().grant.unwrap();
        let mut g = load_worker_grant(d.path(), &old).unwrap();
        g.created = now - 8 * 86400;
        save_worker_grant(d.path(), &old, &g).unwrap();
        activate_worker_grant(d.path(), &old, now).unwrap();
        sweep_expired_grants(d.path(), now).unwrap();
        assert!(load_worker_grant(d.path(), &old).is_ok(), "an old record that is live stays");
        sweep_expired_grants(d.path(), now + 8 * 86400).unwrap();
        assert!(load_worker_grant(d.path(), &queued).is_err(), "a job that never started for 7 days");
        assert!(load_worker_grant(d.path(), "../x").is_err() && !valid_grant_id("g12"));
    }
}
