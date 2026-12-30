//! Run the engine the lock names before this machine's own plan or apply.

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};
use fspec_core::engine::{BIN, NAME};
use fspec_core::fetch::LiveFetch;
use fspec_core::resource::Builder;
use fspec_core::runner::{Cmd, Runner};
use fspec_core::{Host, Lock, Paths, State};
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
    resolve(runner, paths, spec_dir, &host.platform, Some(&host.builders), args, local_handoff)
}

/// [`run`] for a spec this engine failed to evaluate, from the lock alone, for this machine's
/// platform: a spec using a builtin or field this engine lacks never reaches the handoff after
/// evaluation. Building the locked engine needs the host's builders from the spec, so without an
/// installed one or a CI build this hands over nothing. A spec that did not evaluate has not
/// shown it declares this machine, so it hands over only when `commit` in `checkout` holds a
/// spec commit this machine applied.
pub fn early(
    runner: &dyn Runner,
    paths: &Paths,
    checkout: &Path,
    commit: &str,
    spec_dir: &Path,
    args: &[String],
) -> Result<Option<i32>> {
    if !applied_here(runner, paths, checkout, commit) {
        return Ok(None);
    }
    let (platform, _) = fspec_core::Facts::probe_local();
    resolve(runner, paths, spec_dir, &platform, None, args, false)
}

/// Whether `commit`'s history holds the spec commit a scope's last apply recorded here. The state
/// files are this machine's, so a checkout cannot vouch for itself. A commit missing from a
/// partial clone fails the check instead of fetching through the checkout's configured remote.
fn applied_here(runner: &dyn Runner, paths: &Paths, checkout: &Path, commit: &str) -> bool {
    [paths.system_state_dir(), paths.user_state_dir()]
        .iter()
        .filter_map(|dir| State::commits_at(&dir.join("state.json")).ok()?.rev)
        .any(|rev| {
            let cmd = fspec_remote::cmd::git_contains(checkout, &rev, commit).env("GIT_NO_LAZY_FETCH", "1");
            runner.run(&cmd).is_ok_and(|o| o.status == 0)
        })
}

fn resolve(
    runner: &dyn Runner,
    paths: &Paths,
    spec_dir: &Path,
    platform: &str,
    builders: Option<&[Builder]>,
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
    let reference = locked_engine(&lock, platform);
    if reference.is_none() && builders.is_none() {
        return Ok(None);
    }
    eprintln!("fspec: this engine is at {}, running the locked one at {} first", short(REV), short(rev));
    let work = tempfile::tempdir()?;
    let out = work.path().join("out");
    match reference {
        Some(reference) => {
            let fetch = LiveFetch::new();
            fspec_store::pull_built(runner, &fetch, &lock, reference, &work.path().join("oci"), &out, NAME)?
        }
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
            let archive = fspec_build::builders::build_anywhere(runner, builders.unwrap_or_default(), &job)?;
            fspec_store::unpack_built(&archive, &out, NAME)?;
        }
    }
    install(runner, &out.join("bin").join(NAME))?;
    hand_over(Path::new(BIN), args).map(Some)
}

/// [`fspec_eval::evaluate`], with [`stale`] leading its error when this engine is not the locked one.
pub fn evaluate(spec_path: &Path) -> Result<fspec_eval::Spec> {
    fspec_eval::evaluate(spec_path).map_err(|e| match spec_path.parent().and_then(stale) {
        Some(note) => e.context(note),
        None => e,
    })
}

/// Why evaluating the spec may have failed: this engine is another revision than the lock's, and
/// a newer one may know builtins or fields this one does not. `None` when they match.
pub fn stale(spec_dir: &Path) -> Option<String> {
    let lock = Lock::load(&spec_dir.join("fspec.lock")).ok()?;
    let rev = lock.named(NAME).find_map(|p| p.rev.as_deref())?;
    stale_note(rev, REV)
}

fn stale_note(locked: &str, this: &str) -> Option<String> {
    (locked != this).then(|| {
        format!(
            "this fspec is at {}, but fspec.lock names the engine at {}, which may know builtins or \
             fields this one does not. Upgrade it: `fspec plan` or `fspec apply` on this machine \
             installs the locked engine first, and a host whose fspec is too old to do that gets it \
             from `fspec apply --host <this host>` run on a machine that already has it",
            short(this),
            short(locked)
        )
    })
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
    fn an_evaluation_error_on_another_revision_points_at_the_upgrade() {
        let note = stale_note("be2ba3fa1d8abd605d55", "340bc3c4dfacf9fcaf5f").unwrap();
        assert!(note.contains("340bc3c4dfac") && note.contains("be2ba3fa1d8a"), "{note}");
        assert!(note.contains("fspec apply --host"), "{note}");
        assert!(stale_note("same", "same").is_none());
    }

    #[test]
    fn only_a_checkout_holding_an_applied_commit_hands_over_before_evaluating() {
        use fspec_core::runner::{Output, RecordingRunner};
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::new(root.path().into(), root.path().join("home"));
        let checkout = Path::new("/spec");
        let runner = RecordingRunner::default();
        assert!(!applied_here(&runner, &paths, checkout, "HEAD"), "no state file, no applied commit");
        assert!(runner.lines().is_empty());

        let state = paths.system_state_dir();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(state.join("state.json"), r#"{"rev": "abc"}"#).unwrap();
        let runner = RecordingRunner::default();
        assert!(applied_here(&runner, &paths, checkout, "HEAD"));
        assert_eq!(runner.lines(), ["git -C /spec merge-base --is-ancestor abc HEAD"]);

        // HEAD holds the applied commit, the `--rev` commit whose lock would be used does not.
        let runner = RecordingRunner::default();
        runner.respond("git -C /spec merge-base --is-ancestor abc old", Output { status: 1, ..Output::default() });
        assert!(!applied_here(&runner, &paths, checkout, "old"));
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
