//! Risk tiers of a change's hunks (ADR 0018, docs/parts/review.md "Risk tiers"), with ADR 0035's
//! structure signals: rules in code, never a model. Each hunk gets exactly one tier and the
//! reasons that put it there; `must-read` hunks must all be opened before `local_review` approves.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Tier {
    MustRead,
    Skim,
    Skip,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hunk {
    /// `file:new_start`, stable for one diff: what the approval lists as opened.
    pub id: String,
    pub file: String,
    pub new_start: u64,
    pub tier: Tier,
    pub reasons: Vec<String>,
}

/// A repo's tier settings (`review:` on its profile entry). Paths are substrings or `*` globs.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct Rules {
    pub sensitive_paths: Vec<String>,
    pub max_file_lines: usize,
    pub max_nesting: usize,
}

impl Default for Rules {
    fn default() -> Self {
        Self { sensitive_paths: vec![], max_file_lines: 1000, max_nesting: 4 }
    }
}

/// What the rules read about a file besides the diff: its length before, and its text after.
#[derive(Debug, Clone, Default)]
pub struct FileFacts {
    pub old_lines: Option<usize>,
    pub new_text: Option<String>,
}

struct Raw {
    file: String,
    new_start: u64,
    added: Vec<String>,
    removed: Vec<String>,
    /// New-side line numbers of `added`.
    added_at: Vec<u64>,
    deleted_file: bool,
}

fn parse(diff: &str) -> Vec<Raw> {
    let mut out: Vec<Raw> = vec![];
    let (mut file, mut deleted, mut n) = (String::new(), false, 0u64);
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            file = rest.rsplit_once(" b/").map(|(_, f)| f.to_string()).unwrap_or_default();
            deleted = false;
        } else if line.starts_with("deleted file mode") {
            deleted = true;
        } else if line.starts_with("+++") || line.starts_with("---") {
        } else if let Some(h) = line.strip_prefix("@@ ") {
            let new_start = h.split(' ').nth(1).and_then(|p| p.trim_start_matches('+').split(',').next()?.parse().ok()).unwrap_or(0);
            n = new_start;
            out.push(Raw { file: file.clone(), new_start, added: vec![], removed: vec![], added_at: vec![], deleted_file: deleted });
        } else if let Some(r) = out.last_mut() {
            if let Some(a) = line.strip_prefix('+') { r.added.push(a.to_string()); r.added_at.push(n); n += 1; }
            else if let Some(d) = line.strip_prefix('-') { r.removed.push(d.to_string()) }
            else if line.starts_with(' ') { n += 1; }
        }
    }
    out
}

