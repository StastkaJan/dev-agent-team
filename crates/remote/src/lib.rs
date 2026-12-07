//! dat-remote: protocol and client for controlling the host from a phone.
//! The host side lives behind the `server` feature.

pub mod client;
pub mod endpoint;
pub mod frames;
#[cfg(unix)]
pub mod local;
pub mod msg;
pub mod noise;
pub mod pair;
pub mod remote;
pub mod room;
#[cfg(test)]
pub(crate) mod testlink;
pub mod wire;
pub mod ws;

/// WebSocket path; the `v1` is the protocol major version.
pub const PROTOCOL_PATH: &str = "/v1";

/// The request header carrying the host's relay secret on its relay sockets (never the path:
/// proxies log request lines).
pub const RELAY_SECRET_HEADER: &str = "X-Dat-Relay-Secret";

/// The most characters of one `log_ui_error` report that reach the host's log; the phone
/// clips before sending, the host again on receipt.
pub const MAX_UI_ERROR: usize = 4000;

/// Commands a paired phone may call; everything else is "not allowed remotely".
pub const REMOTE_COMMANDS: &[&str] = &[
    "inbox",
    "answer",
    "issues",
    "creds",
    "issue_detail",
    "job",
    "review",
    "submit_review",
    "findings",
    "review_requests",
    "review_preview",
    "submit_pr_review",
    "start_review",
    "hosts",
    "connections",
    "move_run",
    "stop_action",
    "packages",
    "app_packages",
    "cached",
    "log_ui_error",
];

/// Host terminal calls (tmux sessions and their PTY attachments).
pub const TERM_COMMANDS: &[&str] = &[
    "term_roots",
    "term_list",
    "term_creds",
    "term_new",
    "term_kill",
    "term_attach",
    "term_resize",
    "term_detach",
];

/// A call a remote peer may make.
pub fn allowed(call: &str) -> bool {
    REMOTE_COMMANDS.contains(&call) || TERM_COMMANDS.contains(&call)
}

#[cfg(feature = "server")]
pub mod server;
