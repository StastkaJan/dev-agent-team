//! The Docker and systemd calls an install or update makes, behind traits so no default test runs
//! the real commands (`update::testing` has the fakes).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};

use crate::executor::BoxFut;

pub const DAEMON_UNIT: &str = "dat-worker.service";
pub const CONNECTOR_UNIT: &str = "dat-worker-connector.service";
pub const UPDATE_UNIT: &str = "dat-worker-update";

/// The Docker calls an install or update makes (`docker` from PATH, as `setup-image` uses).
pub trait Docker: Send + Sync {
    /// `docker build` of `tar` labelled `dat.setup=<digest>` (and the root labels), tagged `tag`
    /// (`<image>:staging-…`, or the live `<image>` for `setup-image`). Output lines to `emit`.
    fn build<'a>(&'a self, root: &'a Path, image: &'a str, tag: &'a str, digest: &'a str, tar: &'a [u8],
        emit: &'a (dyn Fn(&str) + Send + Sync)) -> BoxFut<'a, ()>;
    /// `docker tag src dst`.
    fn tag(&self, src: &str, dst: &str) -> Result<()>;
    /// `docker rmi <tag>` without `-f`: a tag only; a missing tag is not an error.
    fn untag(&self, tag: &str) -> Result<()>;
    /// The `dat.setup` label of `tag`: `Ok(None)` when no such tag, `Some("")` when unlabelled.
    fn label(&self, tag: &str) -> Result<Option<String>>;
    /// `label` within `limit`: a `docker` that doesn't answer by then is killed and the read fails (the hello's
    /// live check, which must not wait on a hung Docker).
    fn label_within(&self, tag: &str, _limit: Duration) -> Result<Option<String>> {
        self.label(tag)
    }
    /// The image id `tag` points at, if any (tests and rollback checks).
    #[allow(dead_code)] // used by R2c
    fn id(&self, tag: &str) -> Result<Option<String>>;
    /// The tags of `image` (repository) that start with `prefix` (`dat-`, `staging-`).
    fn tags(&self, image: &str, prefix: &str) -> Result<Vec<String>>;
}

pub struct RealDocker {
    pub docker: String,
}

pub(crate) fn untag_argv(tag: &str) -> Vec<String> {
    vec!["rmi".into(), tag.into()]
}

impl RealDocker {
    fn run(&self, args: &[&str]) -> Result<std::process::Output> {
        std::process::Command::new(&self.docker).args(args).env_remove("DOCKER_CONTEXT").env_remove("BUILDX_BUILDER").output()
            .with_context(|| format!("can't run {}", self.docker))
    }

