use super::*;
use crate::config::Workspace;

mod command;
mod launch;
mod network;

fn agent(mode: &str, readonly: &[&str], writable: &[&str]) -> Agent {
    Agent {
        role: "implementer".into(),
        image: "dat/agent-base".into(),
        model: "sonnet".into(),
        prompt: "p.md".into(),
        tools: vec!["Read".into(), "Edit".into()],
        workspace: Workspace {
            mode: mode.into(),
            readonly: readonly.iter().map(|s| s.to_string().into()).collect(),
            writable: writable.iter().map(|s| s.to_string().into()).collect(),
        },
        egress: vec![],
        timeout_secs: 60,
        max_turns: 10,
        output_schema: "s.json".into(),
        subagents: false,
        mcp: vec![], prefetch: None, mcp_max_calls: 30,
    }
}
