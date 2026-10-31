//! dat-remote: protocol and client for controlling the host from a phone.
//! The host side lives behind the `server` feature.

pub mod client;
pub mod frames;
#[cfg(unix)]
pub mod local;
pub mod msg;
pub mod noise;
pub mod pair;
pub mod remote;
#[cfg(test)]
pub(crate) mod testlink;
pub mod wire;
pub mod ws;

/// WebSocket path; the `v1` is the protocol major version.
pub const PROTOCOL_PATH: &str = "/v1";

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
    "start_review",
    "stop_action",
    "packages",
    "app_packages",
    "cached",
    "log_ui_error",
];

#[cfg(feature = "server")]
pub mod server;
