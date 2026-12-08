use super::*;

pub(super) async fn install(root: &Path, input: Value) -> Result<Value> {
    let url = input["url"].as_str().context("Git URL")?;
    validate_api(url)?;
    let subdir = input["subdir"].as_str().unwrap_or("").trim_matches('/');
    ensure!(
        subdir.is_empty() || subdir.split('/').all(|s| identifier(s)),
        "package subdirectory must contain simple directory names"
    );
    let revision = input["revision"].as_str().unwrap_or("");
    let tmp = tempfile::tempdir()?;
    let checkout = tmp.path().join("source");
    let mut cmd = tokio::process::Command::new("git");
    cmd.args([
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "protocol.file.allow=never",
        "clone",
        "--no-checkout",
        "--depth",
        "1",
        "--single-branch",
    ]);
    if !revision.is_empty() {
        cmd.arg("--branch").arg(revision);
    }
    cmd.arg("--")
        .arg(url)
        .arg(&checkout)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(std::time::Duration::from_secs(120), cmd.output())
        .await
        .context("package download timed out")??;
    ensure!(
        output.status.success(),
        "could not download package; check the HTTPS Git URL, branch/tag, and Git credentials"
    );
    install_checkout(root, url, subdir, &checkout)
}

pub(super) fn install_checkout(root: &Path, url: &str, subdir: &str, checkout: &Path) -> Result<Value> {
    let read_blob = |name: &str| -> Result<Option<Vec<u8>>> {
        let path = if subdir.is_empty() {
            name.to_string()
        } else {
            format!("{subdir}/{name}")
        };
        let tree = std::process::Command::new("git")
            .arg("-C")
            .arg(&checkout)
            .args(["ls-tree", "HEAD", "--", &path])
            .output()?;
        ensure!(tree.status.success(), "could not inspect package");
        if tree.stdout.is_empty() {
            return Ok(None);
        }
        ensure!(
            tree.stdout.starts_with(b"100644 blob ") || tree.stdout.starts_with(b"100755 blob "),
            "package files must be regular files"
        );
        let size = std::process::Command::new("git")
            .arg("-C")
            .arg(checkout)
            .args(["cat-file", "-s", &format!("HEAD:{path}")])
            .output()?;
        let size: usize = String::from_utf8(size.stdout)?.trim().parse()?;
        ensure!(size <= 1024 * 1024, "package file larger than 1 MB");
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(checkout)
            .args(["show", &format!("HEAD:{path}")])
            .output()?;
        ensure!(
            output.status.success() && output.stdout.len() <= 1024 * 1024,
            "package file missing or larger than 1 MB"
        );
        Ok(Some(output.stdout))
    };
    let manifest =
        read_blob("package.json")?.context("no package.json in the selected directory")?;
    let package: packages::Package =
        serde_json::from_slice(&manifest).context("invalid workflow package manifest")?;
    ensure!(
        package.engine == packages::Engine::SingleAgent,
        "downloaded packages must use the single_agent engine"
    );
    packages::validate_id(&package.id)?;
    let dest = root.join("packages").join(&package.id);
    ensure!(
        !dest.exists(),
        "package already installed; publish a new ID for a different version"
    );
    std::fs::create_dir_all(root.join("packages"))?;
    let staging = tempfile::tempdir_in(root.join("packages"))?;
    let dir = staging.path().join("packages").join(&package.id);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("package.json"), manifest)?;
    for file in ["_common.md", "triage.md", "work.md", "review.md"] {
        if let Some(bytes) = read_blob(file)? {
            std::fs::write(dir.join(file), bytes)?;
        }
    }
    let loaded = packages::load(staging.path(), &package.id)?;
    // Threat model #14: an install below the team's check floor is refused (no profile: no floor).
    if let Ok(p) = profile::load(root, &profile::active_name(root)) {
        loaded.keeps_floor(&p.checks_floor)?;
    }
    let commit = std::process::Command::new("git")
        .arg("-C")
        .arg(checkout)
        .args(["rev-parse", "HEAD"])
        .output()?;
    ensure!(
        commit.status.success(),
        "could not record installed revision"
    );
    std::fs::write(
        dir.join("source.json"),
        serde_json::to_vec_pretty(
            &json!({"url": url, "subdir": subdir, "commit": String::from_utf8(commit.stdout)?.trim()}),
        )?,
    )?;
    std::fs::rename(dir, dest)?;
    read(root)
}
