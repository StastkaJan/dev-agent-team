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
    /// `file:new_start`, stable for one diff: what the approval lists as opened. A pure rename
    /// (no hunk in the diff) is `file:0`.
    pub id: String,
    pub file: String,
    pub new_start: u64,
    pub tier: Tier,
    pub reasons: Vec<String>,
    /// The skip rule that filtered it (ADR 0039), so escapes can be counted per rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
    /// Severity class of its strongest reason, 0 most severe (see `rank_of`); orders snippets.
    #[serde(default = "no_rank")]
    pub rank: u8,
    /// In a test or snapshot file: the Tests step shows it.
    #[serde(default)]
    pub test: bool,
    /// Pure rename (similarity 100%): the old path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renamed_from: Option<String>,
    /// The hunk split by enclosing definition (ADR 0039 §2).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<Part>,
}

fn no_rank() -> u8 { NO_RANK }
const NO_RANK: u8 = 6;

/// One enclosing definition's share of a hunk.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Part {
    /// The definition's name (`usage_by_role`, `impl Foo`), git's hunk context, or `(top level)`.
    pub symbol: String,
    /// Body lines `[from, to)` of the hunk: its context, added and removed lines in diff order.
    pub from: usize,
    pub to: usize,
    /// Hash of the file and the part's changed lines (trimmed, no line numbers): survives rebases.
    pub fp: String,
    /// Its fingerprint was in an earlier submitted review (ADR 0039 §4).
    #[serde(default)]
    pub reviewed: bool,
}

/// A repo's tier settings (`review:` on its profile entry). Paths are substrings or `*` globs.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct Rules {
    pub sensitive_paths: Vec<String>,
    pub max_file_lines: usize,
    pub max_nesting: usize,
    /// Generated paths (`*` globs): their hunks are `skip` (ADR 0039).
    pub generated: Vec<String>,
    /// Docs paths that are not safe to skip, e.g. prompt files the product reads.
    pub doc_exclude: Vec<String>,
}

impl Default for Rules {
    fn default() -> Self {
        Self { sensitive_paths: vec![], max_file_lines: 1000, max_nesting: 4, generated: vec![], doc_exclude: vec![] }
    }
}

/// What the rules read about a file besides the diff: its length and text before, its text after.
#[derive(Debug, Clone, Default)]
pub struct FileFacts {
    pub old_lines: Option<usize>,
    pub new_text: Option<String>,
    pub old_text: Option<String>,
}

struct Raw {
    file: String,
    new_start: u64,
    old_start: u64,
    /// Git's hunk-header context (the line it thinks the hunk sits in).
    context: String,
    /// Body lines in diff order: (' ' | '+' | '-', text).
    body: Vec<(char, String)>,
    added: Vec<String>,
    removed: Vec<String>,
    /// New-side line numbers of `added`.
    added_at: Vec<u64>,
    deleted_file: bool,
    /// Pure rename without a hunk: the old path.
    renamed_from: Option<String>,
}

fn parse(diff: &str) -> Vec<Raw> {
    let mut out: Vec<Raw> = vec![];
    let (mut file, mut deleted, mut n) = (String::new(), false, 0u64);
    let (mut from, mut same, mut hunks) = (None::<String>, false, 0usize);
    let flush = |out: &mut Vec<Raw>, file: &str, from: &Option<String>, same: bool, hunks: usize| {
        if same && hunks == 0 && !file.is_empty() {
            out.push(Raw { file: file.into(), new_start: 0, old_start: 0, context: String::new(), body: vec![], added: vec![],
                removed: vec![], added_at: vec![], deleted_file: false, renamed_from: from.clone() });
        }
    };
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            flush(&mut out, &file, &from, same, hunks);
            file = rest.rsplit_once(" b/").map(|(_, f)| f.to_string()).unwrap_or_default();
            (deleted, from, same, hunks) = (false, None, false, 0);
        } else if line.starts_with("deleted file mode") {
            deleted = true;
        } else if let Some(f) = line.strip_prefix("rename from ").filter(|_| hunks == 0) {
            from = Some(f.to_string());
        } else if line == "similarity index 100%" && hunks == 0 {
            same = true;
        } else if (line.starts_with("+++") || line.starts_with("---")) && hunks == 0 {
        } else if let Some(h) = line.strip_prefix("@@ ") {
            let mut it = h.split(' ');
            let num = |p: Option<&str>, c: char| p.and_then(|p| p.trim_start_matches(c).split(',').next()?.parse().ok()).unwrap_or(0);
            let old_start = num(it.next(), '-');
            let new_start = num(it.next(), '+');
            let context = h.splitn(2, "@@").nth(1).unwrap_or("").trim().to_string();
            n = new_start;
            hunks += 1;
            out.push(Raw { file: file.clone(), new_start, old_start, context, body: vec![], added: vec![], removed: vec![], added_at: vec![],
                deleted_file: deleted, renamed_from: None });
        } else if let Some(r) = out.last_mut().filter(|_| hunks > 0) {
            if let Some(a) = line.strip_prefix('+') { r.added.push(a.to_string()); r.added_at.push(n); r.body.push(('+', a.into())); n += 1; }
            else if let Some(d) = line.strip_prefix('-') { r.removed.push(d.to_string()); r.body.push(('-', d.into())); }
            else if let Some(c) = line.strip_prefix(' ') { r.body.push((' ', c.into())); n += 1; }
        }
    }
    flush(&mut out, &file, &from, same, hunks);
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
        || p.ends_with("test.php") || p.ends_with("_test.go") || base(&p).starts_with("test_") || p.ends_with(".snap")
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

