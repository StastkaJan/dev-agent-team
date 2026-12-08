use super::*;

/// Preflight's image check over (local `dat/*` image, present): the first missing one, named with its fix.
pub(super) fn missing_image(seen: &[(String, bool)]) -> Option<String> {
    let (image, _) = seen.iter().find(|(_, here)| !here)?;
    Some(format!("preflight: image: {image} is missing on this machine; run `scripts/update.sh` (or `docker build -t {image} images/{}`), then `retry`",
        image.trim_start_matches("dat/")))
}

/// Triage's question when the refiner picked no listed repo: the code may be in one the profile lacks.
pub(super) fn repo_question(profile: &profile::Profile) -> String {
    format!("Which repo? One of: {}. If it is none of these, add it to `profiles/{}/repos.yaml` and answer with its name.",
        profile.repos.keys().cloned().collect::<Vec<_>>().join(", "), profile.name)
}

impl App {
    pub(super) async fn triage(&self, key: &str, ctx: &mut Ctx) -> Result<IssueState> {
        let repos: Vec<&String> = self.profile.repos.keys().collect();
        let mut input = Self::issue_json(ctx);
        input["repos"] = json!(repos);
        input["required_fields"] = json!(self.profile.pr.required_fields);
        input["peer_repos"] = json!(peers::candidates(&self.profile));
        let out = self.agent(key, ctx, "refiner", input).await?;
        let p = &out["payload"];
        let new_repo = p["repo"].as_str().filter(|r| self.profile.repos.contains_key(*r)).map(String::from);
        // A re-triage onto another repo drops the untouched checkout of the old one; the next
        // step makes a fresh one. Without this /work stays the old repo.
        if ctx.main.worktree.is_some() && ctx.repo != new_repo && Self::untouched(ctx) {
            self.executor(ctx)?.forget(key).await?;
            ctx.main.worktree = None;
            ctx.worktree_intent = None;
            ctx.main.branch = None;
            ctx.main.base_sha = None;
            ctx.main.synced_sha = None;
        }
        Self::switch_repo(ctx, new_repo);
        let peers_question = self.refiner_peers(key, ctx, &p["peers"]).await?;
        ctx.acceptance = serde_json::from_value(p["acceptance_criteria"].clone()).unwrap_or_default();
        ctx.fields.extend(serde_json::from_value::<BTreeMap<String, String>>(p["fields"].clone()).unwrap_or_default());
        self.triage_route(ctx, p)?;
        if let (Some(id), Some(name), None, true) = (p["existing_pr"].as_u64(), ctx.repo.clone(), &ctx.existing_pr, Self::untouched(ctx)) {
            self.adopt_pr(key, ctx, &name, id).await?;
        }
        // A field the repo's UAT config produces (e.g. testing_url from a PR comment) comes later.
        let uat = ctx.repo.as_ref().and_then(|r| self.profile.repos.get(r)).map(|r| &r.uat);
        let missing: Vec<&String> = self.profile.pr.required_fields.iter()
            .filter(|f| !ctx.fields.contains_key(*f) && uat.and_then(|u| u.get(f.as_str())).is_none())
            .collect();
        if p["ready"] == true && ctx.repo.is_some() && missing.is_empty() && peers_question.is_none() {
            self.preflight(key, ctx).await?;
            return Ok(IssueState::Planning);
        }
        let mut questions: Vec<String> = serde_json::from_value(p["questions"].clone()).unwrap_or_default();
        questions.extend(peers_question);
        questions.extend(missing.iter().map(|f| format!("Please provide `{f}`.")));
        if ctx.repo.is_none() {
            questions.push(repo_question(&self.profile));
        }
        ctx.inbox = Some(self.inbox_add(key, "needs_info", &format!("{key}: questions before starting"),
            json!({"questions": questions, "summary": out["summary"]}))?);
        Ok(IssueState::NeedsInfo)
    }

