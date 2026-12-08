use super::*;

#[derive(Parser)]
#[command(name = "dat", version, about = "dev-agent-team orchestrator")]
pub(super) struct Cli {
    /// Bundle root (.env, config/, prompts/, schemas/, data/). Default: ~/.local/share/dev-agent-team
    /// for a deb/rpm install, else the current directory if it is one, else the checkout
    /// this binary was built in.
    #[arg(long, env = "DAT_ROOT", global = true)]
    pub(super) root: Option<PathBuf>,
    #[command(subcommand)]
    pub(super) cmd: Cmd,
}

#[derive(Subcommand)]
pub(super) enum Cmd {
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
pub(super) enum BaselineCmd {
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
pub(super) enum StackCmd {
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
pub(super) enum WorkerCmd {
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
pub(super) enum UpdateCmd {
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
pub(super) enum ConnectorCmd {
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
pub(super) enum ControllersCmd {
    /// Revoke a laptop: close its connections and cancel its running ops.
    Rm {
        name: String,
        /// Leave its running ops to end (or be abandoned after 24 h).
        #[arg(long)]
        keep_ops: bool,
    },
}

#[derive(Subcommand)]
pub(super) enum ConnectorRelayCmd {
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
pub(super) enum OrgCmd {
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
pub(super) enum OrgTokenCmd {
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
pub(super) enum RemoteCmd {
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
pub(super) enum DevicesCmd {
    /// Revoke a paired phone.
    Rm { name: String },
}

#[derive(Subcommand)]
pub(super) enum RelayCmd {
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
pub(super) enum KnowledgeCmd {
    /// Clone or fast-forward the catalogue (with its tags).
    Sync,
    /// Catalogue, assets by kind, and whether each executable asset in `apply` is signed.
    Status,
    /// Serve search_assets, get_asset and search_code over MCP for the gateway (token: MCP_KNOWLEDGE_TOKEN).
    Serve,
}

#[derive(Subcommand)]
pub(super) enum McpCmd {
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
    pub(super) fn on_worker(&self) -> bool {
        matches!(self, WorkerCmd::Daemon | WorkerCmd::Rpc | WorkerCmd::GitPipe { .. } | WorkerCmd::SetupImage { .. } | WorkerCmd::SetupLabels | WorkerCmd::Connector { .. } | WorkerCmd::Pair { .. } | WorkerCmd::Controllers { .. }
            | WorkerCmd::Setup { local: true, .. } | WorkerCmd::Update { .. })
    }
}

/// `dat stack gate --peer <repo>=<worktree>`: configured compose repos, canonical worktrees.
pub(super) fn gate_peers(profile: &profile::Profile, primary: &str, peer: &[String]) -> Result<Vec<stack::PeerTarget>> {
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
pub(super) fn start_peers(profile: &profile::Profile, peer: &[String], no_peers: bool, light: bool) -> Result<Option<Vec<peers::PeerArg>>> {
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
pub(super) fn placement(choice: &host::HostChoice) -> String {
    match choice {
        host::HostChoice::Default => String::new(),
        host::HostChoice::Explicit(host::Host::Local) => " on this machine".into(),
        host::HostChoice::Explicit(host::Host::Worker(w)) => format!(" on {w}"),
    }
}

#[cfg(test)]
mod tests;