/// Every hunk of `diff` with its tier and reasons. `facts` gives a file's length and text before
/// and text after (absent: those rules don't apply, and the signals say so in `unavailable`).
pub fn classify(diff: &str, rules: &Rules, facts: &BTreeMap<String, FileFacts>) -> Vec<Hunk> {
    let raws = parse(diff);
    let mut crossed: BTreeMap<String, bool> = BTreeMap::new();
    for (file, f) in facts {
        if let (Some(old), Some(new)) = (f.old_lines, f.new_text.as_ref()) {
            crossed.insert(file.clone(), old <= rules.max_file_lines && new.lines().count() > rules.max_file_lines);
        }
    }
    let mut out = vec![];
    for r in &raws {
        let mut reasons: Vec<String> = vec![];
        if let Some(why) = path_reason(&r.file, rules) { reasons.push(why); }
        if let Some(old) = &r.renamed_from {
            if let Some(why) = path_reason(old, rules).filter(|w| !reasons.contains(w)) { reasons.push(format!("renamed from: {why}")); }
            if is_test(old) && !is_test(&r.file) { reasons.push("test file renamed to a non-test name".into()); }
        }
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
        let fact = facts.get(&r.file);
        // A lockfile alone is skim (user, 2026-12-07): the manifest beside it stays must-read.
        let lock_only = !reasons.is_empty() && reasons.iter().all(|r| r.starts_with("lockfile"));
        let (tier, rule) = if lock_only { (Tier::Skim, None) }
            else if !reasons.is_empty() { (Tier::MustRead, None) }
            else if let Some((rule, why)) = skip_rule(r, rules, fact, test) { reasons.push(why); (Tier::Skip, Some(rule.to_string())) }
            else { (Tier::Skim, None) };
        out.push(Hunk {
            id: format!("{}:{}", r.file, r.new_start), file: r.file.clone(), new_start: r.new_start, tier, rank: rank_of(&reasons),
            reasons, rule, test, renamed_from: r.renamed_from.clone(), parts: parts(r, fact),
        });
    }
    moved_code(&raws, &mut out);
    out
}

/// Severity class of a hunk's strongest reason, 0 most severe; `NO_RANK` without one.
pub fn rank_of(reasons: &[String]) -> u8 {
    reasons.iter().map(|r| {
        let r = r.strip_prefix("renamed from: ").unwrap_or(r);
        if r.starts_with("sensitive path") || r.starts_with("auth, secrets") { 0 }
        else if r.starts_with("lockfile") || r.starts_with("manifest") || r.starts_with("a file gates execute") || r.starts_with("agent config") { 1 }
        else if r.starts_with("database migration") || r.starts_with("public API") { 2 }
        else if r.starts_with("deleted test") || r.contains("assert(s) removed") || r == "skipped test" || r.starts_with("test file renamed") { 3 }
        else if r.starts_with("new lint suppression") || r.starts_with("lint or format config") || r.starts_with("guardrail baseline") { 4 }
        else if r.starts_with("structure:") || r == "not explained by any test" { 5 }
        else { NO_RANK }
    }).min().unwrap_or(NO_RANK)
}

/// Files where indentation is syntax: a re-indent is never "whitespace only".
fn indent_sensitive(path: &str) -> bool {
    let p = path.to_lowercase();
    let b = base(&p);
    [".py", ".yml", ".yaml", ".haml", ".pug", ".mk", ".coffee", ".sass", ".slim"].iter().any(|e| b.ends_with(e)) || b == "makefile"
}

/// Languages with definition, comment and import patterns (ADR 0039).
fn def_lang(path: &str) -> Option<&'static str> {
    match path.rsplit('.').next()?.to_lowercase().as_str() {
        "rs" => Some("rust"),
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "vue" | "mts" | "cts" => Some("ts"),
        "php" => Some("php"),
        "py" => Some("py"),
        "go" => Some("go"),
        _ => None,
    }
}

