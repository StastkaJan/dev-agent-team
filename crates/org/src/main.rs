//! `dat-org`: the org service (`serve`) and the operator's commands (`admin`). No secret is ever read from argv:
//! the relay key comes from a file, and a token is only ever printed, once, on stdout.
use anyhow::{bail, Context as _};
use clap::{Args, Parser, Subcommand};
use dat_org::{admin, clock, Config, Db};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "dat-org",
    version,
    about = "The dat org service: org tokens, handles, relay admission and usage"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Serve the HTTP API.
    Serve {
        /// The address to listen on, e.g. 127.0.0.1:8080.
        #[arg(long)]
        listen: String,
        /// The SQLite database file (created when missing).
        #[arg(long)]
        db: PathBuf,
        /// The relay service key file (`dat-org admin relay-key`); without it the relay endpoints answer 404.
        #[arg(long)]
        relay_key_file: Option<PathBuf>,
        /// A reverse proxy's address (repeatable; none by default). Only from these is the client IP taken from
        /// the last X-Forwarded-For entry, for the per-IP request cap.
        #[arg(long = "trusted-proxy", value_name = "IP")]
        trusted_proxy: Vec<std::net::IpAddr>,
    },
    /// The operator's commands, on the database file directly.
    Admin(AdminArgs),
}

#[derive(Args)]
struct AdminArgs {
    /// The SQLite database file (every action but relay-key). It must exist (`serve` creates it) unless
    /// `--create` is given.
    #[arg(long)]
    db: Option<PathBuf>,
    /// Create the database file when it is missing (a first `create-org` before `serve` ever ran).
    #[arg(long)]
    create: bool,
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Create an org and print its first admin token once.
    CreateOrg {
        name: String,
        /// The first admin's handle.
        #[arg(long, default_value = "admin")]
        handle: String,
    },
    /// Revoke every admin token of an org (id or name) and print a new one once.
    ResetAdmins { org: String },
    /// Delete an org (id or name) and every row it owns.
    DeleteOrg {
        org: String,
        /// Confirm the deletion.
        #[arg(long)]
        yes: bool,
    },
    /// Print an org's relay quotas as JSON, after setting any `--set name=value`.
    Quotas {
        org: String,
        #[arg(long = "set", value_name = "NAME=VALUE", value_parser = parse_set)]
        set: Vec<(String, u64)>,
    },
    /// List the orgs: id, name, created, live tokens.
    ListOrgs,
    /// Write a new relay service key to a new file (0600).
    RelayKey { path: PathBuf },
}

fn parse_set(s: &str) -> Result<(String, u64), String> {
    let (name, value) = s
        .split_once('=')
        .ok_or_else(|| format!("{s:?} is not NAME=VALUE"))?;
    let value = value
        .parse()
        .map_err(|_| format!("{name}: {value:?} is not a whole number"))?;
    Ok((name.to_string(), value))
}

fn main() {
    if let Err(e) = run(Cli::parse()) {
        eprintln!("dat-org: {e:#}");
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> anyhow::Result<()> {
    match cli.cmd {
        Cmd::Serve {
            listen,
            db,
            relay_key_file,
            trusted_proxy,
        } => serve(&listen, db, relay_key_file, trusted_proxy),
        Cmd::Admin(a) => {
            let out = run_admin(a)?;
            print!("{out}");
            Ok(())
        }
    }
}

fn run_admin(a: AdminArgs) -> anyhow::Result<String> {
    if let Action::RelayKey { path } = &a.action {
        return admin::relay_key(path);
    }
    let Some(path) = a.db else {
        bail!("this action needs --db <path>");
    };
    if let Action::DeleteOrg { yes: false, org } = &a.action {
        bail!("deleting {org} deletes all its tokens, handles, audit and usage: add --yes");
    }
    let db = if a.create {
        Db::open(&path)?
    } else if !path.exists() {
        bail!(
            "no database at {}: check --db (`dat-org serve` creates it), or add --create to start a new one",
            path.display()
        );
    } else {
        Db::open_existing(&path)?
    };
    let now = clock::system_clock()();
    match a.action {
        Action::CreateOrg { name, handle } => admin::create_org(&db, &name, &handle, now),
        Action::ResetAdmins { org } => admin::reset_admins(&db, &org, now),
        Action::DeleteOrg { org, .. } => admin::delete_org(&db, &org),
        Action::Quotas { org, set } => admin::quotas(&db, &org, &set, now),
        Action::ListOrgs => admin::list_orgs(&db, now),
        Action::RelayKey { .. } => unreachable!("handled above"),
    }
}

fn serve(
    listen: &str,
    db: PathBuf,
    relay_key_file: Option<PathBuf>,
    trusted_proxies: Vec<std::net::IpAddr>,
) -> anyhow::Result<()> {
    let relay_key = relay_key_file
        .as_deref()
        .map(admin::read_relay_key)
        .transpose()?;
    let db = Db::open(&db)?;
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async move {
        let listener = tokio::net::TcpListener::bind(listen)
            .await
            .with_context(|| format!("listening on {listen}"))?;
        // The first line on stderr: tests and operators read the bound address from it.
        eprintln!("dat-org listening on {}", listener.local_addr()?);
        let limits = dat_org::Limits {
            trusted_proxies,
            ..dat_org::Limits::default()
        };
        let cfg = Config {
            db,
            relay_key,
            clock: clock::system_clock(),
        };
        tokio::select! {
            r = dat_org::serve_with(listener, cfg, limits) => r,
            _ = shutdown() => Ok(()),
        }
    })
}

/// SIGINT or SIGTERM.
async fn shutdown() {
    use tokio::signal::unix::{signal, SignalKind};
    let Ok(mut term) = signal(SignalKind::terminate()) else {
        let _ = tokio::signal::ctrl_c().await;
        return;
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}