    /// ADR 0022: the refiner's route (or the forced one, or `full` for the plan-check label),
    /// checked against the allowed routes; an unknown or disallowed one escalates. A run whose
    /// package was chosen without a route keeps that package's path.
    fn triage_route(&self, ctx: &mut Ctx, p: &Value) -> Result<()> {
        if ctx.package.is_some() && ctx.route.is_none() {
            return Ok(());
        }
        let picked = match &p["route"] {
            Value::Null => None,
            v => Some(serde_json::from_value::<Route>(v.clone()).map_err(|_| anyhow::anyhow!("refiner returned an unknown route {v}"))?),
        };
        let label = &self.profile.plan_review.label;
        let labelled = !label.is_empty() && ctx.issue.as_ref().is_some_and(|i| i.labels.contains(label));
        let route = workflow::triage_route(ctx.route, picked, labelled, &self.routes(ctx)?).map_err(anyhow::Error::msg)?;
        if route != ctx.route {
            ctx.save_events.push(("route", json!({"route": route, "reason": p["route_reason"], "by": if labelled { "label" } else { "triage" }})));
            ctx.route = route;
        }
        Ok(())
    }

    /// Run preflight (ADR 0032): code checks, no model, before the run's first checkout or when an
    /// answer resumes it. A failure escalates with `preflight: <check>: <what to do>`; no job runs.
    pub(super) async fn preflight(&self, key: &str, ctx: &Ctx) -> Result<()> {
        let name = ctx.repo.clone().context("preflight: no repo chosen")?;
        let Some(repo) = self.profile.repos.get(&name) else {
            bail!("preflight: repo: {name} is not in profiles/{}/repos.yaml; add it there or answer with another repo", self.profile.name);
        };
        if let Some(sel) = &ctx.package {
            if let Err(e) = sel.package(&self.root) {
                bail!("preflight: package: {e:#}; fix packages/{}/package.yaml (`dat package-check`) or restart the run with another package", sel.id);
            }
        }
        if let Err(e) = repo.ensure_source(&self.root, &name).await {
            // A lost connection while cloning is retried like any other.
            if offline(&e) { return Err(e); }
            bail!("preflight: checkout: {name}: {e:#}; check its `source` or clone URL in profiles/{}/repos.yaml", self.profile.name);
        }
        // Local jobs: the images this machine builds (`dat/*`, from `scripts/update.sh`) must be
        // here; others are pulled at job start. A worker's images are its probe's (`images_ready`).
        if matches!(self.run_host(ctx), Host::Local) && self.local.is_none() {
            let mut seen = vec![];
            for image in self.run_images(ctx).into_iter().filter(|i| i.starts_with("dat/")) {
                let here = runner::image_present(&image).await?;
                seen.push((image, here));
            }
            if let Some(why) = missing_image(&seen) { bail!("{why}"); }
        }
        if repo.commands.test.is_none() {
            self.event(key, "preflight", json!({"repo": name, "note": "no `test` command: gates can't run tests"}))?;
        }
        Ok(())
    }

    /// Continue an open PR instead of opening a new one; closed or missing PRs are ignored.
    async fn adopt_pr(&self, key: &str, ctx: &mut Ctx, name: &str, id: u64) -> Result<()> {
        let repo = self.repo(ctx)?.clone();
        let vcs = Vcs::for_repo(&self.root, &repo)?;
        let info = match vcs.pr_info(&repo, name, id).await {
            Ok(i) if i.state.eq_ignore_ascii_case("OPEN") && !i.branch.is_empty() => i,
            other => {
                self.event(key, "existing_pr", json!({"id": id, "ignored": format!("{:?}", other.map(|i| i.state))}))?;
                return Ok(());
            }
        };
        let comments = vcs.pr_comments(&repo, name, id).await.unwrap_or_default();
        self.event(key, "existing_pr", json!({"id": id, "url": info.url, "branch": info.branch}))?;
        ctx.main.pr = Some(Pr { id, url: info.url.clone() });
        ctx.main.pr_body = Some(info.description.clone());
        ctx.existing_pr = Some(json!({"id": id, "url": info.url, "branch": info.branch, "title": info.title,
            "description": info.description, "comments": comments}));
        // A worktree made from base before the PR was known: move it onto the PR branch.
        if let (Some(wt), Some(branch)) = (ctx.main.worktree.clone(), ctx.main.branch.clone()) {
            self.sweep_box(key, ctx).await?; // baseline gates may have started a box
            let exec = self.executor(ctx)?;
            let start = self.start_point(&*exec, name, &repo, &info.branch).await?;
            exec.restart(&wt, &branch, &start).await?;
            ctx.main.base_sha = Some(exec.head(&wt).await?);
            ctx.main.remote_tip = ctx.main.base_sha.clone();
            if exec.worker().is_some() {
                ctx.main.synced_sha = ctx.main.base_sha.clone();
            }
            ctx.main.baseline_ok = None;
        }
        Ok(())
    }

