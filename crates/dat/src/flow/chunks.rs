use super::*;

/// What a gate finding about the tests names as its file: the tests directory, or `tests` on
/// a glob layout (the glob is no file).
/// Where loop `name` of the chunk step starts: after its saved rounds, but always with one round
/// left (a restart's lost findings get one more look rather than none).
pub(super) fn round_of(ctx: &Ctx, name: &str, max: usize) -> usize {
    ctx.chunk_rounds.get(name).copied().unwrap_or(0).min(max)
}

/// Earlier plans' finished chunks plus the current plan's chunks before `chunk_idx` (built and
/// committed; `chunks` advances `chunk_idx` only after a chunk is approved).
pub(super) fn done_chunks(ctx: &Ctx) -> Vec<Value> {
    let current = ctx.plan.as_ref().and_then(|p| p["chunks"].as_array()).into_iter().flatten();
    ctx.done_chunks.iter().cloned().chain(current.take(ctx.chunk_idx).cloned()).collect()
}

pub(super) fn tests_file(repo: &profile::Repo) -> &str {
    if repo.layout.tests_glob().is_some() { "tests" } else { &repo.layout.tests }
}

/// The `layout` a role's input names; `tests_glob` when the tests are the files matching a glob,
/// beside the code (glob layouts spec §6).
pub(super) fn layout_json(repo: &profile::Repo) -> Value {
    let mut layout = json!({"src": repo.layout.src, "tests": repo.layout.tests});
    if let Some(g) = repo.layout.tests_glob() { layout["tests_glob"] = json!(g); }
    layout
}

/// Records how many of `role`'s changes its job's put-back undid, and the names the guard
/// gave (redacted; S2S-102); true when that changed `ctx`.
pub(super) fn note_put_back(ctx: &mut Ctx, role: &str, back: usize, names: &[String]) -> bool {
    let named = match names.is_empty() || back == 0 {
        true => ctx.put_back_paths.remove(role).is_some(),
        false => ctx.put_back_paths.insert(role.into(), names.to_vec()).as_deref() != Some(names),
    };
    let counted = match back {
        0 => ctx.put_back.remove(role).is_some(),
        n => ctx.put_back.insert(role.into(), n) != Some(n),
    };
    named | counted
}

/// Names a put-back note lists; the rest are counted.
const PUT_BACK_NAMES: usize = 20;

/// A chunk's jobs and gates work in its repo from its start (P2): `ctx.chunk_repo`, `None` for
/// the primary.
pub(super) fn enter_chunk_repo(ctx: &mut Ctx, chunk: &Value) {
    let repo = Some(chunk_repo_of(ctx, chunk)).filter(|r| Some(r) != ctx.repo.as_ref());
    set_chunk_repo(ctx, repo);
}

/// The only writer of `ctx.chunk_repo`: a put-back note about another repo's files means
/// nothing in the new one, so it goes when the repo changes (P2).
pub(super) fn set_chunk_repo(ctx: &mut Ctx, repo: Option<String>) {
    if repo != ctx.chunk_repo {
        ctx.put_back.clear();
        ctx.put_back_paths.clear();
        ctx.chunk_repo = repo;
    }
}

/// Every worktree the run commits in: the primary's, then each writable peer's.
pub(super) fn writable_worktrees(ctx: &Ctx) -> Vec<PathBuf> {
    ctx.repos().into_iter().filter_map(|(_, s)| s.worktree.clone()).collect()
}

/// The repo jobs and chunk gates work in now: `ctx.chunk_repo`, else the primary.
pub(super) fn chunk_id(chunk: &Value) -> String {
    chunk["id"].as_str().map(String::from).unwrap_or_else(|| chunk["id"].to_string())
}

