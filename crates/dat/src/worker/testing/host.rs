use super::*;

/// Every file below `dir`, for tests that grep what a root holds.
pub(crate) fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() { out.extend(files_under(&p)); } else { out.push(p); }
    }
    out
}

/// target/debug/dat. Unit tests run from target/debug/deps/dat-<hash> (or deeper, in newer
/// cargo's build-dir layout); cargo builds the binary in target/debug because the package has
/// integration tests (crates/dat/tests/). The nearest ancestor holding a `dat` file.
pub(crate) fn test_dat_exe() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    exe.ancestors().skip(1).map(|a| a.join("dat")).find(|d| d.is_file())
        .unwrap_or_else(|| panic!("no dat binary above {}: run `cargo test -p dat`, which builds it for crates/dat/tests", exe.display()))
}

/// Kills the `dat worker daemon` of a root when dropped.
pub(crate) struct StopDaemon(pub PathBuf);

impl Drop for StopDaemon {
    fn drop(&mut self) {
        if let Ok(pid) = std::fs::read_to_string(self.0.join("data/worker/daemon.pid")) {
            let _ = std::process::Command::new("kill").arg(pid.trim()).status();
        }
    }
}

/// A `docker` in `dir` that logs its arguments to `dir/docker.log`, prints `dir/ps_out` for
/// `ps` and does nothing else. Returns a `PATH` with it first, for the `dat` processes a test
/// starts: they must never touch the host's Docker.
pub(crate) fn fake_docker_path(dir: &Path) -> String {
    write_script(&dir.join("docker"), FAKE_DOCKER);
    let _ = std::fs::remove_file(dir.join("docker.log"));
    format!("{}:{}", dir.display(), std::env::var("PATH").unwrap_or_default())
}

/// An executable shell script at `path`, run once (with `noop`) so it is known to exec: a
/// parallel test forking right now holds it open for writing until it execs (ETXTBSY).
pub(crate) fn write_script(path: &Path, script: &str) {
    std::fs::write(path, script).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    for _ in 0..200 {
        // Null stdio: a script that doesn't know `noop` must not wait on the test's stdin.
        let probe = std::process::Command::new(path).arg("noop")
            .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
        match probe {
            Err(e) if e.raw_os_error() == Some(26) => std::thread::sleep(Duration::from_millis(10)),
            r => {
                r.unwrap();
                break;
            }
        }
    }
}

/// `git -C dir args…`; panics on failure.
pub(crate) fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A repository on `master` with `n` commits; returns HEAD.
pub(crate) fn repo_with_commits(dir: &Path, n: usize) -> String {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "master"]);
    git(dir, &["config", "user.email", "t@example.invalid"]);
    git(dir, &["config", "user.name", "t"]);
    for i in 0..n {
        std::fs::write(dir.join("f"), i.to_string()).unwrap();
        git(dir, &["add", "f"]);
        git(dir, &["commit", "-qm", &format!("c{i}")]);
    }
    git(dir, &["rev-parse", "HEAD"])
}

const FAKE_DOCKER: &str = r#"#!/bin/sh
[ "$1" = noop ] && exit 0
d=$(dirname "$0")
printf '%s\n' "$*" >> "$d/docker.log"
if [ "$1" = ps ] && [ -e "$d/ps_out" ]; then cat "$d/ps_out"; fi
exit 0
"#;

/// A laptop root with this checkout's image contexts and stand-in dat-proxy and dat-mcp binaries.
pub fn laptop_with_images(root: &Path) {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../images");
    for f in ["box/Dockerfile", "egress/Dockerfile", "agent-base/Dockerfile", "agent-base/dat-box",
        "agent-playwright/Dockerfile", "agent-playwright/browser.mjs", "agent-playwright/browser.test.mjs", "proxy/prebuilt.Dockerfile", "mcp/prebuilt.Dockerfile"] {
        let to = root.join("images").join(f);
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::copy(src.join(f), &to).unwrap();
    }
    std::fs::write(root.join("images/proxy/dat-proxy"), b"proxy").unwrap();
    std::fs::write(root.join("images/mcp/dat-mcp"), b"mcp").unwrap();
}

/// A fake `docker` in `dir` for a daemon's status: Docker 28 whose images are the lines
/// `<image> <label>` of `dir/labels` (`set_labels`); every other call answers nothing.
pub fn labelled_docker(dir: &Path) -> std::path::PathBuf {
    let docker = dir.join("docker");
    write_script(&docker, "#!/bin/sh\nd=$(dirname \"$0\")\ntouch \"$d/labels\"\ncase \"$1\" in\n\
        version) echo 28.0.0;;\n\
        images) cut -d' ' -f1 \"$d/labels\" | sed 's/$/:latest/';;\n\
        image) shift 4; for i in \"$@\"; do grep \"^$i \" \"$d/labels\" | cut -d' ' -f2; done;;\n\
        esac\nexit 0\n");
    docker
}

/// The images `labelled_docker` in `dir` reports, with their `dat.setup` labels.
pub fn set_labels(dir: &Path, labels: &std::collections::BTreeMap<String, String>) {
    let lines: String = labels.iter().map(|(i, l)| format!("{i} {l}\n")).collect();
    std::fs::write(dir.join("labels"), lines).unwrap();
}