/// ADR 0039 §1: the safe-change rule a hunk without `must-read` reasons matches, with its reason.
fn skip_rule(r: &Raw, rules: &Rules, fact: Option<&FileFacts>, test: bool) -> Option<(&'static str, String)> {
    if let Some(old) = &r.renamed_from { return Some(("renamed", format!("renamed from {old} (identical content)"))); }
    if test { return None; } // tests are read in the Tests step, never filtered
    let p = r.file.to_lowercase();
    let b = base(&p);
    let docs_dir = p.starts_with("docs/") || p.contains("/docs/");
    let doc_ext = [".md", ".rst", ".adoc"].iter().any(|e| b.ends_with(e));
    if ((docs_dir && doc_ext) || ["readme", "changelog", "license"].iter().any(|n| b.starts_with(n)))
        && !rules.doc_exclude.iter().any(|g| glob_match(g, &r.file)) {
        return Some(("docs", "documentation".into()));
    }
    let marked = fact.and_then(|f| f.old_text.as_deref())
        .is_some_and(|t| t.lines().take(5).any(|l| l.contains("@generated") || l.contains("DO NOT EDIT")));
    if marked { return Some(("generated", "generated file (marked before this change)".into())); }
    if let Some(g) = rules.generated.iter().find(|g| glob_match(g, &r.file)) { return Some(("generated", format!("generated path ({g})"))); }
    if !r.added.is_empty() && r.added.len() == r.removed.len() && !indent_sensitive(&r.file)
        && r.added.iter().zip(&r.removed).all(|(a, d)| a.trim() == d.trim()) {
        return Some(("whitespace", "whitespace only (checked by diff)".into()));
    }
    let lg = def_lang(&r.file)?;
    let changed: Vec<&str> = r.added.iter().chain(&r.removed).map(|l| l.trim()).filter(|l| !l.is_empty()).collect();
    if changed.is_empty() { return None; }
    if changed.iter().all(|l| is_comment(lg, l)) { return Some(("comments", "comments only".into())); }
    if let Some(re) = import_re(lg) {
        fn sorted(v: &[String]) -> Vec<&str> { let mut v: Vec<&str> = v.iter().map(|l| l.trim()).filter(|l| !l.is_empty()).collect(); v.sort(); v }
        if changed.iter().all(|l| re.is_match(l)) && sorted(&r.added) == sorted(&r.removed) {
            return Some(("imports", "imports reordered".into()));
        }
    }
    None
}

const DIRECTIVES: &[&str] = &["go:build", "+build", "@jsx", "@ts-", "eslint", "prettier-ignore", "type:", "noqa", "pragma", "#region",
    "```", "biome-ignore", "oxlint", "istanbul", "c8 ignore", "@vite-ignore", "webpackchunkname", "phpstan", "psalm", "phpcs"];

/// A whole-line comment with no directive in it. Block-comment openers or closers alone don't
/// count: removing one turns code into comment or back.
fn is_comment(lang: &str, l: &str) -> bool {
    let low = l.to_lowercase();
    if DIRECTIVES.iter().any(|d| low.contains(d)) { return false; }
    let hash = matches!(lang, "py" | "php") && l.starts_with('#') && !l.starts_with("#[") && !l.starts_with("#!");
    let slashes = lang != "py" && l.starts_with("//");
    let block = lang != "py" && ((l.starts_with('*') && !l.contains("*/")) || (l.starts_with("/*") && l.ends_with("*/") && l.len() > 3));
    hash || slashes || block
}

/// One whole import line, never a side-effect import (`import './x'`, `require(`, `mod x;`).
fn import_re(lang: &str) -> Option<regex::Regex> {
    let re = match lang {
        "rust" => r#"^(pub(\([^)]*\))?\s+)?use\s+[^;{}]+(\{[^{}]*\})?\s*;$"#,
        "ts" => r#"^import\s+(type\s+)?[^'"=]+\s+from\s+['"][^'"]+['"];?$"#,
        "php" => r#"^use\s+(function\s+|const\s+)?[\w\\]+(\s+as\s+\w+)?;$"#,
        "py" => r#"^(from\s+[\w.]+\s+)?import\s+[\w., ]+$"#,
        _ => return None,
    };
    Some(regex::Regex::new(re).expect("valid"))
}