/// The trace of the primary's branch from its chunks' commits (ADR 0018); `None`: no chunks ran.
pub(super) fn trace_of(ctx: &Ctx, wt: &Path, base: &str, diff: &str) -> Result<Option<crate::trace::Trace>> {
    if ctx.chunk_spans.is_empty() { return Ok(None); }
    let head = git::head(wt)?;
    let mut spans = vec![];
    for (i, s) in ctx.chunk_spans.iter().enumerate() {
        let end = s.end.clone().or_else(|| ctx.chunk_spans.get(i + 1).map(|n| n.start.clone())).unwrap_or_else(|| head.clone());
        anyhow::ensure!(git::is_ancestor(wt, &s.start, &head) && git::is_ancestor(wt, &end, &head), "the branch was rewritten after chunk {}", s.id);
        spans.push((s.clone(), git::rev_list(wt, &format!("{}..{end}", s.start), None)?.into_iter().collect()));
    }
    let mut blames: BTreeMap<String, Vec<Option<String>>> = BTreeMap::new();
    let mut hunks = vec![];
    for (id, file, added) in crate::tiers::added_lines(diff) {
        // ponytail: a hunk that only deletes belongs to every run commit touching its file; a
        // reverse blame would pin the one that deleted it.
        let shas = if added.is_empty() {
            git::rev_list(wt, &format!("{base}..HEAD"), Some(&file))?
        } else {
            if !blames.contains_key(&file) { blames.insert(file.clone(), git::blame(wt, base, &file)?); }
            added.iter().filter_map(|n| blames[&file].get((*n as usize).saturating_sub(1)).cloned().flatten()).collect()
        };
        hunks.push((id, file, shas));
    }
    Ok(Some(crate::trace::build(&hunks, &spans)))
}

pub(crate) fn work_repo(ctx: &Ctx) -> String {
    ctx.chunk_repo.clone().unwrap_or_else(|| ctx.repo.clone().unwrap_or_default())
}

/// The chunk's repo: `chunk["repo"]`, else the primary (`ctx.repo`).
pub(crate) fn chunk_repo_of(ctx: &Ctx, chunk: &Value) -> String {
    chunk["repo"].as_str().filter(|r| !r.is_empty()).map(str::to_string)
        .unwrap_or_else(|| ctx.repo.clone().unwrap_or_default())
}

/// The manager's note about writable peer `repo`'s red Tests baseline.
fn red_baseline_note(repo: &str) -> String {
    format!("{repo}'s tests already fail at the run's base, before any change (its Tests baseline is red); plan with that in mind")
}

/// What a role whose last job changed read-only files is told in its next job's input: the
/// count, and the names the guard gave. The guard put them back, not git, and dat (not the
/// role) stages and commits: S2S-102's implementer took the reverts for a read-only git index.
pub(super) fn put_back_note(n: usize, names: &[String]) -> String {
    // The count may include the git put-back's files, which come without names (Round 6, M2).
    let lead = if names.len() < n { ", including: " } else { ": " };
    let named = match names.len() {
        0 => String::new(),
        k if k > PUT_BACK_NAMES => format!("{lead}{} and {} more", names[..PUT_BACK_NAMES].join(", "), k - PUT_BACK_NAMES),
        _ => format!("{lead}{}", names.join(", ")),
    };
    format!("{n} file(s) outside your own (the other role's: see `layout`) differed after your last job, from your \
        changes or a stack service's, and were put back by dat's guard when the job ended{named}. Those changes are not in \
        your work and never will be: don't make them again, and don't work around the guard. Change only your own files. \
        dat stages and commits your work after the job (you don't run `git add` or `git commit`); a change that is missing \
        was put back, it is not a git index problem.")
}

impl App {
    pub(super) async fn chunks(&self, key: &str, ctx: &mut Ctx) -> Result<IssueState> {
        // The switch is its own step before the first chunk: a crash in it reruns it.
        self.make_writable(key, ctx).await?;
        // A red peer baseline the manager hasn't planned with yet (its note is saved in `feedback`,
        // which planning clears once it took a plan): back to planning, after a crash or a retry too.
        let untold = |p: &peers::Peer| p.state.as_ref().is_some_and(|s| s.baseline_ok == Some(false) && !s.merged && !s.closed)
            && ctx.feedback.contains(&red_baseline_note(&p.repo));
        if ctx.chunk_idx == 0 && ctx.chunk_step.is_empty() && ctx.peers.iter().any(untold) {
            return Ok(IssueState::Planning);
        }
        // Read from the plan each time: a chunk lead's `reclassify` changes the chunk.
        while let Some(chunk) = ctx.plan.as_ref().and_then(|p| p["chunks"].get(ctx.chunk_idx)).cloned() {
            match self.chunk(key, ctx, &chunk).await? {
                Some(IssueState::Chunks) => continue,
                Some(next) => return Ok(next),
                None => {}
            }
            ctx.chunk_idx += 1;
            ctx.chunk_step.clear();
            ctx.chunk_lead = ChunkLead::default();
            ctx.chunk_rounds.clear();
            self.save_ctx(key, ctx)?;
        }
        set_chunk_repo(ctx, None);
        // P4: only a run with writable peers is green in every repo before review.
        if ctx.has_writable_peers() {
            if let Some(next) = self.green_everywhere(key, ctx, "Before code review").await? {
                return Ok(next);
            }
        }
        self.after_gates(ctx)
    }

