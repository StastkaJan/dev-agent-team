use super::*;

#[derive(Debug, PartialEq)]
pub enum ImageSource {
    /// Image ID in the worker's image store, preloaded into the box.
    Host(String),
    /// Branch changed the context: build it inside the box.
    Build { context: String, build_args: BTreeMap<String, String> },
    /// Worker: no image of the base commit's context yet; build it on the host from the
    /// worker's bare repo (spec §6.2).
    HostBuild { context: String, build_args: BTreeMap<String, String> },
}

/// `labelled`: host image with `dat.context=<tree hash>` (the branch's HEAD here, the base
/// commit's on a worker); `latest`: host `<image>:latest`; `changed`: the run's branch changed
/// the context compared with its base; `on_worker`: the box is on a LAN worker (spec §6.2).
pub fn resolve_source(entry: &PreloadImage, labelled: Option<String>, latest: Option<String>, changed: bool, on_worker: bool) -> anyhow::Result<ImageSource> {
    let missing = || match (entry, on_worker) {
        (PreloadImage::Plain(_), true) => anyhow::anyhow!("image {} is not on this worker, and a plain `preload_images` entry has no context \
            to build it from: give it a `context`, or build it on the worker by hand", entry.image()),
        _ => anyhow::anyhow!("image {} is not on this worker; build it as the project's README says (see `dat stack images`)", entry.image()),
    };
    match entry {
        PreloadImage::Plain(_) => latest.map(ImageSource::Host).ok_or_else(missing),
        PreloadImage::Built { context, build_args, .. } => {
            let in_box = || ImageSource::Build { context: context.clone(), build_args: build_args.clone() };
            match (labelled, changed, on_worker) {
                (_, true, true) => Ok(in_box()),
                (Some(id), _, _) => Ok(ImageSource::Host(id)),
                (None, false, true) => Ok(ImageSource::HostBuild { context: context.clone(), build_args: build_args.clone() }),
                (None, false, false) => latest.map(ImageSource::Host).ok_or_else(missing),
                (None, true, false) => Ok(in_box()),
            }
        }
    }
}

/// In-box `docker build` on the box's network. Plain progress, not `-q`: a failed build must
/// show the failing step's own output (the gate keeps the tail), or the agent can't fix it.
pub fn build_cmd(dockerfile: Option<&str>, tag: &str, build_args: &BTreeMap<String, String>, context: &str) -> String {
    let file = dockerfile.map(|f| format!(" -f {}", sh_quote(f))).unwrap_or_default();
    let args: String = build_args.iter().map(|(k, v)| format!(" --build-arg {}", sh_quote(&format!("{k}={v}")))).collect();
    format!("docker build --network host --progress=plain{file} -t {}{args} {}", sh_quote(tag), sh_quote(context))
}

pub(super) fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Commands that build the worker's host images; labelled builds give exact matches.
pub fn image_hints(repo: &Repo, source: &Path) -> Vec<String> {
    let Some(stack) = &repo.stack else { return vec![] };
    let src = source.display().to_string();
    stack.preload_images.iter().map(|e| match e {
        PreloadImage::Plain(i) => format!("docker image inspect {i} >/dev/null  # build it as the project's README says"),
        PreloadImage::Built { image, context, build_args } => {
            let args: String = build_args.iter().map(|(k, v)| format!("--build-arg {} ", sh_quote(&format!("{k}={v}")))).collect();
            format!("docker build --label dat.context=$(git -C {} rev-parse HEAD:{}) {args}-t {image} {}",
                sh_quote(&src), sh_quote(context), sh_quote(&format!("{src}/{context}")))
        }
    }).collect()
}

pub(super) fn host_storage_driver() -> Result<Option<String>> {
    let out = docker(&["info", "--format", "{{.Driver}}"])?;
    anyhow::ensure!(out.status.success(), "docker info: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(Some(String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|d| !d.is_empty()))
}

fn host_id(reference: &str) -> Result<Option<String>> {
    let out = docker(&["image", "inspect", "-f", "{{.Id}}", reference])?;
    Ok(out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()))
}

pub(crate) fn host_labelled(image: &str, tree: &str) -> Result<Option<String>> {
    let out = docker(&["images", "--no-trunc", "--filter", &format!("reference={image}"), "--filter", &format!("label=dat.context={tree}"), "--format", "{{.ID}}"])?;
    Ok(String::from_utf8_lossy(&out.stdout).lines().next().map(String::from))
}

/// On a worker: the tree id of `context` at the run's base in the bare repo, or None when the
/// worktree changed it since `base`. A changed context (one only the branch has, too) is built in
/// the box as in a local run, so its base tree isn't needed.
pub(super) fn worker_base_context(bare: &Path, wt: &Path, base: &str, context: &str) -> Result<Option<String>> {
    if crate::git::path_changed(wt, base, context)? {
        return Ok(None);
    }
    crate::worker::images::context_tree(bare, base, context).map(Some)
}

