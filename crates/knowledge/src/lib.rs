//! Knowledge server (docs/parts/knowledge.md, ADRs 0008, 0014, 0015, 0016): a git catalogue of
//! assets, a grep code index over the repos' default branches, signature checks for executable
//! assets, and the MCP server the gateway reaches it through.

pub mod catalogue;
pub mod code;
pub mod server;
pub mod signing;

use std::path::Path;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("git {args}: {stderr}")]
    Git { args: String, stderr: String },
    #[error("{path}: {msg}")]
    Manifest { path: String, msg: String },
    #[error("no asset {0}")]
    NotFound(String),
    #[error("{0} is an executable asset ({1}); the orchestrator applies it at job start, it is never fetched")]
    Executable(String, &'static str),
    #[error("{0}")]
    Invalid(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Hardened `git -C <dir> <args>` (no repo hooks or fsmonitor). `ok_codes` are exit codes that are not failures (`git grep` exits 1
/// when nothing matches).
pub(crate) fn git(dir: &Path, args: &[&str], ok_codes: &[i32]) -> Result<String> {
    let out = dat_core::git::cmd_in(dir, None)?.args(args).output()?;
    let code = out.status.code().unwrap_or(-1);
    if code != 0 && !ok_codes.contains(&code) {
        return Err(Error::Git { args: args.join(" "), stderr: String::from_utf8_lossy(&out.stderr).trim().to_string() });
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}