    /// Gates are green: the local browser check for a repo with `uat.local` on the issue track,
    /// else code review.
    pub(super) fn after_gates(&self, ctx: &Ctx) -> Result<IssueState> {
        let repo = self.repo(ctx)?;
        let local = crate::uat::parse(&serde_json::to_value(&repo.uat)?)?.is_some_and(|u| u.local.is_some() && u.on_track("issue"));
        Ok(if local { IssueState::UatLocal } else { IssueState::CodeReview })
    }

    /// Why peer `repo` can't become writable in this run (P12): told to the manager when it plans a
    /// chunk there, and the switch's guard.
    pub(super) fn refuse_writable(&self, ctx: &Ctx, repo: &str) -> Result<()> {
        if self.is_light(ctx)? {
            bail!("writable peers need a team package; answer `readonly: {repo}`");
        }
        if ctx.existing_pr.is_some() {
            bail!("this run continues an existing MR, so {repo} can't get one; answer `readonly: {repo}`");
        }
        Ok(())
    }

    /// The switch on plan approval (spec §4.3): each peer the plan targets, or pre-marked `:rw`,
    /// that has no `state` gets the run branch at its current `sha` (an existing branch only if
    /// that is an ancestor of it), its MR target in `ref`, and `state`, saved; then every writable
    /// peer whose `baseline_ok` is `None` (not run yet, or reset by a peers change) runs its Setup
    /// gate and Tests baseline. A red baseline is saved with a feedback note naming the repo. Idempotent: rerun after a crash, it does what is left.
    pub(super) async fn make_writable(&self, key: &str, ctx: &mut Ctx) -> Result<()> {
        let want = switched(ctx, ctx.plan.as_ref().unwrap_or(&Value::Null));
        let want = |p: &peers::Peer| want.contains(&p.repo);
        if ctx.peers.iter().any(want) {
            for p in ctx.peers.iter().filter(|p| want(p)) {
                self.refuse_writable(ctx, &p.repo)?;
            }
            let exec = self.executor(ctx)?;
            let remote = exec.worker().is_some();
            self.ensure_peer_checkouts(key, ctx).await?;
            let branch = self.profile.branch(key);
            for i in 0..ctx.peers.len() {
                if !want(&ctx.peers[i]) { continue; }
                let name = ctx.peers[i].repo.clone();
                let sha = ctx.peers[i].sha.clone().with_context(|| format!("peer {name}: not checked out"))?;
                let repo = self.profile.repos.get(&name).with_context(|| format!("peer {name}: no such repository"))?.clone();
                let source = repo.ensure_source(&self.root, &name).await?;
                // An earlier run of the key may have pushed the branch: built on, it is the push's lease.
                let remote_tip = match git::has_origin(&source)? {
                    true => git::remote_branch_tip(&source, &branch)?,
                    false => None,
                };
                if let Some(tip) = remote_tip.as_ref().filter(|t| **t != sha && !git::is_ancestor(&source, t, &sha)) {
                    bail!("branch {branch} already exists on {name}'s remote at {tip}, not on this run's base");
                }
                // The box's project stops (its mount swept), the checkout is put back at `sha` and
                // the project comes up again; the branch then moves no file.
                let spec = self.gate_spec(key, ctx)?;
                exec.refresh_peer(&spec, &name, &sha, self.box_sink(key)).await?;
                let wt = peers::worktree_beside(&Self::wt(ctx)?, &name, key);
                // On a worker the branch is made in its clone of the repo (§7); the laptop's
                // copy of the base is the first synced commit.
                let synced_sha = match remote {
                    true => {
                        let keep = ctx.peers.iter().filter(|p| p.repo != name).map(|p| p.repo.clone()).collect();
                        // The switch: no run commit exists yet, and the reuse rule held above.
                        let want = vec![crate::executor::PeerCheckout { repo: name.clone(), sha: sha.clone(), branch: Some(branch.clone()), reset: true }];
                        exec.prepare_peer_worktrees(&crate::executor::PeerWorktreeSpec { key: key.into(), peers: want, keep }).await?;
                        Some(sha.clone())
                    }
                    false => {
                        git::start_run_branch(&wt, &branch, &sha)?;
                        None
                    }
                };
                if ctx.peers[i].r#ref.is_empty() {
                    ctx.peers[i].r#ref = repo.base_branch()?;
                }
                ctx.peers[i].state = Some(RepoState { worktree: Some(wt), source: Some(source), branch: Some(branch.clone()),
                    base_sha: Some(sha.clone()), remote_tip, synced_sha, ..Default::default() });
                self.event(key, "peer_writable", json!({"repo": name, "branch": branch, "base_sha": sha}))?;
                self.save_ctx(key, ctx)?;
            }
        }
        for i in 0..ctx.peers.len() {
            if !ctx.peers[i].state.as_ref().is_some_and(|s| s.baseline_ok.is_none() && !s.merged && !s.closed) { continue; }
            let name = ctx.peers[i].repo.clone();
            if let Some(r) = self.run_gate_in(key, ctx, &name, GateKind::Setup).await?.into_iter().next() {
                self.gate_event_in(key, ctx, &name, &r)?;
                if !r.ok {
                    bail!("{name}: setup failed:\n{}", r.output);
                }
            }
            let ok = self.run_gate_in(key, ctx, &name, GateKind::Tests).await?.into_iter().next().is_none_or(|r| r.ok);
            if let Some(s) = ctx.peers[i].state.as_mut() { s.baseline_ok = Some(ok); }
            self.event_gate_in(key, ctx, &name, "baseline", ok)?;
            if !ok && !ctx.feedback.contains(&red_baseline_note(&name)) {
                ctx.feedback.push(red_baseline_note(&name));
            }
            self.save_ctx(key, ctx)?;
        }
        Ok(())
    }

    /// One chunk's fixed sequence (workflows.md › Chunk loop). Where it gives up, the chunk lead
    /// acts if the package has one (ADR 0021). `None`: the chunk ended; `Some(Chunks)`: it starts
    /// again from the plan; another state: the run moves there.
    pub(super) async fn chunk(&self, key: &str, ctx: &mut Ctx, chunk: &Value) -> Result<Option<IssueState>> {
        if ctx.chunk_step.is_empty() {
            enter_chunk_repo(ctx, chunk);
        }
        let (name, repo, wt) = self.work(ctx)?;
        let layout = layout_json(&repo);
        let base = |ctx: &Ctx| json!({"chunk": chunk, "layout": layout, "brief": ctx.brief});
        loop {
            // A stuck point waiting for the lead, or its stored action after a restart.
            if let Some(next) = self.chunk_lead(key, ctx, chunk).await? {
                return Ok(Some(next));
            }
            let step = ctx.chunk_step.clone();
            let r = async { match step.as_str() {
                "" => {
                    // A chunk's rounds all see the peers as they are now (spec §6.5).
                    self.refresh_peers(key, ctx).await?;
                    let head = self.executor(ctx)?.head(&wt).await?;
                    if name == ctx.repo.as_deref().unwrap_or_default() {
                        let id = chunk_id(chunk);
                        if !ctx.chunk_spans.last().is_some_and(|s| s.id == id && s.start == head) {
                            let acceptance = chunk["acceptance"].as_array().into_iter().flatten().filter_map(|a| a.as_str().map(String::from)).collect();
                            ctx.chunk_spans.push(crate::trace::ChunkSpan { id, acceptance, start: head.clone(), end: None });
                        }
                    }
                    ctx.repo_state_mut(&name).context("work repo state")?.chunk_base = Some(head);
                    ctx.chunk_step = if chunk["tests"] == false { "tests_approved" } else { "write_tests" }.into();
                }
                "write_tests" => {
                    let mut findings = Value::Null;
                    for round in round_of(ctx, "write_tests", MAX_DEBATE_ROUNDS)..=MAX_DEBATE_ROUNDS {
                        let mut input = base(ctx);
                        input["findings"] = findings;
                        self.agent(key, ctx, "test_author", input).await?;
                        let run = self.run_gate_in(key, ctx, &name, GateKind::Tests).await?.into_iter().next();
                        let passes = run.as_ref().is_none_or(|r| r.ok);
                        // Refactors: guard tests pin current behaviour, so they pass now.
                        // Behaviour changes: new tests must fail first (only meaningful
                        // when the suite was green before).
                        let refactor = chunk["refactor"] == true;
                        // No test gate (repo without `commands.test`): nothing can run red, so the
                        // reviewers judge the tests alone.
                        let baseline_ok = ctx.repo_state(&name).and_then(|s| s.baseline_ok);
                        let ok = run.is_none() || if refactor { passes } else { !(baseline_ok == Some(true) && passes) };
                        if ok {
                            break;
                        }
                        let output = run.map(|r| r.output).unwrap_or_default();
                        if round == MAX_DEBATE_ROUNDS {
                            return Err(if refactor { Stuck::err("guard", "guard tests fail on the current code".into(), output) }
                                else { Stuck::err("red", "new tests still pass before any implementation".into(), output) });
                        }
                        findings = if refactor {
                            json!([{"id": "guard", "severity": "blocker", "file": tests_file(&repo),
                                "claim": "This is a refactor, but the tests fail on the current code.",
                                "suggestion": format!("Tests must pin today's behaviour. Output:\n{output}")}])
                        } else {
                            json!([{"id": "red", "severity": "blocker", "file": tests_file(&repo),
                                "claim": "The test suite passes, so the new tests don't exercise the new behaviour.",
                                "suggestion": "Assert the behaviour described in the chunk acceptance criteria."}])
                        };
                        self.round_done(key, ctx, "write_tests", round)?;
                    }
                    ctx.chunk_step = "review_tests".into();
                }
                "review_tests" => {
                    // A refactor's test author may find today's tests already pin the behaviour
                    // and write none: the reviewer would get an empty diff and block.
                    let since = ctx.repo_state(&name).and_then(|s| s.chunk_base.clone()).context("chunk_base")?;
                    if chunk["refactor"] == true && self.executor(ctx)?.diff(&wt, &since, false).await?.trim().is_empty() {
                        self.db(|c| db::event(c, Some(key), None, "tests_unchanged", &json!({"chunk": chunk["id"]})))?;
                    } else {
                        self.review_loop(key, ctx, chunk, "test_reviewer", "test_author", false).await?;
                    }
                    ctx.chunk_step = "tests_approved".into();
                }
                "tests_approved" => {
                    if ctx.tests_approved.is_none() {
                        ctx.tests_approved = Some(self.tests_digest(ctx).await?);
                        self.save_ctx(key, ctx)?;
                    }
                    self.implement(key, ctx, chunk, &repo).await?;
                    ctx.chunk_step = "review_code".into();
                }
                "review_code" => {
                    self.review_loop(key, ctx, chunk, "chunk_reviewer", "implementer", true).await?;
                    // ADR 0021 invariant 4: tests edited after their approval are reviewed again.
                    let now = self.tests_digest(ctx).await?;
                    if ctx.tests_approved.as_ref().is_some_and(|d| *d != now) {
                        self.event(key, "tests_changed_after_approval", json!({"chunk": chunk["id"]}))?;
                        self.review_loop(key, ctx, chunk, "test_reviewer", "test_author", false).await?;
                        if self.tests_digest(ctx).await? != now {
                            self.review_loop(key, ctx, chunk, "chunk_reviewer", "implementer", true).await?;
                        }
                    }
                    // ADR 0021 invariant 1: the chunk ends on a head the green gate and
                    // chunk_reviewer both saw (a test edit above, or a lead's route, may follow
                    // the last gate run).
                    for round in 0.. {
                        let head = self.executor(ctx)?.head(&wt).await?;
                        if ctx.green_head.as_deref() == Some(head.as_str()) { break; }
                        if round > MAX_DEBATE_ROUNDS {
                            return Err(Stuck::err("gates", "the chunk's head keeps changing between the green gate and chunk review".into(), String::new()));
                        }
                        self.green_fix(key, ctx, chunk, &repo).await?;
                        if self.executor(ctx)?.head(&wt).await? != head {
                            self.review_loop(key, ctx, chunk, "chunk_reviewer", "implementer", true).await?;
                        }
                    }
                    ctx.tests_approved = None;
                    if name == ctx.repo.as_deref().unwrap_or_default() {
                        let head = self.executor(ctx)?.head(&wt).await?;
                        let id = chunk_id(chunk);
                        if let Some(s) = ctx.chunk_spans.last_mut().filter(|s| s.id == id) { s.end = Some(head); }
                    }
                    return Ok(true);
                }
                other => bail!("unknown chunk step {other}"),
            } Ok::<_, anyhow::Error>(false) }.await;
            match r {
                Ok(true) => return Ok(None),
                Ok(false) => {}
                Err(e) => {
                    let stuck = match (e.downcast_ref::<Stuck>(), e.downcast_ref::<Blocked>()) {
                        (Some(s), _) => s.clone(),
                        (None, Some(b)) if matches!(b.role.as_str(), "implementer" | "test_author") => Stuck { point: "blocked".into(), failure: b.to_string(), gate_output: String::new() },
                        _ => return Err(e),
                    };
                    if !self.chunk_lead_on(ctx) {
                        return Err(e);
                    }
                    ctx.chunk_lead.history.push(format!("{step}: stuck ({}): {}", stuck.point, stuck.failure.lines().next().unwrap_or_default()));
                    ctx.chunk_lead.stuck = Some(stuck);
                    self.save_ctx(key, ctx)?;
                    continue;
                }
            }
            if ctx.chunk_step != step {
                ctx.chunk_rounds.clear();
                ctx.chunk_lead.note = None;
                if self.chunk_lead_on(ctx) {
                    ctx.chunk_lead.history.push(format!("{} done", if step.is_empty() { "start" } else { step.as_str() }));
                }
            }
            self.save_ctx(key, ctx)?;
        }
    }

    /// The run's commits on the newest tip of the branch each writable repo started from (its MR
    /// target), green there too, so the push neither conflicts nor fails CI over a base that moved.
    /// Planning again when the gates fail on the new base; a conflict or a vanished target needs a human.
    pub(super) async fn rebase(&self, key: &str, ctx: &mut Ctx) -> Result<Option<IssueState>> {
        let multi = ctx.has_writable_peers();
        let primary = ctx.repo.clone().context("repo")?;
        let names: Vec<String> = ctx.active_repos().into_iter().map(|(n, _)| n.to_string()).collect();
        let exec = self.executor(ctx)?;
        // A vanished peer target escalates before any repo is touched.
        for p in ctx.peers.iter().filter(|p| names.contains(&p.repo)) {
            let source = self.profile.repos.get(&p.repo).with_context(|| format!("repo {} not in profile", p.repo))?
                .source_path().context("repository checkout")?;
            if git::origin_lacks_branch(&source, &p.r#ref)? {
                bail!("{}: its MR target {} no longer exists; give the run a new target or close its MR there, then `retry`.", p.repo, p.r#ref);
            }
        }
        let mut moved: Option<String> = None;
        for name in &names {
            let repo = self.profile.repos.get(name).with_context(|| format!("repo {name} not in profile"))?.clone();
            let st = ctx.repo_state(name).context("repo state")?;
            let (wt, from, branch) = (st.worktree.clone().context("no worktree")?, st.base_sha.clone().context("base_sha")?,
                st.branch.clone().unwrap_or_default());
            let is_primary = *name == primary;
            let target = if is_primary {
                match ctx.existing_pr.as_ref().and_then(|p| p["branch"].as_str()) {
                    Some(b) => b.to_string(),
                    None => repo.base_branch()?,
                }
            } else {
                ctx.peers.iter().find(|p| p.repo == *name).context("peer")?.r#ref.clone()
            };
            let onto = match exec.worker() {
                Some(_) => self.start_point(&*exec, name, &repo, &target).await?,
                None => git::fresh_start(&repo.source_path().context("repository checkout")?, &target)?,
            };
            if onto == from {
                continue;
            }
            let conflicts = exec.rebase(&wt, &from, &onto).await?;
            if !conflicts.is_empty() {
                let files = conflicts.join(", ");
                bail!("{}", match multi {
                    true => format!("{name}: {target} moved and conflicts with this run's changes in: {files}. \
                        Resolve in {} (branch {branch}), then `retry`.", wt.display()),
                    false => format!("{target} moved and conflicts with this run's changes in: {files}. Rebase {branch} onto {target}, \
                        resolve, then `retry`."),
                });
            }
            let continues = is_primary && ctx.existing_pr.is_some();
            rebased(ctx.repo_state_mut(name).context("repo state")?, &onto, continues);
            let mut e = json!({"onto": onto, "branch": target});
            if multi { e["repo"] = json!(name); }
            self.event(key, "rebased", e)?;
            self.save_ctx(key, ctx)?;
            moved.get_or_insert(target);
        }
        // A run with writable peers is green everywhere before the push, also on a `retry` after a
        // conflict in another repo that left nothing to move this time.
        let target = match moved {
            Some(t) => t,
            None if multi => "base".into(),
            None => return Ok(None),
        };
        self.refresh_peers(key, ctx).await?;
        self.green_everywhere(key, ctx, &format!("After rebasing onto the newest {target}")).await
    }
}
