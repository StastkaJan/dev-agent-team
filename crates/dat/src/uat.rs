//! The browser check's config and the code-owned rules around it (ADR 0030): which testing URL
//! is trusted, which pages a job may open and with what, which hosts it may reach.
use crate::tracker::Comment;
use serde::Deserialize;
use serde_json::Value;

/// A repo's `uat:` block (profile only, never the worktree). Unknown keys are ignored, so older
/// blocks (`deploy`, `retry_when_comment`) still parse.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Uat {
    pub deploy: Option<String>,
    pub testing_url: Option<TestingUrl>,
    /// Hosts a testing URL may point at.
    pub hosts: Vec<String>,
    /// A skill in the repo's `.claude/skills` on the base branch.
    pub skill: Option<String>,
    /// Appended by code to every page URL; `{serve_at}` is replaced.
    pub debug_param: Option<String>,
    /// A JS expression; `false` (or no answer) makes the page "not run", never a pass.
    pub debug_check: Option<String>,
    pub block_hosts: Vec<String>,
    pub allow_hosts: Vec<String>,
    /// `issue`, `review`; default `[issue]`.
    pub tracks: Vec<String>,
    /// Seconds to wait for a testing URL on the review track (default 30 min).
    pub wait: Option<u64>,
    pub local: Option<Local>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct TestingUrl {
    pub pr_comment: PrComment,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct PrComment {
    pub marker: String,
    pub url_regex: String,
    /// The CI bot's account: only its comment counts.
    pub author: Option<String>,
    /// A PR body without this section skips the review-track check at once.
    pub requires_section: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Local {
    pub build: Option<String>,
    pub serve_at: String,
    pub page_hosts: Vec<String>,
    pub rewrite: Vec<Value>,
}

pub const DEFAULT_WAIT_SECS: u64 = 1800;

/// `None` for `none` or no block; an error for a block the check can't use.
pub fn parse(v: &Value) -> anyhow::Result<Option<Uat>> {
    if v.is_null() || v.as_str() == Some("none") {
        return Ok(None);
    }
    let u: Uat = serde_json::from_value(v.clone()).map_err(|e| anyhow::anyhow!("uat: {e}"))?;
    anyhow::ensure!(u.testing_url.is_some() || u.local.is_some(),
        "uat: needs `testing_url` or `local` (or `uat: none`)");
    if let Some(t) = &u.testing_url {
        regex::Regex::new(&t.pr_comment.url_regex).map_err(|e| anyhow::anyhow!("uat.testing_url.pr_comment.url_regex: {e}"))?;
    }
    for t in &u.tracks {
        anyhow::ensure!(t == "issue" || t == "review", "uat.tracks: {t:?} is not `issue` or `review`");
    }
    Ok(Some(u))
}

impl Uat {
    pub fn on_track(&self, track: &str) -> bool {
        if self.tracks.is_empty() { track == "issue" } else { self.tracks.iter().any(|t| t == track) }
    }

    pub fn wait_secs(&self) -> u64 {
        self.wait.unwrap_or(DEFAULT_WAIT_SECS)
    }

    /// The testing URL from the CI bot's comment (the newest that matches), its host on `hosts`.
    /// `Err` is why there is none, for "browser check not run: …".
    pub fn testing_url(&self, comments: &[Comment]) -> Result<String, String> {
        let Some(t) = &self.testing_url else { return Err("no uat.testing_url".into()) };
        let c = &t.pr_comment;
        let Some(author) = c.author.as_deref().filter(|a| !a.is_empty()) else {
            return Err("uat.testing_url.pr_comment.author is not set: no comment is trusted".into());
        };
        let re = regex::Regex::new(&c.url_regex).map_err(|e| e.to_string())?;
        let found = comments.iter().rev()
            .filter(|k| k.author == author && k.body.contains(&c.marker))
            .find_map(|k| re.find(&k.body).map(|m| m.as_str().to_string()));
        let Some(url) = found else { return Err(format!("no testing URL from {author} yet")) };
        match host(&url) {
            Some(h) if self.hosts.iter().any(|x| x.eq_ignore_ascii_case(&h)) => Ok(url),
            Some(h) => Err(format!("testing URL host {h} is not on uat.hosts")),
            None => Err("testing URL has no host".into()),
        }
    }

    /// Every page URL with `debug_param` appended, before the first request.
    pub fn with_debug(&self, page: &str) -> String {
        let Some(p) = self.debug_param.as_deref().filter(|p| !p.is_empty()) else { return page.to_string() };
        let serve_at = self.local.as_ref().map(|l| l.serve_at.as_str()).unwrap_or_default();
        let p = p.replace("{serve_at}", serve_at);
        let (base, frag) = page.split_once('#').map_or((page, None), |(b, f)| (b, Some(f)));
        let sep = if base.contains('?') { '&' } else { '?' };
        let mut out = format!("{base}{sep}{}", encode_param(&p));
        if let Some(f) = frag { out.push('#'); out.push_str(f); }
        out
    }

    /// The hosts a job may reach: the pages' hosts plus `allow_hosts`, minus `block_hosts`.
    pub fn egress(&self, pages: &[String]) -> Vec<String> {
        let mut hosts: Vec<String> = pages.iter().filter_map(|p| host(p)).chain(self.allow_hosts.iter().cloned()).collect();
        hosts.retain(|h| !self.block_hosts.iter().any(|b| b.eq_ignore_ascii_case(h)));
        hosts.sort();
        hosts.dedup();
        hosts
    }
}

/// `name=value`: the value percent-encoded (it is JSON in Caroda's case), the name kept.
fn encode_param(p: &str) -> String {
    let (name, value) = p.split_once('=').unwrap_or((p, ""));
    let enc: String = value.bytes().map(|b| match b {
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
        _ => format!("%{b:02X}"),
    }).collect();
    format!("{name}={enc}")
}

/// A URL's host, lowercase; `None` when it isn't http(s).
pub fn host(url: &str) -> Option<String> {
    let u = reqwest::Url::parse(url).ok().filter(|u| matches!(u.scheme(), "http" | "https"))?;
    u.host_str().map(str::to_lowercase)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn comment(author: &str, body: &str) -> Comment {
        serde_json::from_value(json!({"by_me": false, "author": author, "body": body})).unwrap()
    }

    fn cfg() -> Uat {
        parse(&json!({
            "testing_url": {"pr_comment": {"marker": "Use the following links for testing:",
                "url_regex": "https?://\\S+carodaCustomParams\\S*", "author": "ci-bot", "requires_section": "## Sample URLs"}},
            "hosts": ["showcase.caroda.io"], "debug_param": "carodaDebug={\"debugIntegrationUriBase\":\"{serve_at}\"}",
            "block_hosts": ["data.caroda.io"], "allow_hosts": ["ads.caroda.io", "data.caroda.io"],
            "local": {"serve_at": "https://uat-local.invalid/", "page_hosts": ["showcase.caroda.io"]},
            "tracks": ["issue", "review"]})).unwrap().unwrap()
    }

    #[test]
    fn a_block_needs_a_testing_url_or_local_and_none_is_none() {
        assert_eq!(parse(&json!("none")).unwrap(), None);
        assert_eq!(parse(&Value::Null).unwrap(), None);
        assert!(parse(&json!({"deploy": "pr_pipeline"})).unwrap_err().to_string().contains("needs `testing_url` or `local`"));
        assert!(parse(&json!({"local": {"serve_at": "x"}, "tracks": ["nightly"]})).is_err());
        // The r2b2 profile's existing block still parses.
        let old = parse(&json!({"deploy": "pr_pipeline", "testing_url": {"pr_comment": {"marker": "Preview environment is live",
            "url_regex": "https://test-\\d+-buy\\.r2b2\\.io/\\S*"}}, "retry_when_comment": "No free preview slot"})).unwrap().unwrap();
        assert!(old.on_track("issue") && !old.on_track("review"));
    }

    #[test]
    fn only_the_ci_bots_url_on_an_allowed_host_is_trusted() {
        let u = cfg();
        let good = "Use the following links for testing: https://showcase.caroda.io/p?carodaCustomParams=1";
        assert_eq!(u.testing_url(&[comment("ci-bot", good)]).unwrap(), "https://showcase.caroda.io/p?carodaCustomParams=1");
        assert_eq!(u.testing_url(&[comment("someone", good)]).unwrap_err(), "no testing URL from ci-bot yet");
        let elsewhere = "Use the following links for testing: https://evil.example/p?carodaCustomParams=1";
        assert!(u.testing_url(&[comment("ci-bot", elsewhere)]).unwrap_err().contains("not on uat.hosts"));
        let mut no_author = u.clone();
        no_author.testing_url.as_mut().unwrap().pr_comment.author = None;
        assert!(no_author.testing_url(&[comment("ci-bot", good)]).unwrap_err().contains("author is not set"));
    }

    #[test]
    fn pages_get_the_debug_param_and_egress_never_has_a_blocked_host() {
        let u = cfg();
        assert_eq!(u.with_debug("https://showcase.caroda.io/p?x=1#top"),
            "https://showcase.caroda.io/p?x=1&carodaDebug=%7B%22debugIntegrationUriBase%22%3A%22https%3A%2F%2Fuat-local.invalid%2F%22%7D#top");
        assert_eq!(u.egress(&["https://showcase.caroda.io/p".into()]), ["ads.caroda.io", "showcase.caroda.io"]);
    }
}