    /// `run`, the child killed when it hasn't exited within `limit` (its output is small: no pipe fills meanwhile).
    fn run_within(&self, args: &[&str], limit: Duration) -> Result<std::process::Output> {
        use std::process::Stdio;
        let mut child = std::process::Command::new(&self.docker).args(args).env_remove("DOCKER_CONTEXT").env_remove("BUILDX_BUILDER")
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()
            .with_context(|| format!("can't run {}", self.docker))?;
        let until = Instant::now() + limit;
        loop {
            if child.try_wait()?.is_some() {
                return Ok(child.wait_with_output()?);
            }
            if Instant::now() >= until {
                let _ = child.kill();
                let _ = child.wait();
                bail!("{} {} didn't answer within {} ms", self.docker, args.join(" "), limit.as_millis());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// `docker image inspect --format <the dat.setup label>`'s output, as `Docker::label` answers it.
fn label_of(tag: &str, out: &std::process::Output) -> Result<Option<String>> {
    if no_such_image(out) {
        return Ok(None);
    }
    if !out.status.success() {
        bail!("docker image inspect {tag}: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let l = String::from_utf8_lossy(&out.stdout).trim().to_string();
    // Go prints a missing map key as `<no value>`.
    Ok(Some(if l == "<no value>" { String::new() } else { l }))
}

const LABEL_FORMAT: &str = "{{index .Config.Labels \"dat.setup\"}}";

fn no_such_image(out: &std::process::Output) -> bool {
    String::from_utf8_lossy(&out.stderr).to_lowercase().contains("no such image")
}

impl Docker for RealDocker {
    fn build<'a>(&'a self, root: &'a Path, image: &'a str, tag: &'a str, digest: &'a str, tar: &'a [u8],
        emit: &'a (dyn Fn(&str) + Send + Sync)) -> BoxFut<'a, ()> {
        Box::pin(async move {
            // The lock and 0700 directory `setup_image` uses: one build of an image at a time.
            let (dir, _lock) = crate::worker::images::lock_build_dir(root, image).await?;
            // `ctx-`: a killed run leaves it for the daemon's `sweep_contexts`.
            let file = tempfile::Builder::new().prefix("ctx-setup-").suffix(".tar").tempfile_in(&dir)?;
            std::fs::write(file.path(), tar)?;
            crate::worker::images::setup_build(&self.docker, root, image, tag, digest, file.path(), emit).await
        })
    }

    fn tag(&self, src: &str, dst: &str) -> Result<()> {
        let out = self.run(&["tag", src, dst])?;
        if !out.status.success() {
            bail!("docker tag {src} {dst}: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }

    fn untag(&self, tag: &str) -> Result<()> {
        let argv = untag_argv(tag);
        let out = self.run(&argv.iter().map(String::as_str).collect::<Vec<_>>())?;
        if !out.status.success() && !no_such_image(&out) {
            bail!("docker rmi {tag}: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }

    fn label(&self, tag: &str) -> Result<Option<String>> {
        label_of(tag, &self.run(&["image", "inspect", "--format", LABEL_FORMAT, tag])?)
    }

    fn label_within(&self, tag: &str, limit: Duration) -> Result<Option<String>> {
        label_of(tag, &self.run_within(&["image", "inspect", "--format", LABEL_FORMAT, tag], limit)?)
    }

    fn id(&self, tag: &str) -> Result<Option<String>> {
        let out = self.run(&["image", "inspect", "--format", "{{.Id}}", tag])?;
        if no_such_image(&out) {
            return Ok(None);
        }
        if !out.status.success() {
            bail!("docker image inspect {tag}: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(Some(String::from_utf8_lossy(&out.stdout).trim().to_string()))
    }

    fn tags(&self, image: &str, prefix: &str) -> Result<Vec<String>> {
        let out = self.run(&["images", "--filter", &format!("reference={image}"), "--format", "{{.Tag}}"])?;
        if !out.status.success() {
            bail!("docker images {image}: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout).lines().filter(|t| t.starts_with(prefix)).map(str::to_owned).collect())
    }
}

/// The user's systemd (always `--user`) and logind.
pub trait Systemd: Send + Sync {
    fn systemctl(&self, args: &[&str]) -> Result<()>;
    fn is_active(&self, unit: &str) -> bool;
    /// `systemd-run --user --unit <unit> --collect --quiet [--setenv=K=V…] <argv…>`.
    fn run_transient(&self, unit: &str, env: &[(String, String)], argv: &[String]) -> Result<()>;
    /// The last `n` lines of `journalctl --user -u <unit>`, "" when unreadable.
    fn journal_tail(&self, unit: &str, n: usize) -> String;
    /// `loginctl show-user $USER --property=Linger`: `None` when it can't tell.
    fn linger(&self) -> Option<bool>;
    /// Where user units live (`~/.config/systemd/user`).
    fn unit_dir(&self) -> PathBuf;
}

pub struct RealSystemd {
    pub home: PathBuf,
}

/// The whole `systemd-run` argv (program first) for a transient unit.
pub(crate) fn transient_argv(unit: &str, env: &[(String, String)], argv: &[String]) -> Vec<String> {
    let mut a: Vec<String> = ["systemd-run", "--user", "--unit", unit, "--collect", "--quiet"].map(String::from).to_vec();
    a.extend(env.iter().map(|(k, v)| format!("--setenv={k}={v}")));
    a.extend(argv.iter().cloned());
    a
}

impl Systemd for RealSystemd {
    fn systemctl(&self, args: &[&str]) -> Result<()> {
        let st = std::process::Command::new("systemctl").arg("--user").args(args).status().map_err(|e| anyhow!("can't run systemctl: {e}"))?;
        if !st.success() {
            bail!("systemctl --user {} failed ({st})", args.join(" "));
        }
        Ok(())
    }

    fn is_active(&self, unit: &str) -> bool {
        std::process::Command::new("systemctl").args(["--user", "is-active", "--quiet", unit]).status().is_ok_and(|s| s.success())
    }

    fn run_transient(&self, unit: &str, env: &[(String, String)], argv: &[String]) -> Result<()> {
        let a = transient_argv(unit, env, argv);
        let st = std::process::Command::new(&a[0]).args(&a[1..]).status().map_err(|e| anyhow!("can't run systemd-run: {e}"))?;
        if !st.success() {
            bail!("systemd-run for {unit} failed ({st})");
        }
        Ok(())
    }

    fn journal_tail(&self, unit: &str, n: usize) -> String {
        std::process::Command::new("journalctl").args(["--user", "-u", unit, "-n", &n.to_string(), "--no-pager", "-o", "cat"]).output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default()
    }

    fn linger(&self) -> Option<bool> {
        let user = std::env::var("USER").ok().filter(|u| !u.is_empty())?;
        let out = std::process::Command::new("loginctl").args(["show-user", &user, "--property=Linger", "--value"]).output().ok()?;
        match String::from_utf8_lossy(&out.stdout).trim() {
            "yes" => Some(true),
            "no" => Some(false),
            _ => None,
        }
    }

    fn unit_dir(&self) -> PathBuf {
        self.home.join(".config/systemd/user")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_label_read_that_does_not_answer_in_time_is_killed() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        // A `docker` that hangs, and one that answers: neither is Docker.
        let (hung, quick) = (d.path().join("hung"), d.path().join("quick"));
        std::fs::write(&hung, "#!/bin/sh\necho $$ > \"$0.pid\"\nexec sleep 30\n").unwrap();
        std::fs::write(&quick, "#!/bin/sh\necho sha256-of-the-context\n").unwrap();
        for f in [&hung, &quick] {
            std::fs::set_permissions(f, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let t = Instant::now();
        let e = RealDocker { docker: hung.display().to_string() }.label_within("dat/box", Duration::from_millis(300)).unwrap_err();
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
        assert!(format!("{e:#}").contains("didn't answer within 300 ms"), "{e:#}");
        let pid = std::fs::read_to_string(d.path().join("hung.pid")).unwrap();
        assert!(!Path::new(&format!("/proc/{}", pid.trim())).exists(), "killed and reaped");
        let l = RealDocker { docker: quick.display().to_string() }.label_within("dat/box", Duration::from_secs(5)).unwrap();
        assert_eq!(l.as_deref(), Some("sha256-of-the-context"));
    }

    #[test]
    fn the_transient_apply_unit_is_collected_and_carries_the_home() {
        let argv = transient_argv("dat-worker-update", &[("DAT_WORKER_HOME".into(), "/w/h".into())],
            &["/h/releases/0.1.0/dev-agent-team/target/release/dat".into(), "--root".into(), "/w".into(), "worker".into(), "update".into(), "apply".into(), "a1".into()]);
        assert_eq!(&argv[..6], ["systemd-run", "--user", "--unit", "dat-worker-update", "--collect", "--quiet"]);
        assert!(argv.contains(&"--setenv=DAT_WORKER_HOME=/w/h".to_string()));
        assert_eq!(argv.last().unwrap(), "a1");
    }

    #[test]
    fn docker_untag_never_forces() {
        assert_eq!(untag_argv("dat/box:staging-a1"), ["rmi", "dat/box:staging-a1"]);
    }

    #[test]
    fn units_live_under_the_homes_config() {
        assert_eq!(RealSystemd { home: "/h".into() }.unit_dir(), Path::new("/h/.config/systemd/user"));
    }
}