fn base(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn glob_match(pattern: &str, path: &str) -> bool {
    if !pattern.contains('*') { return path.contains(pattern); }
    let re = format!("^{}$", regex::escape(pattern).replace(r"\*\*", ".*").replace(r"\*", "[^/]*"));
    regex::Regex::new(&re).is_ok_and(|r| r.is_match(path))
}

pub fn is_test(path: &str) -> bool {
    let p = path.to_lowercase();
    p.contains("/test/") || p.contains("/tests/") || p.starts_with("test/") || p.starts_with("tests/")
        || p.contains("__tests__") || p.contains(".test.") || p.contains(".spec.") || p.ends_with("_test.rs")
        || p.ends_with("test.php") || p.ends_with("_test.go") || base(&p).starts_with("test_")
}

/// Path rules: why the whole file's hunks are must-read, if they are.
fn path_reason(path: &str, rules: &Rules) -> Option<String> {
    let p = path.to_lowercase();
    let b = base(&p);
    if let Some(s) = rules.sensitive_paths.iter().find(|s| glob_match(s, path)) {
        return Some(format!("sensitive path ({s})"));
    }
    const SENSITIVE: &[&str] = &["auth", "secret", "crypto", "permission", "password", "credential", "token", "acl", "session"];
    if let Some(s) = SENSITIVE.iter().find(|s| p.contains(*s)) {
        return Some(format!("auth, secrets or permissions ({s} in the path)"));
    }
    const LOCKS: &[&str] = &["package-lock.json", "yarn.lock", "pnpm-lock.yaml", "composer.lock", "cargo.lock", "poetry.lock", "go.sum", "bun.lockb"];
    const MANIFESTS: &[&str] = &["package.json", "composer.json", "cargo.toml", "pyproject.toml", "go.mod", "requirements.txt", "gemfile"];
    if LOCKS.contains(&b) { return Some("lockfile (dependencies; gates execute what it pins)".into()); }
    if MANIFESTS.contains(&b) { return Some("manifest: dependencies or scripts gates execute".into()); }
    if b.starts_with("dockerfile") || b.ends_with(".dockerfile") || b.starts_with("docker-compose") || b.starts_with("compose.")
        || b == "makefile" || p.starts_with(".github/") || b == "bitbucket-pipelines.yml" || b == ".gitlab-ci.yml"
        || b.starts_with("jest.config") || b.starts_with("vitest.config") || b.starts_with("playwright.config")
        || b == "phpunit.xml" || b == "phpunit.xml.dist" || b.starts_with("karma.conf") {
        return Some("a file gates execute (build, test or CI config)".into());
    }
    if p.contains("migration") { return Some("database migration".into()); }
    if b.ends_with(".graphql") || b.ends_with(".proto") || b.starts_with("openapi") || b.starts_with("swagger")
        || p.starts_with("schemas/") || p.contains("/schemas/") {
        return Some("public API or schema file".into());
    }
    if p.starts_with(".claude/") || p.contains("/.claude/") || b == "agents.md" || b == "claude.md" || p.starts_with(".husky/")
        || p.starts_with(".githooks/") {
        return Some("agent config or hooks".into());
    }
    if b.starts_with(".eslintrc") || b.starts_with("eslint.config") || b.starts_with(".prettierrc") || b == "clippy.toml"
        || b == "rustfmt.toml" || b == ".rustfmt.toml" || b.starts_with("phpstan") || b.starts_with("tsconfig") || b == ".editorconfig"
        || b.starts_with("biome.json") || b == ".oxlintrc.json" || b.starts_with("tslint") {
        return Some("lint or format config (ADR 0024)".into());
    }
    if p.starts_with("checks/baseline/") || p.contains("eslint-suppressions") {
        return Some("guardrail baseline (ADR 0036)".into());
    }
    None
}

const SUPPRESSIONS: &[&str] = &["#[allow(", "#![allow(", "eslint-disable", "@ts-ignore", "# noqa", "phpcs:ignore", "@phpstan-ignore",
    "@psalm-suppress", "# type: ignore", "tslint:disable", "biome-ignore", "oxlint-disable"];
const SKIPS: &[&str] = &[".skip(", "it.skip", "describe.skip", "test.skip", "xit(", "xdescribe(", "#[ignore", "@disabled",
    "marktestskipped", "pytest.mark.skip", "t.skip("];
const ASSERTS: &[&str] = &["assert", "expect(", "should.", ".to_be", "->assert", "self.assert"];

fn lang(path: &str) -> Option<&'static str> {
    let ext = path.rsplit('.').next()?.to_lowercase();
    match ext.as_str() {
        "rs" => Some("rust"),
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "vue" => Some("ts"),
        _ => None,
    }
}

/// ADR 0035: a new type escape on an added line.
fn type_escape(lang: &str, line: &str) -> Option<&'static str> {
    let l = line.trim();
    if l.starts_with("//") && !l.contains("@ts-expect-error") { return None; }
    match lang {
        "ts" => {
            let any = regex::Regex::new(r"(:\s*any\b|\bas\s+any\b|<any>|any\[\])").expect("valid");
            if l.contains("as unknown as") { Some("`as unknown as`") }
            else if l.contains("@ts-expect-error") { Some("`@ts-expect-error`") }
            else if any.is_match(l) { Some("`any`") }
            else { None }
        }
        "rust" => regex::Regex::new(r"\bunsafe\b").expect("valid").is_match(l).then_some("`unsafe`"),
        _ => None,
    }
}

