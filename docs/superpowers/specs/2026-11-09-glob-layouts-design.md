# Glob layouts: role split for repos whose tests sit beside the code

Status: implemented, 2026-11-10. Builds on [agent box shell](2026-10-29-agent-box-shell-design.md).

## 1. Why

A repo's `layout` names two directories, `src` and `tests`, and the default roles use them as
workspace paths: the implementer can't write `{tests}`, the test author can't write `{src}`, qa
writes only `{tests}/qa`. Go (and Rust unit tests, many JS repos) keep tests beside the code
(`foo.go` + `foo_test.go`). For prebid-server the defaults point at `src/` and `tests/`, which
don't exist: the split protects nothing, and every job gets empty `src/` and `tests/` dirs
(`runner.rs` creates bind sources). In run PL-6574 the test author could have edited
`module.go`, and the implementer the tests, without dat noticing.

Goal: a repo can say "tests are the files matching a glob, src is everything else", and the
same guarantees hold as for directory layouts.

## 2. Goals, non-goals

Goals:
- `layout.tests` may be a glob: `tests: '**/*_test.go'`.
- `layout.src: '.'` with a glob `tests`: everything that isn't a test file.
- The implementer can't change test files; the test author can't change non-test files; qa
  writes only its own folder. Same outcome for a role with or without `agent_shell`, on the
  laptop and on a worker.
- Directory layouts behave exactly as today.

Non-goals:
- Several globs, or globs in `src`. One test glob covers the cases we have (Go, `*.test.ts`).
  Consequence, seen on S2S-102: the test author can't write test fixtures that don't match the
  glob (`testdata/`, a config file a test loads). They are source, so the manager has to give
  them to the implementer. If that becomes common, a second glob for fixtures, writable by the
  test author, is the next step.
- Globs in `agents.yaml` paths other than through `{src}`/`{tests}`.

## 3. Config

```yaml
prebid-server:
  layout: {src: '.', tests: '**/*_test.go'}
```

A layout value is a glob when it contains `*`, `?` or `[`. Allowed combinations:
- both plain paths (today);
- `tests` a glob and `src` `.` (everything but tests).

Anything else (`src` a glob, `tests` a glob with `src` a real directory, `{tests}/x` built on a
glob) is a config error at load time, naming the repo and the role path.

qa's writable `{tests}/qa` can't be built on a glob. With a glob `tests`, `{tests}/qa` expands to
`qa` (a top-level folder), and the qa prompt's layout says so.

## 4. Meaning of the expanded paths

Expansion (`Repo::expand`) stays textual, but returns a typed path: `Dir(p)` or `Glob(g)` /
`AllBut(g)`:
- `{tests}` with a glob → `Glob(g)`; `{src}` with `.` and a glob `tests` → `AllBut(g)`.
- Pathspecs: `Dir(p)` → `p`; `Glob(g)` → `:(glob)g`; `AllBut(g)` → `:/` + `:(exclude,glob)g`.

So the implementer is `mode: rw, readonly: [Glob]`, and the test author `mode: rw, readonly:
[AllBut]`, which is the same as `mode: ro, writable: [Glob]`. The test author is normalised to
that form so the guard's existing whole-tree path handles it.

## 5. Enforcement, place by place

1. **Mounts** (`runner.rs`). Only `Dir` paths are bind-mounted (and created). A role with a glob
   path gets `/work` read-write (for `AllBut`: the whole worktree, as `writable` can't be mounted
   either). `check_workspace` skips the symlink walk for glob paths and rejects `..`, absolute
   globs, `:` and `,` as now.
