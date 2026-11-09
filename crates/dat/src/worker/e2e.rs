//! Hooks for `scripts/worker-selfupdate-e2e.sh` (R2d decision 12), compiled in only by a build with
//! `DAT_E2E_HOOKS=1`: the daemon op `e2e_sleep`, the laptop's `dat worker e2e-op`, the connector fault
//! `DAT_E2E_FAULT=connector-exit@<release>` and `DAT_E2E_GIVE_UP_SECS`. `release-info` reports `e2e_hooks`, and
//! the release workflow refuses a build that has them: a release never carries them.

use std::path::Path;
use std::time::Duration;

use anyhow::{bail, Context as _, Result};
use serde::Deserialize;
use serde_json::json;

/// True only in a build made with `DAT_E2E_HOOKS=1`.
pub fn hooks() -> bool {
    option_env!("DAT_E2E_HOOKS") == Some("1")
}

/// The longest `e2e_sleep`.
const SLEEP_MAX: u64 = 3600;

/// `e2e_sleep`'s arguments.
#[derive(Debug, Deserialize)]
pub struct SleepArgs {
    pub secs: u64,
}

impl SleepArgs {
    pub fn duration(&self) -> Duration {
        Duration::from_secs(self.secs.min(SLEEP_MAX))
    }
}

/// Whether `fault` (`DAT_E2E_FAULT`) makes the connector of `release` (this build's) exit at once: only
/// `connector-exit@<release>` naming exactly that release, so a rolled-back release's connector isn't hit.
pub fn fault_applies(fault: &str, release: Option<&str>) -> bool {
    match (fault.trim().strip_prefix("connector-exit@"), release) {
        (Some(at), Some(r)) => !at.is_empty() && at == r,
        _ => false,
    }
}

/// At connector start, in a hooks build only: `DAT_E2E_FAULT` naming this release ends the connector.
pub fn connector_fault() -> Result<()> {
    if !hooks() {
        return Ok(());
    }
    let fault = std::env::var("DAT_E2E_FAULT").unwrap_or_default();
    if fault_applies(&fault, super::link::release().as_deref()) {
        bail!("DAT_E2E_FAULT={fault}: this connector exits at once (e2e hooks build)");
    }
    Ok(())
}

/// `UpdateTuning.give_up` from `DAT_E2E_GIVE_UP_SECS`, in a hooks build only.
pub fn give_up() -> Option<Duration> {
    if !hooks() {
        return None;
    }
    std::env::var("DAT_E2E_GIVE_UP_SECS").ok()?.trim().parse().ok().map(Duration::from_secs)
}

/// `dat worker e2e-op` in a build without the hooks.
pub fn refuse_without_hooks() -> Result<()> {
    if !hooks() {
        bail!("e2e-op: this dat was built without DAT_E2E_HOOKS=1");
    }
    Ok(())
}

/// `dat worker e2e-op <worker> <id> <secs>`: starts `e2e_sleep` under `id` on paired worker `name` (an `id` the
/// worker knows is followed, not started again), prints each event and the result. Refused without the hooks.
pub async fn e2e_op(root: &Path, name: &str, id: &str, secs: u64) -> Result<()> {
    refuse_without_hooks()?;
    anyhow::ensure!(super::ops::valid_id(id), "e2e-op: invalid op id {id:?}");
    let p = crate::profile::load(root, &crate::profile::active_name(root))?;
    let w = p.workers.get(name).with_context(|| format!("unknown worker {name}: `dat worker list`"))?;
    let mut c = super::client::ToolConn::connect(root, name, w, &super::client_id(root)).await?;
    println!("{}", json!({"connected": name, "release": c.release, "update": c.update}));
    let out = c.call_as(id, "e2e_sleep", json!({"secs": secs}), None, |ev| println!("{}", json!({"event": ev}))).await?;
    println!("{}", json!({"result": out}));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fault_names_one_release() {
        assert!(!fault_applies("connector-exit@0.0.1-e2e.4", Some("0.0.1-e2e.1")));
        assert!(fault_applies("connector-exit@0.0.1-e2e.4", Some("0.0.1-e2e.4")));
        assert!(!fault_applies("connector-exit@0.0.1-e2e.4", None));
        assert!(!fault_applies("connector-exit@", Some("")));
        assert!(!fault_applies("", Some("0.0.1-e2e.4")));
        assert!(!fault_applies("daemon-exit@0.0.1-e2e.4", Some("0.0.1-e2e.4")));
    }

    #[test]
    fn without_the_build_flag_nothing_is_hooked() {
        if hooks() {
            return; // a harness build: the hooks are meant to be there
        }
        assert!(give_up().is_none());
        assert!(connector_fault().is_ok());
    }

    #[tokio::test]
    async fn e2e_op_is_refused_without_the_build_flag() {
        if hooks() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let e = e2e_op(tmp.path(), "w", "e1", 1).await.unwrap_err().to_string();
        assert!(e.contains("built without DAT_E2E_HOOKS"), "{e}");
    }
}
