use super::*;
use crate::worker::testing::{fake_job, files_under, Client, FakeExecutor};
use super::proto::{McpCall, McpReply};
use base64::{engine::general_purpose::STANDARD as B64, Engine};

mod admin;
mod mcp;
mod principals;
mod restart;
mod sessions;
mod status;
mod transfer;
mod trust;
mod update;
mod worktrees;

async fn up(root: &Path) -> Handle {
    spawn(root, "test-worker", Arc::new(FakeExecutor), PathBuf::from("/nonexistent/dat")).await.unwrap()
}

/// A real worktree dir `key` and `gate` args for it under key `spec_key`.
fn gate_args(root: &Path, spec_key: &str, key: &str, repo_yaml: &str) -> Value {
    let wt = root.join("data/worktrees").join(key);
    std::fs::create_dir_all(&wt).unwrap();
    let repo: crate::profile::Repo = serde_yaml::from_str(repo_yaml).unwrap();
    json!({"spec": {"key": spec_key, "repo_name": "calc", "repo": repo, "wt": wt, "base_sha": null, "managed": true}, "kind": "tests"})
}

fn start(id: &str, op: &str, args: Value) -> Msg {
    Msg::Start { id: id.into(), op: op.into(), args }
}

fn key(n: u8) -> String {
    proto::key_principal(&[n; 32])
}

/// The first `Error` line, then the end of the session.
async fn refused(c: &mut Client) -> String {
    let Some(Msg::Error(e)) = c.recv().await else { panic!("expected a refusal") };
    assert_eq!(c.recv().await, None, "the session is closed after {e}");
    e
}

/// Follows op `id` (already started) until it asks for its bytes: `{key: "send"}`.
async fn files_asked_for(c: &mut Client, id: &str, key: &str) {
    c.send(&Msg::Follow { id: id.into(), from_seq: 0 }).await;
    loop {
        match c.recv().await {
            Some(Msg::Event { id: e, data, .. }) if e == id && data == json!({key: "send"}) => return,
            Some(_) => {}
            None => panic!("the daemon hung up before asking for the {key}"),
        }
    }
}
