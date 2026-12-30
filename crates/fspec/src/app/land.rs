//! How a commit `fspec app` made reaches the host and the upstream branch. From the moment the
//! machine has a commit, that commit is kept: a push that is refused can replace it only by one the
//! machine has as well.

use std::io::IsTerminal;
use std::path::Path;

use anyhow::{Context, Result, bail};
use fspec_core::activity::{self, Ended, Ending, Phase};
use fspec_core::facts::local_hostname;
use fspec_core::marker::Marker;
use fspec_core::runner::{LiveRunner, Runner};
use fspec_core::{Host, Lock, Paths, Resource, apps};
use fspec_eval::Spec;
use fspec_remote::Reach;

use super::{
    Pushed, Repo, Tree, applying_ref, can_change_system, git, has_pkexec, no_way_back, pending_ref, same_login,
};
use crate::{How, Pinned, ScopeArg, apply_local, begin_change, remote_alias};

pub(super) struct Made {
    pub commit: String,
    pub message: String,
    pub scope: ScopeArg,
    pub key: String,
    /// Whether the change is in a commit of its own. Without one `commit` is what the spec had.
    pub new: bool,
}

pub(super) enum Applied {
    Here,
    OverSsh(String),
    /// Nowhere yet: it needs the system scope, which this account cannot change.
    Not,
}

/// Builds the commit on a base, in a directory it may use.
pub(super) type Build<'a> = &'a mut dyn FnMut(&Repo, &str, &Path) -> Result<Made>;

/// The host a change goes to.
trait Machine {
    /// `begin` is called right before the host changes, and not when it stays as it is.
    fn apply(&mut self, made: &Made, begin: &mut dyn FnMut() -> Result<()>) -> Result<Applied>;

    /// Where the host has the change `commit`, `Not` when it has not. An error when it does not say.
    fn has(&mut self, commit: &str) -> Result<Applied>;

    /// Notes `commit` on the host, `at` where it has it.
    fn mark(&mut self, commit: &str, at: &Applied) -> Result<()>;
}

struct Live<'a>(&'a Landing<'a>);

/// Finds out, for what else builds on the pending commit of `host`, what became of a change of
/// `fspec app` that was cut off.
pub(super) fn recover(paths: &Paths, spec_path: &Path, host: &str, repo: &Repo) -> Result<()> {
    let landing = Landing { paths, spec_path, host, op_id: "", detached: false, upgrade: false };
    landing.recover(repo, &mut Live(&landing))
}

/// Runs `then` in the host's apply queue once [`recover`] is done.
pub(super) fn recovered<T>(
    paths: &Paths,
    spec_path: &Path,
    host: &str,
    op_id: &str,
    then: &mut dyn FnMut() -> Result<T>,
) -> Result<T> {
    let landing = Landing { paths, spec_path, host, op_id, detached: false, upgrade: false };
    landing.queued(|repo| landing.recovered(repo, &mut Live(&landing), then))
}

/// A commit the host has, and why applying it failed when it has only what an upgrade leaves.
struct Landed {
    made: Made,
    applied: Applied,
    failed: Option<anyhow::Error>,
}

pub(super) struct Landing<'a> {
    pub paths: &'a Paths,
    pub spec_path: &'a Path,
    pub host: &'a str,
    pub op_id: &'a str,
    pub detached: bool,
    /// Apply with the distribution's full upgrade, on this machine.
    pub upgrade: bool,
}

