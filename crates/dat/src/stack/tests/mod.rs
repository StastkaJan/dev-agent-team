use super::*;

mod admission;
mod commands;
mod egress;
mod files;
mod images;
mod live;
mod peers;
mod teardown;

use std::path::PathBuf;

fn compose_repo() -> Repo {
    serde_yaml::from_str("vcs: local\negress: [repo.packagist.org]\nstack: {compose: docker-compose.yml, service: app, user: '1000', workdir: /var/docker/backend, cpus: 8}").unwrap()
}

#[test]
fn sink_kinds_lists_every_kind_this_module_emits() {
    let src = [include_str!("../mod.rs"), include_str!("../admission.rs"), include_str!("../commands.rs"), include_str!("../docker.rs"), include_str!("../egress.rs"), include_str!("../exec.rs"), include_str!("../files.rs"), include_str!("../images.rs"), include_str!("../setup.rs"), include_str!("../shell.rs"), include_str!("../state.rs"), include_str!("../sweep.rs"), include_str!("../teardown.rs"),
        include_str!("../../boxshell/mod.rs"), include_str!("../../boxshell/call.rs"), include_str!("../../boxshell/close.rs"), include_str!("../../boxshell/gateway.rs"), include_str!("../../boxshell/note.rs"), include_str!("../../boxshell/worktree.rs")].concat();
    let mut found = vec![];
    for pat in ["sink)(\"", "sink(\""] {
        for rest in src.split(pat).skip(1) {
            found.push(rest.split('"').next().unwrap());
        }
    }
    assert!(found.len() >= SINK_KINDS.len(), "{found:?}");
    for k in found {
        assert!(SINK_KINDS.contains(&k), "{k} is emitted but not in SINK_KINDS: a worker's {k} would be dropped");
    }
}

fn locked_down(spec: &BoxSpec) {
    let a = box_run_args(spec).join(" ");
    assert!(a.ends_with("--host=unix:///var/run/docker.sock --storage-driver=overlay2"), "{a}");
    for want in ["--runtime=sysbox-runc", "--network dat-box-ATLAS-1", "--label dat.box=ATLAS-1", "--label dat.repo=atlas",
        "--label dat.memory=10737418240", "--label dat.boxcache=dat-boxcache-atlas-0", "--label dat.managed=true",
        "--memory 10737418240", "--cpus 8", "--pids-limit 8192",
        "-v /wt/ATLAS-1:/work", "-v dat-boxcache-atlas-0:/var/lib/docker", "-v /src/.env:/work/.env:ro",
        "-v /root/data/boxes/ATLAS-1:/dat:ro", "--entrypoint dockerd dat/box --host=unix:///var/run/docker.sock"] {
        assert!(a.contains(want), "missing {want:?} in {a}");
    }
    for banned in ["--privileged", "docker.sock:", "-p ", "--publish", "--cap-add", "--device", "--security-opt", "--userns=host",
        "--network host", "tcp://", "dat-agents"] {
        assert!(!a.contains(banned), "{banned:?} in {a}");
    }
    // Whatever the spelling, the box never joins the host network (exec_args does, inside the box).
    let args = box_run_args(spec);
    assert!(args.windows(2).all(|w| !(w[0] == "--network" && w[1] == "host")) && !args.iter().any(|x| x == "--net=host" || x == "--network=host"), "{args:?}");
}

fn primary(repo: &Repo) -> Checkout {
    Checkout::primary("atlas", Path::new("/wt/ATLAS-1"), repo.stack.as_ref().unwrap())
}

fn peered_target(root: &Path) -> Target {
    let peer: Repo = serde_yaml::from_str("vcs: local\negress: [registry.npmjs.org, peer-only.example.net]\nstack: {compose: dc.yml, service: worker, memory: 2g, cpus: 2, cache: {worker: [/root/.npm]}, prepare: 'mkdir -p \"$DAT_CACHE/x\"'}").unwrap();
    Target { target: None, root: root.into(), key: "ATLAS-1".into(), repo_name: "atlas".into(), repo: compose_repo(), wt: PathBuf::from("/wt/ATLAS-1"),
        base_sha: None, boxes: Default::default(), managed: true, sink: noop_sink(), shipped: None,
        peers: vec![PeerTarget { repo_name: "pr".into(), repo: peer, wt: PathBuf::from("/r/data/worktrees/peers/pr/ATLAS-1") , files: vec![], sha: None }] }
}

fn info(key: &str, repo: &str, gib: u64, volume: &str) -> BoxInfo {
    BoxInfo { key: key.into(), root: String::new(), repo: repo.into(), memory: gib << 30, volume: volume.into(), proxy_key: String::new(), managed: true, running: true }
}

fn state_dir(root: &Path, key: &str, managed: bool) {
    let dir = root.join("data/boxes").join(key);
    std::fs::create_dir_all(&dir).unwrap();
    write_state(&dir, &State { wt: "/wt".into(), proxy_key: None, managed, peers: vec![] }).unwrap();
}

fn git_in(dir: &Path, args: &[&str]) {
    assert!(std::process::Command::new("git").arg("-C").arg(dir).args(args).status().unwrap().success());
}

fn stk(pats: &[&str]) -> Stack {
    let files = pats.iter().map(|p| crate::profile::FileEntry::Pattern(p.to_string())).collect();
    Stack { files, ..mapped_stack(&[]) }
}

fn mapped_stack(m: &[(&str, &Path)]) -> Stack {
    let files: Vec<String> = m.iter().map(|(p, f)| format!("{{path: {p}, from: {}}}", f.display())).collect();
    serde_yaml::from_str(&format!("compose: c.yml\nfiles: [{}]\n", files.join(", "))).unwrap()
}

/// A git repo ignoring `.env.local` (checkout has "A" if `checkout`) and a 0600 `from` file with "B".
fn mapped_fixture(ignore: bool, checkout: bool, mode: u32) -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let (src, wt) = (tmp.path().join("src"), tmp.path().join("wt"));
    for d in [&src, &wt] {
        std::fs::create_dir_all(d).unwrap();
        git_in(d, &["init", "-q"]);
        std::fs::write(d.join(".gitignore"), if ignore { ".env.local\n" } else { "" }).unwrap();
    }
    if checkout { std::fs::write(src.join(".env.local"), "A").unwrap(); }
    let from = tmp.path().join("box.env");
    std::fs::write(&from, "B").unwrap();
    std::fs::set_permissions(&from, std::fs::Permissions::from_mode(mode)).unwrap();
    (tmp, src, wt, from)
}

fn unsafe_uid() -> u32 {
    String::from_utf8(std::process::Command::new("id").arg("-u").output().unwrap().stdout).unwrap().trim().parse().unwrap()
}

fn box_tests_enabled() -> bool {
    let runtimes = std::process::Command::new("docker").args(["info", "--format", "{{json .Runtimes}}"]).output();
    std::env::var("DAT_BOX_TESTS").as_deref() == Ok("1")
        && runtimes.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("sysbox-runc"))
        && std::process::Command::new("docker").args(["image", "inspect", BOX_IMAGE]).output().is_ok_and(|o| o.status.success())
}

fn sh_out(cmd: &str, args: &[&str]) -> String {
    String::from_utf8_lossy(&std::process::Command::new(cmd).args(args).output().unwrap().stdout).trim().to_string()
}
