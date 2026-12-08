use super::*;
fn git(path: &Path, args: &[&str]) {
    assert!(std::process::Command::new("git")
        .arg("-C")
        .arg(path)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "core.hooksPath=/dev/null"
        ])
        .args(args)
        .output()
        .unwrap()
        .status
        .success());
}

#[test]
fn install_copies_only_validated_blobs_and_never_overwrites() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source");
    let root = tmp.path().join("host");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::create_dir_all(root.join("profiles/default")).unwrap();
    let bundle = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    std::fs::copy(
        bundle.join("profiles/default/profile.yaml"),
        root.join("profiles/default/profile.yaml"),
    )
    .unwrap();
    git(&source, &["init", "-q"]);
    let package = source.join("packages/custom");
    std::fs::create_dir_all(&package).unwrap();
    let mut manifest: Value = serde_json::from_slice(
        &std::fs::read(bundle.join("packages/opus-light/package.json")).unwrap(),
    )
    .unwrap();
    manifest["id"] = "custom".into();
    std::fs::write(package.join("package.json"), manifest.to_string()).unwrap();
    for file in ["triage.md", "work.md", "review.md"] {
        std::fs::write(package.join(file), "prompt").unwrap();
    }
    std::fs::write(package.join("install.sh"), "must not run or be installed").unwrap();
    git(&source, &["add", "."]);
    git(&source, &["commit", "-qm", "package"]);
    install_checkout(
        &root,
        "https://github.com/team/packages",
        "packages/custom",
        &source,
    )
    .unwrap();
    assert!(root.join("packages/custom/source.json").exists());
    assert!(!root.join("packages/custom/install.sh").exists());
    assert!(install_checkout(
        &root,
        "https://github.com/team/packages",
        "packages/custom",
        &source
    )
    .is_err());
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        manifest["id"] = "symlink".into();
        std::fs::write(package.join("package.json"), manifest.to_string()).unwrap();
        std::fs::remove_file(package.join("triage.md")).unwrap();
        symlink("/etc/passwd", package.join("triage.md")).unwrap();
        git(&source, &["add", "."]);
        git(&source, &["commit", "-qm", "bad package"]);
        assert!(install_checkout(
            &root,
            "https://github.com/team/packages",
            "packages/custom",
            &source
        )
        .is_err());
        assert!(!root.join("packages/symlink").exists());
    }
}
