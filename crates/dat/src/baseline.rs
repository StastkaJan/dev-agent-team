//! ADR 0036 baseline check: a repo's check command pipes a rule's current occurrences into
//! `dat baseline check <rule>`; it fails on an occurrence the baseline file doesn't hold and on a
//! baseline that gained an entry against the base branch, so the file may only shrink.
//! An entry is `path:fingerprint`, the fingerprint being the line text with whitespace collapsed
//! (the rule is the file), never the line number: moving code must not look new. The same text
//! twice in one file is two entries, counted per fingerprint.
use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::path::Path;

type Entries = BTreeMap<String, usize>;

/// The file `rule`'s baseline lives in when none is named.
pub fn default_file(rule: &str) -> String {
    format!("checks/baseline/{rule}.txt")
}

/// One occurrence as `path:fingerprint`. Input lines are grep's `path:line:text` or `path:text`.
fn entry(line: &str) -> Option<String> {
    let (path, rest) = line.split_once(':')?;
    let text = match rest.split_once(':') {
        Some((n, t)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => t,
        _ => rest,
    };
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let path = path.trim().trim_start_matches("./");
    (!path.is_empty()).then(|| format!("{path}:{text}"))
}

fn occurrences(input: &str) -> Entries {
    count(input.lines().filter_map(entry))
}

/// A baseline file's entries; blank lines and `#` comments don't count.
fn parse(file: &str) -> Entries {
    count(file.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).map(String::from))
}

fn count(it: impl Iterator<Item = String>) -> Entries {
    let mut m = Entries::new();
    for e in it { *m.entry(e).or_default() += 1; }
    m
}

/// What `a` holds more often than `b`, once per extra copy.
fn extra(a: &Entries, b: &Entries) -> Vec<String> {
    a.iter().flat_map(|(e, n)| std::iter::repeat_n(e.clone(), n.saturating_sub(b.get(e).copied().unwrap_or(0)))).collect()
}

fn render(m: &Entries) -> String {
    m.iter().flat_map(|(e, n)| std::iter::repeat_n(format!("{e}\n"), *n)).collect()
}

/// The verdict on `current` occurrences against `baseline` and (when known) the base branch's
/// copy: the failure text naming the fix, or the pass text.
pub fn check(rule: &str, file: &str, current: &str, baseline: &str, base: Option<&str>) -> Result<String, String> {
    let (cur, bl) = (occurrences(current), parse(baseline));
    let mut fail = vec![];
    let new = extra(&cur, &bl);
    if !new.is_empty() {
        fail.push(format!("{} new occurrence(s) of `{rule}`:\n{}\nFix them in the code; the baseline in {file} may only shrink, \
            never list a new occurrence.", new.len(), new.iter().map(|e| format!("  {e}")).collect::<Vec<_>>().join("\n")));
    }
    if let Some(base) = base {
        let grown = extra(&bl, &parse(base));
        if !grown.is_empty() {
            fail.push(format!("{file} gained {} entr(ies) against the base branch:\n{}\nRemove them and fix the code instead; \
                a baseline may only shrink (ADR 0036).", grown.len(), grown.iter().map(|e| format!("  {e}")).collect::<Vec<_>>().join("\n")));
        }
    }
    if !fail.is_empty() { return Err(fail.join("\n\n")) }
    let fixed = extra(&bl, &cur).len();
    Ok(if fixed > 0 {
        format!("`{rule}`: no new occurrences; {fixed} baseline entr(ies) fixed: run `dat baseline update {rule}` with the same input to drop them.")
    } else { format!("`{rule}`: no new occurrences ({} baselined).", cur.values().sum::<usize>()) })
}

/// The file after a cleanup: what is still both baselined and occurring (removals only); a
/// missing baseline starts as every current occurrence. Also returns occurrences left out.
pub fn update(current: &str, baseline: Option<&str>) -> (String, Vec<String>) {
    let cur = occurrences(current);
    let Some(baseline) = baseline else { return (render(&cur), vec![]) };
    let bl = parse(baseline);
    let kept: Entries = bl.iter().filter_map(|(e, n)| Some((e.clone(), (*n).min(*cur.get(e)?)))).collect();
    (render(&kept), extra(&cur, &bl))
}

/// The occurrences: stdin, or `cmd`'s stdout (exit 1 is grep's "none found").
fn read_current(cmd: Option<&str>) -> Result<String> {
    let Some(cmd) = cmd else { return Ok(std::io::read_to_string(std::io::stdin())?) };
    let o = std::process::Command::new("sh").args(["-c", cmd]).stderr(std::process::Stdio::inherit()).output()
        .with_context(|| format!("running {cmd}"))?;
    if !matches!(o.status.code(), Some(0 | 1)) { bail!("`{cmd}` failed ({})", o.status) }
    Ok(String::from_utf8_lossy(&o.stdout).into_owned())
}

/// `file` as committed at `base`, through git from the current directory; `None` when git, the
/// ref or the file isn't there (a new baseline has nothing to grow against).
fn at_base(base: &str, file: &str) -> Option<String> {
    let o = std::process::Command::new("git").args(["show", &format!("{base}:./{file}")])
        .stderr(std::process::Stdio::null()).output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).into_owned())
}

