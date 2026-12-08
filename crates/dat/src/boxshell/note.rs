use super::*;

/// Largest compose file `compose_services` reads.
const MAX_COMPOSE: u64 = 1024 * 1024;

/// Service names of the repo's compose file in `wt`; `None` when it can't be read. The file is
/// the agent's to change: one that isn't a regular file (a fifo would block the read), is
/// reached through a symlink or is over 1 MiB is skipped.
pub fn compose_services(c: &crate::stack::Checkout) -> Option<Vec<String>> {
    let compose = c.stack.compose.as_ref()?;
    let text = guard::read_regular(&c.wt, Path::new(compose), MAX_COMPOSE).ok()??;
    let v: serde_yaml::Value = serde_yaml::from_str(&text).ok()?;
    Some(v.get("services")?.as_mapping()?.keys().filter_map(|k| k.as_str().map(String::from)).collect())
}

/// System-prompt instructions for a stack shell or plain repository check gateway. `shell`:
/// the job has a box shell socket. `codex`: a Codex agent, whose commands are cut at 600 s
/// (`DAT_BOX_CAP`), so `dat-box` calls are too, and which has no Bash tool timeout to set.
pub fn stack_note(repo: &crate::profile::Repo, services: Option<&[String]>, shell: bool, codex: bool, peers: &[String]) -> String {
    let Some(st) = &repo.stack else {
        if !shell || crate::gates::check_commands(repo).next().is_none() { return String::new(); }
        let checks: Vec<String> = crate::gates::check_commands(repo)
            .map(|(name, cmd)| format!("`dat-box -- '{name}'` runs `{cmd}`")).collect();
        return format!("Run configured checks directly in the repository's `{}` image through dat-box: {}. \
            Each call starts in /work and returns the real check output and exit status (0 pass, 1 fail, 124 timeout). \
            Only configured check names are accepted, not shell commands, setup, or --service. \
            Dependencies are already prepared in this worktree. They may include local overrides: passing here does not \
            prove CI installs the same packages. Diagnose failures from actual output; inspect manifest/lockfile and \
            installed APIs before attributing a CI failure to your source changes. Do not hide type errors to make a check pass.",
            repo.image, checks.join("; "));
    };
    if !shell {
        return "This repository's checks run in the project's stack after your job; failures come back to you \
            as `gate_failure`. This container has no project runtime: don't install one, and don't return `blocked` for that.".into();
    }
    let svc = st.service.as_deref().unwrap_or("the default service");
    let wd = st.workdir.as_ref().map(|w| format!(" (workdir `{w}`)")).unwrap_or_default();
    let mut note = format!("This repository's stack runs in a box next to this container, which has no project runtime \
        (don't install one). Run commands in the stack with `dat-box`:\n\
        `dat-box [--service <svc>] [--timeout <secs>] -- '<shell command>'`\n\
        Pass the shell command as ONE quoted argument, e.g. `dat-box -- 'composer install && vendor/bin/phpunit'` \
        (unquoted, `&&` and the rest would run here). It runs `sh -c <shell command>` in service `{svc}`{wd}, \
        or in the one `--service` names");
    if let Some(all) = services.filter(|s| !s.is_empty()) {
        note.push_str(&format!(" (services: {})", all.join(", ")));
    }
    note.push_str(". Output streams back and it exits with the command's exit code (124: timed out; 125: dat's error). ");
    note.push_str(if codex {
        "`--timeout` defaults to 480 s, which is also the most a call can take in this job. Calls run one at a time, and a \
        cold box can take minutes to start on the first call. "
    } else {
        "`--timeout` defaults to 480 s, at most 1680 s. Calls run one at a time, and a cold box can take minutes to start \
        on the first call: for `--timeout N`, set your Bash tool timeout to at least (N+120)*1000 ms (at most 1800000). "
    });
    if !peers.is_empty() {
        note.push_str(&format!("`dat-box --repo <peer> …` runs in a peer's stack (its default service unless `--service`): {}. \
            Only this job's repository may change: whatever a call changes in another repository's checkout is put back after it. ", peers.join(", ")));
    }
    note.push_str("Files you may not edit are put back after each call.");
    let c = &repo.commands;
    let checks: Vec<String> = [&c.test, &c.lint, &c.typecheck, &c.build].into_iter().flatten().map(|cmd| format!("`dat-box -- '{cmd}'`")).collect();
    if !checks.is_empty() {
        note.push_str(&format!(" Run the checks dat runs after your job the same way: {}.", checks.join(", ")));
    }
    note
}
