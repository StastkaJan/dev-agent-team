//! What changed in the inbox since the last poll; the desktop notifies, `dat remote` broadcasts.

use crate::{open_inbox, Host, InboxItem};
use std::collections::HashSet;

#[derive(Default)]
pub struct InboxWatch { seen: Option<HashSet<String>> }

pub struct InboxPoll {
    /// Open items of the features this install has on (coding → issues, reviews → reviews).
    pub open: Vec<InboxItem>,
    /// Items that weren't open last poll; empty on the first poll.
    pub new: Vec<InboxItem>,
    /// First successful poll (show one summary instead of a burst for the backlog).
    pub first: bool,
    /// The set of open ids differs from last poll (always true on the first poll).
    pub changed: bool,
}

impl InboxWatch {
    pub async fn poll(&mut self, host: &Host) -> Result<InboxPoll, String> {
        let features = host.app_packages().await?;
        let coding = features["coding"].as_bool() == Some(true);
        let reviews = features["reviews"].as_bool() == Some(true);
        let mut open = open_inbox(&host.open()?).map_err(|e| e.to_string())?;
        let visible: HashSet<String> = host.issues().unwrap_or_default().into_iter()
            .filter(|issue| if issue.kind == "review" { reviews } else { coding })
            .map(|issue| issue.key).collect();
        open.retain(|item| visible.contains(&item.issue));
        let ids: HashSet<String> = open.iter().map(|i| i.id.clone()).collect();
        let new = match &self.seen {
            Some(old) => open.iter().filter(|i| !old.contains(&i.id)).cloned().collect(),
            None => vec![],
        };
        let poll = InboxPoll { first: self.seen.is_none(), changed: self.seen.as_ref() != Some(&ids), open, new };
        self.seen = Some(ids);
        Ok(poll)
    }
}

pub fn hint(kind: &str) -> &'static str {
    match kind {
        "plan_review" => "Plan ready: approve or correct",
        "local_review" => "Code ready: review it before the PR",
        "needs_info" => "Questions before work can start",
        "escalation" => "Agents are stuck and need direction",
        "pr_ready" => "PR is ready for your review",
        "pr_review" => "Review drafted: check and submit",
        _ => "Open the inbox",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TestHost;

    #[tokio::test]
    async fn polls_report_new_items_of_enabled_features() {
        let t = TestHost::new();
        t.fake_dat(r#"echo '{"coding":true,"reviews":false}'"#);
        t.sql(r#"INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES
                   ('T-1', 'NEEDS_INFO', 1, 1, '{}'), ('R-1', 'PR_REVIEW', 1, 1, '{"review":{}}');
                 INSERT INTO inbox (id, team_id, kind, title, body_json, state, created_at) VALUES
                   ('a', 'T-1', 'needs_info', 'A', '{}', 'open', 1), ('r', 'R-1', 'pr_review', 'R', '{}', 'open', 1);"#);
        let mut w = InboxWatch::default();
        let p = w.poll(&t.host).await.unwrap();
        assert_eq!((p.first, p.changed, p.open.len(), p.new.len()), (true, true, 1, 0));
        let p = w.poll(&t.host).await.unwrap();
        assert_eq!((p.first, p.changed, p.new.len()), (false, false, 0));
        t.sql("INSERT INTO inbox (id, team_id, kind, title, body_json, state, created_at) VALUES ('b', 'T-1', 'escalation', 'B', '{}', 'open', 2)");
        let p = w.poll(&t.host).await.unwrap();
        assert_eq!((p.changed, p.new.len(), p.new[0].id.as_str(), hint(&p.new[0].kind)), (true, 1, "b", "Agents are stuck and need direction"));
        t.fake_dat("exit 1");
        assert!(w.poll(&t.host).await.is_err());
    }
}