/// `dat baseline check`: exit 1 with the fix printed when the check fails.
pub fn cli_check(rule: &str, file: Option<&str>, cmd: Option<&str>, base: &str) -> Result<()> {
    let file = file.map_or_else(|| default_file(rule), String::from);
    let current = read_current(cmd)?;
    let baseline = std::fs::read_to_string(&file).unwrap_or_default();
    match check(rule, &file, &current, &baseline, at_base(base, &file).as_deref()) {
        Ok(msg) => { println!("{msg}"); Ok(()) }
        Err(msg) => { eprintln!("{msg}"); std::process::exit(1) }
    }
}

/// `dat baseline update`: rewrite the file (removals only); exit 1 while new occurrences remain.
pub fn cli_update(rule: &str, file: Option<&str>, cmd: Option<&str>) -> Result<()> {
    let file = file.map_or_else(|| default_file(rule), String::from);
    let current = read_current(cmd)?;
    let old = std::fs::read_to_string(&file).ok();
    let (text, new) = update(&current, old.as_deref());
    if let Some(dir) = Path::new(&file).parent().filter(|d| !d.as_os_str().is_empty()) { std::fs::create_dir_all(dir)?; }
    std::fs::write(&file, &text).with_context(|| format!("writing {file}"))?;
    println!("{file}: {} entr(ies)", text.lines().count());
    if !new.is_empty() {
        eprintln!("{} new occurrence(s) of `{rule}` are not baselined; fix them:\n{}", new.len(),
            new.iter().map(|e| format!("  {e}")).collect::<Vec<_>>().join("\n"));
        std::process::exit(1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const BL: &str = "src/a.rs:x.unwrap()\nsrc/b.rs:y.unwrap()\n";

    #[test]
    fn a_new_occurrence_fails() {
        let e = check("unwrap", "f", "src/a.rs:3:  x.unwrap()\nsrc/b.rs:9:y.unwrap()\nsrc/c.rs:1:z.unwrap()\n", BL, Some(BL)).unwrap_err();
        assert!(e.contains("1 new occurrence") && e.contains("src/c.rs:z.unwrap()") && e.contains("Fix them"), "{e}");
    }

    #[test]
    fn a_moved_occurrence_is_not_new() {
        assert!(check("unwrap", "f", "src/a.rs:300:x.unwrap()\nsrc/b.rs:1:y.unwrap()\n", BL, Some(BL)).is_ok());
    }

    #[test]
    fn adding_a_baseline_line_fails() {
        let grown = format!("{BL}src/c.rs:z.unwrap()\n");
        let e = check("unwrap", "f", "src/a.rs:3:x.unwrap()\nsrc/b.rs:9:y.unwrap()\nsrc/c.rs:1:z.unwrap()\n", &grown, Some(BL)).unwrap_err();
        assert!(e.contains("gained 1 entr") && e.contains("src/c.rs:z.unwrap()") && !e.contains("new occurrence"), "{e}");
    }

    #[test]
    fn removing_a_fixed_occurrence_and_its_entry_passes() {
        assert!(check("unwrap", "f", "src/a.rs:3:x.unwrap()\n", "src/a.rs:x.unwrap()\n", Some(BL)).is_ok());
        // Fixed but still listed: passes, and says how to shrink the file.
        let ok = check("unwrap", "f", "src/a.rs:3:x.unwrap()\n", BL, Some(BL)).unwrap();
        assert!(ok.contains("1 baseline entr") && ok.contains("dat baseline update"), "{ok}");
    }

    #[test]
    fn the_same_line_text_twice_counts_twice() {
        let bl = "src/a.rs:x.unwrap()\nsrc/a.rs:x.unwrap()\n";
        assert!(check("unwrap", "f", "src/a.rs:1:x.unwrap()\nsrc/a.rs:7:x.unwrap()\n", bl, Some(bl)).is_ok());
        let e = check("unwrap", "f", "src/a.rs:1:x.unwrap()\nsrc/a.rs:7:x.unwrap()\nsrc/a.rs:9:x.unwrap()\n", bl, Some(bl)).unwrap_err();
        assert!(e.contains("1 new occurrence"), "{e}");
        assert!(check("unwrap", "f", "src/a.rs:1:x.unwrap()\n", bl, Some("src/a.rs:x.unwrap()\n")).is_err(), "a second copy grew the file");
    }

    #[test]
    fn without_a_base_only_new_occurrences_count() {
        assert!(check("unwrap", "f", "src/a.rs:1:x.unwrap()\n", "src/a.rs:x.unwrap()\n# note\n\n", None).is_ok());
    }

    #[test]
    fn update_only_removes_and_starts_from_everything() {
        let (text, new) = update("src/a.rs:1:x.unwrap()\nsrc/c.rs:2:z.unwrap()\n", Some(BL));
        assert_eq!(text, "src/a.rs:x.unwrap()\n");
        assert_eq!(new, vec!["src/c.rs:z.unwrap()".to_string()]);
        let (text, new) = update("src/b.rs:1:y.unwrap()\nsrc/a.rs:2:x.unwrap()\nsrc/a.rs:5:x.unwrap()\n", None);
        assert_eq!(text, "src/a.rs:x.unwrap()\nsrc/a.rs:x.unwrap()\nsrc/b.rs:y.unwrap()\n");
        assert!(new.is_empty());
    }
}
