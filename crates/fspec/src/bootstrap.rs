//! Install the engine the lock names before this machine's own plan or apply runs.

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};
#[cfg(test)]
use fspec_core::lock::LockedPkg;
use fspec_core::runner::Runner;
use fspec_core::{Host, Lock, Paths, State};
use fspec_remote::locked_engine;

const EXECUTED: &str = "FSPEC_BOOTSTRAPPED";

pub fn needed(lock: &Lock, rev: &str, schema: u32, bootstrapped: bool) -> bool {
    !bootstrapped
        && lock
            .named(fspec_core::engine::NAME)
            .next()
            .and_then(|p| p.rev.as_deref())
            .is_some_and(|wanted| wanted != rev || schema < fspec_remote::ENGINE)
}

/// Re-exec the locked engine before evaluating or applying the spec on this host. A remote
/// `--local` handoff already got this preflight from the driver; a sudo handoff keeps it too.
pub fn run(
    runner: &dyn Runner,
    paths: &Paths,
    host: &Host,
    spec_dir: &Path,
    args: &[String],
    local_handoff: bool,
) -> Result<Option<i32>> {
    if local_handoff || paths.root != Path::new("/") {
        return Ok(None);
    }
    let lock = Lock::load(&spec_dir.join("fspec.lock"))?;
    let platform = host.platform.clone();
    let rev = std::fs::read_to_string(paths.system_state_dir().join("state.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<State>(&text).ok())
        .map(|state| fspec_store::lock_from_state(&state))
        .and_then(|installed| installed.named(fspec_core::engine::NAME).next().and_then(|p| p.rev.clone()))
        .unwrap_or_else(|| "unknown".into());
    if !needed(&lock, &rev, fspec_remote::ENGINE, std::env::var_os(EXECUTED).is_some()) {
        return Ok(None);
    }
    let locked =
        lock.named(fspec_core::engine::NAME).next().context("fspec.lock has no engine; run `fspec update fspec`")?;
    let rev = locked.rev.as_deref().context("the locked engine has no revision")?;
    eprintln!("fspec: this engine is outdated, running the locked one at {} first", &rev[..12.min(rev.len())]);
    let work = tempfile::tempdir()?;
    let out = work.path().join("out");
    let archive = match locked_engine(&lock, &platform) {
        Some(reference) => {
            let scratch = work.path().join("oci");
            fspec_store::pull_built(runner, reference, &scratch, &out, fspec_core::engine::NAME)?;
            out.join("bin").join(fspec_core::engine::NAME)
        }
        None => {
            let cache = fspec_build::cache_root()?;
            let pkg = fspec_core::engine::build_for(&platform);
            let job = fspec_build::Job {
                pkg: &pkg,
                url: fspec_core::engine::REPO,
                rev,
                platform: &platform,
                spec_dir,
                out: &out,
                cache: &cache,
            };
            let archive = fspec_build::builders::build_anywhere(runner, &host.builders, &job)?;
            fspec_store::unpack_built(&archive, &out, fspec_core::engine::NAME)?;
            out.join("bin").join(fspec_core::engine::NAME)
        }
    };
    let exe = work.path().join("engine");
    let body = std::fs::read(&archive).context("reading the locked engine")?;
    std::fs::write(&exe, &body).context("copying the locked engine")?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755))?;
    std::fs::write(format!("{}.rev", fspec_core::engine::BIN), format!("{rev}\n"))?;
    let status = Command::new(&exe).args(args).env(EXECUTED, "1").status().context("running the locked fspec")?;
    Ok(Some(status.code().unwrap_or(1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lock(rev: &str) -> Lock {
        Lock {
            pkg: vec![LockedPkg {
                name: "fspec".into(),
                source: fspec_core::engine::pkg().source.to_string(),
                version: None,
                rev: Some(rev.into()),
                patches: None,
                parts: Default::default(),
                artifacts: Default::default(),
            }],
            ..Default::default()
        }
    }

    #[test]
    fn a_stale_engine_or_schema_bootstraps_once() {
        assert!(needed(&lock("new"), "old", fspec_remote::ENGINE, false));
        assert!(needed(&lock("same"), "same", 0, false));
        assert!(!needed(&lock("same"), "same", fspec_remote::ENGINE, false));
        assert!(!needed(&lock("new"), "old", 0, true));
    }
}
