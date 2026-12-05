//! The git catalogue (ADR 0015): one directory per asset, `<name>/asset.yaml` as its manifest,
//! tags `<name>@<version>` as its versions.

use crate::{git, Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The newest asset manifest this dat reads. Within a version changes are additive.
pub const MANIFEST: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind { Skill, Agent, Prompt, Workflow, Hook, Mcp }

impl Kind {
    /// Kinds that run code or decide what runs: signed, applied at job start only (ADR 0016).
    pub fn executable(self) -> bool {
        match self { Kind::Workflow | Kind::Hook | Kind::Mcp => true, Kind::Skill | Kind::Agent | Kind::Prompt => false }
    }

    pub fn label(self) -> &'static str {
        match self {
            Kind::Skill => "skill", Kind::Agent => "agent", Kind::Prompt => "prompt",
            Kind::Workflow => "workflow", Kind::Hook => "hook", Kind::Mcp => "mcp",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub manifest: u32,
    pub name: String,
    pub kind: Kind,
    pub version: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applies_to: Option<serde_json::Value>,
    pub files: Vec<String>,
    /// Author fields under `x-*`; any other unknown field is refused.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Manifest {
    /// `name@version`: the tag of this version and the form runs record.
    pub fn id(&self) -> String { format!("{}@{}", self.name, self.version) }
}

/// An asset name: lowercase letters, digits and dashes (also its directory and tag prefix).
pub fn valid_name(n: &str) -> bool {
    !n.is_empty() && !n.starts_with('-') && n.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn valid_version(v: &str) -> bool {
    !v.is_empty() && v.bytes().all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b)) && !v.contains("..")
}

/// A file path inside the asset directory: relative, no `..`.
fn valid_file(f: &str) -> bool {
    !f.is_empty() && !f.starts_with('/') && f.split('/').all(|s| !s.is_empty() && s != "." && s != "..")
}

/// Parses `name@version`.
pub fn parse_id(id: &str) -> Result<(String, String)> {
    match id.split_once('@') {
        Some((n, v)) if valid_name(n) && valid_version(v) => Ok((n.into(), v.into())),
        _ => Err(Error::Invalid(format!("{id:?} is not name@version"))),
    }
}

pub fn parse(path: &str, text: &str) -> Result<Manifest> {
    let bad = |msg: String| Error::Manifest { path: path.into(), msg };
    let m: Manifest = serde_yaml::from_str(text).map_err(|e| bad(e.to_string()))?;
    if m.manifest == 0 || m.manifest > MANIFEST {
        return Err(bad(format!("manifest {}; this dat reads 1 to {MANIFEST}", m.manifest)));
    }
    if let Some(k) = m.extra.keys().find(|k| !k.starts_with("x-")) {
        return Err(bad(format!("unknown field `{k}` (author fields go under `x-…`)")));
    }
    if !valid_name(&m.name) { return Err(bad(format!("invalid name {:?}", m.name))) }
    if !valid_version(&m.version) { return Err(bad(format!("invalid version {:?}", m.version))) }
    if let Some(f) = m.files.iter().find(|f| !valid_file(f)) { return Err(bad(format!("invalid file {f:?}"))) }
    Ok(m)
}

/// An asset's manifest and its files' text, in manifest order.
#[derive(Debug, Clone, Serialize)]
pub struct Asset {
    #[serde(flatten)]
    pub manifest: Manifest,
    pub files: BTreeMap<String, String>,
    /// The commit the files were read from (`None`: the working tree).
    pub commit: Option<String>,
}

pub struct Catalogue { dir: PathBuf }

impl Catalogue {
    pub fn new(dir: impl Into<PathBuf>) -> Self { Catalogue { dir: dir.into() } }

    pub fn dir(&self) -> &Path { &self.dir }

    /// Every asset in the working tree (the checked-out catalogue). A broken manifest is an error,
    /// not a skipped asset: the catalogue is reviewed, a typo there should fail loudly.
    pub fn list(&self) -> Result<Vec<Manifest>> {
        let mut out = vec![];
        for e in std::fs::read_dir(&self.dir)? {
            let e = e?;
            let name = e.file_name().to_string_lossy().into_owned();
            let path = e.path().join("asset.yaml");
            if name.starts_with('.') || !path.is_file() { continue }
            let m = parse(&format!("{name}/asset.yaml"), &std::fs::read_to_string(&path)?)?;
            if m.name != name {
                return Err(Error::Manifest { path: format!("{name}/asset.yaml"), msg: format!("name {} must match its directory", m.name) });
            }
            out.push(m);
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// Assets whose name, kind, description or text files contain every word of `query`
    /// (case-insensitive). Executable assets match on their manifest only.
    // ponytail: linear scan reading every text file; an index when the catalogue passes ~200 assets (ADR 0015).
    pub fn search(&self, query: &str, kind: Option<Kind>) -> Result<Vec<Manifest>> {
        let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        let mut out = vec![];
        for m in self.list()? {
            if kind.is_some_and(|k| k != m.kind) { continue }
            let mut hay = format!("{} {} {}", m.name, m.kind.label(), m.description);
            if !m.kind.executable() {
                for f in &m.files {
                    hay.push(' ');
                    hay.push_str(&std::fs::read_to_string(self.dir.join(&m.name).join(f)).unwrap_or_default());
                }
            }
            let hay = hay.to_lowercase();
            if words.iter().all(|w| hay.contains(w.as_str())) { out.push(m) }
        }
        Ok(out)
    }

    /// A text asset for an agent: the working tree's version, or the tagged one. Executable
    /// assets are refused here whatever the version (ADR 0008).
    pub fn get(&self, name: &str, version: Option<&str>) -> Result<Asset> {
        if !valid_name(name) { return Err(Error::NotFound(name.into())) }
        let asset = match version {
            Some(v) => self.at_tag(name, v)?,
            None => {
                let dir = self.dir.join(name);
                let text = std::fs::read_to_string(dir.join("asset.yaml")).map_err(|_| Error::NotFound(name.into()))?;
                let manifest = parse(&format!("{name}/asset.yaml"), &text)?;
                if manifest.kind.executable() { return Err(Error::Executable(manifest.id(), manifest.kind.label())) }
                let mut files = BTreeMap::new();
                for f in &manifest.files { files.insert(f.clone(), std::fs::read_to_string(dir.join(f))?); }
                Asset { manifest, files, commit: None }
            }
        };
        if asset.manifest.kind.executable() { return Err(Error::Executable(asset.manifest.id(), asset.manifest.kind.label())) }
        Ok(asset)
    }

    /// The asset as tag `name@version` holds it, whatever its kind. Job start uses this for
    /// executable assets after [`crate::signing::verify_tag`]; agents only reach it through [`Self::get`].
    pub fn at_tag(&self, name: &str, version: &str) -> Result<Asset> {
        let id = format!("{name}@{version}");
        parse_id(&id)?;
        let commit = git(&self.dir, &["rev-parse", "--verify", "--quiet", &format!("refs/tags/{id}^{{commit}}")], &[])
            .map_err(|_| Error::NotFound(id.clone()))?.trim().to_string();
        let show = |f: &str| git(&self.dir, &["show", &format!("{commit}:{name}/{f}")], &[]);
        let manifest = parse(&format!("{id}:{name}/asset.yaml"), &show("asset.yaml").map_err(|_| Error::NotFound(id.clone()))?)?;
        if manifest.name != name || manifest.version != version {
            return Err(Error::Manifest { path: format!("{id}:{name}/asset.yaml"), msg: format!("says {}", manifest.id()) });
        }
        let mut files = BTreeMap::new();
        for f in &manifest.files { files.insert(f.clone(), show(f)?); }
        Ok(Asset { manifest, files, commit: Some(commit) })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn sh(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git").arg("-C").arg(dir)
            .args(["-c", "user.email=t@t", "-c", "user.name=t", "-c", "tag.gpgSign=false", "-c", "commit.gpgSign=false"])
            .args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    pub fn write_asset(dir: &Path, name: &str, kind: &str, version: &str, body: &str) {
        let d = dir.join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("asset.yaml"), format!("manifest: 1\nname: {name}\nkind: {kind}\nversion: {version}\n\
            description: {name} asset\nfiles: [BODY.md]\n")).unwrap();
        std::fs::write(d.join("BODY.md"), body).unwrap();
    }

    /// A catalogue repo with a skill (tagged 1.0.0, then 1.1.0 in the tree), a prompt and a hook.
    pub fn catalogue() -> tempfile::TempDir {
        let t = tempfile::tempdir().unwrap();
        let d = t.path();
        sh(d, &["init", "-q"]);
        write_asset(d, "repo-conventions", "skill", "1.0.0", "Use red-first tests.");
        write_asset(d, "judge", "prompt", "0.1.0", "Is the agent looping?");
        write_asset(d, "fmt-hook", "hook", "1.0.0", "#!/bin/sh\ncargo fmt\n");
        sh(d, &["add", "."]);
        sh(d, &["commit", "-qm", "one"]);
        sh(d, &["tag", "-a", "-m", "v", "repo-conventions@1.0.0"]);
        write_asset(d, "repo-conventions", "skill", "1.1.0", "Use red-first tests and property tests.");
        sh(d, &["commit", "-qam", "two"]);
        t
    }

    #[test]
    fn search_matches_every_word_in_manifest_or_text() {
        let t = catalogue();
        let c = Catalogue::new(t.path());
        let names = |q: &str, k: Option<Kind>| c.search(q, k).unwrap().into_iter().map(|m| m.name).collect::<Vec<_>>();
        assert_eq!(names("PROPERTY tests", None), ["repo-conventions"]);
        assert_eq!(names("looping", Some(Kind::Prompt)), ["judge"]);
        assert!(names("looping", Some(Kind::Skill)).is_empty());
        // a hook is found by its manifest, never by the code it runs
        assert_eq!(names("hook", None), ["fmt-hook"]);
        assert!(names("cargo fmt", None).is_empty());
    }

    #[test]
    fn get_serves_tree_or_tag_and_refuses_executables() {
        let t = catalogue();
        let c = Catalogue::new(t.path());
        let now = c.get("repo-conventions", None).unwrap();
        assert_eq!((now.manifest.version.as_str(), now.commit.is_none()), ("1.1.0", true));
        let old = c.get("repo-conventions", Some("1.0.0")).unwrap();
        assert_eq!(old.files["BODY.md"], "Use red-first tests.");
        assert!(old.commit.is_some());
        assert!(matches!(c.get("repo-conventions", Some("9.9.9")), Err(Error::NotFound(_))));
        assert!(matches!(c.get("fmt-hook", None), Err(Error::Executable(..))));
        assert!(matches!(c.get("../etc", None), Err(Error::NotFound(_))));
    }

    #[test]
    fn manifest_refuses_unknown_fields_and_bad_paths() {
        let ok = "manifest: 1\nname: a\nkind: skill\nversion: 1.0.0\nfiles: [S.md]\nx-owner: me\n";
        assert_eq!(parse("a", ok).unwrap().extra.len(), 1);
        assert!(parse("a", &ok.replace("x-owner", "owner")).is_err());
        assert!(parse("a", &ok.replace("S.md", "../S.md")).is_err());
        assert!(parse("a", &ok.replace("manifest: 1", "manifest: 2")).is_err());
        assert!(parse("a", &ok.replace("kind: skill", "kind: binary")).is_err());
        assert_eq!(parse_id("a-b@1.2.3").unwrap(), ("a-b".into(), "1.2.3".into()));
        assert!(parse_id("a-b").is_err() && parse_id("A@1").is_err());
    }
}
