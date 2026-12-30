use super::*;

/// A repo whose reviews skip its checks until someone decides about `setup_host` (ADR 0042).
pub(super) fn review_checks_row(name: &str, repo: &profile::Repo) -> Option<Value> {
    let c = &repo.commands;
    (c.setup_host.is_some() && c.setup_host_in_reviews.is_none() && crate::gates::check_commands(repo).next().is_some())
        .then(|| json!({"name": format!("Review checks ({name})"), "ok": true, "warn": true, "detail":
            "PR reviews don't run this repository's checks: its setup_host would run the PR's install scripts on this machine. \
                Set `commands.setup_host_in_reviews` to true to allow that, or to false to keep it off"}))
}

/// The `agent_shell` rows of `dat doctor` for one repo: a warning listing what agents can read
/// and a failure per `from` file that is missing or open to others.
pub(super) fn agent_shell_rows(name: &str, stack: &profile::Stack) -> Vec<Value> {
    if !stack.agent_shell { return Vec::new(); }
    let label = format!("Agent shell ({name})");
    let mut rows = vec![json!({"name": label, "ok": true, "warn": true, "detail": format!(
        "agents can read: {}; put only dev values and scoped tokens there (or use `{{path, from}}`)",
        if stack.files.is_empty() { "no `files:`".to_string() } else { stack.patterns().join(", ") })})];
    for (path, from) in stack.mapped() {
        if let Err(e) = profile::check_from_file(&from) {
            rows.push(json!({"name": format!("Box file {path} ({name})"), "ok": false, "detail": format!(
                "{e:#}; fix: chmod 600 {}", from.display())}));
        }
    }
    rows
}

/// Can this repo's box ever be admitted under the worker's box memory budget?
pub(super) fn box_memory_check(stack: &profile::Stack, budget: u64, profile: &str) -> Result<(bool, String)> {
    let memory = profile::parse_bytes(&stack.memory)?;
    let (need, have) = (crate::stack::gib(memory), crate::stack::gib(budget));
    Ok(if memory <= budget { (true, format!("{need} of a {have} budget")) } else {
        (false, format!("stack.memory {need} exceeds the box memory budget {have}; {}",
            crate::stack::BUDGET_FIX.replace("<profile>", profile)))
    })
}

/// The Workers section of `dat doctor` (spec §9): per worker, whether it is reachable, its
/// version, its health and which repositories can run there; each at most
/// `worker::cli::STATUS_TIMEOUT`, all at once.
pub async fn doctor_workers(root: &Path) -> Result<Vec<Value>> {
    let p = profile::load(root, &profile::active_name(root))?;
    if p.workers.is_empty() {
        return Ok(vec![]);
    }
    let all = crate::worker::status::status_all(root, &p, &[], crate::worker::cli::STATUS_TIMEOUT).await;
    Ok(all.iter().flat_map(crate::worker::status::doctor_rows).collect())
}