/// One `preload_images` entry into the box, tagged `<image>:latest`; drops its other versions there.
pub(super) async fn preload(t: &Target, c: &Checkout, entry: &PreloadImage) -> Result<Value, SetupErr> {
    let image = entry.image();
    let host = |e: anyhow::Error| Step::PreloadHost.fail(e);
    if t.shipped.is_some() {
        // A laptop named this entry: never an option, a tag or a path outside the repository.
        crate::worker::images::check_entry(entry).map_err(host)?;
    }
    let latest = host_id(&format!("{image}:latest")).map_err(host)?;
    // The run's base commit is the primary's; a peer's is its own commit, which only a worker
    // builds from (here its worktree is what is built).
    let peer = t.peers.iter().find(|p| !c.is_primary() && p.repo_name == c.repo);
    let base = match peer {
        None => t.base_sha.as_deref(),
        Some(p) => p.sha.as_deref().filter(|_| t.shipped.is_some()),
    };
    let bare = |sh: &Shipped| match peer {
        None => Ok(sh.bare.clone()),
        Some(p) => sh.peer_bares.get(&p.repo_name).cloned().with_context(|| format!("peer {}: no bare repository on this worker", p.repo_name)),
    };
    let (labelled, changed) = match (entry, &t.shipped) {
        // A worker labels by the context at the run's base: its bare repo has none of the
        // branch's work, and a context the branch changed is built in the box (spec §6.2).
        (PreloadImage::Built { context, .. }, Some(sh)) => {
            let base = base.context("a worker builds host images at the run's base commit, and the gate names none").map_err(host)?;
            match worker_base_context(&bare(sh).map_err(host)?, &c.wt, base, context).map_err(host)? {
                Some(tree) => (host_labelled(image, &tree).map_err(host)?, false),
                None => (None, true),
            }
        }
        (PreloadImage::Built { context, .. }, None) => {
            let dirty = crate::git::path_dirty(&c.wt, context).map_err(host)?;
            let labelled = if dirty { None } else { host_labelled(image, &crate::git::tree_hash(&c.wt, context).map_err(host)?).map_err(host)? };
            let changed = match base { Some(base) => crate::git::path_changed(&c.wt, base, context).map_err(host)?, None => false };
            (labelled, changed)
        }
        (PreloadImage::Plain(_), _) => (None, false),
    };
    let tag = format!("{image}:latest");
    let key = &t.key;
    let fail = |s: Step, out: String| s.fail(anyhow::anyhow!("{image}: {} failed:\n{out}", s.label()));
    let (source, built) = match resolve_source(entry, labelled, latest, changed, t.shipped.is_some()).map_err(host)? {
        ImageSource::HostBuild { context, build_args } => {
            let sh = t.shipped.as_ref().context("only a worker builds host images").map_err(host)?;
            let base = base.context("no base commit to build at").map_err(host)?;
            // The box's own verified copies (`mount_files`), not the staging: a later shipment
            // or a reap can't change what this build reads.
            let files = match peer {
                None => crate::worker::files::staged_pairs(&box_dir(&t.root, key).join("files"), &sh.files),
                Some(p) => crate::worker::files::staged_pairs(&box_dir(&t.root, key).join("files-peers").join(&p.repo_name), &p.files),
            };
            let id = crate::worker::images::build(&t.root, &bare(sh).map_err(host)?, base, image, &context, &build_args, &files).await
                .map_err(|e| Step::WorkerBuild.fail(e))?;
            (ImageSource::Host(id), true)
        }
        s => (s, false),
    };
    match source {
        ImageSource::Host(id) => {
            let (present, _) = in_box(key, &format!("docker image inspect {id} >/dev/null 2>&1"), Duration::from_secs(30)).await?;
            if !present {
                let pipe = tokio::process::Command::new("sh").args(["-c", "docker save \"$1\" | docker exec -i \"$2\" docker load -q", "sh", &id, &box_name(key)])
                    .kill_on_drop(true).output();
                let out = tokio::time::timeout(Duration::from_secs(1800), pipe).await.context("image load timed out")??;
                if !out.status.success() { return Err(fail(Step::PreloadLoad, String::from_utf8_lossy(&out.stderr).into_owned())); }
            }
            let (ok, out) = in_box(key, &format!("docker tag {id} {} && for i in $(docker images --no-trunc -q {}); do [ \"$i\" = {id} ] || docker rmi -f \"$i\" >/dev/null; done",
                sh_quote(&tag), sh_quote(image)), Duration::from_secs(120)).await?;
            if !ok { return Err(fail(Step::PreloadTag, out)); }
            Ok(json!({"image": image, "source": if built { "worker-build" } else { "host" }, "id": id, "copied": !present}))
        }
        ImageSource::Build { context, build_args } => {
            let (ok, out) = in_box_at(key, &c.mount, &[], &build_cmd(None, &tag, &build_args, &context), Duration::from_secs(3600)).await?;
            if !ok { return Err(fail(Step::PreloadBuild, out)); } // the branch changed the context
            Ok(json!({"image": image, "source": "build", "context": context}))
        }
        ImageSource::HostBuild { .. } => Err(host(anyhow::anyhow!("{image}: the worker build was not made"))),
    }
}
