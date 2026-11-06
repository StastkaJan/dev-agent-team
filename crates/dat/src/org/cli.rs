//! `dat org login|logout|whoami`: each command as a function returning its text (spec §7.5).
use super::client::{OrgClient, OrgError};
use super::files::{self, Linked};
use anyhow::{bail, Context, Result};
use dat_org::wire::{Kind, MintRequest, RecoverRequest, RelayQuotas, Scope, SelfRequest, TokenInfo, Whoami};
use std::path::Path;

/// The longest token file read, stdin included: a JSON token file is a few hundred bytes.
const TOKEN_FILE_MAX: u64 = 64 * 1024;

/// A token file's text, at most `TOKEN_FILE_MAX` bytes: `-` is stdin. Errors name the file, never its
/// content. `dat org login` and `dat worker connector relay init|token` read token files with it.
pub(crate) fn read_token_text(f: &Path) -> Result<String> {
    use std::io::Read as _;
    let stdin = f == Path::new("-");
    let name = if stdin { "stdin".to_string() } else { f.display().to_string() };
    let mut text = String::new();
    let read = if stdin {
        std::io::stdin().take(TOKEN_FILE_MAX + 1).read_to_string(&mut text)
    } else {
        std::fs::File::open(f).and_then(|h| h.take(TOKEN_FILE_MAX + 1).read_to_string(&mut text))
    };
    read.map_err(|e| anyhow::anyhow!("{name}: {e}"))?;
    if text.len() as u64 > TOKEN_FILE_MAX {
        bail!("{name}: too long for a token file");
    }
    Ok(text)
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
    let tf = dat_org::token::read_token_file(&read_token_text(token_file)?).with_context(|| token_file.display().to_string())?;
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
    // R3 has no store, so nothing installs items concurrently. Plan B3 (`dat store install`) must hold the
    // data/org store lock across this check and `forget_all`, and take it when it binds an item to the org.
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
        format!("relay bytes today: {}", size(w.used.relay_bytes_today)),
    ]
    .join("\n")
}

/// The org, handle, scopes, expiry and quotas of this install's token.
pub async fn whoami(root: &Path, json: bool) -> Result<String> {
    let w = OrgClient::from_root(root)?.whoami().await.map_err(relogin)?;
    Ok(if json { serde_json::to_string_pretty(&w)? } else { whoami_text(&w) })
}