/// Indentation level of each line of `text` (the file's smallest indent step is one level).
fn levels(text: &str) -> Vec<usize> {
    let width = |l: &str| l.chars().take_while(|c| *c == ' ' || *c == '\t').map(|c| if c == '\t' { 4 } else { 1 }).sum::<usize>();
    let step = text.lines().filter(|l| !l.trim().is_empty()).map(width).filter(|w| *w > 0).min().unwrap_or(4).max(1);
    text.lines().map(|l| if l.trim().is_empty() { 0 } else { width(l) / step }).collect()
}

/// ADR 0035: the deepest nesting an added line sits at, counted from its enclosing function's
/// body (the nearest less-indented line before it that opens a function).
fn added_nesting(new_text: &str, new_start: u64, added: &[String]) -> usize {
    let lines: Vec<&str> = new_text.lines().collect();
    let lv = levels(new_text);
    let header = regex::Regex::new(r"(\bfn\b|\bfunction\b|=>\s*\{\s*$|^\s*(pub\s+|async\s+|static\s+|private\s+|public\s+|protected\s+)*[A-Za-z_][A-Za-z0-9_]*\s*\([^;]*\)\s*(:\s*[^{]+)?\{\s*$)").expect("valid");
    let mut deepest = 0;
    let first = new_start.saturating_sub(1) as usize;
    for (i, l) in lines.iter().enumerate().skip(first).take(added.len() * 3 + 20) {
        if !added.iter().any(|a| a == l) || l.trim().is_empty() { continue; }
        let control = |l: &str| { let w = l.trim_start().split(|c: char| !c.is_alphanumeric()).next().unwrap_or("");
            matches!(w, "if" | "for" | "while" | "switch" | "catch" | "else" | "match" | "loop" | "do" | "try") };
        let head = (0..i).rev().find(|j| lv[*j] < lv[i] && header.is_match(lines[*j]) && !control(lines[*j]));
        if let Some(h) = head {
            deepest = deepest.max(lv[i] - lv[h] - 1);
        }
    }
    deepest
}

/// Every hunk of `diff` with its tier and reasons. `facts` gives a file's length before and text
/// after (absent: those rules don't apply, and the signals say so in `unavailable`).
pub fn classify(diff: &str, rules: &Rules, facts: &BTreeMap<String, FileFacts>) -> Vec<Hunk> {
    let raws = parse(diff);
    let mut crossed: BTreeMap<String, bool> = BTreeMap::new();
    for (file, f) in facts {
        if let (Some(old), Some(new)) = (f.old_lines, f.new_text.as_ref()) {
            crossed.insert(file.clone(), old <= rules.max_file_lines && new.lines().count() > rules.max_file_lines);
        }
    }
    let mut out = vec![];
    for r in raws {
        let mut reasons: Vec<String> = vec![];
        if let Some(why) = path_reason(&r.file, rules) { reasons.push(why); }
        let test = is_test(&r.file);
        if test && r.deleted_file { reasons.push("deleted test file".into()); }
        let lower = |s: &String| s.to_lowercase();
        if test {
            let removed_asserts = r.removed.iter().map(lower).filter(|l| ASSERTS.iter().any(|a| l.contains(a))).count();
            let added_asserts = r.added.iter().map(lower).filter(|l| ASSERTS.iter().any(|a| l.contains(a))).count();
            if removed_asserts > added_asserts { reasons.push(format!("{} assert(s) removed or weakened", removed_asserts - added_asserts)); }
        }
        if r.added.iter().map(lower).any(|l| SKIPS.iter().any(|s| l.contains(s))) { reasons.push("skipped test".into()); }
        if let Some(s) = r.added.iter().find_map(|l| SUPPRESSIONS.iter().find(|s| l.contains(*s))) {
            reasons.push(format!("new lint suppression ({s})"));
        }
        if let Some(lg) = lang(&r.file) {
            if let Some(e) = r.added.iter().find_map(|l| type_escape(lg, l)) { reasons.push(format!("structure: new type escape {e}")); }
            if let Some(text) = facts.get(&r.file).and_then(|f| f.new_text.as_deref()) {
                let n = added_nesting(text, r.new_start, &r.added);
                if n > rules.max_nesting { reasons.push(format!("structure: nesting {n} deep (over {})", rules.max_nesting)); }
            }
        }
        if crossed.get(&r.file) == Some(&true) {
            reasons.push(format!("structure: file crosses {} lines", rules.max_file_lines));
        }
        let whitespace_only = !r.added.is_empty() && {
            let squash = |v: &[String]| v.iter().flat_map(|l| l.chars().filter(|c| !c.is_whitespace())).collect::<String>();
            squash(&r.added) == squash(&r.removed)
        };
        let tier = if !reasons.is_empty() { Tier::MustRead }
            else if whitespace_only { reasons.push("whitespace only (checked by diff)".into()); Tier::Skip }
            else { Tier::Skim };
        out.push(Hunk { id: format!("{}:{}", r.file, r.new_start), file: r.file, new_start: r.new_start, tier, reasons });
    }
    out
}

