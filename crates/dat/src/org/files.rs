//! Client storage (spec §7.5): `data/org/org.json` (the link) and `data/org/token` (0600), in a 0700 dir,
//! every mutation and read under the dir's store lock (decision 12).
use anyhow::{bail, Context, Result};
use dat_remote::server::store;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const ORG_JSON: &str = "org.json";
const TOKEN: &str = "token";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Linked {
    pub url: String,
    pub org_id: String,
    pub org_name: String,
    pub handle: String,
}

/// `<root>/data/org` (0700 once written).
pub fn dir(root: &Path) -> PathBuf {
    root.join("data/org")
}

/// The store lock of `data/org/`; None when the dir doesn't exist (nothing stored, and a read creates nothing).
fn lock_if_present(root: &Path) -> Result<Option<std::fs::File>> {
    if !dir(root).is_dir() {
        return Ok(None);
    }
    Ok(Some(store::lock(&dir(root))?))
}

fn read_file(root: &Path, name: &str) -> Result<Option<Vec<u8>>> {
    let p = dir(root).join(name);
    match std::fs::read(&p) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| p.display().to_string()),
    }
}

fn read_linked(root: &Path) -> Result<Option<Linked>> {
    read_file(root, ORG_JSON)?
        .map(|b| serde_json::from_slice(&b).with_context(|| dir(root).join(ORG_JSON).display().to_string()))
        .transpose()
}

fn read_token(root: &Path) -> Result<Option<String>> {
    Ok(read_file(root, TOKEN)?
        .map(|b| String::from_utf8_lossy(&b).trim().to_string())
        .filter(|t| !t.is_empty()))
}

fn remove(root: &Path, name: &str) -> Result<bool> {
    let p = dir(root).join(name);
    match std::fs::remove_file(&p) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| p.display().to_string()),
    }
}

/// The refusal of a token for another org than the linked one (spec §7.5).
pub fn other_org(l: &Linked) -> String {
    format!("this install is linked to org {} ({}); `dat org logout --forget` first", l.org_name, l.org_id)
}

/// `org.json` (the link), under the store lock.
pub fn linked(root: &Path) -> Result<Option<Linked>> {
    let _lock = lock_if_present(root)?;
    read_linked(root)
}

/// `data/org/token`, under the store lock.
#[allow(dead_code)] // the commands read it with org.json (`linked_and_token`); tests read it alone
pub fn token(root: &Path) -> Result<Option<String>> {
    let _lock = lock_if_present(root)?;
    read_token(root)
}

/// Both, read together under one lock (decision 12).
pub fn linked_and_token(root: &Path) -> Result<(Option<Linked>, Option<String>)> {
    let _lock = lock_if_present(root)?;
    Ok((read_linked(root)?, read_token(root)?))
}

/// org.json and token, each written atomically with mode 0600, both inside one store lock; refused when a
/// different org is linked by then (decision 12).
pub fn save(root: &Path, l: &Linked, token: &str) -> Result<()> {
    if dat_org::token::org_of(token) != Some(l.org_id.as_str()) {
        bail!("the token does not belong to org {} ({})", l.org_name, l.org_id);
    }
    let _lock = store::lock(&dir(root))?;
    if let Some(cur) = read_linked(root)? {
        if cur.org_id != l.org_id {
            bail!("{}", other_org(&cur));
        }
    }
    store::write_atomic(&dir(root).join(ORG_JSON), &serde_json::to_vec_pretty(l)?)?;
    store::write_atomic(&dir(root).join(TOKEN), format!("{token}\n").as_bytes())
}

/// Deletes the token only; Ok(false) when there was none.
pub fn forget_token(root: &Path) -> Result<bool> {
    let Some(_lock) = lock_if_present(root)? else { return Ok(false) };
    remove(root, TOKEN)
}

/// Deletes token and org.json.
pub fn forget_all(root: &Path) -> Result<()> {
    let Some(_lock) = lock_if_present(root)? else { return Ok(()) };
    remove(root, TOKEN)?;
    remove(root, ORG_JSON)?;
    Ok(())
}

/// Decision 5: installed items (and, from spec B on, resumable runs) bound to `org_id`. R3 reads spec B's
/// `data/installed.json` when it exists: the ids whose `source.store.org_id` is `org_id`, sorted.
pub fn bound_items(root: &Path, org_id: &str) -> Result<Vec<String>> {
    let p = root.join("data/installed.json");
    let b = match std::fs::read(&p) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| p.display().to_string()),
    };
    let items: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(&b).with_context(|| p.display().to_string())?;
    let mut ids: Vec<String> = items
        .into_iter()
        .filter(|(_, item)| item.pointer("/source/store/org_id").and_then(|o| o.as_str()) == Some(org_id))
        .map(|(id, _)| id)
        .collect();
    ids.sort();
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forget_is_refused_while_store_items_from_that_org_are_installed() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("data")).unwrap();
        std::fs::write(root.path().join("data/installed.json"), serde_json::to_vec(&serde_json::json!({
            "alice/pdf-forms": {"kind": "skill", "source": {"store": {"org_id": "oaaaaaaaaaaaa"}}},
            "git:host/x": {"kind": "package", "source": {"git": {"url": "https://host/x", "ref": "main", "subdir": ""}}},
            "bob/other": {"kind": "skill", "source": {"store": {"org_id": "obbbbbbbbbbbb"}}}
        })).unwrap()).unwrap();
        assert_eq!(bound_items(root.path(), "oaaaaaaaaaaaa").unwrap(), ["alice/pdf-forms"]);
        save(root.path(), &Linked { url: "https://org.example".into(), org_id: "oaaaaaaaaaaaa".into(), org_name: "acme".into(), handle: "alice".into() },
             &dat_org::token::new_token("oaaaaaaaaaaaa")).unwrap();
        let e = super::super::cli::logout(root.path(), true).unwrap_err().to_string();
        assert!(e.contains("alice/pdf-forms") && e.contains("dat store remove alice/pdf-forms"), "{e}");
        assert!(linked(root.path()).unwrap().is_some(), "nothing changed");
        std::fs::remove_file(root.path().join("data/installed.json")).unwrap();
        assert!(bound_items(root.path(), "oaaaaaaaaaaaa").unwrap().is_empty(), "no file: nothing installed");
    }

    #[test]
    fn save_refuses_another_org_and_a_token_that_disagrees() {
        let root = tempfile::tempdir().unwrap();
        let l = |org: &str| Linked { url: "https://org.example".into(), org_id: org.into(), org_name: "acme".into(), handle: "alice".into() };
        let e = save(root.path(), &l("oaaaaaaaaaaaa"), &dat_org::token::new_token("obbbbbbbbbbbb")).unwrap_err().to_string();
        assert!(e.contains("does not belong"), "{e}");
        assert!(linked(root.path()).unwrap().is_none() && token(root.path()).unwrap().is_none());
        save(root.path(), &l("oaaaaaaaaaaaa"), &dat_org::token::new_token("oaaaaaaaaaaaa")).unwrap();
        let e = save(root.path(), &l("obbbbbbbbbbbb"), &dat_org::token::new_token("obbbbbbbbbbbb")).unwrap_err().to_string();
        assert!(e.contains("this install is linked to org acme"), "{e}");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(dir(root.path())).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::metadata(dir(root.path()).join("org.json")).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(forget_token(root.path()).unwrap());
        assert!(!forget_token(root.path()).unwrap(), "no token the second time");
        forget_all(root.path()).unwrap();
        assert!(linked(root.path()).unwrap().is_none());
    }
}
