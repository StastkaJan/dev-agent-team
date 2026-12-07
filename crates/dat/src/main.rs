mod agent_term;
mod app_packages;
mod chat;
mod settings;
mod hosted_vcs;
mod packages;
mod config;
mod db;
mod effects;
mod executor;
mod flow;
mod host;
mod gates;
mod git;
mod mcp;
mod org;
mod peers;
mod pool;
mod profile;
mod remote_cli;
mod review;
mod review_snapshot;
mod tracker;
mod update;
mod vcs;
mod net;
mod connections;
mod workflow;
mod uat;
mod tiers;
mod trace;
mod guardrails;
mod facts;
mod knowledge;
mod baseline;
mod redact;
mod boxshell;
mod runner;
mod stack;
mod tailscale;
mod worker;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use dat_core::stream::ErrorKind;
use serde_json::json;
use rusqlite::OptionalExtension;
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "dat", version, about = "dev-agent-team orchestrator")]
struct Cli {
    /// Bundle root (.env, config/, prompts/, schemas/, data/). Default: ~/.local/share/dev-agent-team
    /// for a deb/rpm install, else the current directory if it is one, else the checkout
    /// this binary was built in.
    #[arg(long, env = "DAT_ROOT", global = true)]
    root: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Stack boxes (repos with `stack:`): run gates by hand, list, remove, image hints.
    Stack {
        #[command(subcommand)]
        action: StackCmd,
    },
    /// Phone access: serve paired Android phones, pair one, list or revoke them.
    Remote {
        #[command(subcommand)]
        action: RemoteCmd,
    },
    /// The org service: link this install and manage tokens (relay spec §7.5).
    Org {
        #[command(subcommand)]
        action: OrgCmd,
    },
    /// LAN workers: this laptop's list, checks, setup and status; the daemon and its pipe on a worker.
    Worker {
        #[command(subcommand)]
        action: WorkerCmd,
    },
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
    /// Interactive `claude`/`codex` in the agent container, for a host terminal (`dat remote serve`).
    #[command(hide = true)]
    AgentTerm {
        /// Print the credentials to pick from (JSON) and exit.
        #[arg(long, conflicts_with_all = ["cwd", "credential", "command", "check"])]
        list: bool,
        /// Only check that the agent would start (folder, credential), then exit.
        #[arg(long)]
        check: bool,
        #[arg(long, required_unless_present = "list")]
        cwd: Option<PathBuf>,
        /// Run on this credential instead of the automatic pick.
        #[arg(long)]
        credential: Option<String>,
        /// The command line, starting with `claude` or `codex`; it runs in the container.
        #[arg(last = true, required_unless_present = "list")]
        command: Vec<String>,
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
    /// Where runs can go: this machine and the workers, and which one is the default.
    Hosts {
        /// Print JSON: `{"default": {host, reason}, "hosts": [{name, drain, reviews}]}`.
        #[arg(long)]
        json: bool,
        /// The default for this repo (its `run_on`, else the profile's).
        #[arg(long)]
        repo: Option<String>,
        /// Accepted for older apps; reviews go anywhere now.
        #[arg(long)]
        review: bool,
    },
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
        /// Extra guidance passed to every agent of this run.
        #[arg(long)]
        instructions: Option<String>,
        /// Run on this machine (`local`) or a LAN worker (`workers:` in config/local/<profile>/profile.yaml).
        /// Without it, the repo's or profile's `run_on` applies.
        #[arg(long)]
        on: Option<String>,
        /// Bring another repo's stack up in this run's box (`<repo>` or `<repo>@<branch>`, `:rw` to make it writable at plan approval); repeatable. Overrides the refiner's choice.
        #[arg(long = "peer")]
        peer: Vec<String>,
        /// No peers, whatever the refiner says.
        #[arg(long, conflicts_with = "peer")]
        no_peers: bool,
        /// `quick`, `standard` or `full` instead of the package's path (ADR 0022); the run may still
        /// be promoted to a heavier route.
        #[arg(long)]
        route: Option<workflow::Route>,
    },
    /// Hand a chat thread to the dev team as a ticket-less run; the conversation comes on stdin.
    StartChat {
        /// One-line title of the work.
        #[arg(long)]
        summary: String,
        #[arg(long, default_value = "team")]
        package: String,
        #[arg(long)]
        subagents: bool,
        #[arg(long)]
        instructions: Option<String>,
        /// Run on this machine (`local`) or a LAN worker (`workers:` in config/local/<profile>/profile.yaml).
        /// Without it, the repo's or profile's `run_on` applies.
        #[arg(long)]
        on: Option<String>,
    },
    /// Stop a ticket or PR review run (the runner cancels its current step).
    Stop { key: String },
    /// Move a run to another machine before it has a worktree.
    Move {
        key: String,
        /// `local` or a LAN worker (`workers:` in config/local/<profile>/profile.yaml).
        #[arg(long)]
        on: String,
    },
    /// Internal Git credential-helper protocol (tokens go directly to Git).
    #[command(hide = true)]
    GitCredential { #[arg(long)] provider: String, #[arg(long)] host: String, #[arg(long)] repo: Option<String>, action: String },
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
    /// Enabled app features for the active profile (JSON).
    AppPackages,
    /// Check this machine's setup (Docker, images, logins) and print how to fix gaps.
    Doctor,
    /// The tracker and VC connections the active profile uses: auth, whoami, status (ADR 0006).
    Connections {
        /// Print JSON: `[{name, kind, auth, via, status, identity, scopes, detail, checked_at}]`.
        #[arg(long)]
        json: bool,
        /// Test again instead of using a test from the last 10 minutes.
        #[arg(long)]
        fresh: bool,
    },
    /// Read settings, or apply a settings/secret/install operation from JSON on stdin.
    Settings {
        #[arg(long)]
        action: Option<String>,
    },
    /// Open PRs where I'm a reviewer, across the profile's repos (JSON).
    ReviewRequests,
    /// Preview a PR diff without starting a team review (JSON).
    ReviewPreview { repo: String, id: u64 },
    /// Submit a personal PR review from JSON on stdin, without running agents.
    ReviewSubmit { repo: String, id: u64 },
    /// Hand someone else's PR to the team for review (§3.5).
    Review {
        repo: String, id: u64,
        #[arg(long, default_value = "team")]
        package: String,
        #[arg(long)]
        subagents: bool,
        /// Add the package's Codex model as a second reviewer (light review; skipped without a Codex credential).
        #[arg(long)]
        codex: bool,
        /// Review with Codex only.
        #[arg(long, requires = "codex")]
        no_claude: bool,
        /// Extra guidance passed to every agent of this run.
        #[arg(long)]
        instructions: Option<String>,
        /// Run on this machine (`local`) or a LAN worker (`workers:` in config/local/<profile>/profile.yaml).
        /// Without it, the repo's or profile's `run_on` applies.
        #[arg(long)]
        on: Option<String>,
    },
    /// Stream a chat reply as JSON lines; request JSON on stdin ({provider, model, system, thinking, messages}).
    Chat {
        /// List chat providers and their models instead (JSON).
        #[arg(long)]
        providers: bool,
        /// List the skills chat offers instead (JSON).
        #[arg(long)]
        skills: bool,
    },
    /// MCP gateway: upstream login and status.
    Mcp {
        #[command(subcommand)]
        cmd: McpCmd,
    },
    /// Knowledge catalogue (profile `knowledge:`): sync it, check it, serve it to the gateway.
    Knowledge {
        #[command(subcommand)]
        cmd: KnowledgeCmd,
    },
    /// Open items waiting for you.
    Inbox,
    /// Answer an inbox item: `approve`, `retry`, `stop`, or free text.
    Answer { id: String, text: Vec<String> },
    /// A rule's shrink-only baseline (ADR 0036), for a repo's check command; no dat root needed.
    Baseline {
        #[command(subcommand)]
        action: BaselineCmd,
    },
}

/// Occurrences come from stdin or `--cmd`, one per line as grep's `path:line:text` or `path:text`.
#[derive(Subcommand)]
enum BaselineCmd {
    /// Fail on an occurrence the baseline doesn't list, or a baseline that grew against `--base`.
    Check {
        rule: String,
        /// Default: checks/baseline/<rule>.txt.
        #[arg(long)]
        file: Option<String>,
        /// Shell command printing the occurrences, instead of stdin.
        #[arg(long)]
        cmd: Option<String>,
        /// The ref the baseline may not grow against; skipped when git or the ref isn't there.
        #[arg(long, default_value = "origin/HEAD")]
        base: String,
    },
    /// Rewrite the baseline after a cleanup (removals only); a missing file starts with every occurrence.
    Update {
        rule: String,
        #[arg(long)]
        file: Option<String>,
        #[arg(long)]
        cmd: Option<String>,
    },
}

#[derive(Subcommand)]
enum StackCmd {
    /// Run `setup`, `test` or `green` for a worktree in its box.
    Gate {
        repo: String,
        gate: String,
        #[arg(long)]
        worktree: PathBuf,
        /// Box key; default: the worktree folder name.
        #[arg(long)]
        key: Option<String>,
        /// Base commit for image resolution; default: merge-base with the repo's base branch.
        #[arg(long)]
        base: Option<String>,
        /// A peer repo's worktree to bring up in the box too: `<repo>=<worktree>` (repeatable).
        #[arg(long)]
        peer: Vec<String>,
    },
    /// Boxes on this machine.
    Ls,
    /// Remove a box and sweep its worktree.
    Down { key: String },
    /// Build commands for the repo's preload images.
    Images { repo: String },
}

#[derive(Subcommand)]
enum WorkerCmd {
    /// Serve ops on data/worker/daemon.sock; started on demand by `rpc` (on the worker).
    Daemon,
    /// Pipe stdio to the daemon socket, starting the daemon if needed (on the worker).
    Rpc,
    /// git ext:: transport helper: pipes git's protocol into a dat tunnel socket. `relay` is
    /// its old name: ext:: URLs built by a running daemon name it. Remove it after the release
    /// that ships worker relay R1/R2 (spec §10.4).
    #[command(name = "git-pipe", alias = "relay", hide = true)]
    GitPipe {
        #[arg(long)]
        socket: PathBuf,
        #[arg(long)]
        id: String,
    },
    /// Build one of dat's images from a context tar on stdin, labelled `dat.setup=<digest>`
    /// (on the worker, through its owner's shell: `dat worker setup` runs it).
    #[command(hide = true)]
    SetupImage { image: String, digest: String },
    /// The Docker version and the `dat.setup` label of each of dat's images, as JSON (on the
    /// worker, through its owner's shell: `dat worker setup` asks before it builds).
    #[command(hide = true)]
    SetupLabels,
    /// This build's release, worker protocol, arch and trusted keys, as JSON (CI and tests).
    #[command(hide = true)]
    ReleaseInfo,
    /// Verify a release manifest as the updater does (CI's verify job, with the built dat);
    /// `--tarball` also checks that tarball's name, size and SHA-256 and unpacks it as the
    /// updater would, into a temporary directory.
    #[command(hide = true)]
    ReleaseVerify {
        manifest: PathBuf,
        signature: PathBuf,
        version: String,
        #[arg(long)]
        tarball: Option<PathBuf>,
    },
    /// Validate `<root>/release/policy.json` as the updater reads it; print what it says of a release (CI).
    #[command(hide = true)]
    ReleasePolicy { root: PathBuf, version: String },
    /// The self-update harness's op (scripts/worker-selfupdate-e2e.sh, on the laptop): start `e2e_sleep` under
    /// `id` on a paired worker and follow it. Refused unless this dat was built with DAT_E2E_HOOKS=1.
    #[command(name = "e2e-op", hide = true)]
    E2eOp { name: String, id: String, secs: u64 },
    /// This laptop's workers (config/local/<profile>/profile.yaml). `--json` includes each
    /// `command:` argv as saved (your own config; the app's form edits it).
    List {
        #[arg(long)]
        json: bool,
    },
    /// Add a worker: over ssh (`--ssh`, `--worker-root`), or paired through its connector
    /// (`--pair <code>` from `dat worker pair` there; `-` reads the code from stdin). A paired
    /// worker's new endpoints: `--update-endpoints <code>` from `dat worker pair --endpoints`.
    #[command(group(clap::ArgGroup::new("how").required(true).args(["ssh", "pair", "update_endpoints"])))]
    Add {
        name: String,
        /// user@host[:port]
        #[arg(long, requires = "worker_root")]
        ssh: Option<String>,
        /// dat's folder on the worker: absolute or ~/… (with --ssh)
        #[arg(long, conflicts_with_all = ["pair", "update_endpoints"])]
        worker_root: Option<String>,
        /// The worker's pairing code, or `-` to read it from stdin.
        #[arg(long)]
        pair: Option<String>,
        /// An endpoints code for this paired worker: same key, new relay room or address.
        #[arg(long, conflicts_with = "jobs")]
        update_endpoints: Option<String>,
        /// Agent jobs at once on that worker.
        #[arg(long, default_value_t = 3)]
        jobs: usize,
        /// With --pair: JSON lines, {"fingerprint", "worker"} first, then {"done", "ok", "error"?}.
        #[arg(long, conflicts_with_all = ["ssh", "update_endpoints"])]
        json: bool,
        /// With --pair: replace a paired entry's key (the worker was re-keyed).
        #[arg(long, conflicts_with_all = ["ssh", "update_endpoints"])]
        replace_key: bool,
    },
    /// Remove a worker (refused while unfinished runs use it, or finished reviews still have
    /// a checkout there to remove).
    Rm {
        name: String,
        /// Forget the worker's pending cleanups (a worker gone for good): their checkouts stay
        /// on it.
        #[arg(long)]
        drop_cleanup: bool,
    },
    /// Reach a worker, shake hands and run its doctor.
    Check {
        name: String,
        /// JSON, with failures in the output (exit code 0).
        #[arg(long)]
        json: bool,
    },
    /// Prepare a worker over ssh: dat, images, daemon. Idempotent; never runs sudo. With
    /// --local, on the worker itself: install the release this binary was unpacked from.
    Setup {
        /// The worker to set up over ssh (on the laptop). Not with --local.
        #[arg(required_unless_present = "local", conflicts_with = "local")]
        name: Option<String>,
        /// On the worker itself: install this unpacked release (or checkout) for --root, build its images, write and start both units.
        #[arg(long)]
        local: bool,
        /// With --local: allow installing an older release than the installed one.
        #[arg(long, requires = "local")]
        allow_downgrade: bool,
        /// With --local: answer yes to replacing differing units and to a downgrade warning.
        #[arg(long, requires = "local")]
        yes: bool,
        /// JSON lines: steps, build output, then {"done": true, "ok": …}.
        #[arg(long)]
        json: bool,
        /// Restart the worker's daemon, even with ops running there and dat already current.
        #[arg(long, conflicts_with = "local")]
        restart: bool,
        /// Also install a systemd user unit for the daemon (always so with --local).
        #[arg(long)]
        systemd: bool,
        /// `build` builds dat's images that are missing or out of date on the worker; `check`
        /// only reports them.
        #[arg(long, value_enum, default_value_t = worker::setup::ImageMode::Build)]
        images: worker::setup::ImageMode,
    },
    /// No new runs on a worker; its runs finish (`--undo` takes runs again).
    Drain {
        name: String,
        #[arg(long)]
        undo: bool,
    },
    /// The worker's connector: relay room, direct listeners, pairing (on the worker).
    Connector {
        /// Install and start dat-worker-connector.service (and dat-worker.service if missing).
        #[arg(long)]
        systemd: bool,
        #[command(subcommand)]
        action: Option<ConnectorCmd>,
    },
    /// Print a pairing code for a laptop and confirm its attempt here (on the worker; the
    /// connector must run).
    Pair {
        /// Pair another laptop, revoking the current controller and cancelling its ops.
        #[arg(long)]
        replace: bool,
        /// Only the worker's endpoints, for a paired laptop (`dat worker add --update-endpoints`).
        #[arg(long)]
        endpoints: bool,
        /// The direct ip:port in the code (default: the first `connector.listen` entry that isn't a wildcard).
        #[arg(long)]
        direct: Option<String>,
        /// JSON lines: the code, each attempt; answers are `y`/`n` lines on stdin.
        #[arg(long)]
        json: bool,
    },
    /// The laptops paired with this worker, or `rm` one (on the worker).
    Controllers {
        #[arg(long)]
        json: bool,
        #[command(subcommand)]
        action: Option<ControllersCmd>,
    },
    /// Self-update of this worker (on the worker): to the release a laptop asked for, or `--to`.
    #[command(args_conflicts_with_subcommands = true)]
    Update {
        #[command(subcommand)]
        action: Option<UpdateCmd>,
        /// The release to install (default: the one a laptop last asked for).
        #[arg(long)]
        to: Option<String>,
        /// Allow an older release than the installed one.
        #[arg(long)]
        allow_downgrade: bool,
        /// Drain now: refuse new jobs until the running ones end (they are never killed).
        #[arg(long)]
        now: bool,
        /// Answer yes to the downgrade warning.
        #[arg(long)]
        yes: bool,
    },
    /// Live status of the workers (all, or those named), each within 15 s, in parallel.
    /// Starts a worker's daemon if it isn't running.
    Status {
        names: Vec<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum UpdateCmd {
    /// What the updater is doing (reads update/state.json only).
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Run by the dat-worker-update unit.
    #[command(hide = true)]
    Apply { attempt: String },
}

#[derive(Subcommand)]
enum ConnectorCmd {
    /// Run the connector (the systemd unit's command).
    Serve,
    /// The connector's relay room.
    Relay {
        #[command(subcommand)]
        action: ConnectorRelayCmd,
    },
    /// Forget every controller and make a new connector key.
    Rekey {
        /// Leave the controllers' running ops to end (or be abandoned after 24 h).
        #[arg(long)]
        keep_ops: bool,
        /// Confirm: this removes every controller and cancels their ops.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum ControllersCmd {
    /// Revoke a laptop: close its connections and cancel its running ops.
    Rm {
        name: String,
        /// Leave its running ops to end (or be abandoned after 24 h).
        #[arg(long)]
        keep_ops: bool,
    },
}

#[derive(Subcommand)]
enum ConnectorRelayCmd {
    /// Make a room on `url` (the hosted relay with --token-file, or a self-hosted dat-relay).
    Init {
        url: String,
        /// Replace the room (every laptop then needs the new endpoints); a stored token stays.
        #[arg(long)]
        force: bool,
        /// The machine token from your org admin (`dat org token create --machine --out <f>`); `-` reads stdin.
        #[arg(long, value_name = "FILE")]
        token_file: Option<PathBuf>,
    },
    /// Replace the machine token; the room and its secret stay.
    Token {
        /// The new machine token's file (`dat org token create --machine --out <f>`); `-` reads stdin.
        #[arg(long, value_name = "FILE")]
        token_file: PathBuf,
    },
    /// The relay URL, the room, the token's id and expiry, and the last relay event.
    Show,
}

#[derive(Subcommand)]
enum OrgCmd {
    /// Link this install to an org with a member token file (`-`: stdin).
    Login {
        #[arg(long)]
        url: String,
        #[arg(long, value_name = "FILE")]
        token_file: PathBuf,
    },
    /// Delete the token; `--forget` also unlinks the org.
    Logout {
        #[arg(long)]
        forget: bool,
    },
    /// The org, handle, scopes, expiry and quotas of this install's token.
    Whoami {
        #[arg(long)]
        json: bool,
    },
    /// Mint, list and revoke tokens.
    Token {
        #[command(subcommand)]
        action: OrgTokenCmd,
    },
    /// Relay bytes and splices per token per day (admin).
    Usage {
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        to: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Token and recovery events (admin).
    Audit {
        #[arg(long)]
        since: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum OrgTokenCmd {
    /// Mint the first token of a new handle, or a token for a machine handle (admin).
    Create {
        #[arg(long)]
        handle: String,
        #[arg(long, conflicts_with = "machine")]
        admin: bool,
        /// A worker's relay token: handle `machine-<handle>`.
        #[arg(long)]
        machine: bool,
        /// The last UTC day the token works (YYYY-MM-DD).
        #[arg(long)]
        expires: Option<String>,
        /// Write a token file (0600) instead of printing the token.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Another token for your own handle (another laptop, or a successor before an expiry).
    #[command(name = "self")]
    SelfToken {
        #[arg(long)]
        expires: Option<String>,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Mint a token for a member handle with no live token (admin).
    Recover {
        #[arg(long)]
        handle: String,
        #[arg(long)]
        admin: bool,
        #[arg(long)]
        expires: Option<String>,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Live tokens of the org (admin) or of your handle; --all adds revoked and expired ones.
    List {
        #[arg(long)]
        json: bool,
        /// Every token ever minted, revoked and expired included.
        #[arg(long)]
        all: bool,
    },
    /// Revoke a token; --compromised (admin) revokes every live token of its handle.
    Revoke {
        id: String,
        #[arg(long)]
        compromised: bool,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum RemoteCmd {
    /// Serve paired phones (Android app) on profile `remote.listen`.
    Serve {
        /// Install and start a systemd user unit instead of serving here.
        #[arg(long)]
        systemd: bool,
    },
    /// Open a 5-minute pairing and print its QR code and text.
    Pair {
        /// The ip:port the phone reaches this machine on (default: the first `remote.listen`).
        #[arg(long)]
        addr: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Paired phones; `rm <name>` revokes one.
    Devices {
        #[command(subcommand)]
        action: Option<DevicesCmd>,
        #[arg(long)]
        json: bool,
    },
    /// The relay phones fall back on when they can't reach this machine directly.
    Relay {
        #[command(subcommand)]
        action: RelayCmd,
    },
}

#[derive(Subcommand)]
enum DevicesCmd {
    /// Revoke a paired phone.
    Rm { name: String },
}

#[derive(Subcommand)]
enum RelayCmd {
    /// Use the relay at <url> (ws:// or wss://) with a fresh secret, in config/local/<profile>/profile.yaml.
    Init {
        url: String,
        /// Replace a relay that is already set (phones then need pairing again).
        #[arg(long)]
        force: bool,
    },
    /// Print the relay URL and this host's room on it.
    Show {
        /// Also print the secret that owns the room.
        #[arg(long)]
        show_secret: bool,
    },
}

#[derive(Subcommand)]
enum KnowledgeCmd {
    /// Clone or fast-forward the catalogue (with its tags).
    Sync,
    /// Catalogue, assets by kind, and whether each executable asset in `apply` is signed.
    Status,
    /// Serve search_assets, get_asset and search_code over MCP for the gateway (token: MCP_KNOWLEDGE_TOKEN).
    Serve,
}

#[derive(Subcommand)]
enum McpCmd {
    /// Authorize an OAuth upstream (opens the browser).
    Login {
        server: String,
        /// Skip the confirmation when the discovered origins match exactly.
        #[arg(long, value_delimiter = ',')]
        yes_origins: Option<Vec<String>>,
        /// Print the discovered origins as JSON and exit without logging in.
        #[arg(long)]
        origins_only: bool,
    },
    /// Add an upstream to this profile's personal mcp.yaml. A bearer token is read from stdin.
    Add {
        name: String,
        url: String,
        /// none, bearer or oauth
        #[arg(long, default_value = "none")]
        auth: String,
    },
    /// What an upstream offers (JSON: name, description, read_only_hint).
    Tools { server: String },
    /// Replace the tools listed for a server added from the app. Names marked `!` are
    /// asserted read-only (the upstream does not declare it).
    Allow { server: String, tools: Vec<String> },
    /// Health and login state per upstream.
    Status {
        #[arg(long)]
        json: bool,
    },
}

impl WorkerCmd {
    /// Runs on the worker, with the worker's root: no bundle, no profile, no DB.
    fn on_worker(&self) -> bool {
        matches!(self, WorkerCmd::Daemon | WorkerCmd::Rpc | WorkerCmd::GitPipe { .. } | WorkerCmd::SetupImage { .. } | WorkerCmd::SetupLabels | WorkerCmd::Connector { .. } | WorkerCmd::Pair { .. } | WorkerCmd::Controllers { .. }
            | WorkerCmd::Setup { local: true, .. } | WorkerCmd::Update { .. })
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    // Not clap's: hashing the binary on every start would slow each `dat` run.
    if let [_, v] = &std::env::args().collect::<Vec<_>>()[..] {
        if v == "--version" || v == "-V" {
            println!("dat {}", worker::version());
            return Ok(());
        }
    }
    let cli = Cli::parse();
    // Clap drops a `requires = "local"` when a present NAME conflicts with --local: say it here.
    if let Cmd::Worker { action: WorkerCmd::Setup { local: false, allow_downgrade, yes, .. } } = &cli.cmd {
        if let Some(flag) = [(*allow_downgrade, "--allow-downgrade"), (*yes, "--yes")].into_iter().find_map(|(on, f)| on.then_some(f)) {
            use clap::CommandFactory;
            Cli::command().error(clap::error::ErrorKind::MissingRequiredArgument,
                format!("{flag} requires --local (the worker installs itself with `dat worker setup --local`)")).exit();
        }
    }
    // git runs the git-pipe helper inside a repository, which is no dat root: nothing to resolve.
    if let Cmd::Worker { action: WorkerCmd::GitPipe { socket, id } } = &cli.cmd {
        return worker::pipe::git_pipe(socket, id);
    }
    // Neither reads a dat root: CI runs them on a freshly built binary.
    if let Cmd::Worker { action: WorkerCmd::ReleaseInfo } = &cli.cmd {
        println!("{}", update::cli::release_info());
        return Ok(());
    }
    if let Cmd::Worker { action: WorkerCmd::ReleaseVerify { manifest, signature, version, tarball } } = &cli.cmd {
        println!("{}", update::cli::release_verify(manifest, signature, version, tarball.as_deref())?);
        return Ok(());
    }
    if let Cmd::Worker { action: WorkerCmd::ReleasePolicy { root, version } } = &cli.cmd {
        println!("{}", update::cli::release_policy(root, version)?);
        return Ok(());
    }
    // Runs in a repo's check command, which has no dat root.
    if let Cmd::Baseline { action } = &cli.cmd {
        return match action {
            BaselineCmd::Check { rule, file, cmd, base } => baseline::cli_check(rule, file.as_deref(), cmd.as_deref(), base),
            BaselineCmd::Update { rule, file, cmd } => baseline::cli_update(rule, file.as_deref(), cmd.as_deref()),
        };
    }
    // Refused before any root is read: only a harness build has the op.
    if let Cmd::Worker { action: WorkerCmd::E2eOp { .. } } = &cli.cmd {
        worker::e2e::refuse_without_hooks()?;
    }
    // A worker root is always named (the laptop passes it): no guessing a bundle on a worker.
    // It may not exist yet the first time the laptop connects.
    if let Cmd::Worker { action } = &cli.cmd {
        if action.on_worker() {
            // Git here runs on content a laptop chose: never with the worker owner's git config.
            dat_core::git::set_worker_mode();
            let Some(r) = &cli.root else { bail!("dat worker needs --root <dir> (or DAT_ROOT): the worker's dat root") };
            std::fs::create_dir_all(r)?;
        }
    }
    let bundle = |d: &std::path::Path| d.join("profiles/default/profile.yaml").is_file();
    let root = cli.root.clone()
        .or_else(dat_core::install::installed_root)
        .or_else(|| std::env::current_dir().ok().filter(|d| bundle(d)))
        .or_else(|| std::env::current_exe().ok()?.ancestors().find(|d| bundle(d)).map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."));
    let root = std::fs::canonicalize(&root)?;
    // A worker has no bundle, no DB and no profile.
    if let Cmd::Worker { action } = &cli.cmd {
        if action.on_worker() {
            return match action {
                WorkerCmd::Daemon => worker::daemon::run(&root).await,
                WorkerCmd::Rpc => worker::pipe::rpc(&root),
                // `docker` from PATH, as the daemon's host builds use.
                // A failed write means the laptop is gone (ssh died): the build stops, docker
                // killed with the dropped future, and its image lock goes.
                WorkerCmd::SetupImage { image, digest } => {
                    let gone = std::sync::Arc::new(tokio::sync::Notify::new());
                    let out = {
                        let gone = gone.clone();
                        move |line: &str| {
                            use std::io::Write;
                            let mut o = std::io::stdout().lock();
                            if writeln!(o, "{line}").and_then(|_| o.flush()).is_err() {
                                gone.notify_one();
                            }
                        }
                    };
                    tokio::select! {
                        r = worker::images::setup_image(&root, "docker", image, digest, std::io::stdin().lock(), &out) => r,
                        _ = gone.notified() => bail!("nobody reads the build output any more: stopped the build of {image}"),
                    }
                }
                WorkerCmd::SetupLabels => {
                    println!("{}", worker::setup::Labels::gather(&root).await.to_json());
                    Ok(())
                }
                WorkerCmd::Connector { systemd, action } => {
                    match (systemd, action) {
                        (false, Some(ConnectorCmd::Relay { action: ConnectorRelayCmd::Init { url, force, token_file } })) => {
                            use worker::connector::cli::{read_token_arg, relay_init, token_file_note};
                            let token = token_file.as_deref().map(read_token_arg).transpose()?;
                            println!("{}", relay_init(&root, url, *force, token.as_ref())?);
                            if let Some(note) = token_file.as_deref().and_then(token_file_note) {
                                println!("{note}");
                            }
                        }
                        (false, Some(ConnectorCmd::Relay { action: ConnectorRelayCmd::Token { token_file } })) => {
                            use worker::connector::cli::{read_token_arg, relay_token, token_file_note};
                            println!("{}", relay_token(&root, &read_token_arg(token_file)?)?);
                            if let Some(note) = token_file_note(token_file) {
                                println!("{note}");
                            }
                        }
                        (false, Some(ConnectorCmd::Relay { action: ConnectorRelayCmd::Show })) => {
                            println!("{}", worker::connector::cli::relay_show(&root)?)
                        }
                        (false, Some(ConnectorCmd::Serve)) => worker::connector::run(&root).await?,
                        (false, Some(ConnectorCmd::Rekey { keep_ops, yes })) => {
                            println!("{}", worker::connector::cli::rekey(&root, *keep_ops, *yes).await?)
                        }
                        (true, None) => println!("{}", worker::connector::cli::systemd(&root, &std::env::current_exe()?).await?),
                        (true, Some(_)) => bail!("--systemd takes no subcommand"),
                        (false, None) => bail!("give a subcommand (serve, relay, rekey) or --systemd"),
                    }
                    Ok(())
                }
                WorkerCmd::Pair { replace, endpoints, direct, json } => {
                    let o = worker::connector::cli::PairOpts { replace: *replace, endpoints_only: *endpoints, direct: direct.clone(), json: *json };
                    worker::connector::cli::pair(&root, o).await
                }
                WorkerCmd::Controllers { json, action: None } => worker::connector::cli::controllers(&root, *json),
                WorkerCmd::Controllers { action: Some(ControllersCmd::Rm { name, keep_ops }), .. } => {
                    println!("{}", worker::connector::cli::controllers_rm(&root, name, *keep_ops).await?);
                    Ok(())
                }
                WorkerCmd::Setup { local: true, json, allow_downgrade, yes, images, .. } => {
                    // Decision 9: --systemd is implied; both units are always written and started.
                    let o = update::local::LocalOpts { images: *images, allow_downgrade: *allow_downgrade, yes: *yes,
                        restart_wait: std::time::Duration::from_secs(30) };
                    if !update::cli::setup_local_cli(&root, *json, o).await? {
                        std::process::exit(1);
                    }
                    Ok(())
                }
                WorkerCmd::Update { action: Some(UpdateCmd::Status { json }), .. } => {
                    let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from).unwrap_or_default();
                    let sys = update::sys::RealSystemd { home };
                    println!("{}", update::cli::status_text(&root, &update::layout::Layout::for_process()?, &sys, *json)?);
                    Ok(())
                }
                WorkerCmd::Update { action: Some(UpdateCmd::Apply { attempt }), .. } => update::cli::apply_cli(&root, attempt).await,
                WorkerCmd::Update { action: None, to, allow_downgrade, now, yes } => {
                    println!("{}", update::cli::update_cli(&root, to.clone(), *allow_downgrade, *now, *yes).await?);
                    Ok(())
                }
                _ => unreachable!("dispatched above"),
            };
        }
    }
    // Else an empty profile fails on its first field (e.g. on a worker, which has only the binary).
    if !bundle(&root) {
        bail!("{} is no dat bundle (no profiles/default/profile.yaml): pass --root <bundle>, \
               or run this on the laptop (a worker only runs `dat worker daemon|rpc`)", root.display());
    }
    if let Cmd::GitCredential { provider, host, repo, action } = &cli.cmd {
        return config::git_credential(&root, provider, host, repo.as_deref(), action);
    }
    if let Cmd::Remote { action } = &cli.cmd {
        let name = profile::active_name(&root);
        let p = profile::load(&root, &name)?;
        return match action {
            RemoteCmd::Serve { systemd: true } => remote_cli::install_unit(&std::env::current_exe()?, &root),
            RemoteCmd::Serve { systemd: false } => remote_cli::serve(&root, &p).await,
            RemoteCmd::Pair { addr, json } => remote_cli::pair(&root, &p.remote, addr.clone(), *json),
            RemoteCmd::Relay { action: RelayCmd::Init { url, force } } => {
                println!("{}", remote_cli::relay_init(&root, &name, url, *force)?);
                Ok(())
            }
            RemoteCmd::Relay { action: RelayCmd::Show { show_secret } } => {
                println!("{}", remote_cli::relay_show(&p.remote, *show_secret)?);
                Ok(())
            }
            RemoteCmd::Devices { action, json } => {
                remote_cli::devices(&root, action.as_ref().map(|DevicesCmd::Rm { name }| name.as_str()), *json)
            }
        };
    }
    // The org link lives in data/org/: no profile, no DB.
    if let Cmd::Org { action } = &cli.cmd {
        let out = match action {
            OrgCmd::Login { url, token_file } => org::cli::login(&root, url, token_file).await?,
            OrgCmd::Logout { forget } => org::cli::logout(&root, *forget)?,
            OrgCmd::Whoami { json } => org::cli::whoami(&root, *json).await?,
            OrgCmd::Token { action } => match action {
                OrgTokenCmd::Create { handle, admin, machine, expires, out } => {
                    let m = org::cli::Mint::Create { handle, admin: *admin, machine: *machine };
                    org::cli::token_mint(&root, m, expires.as_deref(), out.as_deref()).await?
                }
                OrgTokenCmd::SelfToken { expires, out } => {
                    org::cli::token_mint(&root, org::cli::Mint::SelfToken, expires.as_deref(), out.as_deref()).await?
                }
                OrgTokenCmd::Recover { handle, admin, expires, out } => {
                    let m = org::cli::Mint::Recover { handle, admin: *admin };
                    org::cli::token_mint(&root, m, expires.as_deref(), out.as_deref()).await?
                }
                OrgTokenCmd::List { json, all } => org::cli::token_list(&root, *json, *all).await?,
                OrgTokenCmd::Revoke { id, compromised, yes } => {
                    use std::io::IsTerminal;
                    if *compromised && !*yes && !std::io::stdin().is_terminal() {
                        bail!("--compromised asks y/N: run it in a terminal, or pass --yes");
                    }
                    let yes = *yes;
                    let mut confirm = |q: &str| -> bool {
                        if yes {
                            return true;
                        }
                        use std::io::Write;
                        eprint!("{q} ");
                        let _ = std::io::stderr().flush();
                        let mut line = String::new();
                        if std::io::stdin().read_line(&mut line).is_err() {
                            return false;
                        }
                        matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
                    };
                    org::cli::token_revoke(&root, id, *compromised, &mut confirm).await?
                }
            },
            OrgCmd::Usage { from, to, json } => org::cli::usage(&root, from.as_deref(), to.as_deref(), *json).await?,
            OrgCmd::Audit { since, json } => org::cli::audit(&root, since.as_deref(), *json).await?,
        };
        println!("{out}");
        return Ok(());
    }
    match &cli.cmd {
        Cmd::PackageNew { id, model } => {
            let package = packages::create(&root, id, model)?;
            println!("{}", serde_json::to_string(&package)?);
            return Ok(());
        }
        Cmd::PackageCheck => {
            // No profile yet: no floor to keep.
            let floor = profile::load(&root, &profile::active_name(&root)).map(|p| p.checks_floor).unwrap_or_default();
            println!("{}", serde_json::to_string(&packages::check(&root, &floor)?)?);
            return Ok(());
        }
        Cmd::Connections { json, fresh } => {
            let p = profile::load(&root, &profile::active_name(&root))?;
            let rows = connections::rows(&root, &p, *fresh).await?;
            if *json { println!("{}", serde_json::to_string(&rows)?); }
            for r in rows.iter().filter(|_| !*json) {
                println!("{:<24} {:<10} {} {}", r.name, r.status, r.identity.as_deref().or(r.detail.as_deref()).unwrap_or_default(),
                    if r.via.is_empty() { String::new() } else { format!("({})", r.via) });
            }
            return Ok(());
        }
        _ => {}
    }
    let conn = db::open(&root.join("data/state.db"))?;
    match cli.cmd {
        Cmd::GitCredential { .. } | Cmd::Remote { .. } | Cmd::Org { .. } | Cmd::PackageNew { .. } | Cmd::PackageCheck | Cmd::Baseline { .. } | Cmd::Connections { .. } => unreachable!(),
        Cmd::Worker { action } => match action {
            WorkerCmd::List { json } => worker::cli::list(&root, json)?,
            WorkerCmd::Add { name, ssh, worker_root, pair, update_endpoints, jobs, json, replace_key } => match (ssh, pair, update_endpoints) {
                (Some(ssh), _, _) => {
                    let worker_root = worker_root.context("--ssh needs --worker-root")?;
                    worker::cli::add(&root, &conn, &name, &ssh, &worker_root, jobs)?
                }
                (_, Some(code), _) => worker::cli::add_paired_replacing(&root, &conn, &name, &code, jobs, json, replace_key).await?,
                (_, _, Some(code)) => worker::cli::update_endpoints(&root, &conn, &name, &code).await?,
                _ => unreachable!("clap requires one of --ssh, --pair, --update-endpoints"),
            },
            WorkerCmd::Rm { name, drop_cleanup } => worker::cli::rm(&root, &conn, &name, drop_cleanup).await?,
            WorkerCmd::Drain { name, undo } => worker::cli::drain(&root, &conn, &name, !undo)?,
            WorkerCmd::Check { name, json } => {
                if !worker::cli::check(&root, &name, json).await? {
                    std::process::exit(1);
                }
            }
            WorkerCmd::Status { names, json } => worker::cli::status(&root, &names, json).await?,
            WorkerCmd::E2eOp { name, id, secs } => worker::e2e::e2e_op(&root, &name, &id, secs).await?,
            WorkerCmd::Setup { name, json, restart, systemd, images, .. } => {
                // Clap requires a name without --local, and --local runs on the worker (above).
                let name = name.context("a worker name")?;
                if !worker::setup::run_cli(&root, &name, json, worker::setup::Opts { restart, systemd, images }).await? {
                    std::process::exit(1);
                }
            }
            WorkerCmd::Daemon | WorkerCmd::Rpc | WorkerCmd::GitPipe { .. } | WorkerCmd::SetupImage { .. } | WorkerCmd::SetupLabels | WorkerCmd::Connector { .. } | WorkerCmd::Pair { .. } | WorkerCmd::Controllers { .. } | WorkerCmd::Update { .. }
            | WorkerCmd::ReleaseInfo | WorkerCmd::ReleaseVerify { .. } | WorkerCmd::ReleasePolicy { .. } => {
                unreachable!("dispatched above")
            }
        },
        // Outlives each `App` the loop rebuilds on a settings change.
        Cmd::Serve { max_jobs, model } => {
            // One serve per root: dat-app starts one, and the systemd unit may already run one.
            let lock_path = root.join("data/serve.lock");
            let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&lock_path)
                .with_context(|| format!("opening {}", lock_path.display()))?;
            if let Err(std::fs::TryLockError::WouldBlock) = lock.try_lock() {
                eprintln!("dat serve already runs for {}", root.display());
                return Ok(());
            }
            let shared = flow::ServeShared::default(); loop {
            let profile = profile::load(&root, &profile::active_name(&root))?;
            let automation = profile.features().coding || profile.features().reviews;
            // Fail fast on a Docker without isolated gateways, rather than once per job.
            // Only automation starts agent containers.
            if automation { runner::require_isolated_gateways()?; }
            let mut agents = if automation { config::load_agents(&root)? } else { Default::default() };
            profile::check_layouts(&profile, &agents)?;
            if let Some(ref m) = model {
                agents.values_mut().for_each(|a| a.model = m.clone());
            }
            // Reviews don't need the tracker (ticket lookup is optional); the issue track pauses.
            let tracker = if !automation {
                tracker::Tracker::Local { dir: root.join("data/no-tracker") }
            } else { match tracker::Tracker::connect(&root, &profile).await {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("tracker unavailable, issue track paused: {e:#}");
                    tracker::Tracker::Local { dir: root.join("data/no-tracker") }
                }
            }
            };
            eprintln!("dat serve: profile {}, tracker {}, {max_jobs} jobs", profile.name, profile.tracker.kind);
            // ponytail: also closes a concurrent manual `dat run` job's start event; rare, display-only.
            let orphans = db::close_orphan_jobs(&conn)?;
            if orphans > 0 { eprintln!("closed {orphans} interrupted job(s)"); }
            let mut app = flow::App {
                creds: if automation { config::load_credentials(&root)? } else { vec![] },
                conn: std::sync::Mutex::new(db::open(&root.join("data/state.db"))?),
                running: Default::default(),
                sem: tokio::sync::Semaphore::new(max_jobs),
                active: Default::default(),
                reaping: Default::default(),
                remotes: Default::default(),
                settled: Default::default(),
                cleaning: Default::default(),
                cleanup_turns: Default::default(),
                gateway: std::sync::Arc::new(mcp::Docker),
                local: None,
                root: root.clone(),
                profile,
                agents,
                model_override: model.clone(),
                tracker,
            };
            shared.give(&mut app);
            std::sync::Arc::new(app).serve().await?;
        } },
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
        Cmd::Stack { action } => {
            let profile = profile::load(&root, &profile::active_name(&root))?;
            match action {
                StackCmd::Gate { repo, gate, worktree, key, base, peer } => {
                    let r = profile.repos.get(&repo).with_context(|| format!("unknown repository {repo}"))?.clone();
                    anyhow::ensure!(r.stack.is_some(), "{repo} has no `stack:`");
                    let wt = std::fs::canonicalize(&worktree).with_context(|| format!("worktree {}", worktree.display()))?;
                    let key = key.unwrap_or_else(|| wt.file_name().unwrap_or_default().to_string_lossy().into_owned());
                    stack::check_key(&key)?;
                    let base = match base {
                        Some(b) => Some(b),
                        None => r.base_branch().ok().and_then(|b| git::merge_base(&wt, &b).ok()),
                    };
                    let peers = gate_peers(&profile, &repo, &peer)?;
                    let t = stack::Target { root: root.clone(), key, repo_name: repo, repo: r, wt, base_sha: base,
                        boxes: profile.boxes.clone(), managed: false, shipped: None, peers, target: None,
                        sink: std::sync::Arc::new(|kind, data| eprintln!("{kind} {data}")) };
                    let results = match gate.as_str() {
                        "setup" => gates::setup(&t).await?.into_iter().collect::<Vec<_>>(),
                        "test" => gates::tests(&t).await?.into_iter().collect(),
                        "green" => gates::green(&t).await?,
                        other => bail!("unknown gate {other}: setup, test or green"),
                    };
                    let code = gates::report(&results, &mut std::io::stdout())?;
                    if code != 0 { std::process::exit(code); }
                }
                StackCmd::Ls => {
                    let boxes = stack::list()?;
                    for b in &boxes { println!("{}", stack::ls_line(stack::machine(&root, b), b)); }
                    println!("{}", stack::budget_line(&boxes, &stack::limits(&profile.boxes)?));
                    for s in worker::status::status_all(&root, &profile, &[], worker::cli::STATUS_TIMEOUT).await {
                        for line in worker::status::ls_lines(&s) { println!("{line}"); }
                    }
                }
                StackCmd::Down { key } => match stack::down(&root, &key).await {
                    Ok(line) => println!("{line}"),
                    Err(e) => { eprintln!("{e:#}"); std::process::exit(1); }
                },
                StackCmd::Images { repo } => {
                    let r = profile.repos.get(&repo).with_context(|| format!("unknown repository {repo}"))?;
                    let src = r.source_path().context("repository has no `source` checkout")?;
                    for line in stack::image_hints(r, &src) { println!("{line}"); }
                }
            }
        }
        Cmd::Doctor => {
            let mut checks = settings::doctor(&root)?;
            checks.extend(settings::doctor_workers(&root).await?);
            for c in &checks {
                println!("{} {:<24} {}", if c["ok"] != true { "FIX " } else if c["warn"] == true { "warn" } else { "ok  " }, c["name"].as_str().unwrap_or_default(), c["detail"].as_str().unwrap_or_default());
            }
            if checks.iter().any(|c| c["ok"] != true) { std::process::exit(1); }
        }
        Cmd::Settings { action } => {
            let result = if let Some(action) = action {
                let input: serde_json::Value = serde_json::from_reader(std::io::stdin())?;
                settings::apply(&root, &conn, &action, input).await?
            } else { settings::read(&root)? };
            println!("{}", result);
        }
        Cmd::AppPackages => {
            let profile = profile::load(&root, &profile::active_name(&root))?;
            println!("{}", serde_json::to_string(&profile.features())?);
        }
        Cmd::Packages => {
            let features = profile::load(&root, &profile::active_name(&root))?.features();
            let mut bundles = packages::list(&root)?;
            for bundle in &mut bundles {
                bundle.capabilities.retain(|c| match c {
                    packages::Capability::Ticket => features.coding,
                    packages::Capability::Review => features.reviews,
                });
            }
            bundles.retain(|p| !p.capabilities.is_empty());
            println!("{}", serde_json::to_string(&bundles)?);
        }
        Cmd::Stop { key } => {
            db::request_stop(&conn, &key)?;
            println!("Stop requested for {key}");
        }
        Cmd::Move { key, on } => {
            flow::move_run(&root, &profile::active_name(&root), &conn, &key, &on)?;
            println!("Move of {key} to {on} requested; `dat serve` applies it between steps");
        }
        Cmd::Start { key, package, subagents, instructions, on, peer, no_peers, route } => {
            let selection = packages::select(&root, &package, packages::Capability::Ticket, subagents)?;
            let profile = profile::load(&root, &profile::active_name(&root))?;
            anyhow::ensure!(profile.features().coding, "coding app package is disabled for this profile");
            let choice = host::HostChoice::from_on(on.as_deref());
            let light = selection.package(&root)?.engine == packages::Engine::SingleAgent;
            if let Some(r) = route {
                let allowed = selection.package(&root)?.allowed_routes(&profile.routes.forbid);
                anyhow::ensure!(allowed.contains(&r), "route {r} is not allowed for package {package} here (allowed: {})",
                    allowed.iter().map(|r| r.as_str()).collect::<Vec<_>>().join(", "));
            }
            let peers = start_peers(&profile, &peer, no_peers, light)?;
            let tracker = tracker::Tracker::connect(&root, &profile).await?;
            let issue = tracker.get(&key).await?;
            let instructions = instructions.filter(|s| !s.trim().is_empty());
            flow::start_run(&root, &profile.name, &conn, &choice, |c| {
                flow::enqueue_with_package(c, &issue, "manual", Some(selection), instructions, &choice, peers)?;
                if let Some(r) = route { flow::force_route(c, &issue.key, r)?; }
                Ok(issue.key.clone())
            })?;
            println!("{key} handed to the team{}; `dat serve` picks it up within seconds", placement(&choice));
        }
        Cmd::StartChat { summary, package, subagents, instructions, on } => {
            let selection = packages::select(&root, &package, packages::Capability::Ticket, subagents)?;
            let profile = profile::load(&root, &profile::active_name(&root))?;
            anyhow::ensure!(profile.features().coding, "coding app package is disabled for this profile");
            let mut conversation = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut conversation)?;
            let issue = tracker::Issue {
                key: format!("{}{}", flow::CHAT_PREFIX, db::now()),
                summary,
                description: format!("Agreed in a chat between the developer and an assistant; implement what the conversation settles on.\n\n{conversation}"),
                labels: vec![], comments: vec![], url: String::new(), status: String::new(), priority: String::new(),
                priority_rank: None, created: String::new(), updated: String::new(), due: String::new(), issue_type: String::new(),
            };
            let choice = host::HostChoice::from_on(on.as_deref());
            let instructions = instructions.filter(|s| !s.trim().is_empty());
            flow::start_run(&root, &profile.name, &conn, &choice, |c| {
                flow::enqueue_with_package(c, &issue, "chat", Some(selection), instructions, &choice, None)?;
                Ok(issue.key.clone())
            })?;
            println!("{}", issue.key);
        }
        Cmd::ReviewRequests => {
            let profile = profile::load(&root, &profile::active_name(&root))?;
            anyhow::ensure!(profile.features().reviews, "reviews app package is disabled for this profile");
            println!("{}", review::list_requests(&root, &profile, &conn).await);
        }
        Cmd::ReviewPreview { repo, id } => {
            let profile = profile::load(&root, &profile::active_name(&root))?;
            anyhow::ensure!(profile.features().reviews, "reviews app package is disabled for this profile");
            let r = profile.repos.get(&repo).with_context(|| format!("repo {repo} not in profile"))?;
            let vcs = vcs::Vcs::for_repo(&root, r)?;
            let info = vcs.pr_info(r, &repo, id).await?;
            let source = r.ensure_source(&root, &repo).await?;
            let (diff, head) = review::preview_diff(&source, &vcs.fetch_ref(id, &info.branch), &info.dest)?;
            println!("{}", json!({"diff": diff, "base": info.dest, "branch": info.branch,
                "pr_url": info.url, "pr_body": null, "incremental": false, "pr_review": true,
                "head": head, "provider": r.vcs, "drafts": [], "scope": "pr"}));
        }
        Cmd::ReviewSubmit { repo, id } => {
            let profile = profile::load(&root, &profile::active_name(&root))?;
            anyhow::ensure!(profile.features().reviews, "reviews app package is disabled for this profile");
            review::submit_manual(&root, &profile, &repo, id, serde_json::from_reader(std::io::stdin())?).await?;
        }
        Cmd::Review { repo, id, package, subagents, codex, no_claude, instructions, on } => {
            let selection = packages::select_review(&root, &package, subagents, !no_claude, codex)?;
            let profile = profile::load(&root, &profile::active_name(&root))?;
            anyhow::ensure!(profile.features().reviews, "reviews app package is disabled for this profile");
            let r = profile.repos.get(&repo).with_context(|| format!("repo {repo} not in profile"))?;
            let info = vcs::Vcs::for_repo(&root, r)?.pr_info(r, &repo, id).await?;
            let choice = host::HostChoice::from_on(on.as_deref());
            let instructions = instructions.filter(|s| !s.trim().is_empty());
            let key = flow::start_run(&root, &profile.name, &conn, &choice, |c| {
                review::enqueue_review_with_package(c, &repo, &info, "manual", Some(selection), instructions, &choice)
            })?;
            println!("{key} handed to the team for review{}; `dat serve` picks it up within seconds", placement(&choice));
        }
        Cmd::Hosts { json, repo, review: _ } => {
            let profile = profile::load(&root, &profile::active_name(&root))?;
            let v = flow::hosts_json(&root, &profile, repo.as_deref());
            if json {
                println!("{v}");
            } else {
                let default = v["default"]["host"].as_str().unwrap_or_default();
                for h in v["hosts"].as_array().into_iter().flatten() {
                    let name = h["name"].as_str().unwrap_or_default();
                    let default = if name == default { " (default)" } else { "" };
                    let drain = if h["drain"].as_bool() == Some(true) { " (draining)" } else { "" };
                    let why = h["unavailable"].as_str().map(|w| format!(" (unavailable: {w})")).unwrap_or_default();
                    println!("{name}{default}{drain}{why}");
                }
            }
        }
        Cmd::Status => {
            let mut s = conn.prepare("SELECT key, state, repo, updated_at, \
                COALESCE(json_extract(ctx, '$.worker'), \
                    CASE WHEN json_type(ctx, '$.host') IS NULL OR json_type(ctx, '$.host') = 'null' THEN '-' ELSE 'local' END) \
                FROM issues ORDER BY created_at")?;
            let rows = s.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, i64>(3)?, r.get::<_, Option<String>>(4)?))
            })?;
            for r in rows {
                let (key, state, repo, at, worker) = r?;
                println!("{key:<12} {state:<14} {:<22} {:<12} {}s ago", repo.unwrap_or_default(), worker.unwrap_or_else(|| "-".into()), db::now() - at);
            }
        }
        Cmd::Chat { providers, skills } => {
            if providers {
                println!("{}", chat::providers(&root, &conn).await?);
            } else if skills {
                println!("{}", serde_json::to_string(&chat::skills(&root))?);
            } else {
                // JSON lines: streamed deltas, then {"type": "done", ...}.
                let mut out = chat::reply(&root, &conn, serde_json::from_reader(std::io::stdin())?, |e| {
                    use std::io::Write;
                    let mut stdout = std::io::stdout().lock();
                    let _ = writeln!(stdout, "{e}");
                    let _ = stdout.flush();
                }).await?;
                out["type"] = "done".into();
                println!("{out}");
            }
        }
        Cmd::Mcp { cmd: McpCmd::Login { server, yes_origins, origins_only } } => {
            let (origins, url, l) = mcp::login_start(&root, &server).await?;
            if origins_only {
                drop(l);
                println!("{}", serde_json::to_string(&origins)?);
                return Ok(());
            }
            println!("{server} will be allowed to send you to these origins:");
            for o in &origins { println!("  {o}"); }
            let mut want = yes_origins.unwrap_or_default();
            want.sort();
            let mut have = origins.clone();
            have.sort();
            if want != have {
                eprint!("Trust these origins for {server}? [y/N] ");
                let mut line = String::new();
                std::io::stdin().read_line(&mut line)?;
                if !line.trim().eq_ignore_ascii_case("y") { bail!("login cancelled"); }
            }
            for opener in ["xdg-open", "open"] {
                if std::process::Command::new(opener).arg(&url).stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().is_ok_and(|s| s.success()) { break; }
            }
            println!("Open this URL if the browser did not start:\n{url}");
            mcp::login_finish(&root, &server, l, origins).await?;
            db::inbox_close(&conn, &format!("mcp:{server}"), "mcp_login")?;
            println!("{server}: logged in");
        }
        Cmd::Mcp { cmd: McpCmd::Add { name, url, auth } } => {
            let profile = profile::active_name(&root);
            let token = if auth == "bearer" { let mut t = String::new(); std::io::stdin().read_line(&mut t)?; Some(t.trim().to_string()) } else { None };
            mcp::add(&root, &profile, &name, &url, &auth, token.as_deref())?;
            // Best effort: the gateway picks the server up on its next start or reload anyway.
            if let Err(e) = mcp::ensure_gateway(&root, &mcp::load(&root, &profile)?).await { eprintln!("{name} saved; gateway not reloaded: {e}"); }
            println!("{name}: added");
        }
        Cmd::Mcp { cmd: McpCmd::Tools { server } } => {
            let mut list = mcp::upstream_tools(&root, &server).await?;
            let cfg = mcp::load(&root, &profile::active_name(&root))?;
            let listed = cfg.servers.get(&server).map(|s| &s.tools);
            for t in list.as_array_mut().into_iter().flatten() {
                let tc = listed.and_then(|l| l.get(t["name"].as_str().unwrap_or_default()));
                t["listed"] = tc.is_some().into();
                t["asserted_read_only"] = tc.is_some_and(|c| c.read_only).into();
            }
            println!("{list}");
        }
        Cmd::Mcp { cmd: McpCmd::Allow { server, tools } } => {
            let profile = profile::active_name(&root);
            let tools: Vec<(String, bool)> = tools.iter().map(|t| match t.strip_prefix('!') { Some(n) => (n.to_string(), true), None => (t.clone(), false) }).collect();
            mcp::allow_tools(&root, &profile, &server, &tools)?;
            mcp::ensure_gateway(&root, &mcp::load(&root, &profile)?).await?;
            println!("{server}: {} tools listed", tools.len());
        }
        Cmd::Knowledge { cmd } => {
            let p = profile::load(&root, &profile::active_name(&root))?;
            match cmd {
                KnowledgeCmd::Sync => println!("catalogue at {}", knowledge::sync(&root, &p)?),
                KnowledgeCmd::Status => println!("{}", serde_json::to_string_pretty(&knowledge::status(&root, &p)?)?),
                KnowledgeCmd::Serve => knowledge::serve(&root, &p).await?,
            }
        }
        Cmd::Mcp { cmd: McpCmd::Status { json } } => {
            // Read-only: never starts the gateway or creates files (Settings polls this).
            let cfg = mcp::load(&root, &profile::active_name(&root))?;
            let health = mcp::status(&root, &cfg).await;
            let pending = !health.is_empty() && mcp::restart_pending(&root).is_some();
            if json {
                println!("{}", json!({"servers": health, "restart_pending": pending}));
            } else if health.is_empty() {
                println!("no MCP servers configured");
            } else {
                for (s, st) in &health { println!("{s:<24} {st}"); }
                if pending { println!("restart pending (new image)"); }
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
                    let token = c.token(&root)?;
                    if !c.codex {
                        runner::probe(&root, &c.id, &token, |sig| pool::apply(&mut s, sig, db::now())).await?;
                    } else if token.0 == "CODEX_AUTH_JSON" {
                        // An OpenAI API key has no plan windows to read.
                        let info = config::chatgpt_usage(&token.1).with_context(|| c.id.clone())?;
                        pool::apply(&mut s, &dat_core::stream::Signal::RateLimit(info), db::now());
                    }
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
        Cmd::AgentTerm { list: true, .. } => println!("{}", agent_term::list(&root, &conn)?),
        Cmd::AgentTerm { cwd, credential, command, check: true, .. } => {
            let cwd = cwd.context("--cwd is required")?;
            // One line, not anyhow's "Caused by" block: `dat remote serve` shows it as the error.
            if let Err(e) = agent_term::check(&root, &conn, &cwd, &command.join(" "), credential.as_deref()) {
                eprintln!("Error: {e:#}");
                std::process::exit(1);
            }
        }
        Cmd::AgentTerm { cwd, credential, command, .. } => {
            let cwd = cwd.context("--cwd is required")?;
            match agent_term::run(&root, &conn, &cwd, &command.join(" "), credential.as_deref()).await {
                Ok(code) => std::process::exit(code),
                Err(e) => {
                    // The terminal closes with this process: keep the reason on screen until read.
                    eprintln!("Error: {e:#}");
                    if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
                        eprint!("\nPress Enter to close this terminal.");
                        let _ = std::io::stdin().read_line(&mut String::new());
                    }
                    std::process::exit(1);
                }
            }
        }
        Cmd::Run { role, input, worktree, team, model } => {
            let agents = config::load_agents(&root)?;
            let agent = agents.get(&role).with_context(|| format!("unknown role {role}"))?;
            let mut input: serde_json::Value = match std::fs::read_to_string(&input) {
                Ok(s) => serde_json::from_str(&s)?,
                Err(_) => serde_json::from_str(&input).context("--input is neither file nor JSON")?,
            };
            let worktree = worktree.map(std::fs::canonicalize).transpose()?;
            let creds = config::load_credentials(&root)?;
            let job_id = format!("{role}-{}-{}", db::now(), &runner::random_key()?[..8]);
            let mcp_prepared = mcp::prepare(&mcp::Docker, &root, &profile::active_name(&root), agent, &job_id, &mut input,
                &mut |_, _| Ok(())).await?;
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
                    pool::select(&creds, Some(config::is_codex(model.as_deref().unwrap_or(&agent.model))), &states, &HashMap::new(), sticky.as_deref(), db::now())
                else {
                    bail!("no credential available (quota); see `dat creds`");
                };
                let cred = creds.iter().find(|c| c.id == cred_id).unwrap();
                let mut state = states[&cred_id].clone();
                state.last_used_at = Some(db::now());
                db::event(&conn, team, Some(&job_id), "job_started", &json!({"role": role, "credential": cred_id}))?;

                let mcp_job = match &mcp_prepared {
                    Some((_, tools)) => Some(mcp::grant_for(&root, &job_id, agent, tools)?),
                    None => None,
                };
                let job = runner::Job {
                    id: &job_id,
                    agent,
                    worktree: worktree.as_deref(),
                    job_dir: &job_dir,
                    token: &cred.token(&root)?,
                    model_override: model.as_deref(),
                    proxy_key: &runner::random_key()?,
                    refs: &[],
                    box_socket: None,
                    mcp: mcp_job.as_ref(),
                    peers: None,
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

/// `dat stack gate --peer <repo>=<worktree>`: configured compose repos, canonical worktrees.
fn gate_peers(profile: &profile::Profile, primary: &str, peer: &[String]) -> Result<Vec<stack::PeerTarget>> {
    let mut args = Vec::new();
    let mut wts = Vec::new();
    for p in peer {
        let (name, wt) = p.split_once('=').with_context(|| format!("invalid --peer {p:?}: expected `<repo>=<worktree>`"))?;
        args.push(peers::PeerArg { repo: name.trim().to_string(), r#ref: None, rw: false });
        let canon = std::fs::canonicalize(wt).with_context(|| format!("peer {name}: worktree {wt}"))?;
        anyhow::ensure!(canon.is_dir(), "peer {name}: worktree {wt} is not a directory");
        wts.push(canon);
    }
    peers::validate(profile, primary, &args)?;
    Ok(args.into_iter().zip(wts).map(|(a, wt)| stack::PeerTarget { repo: profile.repos[&a.repo].clone(), repo_name: a.repo, wt, files: vec![], sha: None }).collect())
}

/// `dat start`'s peers: `None` = the refiner chooses, `Some(v)` = fixed (empty = `--no-peers`).
/// An invalid, unknown or repeated `--peer` is a start error; so is `:rw` with a light
/// (single-agent) package (P12).
fn start_peers(profile: &profile::Profile, peer: &[String], no_peers: bool, light: bool) -> Result<Option<Vec<peers::PeerArg>>> {
    let peers = if no_peers { Some(vec![]) } else if peer.is_empty() { None }
        else { Some(peer.iter().map(|s| peers::parse_arg(s)).collect::<Result<Vec<_>>>()?) };
    if let Some(p) = &peers {
        peers::check_known(profile, p)?;
        if let (Some(rw), true) = (p.iter().find(|a| a.rw), light) {
            anyhow::bail!("writable peers need a team package: drop `:rw` from --peer {}", rw.repo);
        }
    }
    Ok(peers)
}

/// What `--on` did, for the line printed after a start.
fn placement(choice: &host::HostChoice) -> String {
    match choice {
        host::HostChoice::Default => String::new(),
        host::HostChoice::Explicit(host::Host::Local) => " on this machine".into(),
        host::HostChoice::Explicit(host::Host::Worker(w)) => format!(" on {w}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stack_gate_takes_peer_worktrees() {
        use clap::Parser;
        let cli = Cli::try_parse_from(["dat", "stack", "gate", "calcstack", "test", "--worktree", "w", "--peer", "calcpeer=data/worktrees/peers/calcpeer/w"]).unwrap();
        let Cmd::Stack { action: StackCmd::Gate { peer, .. } } = cli.cmd else { panic!() };
        assert_eq!(peer, ["calcpeer=data/worktrees/peers/calcpeer/w"]);
    }

    #[test]
    fn a_gate_peer_worktree_must_be_a_directory() {
        let tmp = tempfile::tempdir().unwrap();
        profile::test_bundle(tmp.path(), "{}\n", "aym: {vcs: local, stack: {compose: c.yml, service: app}}\npr: {vcs: local, stack: {compose: c.yml, service: app}}\n");
        let p = profile::load(tmp.path(), "t").unwrap();
        let file = tmp.path().join("not-a-dir");
        std::fs::write(&file, "x").unwrap();
        let e = gate_peers(&p, "aym", &[format!("pr={}", file.display())]).unwrap_err().to_string();
        assert!(e.contains("peer pr") && e.contains("is not a directory"), "{e}");
        let dir = tmp.path().join("wt");
        std::fs::create_dir(&dir).unwrap();
        let t = gate_peers(&p, "aym", &[format!("pr={}", dir.display())]).unwrap();
        assert_eq!(t[0].wt, std::fs::canonicalize(&dir).unwrap());
    }

    #[test]
    fn start_peers_are_validated_at_start() {
        let tmp = tempfile::tempdir().unwrap();
        profile::test_bundle(tmp.path(), "{}\n", "aym: {vcs: local, stack: {compose: c.yml, service: app}}\npr: {vcs: local, stack: {compose: c.yml, service: app}}\n");
        let p = profile::load(tmp.path(), "t").unwrap();
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let err = |v: &[&str]| start_peers(&p, &s(v), false, false).unwrap_err().to_string();
        assert!(err(&["nope"]).contains("not a configured repository"));
        assert!(err(&["pr", "pr@x"]).contains("listed twice"));
        assert!(err(&["@x"]).contains("invalid peer"));
        assert_eq!(start_peers(&p, &s(&["pr"]), false, false).unwrap().unwrap().len(), 1);
        assert_eq!(start_peers(&p, &[], true, false).unwrap(), Some(vec![]));
        assert_eq!(start_peers(&p, &[], false, false).unwrap(), None);
        // `:rw` needs a team package (P12); a plain peer doesn't.
        assert!(start_peers(&p, &s(&["pr:rw"]), false, false).unwrap().unwrap()[0].rw);
        let e = start_peers(&p, &s(&["pr@x:rw"]), false, true).unwrap_err().to_string();
        assert_eq!(e, "writable peers need a team package: drop `:rw` from --peer pr");
        assert!(start_peers(&p, &s(&["pr"]), false, true).is_ok());
    }

    #[test]
    fn start_takes_peers_or_no_peers() {
        use clap::Parser;
        let cli = Cli::try_parse_from(["dat", "start", "T-1", "--peer", "pr", "--peer", "aym@feat/x"]).unwrap();
        let Cmd::Start { peer, no_peers, .. } = cli.cmd else { panic!() };
        assert_eq!((peer, no_peers), (vec!["pr".to_string(), "aym@feat/x".into()], false));
        assert!(Cli::try_parse_from(["dat", "start", "T-1", "--peer", "pr", "--no-peers"]).is_err());
        assert!(Cli::try_parse_from(["dat", "start", "T-1", "--peer", "pr:rw", "--no-peers"]).is_err(), "`:rw` with --no-peers");
    }

    #[test]
    fn connector_commands_run_on_the_worker() {
        use clap::Parser;
        for argv in [&["dat", "--root", "/w", "worker", "connector", "relay", "init", "wss://r"][..], &["dat", "--root", "/w", "worker", "connector", "relay", "show"], &["dat", "--root", "/w", "worker", "pair", "--replace", "--direct", "10.0.0.2:7790"]] {
            let cli = Cli::try_parse_from(argv).unwrap();
            let Cmd::Worker { action } = &cli.cmd else { panic!() };
            assert!(action.on_worker(), "{argv:?}");
        }
    }

    #[test]
    fn e2e_op_is_a_hidden_laptop_command() {
        use clap::{CommandFactory, Parser};
        let cli = Cli::try_parse_from(["dat", "worker", "e2e-op", "w", "e1", "60"]).unwrap();
        let Cmd::Worker { action } = &cli.cmd else { panic!() };
        assert!(matches!(action, WorkerCmd::E2eOp { secs: 60, .. }) && !action.on_worker());
        let cmd = Cli::command();
        let worker = cmd.find_subcommand("worker").unwrap();
        assert!(worker.find_subcommand("e2e-op").unwrap().is_hide_set());
        if !worker::e2e::hooks() {
            assert!(worker::e2e::refuse_without_hooks().unwrap_err().to_string().contains("built without DAT_E2E_HOOKS"));
        }
    }

    #[test]
    fn the_git_pipe_answers_to_its_old_name() {
        use clap::Parser;
        for name in ["git-pipe", "relay"] {
            let cli = Cli::try_parse_from(["dat", "worker", name, "--socket", "/s", "--id", "t"]).unwrap();
            assert!(matches!(cli.cmd, Cmd::Worker { action: WorkerCmd::GitPipe { .. } }), "{name}");
        }
    }

    #[test]
    fn every_start_takes_on() {
        for argv in [
            &["dat", "start", "T-1", "--on", "desk"][..],
            &["dat", "start-chat", "--summary", "s", "--on", "local"],
            &["dat", "review", "calc", "7", "--on", "desk"],
        ] {
            Cli::try_parse_from(argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
        }
        let cli = Cli::try_parse_from(["dat", "hosts", "--json", "--repo", "calc", "--review"]).unwrap();
        assert!(matches!(cli.cmd, Cmd::Hosts { json: true, repo: Some(ref r), review: true } if r == "calc"));
    }

    #[test]
    fn worker_add_takes_one_of_ssh_pair_and_update_endpoints() {
        use clap::Parser;
        let add = |argv: &[&str]| Cli::try_parse_from([&["dat", "worker", "add", "desk"][..], argv].concat());
        let cli = add(&["--pair", "X", "--json", "--replace-key"]).unwrap();
        assert!(matches!(cli.cmd, Cmd::Worker { action: WorkerCmd::Add { pair: Some(ref p), json: true, replace_key: true, ssh: None, .. } } if p == "X"));
        let cli = add(&["--pair", "-"]).unwrap();
        assert!(matches!(cli.cmd, Cmd::Worker { action: WorkerCmd::Add { pair: Some(ref p), .. } } if p == "-"));
        let cli = add(&["--update-endpoints", "X"]).unwrap();
        assert!(matches!(cli.cmd, Cmd::Worker { action: WorkerCmd::Add { update_endpoints: Some(ref c), pair: None, .. } } if c == "X"));
        let cli = add(&["--ssh", "u@h", "--worker-root", "~/w", "--jobs", "2"]).unwrap();
        assert!(matches!(cli.cmd, Cmd::Worker { action: WorkerCmd::Add { ssh: Some(_), worker_root: Some(_), jobs: 2, .. } }));
        assert!(add(&["--pair", "X", "--ssh", "u@h"]).is_err(), "--pair with --ssh");
        assert!(add(&["--pair", "X", "--update-endpoints", "Y"]).is_err());
        assert!(add(&["--ssh", "u@h"]).is_err(), "--ssh still needs --worker-root");
        assert!(add(&["--pair", "X", "--worker-root", "/w"]).is_err(), "the root comes from pairing");
        assert!(add(&[]).is_err(), "one of the three");
        assert!(add(&["--ssh", "u@h", "--worker-root", "~/w", "--json"]).is_err(), "--json goes with --pair");
        assert!(add(&["--update-endpoints", "X", "--jobs", "2"]).is_err());
    }

    #[test]
    fn move_takes_a_key_and_a_host() {
        let cli = Cli::try_parse_from(["dat", "move", "T-1", "--on", "local"]).unwrap();
        assert!(matches!(cli.cmd, Cmd::Move { ref key, ref on } if key == "T-1" && on == "local"));
        assert!(Cli::try_parse_from(["dat", "move", "T-1"]).is_err(), "--on is required");
    }

    #[test]
    fn mcp_login_origins_only_flag() {
        let cli = Cli::try_parse_from(["dat", "mcp", "login", "aym", "--origins-only"]).unwrap();
        assert!(matches!(cli.cmd, Cmd::Mcp { cmd: McpCmd::Login { origins_only: true, yes_origins: None, .. } }));
        let cli = Cli::try_parse_from(["dat", "mcp", "login", "aym", "--yes-origins", "a,b"]).unwrap();
        assert!(matches!(cli.cmd, Cmd::Mcp { cmd: McpCmd::Login { origins_only: false, yes_origins: Some(v), .. } } if v == ["a", "b"]));
    }
}
