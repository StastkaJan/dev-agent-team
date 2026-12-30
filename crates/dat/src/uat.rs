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
    /// Hosts a testing URL may point at; `*`: any host in the CI bot's comment (its links come
    /// from the PR's Sample URLs, which point at a different publisher each time).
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
    /// The build output directory, relative to the worktree (default `dist`).
    pub output: Option<String>,
}

impl Local {
    pub fn output_dir(&self) -> &str {
        self.output.as_deref().filter(|o| !o.is_empty()).unwrap_or("dist")
    }

    /// The URLs listed under a `## Sample URLs` heading in any of `texts`, kept only on
    /// `page_hosts` (hosts come from the profile, never from the spec).
    pub fn pages<'a>(&self, texts: impl IntoIterator<Item = &'a str>) -> Vec<String> {
        let url = regex::Regex::new(r#"https?://[^\s)<>\]`'"]+"#).expect("valid");
        let mut out: Vec<String> = vec![];
        for t in texts {
            let mut on = false;
            for line in t.lines() {
                let l = line.trim();
                if l.starts_with('#') { on = l.trim_start_matches('#').trim().eq_ignore_ascii_case("sample urls"); continue; }
                if !on { continue; }
                for m in url.find_iter(l) {
                    let u = m.as_str().trim_end_matches(['.', ',', ';']).to_string();
                    if host(&u).is_some_and(|h| self.page_hosts.iter().any(|p| p.eq_ignore_ascii_case(&h))) && !out.contains(&u) {
                        out.push(u);
                    }
                }
            }
        }
        out
    }
}