/// A 401 on the stored token (revoked or expired) says how to link again.
fn relogin(e: anyhow::Error) -> anyhow::Error {
    if e.downcast_ref::<OrgError>().is_some_and(|o| o.status == 401) {
        e.context(
            "the org service refused this install's token (revoked or expired): mint another \
             (`dat org token self` where a token still works, or ask an admin for `dat org token recover`), \
             then `dat org login --url <url> --token-file <file>`",
        )
    } else {
        e
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Decision 1: the end of that UTC day; refused unless after `now`.
pub fn parse_expires(date: &str, now: i64) -> Result<i64> {
    let end = dat_org::day::day_start(date).context("--expires")? + 86_400;
    if end <= now {
        bail!("--expires {date}: that day is over (UTC); name a day from today on");
    }
    Ok(end)
}

pub enum Mint<'a> {
    Create { handle: &'a str, admin: bool, machine: bool },
    SelfToken,
    Recover { handle: &'a str, admin: bool },
}

fn kind_name(k: Kind) -> &'static str {
    match k {
        Kind::Member => "member",
        Kind::Machine => "machine",
    }
}

fn expiry(at: Option<i64>) -> String {
    at.map_or("no expiry".to_string(), |at| format!("expires {}", dat_org::day::rfc3339(at)))
}

/// Writes a JSON token file, 0600; an existing file is refused.
fn write_token_file(out: &Path, m: &dat_org::wire::Minted) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let unsaved = || format!("{}: the minted token {} is not saved; revoke it with `dat org token revoke {}`", out.display(), m.id, m.id);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(out)
        .with_context(unsaved)?;
    // From here the file is ours: a failed write removes it, so no partial token file stays.
    let written = serde_json::to_vec_pretty(&dat_org::wire::TokenFile::from(m))
        .map_err(anyhow::Error::from)
        .and_then(|body| Ok(f.write_all(&body)?))
        .and_then(|()| Ok(f.sync_all()?));
    if let Err(e) = written {
        drop(f);
        let _ = std::fs::remove_file(out);
        return Err(e.context(unsaved()));
    }
    Ok(())
}

/// Decisions 1-3: mints, then prints the token once or writes it to `out` (refused before the call when
/// `out` exists, so nothing is minted).
pub async fn token_mint(root: &Path, m: Mint<'_>, expires: Option<&str>, out: Option<&Path>) -> Result<String> {
    let expires_at = expires.map(|d| parse_expires(d, unix_now())).transpose()?;
    if let Some(out) = out {
        if out.symlink_metadata().is_ok() {
            bail!("{} exists: a token file is never overwritten", out.display());
        }
    }
    let client = OrgClient::from_root(root)?;
    let minted = match m {
        Mint::Create { handle, admin, machine } => {
            if admin && machine {
                bail!("--admin and --machine exclude each other: a machine token holds `relay` only");
            }
            let handle = if machine && !handle.starts_with("machine-") {
                format!("machine-{handle}")
            } else {
                handle.to_string()
            };
            let kind = if machine { Kind::Machine } else { Kind::Member };
            client.mint(&MintRequest { handle, kind, admin, expires_at }).await.map_err(relogin)?
        }
        Mint::SelfToken => client.mint_self(&SelfRequest { expires_at }).await.map_err(relogin)?,
        Mint::Recover { handle, admin } => client.recover(handle, &RecoverRequest { admin, expires_at }).await.map_err(relogin)?,
    };
    let about = format!(
        "id {}\nhandle {}\nkind {}\nscopes {}\n{}",
        minted.id,
        minted.handle,
        kind_name(minted.kind),
        scopes(&minted.scopes),
        expiry(minted.expires_at)
    );
    match out {
        Some(out) => {
            write_token_file(out, &minted)?;
            Ok(format!("wrote {} (0600)\n{about}", out.display()))
        }
        None => Ok(format!("token {}\n{about}\nshown once: store it now", minted.token)),
    }
}

fn time_or(at: Option<i64>, none: &str) -> String {
    at.map_or(none.to_string(), dat_org::day::rfc3339)
}

/// Live tokens of the org (admin) or of the caller's handle, every one ever minted with `all`; the
/// caller's own row says "(this token)". Live is the default: a handle's history (rotation, or a stolen
/// token's churn) can outgrow the 1 MiB answer cap, its live tokens can't (20 at most).
pub async fn token_list(root: &Path, json: bool, all: bool) -> Result<String> {
    let client = OrgClient::from_root(root)?;
    let list = if all { client.list().await } else { client.list_where(None, true).await }.map_err(relogin)?;
    if json {
        return Ok(serde_json::to_string_pretty(&list)?);
    }
    let mine = client.whoami().await.map_err(relogin)?.token_id;
    let mut rows = vec![[
        "id", "handle", "kind", "scopes", "created", "expires", "last used", "revoked",
    ]
    .map(String::from)
    .to_vec()];
    for t in &list.tokens {
        let mut revoked = time_or(t.revoked_at, "-");
        if t.id == mine {
            revoked.push_str("  (this token)");
        }
        rows.push(vec![
            t.id.clone(),
            t.handle.clone(),
            kind_name(t.kind).into(),
            scopes(&t.scopes).replace(", ", ","),
            dat_org::day::rfc3339(t.created_at),
            time_or(t.expires_at, "never"),
            time_or(t.last_used_at, "never"),
            revoked,
        ]);
    }
    Ok(table(&rows))
}

/// Columns padded to their widest cell, two spaces apart.
fn table(rows: &[Vec<String>]) -> String {
    let n = rows.iter().map(Vec::len).max().unwrap_or(0);
    let widths: Vec<usize> =
        (0..n).map(|i| rows.iter().filter_map(|r| r.get(i)).map(|c| c.chars().count()).max().unwrap_or(0)).collect();
    rows.iter()
        .map(|r| {
            r.iter()
                .enumerate()
                .map(|(i, c)| if i + 1 == r.len() { c.clone() } else { format!("{c:<w$}", w = widths[i]) })
                .collect::<Vec<_>>()
                .join("  ")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Decision 4: `compromised` previews what goes (the target, and every live token of a member's handle),
/// says when no admin token would remain, and asks `confirm` first. A non-admin caller gets the service's
/// `forbidden` (the call is made anyway).
pub async fn token_revoke(
    root: &Path,
    id: &str,
    compromised: bool,
    confirm: &mut dyn FnMut(&str) -> bool,
) -> Result<String> {
    let client = OrgClient::from_root(root)?;
    if !dat_org::token::is_token_id(id) {
        // Never sent nor echoed: a token pasted in its place must not reach a URL or come back.
        bail!("no such token in this org: nothing revoked (a token id is t + 12 characters, from `dat org token list`)")
    }
    if compromised {
        let me = client.whoami().await.map_err(relogin)?;
        if me.scopes.contains(&Scope::Admin) {
            // The target with a count of the admins left, and its handle's live tokens: never a list
            // that can outgrow the 1 MiB answer cap (a stolen admin token can mint thousands of admins).
            let detail = match client.token(id).await {
                Ok(t) => t,
                Err(e) if e.downcast_ref::<OrgError>().is_some_and(|o| o.status == 404) => {
                    // The id isn't echoed: a token pasted in its place must not come back.
                    bail!("no such token in this org: nothing revoked")
                }
                Err(e) => return Err(relogin(e)),
            };
            let target = detail.token;
            let goes: Vec<TokenInfo> = match target.kind {
                Kind::Member => {
                    let live = client.list_where(Some(&target.handle), true).await.map_err(relogin)?.tokens;
                    let mut goes = vec![target.clone()];
                    goes.extend(live.into_iter().filter(|t| t.id != target.id));
                    goes
                }
                Kind::Machine => vec![target.clone()],
            };
            let admins_left = detail.admins_left > 0;
            let mut q = format!("revoke as compromised ({} token(s) of {}):\n", goes.len(), target.handle);
            for t in &goes {
                q.push_str(&format!(
                    "  {}  {}  {}  {}\n",
                    t.id,
                    kind_name(t.kind),
                    scopes(&t.scopes).replace(", ", ","),
                    if t.id == me.token_id { "(this token)" } else { "" }
                ));
            }
            if !admins_left {
                q.push_str(&format!("this leaves {} with no admin token\n", me.org_name));
            }
            q.push_str("revoke them? [y/N]");
            if !confirm(&q) {
                bail!("not revoked");
            }
        }
    }
    let r = client.revoke(id, compromised).await.map_err(relogin)?;
    if r.revoked.is_empty() {
        return Ok(format!("{id} was already revoked"));
    }
    let mut out = format!("revoked {}", r.revoked.join(", "));
    if compromised {
        out.push_str(&format!("\ncleared marks: {}", if r.cleared_marks.is_empty() { "none".into() } else { r.cleared_marks.len().to_string() }));
        if r.actions.is_empty() {
            out.push_str("\nactions of the revoked tokens: none");
        } else {
            out.push_str("\nactions of the revoked tokens:");
            for a in &r.actions {
                out.push_str(&format!("\n  {}  {}  {}", dat_org::day::rfc3339(a.at), a.kind, a.subject));
            }
        }
        if r.actions_omitted > 0 {
            out.push_str(&format!("\n  ... and {} older (`dat org audit`)", r.actions_omitted));
        }
    }
    if r.no_admin_left {
        out.push_str("\nno admin token is left");
    }
    if let Some(h) = &r.hint {
        out.push_str(&format!("\n{h}"));
    }
    Ok(out)
}

/// Bytes in B, KiB, MiB or GiB.
fn size(b: u64) -> String {
    const UNITS: [&str; 3] = ["KiB", "MiB", "GiB"];
    if b < 1024 {
        return format!("{b} B");
    }
    let mut v = b as f64 / 1024.0;
    let mut u = 0;
    while v >= 1024.0 && u + 1 < UNITS.len() {
        v /= 1024.0;
        u += 1;
    }
    format!("{v:.1} {}", UNITS[u])
}

fn check_day(flag: &str, d: &str) -> Result<()> {
    dat_org::day::day_start(d).with_context(|| flag.to_string()).map(|_| ())
}

/// Relay bytes and splices per token per day (admin); the last 30 days by default.
pub async fn usage(root: &Path, from: Option<&str>, to: Option<&str>, json: bool) -> Result<String> {
    let now = unix_now();
    let from = from.map_or_else(|| dat_org::day::utc_day(now - 29 * 86_400), str::to_string);
    let to = to.map_or_else(|| dat_org::day::utc_day(now), str::to_string);
    check_day("--from", &from)?;
    check_day("--to", &to)?;
    let list = OrgClient::from_root(root)?.usage(&from, &to).await.map_err(relogin)?;
    if json {
        return Ok(serde_json::to_string_pretty(&list)?);
    }
    if list.days.is_empty() {
        return Ok(format!("no relay usage from {from} to {to}"));
    }
    let mut rows = vec![["day", "handle", "token", "in", "out", "splices"].map(String::from).to_vec()];
    for d in &list.days {
        rows.push(vec![
            d.day.clone(),
            d.handle.clone(),
            d.token_id.clone(),
            size(d.bytes_in),
            size(d.bytes_out),
            d.splices.to_string(),
        ]);
    }
    Ok(table(&rows))
}

/// Token and recovery events (admin) since a UTC day; 30 days ago by default.
pub async fn audit(root: &Path, since: Option<&str>, json: bool) -> Result<String> {
    let since_day = since.map_or_else(|| dat_org::day::utc_day(unix_now() - 30 * 86_400), str::to_string);
    let since_at = dat_org::day::day_start(&since_day).context("--since")?;
    let list = OrgClient::from_root(root)?.audit(since_at).await.map_err(relogin)?;
    if json {
        return Ok(serde_json::to_string_pretty(&list)?);
    }
    if list.events.is_empty() {
        return Ok(format!("no audit events since {since_day}"));
    }
    let mut rows = vec![["time", "actor", "kind", "subject", "detail"].map(String::from).to_vec()];
    for e in &list.events {
        rows.push(vec![
            dat_org::day::rfc3339(e.at),
            e.actor.clone(),
            e.kind.clone(),
            e.subject.clone(),
            e.detail.to_string(),
        ]);
    }
    Ok(table(&rows))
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

    async fn login_with(o: &TestOrg, m: &dat_org::wire::Minted) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let p = root.path().join("login.token");
        std::fs::write(&p, serde_json::to_vec(&dat_org::wire::TokenFile::from(m)).unwrap()).unwrap();
        login(root.path(), &o.url, &p).await.unwrap();
        root
    }

    async fn linked_as(o: &TestOrg, handle: &str, admin: bool) -> tempfile::TempDir {
        login_with(o, &o.mint_member(handle, admin)).await
    }

    async fn linked_as_admin(o: &TestOrg) -> tempfile::TempDir {
        login_with(o, &o.admin).await
    }

    async fn me(root: &Path) -> dat_org::wire::Whoami {
        OrgClient::from_root(root).unwrap().whoami().await.unwrap()
    }

    #[tokio::test]
    async fn create_prints_the_token_once_or_writes_a_0600_file() {
        let o = TestOrg::start().await;
        let admin = linked_as_admin(&o).await;
        let out = token_mint(admin.path(), Mint::Create { handle: "bob", admin: false, machine: false }, None, None).await.unwrap();
        assert!(out.lines().any(|l| l.starts_with("token dat_org_")) && out.contains("shown once"), "{out}");
        let f = admin.path().join("desk.token");
        let out = token_mint(admin.path(), Mint::Create { handle: "desk-pc", admin: false, machine: true }, Some("2099-12-31"), Some(&f)).await.unwrap();
        assert!(!out.contains("dat_org_"), "{out}");
        let tf = dat_org::token::read_token_file(&std::fs::read_to_string(&f).unwrap()).unwrap();
        assert_eq!(tf.handle.as_deref(), Some("machine-desk-pc"));
        assert_eq!(tf.expires_at, Some(dat_org::day::day_start("2099-12-31").unwrap() + 86_400));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(token_mint(admin.path(), Mint::Create { handle: "x", admin: false, machine: true }, None, Some(&f)).await.is_err(), "never overwrites");
        let list: dat_org::wire::TokenList = serde_json::from_str(&token_list(admin.path(), true, false).await.unwrap()).unwrap();
        assert!(!list.tokens.iter().any(|t| t.handle == "machine-x"), "refused before the call: nothing minted");
    }

    #[tokio::test]
    async fn a_member_rotates_alone_self_login_list_revoke() {
        let o = TestOrg::start().await;
        let laptop = linked_as(&o, "alice", false).await;
        let old_id = me(laptop.path()).await.token_id;
        let f = laptop.path().join("next.token");
        token_mint(laptop.path(), Mint::SelfToken, None, Some(&f)).await.unwrap();
        login(laptop.path(), &o.url, &f).await.unwrap();
        let new_id = me(laptop.path()).await.token_id;
        assert_ne!(old_id, new_id);
        let tokens: dat_org::wire::TokenList = serde_json::from_str(&token_list(laptop.path(), true, true).await.unwrap()).unwrap();
        let mut ids: Vec<_> = tokens.tokens.iter().map(|t| t.id.clone()).collect();
        ids.sort();
        let mut want = vec![old_id.clone(), new_id.clone()];
        want.sort();
        assert_eq!(ids, want, "its own handle's tokens only");
        let text = token_list(laptop.path(), false, false).await.unwrap();
        assert!(text.lines().any(|l| l.starts_with(&new_id) && l.contains("(this token)")), "{text}");
        let out = token_revoke(laptop.path(), &old_id, false, &mut |_| unreachable!("plain revoke asks nothing")).await.unwrap();
        assert!(out.contains(&old_id));
        // Live by default; --all adds the revoked one.
        for (all, n) in [(false, 1), (true, 2)] {
            let l: dat_org::wire::TokenList = serde_json::from_str(&token_list(laptop.path(), true, all).await.unwrap()).unwrap();
            assert_eq!(l.tokens.len(), n, "all={all}");
            assert!(l.tokens.iter().any(|t| t.id == new_id));
        }
        let e = token_revoke(laptop.path(), &old_id, true, &mut |_| true).await.unwrap_err().to_string();
        assert!(e.contains("forbidden"), "{e}");
        o.revoke(&new_id, false);
        let e = format!("{:#}", whoami(laptop.path(), false).await.unwrap_err());
        assert!(e.contains("unauthorized") && e.contains("refused this install's token") && e.contains("dat org login"), "{e}");
    }

    #[tokio::test]
    async fn compromised_lists_the_handles_tokens_asks_and_says_when_no_admin_is_left() {
        let o = TestOrg::start().await;
        let admin = linked_as_admin(&o).await;
        // The org's only admin handle holds two tokens.
        let f = admin.path().join("second.token");
        token_mint(admin.path(), Mint::SelfToken, None, Some(&f)).await.unwrap();
        let second = dat_org::token::read_token_file(&std::fs::read_to_string(&f).unwrap()).unwrap();
        let mut asked = String::new();
        let e = token_revoke(admin.path(), second.id.as_deref().unwrap(), true, &mut |q| { asked = q.to_string(); false }).await.unwrap_err();
        assert!(e.to_string().contains("not revoked"));
        assert!(asked.contains(&o.admin.id) && asked.contains(second.id.as_deref().unwrap()), "{asked}");
        assert!(asked.contains("this leaves acme with no admin token"), "{asked}");
        let out = token_revoke(admin.path(), second.id.as_deref().unwrap(), true, &mut |_| true).await.unwrap();
        assert!(out.contains("dat-org admin reset-admins"), "{out}");
    }

    /// The incident command works at any inventory size, live admins included (a stolen admin token can
    /// mint thousands): the preview reads the target with a count of the admins left, and its handle's
    /// live tokens, never a list the client refuses past 1 MiB.
    #[tokio::test]
    async fn compromised_reaches_delete_past_a_1_mib_inventory() {
        let o = TestOrg::start().await;
        let admin = linked_as_admin(&o).await;
        o.mint_many("filler", 6000, true);
        let alice = o.mint_member("alice", false);
        let thief = login_with(&o, &alice).await;
        for _ in 0..3 {
            token_mint(thief.path(), Mint::SelfToken, None, None).await.unwrap();
        }
        let client = OrgClient::from_root(admin.path()).unwrap();
        let e = format!("{:#}", client.list().await.unwrap_err());
        assert!(e.contains("over 1 MiB"), "the inventory, all live admins, is past the cap: {e}");
        let mut asked = String::new();
        let out = token_revoke(admin.path(), &alice.id, true, &mut |q| { asked = q.to_string(); true }).await.unwrap();
        assert!(asked.contains("4 token(s) of alice") && !asked.contains("no admin token"), "6001 admins stay: {asked}");
        assert!(out.starts_with("revoked ") && out.lines().next().unwrap().matches(", ").count() == 3, "{out}");
        let live = o.db.tx_now(|tx| dat_org::rules::live_tokens(tx, &o.org_id, "alice", o.clock.now())).unwrap();
        assert!(live.is_empty(), "every live successor is revoked: {live:?}");
        // A machine target with --yes (no question) reaches DELETE too.
        let desk = o.mint_machine("desk", None);
        let out = token_revoke(admin.path(), &desk.id, true, &mut |_| true).await.unwrap();
        assert!(out.starts_with(&format!("revoked {}", desk.id)), "{out}");
    }

    #[tokio::test]
    async fn compromised_with_an_unknown_id_is_refused_without_asking() {
        let o = TestOrg::start().await;
        let admin = linked_as_admin(&o).await;
        let e = token_revoke(admin.path(), "tzzzzzzzzzzzz", true, &mut |_| unreachable!("nothing to confirm")).await.unwrap_err();
        assert_eq!(e.to_string(), "no such token in this org: nothing revoked", "the service's 404, not echoed");
        for compromised in [false, true] {
            let e = token_revoke(admin.path(), &o.admin.token, compromised, &mut |_| unreachable!()).await.unwrap_err().to_string();
            assert!(e.starts_with("no such token in this org") && !e.contains(&o.admin.token), "refused locally: {e}");
        }
        assert!(me(admin.path()).await.token_id == o.admin.id, "nothing revoked");
    }

    #[tokio::test]
    async fn an_unsaved_token_file_names_the_minted_id() {
        let o = TestOrg::start().await;
        let admin = linked_as_admin(&o).await;
        let f = admin.path().join("gone/dir/desk.token");
        let e = format!("{:#}", token_mint(admin.path(), Mint::Create { handle: "desk", admin: false, machine: true }, None, Some(&f)).await.unwrap_err());
        let list: dat_org::wire::TokenList = serde_json::from_str(&token_list(admin.path(), true, false).await.unwrap()).unwrap();
        let id = &list.tokens.iter().find(|t| t.handle == "machine-desk").unwrap().id;
        assert!(e.contains(id.as_str()) && e.contains("not saved"), "{e}");
        assert!(!e.contains("dat_org_"), "{e}");
        assert!(!f.exists());
    }

    #[tokio::test]
    async fn recover_and_usage_and_audit_as_admin() {
        let o = TestOrg::start().await;
        let admin = linked_as_admin(&o).await;
        let alice = o.mint_member("alice", false);
        let e = token_mint(admin.path(), Mint::Recover { handle: "alice", admin: false }, None, None).await.unwrap_err().to_string();
        assert!(e.contains("handle_live") && e.contains(&alice.id), "{e}");
        o.revoke(&alice.id, false);
        assert!(token_mint(admin.path(), Mint::Recover { handle: "alice", admin: true }, None, None).await.unwrap().contains("admin"));
        assert!(audit(admin.path(), None, false).await.unwrap().contains("handle.recovered"));
        assert!(usage(admin.path(), None, None, false).await.unwrap().contains("no relay usage"));
    }

    #[test]
    fn expiry_dates_are_the_end_of_that_utc_day_and_in_the_future() {
        let now = dat_org::day::day_start("2026-11-06").unwrap() + 3600;
        assert_eq!(parse_expires("2026-11-06", now).unwrap(), dat_org::day::day_start("2026-11-07").unwrap());
        assert!(parse_expires("2026-11-05", now).is_err());
        assert!(parse_expires("tomorrow", now).is_err());
    }

    #[test]
    fn sizes_read_in_binary_units() {
        assert_eq!((size(512), size(2048), size(3 << 20), size(5 << 30)), ("512 B".into(), "2.0 KiB".into(), "3.0 MiB".into(), "5.0 GiB".into()));
    }

    /// A malformed or huge token file: the error says where, never what, and before any request.
    #[tokio::test]
    async fn a_bad_login_token_file_is_never_echoed_nor_read_whole() {
        let root = tempfile::tempdir().unwrap();
        let secret = dat_org::token::new_token(&dat_org::token::new_id('o'));
        let p = root.path().join("bad.token");
        std::fs::write(&p, format!(r#"{{"token":"{secret}","expires_at":"{secret}"}}"#)).unwrap();
        let e = format!("{:#}", login(root.path(), "http://127.0.0.1:9", &p).await.unwrap_err());
        assert!(!e.contains(&secret) && e.contains("line 1"), "{e}");
        std::fs::write(&p, format!("{secret}\n{}", "x".repeat(70 * 1024))).unwrap();
        let e = format!("{:#}", login(root.path(), "http://127.0.0.1:9", &p).await.unwrap_err());
        assert!(e.contains("too long for a token file") && !e.contains(&secret), "{e}");
        assert!(!files::dir(root.path()).join("org.json").exists());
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
        assert!(w.contains("no expiry") && w.contains("relay quotas: rooms 2/token, 20/org") && w.contains("relay bytes today: 0 B"), "{w}");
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
