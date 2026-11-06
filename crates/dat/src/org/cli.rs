//! `dat org login|logout|whoami`: each command as a function returning its text (spec §7.5).
use super::client::OrgClient;
use super::files::{self, Linked};
use anyhow::{bail, Context, Result};
use dat_org::wire::{Kind, RelayQuotas, Scope, Whoami};
use std::path::Path;

/// A token file's text: `-` is stdin.
fn read_token_text(f: &Path) -> Result<String> {
    if f == Path::new("-") {
        use std::io::Read;
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s).context("token from stdin")?;
        Ok(s)
    } else {
        std::fs::read_to_string(f).with_context(|| f.display().to_string())
    }
}

fn scopes(s: &[Scope]) -> String {
    s.iter()
        .map(|s| serde_json::to_value(s).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Decision 6: the binding checked before any call, then `whoami`, then the kind and org checked, then
/// org.json and token written under one lock, where the binding is checked again (decision 12).
pub async fn login(root: &Path, url: &str, token_file: &Path) -> Result<String> {
    let tf = dat_org::token::read_token_file(&read_token_text(token_file)?)?;
    let org = dat_org::token::org_of(&tf.token).context("token file: not a dat org token")?.to_string();
    if let Some(l) = files::linked(root)? {
        if l.org_id != org {
            bail!("{}", files::other_org(&l));
        }
    }
    let client = OrgClient::new(url, &tf.token)?;
    let w = client.whoami().await?;
    if w.kind == Kind::Machine {
        bail!(
            "{} is a machine token: a machine token belongs on a worker: \
             `dat worker connector relay token --token-file <f>` there",
            w.handle
        );
    }
    if w.org_id != org {
        bail!("the service answered for org {} ({}), but the token names org {org}", w.org_name, w.org_id);
    }
    let l = Linked { url: client.url().to_string(), org_id: w.org_id, org_name: w.org_name, handle: w.handle };
    files::save(root, &l, &tf.token)?;
    Ok(format!("linked to {} ({}) as {} [{}]", l.org_name, l.org_id, l.handle, scopes(&w.scopes)))
}

/// Deletes the token; `forget` also drops org.json, refused while installed store items (decision 5) name it.
pub fn logout(root: &Path, forget: bool) -> Result<String> {
    let Some(l) = files::linked(root)? else {
        let had = files::forget_token(root)?;
        return Ok(if had { "deleted the token; no org was linked".into() } else { "not linked to an org".into() });
    };
    if !forget {
        let had = files::forget_token(root)?;
        let what = if had { "logged out of" } else { "already logged out of" };
        return Ok(format!("{what} {}; org.json kept (installed store items name it)", l.org_name));
    }
    let items = files::bound_items(root, &l.org_id)?;
    if !items.is_empty() {
        let list: Vec<String> = items.iter().map(|id| format!("  {id}: dat store remove {id}")).collect();
        bail!(
            "installed items come from org {}'s store; remove them first, then `dat org logout --forget`:\n{}",
            l.org_name,
            list.join("\n")
        );
    }
    files::forget_all(root)?;
    Ok(format!("unlinked from {}", l.org_name))
}

fn quotas(q: &RelayQuotas) -> String {
    let mib = |b: u64| if b.is_multiple_of(1 << 20) { format!("{} MiB", b >> 20) } else { format!("{b} B") };
    format!(
        "rooms {}/token, {}/org, splices {}/room, rate {}/s, burst {}, dials {}/min per IP, pending {} per IP",
        q.rooms_per_token,
        q.rooms_per_org,
        q.splices_per_room,
        mib(q.room_rate),
        mib(q.room_burst),
        q.dials_per_ip_per_min,
        q.pending_per_ip
    )
}

fn whoami_text(w: &Whoami) -> String {
    let kind = match w.kind {
        Kind::Member => "member",
        Kind::Machine => "machine",
    };
    let expires = w.expires_at.map_or("no expiry".to_string(), |at| format!("expires {}", dat_org::day::rfc3339(at)));
    [
        format!("org {} ({})", w.org_name, w.org_id),
        format!("handle {}", w.handle),
        format!("kind {kind}"),
        format!("scopes {}", scopes(&w.scopes)),
        format!("token {}", w.token_id),
        expires,
        format!("relay quotas: {}", quotas(&w.quotas)),
        format!("relay bytes today: {}", w.used.relay_bytes_today),
    ]
    .join("\n")
}

/// The org, handle, scopes, expiry and quotas of this install's token.
pub async fn whoami(root: &Path, json: bool) -> Result<String> {
    let w = OrgClient::from_root(root)?.whoami().await?;
    Ok(if json { serde_json::to_string_pretty(&w)? } else { whoami_text(&w) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::org::files;
    use dat_org::testing::TestOrg;
    use std::path::PathBuf;

    async fn member_file(o: &TestOrg, handle: &str, dir: &Path) -> PathBuf {
        let m = o.mint_member(handle, false);
        let p = dir.join(format!("{handle}.token"));
        std::fs::write(&p, serde_json::to_vec(&dat_org::wire::TokenFile::from(&m)).unwrap()).unwrap();
        p
    }

    #[tokio::test]
    async fn login_writes_org_json_and_a_0600_token_and_whoami_reads_them() {
        let o = TestOrg::start().await;
        let root = tempfile::tempdir().unwrap();
        let f = member_file(&o, "alice", root.path()).await;
        let out = login(root.path(), &o.url, &f).await.unwrap();
        assert!(out.contains("linked to acme") && out.contains("as alice"), "{out}");
        let l = files::linked(root.path()).unwrap().unwrap();
        assert_eq!((l.org_name.as_str(), l.handle.as_str(), l.org_id.as_str()), ("acme", "alice", o.org_id.as_str()));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(files::dir(root.path()).join("token")).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(!std::fs::read_to_string(files::dir(root.path()).join("org.json")).unwrap().contains("dat_org_"));
        let w = whoami(root.path(), false).await.unwrap();
        assert!(w.contains("handle alice"), "{w}");
        assert!(w.contains("no expiry") && w.contains("relay quotas: rooms 2/token, 20/org"), "{w}");
        assert!(!w.contains("dat_org_"), "never the token: {w}");
        let j: serde_json::Value = serde_json::from_str(&whoami(root.path(), true).await.unwrap()).unwrap();
        assert_eq!(j["handle"], "alice");
    }

    #[tokio::test]
    async fn a_token_of_another_org_is_refused_before_any_call() {
        let o = TestOrg::start().await;
        let root = tempfile::tempdir().unwrap();
        login(root.path(), &o.url, &member_file(&o, "alice", root.path()).await).await.unwrap();
        let other = o.db.tx_now(|tx| dat_org::rules::create_org(tx, "globex", "boss", o.clock.now())).unwrap();
        let p = root.path().join("other.token");
        std::fs::write(&p, &other.token).unwrap();
        let e = login(root.path(), "http://127.0.0.1:9", &p).await.unwrap_err().to_string(); // port 9: nothing listens
        assert!(e.contains("this install is linked to org acme"), "{e}");
    }

    #[tokio::test]
    async fn a_machine_token_is_refused_on_a_laptop() {
        let o = TestOrg::start().await;
        let root = tempfile::tempdir().unwrap();
        let m = o.mint_machine("desk", None);
        let p = root.path().join("m.token");
        std::fs::write(&p, &m.token).unwrap();
        let e = login(root.path(), &o.url, &p).await.unwrap_err().to_string();
        assert!(e.contains("relay token --token-file"), "{e}");
        assert!(!e.contains(&m.token), "never the token: {e}");
        assert!(files::linked(root.path()).unwrap().is_none());
    }

    #[tokio::test]
    async fn logout_keeps_the_binding_and_forget_drops_it() {
        let o = TestOrg::start().await;
        let root = tempfile::tempdir().unwrap();
        login(root.path(), &o.url, &member_file(&o, "alice", root.path()).await).await.unwrap();
        let out = logout(root.path(), false).unwrap();
        assert!(out.contains("logged out of acme; org.json kept"), "{out}");
        assert!(files::token(root.path()).unwrap().is_none());
        assert!(files::linked(root.path()).unwrap().is_some());
        assert!(whoami(root.path(), false).await.unwrap_err().to_string().contains("dat org login"));
        let out = logout(root.path(), true).unwrap();
        assert!(out.contains("unlinked from acme"), "{out}");
        assert!(files::linked(root.path()).unwrap().is_none());
    }

    #[tokio::test]
    async fn two_concurrent_logins_for_different_orgs_bind_once() {
        let o = TestOrg::start().await;
        let other = o.db.tx_now(|tx| dat_org::rules::create_org(tx, "globex", "boss", o.clock.now())).unwrap();
        let root = tempfile::tempdir().unwrap();
        let a = member_file(&o, "alice", root.path()).await;
        let b = root.path().join("b.token");
        std::fs::write(&b, serde_json::to_vec(&dat_org::wire::TokenFile::from(&other)).unwrap()).unwrap();
        for _ in 0..10 {
            let _ = logout(root.path(), true);
            let (ra, rb) = tokio::join!(login(root.path(), &o.url, &a), login(root.path(), &o.url, &b));
            assert!(ra.is_ok() != rb.is_ok(), "exactly one binds: {ra:?} {rb:?}");
            let l = files::linked(root.path()).unwrap().unwrap();
            let t = files::token(root.path()).unwrap().unwrap();
            assert_eq!(dat_org::token::org_of(&t), Some(l.org_id.as_str()), "org.json and token agree");
        }
    }

    #[tokio::test]
    async fn a_stored_token_of_another_org_than_org_json_is_refused() {
        let root = tempfile::tempdir().unwrap();
        crate::org::files::save(root.path(), &files::Linked { url: "http://127.0.0.1:9".into(), org_id: "oaaaaaaaaaaaa".into(),
            org_name: "acme".into(), handle: "alice".into() }, &dat_org::token::new_token("oaaaaaaaaaaaa")).unwrap();
        std::fs::write(files::dir(root.path()).join("token"), dat_org::token::new_token("obbbbbbbbbbbb")).unwrap();
        let e = whoami(root.path(), false).await.unwrap_err().to_string();
        assert!(e.contains("not of org acme"), "{e}");
    }
}