/// `tmux -V` output, or None when tmux is missing.
fn tmux_version() -> Option<String> {
    let o = std::process::Command::new("tmux").arg("-V").env_remove("TMUX").env_remove("TMUX_PANE")
        .stdin(Stdio::null()).output().ok().filter(|o| o.status.success())?;
    Some(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// The doctor row for host terminals, from `tmux -V` output (None = not installed).
pub(super) fn tmux_row(version: Option<&str>) -> Value {
    let Some(text) = version else {
        return json!({"name": "tmux", "ok": true, "warn": true,
            "detail": "install tmux for host terminals (desktop and phone) and attachable worker jobs"});
    };
    let shown = text.trim().trim_start_matches("tmux").trim();
    match dat_remote::server::term::tmux_version(text) {
        None => json!({"name": "tmux", "ok": true, "warn": true, "detail": "could not read the tmux version"}),
        Some(v) if v >= (2, 9) => json!({"name": "tmux", "ok": true, "detail": format!("tmux {shown}")}),
        Some(_) => json!({"name": "tmux", "ok": false,
            "detail": format!("tmux {shown} is too old for host terminals: upgrade to 2.9 or newer")}),
    }
}

/// Which MCP rows `doctor` shows for the active profile's mcp.yaml: none without servers
/// (config/agents.yaml is global, so a role with `mcp:` alone says nothing about this
/// profile), only the failing config row when it doesn't parse, all of them otherwise.
pub(super) fn mcp_doctor_scope(cfg: Result<dat_core::mcp::GatewayConfig>) -> Option<Result<dat_core::mcp::GatewayConfig, String>> {
    match cfg {
        Err(e) => Some(Err(format!("{e:#}"))),
        Ok(c) if c.servers.is_empty() => None,
        Ok(c) => Some(Ok(c)),
    }
}

/// Local setup check for a fresh machine: what is missing and the command that fixes it.
/// Network logins (acli, bkt, gh, glab) are only checked for presence; `dat connections` calls them.
pub fn doctor(root: &Path) -> Result<Vec<Value>> {
    let ok = |name: &str, detail: String| json!({"name": name, "ok": true, "detail": detail});
    let fail = |name: &str, detail: String| json!({"name": name, "ok": false, "detail": detail});
    // Passes (ok) but is shown as a warning.
    let warn = |name: &str, detail: String| json!({"name": name, "ok": true, "warn": true, "detail": detail});
    let runs = |cmd: &str, args: &[&str]| {
        std::process::Command::new(cmd).args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
            .status().is_ok_and(|s| s.success())
    };
    let mut out = Vec::new();
    out.push(if runs("git", &["--version"]) { ok("Git", "installed".into()) } else { fail("Git", "install git".into()) });
    out.push(tmux_row(tmux_version().as_deref()));
    let docker = runs("docker", &["info"]);
    out.push(if docker { ok("Docker", "running".into()) }
        else { fail("Docker", "install Docker and make sure your user can run `docker info`".into()) });
    if docker {
        // Every profile: agent jobs need isolated gateways (ensure_network), not only box repos.
        let version = std::process::Command::new("docker").args(["version", "--format", "{{.Server.Version}}"]).output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
        out.push(if crate::runner::docker_supported(&version) { ok("Docker version", version) }
            else { fail("Docker version", format!("Docker {} or newer is needed for isolated gateways (this daemon reports {version:?}); upgrade Docker", crate::runner::MIN_DOCKER)) });
        out.push(match crate::runner::agents_network_problem() {
            None => ok("Agent network", "isolated gateway (or created on the first job)".into()),
            Some(problem) => fail("Agent network", problem),
        });
    }
    let name = profile::active_name(root);
    let p = profile::load(root, &name)?;
    let box_repos: Vec<(&String, &profile::Repo)> = p.repos.iter().filter(|(_, r)| r.stack.is_some()).collect();
    let at = |p: &str| root.join(p).display().to_string();
    // A deb/rpm install has no Rust sources: the proxy image wraps the shipped dat-proxy.
    let proxy = if root.join("Cargo.toml").is_file() {
        format!("docker build -f {} -t dat/proxy {}", at("images/proxy/Dockerfile"), root.display())
    } else {
        format!("docker build -f {} -t dat/proxy {}", at("images/proxy/prebuilt.Dockerfile"), at("images/proxy"))
    };
    let mut images: BTreeSet<(String, String)> = [
        ("dat/agent-base".to_string(), format!("docker build -t dat/agent-base {}", at("images/agent-base"))),
        ("dat/proxy".into(), proxy),
    ].into();
    let mcp = mcp_doctor_scope(crate::mcp::load(root, &name));
    if matches!(mcp, Some(Ok(_))) {
        let mcp_image = if root.join("Cargo.toml").is_file() {
            format!("docker build -f {} -t dat/mcp {}", at("images/mcp/Dockerfile"), root.display())
        } else {
            format!("docker build -f {} -t dat/mcp {}", at("images/mcp/prebuilt.Dockerfile"), at("images/mcp"))
        };
        images.insert(("dat/mcp".into(), mcp_image));
    }
    for repo in p.repos.values().filter(|r| r.image != "dat/agent-base") {
        images.insert((repo.image.clone(), "build or pull it (repo `image:` in the profile)".into()));
    }
    if !box_repos.is_empty() {
        images.insert((crate::stack::BOX_IMAGE.into(), format!("docker build -t {} {}", crate::stack::BOX_IMAGE, at("images/box"))));
    }
    if crate::stack::needs_egress_image(box_repos.iter().map(|(_, r)| *r)) {
        images.insert((crate::stack::EGRESS_IMAGE.into(), format!("docker build -t {} {}", crate::stack::EGRESS_IMAGE, at("images/egress"))));
    }
    for (image, fix) in images {
        let label = format!("Image {image}");
        out.push(if !docker { fail(&label, "needs Docker".into()) }
            else if runs("docker", &["image", "inspect", &image]) { ok(&label, "present".into()) }
            else { fail(&label, fix) });
    }
    if !box_repos.is_empty() {
        let runtimes = std::process::Command::new("docker").args(["info", "--format", "{{json .Runtimes}}"]).output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
        out.push(if runtimes.contains("sysbox-runc") { ok("Sysbox", "runtime registered".into()) }
            else { fail("Sysbox", crate::stack::SYSBOX_FIX.into()) });
        let worktrees = root.join("data/worktrees");
        out.push(match std::fs::create_dir_all(&worktrees).map_err(anyhow::Error::from).and_then(|_| crate::stack::mount_ok(&worktrees)) {
            Ok(true) => ok("Worktrees mount", "nosuid,nodev".into()),
            Ok(false) => fail("Worktrees mount", crate::stack::MOUNT_FIX.replace("<dir>", &worktrees.display().to_string())),
            Err(e) => fail("Worktrees mount", format!("{}: {e:#}", worktrees.display())),
        });
        if docker {
            let taken = existing_box_subnets();
            for (name, r) in &box_repos {
                let prepare = r.stack.as_ref().and_then(|s| s.prepare.as_deref()).unwrap_or_default();
                for (a, b) in subnet_collisions(&prepare_subnets(prepare), &taken) {
                    out.push(warn(&format!("Box subnet ({name})"), format!(
                        "`prepare` creates {a}, which overlaps {b}; pick a different --subnet or the box's inner network can't route to it")));
                }
            }
        }
        let budget = crate::stack::limits(&p.boxes)?.budget;
        for (name, r) in &box_repos {
            let (fits, detail) = box_memory_check(r.stack.as_ref().unwrap(), budget, &p.name)?;
            out.push(if fits { ok(&format!("Box memory ({name})"), detail) } else { fail(&format!("Box memory ({name})"), detail) });
            out.extend(agent_shell_rows(name, r.stack.as_ref().unwrap()));
            for e in &r.stack.as_ref().unwrap().preload_images {
                let label = format!("Box image {} ({name})", e.image());
                out.push(if !docker { fail(&label, "needs Docker".into()) }
                    else if runs("docker", &["image", "inspect", e.image()]) { ok(&label, "present".into()) }
                    else { fail(&label, format!("build it on this worker: `dat stack images {name}`")) });
            }
        }
    }
    // A worker's identity comes from the host that sends it the run (spec §11a).
    // Shown only where it is missing: run commits fail without it.
    if !dat_core::git::worker_mode() {
        for (name, r) in &p.repos {
            let Some(source) = r.source_path().filter(|s| s.join("HEAD").is_file() || s.join(".git").exists()) else { continue };
            if let Err(e) = crate::git::commit_identity(&source) {
                out.push(fail(&format!("Commit identity ({name})"), format!("{e:#}")));
            }
        }
    }
    for (name, _) in p.repos.iter().filter(|(_, r)| r.stack.is_none() && r.commands.setup_host.is_some()
        && r.commands.setup_host_why.as_deref().is_none_or(|w| w.trim().is_empty())) {
        out.push(warn(&format!("setup_host ({name})"),
            "setup_host runs on the host with your Git token, in the agent-edited worktree; prefer setup (runs in a container)".into()));
    }
    out.extend(p.repos.iter().filter_map(|(name, r)| review_checks_row(name, r)));
    match mcp {
        None => {}
        Some(Err(e)) => out.push(fail("MCP config", e)),
        Some(Ok(mcp_cfg)) => {
            let agents = config::load_agents(root).unwrap_or_default();
            let problems = crate::mcp::validate(&mcp_cfg, &config::secrets(root)?);
            let roles = agents.values().filter_map(|a| crate::mcp::resolve_tools(&mcp_cfg, a).err().map(|e| e.to_string()));
            let all: Vec<String> = problems.into_iter().chain(roles).collect();
            out.push(if all.is_empty() { ok("MCP config", "ok".into()) } else { fail("MCP config", all.join("; ")) });
            for (s, sc) in &mcp_cfg.servers {
                if matches!(sc.auth, dat_core::mcp::Auth::Oauth(_)) {
                    let label = format!("MCP {s}");
                    out.push(if root.join(format!("data/mcp/oauth/{s}.json")).exists() { ok(&label, "logged in".into()) }
                        else { fail(&label, format!("run `dat mcp login {s}`")) });
                }
            }
        }
    }
    let creds = config::load_credentials(root)?;
    let usable = creds.iter().filter(|c| c.token(root).is_ok()).count();
    // Subscriptions and connections have their own tabs: here only when something is wrong.
    if usable == 0 {
        out.push(fail("Claude subscriptions", "add one in the Subscriptions tab, or scripts/credentials-add.sh <name>".into()));
    }
    for c in crate::connections::list(&p) {
        if let Some(Err(e)) = c.auth(root) {
            out.push(fail(&c.name, format!("{e:#}")));
        }
    }
    let missing: Vec<&String> = p.repos.iter()
        .filter(|(_, r)| r.vcs == "local" && !r.source_path().is_some_and(|s| s.exists()))
        .map(|(n, _)| n).collect();
    if !missing.is_empty() {
        out.push(fail("Local repositories", format!("checkout missing for {}", missing.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "))));
    }
    Ok(out)
}