    /// Nothing built or published yet: re-triaging loses no work.
    pub(super) fn untouched(ctx: &Ctx) -> bool {
        ctx.main.pr.is_none() && !ctx.peers.iter().any(|p| p.state.as_ref().is_some_and(|s| s.worktree.is_some())) && match (&ctx.main.worktree, &ctx.main.base_sha) {
            (None, _) => true,
            // A worker's worktree is on another machine: its last fetched checkpoint tells.
            (Some(_), Some(base)) if ctx.worker.is_some() => ctx.main.synced_sha.as_ref().is_none_or(|s| s == base),
            (Some(w), Some(base)) => git::head(w).is_ok_and(|h| &h == base),
            _ => false,
        }
    }

    pub(super) async fn ensure_worktree(&self, key: &str, ctx: &mut Ctx) -> Result<()> {
        let repo = self.repo(ctx)?.clone();
        if ctx.main.worktree.is_none() {
            // A finished run of this key queued for cleanup goes first, so its forget can't
            // remove the new checkout (as a review does).
            self.finish_cleanups(key, Some(&self.run_host(ctx))).await?;
            let name = ctx.repo.clone().context("repository name")?;
            let source = repo.ensure_source(&self.root, &name).await?;
            // Before any agent works: a checkpoint that can't commit loses the run's turns.
            git::commit_identity(&source)?;
            let branch = self.profile.branch(key);
            let start = match ctx.existing_pr.as_ref().and_then(|p| p["branch"].as_str()) {
                Some(pr_branch) => pr_branch.to_string(),
                None => repo.base_branch()?,
            };
            let exec = self.executor(ctx)?;
            if let Some(worker) = exec.worker() {
                check_run_key(key, worker)?;
                check_remote_repo(&name, &repo, worker)?;
                check_remote_peers(&self.profile, &ctx.peers, worker)?;
            }
            // A lost sync makes no worktree: the run can still move.
            let start = self.start_point(&*exec, &name, &repo, &start).await?;
            // Stored before `prepare_worktree` is sent: a result that never comes back counts
            // as a worktree there until a retry settles it (spec §3.6).
            ctx.worktree_intent = Some(self.run_host(ctx));
            self.save_ctx(key, ctx)?;
            let made = exec.prepare_worktree(&WorktreeSpec {
                key: key.into(), repo_name: name, branch: branch.clone(), start, source: Some(source), detached: false,
            }).await;
            let wt = match made {
                Ok(wt) => wt,
                Err(e) => {
                    // A definite answer: no worktree was made. A lost worker keeps the intent.
                    // A refused op here is the prepare itself (its one op; a path is no blob).
                    if crate::worker::settled_err(&e) || crate::worker::refused_op(&e).is_some() {
                        ctx.worktree_intent = None;
                        self.save_ctx(key, ctx)?;
                    }
                    return Err(e);
                }
            };
            ctx.main.base_sha = Some(exec.head(&wt).await?);
            ctx.main.remote_tip = ctx.existing_pr.as_ref().and(ctx.main.base_sha.clone());
            if exec.worker().is_some() {
                ctx.main.synced_sha = ctx.main.base_sha.clone();
                // Made by this serve: nothing of a previous one to settle.
                self.settled.lock().unwrap().insert(key.to_string());
            }
            ctx.main.branch = Some(branch);
            ctx.main.worktree = Some(wt);
            ctx.worktree_intent = None;
            self.save_ctx(key, ctx)?;
        }
        self.ensure_peer_checkouts(key, ctx).await?;
        if let Some(r) = self.run_gate(key, ctx, GateKind::Setup).await?.into_iter().next() {
            self.gate_event(key, ctx, &r)?;
            // Before any work the environment itself is broken: a person must look. Once work has
            // started, the run's own changes broke it (e.g. a bad package.json); planning goes on
            // and the gates, which rerun setup, hand the failure to the agents who can fix it.
            if !r.ok && ctx.main.baseline_ok.is_none() {
                bail!("setup failed:\n{}", r.output);
            }
        }
        if ctx.main.baseline_ok.is_none() {
            let ok = self.run_gate(key, ctx, GateKind::Tests).await?.into_iter().next().is_none_or(|r| r.ok);
            ctx.main.baseline_ok = Some(ok);
            self.event_gate(key, ctx, "baseline", ok)?;
            self.save_ctx(key, ctx)?;
        }
        Ok(())
    }
}
