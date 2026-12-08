use super::*;

/// Review requests across the profile's repos, all repos at once. The user
/// lookup happens once per VCS kind, not per repo.
pub async fn all_requests(root: &Path, profile: &crate::profile::Profile) -> (Vec<(String, PrInfo)>, Vec<(String, String)>) {
    let mut errors = vec![];
    let mut me: BTreeMap<String, String> = BTreeMap::new();
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(12));
    let mut set = tokio::task::JoinSet::new();
    for (name, repo) in &profile.repos {
        let vcs = match Vcs::for_repo(root, repo) {
            Ok(v) => v,
            Err(e) => {
                errors.push((name.clone(), format!("{e:#}")));
                continue;
            }
        };
        let account = format!("{}:{}", repo.vcs, repo.api_url);
        let who = match me.get(&account) {
            Some(w) => w.clone(),
            None => match vcs.me().await {
                Ok(w) => {
                    me.insert(account, w.clone());
                    w
                }
                Err(e) => {
                    errors.push((name.clone(), format!("{e:#}")));
                    continue;
                }
            },
        };
        let (name, repo, sem) = (name.clone(), repo.clone(), sem.clone());
        set.spawn(async move {
            let _permit = sem.acquire().await;
            let res = vcs.review_requests(&repo, &name, &who).await;
            (name, res)
        });
    }
    let mut found = vec![];
    while let Some(r) = set.join_next().await {
        match r {
            // Drafts aren't ready for review yet; they show up once marked ready.
            Ok((name, Ok(list))) => found.extend(list.into_iter().filter(|i| !i.draft).map(|i| (name.clone(), i))),
            Ok((name, Err(e))) => errors.push((name, format!("{e:#}"))),
            Err(e) => errors.push(("?".into(), e.to_string())),
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.id.cmp(&b.1.id)));
    (found, errors)
}

/// Fetch into private temporary refs: viewing a PR never changes a team's pinned pass.
pub fn preview_diff(source: &Path, provider_ref: &str, dest: &str) -> Result<(String, String)> {
    let key = format!("preview-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos());
    let result = (|| {
        let pins = git::fetch_pr(source, &key, 1, provider_ref, dest, None)?;
        let diff = git::diff_refs(source, &pins.merge_base, &pins.head)?;
        anyhow::ensure!(diff.len() <= 16 << 20, "diff is too large to review in the app (more than 16 MiB)");
        Ok((diff, pins.head))
    })();
    let cleanup = git::drop_review_refs(source, &key, 2);
    let diff = result?;
    cleanup?;
    Ok(diff)
}

#[derive(Debug, Deserialize)]
pub struct ManualSubmission {
    pub head: String,
    pub verdict: String,
    pub comments: Vec<ManualComment>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManualComment {
    pub file: String,
    pub line: Option<u64>,
    pub text: String,
}

#[derive(Default, Serialize, Deserialize)]
struct ManualPosted {
    comments: Vec<ManualComment>,
    verdict: Option<String>,
}

/// A personal review posts through the same provider API, without creating or changing a team run.
pub async fn submit_manual(root: &Path, profile: &crate::profile::Profile, name: &str, id: u64, submission: ManualSubmission) -> Result<()> {
    let ManualSubmission { head, verdict, mut comments } = submission;
    anyhow::ensure!(["approve", "request_changes", "comment", "skip"].contains(&verdict.as_str()), "unknown verdict {verdict}");
    if verdict == "skip" { return Ok(()); }
    anyhow::ensure!(git::valid_sha(&head), "reload the review: its commit id is missing or invalid");
    let repo = profile.repos.get(name).with_context(|| format!("repo {name} not in profile"))?;
    let vcs = Vcs::for_repo(root, repo)?;
    let info = vcs.pr_info(repo, name, id).await?;
    anyhow::ensure!(info.state == "OPEN", "PR is no longer open ({})", info.state);
    let source = repo.ensure_source(root, name).await?;
    let (diff, live_head) = preview_diff(&source, &vcs.fetch_ref(id, &info.branch), &info.dest)?;
    anyhow::ensure!(head == live_head && (info.head.is_empty() || head.starts_with(&info.head)),
        "PR changed since you opened it: nothing posted; reload the diff and check your draft comments");
    let anchors = new_side_lines(&diff);
    for comment in &mut comments {
        comment.text = comment.text.trim().to_string();
        let lines = anchors.get(&comment.file).context("comment file is outside the current diff")?;
        anyhow::ensure!(!comment.text.is_empty(), "comment is empty");
        anyhow::ensure!(comment.line.is_none_or(|line| lines.contains(&line)), "comment line is outside the current diff");
    }
    anyhow::ensure!(verdict != "comment" || !comments.is_empty(), "add a comment before submitting");
    // A separate journal leaves running team reviews alone and resumes after a partial post.
    use sha2::{Digest, Sha256};
    let key: String = Sha256::digest(format!("{}:{name}:{id}:{head}", profile.name)).iter().map(|b| format!("{b:02x}")).collect();
    let dir = root.join("data/reviews/manual");
    std::fs::create_dir_all(&dir)?;
    let lock = std::fs::OpenOptions::new().create(true).append(true).open(dir.join(format!("{key}.lock")))?;
    lock.try_lock().context("this PR review is already being submitted; retry when it finishes")?;
    let path = dir.join(format!("{key}.json"));
    let mut posted: ManualPosted = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => ManualPosted::default(),
        Err(error) => return Err(error.into()),
    };
    for comment in comments {
        if posted.comments.contains(&comment) { continue; }
        vcs.post_comment(repo, name, id, &head, &comment.file, comment.line, &comment.text).await?;
        posted.comments.push(comment);
        crate::settings::atomic_write(&path, &serde_json::to_vec(&posted)?, true)?;
    }
    if matches!(verdict.as_str(), "approve" | "request_changes") && posted.verdict.as_deref() != Some(&verdict) {
        vcs.set_review(repo, name, id, &head, &verdict).await?;
        posted.verdict = Some(verdict);
        crate::settings::atomic_write(&path, &serde_json::to_vec(&posted)?, true)?;
    }
    Ok(())
}

/// `dat review-requests`: open PRs where I'm a reviewer, across the profile's repos.
pub async fn list_requests(root: &Path, profile: &crate::profile::Profile, conn: &Connection) -> Value {
    let (found, errors) = all_requests(root, profile).await;
    let rows: Vec<Value> = found
        .into_iter()
        .map(|(name, i)| {
            let key = review_key(&name, i.id);
            let state: Option<String> = conn
                .query_row("SELECT state FROM issues WHERE key = ?1", [&key], |r| r.get(0))
                .optional()
                .ok()
                .flatten();
            json!({"repo": name, "key": key, "team_state": state, "pr": i})
        })
        .collect();
    let errors: Vec<Value> = errors.into_iter().map(|(repo, error)| json!({"repo": repo, "error": error})).collect();
    json!({"requests": rows, "errors": errors})
}
