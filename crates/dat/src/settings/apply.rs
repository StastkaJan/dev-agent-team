use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Save {
    profile: String,
    app_packages: Vec<AppPackage>,
    tracker: Tracker,
    review_auto: bool,
    repos: Vec<Repository>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Tracker {
    kind: String,
    base_url: String,
    backlog_jql: String,
    jql: String,
    trigger_keyword: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Repository {
    #[serde(default)]
    name: String,
    vcs: String,
    #[serde(default)]
    workspace: String,
    project: String,
    #[serde(default)]
    api_url: String,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    base: String,
}

pub(super) fn validate_api(url: &str) -> Result<()> {
    let u = reqwest::Url::parse(url)?;
    ensure!(
        u.scheme() == "https"
            && u.host_str().is_some()
            && u.username().is_empty()
            && u.password().is_none()
            && u.query().is_none()
            && u.fragment().is_none(),
        "API URL must use HTTPS without credentials, query, or fragment"
    );
    Ok(())
}

pub async fn apply(root: &Path, conn: &Connection, action: &str, input: Value) -> Result<Value> {
    match action {
        "save" => {
            let save: Save = serde_json::from_value(input)?;
            let name = profile::active_name(root);
            ensure!(
                identifier(&name) && save.profile == name,
                "profile changed; reload Settings before saving"
            );
            ensure!(
                matches!(save.tracker.kind.as_str(), "jira" | "local"),
                "unknown tracker"
            );
            if save.tracker.kind == "jira" {
                validate_api(&save.tracker.base_url)?;
            }
            // Edits land in the personal overlay (config/local/<name>/), never in the team profile.
            // Locked before the read: a `dat worker add` meanwhile must not be overwritten.
            let _lock = settings_lock(root)?;
            let local = profile::overlay_dir(root, &name);
            let (team_doc, mut doc) = profile::layered(root, &name, "profile.yaml")?;
            doc["app_packages"] = serde_yaml::to_value(&save.app_packages)?;
            doc["tracker"]["kind"] = save.tracker.kind.into();
            doc["tracker"]["base_url"] = save.tracker.base_url.into();
            doc["tracker"]["backlog_jql"] = save.tracker.backlog_jql.into();
            doc["tracker"]["jql"] = save.tracker.jql.into();
            doc["tracker"]["trigger_keyword"] = save.tracker.trigger_keyword.into();
            doc["review"]["auto"] = save.review_auto.into();
            let _: profile::Profile = serde_yaml::from_value({
                let mut merged = document(&root.join("profiles/default/profile.yaml"))?;
                profile::merge(&mut merged, doc.clone());
                merged["name"] = name.clone().into();
                merged
            })
            .context("invalid settings")?;
            let (team_repos, old) = profile::layered(root, &name, "repos.yaml")?;
            let mut repos = serde_yaml::Value::Mapping(Default::default());
            let previous = profile::load(root, &name)?;
            let mut names: BTreeSet<String> = save.repos.iter().filter(|r| !r.name.is_empty()).map(|r| r.name.clone()).collect();
            let mut saved_names = BTreeSet::new();
            let mut remotes = BTreeSet::new();
            for mut repo in save.repos {
                repo.project = repo.project.trim().to_string();
                repo.api_url = repo.api_url.trim().trim_end_matches('/').to_string();
                if repo.vcs == "gitlab" && repo.project.contains("://") {
                    validate_api(&repo.project).context("invalid GitLab repository URL")?;
                    let url = reqwest::Url::parse(&repo.project)?;
                    let api = format!("{}/api/v4", url.origin().ascii_serialization());
                    ensure!(repo.api_url.is_empty() || repo.api_url == api,
                        "GitLab repository URL and API URL must refer to the same instance");
                    let project = url.path().trim_matches('/');
                    ensure!(!project.split('/').any(|s| s == "-"), "use the GitLab repository URL, without a branch or merge request path");
                    repo.project = project.strip_suffix(".git").unwrap_or(project).to_string();
                    repo.api_url = api;
                    repo.workspace.clear();
                }
                if repo.name.is_empty() {
                    let slug = repo.project.rsplit('/').next().unwrap_or_default().replace('.', "-");
                    ensure!(identifier(&slug), "enter a remote project before saving");
                    let mut alias = slug.clone();
                    if names.contains(&alias) { alias = format!("{}-{}", repo.vcs, repo.project.replace(['/', '.'], "-")); }
                    let stem = alias.clone();
                    let mut suffix = 2;
                    while names.contains(&alias) { alias = format!("{stem}-{suffix}"); suffix += 1; }
                    names.insert(alias.clone());
                    repo.name = alias;
                }
                ensure!(identifier(&repo.name) && saved_names.insert(repo.name.clone()), "repository names must be unique and contain letters, digits, dashes, or underscores");
                ensure!(
                    matches!(
                        repo.vcs.as_str(),
                        "local" | "github" | "gitlab" | "bitbucket"
                    ),
                    "unknown PR provider"
                );
                ensure!(
                    !repo.base.starts_with('-')
                        && !repo.base.contains(char::is_whitespace),
                    "invalid base branch"
                );
                if !repo.api_url.is_empty() {
                    validate_api(&repo.api_url)?;
                }
                if repo.vcs != "local" {
                    let remote = if repo.project.is_empty() {
                        format!("{}/{}", repo.workspace, repo.name)
                    } else {
                        repo.project.clone()
                    };
                    ensure!(
                        remote.split('/').count() >= 2
                            && remote.split('/').all(|s| !s.is_empty()
                                && s != "."
                                && s != ".."
                                && s.bytes()
                                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))),
                        "remote project must be owner/repository or namespace/project"
                    );
                }
                if repo.vcs != "local" {
                    let remote = if repo.project.is_empty() { format!("{}/{}", repo.workspace, repo.name) } else { repo.project.clone() };
                    ensure!(remotes.insert((repo.vcs.clone(), repo.api_url.clone(), remote.clone())), "repository is already configured");
                    let unchanged = previous.repos.get(&repo.name).is_some_and(|before| before.vcs == repo.vcs && before.api_url == repo.api_url && before.remote(&repo.name) == remote);
                    if !unchanged {
                        // Back to the default checkout (source_dir or app-managed clone), resolved at load.
                        repo.source = None;
                        repo.base.clear();
                    }
                }
                let mut value = old[&repo.name].clone();
                if value.is_null() {
                    value = serde_yaml::Value::Mapping(Default::default());
                }
                value["vcs"] = repo.vcs.into();
                value["workspace"] = repo.workspace.into();
                value["project"] = repo.project.into();
                value["api_url"] = repo.api_url.into();
                // Only a checkout path the user wrote by hand is kept; resolved defaults are machine-specific.
                if repo.source.is_none() {
                    if let Some(m) = value.as_mapping_mut() { m.remove("source"); }
                }
                value["base"] = repo.base.into();
                let _: profile::Repo = serde_yaml::from_value(value.clone())?;
                repos[&repo.name] = value;
            }
            let configured: std::collections::BTreeMap<String, profile::Repo> =
                serde_yaml::from_value(repos.clone())?;
            for (alias, before) in &previous.repos {
                let same = configured.get(alias).is_some_and(|after| {
                    before.vcs == after.vcs
                        && before.remote(alias) == after.remote(alias)
                        && before.api_url == after.api_url
                        && before.base == after.base
                });
                if !same {
                    let active: u64 = conn.query_row(
                        "SELECT COUNT(*) FROM issues WHERE state != 'DONE' AND repo = ?1",
                        [alias],
                        |r| r.get(0),
                    )?;
                    ensure!(active == 0, "finish existing runs for {alias} before changing or removing its repository");
                }
            }
            // Both documents are fully validated before either file is replaced.
            std::fs::create_dir_all(&local)?;
            for (file, team, mine) in [("repos.yaml", &team_repos, &repos), ("profile.yaml", &team_doc, &doc)] {
                write_overlay(&local.join(file), team, mine)?;
            }
            read(root)
        }
        "profile" => {
            let name = input["profile"].as_str().context("profile")?;
            ensure!(
                identifier(name)
                    && root
                        .join("profiles")
                        .join(name)
                        .join("profile.yaml")
                        .is_file(),
                "unknown profile"
            );
            ensure!(std::env::var("DAT_PROFILE").is_err(), "DAT_PROFILE overrides the active profile; remove it before switching profiles here");
            profile::load(root, name)?;
            let active: u64 = conn.query_row(
                "SELECT COUNT(*) FROM issues WHERE state != 'DONE'",
                [],
                |r| r.get(0),
            )?;
            ensure!(
                active == 0,
                "finish or stop existing runs before switching profiles"
            );
            atomic_write(&root.join("config/active_profile"), name.as_bytes(), false)?;
            read(root)
        }
        "doctor" => Ok(json!(doctor(root)?)),
        "reset" => {
            let name = profile::active_name(root);
            ensure!(identifier(&name), "invalid profile name");
            let active: u64 = conn.query_row("SELECT COUNT(*) FROM issues WHERE state != 'DONE'", [], |r| r.get(0))?;
            ensure!(active == 0, "finish or stop existing runs before resetting to the team profile");
            let _lock = settings_lock(root)?;
            let dir = profile::overlay_dir(root, &name);
            // Workers and remote access aren't overrides: those local blocks stay.
            let path = dir.join("profile.yaml");
            let kept = match read_bytes(&path)? {
                Some(b) => local_kept(&path, &b)?,
                None => serde_yaml::Mapping::new(),
            };
            if dir.exists() {
                std::fs::remove_dir_all(&dir)?;
            }
            if !kept.is_empty() {
                std::fs::create_dir_all(&dir)?;
                // The file may hold the relay secret.
                let private = kept.contains_key("remote");
                atomic_write(&path, serde_yaml::to_string(&kept)?.as_bytes(), private)?;
            }
            read(root)
        }
        // A whole personal overlay file from Chat (never .env); kept only if the profile still loads.
        // ponytail: unlike "save", doesn't block repo changes under active runs; add that check if chat edits collide with runs.
        "overlay" => {
            let file = input["file"].as_str().context("file")?;
            let content = input["content"].as_str().context("content")?;
            ensure!(matches!(file, "profile.yaml" | "repos.yaml" | "mcp.yaml"), "only profile.yaml, repos.yaml or mcp.yaml can be changed");
            serde_yaml::from_str::<serde_yaml::Value>(content).with_context(|| format!("{file} is not valid YAML"))?;
            let name = profile::active_name(root);
            ensure!(identifier(&name), "invalid profile name");
            let _lock = settings_lock(root)?;
            let path = profile::overlay_dir(root, &name).join(file);
            let old = std::fs::read(&path).ok();
            // Only problems this change introduces block it (e.g. not a bearer key already missing in .env).
            let problems = || -> Result<Vec<String>> { Ok(crate::mcp::validate(&crate::mcp::load(root, &name)?, &config::secrets(root)?)) };
            let before = problems().unwrap_or_default();
            atomic_write(&path, content.as_bytes(), false)?;
            let check = profile::load(root, &name).and_then(|_| problems()).and_then(|after| {
                let new: Vec<String> = after.into_iter().filter(|p| !before.contains(p)).collect();
                ensure!(new.is_empty(), "{}", new.join("; "));
                Ok(())
            });
            if let Err(e) = check {
                match old { Some(b) => atomic_write(&path, &b, false)?, None => std::fs::remove_file(&path)? }
                return Err(e.context(format!("{file} not changed")));
            }
            read(root)
        }
        "secret" => {
            let key = input["key"].as_str().context("secret key")?;
            let value = input["value"].as_str().context("secret value")?;
            ensure!(!key.starts_with(REPO_PREFIX), "set a repository's own token with repo-token");
            save_secret(root, key, value)?;
            // A new token starts clean: its predecessor's `invalid` would keep it unused.
            if let Some((id, _)) = config::token_id(key) {
                conn.execute("UPDATE credentials SET state='available', exhausted_until=NULL WHERE id=?1 AND state='invalid'", [id])?;
            }
            Ok(json!({"saved": true}))
        }
        // Settings › Repos › Set token: the repo's own token (and Bitbucket email) in .env under
        // its REPO_<NAME>_ keys, which the personal repos.yaml names; an empty token goes back
        // to the connection's. An empty email keeps the saved one.
        "repo-token" => {
            let repo = input["repo"].as_str().context("repository")?;
            let token = input["token"].as_str().unwrap_or_default();
            let name = profile::active_name(root);
            ensure!(identifier(&name), "invalid profile name");
            let _lock = settings_lock(root)?;
            let vcs = profile::load(root, &name)?.repos.get(repo).context("no such repository")?.vcs.clone();
            ensure!(vcs != "local", "local repositories use no token");
            let stem = format!("{REPO_PREFIX}{}", repo.to_uppercase().replace('-', "_"));
            let (key, user_key) = (format!("{stem}_TOKEN"), format!("{stem}_EMAIL"));
            let email = vcs == "bitbucket" && !token.is_empty();
            let user = match input["user"].as_str().unwrap_or_default() {
                "" => config::secrets(root)?.get(&user_key).cloned().unwrap_or_default(),
                u => u.to_string(),
            };
            ensure!(!email || !user.is_empty(), "Bitbucket needs the account email with the token");
            let (team, mut mine) = profile::layered(root, &name, "repos.yaml")?;
            let entry = mine.get_mut(repo).and_then(|v| v.as_mapping_mut()).context("no such repository")?;
            entry.remove("token_secret");
            entry.remove("user_secret");
            if !token.is_empty() { entry.insert("token_secret".into(), key.clone().into()); }
            if email { entry.insert("user_secret".into(), user_key.clone().into()); }
            save_secret(root, &user_key, if email { &user } else { "" })?;
            save_secret(root, &key, token)?;
            write_overlay(&profile::overlay_dir(root, &name).join("repos.yaml"), &team, &mine)?;
            read(root)
        }
        // The connection dialog's Test: whoami with the token typed (not saved), or the saved
        // login without one. Target: a repo, a connection by name, or a kind (Add connection).
        "connection-test" => {
            use crate::connections::{self, Auth};
            let p = profile::load(root, &profile::active_name(root))?;
            let env = config::secrets(root)?;
            let token = input["token"].as_str().unwrap_or_default().trim();
            let user = input["user"].as_str().unwrap_or_default().trim();
            let (c, saved, user_keys) = if let Some(repo) = input["repo"].as_str() {
                let r = p.repos.get(repo).context("no such repository")?;
                let c = connections::endpoint(r).context("repository API URL")?;
                let saved = connections::resolve_for_repo(root, r, c.host());
                (c, saved, [r.user_secret.clone().unwrap_or_default(), format!("{}_EMAIL", r.vcs.to_uppercase())])
            } else {
                let kind = input["kind"].as_str().context("connection kind")?;
                let url = input["base_url"].as_str().unwrap_or_default().trim().trim_end_matches('/');
                if !url.is_empty() { validate_api(url)?; }
                let named = input["conn"].as_str().and_then(|n| connections::list(&p).into_iter().find(|c| c.name == n));
                let c = named.or_else(|| connections::for_kind(&p, kind, url)).context("enter the Jira URL to test the connection")?;
                let saved = connections::resolve(root, &c.kind, c.host());
                let email = format!("{}_EMAIL", c.kind.to_uppercase());
                (c, saved, [String::new(), email])
            };
            let user = if user.is_empty() { user_keys.iter().find_map(|k| env.get(k).filter(|v| !v.is_empty())).cloned().unwrap_or_default() } else { user.into() };
            let auth = if token.is_empty() { saved } else { Ok(Auth::Secret { key: String::new(), user, token: token.into() }) };
            Ok(serde_json::to_value(connections::test_one(&c, auth).await)?)
        }
        // Settings › Subscriptions › Delete: out of the pool, its token out of .env. A job that
        // holds it keeps its token; the next pick no longer sees it. The last one stays: runs
        // would have nothing to use.
        "credential-remove" => {
            let id = input["id"].as_str().context("credential id")?;
            let pool = config::load_credentials(root)?;
            ensure!(!(pool.len() == 1 && pool[0].id == id),
                "{id} is the last enabled credential: add another one before deleting it, or new jobs have nothing to run on");
            let env = config::secrets(root)?;
            let key = config::token_key(id, env.contains_key(&config::token_key(id, true)));
            ensure!(env.contains_key(&key) || pool.iter().any(|c| c.id == id), "no credential {id}");
            save_secret(root, &key, "")?;
            read(root)
        }
        "install" => install(root, input).await,
        "remove" => {
            let id = input["id"].as_str().context("package id")?;
            packages::validate_id(id)?;
            ensure!(
                id != "team" && id != "opus-light",
                "bundled packages cannot be removed"
            );
            let count: u64 = conn.query_row("SELECT COUNT(*) FROM issues WHERE state != 'DONE' AND json_extract(ctx, '$.package.id') = ?1", [id], |r| r.get(0))?;
            ensure!(
                count == 0,
                "package is used by active runs; finish those runs before removing it"
            );
            std::fs::remove_dir_all(root.join("packages").join(id))?;
            read(root)
        }
        // A skill Chat proposed (```dat-skill:<name>), saved to the team's skills/ folder on the user's click.
        "skill" => {
            let name = input["name"].as_str().context("skill name")?;
            let content = input["content"].as_str().context("skill content")?;
            ensure!(identifier(name), "skill names are letters, digits, - and _");
            ensure!(content.len() <= 64 * 1024, "SKILL.md is over 64 KiB");
            let front = content.trim_start().strip_prefix("---").and_then(|r| r.split_once("\n---")).map(|(f, _)| f);
            ensure!(front.is_some_and(|f| f.lines().any(|l| l.starts_with("description:"))),
                "SKILL.md needs frontmatter with a description");
            let dir = root.join("skills").join(name);
            ensure!(!dir.is_symlink(), "skills/{name} is a symlink");
            atomic_write(&dir.join("SKILL.md"), content.as_bytes(), false)?;
            Ok(json!({"path": format!("skills/{name}/SKILL.md")}))
        }
        "workers" => workers_read(root),
        // A paired worker the save removed hears `unpair` (decision 7), as with `dat worker rm`;
        // `unpaired` says how each went (`worker::cli::Unpair`).
        "workers-save" => {
            let (mut v, dropped) = workers_save_dropping(root, conn, input)?;
            let mut told = vec![];
            for (name, p) in &dropped {
                told.push(crate::worker::cli::tell_removed(root, name, p).await);
            }
            if !told.is_empty() {
                v["unpaired"] = serde_json::to_value(&told)?;
            }
            Ok(v)
        }
        _ => bail!("unknown settings action"),
    }
}

/// The personal overlay file holding only what `mine` changes from `team`; none when nothing does.
fn write_overlay(path: &Path, team: &serde_yaml::Value, mine: &serde_yaml::Value) -> Result<()> {
    match profile::diff(team, mine) {
        Some(overlay) => atomic_write(path, serde_yaml::to_string(&overlay)?.as_bytes(), false)?,
        None if path.exists() => std::fs::remove_file(path)?,
        None => {}
    }
    Ok(())
}