fn def_re(lang: &str) -> Vec<regex::Regex> {
    let pats: &[&str] = match lang {
        "rust" => &[r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:default\s+)?(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?(?:extern\s+\S+\s+)?(fn|struct|enum|trait|mod|union|macro_rules!)\s*([A-Za-z_][A-Za-z0-9_]*)",
            r"^\s*(?:unsafe\s+)?(impl)(?:<.*?>)?\s+([A-Za-z_][\w:<>, ]*?(?:\s+for\s+[A-Za-z_][\w:<>, ]*?)?)\s*(?:where\b.*)?\{?\s*$"],
        "ts" => &[r"^\s*(?:export\s+)?(?:default\s+)?(?:async\s+)?(function)\s*\*?\s*([A-Za-z_$][\w$]*)",
            r"^\s*(?:export\s+)?(?:default\s+)?(?:declare\s+)?(?:abstract\s+)?(class|interface|enum|namespace)\s+([A-Za-z_$][\w$]*)",
            r"^\s*(?:export\s+)?(?:const|let|var)\s+()([A-Za-z_$][\w$]*)\s*(?::[^=]+)?=\s*(?:async\s+)?(?:function\b|(?:\([^)]*\)|[A-Za-z_$][\w$]*)\s*(?::[^=]+)?=>|\()",
            r"^\s*(?:(?:public|private|protected|static|async|readonly|get|set|override|abstract)\s+)*()([A-Za-z_$][\w$]*)\s*(?:<[^>]*>)?\s*\([^;]*\)\s*(?::\s*[^{;=]+)?\{\s*$",
            r"^\s*()([A-Za-z_$][\w$]*)\s*:\s*(?:async\s+)?function\b"],
        "php" => &[r"^\s*(?:(?:public|private|protected|static|abstract|final)\s+)*(function)\s+&?\s*([A-Za-z_]\w*)",
            r"^\s*(?:(?:abstract|final|readonly)\s+)*(class|interface|trait|enum)\s+([A-Za-z_]\w*)"],
        "py" => &[r"^\s*(?:async\s+)?(def)\s+([A-Za-z_]\w*)", r"^\s*(class)\s+([A-Za-z_]\w*)"],
        "go" => &[r"^(func)\s+(?:\([^)]*\)\s*)?([A-Za-z_]\w*)", r"^(type)\s+([A-Za-z_]\w*)"],
        _ => &[],
    };
    pats.iter().map(|p| regex::Regex::new(p).expect("valid")).collect()
}

const CONTROL: &[&str] = &["if", "for", "while", "switch", "catch", "return", "match", "loop", "else", "do", "try", "with", "elif", "except", "new", "await", "typeof", "super", "this"];

/// The definition a line defines: `usage_by_role`, `impl Foo`, `class Foo`.
fn def_name(res: &[regex::Regex], line: &str) -> Option<String> {
    res.iter().find_map(|re| {
        let c = re.captures(line)?;
        let (kind, name) = (c.get(1).map_or("", |m| m.as_str()), c.get(2)?.as_str().trim());
        if CONTROL.contains(&name) { return None; }
        Some(match kind { "" | "fn" | "function" | "def" | "func" => name.to_string(), k => format!("{k} {name}") })
    })
}

fn indent(l: &str) -> usize {
    l.chars().take_while(|c| *c == ' ' || *c == '\t').map(|c| if c == '\t' { 4 } else { 1 }).sum()
}

/// The definition enclosing line `idx` (0-based) of `lines`: the line itself if it is one, else
/// the nearest line above with smaller indentation that is one (a closing bracket may share its
/// definition's indentation). Nested definitions read `outer › inner`.
fn enclosing(res: &[regex::Regex], lines: &[&str], idx: usize) -> Option<String> {
    let mut names = vec![];
    let mut i = idx.min(lines.len().checked_sub(1)?);
    let first = lines[i];
    if first.trim().is_empty() { return None; }
    let closing = |l: &str| l.trim_start().starts_with(['}', ')', ']']);
    let mut limit = if let Some(n) = def_name(res, first) { names.push(n); indent(first) } else { indent(first) + usize::from(closing(first)) };
    while i > 0 && names.len() < 2 {
        i -= 1;
        let l = lines[i];
        if l.trim().is_empty() || indent(l) >= limit { continue; }
        if let Some(n) = def_name(res, l) { names.push(n); }
        limit = indent(l);
        if limit == 0 { break; }
    }
    names.reverse();
    (!names.is_empty()).then(|| names.join(" › "))
}

