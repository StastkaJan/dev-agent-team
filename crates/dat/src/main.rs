mod packages;
mod config;
mod db;
mod flow;
mod gates;
mod git;
mod pool;
mod profile;
mod review;
mod tracker;
mod vcs;
mod runner;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use dat_core::stream::ErrorKind;
use serde_json::json;
use rusqlite::OptionalExtension;
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "dat", about = "dev-agent-team orchestrator")]
struct Cli {
    /// Bundle root (.env, config/, prompts/, schemas/, data/).
    #[arg(long, env = "DAT_ROOT", default_value = ".")]
    root: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Credential pool with quota state.
    Creds {
        /// Re-read each credential's 5h/7d usage with a tiny Haiku call.
        #[arg(long)]
        refresh: bool,
    },
    /// Run one agent job and print its structured output.
    Run {
        role: String,
        /// Input JSON (file path or inline JSON).
        #[arg(long)]
        input: String,
        #[arg(long)]
        worktree: Option<PathBuf>,
        #[arg(long)]
        team: Option<String>,
        /// Override the role's model, e.g. haiku for smoke tests.
        #[arg(long)]
        model: Option<String>,
    },
    /// Run the orchestrator loop: poll the tracker, drive issues.
    Serve {
        /// Max concurrent agent jobs across all issues.
        #[arg(long, default_value_t = 3)]
        max_jobs: usize,
        /// Use this model for every role (cheap end-to-end tests).
        #[arg(long)]
        model: Option<String>,
    },
    /// Issues and their states.
    Status,
    /// My tickets in the tracker (profile `backlog_jql`), with their team state.
    Tickets {
        #[arg(long)]
        json: bool,
    },
    /// One ticket with description and all comments, as JSON.
    Ticket { key: String },
    /// Hand a ticket to the dev team (same as the trigger comment).
    Start {
        key: String,
        #[arg(long, default_value = "team")]
        package: String,
        #[arg(long)]
        subagents: bool,
    },
    /// Installed workflow packages (JSON).
    Packages,
    /// Scaffold a single-agent workflow bundle without credentials or a database.
    PackageNew {
        id: String,
        #[arg(long)]
        model: String,
    },
    /// Validate all workflow bundles without credentials or a database (JSON).
    PackageCheck,
    /// Open PRs where I'm a reviewer, across the profile's repos (JSON).
    ReviewRequests,
    /// Hand someone else's PR to the team for review (§3.5).
    Review {
        repo: String, id: u64,
        #[arg(long, default_value = "team")]
        package: String,
        #[arg(long)]
        subagents: bool,
    },
    /// Open items waiting for you.
    Inbox,
    /// Answer an inbox item: `approve`, `retry`, `stop`, or free text.
    Answer { id: String, text: Vec<String> },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let root = std::fs::canonicalize(&cli.root)?;
    match &cli.cmd {
        Cmd::PackageNew { id, model } => {
            let package = packages::create(&root, id, model)?;
            println!("{}", serde_json::to_string(&package)?);
            return Ok(());
        }
        Cmd::PackageCheck => {
            println!("{}", serde_json::to_string(&packages::list(&root)?)?);
            return Ok(());
        }
        _ => {}
    }
    let conn = db::open(&root.join("data/state.db"))?;
    match cli.cmd {
        Cmd::PackageNew { .. } | Cmd::PackageCheck => unreachable!(),
        Cmd::Serve { max_jobs, model } => {
            let profile = profile::load(&root, &profile::active_name(&root))?;
            let mut agents = config::load_agents(&root)?;
            if let Some(ref m) = model {
                agents.values_mut().for_each(|a| a.model = m.clone());
            }
            // Reviews don't need the tracker (ticket lookup is optional); the issue track pauses.
            let tracker = match tracker::Tracker::connect(&root, &profile).await {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("tracker unavailable, issue track paused: {e:#}");
                    tracker::Tracker::Local { dir: root.join("data/no-tracker") }
                }
            };
            eprintln!("dat serve: profile {}, tracker {}, {max_jobs} jobs", profile.name, profile.tracker.kind);
            let app = flow::App {
                creds: config::load_credentials(&root)?,
                conn: std::sync::Mutex::new(conn),
                running: Default::default(),
                sem: tokio::sync::Semaphore::new(max_jobs),
                active: Default::default(),
                root,
                profile,
                agents,
                model_override: model,
                tracker,
            };
            std::sync::Arc::new(app).serve().await?;
        }
        Cmd::Tickets { json } => {
            let profile = profile::load(&root, &profile::active_name(&root))?;
            let tracker = tracker::Tracker::connect(&root, &profile).await?;
            let mut rows = vec![];
            for i in tracker.search(&profile.tracker.backlog_jql).await? {
                let team: Option<String> = conn
                    .query_row("SELECT state FROM issues WHERE key = ?1", [&i.key], |r| r.get(0))
                    .optional()?;
                rows.push(json!({"key": i.key, "summary": i.summary, "status": i.status, "url": i.url,
                    "labels": i.labels, "team_state": team, "priority": i.priority,
                    "priority_rank": i.priority_rank, "created": i.created, "updated": i.updated, "due": i.due,
                    "triggered": i.triggered(&profile.tracker.trigger_keyword)}));
            }
            if json {
                println!("{}", serde_json::to_string(&rows)?);
            } else {
                for r in rows {
                    println!("{:<12} {:<18} {:<14} {}", r["key"].as_str().unwrap_or(""), r["status"].as_str().unwrap_or(""),
                        r["team_state"].as_str().unwrap_or("-"), r["summary"].as_str().unwrap_or(""));
                }
            }
        }
        Cmd::Ticket { key } => {
            let profile = profile::load(&root, &profile::active_name(&root))?;
            let tracker = tracker::Tracker::connect(&root, &profile).await?;
            let issue = tracker.get(&key).await?;
            let team: Option<String> =
                conn.query_row("SELECT state FROM issues WHERE key = ?1", [&key], |r| r.get(0)).optional()?;
            let mut v = serde_json::to_value(&issue)?;
            v["team_state"] = json!(team);
            println!("{}", serde_json::to_string(&v)?);
        }
        Cmd::Packages => println!("{}", serde_json::to_string(&packages::list(&root)?)?),
        Cmd::Start { key, package, subagents } => {
            let selection = packages::select(&root, &package, packages::Capability::Ticket, subagents)?;
            let profile = profile::load(&root, &profile::active_name(&root))?;
            let tracker = tracker::Tracker::connect(&root, &profile).await?;
            let issue = tracker.get(&key).await?;
            flow::enqueue_with_package(&conn, &issue, "manual", Some(selection))?;
            println!("{key} handed to the team; `dat serve` picks it up within seconds");
        }
        Cmd::ReviewRequests => {
            let profile = profile::load(&root, &profile::active_name(&root))?;
            println!("{}", review::list_requests(&root, &profile, &conn).await);
        }
        Cmd::Review { repo, id, package, subagents } => {
            let selection = packages::select(&root, &package, packages::Capability::Review, subagents)?;
            let profile = profile::load(&root, &profile::active_name(&root))?;
            let r = profile.repos.get(&repo).with_context(|| format!("repo {repo} not in profile"))?;
            let info = vcs::Vcs::for_repo(&root, r)?.pr_info(r, &repo, id).await?;
            let key = review::enqueue_review_with_package(&conn, &repo, &info, "manual", Some(selection))?;
            println!("{key} handed to the team for review; `dat serve` picks it up within seconds");
        }
        Cmd::Status => {
            let mut s = conn.prepare("SELECT key, state, repo, updated_at FROM issues ORDER BY created_at")?;
            let rows = s.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, i64>(3)?))
            })?;
            for r in rows {
                let (key, state, repo, at) = r?;
                println!("{key:<12} {state:<14} {:<22} {}s ago", repo.unwrap_or_default(), db::now() - at);
            }
        }
        Cmd::Inbox => {
            let mut s = conn.prepare("SELECT id, title, body_json FROM inbox WHERE state = 'open' ORDER BY created_at")?;
            let rows = s.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?;
            for r in rows {
                let (id, title, body) = r?;
                let body: serde_json::Value = serde_json::from_str(&body)?;
                println!("[{id}] {title}\n{}\n", serde_json::to_string_pretty(&body)?);
            }
        }
        Cmd::Answer { id, text } => {
            let n = conn.execute(
                "UPDATE inbox SET state='answered', answered_at=?2, answer_json=?3 WHERE id=?1 AND state='open'",
                rusqlite::params![id, db::now(), text.join(" ")],
            )?;
            if n == 0 {
                bail!("no open inbox item {id}");
            }
            db::event(&conn, None, None, "inbox_answered", &json!({"id": id}))?;
        }
        Cmd::Creds { refresh } => {
            for c in config::load_credentials(&root)? {
                if refresh {
                    let mut s = db::cred_state(&conn, &c.id)?;
                    runner::probe(&root, &c.id, &c.token(&root)?, |sig| pool::apply(&mut s, sig, db::now())).await?;
                    db::save_cred_state(&conn, &s)?;
                }
                let s = db::cred_state(&conn, &c.id)?;
                let now = db::now();
                let win = |u, r: Option<i64>| match pool::window_now(u, r, now) {
                    Some(v) => format!("{:>3.0}% (resets in {})", v * 100.0, r.map_or("?".into(), |r| pool::span(r - now))),
                    None => "?".into(),
                };
                println!(
                    "{:<8} {:<10} 5h {:<24} 7d {:<24} read: {} {}",
                    c.id,
                    s.state,
                    win(s.five_hour, s.five_hour_reset),
                    win(s.seven_day, s.seven_day_reset),
                    s.observed_at.map_or("never".into(), |t| match pool::span(now - t).as_str() {
                        "now" => "just now".to_string(),
                        ago => format!("{ago} ago"),
                    }),
                    if c.reserve_for_human { "(reserved for human)" } else { "" }
                );
            }
        }
        Cmd::Run { role, input, worktree, team, model } => {
            let agents = config::load_agents(&root)?;
            let agent = agents.get(&role).with_context(|| format!("unknown role {role}"))?;
            let input: serde_json::Value = match std::fs::read_to_string(&input) {
                Ok(s) => serde_json::from_str(&s)?,
                Err(_) => serde_json::from_str(&input).context("--input is neither file nor JSON")?,
            };
            let worktree = worktree.map(std::fs::canonicalize).transpose()?;
            let creds = config::load_credentials(&root)?;
            let job_id = format!("{role}-{}", db::now());
            let job_dir = runner::job_dir(&root, &job_id, &input)?;
            let team = team.as_deref();
            runner::ensure_network(&root)?;

            // Auto-switch: a quota failure retries on the next usable credential.
            let mut sticky: Option<String> = None;
            for _ in 0..creds.len() {
                let states: HashMap<_, _> = creds
                    .iter()
                    .map(|c| Ok((c.id.clone(), db::cred_state(&conn, &c.id)?)))
                    .collect::<Result<_>>()?;
                let Some(cred_id) =
                    pool::select(&creds, &states, &HashMap::new(), sticky.as_deref(), db::now())
                else {
                    bail!("no credential available (quota); see `dat creds`");
                };
                let cred = creds.iter().find(|c| c.id == cred_id).unwrap();
                let mut state = states[&cred_id].clone();
                state.last_used_at = Some(db::now());
                db::event(&conn, team, Some(&job_id), "job_started", &json!({"role": role, "credential": cred_id}))?;

                let job = runner::Job {
                    id: &job_id,
                    agent,
                    worktree: worktree.as_deref(),
                    job_dir: &job_dir,
                    token: &cred.token(&root)?,
                    model_override: model.as_deref(),
                    proxy_key: &runner::random_key()?,
                };
                let out = runner::run(&job, |sig| pool::apply(&mut state, sig, db::now())).await?;
                db::save_cred_state(&conn, &state)?;
                db::event(
                    &conn,
                    team,
                    Some(&job_id),
                    "job_finished",
                    &json!({"error": out.error.as_ref().map(|e| format!("{e:?}")), "timed_out": out.timed_out,
                            "cost_usd": out.cost_usd, "tokens": out.tokens, "models": out.models, "output": out.output}),
                )?;
                match (&out.error, &out.output) {
                    (Some(ErrorKind::Quota) | Some(ErrorKind::Auth), _) => {
                        eprintln!("{cred_id}: {:?}, switching credential", out.error.unwrap());
                        sticky = None;
                        continue;
                    }
                    (_, Some(output)) if !out.is_error => {
                        println!("{}", serde_json::to_string_pretty(output)?);
                        eprintln!("credential {cred_id}, cost ${:.4}", out.cost_usd);
                        return Ok(());
                    }
                    _ => bail!(
                        "job failed (timed_out={}): {}",
                        out.timed_out,
                        out.text.unwrap_or_default()
                    ),
                }
            }
            bail!("all credentials failed");
        }
    }
    Ok(())
}