impl Landing<'_> {
    pub fn run(&self, build: Build) -> Result<(Made, Ending)> {
        self.queued(|repo| self.land(repo, build, &mut Live(self)))
    }

    /// Under the host's apply queue lock, so changes and applies of it take turns.
    fn queued<T>(&self, mut act: impl FnMut(&Repo) -> Result<T>) -> Result<T> {
        let spec_dir = self.spec_path.parent().context("spec has no parent directory")?;
        let repo = Repo::find(spec_dir)?;
        let queue = self.paths.user_state_dir().join("queue");
        // Unique, so another apply's run never counts as covering this one.
        let request = fspec_core::queue::Request {
            spec_dir: spec_dir.to_path_buf(),
            rev: Some(format!("app:{}", self.op_id)),
            scope: None,
        };
        let mut done = None;
        fspec_core::queue::run(&queue, self.host, &request, true, |_| {
            done = Some(act(&repo)?);
            Ok(())
        })?;
        done.context("the queue did not run the change")
    }

    fn land(&self, repo: &Repo, build: Build, machine: &mut dyn Machine) -> Result<(Made, Ending)> {
        activity::phase(Phase::Resolving, None);
        self.recover(repo, machine)?;
        let base = repo.base(self.host)?;
        repo.sync(&base)?;
        let Landed { mut made, applied, mut failed } = self.first(repo, &base, build, machine)?;
        let there = !matches!(applied, Applied::Not);
        let ending = |state, commit: Option<&Made>, pushed| Ending {
            state,
            commit: commit.map(|m| m.commit.clone()),
            pushed,
            code: None,
            packages: None,
        };
        if !made.new {
            // A commit that still waits for its push is an earlier change's, and stays that.
            println!("{} {}", made.message, &made.commit[..12]);
            return Ok((made, ending(if there { Ended::Applied } else { Ended::Recorded }, None, true)));
        }
        let mut noted = if there { self.hold(repo, &made.commit, &applied, machine) } else { Ok(()) };
        let mut tries = 1;
        let kept = loop {
            activity::phase(Phase::Pushing, None);
            activity::step(|s| s.item = Some(format!("{}/{}", repo.remote, repo.branch)));
            match repo.push(&made.commit).unwrap_or_else(|e| Pushed::Offline(format!("{e:#}"))) {
                Pushed::Done => break None,
                Pushed::Offline(why) => break Some(why),
                Pushed::Rejected if tries == 4 => break Some(format!("{}/{} kept moving", repo.remote, repo.branch)),
                Pushed::Rejected => {}
            }
            tries += 1;
            match self.again(repo, &base, build, machine, &made, there, failed.is_none()) {
                Ok((next, why)) => {
                    made = next;
                    failed = failed.or(why);
                    if there {
                        noted = self.hold(repo, &made.commit, &applied, machine);
                    }
                }
                Err(e) if there => {
                    break Some(format!(
                        "{}/{} moved on, and the change could not be made again on its new tip: {e:#}",
                        repo.remote, repo.branch
                    ));
                }
                Err(e) => return Err(e),
            }
        };
        let state = match (there, &kept) {
            (false, _) => Ended::Recorded,
            (true, Some(_)) => Ended::PendingPush,
            (true, None) => Ended::Applied,
        };
        let commit = made.new.then_some(&made);
        let settled = noted.and_then(|()| self.settle(repo, &made, kept.as_deref()));
        if let Some(e) = failed.or(settled.err()) {
            activity::ended(ending(Ended::Failed, commit, kept.is_none()));
            return Err(e);
        }
        println!("{} {}", made.message, &made.commit[..12]);
        let ending = ending(state, commit, kept.is_none());
        Ok((made, ending))
    }

    fn recovered<T>(&self, repo: &Repo, machine: &mut dyn Machine, then: &mut dyn FnMut() -> Result<T>) -> Result<T> {
        self.recover(repo, machine)?;
        then()
    }

    /// Finds out what became of a change whose apply was cut off, and keeps its commit when the host
    /// has it.
    fn recover(&self, repo: &Repo, machine: &mut dyn Machine) -> Result<()> {
        let applying = applying_ref(self.host);
        let Some(commit) = repo.rev(&applying) else { return Ok(()) };
        let at = machine.has(&commit).with_context(|| {
            format!("{applying} is a change whose apply was cut off, and {} does not say whether it has it", self.host)
        })?;
        match at {
            Applied::Not => repo.drop_ref(&applying),
            at => self.hold(repo, &commit, &at, machine),
        }
    }

    /// Applies `made`, with its commit kept aside until it is known whether the host has it.
    fn apply(&self, repo: &Repo, made: Made, machine: &mut dyn Machine) -> Result<Landed, (Made, anyhow::Error)> {
        let applying = applying_ref(self.host);
        let mut begun = false;
        let result = machine.apply(&made, &mut || {
            if made.new {
                repo.set_ref(&applying, &made.commit)?;
                begun = true;
            }
            Ok(())
        });
        let e = match result {
            Ok(applied) => return Ok(Landed { made, applied, failed: None }),
            Err(e) if !begun => return Err((made, e)),
            Err(e) => e,
        };
        match machine.has(&made.commit) {
            Ok(Applied::Not) => {
                let e = match repo.drop_ref(&applying) {
                    Ok(()) => e,
                    Err(left) => e.context(format!("{left:#}")),
                };
                Err((made, e))
            }
            Ok(applied) if self.upgrade => Ok(Landed { made, applied, failed: Some(e) }),
            Ok(applied) => {
                eprintln!("fspec: {} has the change, though applying it ended with: {e:#}", self.host);
                Ok(Landed { made, applied, failed: None })
            }
            Err(ask) => {
                let unknown = format!(
                    "{} does not say whether it has the change ({ask:#}), so the next `fspec app` asks it again",
                    self.host
                );
                Err((made, e.context(unknown)))
            }
        }
    }

    /// Builds the change on `base` and applies it. An upgrade refuses, before it changes anything,
    /// when the repos moved since it was resolved, and is then resolved again.
    fn first(&self, repo: &Repo, base: &str, build: Build, machine: &mut dyn Machine) -> Result<Landed> {
        let mut on_base = || -> Result<Made> {
            let scratch = tempfile::tempdir()?;
            build(repo, base, scratch.path())
        };
        let mut made = on_base()?;
        let mut resolved = 1;
        loop {
            let (was, failed) = match self.apply(repo, made, machine) {
                Ok(landed) => return Ok(landed),
                Err((was, e)) if self.upgrade && resolved < 3 => (was, e),
                Err((_, e)) => return Err(e),
            };
            made = match on_base() {
                Ok(next) if repo.tree_of(&next.commit) != repo.tree_of(&was.commit) => next,
                _ => return Err(failed),
            };
            resolved += 1;
            eprintln!("fspec: {failed:#}\nfspec: the repos have moved since, so the upgrade is resolved again");
        }
    }

    /// The change on the upstream's new tip, once the machine is known to have that too when it is
    /// `there` at all. With it, why applying it failed, as in [`Landed`]. After such a failure the
    /// change is not to be `applied` once more.
    #[allow(clippy::too_many_arguments)]
    fn again(
        &self,
        repo: &Repo,
        base: &str,
        build: Build,
        machine: &mut dyn Machine,
        was: &Made,
        there: bool,
        applies: bool,
    ) -> Result<(Made, Option<anyhow::Error>)> {
        activity::phase(Phase::Resolving, None);
        repo.fetch()?;
        let tip = repo.tip()?;
        if !repo.contains(base, &tip) {
            bail!("it is built on an earlier change that was never pushed");
        }
        let scratch = tempfile::tempdir()?;
        let mut next = build(repo, &tip, scratch.path())?;
        if there {
            // Its own commit even when the upstream has the change by now: the one it stands for is on
            // no branch, and the host may be known by it.
            next.commit = repo.replacing(&next, &was.commit)?;
            next.new = true;
        }
        if !there || self.alike(repo, &was.commit, &next.commit)? {
            return Ok((next, None));
        }
        if !applies {
            bail!("it brings more than the upgrade that failed");
        }
        match self.apply(repo, next, machine) {
            Ok(landed) => Ok((landed.made, landed.failed)),
            Err((_, e)) => Err(e.context("applying it with what the new tip brings")),
        }
    }

    /// Whether applying `a` and applying `b` leaves the host the same. Any file that differs may be
    /// one the host installs, except for the lists and the lock, whose meaning is compared.
    fn alike(&self, repo: &Repo, a: &str, b: &str) -> Result<bool> {
        let changed = LiveRunner.check(&git(&repo.top).args(["diff", "--name-only", "-z", a, b]))?.stdout;
        let prefix = repo.path("");
        for file in changed.split('\0').filter_map(|f| f.strip_prefix(prefix.as_str())).filter(|f| !f.is_empty()) {
            let lists = |rev: &str| -> Result<bool> { Ok(repo.show(rev, file)?.is_some_and(|t| apps::is_list(&t))) };
            if file != "fspec.lock" && !(lists(a)? && lists(b)?) {
                return Ok(false);
            }
        }
        let read = |commit: &str| -> Result<(Host, Lock)> {
            let scratch = tempfile::tempdir()?;
            let tree = Tree::unpack(repo, self.spec_path, commit, scratch.path())?;
            let lock = Lock::load(&tree.dir.join("fspec.lock"))?;
            Ok((tree.spec.host(self.host)?.clone(), of_host(lock, &tree.spec.hosts, self.host)))
        };
        Ok(read(a)? == read(b)?)
    }

    /// Keeps the commit the machine now has, before anything else can fail, and notes it on the host
    /// that has the change, so an apply there from a checkout that lacks it is refused.
    fn hold(&self, repo: &Repo, commit: &str, applied: &Applied, machine: &mut dyn Machine) -> Result<()> {
        repo.set_ref(&pending_ref(self.host), commit)?;
        machine.mark(commit, applied)?;
        written();
        repo.drop_ref(&applying_ref(self.host))
    }

    /// Lets go of the commit once the upstream has it, and keeps it when `kept` says why not.
    fn settle(&self, repo: &Repo, made: &Made, kept: Option<&str>) -> Result<()> {
        let pending = pending_ref(self.host);
        match kept {
            None => {
                repo.drop_ref(&pending)?;
                repo.catch_up(&made.commit);
            }
            Some(why) => {
                repo.set_ref(&pending, &made.commit)?;
                eprintln!(
                    "fspec: pushing failed, so {pending} keeps the commit and the next `fspec app` pushes it: {why}"
                );
            }
        }
        Ok(())
    }
}

