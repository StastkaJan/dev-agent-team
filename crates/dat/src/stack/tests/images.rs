use super::*;

#[test]
fn build_cmd_shows_step_output() {
    let args = BTreeMap::from([("DOCKER_UID".to_string(), "1000".to_string())]);
    assert_eq!(build_cmd(None, "atlas-app:latest", &args, "_docker/app"),
        "docker build --network host --progress=plain -t 'atlas-app:latest' --build-arg 'DOCKER_UID=1000' '_docker/app'");
    let c = build_cmd(Some("ci/Dockerfile"), DOCKERFILE_TAG, &BTreeMap::new(), ".");
    assert_eq!(c, "docker build --network host --progress=plain -f 'ci/Dockerfile' -t 'dat-stack:latest' '.'");
}

#[test]
fn image_source_resolution() {
    use crate::profile::PreloadImage;
    let built = PreloadImage::Built { image: "atlas-app".into(), context: "_docker/app".into(), build_args: [("DOCKER_UID".into(), "1000".into())].into() };
    let plain = PreloadImage::Plain("atlas-rabbit".into());
    let host = |s: &str| ImageSource::Host(s.into());
    // This machine: an exact label wins even if the context changed; an unchanged context
    // takes the host's latest; a changed one is built in the box.
    assert_eq!(resolve_source(&built, Some("sha256:l".into()), Some("sha256:x".into()), true, false).unwrap(), host("sha256:l"));
    assert_eq!(resolve_source(&built, None, Some("sha256:x".into()), false, false).unwrap(), host("sha256:x"));
    assert!(matches!(resolve_source(&built, None, Some("sha256:x".into()), true, false).unwrap(), ImageSource::Build { context, .. } if context == "_docker/app"));
    assert_eq!(resolve_source(&plain, None, Some("sha256:r".into()), true, false).unwrap(), host("sha256:r"));
    let err = resolve_source(&plain, None, None, false, false).unwrap_err().to_string();
    assert!(err.contains("atlas-rabbit") && err.contains("README"), "{err}");
    assert!(resolve_source(&built, None, None, false, false).is_err());
    // A worker labels by the base commit, so a changed context always builds in the box; an
    // unchanged one without its labelled image is built on the worker, never taken from latest.
    assert!(matches!(resolve_source(&built, Some("sha256:l".into()), None, true, true).unwrap(), ImageSource::Build { .. }));
    assert_eq!(resolve_source(&built, Some("sha256:l".into()), Some("sha256:x".into()), false, true).unwrap(), host("sha256:l"));
    assert!(matches!(resolve_source(&built, None, Some("sha256:x".into()), false, true).unwrap(),
        ImageSource::HostBuild { context, build_args } if context == "_docker/app" && build_args["DOCKER_UID"] == "1000"));
    assert_eq!(resolve_source(&plain, None, Some("sha256:r".into()), false, true).unwrap(), host("sha256:r"));
    let err = resolve_source(&plain, None, None, false, true).unwrap_err().to_string();
    assert!(err.contains("not on this worker") && err.contains("context"), "{err}");
}

/// A context only the run's branch has is built in the box, as in a local run; the bare
/// repo's base commit is never asked for it.
#[test]
fn a_worker_builds_a_context_the_branch_changed_in_the_box() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = tmp.path().join("wt");
    let base = crate::worker::testing::repo_with_commits(&wt, 1);
    std::fs::create_dir_all(wt.join("_docker/app")).unwrap();
    std::fs::write(wt.join("_docker/app/Dockerfile"), "FROM scratch\n").unwrap();
    git_in(&wt, &["add", "."]);
    git_in(&wt, &["commit", "-qm", "app"]);
    let base2 = crate::worker::testing::git(&wt, &["rev-parse", "HEAD"]);
    let bare = tmp.path().join("bare.git");
    git_in(tmp.path(), &["clone", "-q", "--bare", wt.to_str().unwrap(), bare.to_str().unwrap()]);
    std::fs::create_dir_all(wt.join("_docker/new")).unwrap();
    std::fs::write(wt.join("_docker/new/Dockerfile"), "FROM scratch\n").unwrap();
    git_in(&wt, &["add", "."]);
    git_in(&wt, &["commit", "-qm", "branch only"]);
    assert_eq!(worker_base_context(&bare, &wt, &base2, "_docker/new").unwrap(), None, "only the branch has it");
    let tree = crate::worker::testing::git(&wt, &["rev-parse", &format!("{base2}:_docker/app")]);
    assert_eq!(worker_base_context(&bare, &wt, &base2, "_docker/app").unwrap(), Some(tree), "unchanged: the base's tree");
    assert_eq!(worker_base_context(&bare, &wt, &base, "_docker/app").unwrap(), None, "added since that base");
}

#[test]
fn image_build_hints_label_the_context() {
    let repo: Repo = serde_yaml::from_str("vcs: local\nstack: {compose: c.yml, service: app, preload_images: [atlas-rabbit, {image: atlas-app, context: _docker/app, build_args: {DOCKER_UID: '1000'}}]}").unwrap();
    let hints = image_hints(&repo, Path::new("/src/atlas"));
    assert_eq!(hints, [
        "docker image inspect atlas-rabbit >/dev/null  # build it as the project's README says".to_string(),
        "docker build --label dat.context=$(git -C '/src/atlas' rev-parse HEAD:'_docker/app') --build-arg 'DOCKER_UID=1000' -t atlas-app '/src/atlas/_docker/app'".into(),
    ]);
}
