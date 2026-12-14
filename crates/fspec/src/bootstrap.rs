//! Run the engine the lock names before this machine's own plan or apply.

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};
use fspec_core::engine::{BIN, NAME};
use fspec_core::runner::{Cmd, Runner};
use fspec_core::{Host, Lock, Paths};
use fspec_remote::locked_engine;

/// The commit this fspec was built from, or `unknown` outside a git checkout.
pub const REV: &str = env!("FSPEC_ENGINE_REV");

/// Set for the engine this one hands over to, so an engine that cannot tell its own revision
/// runs the command instead of handing over again.
const HANDED_OVER: &str = "FSPEC_BOOTSTRAPPED";

pub fn needed(lock: &Lock, rev: &str, handed_over: bool) -> bool {
    !handed_over && lock.named(NAME).find_map(|p| p.rev.as_deref()).is_some_and(|wanted| wanted != rev)
}

/// Hand `args` to the locked engine when this one is another revision, and return its exit code.
/// A remote `--local` handoff already got this from the driver. The installed engine runs when it
/// is the locked one. Otherwise the locked one is pulled or built and installed there, as a remote
/// apply installs it, since the system scope's sudo end runs this engine again and a sudo rule
/// names only the installed path. On Linux that replaces the link to the engine package until the
/// apply installs the package and links it again.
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
    let handed_over = std::env::var_os(HANDED_OVER).is_some();
    let this = std::env::current_exe()?;
    if adopt(&lock, REV, handed_over, same_file(&this, Path::new(BIN))) {
        install(runner, &this)?;
        return hand_over(Path::new(BIN), args).map(Some);
    }
    if !needed(&lock, REV, handed_over) {
        return Ok(None);
    }
    let rev = lock.named(NAME).find_map(|p| p.rev.as_deref()).context("the locked engine has no revision")?;
    if installed(runner, rev)? {
        return hand_over(Path::new(BIN), args).map(Some);
    }
    eprintln!("fspec: this engine is at {}, running the locked one at {} first", short(REV), short(rev));
    let platform = &host.platform;
    let work = tempfile::tempdir()?;
    let out = work.path().join("out");
    match locked_engine(&lock, platform) {
        Some(reference) => fspec_store::pull_built(runner, reference, &work.path().join("oci"), &out, NAME)?,
        None => {
            let cache = fspec_build::cache_root()?;
            let pkg = fspec_core::engine::build_for(platform);
            let job = fspec_build::Job {
                pkg: &pkg,
                url: fspec_core::engine::REPO,
                rev,
                platform,
                spec_dir,
                out: &out,
                cache: &cache,
            };
            let archive = fspec_build::builders::build_anywhere(runner, &host.builders, &job)?;
            fspec_store::unpack_built(&archive, &out, NAME)?;
        }
    }
    install(runner, &out.join("bin").join(NAME))?;
    hand_over(Path::new(BIN), args).map(Some)
}

/// Whether this engine is the locked one, handed over to from another path than the installed
/// one: an engine from before the install below ran it from a temporary directory, where the
/// system scope's sudo end would run it under a path no sudo rule names.
pub fn adopt(lock: &Lock, rev: &str, handed_over: bool, from_installed: bool) -> bool {
    handed_over && !from_installed && lock.named(NAME).find_map(|p| p.rev.as_deref()) == Some(rev)
}

fn same_file(a: &Path, b: &Path) -> bool {
    matches!((std::fs::canonicalize(a), std::fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b)
}

fn install(runner: &dyn Runner, engine: &Path) -> Result<()> {
    let dir = Path::new(BIN).parent().expect("the engine path has a directory").display().to_string();
    runner.check(&Cmd::new("sudo").args(["mkdir", "-p", &dir]).interactive())?;
    // BSD install has no -D.
    runner.check(
        &Cmd::new("sudo").args(["install", "-m", "0755"]).arg(engine.display().to_string()).arg(BIN).interactive(),
    )?;
    Ok(())
}

/// Whether the installed engine is another binary than this one and reports `rev`.
fn installed(runner: &dyn Runner, rev: &str) -> Result<bool> {
    let this = std::env::current_exe().and_then(std::fs::canonicalize).ok();
    let Ok(bin) = std::fs::canonicalize(BIN) else { return Ok(false) };
    if this.as_deref() == Some(bin.as_path()) {
        return Ok(false);
    }
    let out = runner.run(&Cmd::new(BIN).args(["facts", "--engine-rev"]))?;
    Ok(out.status == 0 && out.stdout.trim() == rev)
}

fn hand_over(exe: &Path, args: &[String]) -> Result<i32> {
    crate::progress::yield_terminal();
    let status = Command::new(exe)
        .args(args)
        .env(HANDED_OVER, "1")
        .status()
        .with_context(|| format!("running {}", exe.display()))?;
    Ok(status.code().unwrap_or(1))
}

fn short(rev: &str) -> &str {
    &rev[..12.min(rev.len())]
}

#[cfg(test)]
mod tests {
    use super::*;
    use fspec_core::lock::LockedPkg;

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
    fn another_revision_hands_over_once() {
        assert!(needed(&lock("new"), "old", false));
        assert!(needed(&lock("new"), "unknown", false));
        assert!(!needed(&lock("same"), "same", false));
        assert!(!needed(&lock("new"), "old", true));
        assert!(!needed(&Lock::default(), "old", false));
    }

    #[test]
    fn a_locked_engine_handed_over_from_elsewhere_installs_itself_once() {
        assert!(adopt(&lock("new"), "new", true, false));
        assert!(!adopt(&lock("new"), "new", true, true));
        assert!(!adopt(&lock("new"), "new", false, false));
        assert!(!adopt(&lock("new"), "unknown", true, false));
        assert!(!adopt(&Lock::default(), "new", true, false));
    }
}