impl Repo {
    /// `next` again, naming `was` and what that one names as the commits it stands for.
    fn replacing(&self, next: &Made, was: &str) -> Result<String> {
        let read = |format: String, of: &str| -> Result<String> {
            let out = LiveRunner.check(&git(&self.top).args(["rev-list", "-1", "--no-commit-header", &format, of]))?;
            Ok(out.stdout.trim().to_string())
        };
        let key = fspec_remote::cmd::REPLACES;
        let before = read(format!("--format=%(trailers:key={key},valueonly)"), was)?;
        let (parent, message) = match next.new {
            true => (format!("{}^", next.commit), read("--format=%B".into(), &next.commit)?),
            false => (next.commit.clone(), read("--format=%s".into(), was)?),
        };
        let all = before.lines().filter(|l| !l.is_empty()).chain([was]);
        let trailers: Vec<String> = all.map(|c| format!("{key}: {c}")).collect();
        self.commit_tree(
            &format!("{}^{{tree}}", next.commit),
            &parent,
            &format!("{message}\n\n{}", trailers.join("\n")),
        )
    }

    fn set_ref(&self, name: &str, commit: &str) -> Result<()> {
        LiveRunner.check(&git(&self.top).args(["update-ref", name, commit]))?;
        written();
        Ok(())
    }

    fn drop_ref(&self, name: &str) -> Result<()> {
        LiveRunner.check(&git(&self.top).args(["update-ref", "-d", name]))?;
        written();
        Ok(())
    }
}

/// A write that has to be on disk before the next step is. Tests cut the power here.
fn written() {
    #[cfg(test)]
    tests::written();
}

impl Live<'_> {
    /// The spec as `commit` has it, and the ssh alias of the host it goes to, `None` for this machine.
    fn at(&self, commit: &str) -> Result<(Pinned, Spec, Option<String>)> {
        let pinned = Pinned::new(self.0.spec_path, Some(commit))?;
        let spec = crate::bootstrap::evaluate(&pinned.spec_path)?;
        let alias = remote_alias(spec.host(self.0.host)?, &local_hostname(), self.0.paths, false);
        Ok((pinned, spec, alias))
    }
}

impl Machine for Live<'_> {
    fn apply(&mut self, made: &Made, begin: &mut dyn FnMut() -> Result<()>) -> Result<Applied> {
        let Landing { paths, host, detached, upgrade, .. } = *self.0;
        activity::phase(Phase::Evaluating, None);
        let (pinned, spec, alias) = self.at(&made.commit)?;
        let h = spec.host(host)?;
        // pacman does not go back once a distribution is upgraded, so there is nothing to undo.
        let how = How { wait: true, skip_secrets: false, upgrade, undo_installs: !upgrade, app: made.new, had: None };
        if let Some(alias) = alias {
            if super::aur::built_args().next().is_some() {
                bail!("--approve-built is for what this machine built; run it on {host}");
            }
            same_login(&LiveRunner, &alias, &made.key)?;
            activity::phase(Phase::Remote, None);
            activity::step(|s| s.item = Some(format!("{host} over ssh")));
            let remote = fspec_remote::Remote { undo_installs: how.undo_installs, ..pinned.remote(false, true)? };
            no_way_back(detached);
            remote.apply_after(h, &alias, Some(crate::scope_name(made.scope)), begin)?;
            return Ok(Applied::OverSsh(alias));
        }
        if matches!(made.scope, ScopeArg::System)
            && !can_change_system(&LiveRunner, std::io::stdin().is_terminal(), has_pkexec())?
        {
            if upgrade {
                bail!("this account cannot change the system; an administrator's can upgrade it");
            }
            no_way_back(detached);
            return Ok(Applied::Not);
        }
        no_way_back(detached);
        let _held = begin_change(paths, &pinned, made.scope, made.new)?;
        written();
        begin()?;
        apply_local(paths, &pinned, &spec, h, Some(made.scope), how)?;
        Ok(Applied::Here)
    }

    fn has(&mut self, commit: &str) -> Result<Applied> {
        let (there, at) = match self.at(commit)?.2 {
            Some(alias) => match fspec_remote::probe(&LiveRunner, &alias)? {
                Reach::Reachable(found) => (found.apps, Applied::OverSsh(alias)),
                Reach::Unreachable(why) => bail!("unreachable over ssh ({alias}): {why}"),
            },
            None => (Marker::read(self.0.paths, &LiveRunner)?, Applied::Here),
        };
        Ok(if there.as_deref() == Some(commit) { at } else { Applied::Not })
    }

    fn mark(&mut self, commit: &str, at: &Applied) -> Result<()> {
        match at {
            Applied::Not => {}
            Applied::Here => Marker::set(self.0.paths, commit)?,
            Applied::OverSsh(alias) => {
                let out = LiveRunner.run(&fspec_remote::cmd::mark_apps(alias, commit))?;
                if out.status != 0 {
                    bail!(
                        "{} has the change of {}, but recording it there failed, so an apply from an older checkout \
                         would undo it: {}",
                        self.0.host,
                        &commit[..12],
                        out.stderr.trim()
                    );
                }
            }
        }
        Ok(())
    }
}