/// ADR 0039 §2: the hunk's body split into runs of one enclosing definition, each with a
/// fingerprint. A removed line goes with the next line that isn't removed (a replaced line stays
/// with its replacement); without file text, git's hunk context names the part.
fn parts(r: &Raw, fact: Option<&FileFacts>) -> Vec<Part> {
    if r.body.is_empty() { return vec![]; }
    let res = def_lang(&r.file).map(def_re).unwrap_or_default();
    let new: Vec<&str> = fact.and_then(|f| f.new_text.as_deref()).map(|t| t.lines().collect()).unwrap_or_default();
    let old: Vec<&str> = fact.and_then(|f| f.old_text.as_deref()).map(|t| t.lines().collect()).unwrap_or_default();
    // No language (lockfiles, YAML, docs): the whole file is one snippet, not one per hunk.
    let fallback = if res.is_empty() || r.context.is_empty() { "(whole file)".to_string() } else { r.context.clone() };
    let (mut n, mut o) = (r.new_start.max(1) as usize - 1, r.old_start.max(1) as usize - 1);
    let mut at: Vec<(Option<usize>, Option<usize>)> = vec![];
    for (k, _) in &r.body {
        match k { '+' => { at.push((Some(n), None)); n += 1 } '-' => { at.push((None, Some(o))); o += 1 } _ => { at.push((Some(n), Some(o))); n += 1; o += 1 } }
    }
    let name_at = |i: usize| -> Option<String> {
        if res.is_empty() { return None; }
        match at[i] {
            (Some(nl), _) if !new.is_empty() => enclosing(&res, &new, nl),
            (None, Some(ol)) if !old.is_empty() => enclosing(&res, &old, ol),
            _ => None,
        }
    };
    let mut syms: Vec<Option<String>> = (0..r.body.len()).map(|i| if r.body[i].0 == '-' { None } else { name_at(i) }).collect();
    for i in (0..r.body.len()).rev() {
        if r.body[i].0 == '-' {
            syms[i] = r.body[i + 1..].iter().position(|(k, _)| *k != '-').map(|j| syms[i + 1 + j].clone()).unwrap_or_else(|| name_at(i));
        }
    }
    // Blank lines take their neighbours' definition rather than starting a part of their own.
    for i in 0..syms.len() {
        if syms[i].is_none() && r.body[i].1.trim().is_empty() && i > 0 { syms[i] = syms[i - 1].clone(); }
    }
    let have_text = !res.is_empty() && !(new.is_empty() && old.is_empty());
    let label = |s: &Option<String>| s.clone().unwrap_or_else(|| if have_text { "(top level)".into() } else { fallback.clone() });
    let mut out: Vec<Part> = vec![];
    let mut start = 0;
    for i in 1..=r.body.len() {
        if i == r.body.len() || label(&syms[i]) != label(&syms[start]) {
            let lines = &r.body[start..i];
            if lines.iter().any(|(k, _)| *k != ' ') {
                out.push(Part { symbol: label(&syms[start]), from: start, to: i, fp: fingerprint(&r.file, lines), reviewed: false });
            }
            start = i;
        }
    }
    out
}

