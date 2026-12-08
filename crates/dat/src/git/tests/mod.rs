use super::*;

mod pin;
mod push;
mod refname;
mod review_refs;
mod snapshot;
mod worktree;

fn init_repo(dir: &Path, branch: &str) {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", branch]).unwrap();
    git(dir, &["config", "user.email", "test@example.invalid"]).unwrap();
    git(dir, &["config", "user.name", "Test"]).unwrap();
}

fn head_of(wt: &Path) -> String {
    super::head(wt).unwrap()
}