/// `lock` without what only other hosts read of it.
fn of_host(mut lock: Lock, hosts: &[Host], name: &str) -> Lock {
    let declares = |h: &Host, p: &fspec_core::lock::LockedPkg| {
        h.declared().any(|r| matches!(r, Resource::Pkg(d) if d.name == p.name && d.source.to_string() == p.source))
    };
    lock.pkg.retain(|p| {
        let mut by = hosts.iter().filter(|h| declares(h, p)).peekable();
        by.peek().is_none() || by.any(|h| h.name == name)
    });
    lock.system.retain(|h, _| h == name);
    lock.zypper.retain(|h, _| h == name);
    lock.aurora.retain(|h, _| h == name);
    lock
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use std::cell::Cell;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use fspec_core::State;

    use super::super::tests::{Sample, e};
    use super::super::{APPS, render};
    use super::*;
    use crate::{admit, check_apps, settle_apps};

    thread_local! {
        /// How many more writes reach the disk before the power goes.
        static LEFT: Cell<Option<usize>> = const { Cell::new(None) };
    }

    pub(super) fn written() {
        if let Some(left) = LEFT.get() {
            LEFT.set(left.checked_sub(1));
            assert!(left > 0, "the power went");
        }
    }

    type Applies<'a> = &'a mut dyn FnMut(&Made) -> Result<Applied>;

    /// The machine under `paths`, whose applies do what `applies` says.
    struct Fake<'a> {
        paths: &'a Paths,
        /// The checkout the change is made in.
        dir: &'a Path,
        /// What it says when it is asked for a commit.
        answers: bool,
        /// It has no administrator here.
        locked: bool,
        applies: Applies<'a>,
        /// What happens once a system change is checked, and its root end has not begun.
        meanwhile: &'a dyn Fn(),
        /// It is root's account at the other end of an ssh connection, which goes while the answer to
        /// a mark is still to come where this is `false`.
        over_ssh: Option<bool>,
    }

    impl Machine for Fake<'_> {
        fn apply(&mut self, made: &Made, begin: &mut dyn FnMut() -> Result<()>) -> Result<Applied> {
            if self.locked {
                return (self.applies)(made);
            }
            let spec = pinned(self.dir, Some(&made.commit));
            let _held = begin_change(self.paths, &spec, made.scope, made.new)?;
            written();
            begin()?;
            let (path, app) = match made.scope {
                ScopeArg::System => {
                    let had = admit(self.paths, &spec, None, true)?;
                    (self.meanwhile)();
                    admit(self.paths, &spec, Some(&had), false)?;
                    (self.paths.system_state_dir(), Some(made.commit.clone()))
                }
                ScopeArg::User => (self.paths.user_state_dir(), None),
            };
            let applied = (self.applies)(made)?;
            written();
            let path = path.join("state.json");
            State { rev: Some(made.commit.clone()), app, ..State::load(&path)? }.save(&path)?;
            written();
            Ok(applied)
        }

        fn has(&mut self, commit: &str) -> Result<Applied> {
            if !self.answers {
                bail!("no route to host");
            }
            let there = Marker::read(self.paths, &LiveRunner)?;
            Ok(match self.over_ssh {
                _ if there.as_deref() != Some(commit) => Applied::Not,
                Some(_) => Applied::OverSsh("root@desk".into()),
                None => Applied::Here,
            })
        }

        fn mark(&mut self, commit: &str, at: &Applied) -> Result<()> {
            match (at, self.over_ssh) {
                (Applied::Not, _) => {}
                (_, None) => Marker::set(self.paths, commit)?,
                (_, Some(answers)) => {
                    super::super::mark(self.paths, commit, true)?;
                    if !answers {
                        bail!("the connection closed");
                    }
                }
            }
            Ok(())
        }
    }

    fn pinned(dir: &Path, commit: Option<&str>) -> Pinned {
        Pinned {
            spec_path: dir.join("spec.star"),
            spec_dir: dir.into(),
            commit: commit.map(Into::into),
            checkout: Some(dir.into()),
        }
    }

    /// A spec with an upstream, and another clone of it that someone else pushes from.
    struct Desk {
        sample: Sample,
        _root: tempfile::TempDir,
        paths: Paths,
        other: PathBuf,
    }

    const SPEC: &str = r#"load("//modules/apps.star", "apps")
hosts = [host("desk", platform = "x86_64-linux", system = arch(), modules = [apps]),
         host("den", platform = "x86_64-linux", system = arch(), modules = [apps])]