/// Files of `diff` whose language has no structure signals yet (ADR 0035: shown as such).
pub fn signals_unavailable(diff: &str) -> Vec<String> {
    let mut files: Vec<String> = parse(diff).into_iter().map(|r| r.file).filter(|f| lang(f).is_none() && !f.is_empty()).collect();
    files.dedup();
    files
}

/// Each hunk of `diff` as (id, file, new-side numbers of its added lines): what the trace blames.
pub fn added_lines(diff: &str) -> Vec<(String, String, Vec<u64>)> {
    parse(diff).into_iter().map(|r| (format!("{}:{}", r.file, r.new_start), r.file, r.added_at)).collect()
}

/// The `must-read` hunk ids an approval didn't open; empty = the approval may stand.
pub fn unopened<'a>(hunks: &'a [Hunk], opened: &[String]) -> Vec<&'a str> {
    hunks.iter().filter(|h| h.tier == Tier::MustRead && !opened.iter().any(|o| o == &h.id)).map(|h| h.id.as_str()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diff(file: &str, start: u64, removed: &[&str], added: &[&str]) -> String {
        let mut d = format!("diff --git a/{file} b/{file}\n--- a/{file}\n+++ b/{file}\n@@ -{start},{} +{start},{} @@\n", removed.len(), added.len());
        for r in removed { d.push_str(&format!("-{r}\n")); }
        for a in added { d.push_str(&format!("+{a}\n")); }
        d
    }

    fn tier(d: &str) -> (Tier, Vec<String>) {
        let h = classify(d, &Rules::default(), &BTreeMap::new()).remove(0);
        (h.tier, h.reasons)
    }

    #[test]
    fn rule_hits_are_must_read_with_their_reason() {
        assert_eq!(tier(&diff("yarn.lock", 1, &["a"], &["b"])).0, Tier::MustRead);
        assert!(tier(&diff("src/auth/login.ts", 3, &[], &["x()"])).1[0].contains("auth"));
        assert!(tier(&diff("test/a.test.ts", 3, &["expect(a).toBe(1)"], &["// gone"])).1.iter().any(|r| r.contains("assert(s) removed")));
        assert!(tier(&diff("src/a.ts", 3, &[], &["// eslint-disable-next-line"])).1.iter().any(|r| r.contains("suppression")));
        assert!(tier(&diff("test/a.test.ts", 3, &[], &["it.skip('x', () => {})"])).1.iter().any(|r| r == "skipped test"));
        assert!(tier(&diff("db/migrations/001.sql", 1, &[], &["ALTER TABLE x"])).1[0].contains("migration"));
        assert!(tier(&diff(".claude/skills/x/SKILL.md", 1, &[], &["do"])).1[0].contains("agent config"));
        assert!(tier(&diff("checks/baseline/no-any.txt", 1, &["a:1"], &[])).1[0].contains("baseline"));
        let custom = Rules { sensitive_paths: vec!["src/billing/**".into()], ..Default::default() };
        assert_eq!(classify(&diff("src/billing/x/pay.ts", 1, &[], &["p()"]), &custom, &BTreeMap::new())[0].tier, Tier::MustRead);
    }

    #[test]
    fn ordinary_logic_is_skim_and_whitespace_only_is_skip() {
        let (t, r) = tier(&diff("src/calc.ts", 10, &["return a+b"], &["return a + b + c"]));
        assert_eq!((t, r.len()), (Tier::Skim, 0));
        assert_eq!(tier(&diff("src/calc.ts", 10, &["return a+b"], &["  return a+b"])).0, Tier::Skip);
    }

    /// ADR 0035's confirmation: 990 → 1010 lines, a new `as any`, a new 5-deep nesting each land in
    /// must-read with their signal; a file already over the threshold does not re-trigger.
    #[test]
    fn structure_signals_put_their_hunk_in_must_read() {
        let mut facts = BTreeMap::new();
        let long = "x\n".repeat(1010);
        facts.insert("src/big.ts".to_string(), FileFacts { old_lines: Some(990), new_text: Some(long.clone()) });
        facts.insert("src/huge.ts".to_string(), FileFacts { old_lines: Some(1200), new_text: Some(long) });
        let d = diff("src/big.ts", 991, &[], &["y"]) + &diff("src/huge.ts", 991, &[], &["y"]);
        let h = classify(&d, &Rules::default(), &facts);
        assert!(h[0].reasons.iter().any(|r| r == "structure: file crosses 1000 lines"), "{:?}", h[0]);
        assert_eq!(h[1].tier, Tier::Skim, "already over: {:?}", h[1]);

        assert!(tier(&diff("src/a.ts", 1, &[], &["const x = y as any;"])).1.iter().any(|r| r.contains("type escape `any`")));
        assert!(tier(&diff("src/a.rs", 1, &[], &["    unsafe { ptr.read() }"])).1.iter().any(|r| r.contains("`unsafe`")));
        assert!(tier(&diff("src/a.ts", 1, &[], &["// an any here is fine"])).1.is_empty());

        let nested = "function f(a) {\n  if (a) {\n    for (const b of a) {\n      if (b) {\n        while (b.c) {\n          if (b.d) {\n            go();\n          }\n        }\n      }\n    }\n  }\n}\n";
        let mut facts = BTreeMap::new();
        facts.insert("src/n.ts".to_string(), FileFacts { old_lines: Some(5), new_text: Some(nested.into()) });
        let h = classify(&diff("src/n.ts", 6, &[], &["          if (b.d) {", "            go();", "          }"]), &Rules::default(), &facts);
        assert!(h[0].reasons.iter().any(|r| r.starts_with("structure: nesting 5 deep")), "{:?}", h[0]);
        let shallow = classify(&diff("src/n.ts", 2, &[], &["  if (a) {"]), &Rules::default(), &facts);
        assert_eq!(shallow[0].tier, Tier::Skim, "{:?}", shallow[0]);
    }

    #[test]
    fn an_approval_must_list_every_must_read_hunk() {
        let d = diff("yarn.lock", 1, &["a"], &["b"]) + &diff("src/calc.ts", 10, &["a"], &["b"]);
        let h = classify(&d, &Rules::default(), &BTreeMap::new());
        assert_eq!(unopened(&h, &[]), ["yarn.lock:1"]);
        assert!(unopened(&h, &["yarn.lock:1".into()]).is_empty());
        assert_eq!(signals_unavailable(&d), ["yarn.lock"]);
    }
}