2. **Put-back at job end** (`flow.rs` `readonly_base` / `put_back_readonly`, `git::put_back`).
   Today it runs only for `agent_shell` repos, because mounts already stop the container. With
   a glob path the mount doesn't, so put-back runs for every job of such a role, shell or not.
   `readonly_specs` builds the pathspecs of §4. `put_back` already takes pathspecs (no literal
   mode for the specs; names go back literally). Changes put back are counted in
   `readonly_put_back` as now. A role whose read-only paths had to be put back gets a note in
   its next round's input naming the count, so it learns rather than repeats. The count is the
   git put-back's plus the filesystem guard's (3.): without a box shell the executor's, on
   `agent_shell` repos every path the box shell put back during the job (each call's restore
   and the close's, counted once; S2S-102, where the shell's reverts were dropped and the
   implementer looped). The guard's paths are named in the note too, redacted as
   `box_shell_closed` redacts them, with every call's secrets and the close's (withheld when the
   mounted files can't be read at the close); "including: …" when the count also has the git
   put-back's files, which come without names. The note says
   dat's guard put them back and that dat, not the role, stages and commits.
3. **Box-shell guard** (`boxshell/guard.rs`). `Glob(g)` read-only: the guard treats the
   paths as pathspecs (it already passes them to `git ls-files`), but every place that treats a
   path as a directory switches to whole-tree handling: `ro_ignore_files` takes `**/.gitignore`,
   `outside_rules` takes the repository's `info/exclude` only, `ignored_dirs` and
   `remove_special_rule_files` walk the whole tree. Any `.gitignore` anywhere can hide a test file,
   so all of them are guarded, as for `whole: true`. `AllBut(g)` is `whole: true, except: [Glob]`.
   **The implementer's own `.gitignore` edits** (changed after S2S-102, where the implementer had
   to un-ignore a fixture and the guard kept reverting the root `.gitignore`): for a scope of
   read-only globs only (`readonly: [Glob]`, no directory, not `whole`), new, edited and deleted
   `.gitignore`s are kept only when they can never make git ignore a path (Round 6, I1: a rule
   that matches no test file yet would keep the test author's later test out of every commit)
   and don't change which existing protected files git ignores. First, per rule file, a line
   diff (longest common subsequence of the lines, missing file = no lines): every added line
   must be a negation (`!…`), a comment or blank (only spaces, which git trims), every removed
   line must not be a negation, the remaining lines stay in order. Last match wins in a file and
   a deeper file decides only when it matches, so such an edit can only move a decision to "not
   ignored". `\!…` and `\#…` (escaped: patterns), a leading space, a tab-only line or a
   byte-order mark count as ignore rules (safe side); a reordered rule never passes. Never kept
   either (Round 7): an edit where the old or new file is over 1 MiB (git drops a rule file over
   100 MiB whole, its negations too), or where either holds a UTF-8 byte-order mark anywhere (git
   reads one only at a file's start, so moving a line changes whether it is a negation). Then the
   restore copies the role's differing `.gitignore`s and compares the set of protected files git
   ignores (`ls-files --cached --others --ignored --exclude-standard -- <glob>`: tracked files a
   rule matches, and untracked ones one by one, in ignored directories too) under the role's
   rules and under `take`'s, twice: with the role's files (catches a rule that hides a test file
   it creates or edits) and, after every protected file is back, with `take`'s (catches one that
   hides a test file it deleted, which comes back). Equal both times: the role's rule files go
   back in place and aren't reported; else, or on any error, all of them stay as `take` saw
   them, as before. Never kept: a `.gitignore` that isn't a regular file (a symlink, which git
   doesn't read), one that is itself a protected file, or any when the role planted a rule file
   git would block on (a fifo). This keeps the guarantee: protected files end the job as they
   were, and git sees exactly the protected files it saw (a rule that hides or un-hides one, also
   a tracked one, goes back), so no change to them reaches a commit, with or without a box shell
   (the same `Snapshot` restore runs per call, at the close and in the executor's guard; the git
   put-back's pathspecs never covered `.gitignore` for the implementer), and no kept rule can
   hide a test file written later: kept edits only un-ignore. `.git/info/exclude` and `.gitattributes` stay as before. The test author keeps none of its
   `.gitignore` edits: they aren't test files, and its scope is the whole tree.
   A glob scope also guards what git doesn't list: ignored files in the scope (one by one, so the
   test author's own tests in a new ignored directory stay), and new nested repositories.
   Directories git can't open are unlocked and listed again.
   **Every job, not only shell jobs** (added in review): no mount backs a glob, so a glob role's
   job without a box shell gets the same guard in the executor (laptop and worker): baseline
   before the container starts, box swept, restore after it exits, before any git command uses
   the tree. A restore that fails resets the worktree to HEAD; a cancelled job, or a cancel
   during the restore, leaves the worktree marked and owned until the restore ends, and the
   next use resets a worktree still marked. The git put-back (2.) stays as a second layer.
   **Accepted limits** (commit integrity is the bar: none of these reaches a commit):
   - ignored directories (vendor/, node_modules/) and nested repositories that exist when the
     job starts are opaque: the directory is guarded as an entry, what is in it isn't compared;
   - the reset after a failed restore (`git reset --hard`, `git clean -fd`) can leave ignored
     files behind;
   - cost: a test author's job without a box shell copies every tracked file into the guard's
     store (a reflink where the filesystem has them), as a box shell job already does.
4. **Worker** (`worker/daemon.rs`). The shell-spec check compares the typed paths. No protocol
   bump (decided in review): a directory path stays a plain JSON string, so other jobs are
   unchanged on the wire; a glob is `{"glob": g}`, which a worker built before this can't parse:
   it refuses the job (`bad agent_job args`) and never runs it, and the laptop words that as
   "update it with `dat worker setup <name>`".

## 6. Prompts

The `layout` object the test author and implementer get gains `"tests_glob": "**/*_test.go"`
when set, and their prompts say: tests are the files matching the glob, beside the code; the
other role's files are put back after your job.

## 7. Tests

- `profile`: glob detection, allowed and rejected combinations, `{tests}/qa` → `qa`.
- `runner`: no mount and no `create_dir_all` for glob paths; `check_workspace` cases.
- `flow`: `readonly_specs` for `Glob` and `AllBut`; put-back runs without `agent_shell` for a
  glob role and not for a dir role.
- `git::put_back` with `:(glob)` and `:(exclude,glob)` specs: edit, create, delete, rename in
  and across the boundary.
- `guard`: for both roles: edit, create, delete, rename of a test file and of a source file, a
  new `.gitignore` that hides a test file, a nested dir. The implementer's own `.gitignore`
  edits (S2S-102): a fixture it un-ignores, a new nested and self-ignoring one, a deleted one
  stay (also across a second restore); only un-ignoring line edits stay (a rule no test file
  matches yet, a removed negation, `\!`/`\#` escapes, a leading space, a tab-only line, a
  reorder go back; a negation, a comment, a spaces-only line, a removed rule stay); one that hides a tracked test file it edits, hides one
  through a negation, hides a new test file, hides an untracked test file it deleted, un-hides
  an ignored test file, or a symlink in a rule file's place goes back. The test author's edit
  to one goes back.
- `executor`: the same without a box shell (`GlobGuard`); a glob role's box shell put-backs
  (every call's and the close's) are counted and named in the outcome, a directory role's aren't.
- `flow`: the `put_back` note carries the names ("including: …" when the count has more, from
  the git put-back) and says dat stages and commits. Box-shell names are redacted with every
  call's secrets and the close's.
- `daemon`: a glob shell spec is accepted when it matches, refused otherwise; old-proto refusal.
- e2e: a sandbox repo with `layout: {src: '.', tests: '**/*_test.go'}` (dat-sandbox-e2e).

## 8. Rollout

Set `layout: {src: '.', tests: '**/*_test.go'}` on prebid-server (docs/stacks/prebid-server.yaml
and repos.yaml) once merged, and re-run one ticket.