"#;

    fn sh(dir: &Path, args: &[&str]) -> String {
        let who = ["-c", "user.name=t", "-c", "user.email=t@t"];
        LiveRunner.check(&git(dir).args(who).args(args.iter().copied())).unwrap().stdout.trim().to_string()
    }

    impl Desk {
        fn new() -> Desk {
            let sample = Sample::new(&[("spec.star", SPEC), ("fspec.lock", "")]);
            let root = tempfile::tempdir().unwrap();
            let (origin, other) = (root.path().join("origin"), root.path().join("other"));
            let at = |p: &Path| p.display().to_string();
            let spec = sample.dir().to_path_buf();
            sh(&spec, &["init", "-q", "-b", "main"]);
            sh(&spec, &["add", "-A"]);
            sh(&spec, &["commit", "-q", "-m", "init"]);
            sh(&spec, &["clone", "-q", "--bare", &at(&spec), &at(&origin)]);
            sh(&spec, &["remote", "add", "origin", &at(&origin)]);
            sh(&spec, &["fetch", "-q"]);
            sh(&spec, &["branch", "-q", "-u", "origin/main"]);
            sh(&spec, &["clone", "-q", &at(&origin), &at(&other)]);
            let paths = Paths::new(root.path().join("machine"), root.path().join("machine/home/ana"));
            std::fs::create_dir_all(&paths.home).unwrap();
            Desk { sample, _root: root, paths, other }
        }

        fn repo(&self) -> Repo {
            Repo::find(self.sample.dir()).unwrap()
        }

        /// Someone else's push of `file`.
        fn elsewhere(&self, file: &str, text: &str) -> String {
            sh(&self.other, &["pull", "-q", "--ff-only"]);
            std::fs::write(self.other.join(file), text).unwrap();
            sh(&self.other, &["add", "-A"]);
            sh(&self.other, &["commit", "-q", "-m", "elsewhere"]);
            sh(&self.other, &["push", "-q"]);
            sh(&self.other, &["rev-parse", "HEAD"])
        }

        fn machine<'a>(&'a self, applies: Applies<'a>) -> Fake<'a> {
            Fake {
                paths: &self.paths,
                dir: self.sample.dir(),
                answers: true,
                locked: false,
                applies,
                meanwhile: &|| (),
                over_ssh: None,
            }
        }

        fn land(&self, upgrade: bool, build: Build, applies: Applies) -> Result<(Made, Ending)> {
            self.land_on(upgrade, build, self.machine(applies))
        }

        fn land_on(&self, upgrade: bool, build: Build, mut machine: Fake) -> Result<(Made, Ending)> {
            let spec_path = machine.dir.join("spec.star");
            let landing = Landing {
                paths: &self.paths,
                spec_path: &spec_path,
                host: "desk",
                op_id: "1",
                detached: false,
                upgrade,
            };
            landing.land(&Repo::find(machine.dir)?, build, &mut machine)
        }

        fn applying(&self) -> Option<String> {
            self.repo().rev(&applying_ref("desk"))
        }

        /// The commit the last apply that ended well brought the machine to.
        fn at(&self) -> Option<String> {
            State::commits_at(&self.paths.user_state_dir().join("state.json")).unwrap().rev
        }

        /// What `fspec apply` from the checkout says before it does anything.
        fn plain_apply(&self) -> Result<()> {
            let _held = settle_apps(&self.paths, true)?;
            check_apps(&self.paths, &pinned(self.sample.dir(), None))
        }

        fn unreachable(&self) -> String {
            let origin = sh(self.sample.dir(), &["remote", "get-url", "origin"]);
            let gone = self.repo().top.join("gone").display().to_string();
            sh(self.sample.dir(), &["remote", "set-url", "--push", "origin", &gone]);
            origin
        }

        fn pending(&self) -> Option<String> {
            self.repo().rev(&pending_ref("desk"))
        }

        fn marker(&self) -> Option<String> {
            let text = std::fs::read_to_string(self.paths.user_state_dir().join("apps.json")).ok()?;
            serde_json::from_str::<serde_json::Value>(&text).unwrap()["commit"].as_str().map(str::to_string)
        }

        fn upstream(&self) -> String {
            sh(&self.other, &["ls-remote", "origin", "refs/heads/main"]).split_whitespace().next().unwrap().into()
        }
    }

    fn lock(btop: &str) -> String {
        format!("[[pkg]]\nname = \"btop\"\nsource = \"npm:btop\"\nversion = \"{btop}\"\n")
    }

    /// `ids` in the list of `desk`, with btop at `version` in the lock.
    fn install(repo: &Repo, base: &str, scratch: &Path, ids: &[&str], version: &str) -> Result<Made> {
        let message = format!("feat(apps): install {} on desk", e(ids[0]).name);
        let mut apps = fspec_core::apps::parse(&repo.show(base, APPS)?.unwrap())?;
        let list = apps.entry("desk".into()).or_default();
        if list.iter().any(|a| ids.contains(&a.id().as_str())) {
            bail!("already in desk's apps.star");
        }
        list.extend(ids.iter().map(|id| e(id)));
        let (list, locked) = (scratch.join("list"), scratch.join("lock"));
        std::fs::write(&list, render(&apps, APPS)?)?;
        std::fs::write(&locked, lock(version))?;
        let commit = repo.commit(base, &[(APPS, &list), ("fspec.lock", &locked)], &message, scratch)?;
        Ok(Made { commit, message: "x".into(), scope: ScopeArg::User, key: "desk".into(), new: true })
    }

    fn list(key: &str, id: &str) -> String {
        render(&[(key.to_string(), vec![e(id)])].into(), APPS).unwrap()
    }

    #[test]
    fn a_push_refused_for_another_hosts_change_applies_once_and_lands_on_the_new_tip() {
        let d = Desk::new();
        let mut applied = vec![];
        let (made, ending) = d
            .land(false, &mut |r, base, s| install(r, base, s, &["npm:btop"], "1.0"), &mut |m| {
                applied.push(m.commit.clone());
                d.elsewhere(APPS, &list("den", "npm:jq"));
                Ok(Applied::Here)
            })
            .unwrap();
        assert_eq!((ending.state, ending.pushed), (Ended::Applied, true));
        assert_eq!(applied.len(), 1, "the machine has what the new commit says already");
        assert_ne!(applied[0], made.commit);
        assert_eq!((d.upstream(), d.marker(), d.pending()), (made.commit.clone(), Some(made.commit), None));
    }

    #[test]
    fn a_commit_with_another_version_is_recorded_only_once_the_machine_has_that_version() {
        let d = Desk::new();
        let (mut applied, mut builds) = (vec![], 0);
        let (made, ending) = d
            .land(
                false,
                &mut |r, base, s| {
                    builds += 1;
                    install(r, base, s, &["npm:btop"], if builds == 1 { "1.0" } else { "2.0" })
                },
                &mut |m| {
                    if applied.is_empty() {
                        d.elsewhere(APPS, &list("den", "npm:jq"));
                    }
                    applied.push(m.commit.clone());
                    Ok(Applied::Here)
                },
            )
            .unwrap();
        assert_eq!(applied.len(), 2);
        assert_eq!((applied[1].as_str(), ending.commit.as_ref()), (made.commit.as_str(), Some(&made.commit)));
        assert_eq!((d.marker(), ending.state), (Some(made.commit), Ended::Applied));

        // A file the host may install is no list, so what it says is applied too.
        let d = Desk::new();
        let mut applied = 0;
        d.land(false, &mut |r, base, s| install(r, base, s, &["npm:btop"], "1.0"), &mut |_| {
            if applied == 0 {
                d.elsewhere("motd", "hello");
            }
            applied += 1;
            Ok(Applied::Here)
        })
        .unwrap();
        assert_eq!(applied, 2);
    }

    #[test]
    fn an_applied_commit_is_kept_when_it_cannot_be_made_again() {
        // The same app went in from elsewhere, the resolver does not answer, the new apply fails.
        let conflict = |d: &Desk| drop(d.elsewhere(APPS, &list("desk", "npm:btop")));
        let other = |d: &Desk| drop(d.elsewhere(APPS, &list("den", "npm:jq")));
        type Meanwhile<'a> = &'a dyn Fn(&Desk);
        let cases: [(&str, Meanwhile, bool, bool); 3] = [
            ("already in desk's apps.star", &conflict, true, true),
            ("the registry is down", &other, false, true),
            ("disk full", &other, true, false),
        ];
        for (why, meanwhile, resolves, applies) in cases {
            let d = Desk::new();
            let (mut first, mut builds, mut applies_done) = (None, 0, 0);
            let (made, ending) = d
                .land(
                    false,
                    &mut |r, base, s| {
                        builds += 1;
                        if builds > 1 && !resolves {
                            bail!("the registry is down");
                        }
                        install(r, base, s, &["npm:btop"], if builds > 1 && !applies { "2.0" } else { "1.0" })
                    },
                    &mut |m| {
                        applies_done += 1;
                        if applies_done > 1 {
                            bail!("disk full");
                        }
                        first = Some(m.commit.clone());
                        // Killed from here on, the commit is what the next change finds.
                        meanwhile(&d);
                        Ok(Applied::Here)
                    },
                )
                .unwrap();
            assert_eq!((ending.state, ending.pushed), (Ended::PendingPush, false), "{why}");
            assert_eq!(Some(&made.commit), first.as_ref(), "{why}");
            assert_eq!((d.pending(), d.marker(), ending.commit), (first.clone(), first.clone(), first), "{why}");
        }
    }

    #[test]
    fn a_change_the_machine_never_got_leaves_nothing_behind_when_it_fails() {
        let d = Desk::new();
        let mut builds = 0;
        let mut applies = |_: &Made| {
            d.elsewhere("motd", "hello");
            Ok(Applied::Not)
        };
        let got = d.land_on(
            false,
            &mut |r, base, s| {
                builds += 1;
                if builds > 1 {
                    bail!("the registry is down");
                }
                install(r, base, s, &["npm:btop"], "1.0")
            },
            Fake { locked: true, ..d.machine(&mut applies) },
        );
        assert!(got.err().unwrap().to_string().contains("the registry is down"));
        assert_eq!((d.pending(), d.marker()), (None, None));
    }

    #[test]
    fn an_upgrade_that_moves_no_pin_pushes_and_records_nothing() {
        let d = Desk::new();
        // An earlier change whose push never got through.
        let origin = d.unreachable();
        let (waiting, ending) = d
            .land(false, &mut |r, base, s| install(r, base, s, &["npm:btop"], "1.0"), &mut |_| Ok(Applied::Here))
            .unwrap();
        assert_eq!(ending.state, Ended::PendingPush);
        sh(d.sample.dir(), &["remote", "set-url", "--push", "origin", &origin]);
        let before = d.upstream();
        std::fs::remove_file(d.paths.user_state_dir().join("apps.json")).unwrap();

        let same = &mut |_: &Repo, base: &str, _: &Path| {
            let commit = base.to_string();
            Ok(Made { commit, message: "newest".into(), scope: ScopeArg::System, key: "desk".into(), new: false })
        };
        let (_, ending) = d.land(true, same, &mut |_| Ok(Applied::Here)).unwrap();
        assert_eq!((ending.state, ending.commit), (Ended::Applied, None));
        assert_eq!((d.upstream(), d.marker()), (before, None), "nothing was made, so nothing is pushed or recorded");
        assert_eq!(d.pending(), Some(waiting.commit), "the earlier change still waits for its own push");
    }

    #[test]
    fn an_upgrade_whose_repos_moved_is_resolved_again_and_one_that_fails_otherwise_is_not() {
        for (versions, applies) in [(["1.0", "2.0"], 2), (["1.0", "1.0"], 1)] {
            let d = Desk::new();
            let (mut builds, mut applied) = (0, 0);
            let got = d.land(
                true,
                &mut |r, base, s| {
                    builds += 1;
                    install(r, base, s, &["npm:btop"], versions[(builds - 1).min(1)])
                },
                &mut |_| {
                    applied += 1;
                    if applied == 1 { bail!("btop is at 2.0 in the repos") } else { Ok(Applied::Here) }
                },
            );
            assert_eq!((applied, got.is_ok()), (applies, applies == 2), "{versions:?}");
        }
    }

    #[test]
    fn a_change_cut_off_anywhere_is_kept_exactly_when_the_machine_has_it() {
        let mut stops = 0;
        for left in 0.. {
            let d = Desk::new();
            LEFT.set(Some(left));
            let cut = catch_unwind(AssertUnwindSafe(|| {
                d.land(false, &mut |r, base, s| install(r, base, s, &["npm:btop"], "1.0"), &mut |_| Ok(Applied::Here))
            }))
            .is_err();
            LEFT.set(None);
            if !cut {
                break;
            }
            stops += 1;
            let has = d.at();
            let lacks = has.as_ref().is_some_and(|c| !d.repo().contains(c, "HEAD"));
            assert_eq!(d.plain_apply().is_err(), lacks, "stopped after {left} writes: an apply without it undoes it");
            let (made, ending) = d
                .land(false, &mut |r, base, s| install(r, base, s, &["npm:jq"], "1.0"), &mut |_| Ok(Applied::Here))
                .unwrap_or_else(|e| panic!("stopped after {left} writes: {e:#}"));
            assert_eq!(ending.state, Ended::Applied);
            assert_eq!((d.upstream(), d.at()), (made.commit.clone(), Some(made.commit)));
            let list = d.repo().show("origin/main", APPS).unwrap().unwrap();
            assert_eq!(list.contains("btop"), has.is_some(), "stopped after {left} writes: {list}");
            assert_eq!((d.applying(), d.pending()), (None, None));
        }
        assert!(stops >= 8, "{stops}");
    }

    #[test]
    fn a_change_made_again_and_cut_off_leaves_the_one_the_machine_has() {
        for left in 0.. {
            let d = Desk::new();
            let mut builds = 0;
            let cut = catch_unwind(AssertUnwindSafe(|| {
                d.land(
                    false,
                    &mut |r, base, s| {
                        builds += 1;
                        if builds == 2 {
                            LEFT.set(Some(left));
                        }
                        install(r, base, s, &["npm:btop"], if builds == 1 { "1.0" } else { "2.0" })
                    },
                    &mut |_| {
                        if d.at().is_none() {
                            d.elsewhere(APPS, &list("den", "npm:jq"));
                        }
                        Ok(Applied::Here)
                    },
                )
            }))
            .is_err();
            LEFT.set(None);
            if !cut {
                assert!(left >= 8, "{left}");
                break;
            }
            let has = d.at().unwrap();
            let mut machine = |_: &Made| Ok(Applied::Here);
            let spec_path = d.sample.dir().join("spec.star");
            let landing = Landing {
                paths: &d.paths,
                spec_path: &spec_path,
                host: "desk",
                op_id: "1",
                detached: false,
                upgrade: false,
            };
            landing.recover(&d.repo(), &mut d.machine(&mut machine)).unwrap();
            let kept = d.pending().unwrap_or_else(|| d.upstream());
            assert_eq!((kept, d.applying()), (has, None), "stopped after {left} writes");
        }
    }

    #[test]
    fn a_change_made_again_alike_and_cut_off_is_known_by_either_commit() {
        for left in 0.. {
            let d = Desk::new();
            let (mut first, mut builds) = (None, 0);
            let cut = catch_unwind(AssertUnwindSafe(|| {
                d.land(
                    false,
                    &mut |r, base, s| {
                        builds += 1;
                        if builds == 2 {
                            LEFT.set(Some(left));
                        }
                        install(r, base, s, &["npm:btop"], "1.0")
                    },
                    &mut |m| {
                        first = Some(m.commit.clone());
                        d.elsewhere(APPS, &list("den", "npm:jq"));
                        Ok(Applied::Here)
                    },
                )
            }))
            .is_err();
            LEFT.set(None);
            let place = format!("stopped after {left} writes");
            assert_eq!((d.at(), builds), (first.clone(), 2), "{place}: it is not applied again");
            let known = d.marker().unwrap();
            assert_eq!(d.plain_apply().is_err(), d.upstream() != sh(d.sample.dir(), &["rev-parse", "HEAD"]), "{place}");
            // From either commit on, the next change is made, and keeps what the machine has.
            let (made, ending) = d
                .land(false, &mut |r, base, s| install(r, base, s, &["npm:x"], "1.0"), &mut |_| Ok(Applied::Here))
                .unwrap_or_else(|e| panic!("{place}: {e:#}"));
            assert!(ending.pushed, "{place}");
            let list = d.repo().show("origin/main", APPS).unwrap().unwrap();
            assert!(["btop", "jq", "x"].iter().all(|a| list.contains(&format!("\"ref\": \"{a}\""))), "{place}: {list}");
            assert_eq!((d.upstream(), d.marker()), (made.commit.clone(), Some(made.commit)), "{place}");
            d.plain_apply().unwrap();
            let shipped = fspec_remote::cmd::git_app_commits(&d.repo().top, "origin/main");
            let shipped = LiveRunner.check(&shipped).unwrap().stdout;
            for commit in [&known, first.as_ref().unwrap()] {
                assert!(fspec_remote::has_app(&LiveRunner, &d.repo().top, commit, "origin/main").unwrap(), "{place}");
                assert!(shipped.lines().any(|l| l == commit), "{place}: a host that gets the spec over ssh");
            }
            if !cut {
                assert!(left >= 3, "{left}");
                break;
            }
        }
    }

    #[test]
    fn a_change_the_upstream_got_from_elsewhere_still_names_the_one_the_machine_has() {
        let d = Desk::new();
        let (mut first, mut builds) = (None, 0);
        let (made, ending) = d
            .land(
                true,
                &mut |r, base, s| {
                    builds += 1;
                    match builds {
                        1 => install(r, base, s, &["npm:btop"], "1.0"),
                        _ => {
                            let commit = base.to_string();
                            let (message, key) = ("newest".into(), "desk".into());
                            Ok(Made { commit, message, scope: ScopeArg::User, key, new: false })
                        }
                    }
                },
                &mut |m| {
                    first.get_or_insert(m.commit.clone());
                    std::fs::write(d.other.join("fspec.lock"), lock("1.0")).unwrap();
                    d.elsewhere(APPS, &list("desk", "npm:btop"));
                    Ok(Applied::Here)
                },
            )
            .unwrap();
        assert_eq!((ending.state, ending.pushed), (Ended::Applied, true));
        assert_eq!((d.upstream(), d.marker()), (made.commit.clone(), Some(made.commit.clone())));
        assert!(fspec_remote::has_app(&LiveRunner, &d.repo().top, &first.unwrap(), &made.commit).unwrap());
    }

    fn for_the_machine(repo: &Repo, base: &str, scratch: &Path, id: &str) -> Result<Made> {
        Ok(Made { scope: ScopeArg::System, ..install(repo, base, scratch, &[id], "1.0")? })
    }

    #[test]
    fn another_administrators_unpushed_change_of_the_system_is_not_undone() {
        let d = Desk::new();
        let ben = Paths::new(d.paths.root.clone(), d.paths.root.join("home/ben"));
        std::fs::create_dir_all(&ben.home).unwrap();
        let state = || std::fs::read(d.paths.system_state_dir().join("state.json")).ok();
        let of_ben = |meanwhile: &dyn Fn()| {
            let mut applied = 0;
            let mut applies = |_: &Made| {
                applied += 1;
                Ok(Applied::Here)
            };
            let machine = Fake { paths: &ben, dir: &d.other, ..d.machine(&mut applies) };
            let got = d.land_on(
                false,
                &mut |r, base, s| for_the_machine(r, base, s, "npm:jq"),
                Fake { meanwhile, ..machine },
            );
            (got.map(|(made, _)| made.commit).map_err(|e| format!("{e:#}")), applied)
        };
        let origin = d.unreachable();
        let of_ana = || {
            let build = &mut |r: &Repo, base: &str, s: &Path| for_the_machine(r, base, s, "npm:btop");
            d.land(false, build, &mut |_| Ok(Applied::Here)).unwrap()
        };

        // Hers lands between his check and the root end of his apply.
        let (got, applied) = of_ben(&|| {
            assert_eq!(of_ana().1.state, Ended::PendingPush);
        });
        let err = got.unwrap_err();
        assert!(err.contains("reached this machine's system just now") && applied == 0, "{err}");

        // It is there by the time he starts.
        let noted = || std::fs::read(ben.user_state_dir().join("apps.json")).unwrap();
        let (before, noted_before, checked) = (state(), noted(), Cell::new(false));
        assert!(before.is_some());
        let (got, applied) = of_ben(&|| checked.set(true));
        let err = got.unwrap_err();
        assert!(err.contains("this machine's system was last changed by `fspec app`"), "{err}");
        assert_eq!((applied, checked.get(), noted()), (0, false, noted_before));
        // The same for `fspec apply`, from his checkout and from a copy without history.
        let bare = tempfile::tempdir().unwrap();
        for dir in [d.other.as_path(), bare.path()] {
            let spec = Pinned { checkout: None, ..pinned(dir, None) };
            check_apps(&ben, &spec).unwrap();
            admit(&ben, &spec, None, true).unwrap_err();
        }
        assert_eq!(state(), before);

        // Once she pushed, he pulls and goes on.
        sh(d.sample.dir(), &["remote", "set-url", "--push", "origin", &origin]);
        d.land(false, &mut |r, base, s| install(r, base, s, &["npm:x"], "1.0"), &mut |_| Ok(Applied::Here)).unwrap();
        let (got, applied) = of_ben(&|| ());
        assert_eq!((applied, d.upstream()), (1, got.unwrap()));
    }

    #[test]
    fn marking_a_change_again_over_ssh_leaves_what_another_administrator_did_since() {
        let d = Desk::new();
        let root = Paths::new(d.paths.root.clone(), d.paths.root.join("root"));
        std::fs::create_dir_all(&root.home).unwrap();
        let of_system = || fspec_core::marker::of_system(&d.paths, &LiveRunner).unwrap();
        let marker_of_root = || Marker::read(&root, &LiveRunner).unwrap();
        let here = || Ok(Applied::OverSsh("root@desk".into()));

        // R goes in and is pushed, and what root says to its mark is lost.
        let mut applies = |_: &Made| here();
        let machine = Fake { paths: &root, over_ssh: Some(false), ..d.machine(&mut applies) };
        let r = d.land_on(false, &mut |r, base, s| for_the_machine(r, base, s, "npm:fd"), machine);
        assert!(format!("{:#}", r.err().unwrap()).contains("the connection closed"));
        let r = d.upstream();
        assert_eq!((d.applying(), of_system(), marker_of_root()), (Some(r.clone()), Some(r.clone()), Some(r.clone())));

        // Ana pulls R and installs btop at the machine, and her push does not get through.
        let origin = sh(&d.other, &["remote", "get-url", "origin"]);
        sh(&d.other, &["pull", "-q", "--ff-only"]);
        sh(&d.other, &["remote", "set-url", "--push", "origin", &d.other.join("gone").display().to_string()]);
        let mut applies = |_: &Made| Ok(Applied::Here);
        let machine = Fake { dir: &d.other, ..d.machine(&mut applies) };
        let (a, ending) = d.land_on(false, &mut |r, base, s| for_the_machine(r, base, s, "npm:btop"), machine).unwrap();
        assert_eq!((ending.state, of_system()), (Ended::PendingPush, Some(a.commit.clone())));

        // The first checkout finds R still being applied and marks it again. Its next change lacks btop.
        for _ in 0..2 {
            let mut applied = 0;
            let mut applies = |_: &Made| {
                applied += 1;
                here()
            };
            let machine = Fake { paths: &root, over_ssh: Some(true), ..d.machine(&mut applies) };
            let err = d.land_on(false, &mut |r, base, s| for_the_machine(r, base, s, "npm:jq"), machine).err().unwrap();
            assert!(format!("{err:#}").contains("this machine's system was last changed by `fspec app`"), "{err:#}");
            assert_eq!((applied, d.applying(), marker_of_root()), (0, None, Some(r.clone())));
            assert_eq!(of_system(), Some(a.commit.clone()));
        }

        // She pushes, and the change goes in beside hers.
        sh(&d.other, &["remote", "set-url", "--push", "origin", &origin]);
        sh(&d.other, &["push", "-q", "origin", &format!("{}:refs/heads/main", a.commit)]);
        let mut applies = |_: &Made| here();
        let machine = Fake { paths: &root, over_ssh: Some(true), ..d.machine(&mut applies) };
        let (made, _) = d.land_on(false, &mut |r, base, s| for_the_machine(r, base, s, "npm:jq"), machine).unwrap();
        assert_eq!((d.upstream(), of_system()), (made.commit.clone(), Some(made.commit)));

        // Only forgetting is for the system as well.
        super::super::mark(&root, "none", true).unwrap();
        assert_eq!((of_system(), marker_of_root()), (None, None));
    }

    #[test]
    fn an_undo_takes_back_the_change_whose_apply_was_cut_off_and_not_the_one_before_it() {
        let d = Desk::new();
        d.land(false, &mut |r, base, s| install(r, base, s, &["npm:btop"], "1.0"), &mut |_| Ok(Applied::Here)).unwrap();
        // The power goes right after the state is saved.
        LEFT.set(Some(3));
        let jq = &mut |r: &Repo, base: &str, s: &Path| install(r, base, s, &["npm:jq"], "1.0");
        let cut = catch_unwind(AssertUnwindSafe(|| d.land(false, jq, &mut |_| Ok(Applied::Here))));
        LEFT.set(None);
        assert!(cut.is_err() && d.applying().is_some() && d.at() == d.applying());

        let spec_path = d.sample.dir().join("spec.star");
        let last = || {
            let place = super::super::Place { file: APPS.into(), whose: None };
            super::super::last_change(&spec_path, "desk", "ana", &place, None, None)
        };
        assert_eq!(last().unwrap().1.name, "btop", "ahead of the recovery");
        let paths = &d.paths;
        let landing =
            Landing { paths, spec_path: &spec_path, host: "desk", op_id: "1", detached: false, upgrade: false };
        let mut applies = |_: &Made| Ok(Applied::Here);
        let (edit, entry) = landing.recovered(&d.repo(), &mut d.machine(&mut applies), &mut || last()).unwrap();
        assert_eq!((edit.verb(), entry.name.as_str()), ("uninstall", "jq"));
    }

    #[test]
    fn a_change_from_a_checkout_without_the_last_one_is_refused_before_anything() {
        let d = Desk::new();
        let origin = d.unreachable();
        let btop = &mut |r: &Repo, base: &str, s: &Path| install(r, base, s, &["npm:btop"], "1.0");
        let (first, ending) = d.land(false, btop, &mut |_| Ok(Applied::Here)).unwrap();
        assert_eq!(ending.state, Ended::PendingPush);
        for upgrade in [false, true] {
            let mut applied = 0;
            let mut applies = |_: &Made| {
                applied += 1;
                Ok(Applied::Here)
            };
            let err = d
                .land_on(
                    upgrade,
                    &mut |r, base, s| install(r, base, s, &["npm:jq"], "1.0"),
                    Fake { dir: &d.other, ..d.machine(&mut applies) },
                )
                .err()
                .unwrap();
            assert!(format!("{err:#}").contains("which this spec does not have"), "{err:#}");
            assert_eq!((applied, d.at(), d.marker()), (0, Some(first.commit.clone()), Some(first.commit.clone())));
        }
        sh(d.sample.dir(), &["remote", "set-url", "--push", "origin", &origin]);
        d.land(false, &mut |r, base, s| install(r, base, s, &["npm:x"], "1.0"), &mut |_| Ok(Applied::Here)).unwrap();
        let mut applies = |_: &Made| Ok(Applied::Here);
        d.land_on(
            false,
            &mut |r, base, s| install(r, base, s, &["npm:jq"], "1.0"),
            Fake { dir: &d.other, ..d.machine(&mut applies) },
        )
        .unwrap();
    }

    #[test]
    fn an_upgrade_that_fails_with_its_packages_in_keeps_its_commit() {
        let d = Desk::new();
        let mut applied = 0;
        let got = d.land(true, &mut |r, base, s| install(r, base, s, &["npm:btop"], "2.0"), &mut |m| {
            applied += 1;
            std::fs::write(d.paths.user_state_dir().join("upgraded"), &m.commit)?;
            bail!("the unit does not start")
        });
        assert!(got.err().unwrap().to_string().contains("the unit does not start"));
        assert_eq!(applied, 1, "it is not resolved again on top of the packages that are in");
        let commit = d.marker().unwrap();
        assert_eq!((d.upstream(), d.pending(), d.applying()), (commit, None, None));
    }

    #[test]
    fn a_host_that_does_not_say_what_it_has_is_asked_again_before_the_next_change() {
        let d = Desk::new();
        let btop = &mut |r: &Repo, base: &str, s: &Path| install(r, base, s, &["npm:btop"], "1.0");
        // The connection goes once the host has the change.
        let mut lost = |m: &Made| {
            let path = d.paths.user_state_dir().join("state.json");
            State { rev: Some(m.commit.clone()), ..State::default() }.save(&path)?;
            bail!("the connection closed")
        };
        let err = d.land_on(false, btop, Fake { answers: false, ..d.machine(&mut lost) }).err().unwrap();
        assert!(format!("{err:#}").contains("does not say whether it has the change"), "{err:#}");
        let commit = d.applying().unwrap();
        let mut applies = |_: &Made| Ok(Applied::Here);
        let jq = &mut |r: &Repo, base: &str, s: &Path| install(r, base, s, &["npm:jq"], "1.0");
        let err = d.land_on(false, jq, Fake { answers: false, ..d.machine(&mut applies) }).err().unwrap();
        assert!(format!("{err:#}").contains("no route to host"), "{err:#}");
        assert_eq!(d.applying(), Some(commit.clone()));
        let (made, _) = d.land(false, jq, &mut applies).unwrap();
        assert!(d.repo().contains(&commit, &made.commit));
        assert_eq!((d.upstream(), d.applying()), (made.commit, None));

        // One that says so at once needs no asking later.
        let d = Desk::new();
        let mut lost = |m: &Made| {
            let path = d.paths.user_state_dir().join("state.json");
            State { rev: Some(m.commit.clone()), ..State::default() }.save(&path)?;
            bail!("the connection closed")
        };
        let (made, ending) = d.land(false, btop, &mut lost).unwrap();
        assert_eq!((ending.state, d.upstream()), (Ended::Applied, made.commit));
    }
}
