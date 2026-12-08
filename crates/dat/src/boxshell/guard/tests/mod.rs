use super::*;
use std::fs;
use std::process::Command;

mod glob;
mod ignored;
mod restore;
mod rules;

fn repo() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    for (f, c) in [("tests/a.php", "A"), ("src/b.php", "B"), (".gitignore", "tests/_output/\n")] {
        fs::create_dir_all(p.join(f).parent().unwrap()).unwrap();
        fs::write(p.join(f), c).unwrap();
    }
    for args in [vec!["init", "-q"], vec!["add", "."], vec!["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "i"]] {
        assert!(Command::new("git").arg("-C").arg(p).args(args).status().unwrap().success());
    }
    d
}
fn ro(p: &[&str]) -> Vec<WsPath> { p.iter().map(|s| WsPath::Dir(s.to_string())).collect() }

/// A new store path outside every worktree; the snapshot removes it when dropped.
fn store() -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    std::env::temp_dir().join(format!("dat-guard-test-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)))
}

fn take(wt: &Path, readonly: &[WsPath], whole: bool, except: &[WsPath]) -> Snapshot {
    super::take(wt, readonly, whole, except, &store()).unwrap()
}
fn ok((changed, err): (Vec<String>, Option<anyhow::Error>)) -> Vec<String> {
    assert!(err.is_none(), "{err:?}");
    changed
}

/// A Go-style repository: tests beside the code.
fn go_repo() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    for (f, c) in [("a.go", "A"), ("a_test.go", "AT"), ("pkg/b.go", "B"), ("pkg/b_test.go", "BT"), (".gitignore", "vendor/\n")] {
        fs::create_dir_all(p.join(f).parent().unwrap()).unwrap();
        fs::write(p.join(f), c).unwrap();
    }
    for args in [vec!["init", "-q"], vec!["add", "."], vec!["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "i"]] {
        assert!(Command::new("git").arg("-C").arg(p).args(args).status().unwrap().success());
    }
    d
}
fn glob() -> WsPath { WsPath::Glob("**/*_test.go".into()) }

fn git_in(p: &Path, args: &[&str]) {
    assert!(Command::new("git").arg("-C").arg(p).args(args).status().unwrap().success(), "{args:?}");
}

fn mkfifo(p: &Path) {
    assert!(Command::new("mkfifo").arg(p).status().unwrap().success());
}