/// Every string in `v`, one per line: a plan's text, for `Local::pages`.
pub fn strings(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(strings).collect::<Vec<_>>().join("\n"),
        Value::Object(o) => o.values().map(strings).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

/// A digest of every file's path and bytes under `dir`; `None` when it isn't a directory.
pub fn dir_hash(dir: &std::path::Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    if !dir.is_dir() { return None; }
    let mut files = vec![];
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).ok()?.flatten() {
            let p = e.path();
            match e.file_type() {
                Ok(t) if t.is_dir() => stack.push(p),
                Ok(t) if t.is_file() => files.push(p),
                _ => {}
            }
        }
    }
    files.sort();
    let mut h = Sha256::new();
    for f in files {
        h.update(f.strip_prefix(dir).ok()?.to_string_lossy().as_bytes());
        h.update([0]);
        h.update(std::fs::read(&f).ok()?);
        h.update([0]);
    }
    Some(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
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

    /// The testing URLs from the CI bot's newest matching comment, each host on `hosts` (others
    /// dropped). `Err` is why there are none, for "browser check not run: …".
    pub fn testing_urls(&self, comments: &[Comment]) -> Result<Vec<String>, String> {
        let first = self.testing_url(comments)?;
        let c = &self.testing_url.as_ref().expect("checked").pr_comment;
        let re = regex::Regex::new(&c.url_regex).map_err(|e| e.to_string())?;
        let body = comments.iter().rev().find(|k| Some(k.author.as_str()) == c.author.as_deref() && k.body.contains(&c.marker))
            .map(|k| k.body.as_str()).unwrap_or_default();
        let mut urls: Vec<String> = re.find_iter(body).map(|m| m.as_str().to_string())
            .filter(|u| host(u).is_some_and(|h| self.host_ok(&h))).collect();
        urls.dedup();
        if urls.is_empty() { urls.push(first); }
        Ok(urls)
    }

    /// The first trusted testing URL; `Err` is why there is none.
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
            Some(h) if self.host_ok(&h) => Ok(url),
            Some(h) => Err(format!("testing URL host {h} is not on uat.hosts")),
            None => Err("testing URL has no host".into()),
        }
    }

    fn host_ok(&self, h: &str) -> bool {
        self.hosts.iter().any(|x| x == "*" || x.eq_ignore_ascii_case(h))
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

    /// The browser's config (`browser.mjs`): the pages it may open (`shown`, with the debug param),
    /// the hosts it may reach, and in `local` mode what it serves from the build output.
    pub fn browser(&self, shown: &[String], pages: &[String], built: Option<&str>) -> Value {
        let local = self.local.as_ref().filter(|_| built.is_some());
        serde_json::json!({
            "pages": shown, "hosts": self.egress(pages), "block_hosts": self.block_hosts,
            "debug_check": self.debug_check, "built": built,
            "serve_at": local.map(|l| l.serve_at.as_str()).filter(|s| !s.is_empty()),
            "rewrite": local.map(|l| l.rewrite.clone()).unwrap_or_default(),
        })
    }

    /// The ticket's site for the roles that write code (ADR 0040): `testing_url` and every URL in
    /// `texts` (the ticket's summary and description) whose host passes `hosts` and isn't blocked.
    pub fn site_pages<'a>(&self, testing_url: Option<&str>, texts: impl IntoIterator<Item = &'a str>) -> Vec<String> {
        let url = regex::Regex::new(r#"https?://[^\s)<>\]|`'"]+"#).expect("valid");
        let found: Vec<String> = texts.into_iter()
            .flat_map(|t| url.find_iter(t).map(|m| m.as_str().trim_end_matches(['.', ',', ';']).to_string()).collect::<Vec<_>>())
            .collect();
        let mut out: Vec<String> = vec![];
        for u in testing_url.map(str::to_string).into_iter().chain(found) {
            let ok = host(&u).is_some_and(|h| self.host_ok(&h) && !self.block_hosts.iter().any(|b| b.eq_ignore_ascii_case(&h)));
            if ok && !out.contains(&u) {
                out.push(u);
            }
        }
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

/// A `uat` job's output, judged by code (ADR 0030). A page ran only when the agent says so and the
/// browser itself (`_checks`, written by `browser.mjs`, attached by the runner) saw it load with
/// `debug_check` true; other pages' findings are dropped; no page that ran = "not run". The rest
/// become review candidates (they have no file: the member reads them beside the diff).
pub fn judge(out: &Value) -> (Vec<Value>, Option<String>) {
    let pages = out["payload"]["pages"].as_array().cloned().unwrap_or_default();
    let checks = out["_checks"].as_array().cloned().unwrap_or_default();
    let confirmed = |url: &str| checks.iter().any(|c| c["page"].as_str() == Some(url) && c["debug_ok"] == true);
    let ran: Vec<&str> = pages.iter().filter(|p| p["ran"] == true).filter_map(|p| p["url"].as_str()).filter(|u| confirmed(u)).collect();
    if ran.is_empty() {
        let loaded = checks.iter().any(|c| !c["page"].is_null());
        let why = pages.iter().filter_map(|p| p["note"].as_str()).find(|n| !n.is_empty()).map(str::to_string)
            .unwrap_or_else(|| if loaded { "debug mode was not confirmed on any page (debug_check not true)".into() }
                else { "no listed page loaded in the browser".into() });
        return (vec![], Some(why));
    }
    let findings = out["payload"]["findings"].as_array().cloned().unwrap_or_default().into_iter()
        .filter(|f| f["url"].as_str().is_some_and(|u| ran.contains(&u)))
        .map(|f| serde_json::json!({
            "claim": format!("{}: expected {}, observed {}", f["check"].as_str().unwrap_or("check"),
                f["expected"].as_str().unwrap_or("?"), f["observed"].as_str().unwrap_or("?")),
            "file": "", "line": null, "source": "uat",
            "severity": match f["severity"].as_str() { Some("blocker") => "blocker", Some("major") => "major", _ => "nit" },
            "evidence": format!("browser check on {}{}{}", f["url"].as_str().unwrap_or("?"),
                f["screenshot"].as_str().filter(|s| !s.is_empty()).map(|s| format!("; screenshot {s}")).unwrap_or_default(),
                f["console"].as_str().filter(|s| !s.is_empty()).map(|s| format!("; console {s}")).unwrap_or_default()),
            "suggestion": "",
        })).collect();
    (findings, None)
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
            "hosts": ["showcase.example.com"], "debug_param": "carodaDebug={\"debugIntegrationUriBase\":\"{serve_at}\"}",
            "block_hosts": ["data.example.com"], "allow_hosts": ["ads.example.com", "data.example.com"],
            "local": {"serve_at": "https://uat-local.invalid/", "page_hosts": ["showcase.example.com"]},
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
            "url_regex": "https://test-\\d+-buy\\.example\\.com/\\S*"}}, "retry_when_comment": "No free preview slot"})).unwrap().unwrap();
        assert!(old.on_track("issue") && !old.on_track("review"));
    }

    #[test]
    fn only_the_ci_bots_url_on_an_allowed_host_is_trusted() {
        let u = cfg();
        let good = "Use the following links for testing: https://showcase.example.com/p?carodaCustomParams=1";
        assert_eq!(u.testing_url(&[comment("ci-bot", good)]).unwrap(), "https://showcase.example.com/p?carodaCustomParams=1");
        assert_eq!(u.testing_url(&[comment("someone", good)]).unwrap_err(), "no testing URL from ci-bot yet");
        let elsewhere = "Use the following links for testing: https://evil.example/p?carodaCustomParams=1";
        assert!(u.testing_url(&[comment("ci-bot", elsewhere)]).unwrap_err().contains("not on uat.hosts"));
        let mut no_author = u.clone();
        no_author.testing_url.as_mut().unwrap().pr_comment.author = None;
        assert!(no_author.testing_url(&[comment("ci-bot", good)]).unwrap_err().contains("author is not set"));
    }

    #[test]
    fn a_page_without_debug_mode_counts_as_not_run() {
        // The agent claims debug mode on both; only the browser's own record counts.
        let out = json!({"_checks": [{"page": "https://a/1", "url": "https://a/1", "debug_ok": true},
                {"page": "https://a/2", "url": "https://a/2", "debug_ok": false}], "payload": {
            "pages": [{"url": "https://a/1", "ran": true, "debug_ok": true}, {"url": "https://a/2", "ran": true, "debug_ok": true}],
            "findings": [
                {"url": "https://a/1", "check": "slot filled", "expected": "ad", "observed": "empty", "severity": "major", "screenshot": "/job/out/1.png"},
                {"url": "https://a/2", "check": "slot filled", "expected": "ad", "observed": "empty", "severity": "blocker"}]}});
        let (f, not_run) = judge(&out);
        assert_eq!((f.len(), not_run), (1, None));
        assert_eq!(f[0]["claim"], "slot filled: expected ad, observed empty");
        assert_eq!((f[0]["severity"].as_str(), f[0]["source"].as_str()), (Some("major"), Some("uat")));
        let none = json!({"_checks": [{"page": "https://a/1", "url": "https://a/1", "debug_ok": false}],
            "payload": {"pages": [{"url": "https://a/1", "ran": true}], "findings": []}});
        assert!(judge(&none).1.unwrap().contains("debug mode was not confirmed"));
        let forged = json!({"payload": {"pages": [{"url": "https://a/1", "ran": true, "debug_ok": true}], "findings": []}});
        assert_eq!(judge(&forged).1.unwrap(), "no listed page loaded in the browser");
    }

    #[test]
    fn a_star_host_trusts_any_link_of_the_ci_bots_comment_only() {
        let mut u = cfg();
        u.hosts = vec!["*".into()];
        let body = "Use the following links for testing:\n- https://news.example.com/?carodaCustomParams=1\n- https://local.example.com/a?carodaCustomParams=2";
        assert_eq!(u.testing_urls(&[comment("ci-bot", body)]).unwrap(),
            ["https://news.example.com/?carodaCustomParams=1", "https://local.example.com/a?carodaCustomParams=2"]);
        assert!(u.testing_urls(&[comment("someone", body)]).is_err(), "still only the bot's comment");
        assert!(u.egress(&["https://news.example.com/".into()]).iter().all(|h| h != "*"), "the egress lists real hosts");
    }

    #[test]
    fn every_trusted_link_of_the_comment_is_a_page() {
        let u = cfg();
        let body = "Use the following links for testing:\n- https://showcase.example.com/a?carodaCustomParams=1\n\
            - https://evil.example/b?carodaCustomParams=1\n- https://showcase.example.com/c?carodaCustomParams=2";
        assert_eq!(u.testing_urls(&[comment("ci-bot", body)]).unwrap(),
            ["https://showcase.example.com/a?carodaCustomParams=1", "https://showcase.example.com/c?carodaCustomParams=2"]);
    }

    #[test]
    fn local_pages_are_the_sample_urls_on_page_hosts_and_the_build_hash_follows_its_bytes() {
        let l = cfg().local.unwrap();
        let ticket = "Intro https://showcase.example.com/intro\n\n### Sample URLs\n- https://showcase.example.com/a.\n\
            - <https://evil.example/b>\n- https://showcase.example.com/a\n## Other\nhttps://showcase.example.com/c";
        let plan = "## Sample URLs\n* https://showcase.example.com/d";
        assert_eq!(l.pages([ticket, plan]), ["https://showcase.example.com/a", "https://showcase.example.com/d"]);
        assert_eq!(l.pages([strings(&json!({"chunks": [{"goal": plan}], "n": 1})).as_str()]), ["https://showcase.example.com/d"]);
        assert_eq!(l.output_dir(), "dist");
        let d = tempfile::tempdir().unwrap();
        assert_eq!(dir_hash(&d.path().join("missing")), None);
        std::fs::create_dir_all(d.path().join("js")).unwrap();
        std::fs::write(d.path().join("js/a.js"), "1").unwrap();
        let h1 = dir_hash(d.path()).unwrap();
        assert_eq!(dir_hash(d.path()).unwrap(), h1);
        std::fs::write(d.path().join("js/a.js"), "2").unwrap();
        assert_ne!(dir_hash(d.path()).unwrap(), h1);
    }

    #[test]
    fn pages_get_the_debug_param_and_egress_never_has_a_blocked_host() {
        let u = cfg();
        assert_eq!(u.with_debug("https://showcase.example.com/p?x=1#top"),
            "https://showcase.example.com/p?x=1&carodaDebug=%7B%22debugIntegrationUriBase%22%3A%22https%3A%2F%2Fuat-local.invalid%2F%22%7D#top");
        assert_eq!(u.egress(&["https://showcase.example.com/p".into()]), ["ads.example.com", "showcase.example.com"]);
    }

    /// ADR 0040: the implementer's site is the ticket's testing URL and the URLs it names, on `hosts` only.
    #[test]
    fn the_ticket_names_the_site_and_only_trusted_hosts_count() {
        let u = cfg();
        let desc = "Sticky covers the bar.\nWebsite: https://showcase.example.com/home.\nSee https://evil.example/x and https://showcase.example.com/a";
        assert_eq!(u.site_pages(Some("https://showcase.example.com/home"), ["Title", desc]),
            ["https://showcase.example.com/home", "https://showcase.example.com/a"]);
        assert!(u.site_pages(None, ["no links here"]).is_empty());
    }
}