fn fingerprint(file: &str, lines: &[(char, String)]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(file.as_bytes());
    for (k, t) in lines.iter().filter(|(k, _)| *k != ' ') {
        h.update([b'\n', *k as u8]);
        h.update(t.trim().as_bytes());
    }
    h.finalize().iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// ADR 0039 §1 "moved code": a removed-only hunk whose lines are exactly an added-only hunk's,
/// at least 3 lines with words, starting with a definition and with balanced brackets, so it is
/// a whole definition moved unchanged, not a fragment placed into new control flow.
fn moved_code(raws: &[Raw], out: &mut [Hunk]) {
    let key = |r: &Raw, lines: &[String]| -> Vec<String> {
        lines.iter().map(|l| if indent_sensitive(&r.file) { l.clone() } else { l.trim().to_string() }).filter(|l| !l.is_empty()).collect()
    };
    let whole_def = |r: &Raw, lines: &[String]| -> bool {
        let res = def_lang(&r.file).map(def_re).unwrap_or_default();
        let words = lines.iter().filter(|l| l.chars().any(char::is_alphanumeric)).count();
        let depth: i64 = lines.iter().flat_map(|l| l.chars()).map(|c| match c { '{' | '(' | '[' => 1, '}' | ')' | ']' => -1, _ => 0 }).sum();
        words >= 3 && depth == 0 && lines.iter().find(|l| !l.trim().is_empty()).is_some_and(|l| def_name(&res, l).is_some())
    };
    let mut used = vec![false; raws.len()];
    for a in 0..raws.len() {
        let ra = &raws[a];
        if out[a].tier != Tier::Skim || !ra.added.is_empty() || ra.removed.is_empty() || !whole_def(ra, &ra.removed) { continue; }
        let ka = key(ra, &ra.removed);
        let Some(b) = (0..raws.len()).find(|&b| b != a && !used[b] && out[b].tier == Tier::Skim && raws[b].removed.is_empty()
            && def_lang(&raws[b].file) == def_lang(&ra.file) && key(&raws[b], &raws[b].added) == ka) else { continue };
        used[b] = true;
        let (ida, idb) = (out[a].id.clone(), out[b].id.clone());
        for (i, why) in [(a, format!("moved unchanged to {idb}")), (b, format!("moved unchanged from {ida}"))] {
            out[i].tier = Tier::Skip;
            out[i].rule = Some("moved".into());
            out[i].reasons = vec![why];
        }
    }
}

/// ADR 0039 §4: parts already in a submitted review are marked; a hunk whose parts all are is
/// `skip` ("reviewed in an earlier pass") and needs no opening.
pub fn mark_reviewed(hunks: &mut [Hunk], reviewed: &std::collections::BTreeSet<String>) {
    for h in hunks {
        for p in &mut h.parts { p.reviewed = reviewed.contains(&p.fp); }
        if !h.parts.is_empty() && h.parts.iter().all(|p| p.reviewed) && h.tier != Tier::Skip {
            h.tier = Tier::Skip;
            h.rule = Some("reviewed".into());
            h.reasons.insert(0, "reviewed in an earlier pass".into());
        }
    }
}

/// Bumped when `classify`'s output changes shape or grouping: open reviews recompute (ADR 0039).
pub const VERSION: u32 = 3;

pub fn is_unset(v: &u32) -> bool { *v == 0 }

/// Fingerprints of every part of `hunks`: what a submitted review covered.
pub fn fingerprints(hunks: &[Hunk]) -> impl Iterator<Item = String> + '_ {
    hunks.iter().flat_map(|h| h.parts.iter().map(|p| p.fp.clone()))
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
        assert_eq!(tier(&diff("yarn.lock", 1, &["a"], &["b"])).0, Tier::Skim, "a lockfile alone is skim");
        assert_eq!(tier(&diff("package.json", 1, &["a"], &["b"])).0, Tier::MustRead);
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
        facts.insert("src/big.ts".to_string(), FileFacts { old_lines: Some(990), new_text: Some(long.clone()), old_text: None });
        facts.insert("src/huge.ts".to_string(), FileFacts { old_lines: Some(1200), new_text: Some(long), old_text: None });
        let d = diff("src/big.ts", 991, &[], &["y"]) + &diff("src/huge.ts", 991, &[], &["y"]);
        let h = classify(&d, &Rules::default(), &facts);
        assert!(h[0].reasons.iter().any(|r| r == "structure: file crosses 1000 lines"), "{:?}", h[0]);
        assert_eq!(h[1].tier, Tier::Skim, "already over: {:?}", h[1]);

        assert!(tier(&diff("src/a.ts", 1, &[], &["const x = y as any;"])).1.iter().any(|r| r.contains("type escape `any`")));
        assert!(tier(&diff("src/a.rs", 1, &[], &["    unsafe { ptr.read() }"])).1.iter().any(|r| r.contains("`unsafe`")));
        assert!(!tier(&diff("src/a.ts", 1, &[], &["// an any here is fine"])).1.iter().any(|r| r.contains("type escape")));

        let nested = "function f(a) {\n  if (a) {\n    for (const b of a) {\n      if (b) {\n        while (b.c) {\n          if (b.d) {\n            go();\n          }\n        }\n      }\n    }\n  }\n}\n";
        let mut facts = BTreeMap::new();
        facts.insert("src/n.ts".to_string(), FileFacts { old_lines: Some(5), new_text: Some(nested.into()), old_text: None });
        let h = classify(&diff("src/n.ts", 6, &[], &["          if (b.d) {", "            go();", "          }"]), &Rules::default(), &facts);
        assert!(h[0].reasons.iter().any(|r| r.starts_with("structure: nesting 5 deep")), "{:?}", h[0]);
        let shallow = classify(&diff("src/n.ts", 2, &[], &["  if (a) {"]), &Rules::default(), &facts);
        assert_eq!(shallow[0].tier, Tier::Skim, "{:?}", shallow[0]);
    }

    #[test]
    fn an_approval_must_list_every_must_read_hunk() {
        let d = diff("package.json", 1, &["a"], &["b"]) + &diff("src/calc.ts", 10, &["a"], &["b"]);
        let h = classify(&d, &Rules::default(), &BTreeMap::new());
        assert_eq!(unopened(&h, &[]), ["package.json:1"]);
        assert!(unopened(&h, &["package.json:1".into()]).is_empty());
        assert_eq!(signals_unavailable(&d), ["package.json"]);
    }

    fn skip(d: &str) -> Option<String> {
        let h = classify(d, &Rules::default(), &BTreeMap::new()).remove(0);
        (h.tier == Tier::Skip).then(|| h.rule.unwrap())
    }

    /// ADR 0039 §1: each skip rule hits on a minimal diff and misses its counter-examples.
    #[test]
    fn safe_changes_are_skipped_and_near_misses_are_not() {
        // whitespace
        assert_eq!(skip(&diff("src/a.ts", 3, &["  x( a )"], &["    x( a )"])).as_deref(), Some("whitespace"));
        assert_eq!(skip(&diff("src/a.ts", 3, &[r#"s = "a b""#], &[r#"s = "ab""#])), None, "inner whitespace is content");
        assert_eq!(skip(&diff("src/a.ts", 3, &["return x"], &["return", "x"])), None, "a split line is not whitespace only");
        assert_eq!(skip(&diff("src/a.py", 3, &["    go()"], &["        go()"])), None, "Python re-indent moves code between blocks");
        // comments
        assert_eq!(skip(&diff("src/a.rs", 3, &["// old"], &["/// new doc", "// more"])).as_deref(), Some("comments"));
        assert_eq!(skip(&diff("src/a.ts", 3, &["*/"], &[])), None, "removing a block-comment edge turns comment into code");
        assert_eq!(skip(&diff("src/a.go", 3, &[], &["//go:build linux"])), None, "a build directive is not a comment");
        assert_eq!(skip(&diff("src/a.rs", 3, &[], &["/// ```", "/// assert!(f());", "/// ```"])), None, "a doc test runs");
        assert_eq!(skip(&diff("src/a.rs", 3, &[], &["#[inline]"])), None);
        // imports
        assert_eq!(skip(&diff("src/a.ts", 1, &["import { a } from './a';", "import b from 'b';"], &["import b from 'b';", "import { a } from './a';"])).as_deref(), Some("imports"));
        assert_eq!(skip(&diff("src/a.ts", 1, &[], &["import './polyfill';"])), None, "side-effect import runs code");
        assert_eq!(skip(&diff("src/a.ts", 1, &["import { a } from './a';"], &["import { a } from './b';"])), None, "another source");
        assert_eq!(skip(&diff("src/a.rs", 1, &[], &["mod x;"])), None);
        // docs
        assert_eq!(skip(&diff("docs/guide.md", 1, &["a"], &["b"])).as_deref(), Some("docs"));
        assert_eq!(skip(&diff("README.md", 1, &["a"], &["b"])).as_deref(), Some("docs"));
        assert_eq!(skip(&diff("CMakeLists.txt", 1, &["a"], &["b"])), None);
        assert_eq!(skip(&diff("prompts/role.md", 1, &["a"], &["b"])), None, "a prompt the product reads");
        let rules = Rules { doc_exclude: vec!["docs/prompts/*".into()], ..Default::default() };
        assert_eq!(classify(&diff("docs/prompts/x.md", 1, &["a"], &["b"]), &rules, &BTreeMap::new())[0].tier, Tier::Skim);
        // generated: the marker must predate the change
        let mut facts = BTreeMap::new();
        facts.insert("src/gen.ts".to_string(), FileFacts { old_text: Some("// @generated by protoc\nx".into()), ..Default::default() });
        facts.insert("src/sneaky.ts".to_string(), FileFacts { old_text: Some("x\n".into()), new_text: Some("// @generated\nevil()".into()), ..Default::default() });
        let h = classify(&(diff("src/gen.ts", 2, &["x"], &["y"]) + &diff("src/sneaky.ts", 1, &["x"], &["// @generated", "evil()"])), &Rules::default(), &facts);
        assert_eq!((h[0].tier, h[1].tier), (Tier::Skip, Tier::Skim), "{h:?}");
        // tests are never filtered; snapshots count as tests
        assert_eq!(skip(&diff("src/__snapshots__/a.test.ts.snap", 1, &["a"], &["b"])), None);
        assert!(classify(&diff("src/a.snap", 1, &["a"], &["b"]), &Rules::default(), &BTreeMap::new())[0].test);
        // a must-read rule beats every skip rule
        assert_eq!(tier(&diff("src/auth/a.ts", 3, &["// x"], &["// y"])).0, Tier::MustRead);
    }

    #[test]
    fn a_pure_rename_is_one_entry_and_its_old_path_counts() {
        let rename = |from: &str, to: &str| format!("diff --git a/{from} b/{to}\nsimilarity index 100%\nrename from {from}\nrename to {to}\n");
        let h = classify(&rename("src/a.ts", "src/b.ts"), &Rules::default(), &BTreeMap::new());
        assert_eq!((h.len(), h[0].id.as_str(), h[0].tier, h[0].rule.as_deref()), (1, "src/b.ts:0", Tier::Skip, Some("renamed")));
        assert_eq!(h[0].renamed_from.as_deref(), Some("src/a.ts"));
        let h = classify(&rename("src/a.test.ts", "src/a.ts"), &Rules::default(), &BTreeMap::new());
        assert!(h[0].tier == Tier::MustRead && h[0].reasons.iter().any(|r| r.contains("non-test")), "{h:?}");
        let h = classify(&rename("scripts/x.yml", ".github/workflows/x.yml"), &Rules::default(), &BTreeMap::new());
        assert_eq!(h[0].tier, Tier::MustRead);
    }

    #[test]
    fn a_whole_function_moved_unchanged_is_skipped_but_not_a_fragment() {
        let f = ["function total(xs) {", "  let s = 0;", "  for (const x of xs) s += x;", "  return s;", "}"];
        let d = diff("src/a.ts", 10, &f, &[]) + &diff("src/b.ts", 3, &[], &f);
        let h = classify(&d, &Rules::default(), &BTreeMap::new());
        assert!(h.iter().all(|h| h.rule.as_deref() == Some("moved")), "{h:?}");
        // the same lines placed inside a loop: not a whole definition, so shown
        let body = ["  let s = 0;", "  for (const x of xs) s += x;", "  return s;"];
        let d = diff("src/a.ts", 10, &body, &[]) + &diff("src/a.ts", 40, &[], &body);
        assert!(classify(&d, &Rules::default(), &BTreeMap::new()).iter().all(|h| h.tier == Tier::Skim));
    }

    #[test]
    fn hunks_split_by_enclosing_function_with_stable_fingerprints() {
        let new = "fn a() {\n    one();\n    two();\n}\n\nfn b() {\n    three();\n}\n";
        let old = "fn a() {\n    one();\n}\n\nfn b() {\n    three_old();\n}\n";
        let mut facts = BTreeMap::new();
        facts.insert("src/x.rs".to_string(), FileFacts { old_text: Some(old.into()), new_text: Some(new.into()), old_lines: Some(7) });
        let d = "diff --git a/src/x.rs b/src/x.rs\n--- a/src/x.rs\n+++ b/src/x.rs\n@@ -1,7 +1,8 @@\n fn a() {\n     one();\n+    two();\n }\n \n fn b() {\n-    three_old();\n+    three();\n }\n";
        let h = classify(d, &Rules::default(), &facts).remove(0);
        let syms: Vec<&str> = h.parts.iter().map(|p| p.symbol.as_str()).collect();
        assert_eq!(syms, ["a", "b"], "{h:?}");
        // the same change at other line numbers (a rebase) keeps its fingerprints
        let moved = d.replace("@@ -1,7 +1,8 @@", "@@ -41,7 +41,8 @@");
        let mut facts2 = BTreeMap::new();
        facts2.insert("src/x.rs".to_string(), FileFacts { old_text: Some(format!("{}{old}", "\n".repeat(40))), new_text: Some(format!("{}{new}", "\n".repeat(40))), old_lines: None });
        let h2 = classify(&moved, &Rules::default(), &facts2).remove(0);
        assert_eq!(fingerprints(std::slice::from_ref(&h)).collect::<Vec<_>>(), fingerprints(std::slice::from_ref(&h2)).collect::<Vec<_>>());
        // ADR 0039 §4: a reviewed part is marked; all parts reviewed → skip
        let mut hs = vec![h.clone()];
        mark_reviewed(&mut hs, &[h.parts[0].fp.clone()].into());
        assert!(hs[0].parts[0].reviewed && hs[0].tier == Tier::Skim);
        let mut hs = vec![h.clone()];
        mark_reviewed(&mut hs, &fingerprints(&[h]).collect());
        assert_eq!((hs[0].tier, hs[0].rule.as_deref()), (Tier::Skip, Some("reviewed")));
    }

    #[test]
    fn rank_orders_auth_before_dependencies_before_structure() {
        assert!(rank_of(&["auth, secrets or permissions (token in the path)".into()]) < rank_of(&["lockfile (x)".into()]));
        assert!(rank_of(&["lockfile (x)".into()]) < rank_of(&["structure: nesting 5 deep (over 4)".into(), "structure: new type escape `any`".into()]));
        assert_eq!(rank_of(&[]), NO_RANK);
    }

    #[test]
    fn a_file_without_a_language_is_one_snippet() {
        let d = "diff --git a/yarn.lock b/yarn.lock\n--- a/yarn.lock\n+++ b/yarn.lock\n@@ -1,1 +1,1 @@ a@1:\n-x\n+y\n@@ -90,1 +90,1 @@ b@2:\n-x\n+z\n";
        let h = classify(d, &Rules::default(), &BTreeMap::new());
        assert!(h.iter().all(|h| h.parts[0].symbol == "(whole file)"), "{h:?}");
    }
}
