//! Applies cut off at every command they run, right ahead of it and right after it, and what the next
//! run makes of the rest.

use std::collections::{BTreeMap, BTreeSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};

use fspec_core::apply::{Origin, apply_held, lock_scope, recover};
use fspec_core::runner::{Cmd, Runner};

use super::*;

struct Cut<'a> {
    machine: &'a dyn Runner,
    left: AtomicUsize,
    /// The last command does its work, and nobody hears of it.
    after: bool,
}

impl Cut<'_> {
    fn command<T>(&self, cmd: &Cmd, run: impl FnOnce() -> T) -> T {
        // In one step: some commands run side by side.
        if self.left.try_update(SeqCst, SeqCst, |left| left.checked_sub(1)).is_err() {
            if self.after {
                run();
            }
            panic!("cut off at `{cmd}`");
        }
        run()
    }
}

impl Runner for Cut<'_> {
    fn run(&self, cmd: &Cmd) -> anyhow::Result<Output> {
        self.command(cmd, || self.machine.run(cmd))
    }

    fn check_confirmed(
        &self,
        cmd: &Cmd,
        watch: &mut dyn FnMut(Option<&str>),
        confirm: &mut fspec_core::runner::Confirm<'_>,
    ) -> anyhow::Result<()> {
        self.command(cmd, || self.machine.check_confirmed(cmd, watch, confirm))
    }
}

/// Runs `apply` on a new `scene` for every place to cut it off at, then `check`, until one gets to the
/// end. Returns how many places that were.
pub(super) fn everywhere<S>(
    scene: impl Fn() -> S,
    machine: impl Fn(&S) -> &dyn Runner,
    apply: impl Fn(&S, &dyn Runner),
    check: impl Fn(&S, &str),
) -> usize {
    let mut places = 0;
    for left in 0.. {
        for after in [false, true] {
            let s = scene();
            let runner = Cut { machine: machine(&s), left: left.into(), after };
            if catch_unwind(AssertUnwindSafe(|| apply(&s, &runner))).is_ok() {
                return places;
            }
            places += 1;
            assert!(places < 500, "the apply fails also when nothing cuts it off");
            check(&s, &format!("command {left}, {}", if after { "after it" } else { "ahead of it" }));
        }
    }
    unreachable!()
}

/// One package at the version of the snapshot that the metadata was last fetched from.
struct Suse {
    w: World,
    metadata: Mutex<String>,
    installed: Mutex<String>,
    /// What a `repo(...)` has by now.
    newer: bool,
    /// Something else that is installed.
    sl: AtomicBool,
    dups: AtomicUsize,
}

impl Runner for Suse {
    fn run(&self, cmd: &Cmd) -> anyhow::Result<Output> {
        let line = cmd.to_string();
        let mut stdout = String::new();
        if line.contains(" refresh") {
            *self.metadata.lock().unwrap() = snapshot_var(&self.w).trim().into();
        } else if line.contains("dist-upgrade") {
            let newer = if self.newer { "-newer" } else { "" };
            let next = format!("{}{newer}", self.metadata.lock().unwrap());
            let mut installed = self.installed.lock().unwrap();
            if !line.contains("--dry-run") {
                self.dups.fetch_add(1, SeqCst);
                *installed = next;
            } else if next != *installed {
                stdout = format!(
                    r#"<to-upgrade><solvable type="package" name="htop" edition="{next}" arch="x86_64" edition-old="{installed}" arch-old="x86_64"/></to-upgrade>"#
                );
            }
        } else if line.starts_with("rpm -qa") {
            let sl = if self.sl.load(SeqCst) { "sl 5-1.x86_64\n" } else { "" };
            stdout = format!("aaa_base 1-1.x86_64\n{sl}htop {}.x86_64\n", self.installed.lock().unwrap());
        }
        Ok(Output { stdout, ..Output::default() })
    }
}

fn suse(newer: bool) -> Suse {
    let w = tumbleweed();
    let suse = Suse {
        w,
        metadata: Mutex::default(),
        installed: Mutex::default(),
        newer: false,
        sl: true.into(),
        dups: 0.into(),
    };
    fs::create_dir_all(suse.w.paths.root.join("etc/zypp/vars.d")).unwrap();
    fs::write(suse.w.paths.root.join("etc/zypp/vars.d/fspec_snapshot"), "20261018\n").unwrap();
    apply_scope(&Cx { runner: &suse, ..suse.w.cx(Scope::System) }, &ALL, &[distro_res(TW, &[])]).unwrap();
    disable_rolling(&suse.w);
    *suse.metadata.lock().unwrap() = "20261018".into();
    *suse.installed.lock().unwrap() = "20261018".into();
    Suse { newer, ..suse }
}

pub(super) fn upgrade(w: &World, runner: &dyn Runner, want: &[Desired]) -> anyhow::Result<Plan> {
    upgrade_of(w, runner, want, true)
}

/// `app` is whether a pin moved, so that the upgrade is in a commit of its own.
fn upgrade_of(w: &World, runner: &dyn Runner, want: &[Desired], app: bool) -> anyhow::Result<Plan> {
    let cx = Cx { runner, upgrade: true, ..w.cx(Scope::System) };
    let held = lock_scope(&cx.state_dir(), true)?;
    let backends: Vec<&dyn Backend> = ALL.into_iter().chain([&aur::Broken as &dyn Backend]).collect();
    apply_held(&cx, &backends, want, Origin { rev: Some("c0ffee"), app }, &held)
}

fn broken() -> Desired {
    pkg("broken", json!({"kind": "npm", "name": "broken"}), "pinned")
}

/// The lock is at the next snapshot already.
fn ahead() -> Suse {
    let mut s = suse(false);
    s.w.lock.zypper.insert("h".into(), LockedZypper { snapshot: "20261020".into() });
    s
}

/// The snapshots of the repos, of the metadata and of what is installed.
fn at(s: &Suse) -> [String; 3] {
    [snapshot_var(&s.w).trim().to_string(), s.metadata.lock().unwrap().clone(), s.installed.lock().unwrap().clone()]
}

#[test]
fn a_snapshot_move_cut_off_goes_back_with_the_old_repos_and_their_metadata() {
    let places = everywhere(
        ahead,
        |s| s,
        |s, runner| drop(upgrade(&s.w, runner, &[distro_res(TW, &[])]).unwrap()),
        |s, place| {
            // Someone takes another package away before anything is recovered.
            s.sl.store(false, SeqCst);
            let (moved, dups) = (at(s)[2] != "20261018", s.dups.load(SeqCst));
            recover(&Cx { runner: s, ..s.w.cx(Scope::System) }, &ALL).unwrap();
            assert_eq!(at(s), ["20261018"; 3], "{place}");
            assert_eq!(s.dups.load(SeqCst) - dups, usize::from(moved), "{place}: only what moved goes back");
        },
    );
    assert!(places >= 6, "{places}");

    let s = ahead();
    upgrade(&s.w, &s, &[distro_res(TW, &[]), broken()]).unwrap_err();
    assert_eq!(at(&s), ["20261018"; 3], "a later failure takes it back the same way");
}

/// Stops once `at` ran.
struct StopsAfter<'a>(&'a dyn Runner, &'static str);

impl Runner for StopsAfter<'_> {
    fn run(&self, cmd: &Cmd) -> anyhow::Result<Output> {
        let out = self.0.run(cmd)?;
        let line = cmd.to_string();
        assert!(!line.contains(self.1) || line.contains("--dry-run"), "cut off after `{cmd}`");
        Ok(out)
    }
}

#[test]
fn a_snapshot_goes_back_only_once_its_repositories_are() {
    let s = ahead();
    let cut = StopsAfter(&s, "dist-upgrade");
    catch_unwind(AssertUnwindSafe(|| upgrade(&s.w, &cut, &[distro_res(TW, &[])]))).unwrap_err();
    assert_eq!(at(&s), ["20261020"; 3]);
    let dups = s.dups.load(SeqCst);

    // The file the snapshot is in cannot be written.
    let vars = s.w.paths.root.join("etc/zypp/vars.d");
    let aside = s.w.paths.root.join("etc/zypp/aside");
    fs::rename(&vars, &aside).unwrap();
    fs::write(&vars, "").unwrap();
    for _ in 0..2 {
        let err = format!("{:#}", recover(&Cx { runner: &s, ..s.w.cx(Scope::System) }, &ALL).unwrap_err());
        assert!(err.contains("fspec_snapshot") && err.contains("waits until the repositories are back"), "{err}");
        assert_eq!((s.dups.load(SeqCst), s.installed.lock().unwrap().as_str()), (dups, "20261020"));
    }
    fs::remove_file(&vars).unwrap();
    fs::rename(&aside, &vars).unwrap();
    recover(&Cx { runner: &s, ..s.w.cx(Scope::System) }, &ALL).unwrap();
    assert_eq!(at(&s), ["20261018"; 3]);
}

#[test]
fn a_change_of_one_app_does_not_move_tumbleweed_to_another_snapshot() {
    let s = ahead();
    let zypp = || {
        let mut all = BTreeMap::new();
        for dir in ["vars.d", "repos.d"] {
            for file in fs::read_dir(s.w.paths.root.join("etc/zypp").join(dir)).unwrap() {
                let file = file.unwrap().path();
                all.insert(file.clone(), fs::read_to_string(file).unwrap());
            }
        }
        all
    };
    let (files, dups) = (zypp(), s.dups.load(SeqCst));
    let before = [s.metadata.lock().unwrap().clone(), s.installed.lock().unwrap().clone()];
    let want = [distro_res(TW, &[]), pkg("cowsay", json!({"kind": "zypper"}), "pinned")];
    let cx = Cx { runner: &s, undo_installs: true, ..s.w.cx(Scope::System) };
    let err = format!("{:#}", apply_scope(&cx, &ALL, &want).unwrap_err());
    assert!(err.contains("snapshot 20261020") && err.contains("`fspec apply`"), "{err}");
    let after = [s.metadata.lock().unwrap().clone(), s.installed.lock().unwrap().clone()];
    assert_eq!((zypp(), s.dups.load(SeqCst), after), (files, dups, before));
}

#[test]
fn an_upgrade_without_a_new_snapshot_cut_off_says_whether_its_packages_are_in() {
    let places = everywhere(
        || suse(true),
        |s| s,
        |s, runner| drop(upgrade(&s.w, runner, &[distro_res(TW, &[])]).unwrap()),
        |s, place| {
            let dir = s.w.cx(Scope::System).state_dir();
            s.sl.store(false, SeqCst);
            for when in ["ahead of recovery", "after it"] {
                let there = Journal::upgraded(&dir, s).unwrap();
                let moved = s.installed.lock().unwrap().ends_with("-newer");
                assert_eq!(there.is_some(), moved, "{place}, {when}");
                recover(&Cx { runner: s, ..s.w.cx(Scope::System) }, &ALL).unwrap();
            }
        },
    );
    assert!(places >= 4, "{places}");
}

pub(super) fn arch() -> (World, Behind) {
    let mut w = World::on("arch", &["linux"]);
    let machine = Behind {
        root: w.paths.root.clone(),
        installed: ["linux", "btop", "sl"]
            .map(|n| (n.to_string(), "1-1".to_string()))
            .into_iter()
            .collect::<BTreeMap<_, _>>()
            .into(),
        repos: vec![("linux", "2-1"), ("btop", "2-1")],
        races: vec![],
        ran: Default::default(),
    };
    for version in ["1-1", "2-1"] {
        let url = format!("https://m/btop-{version}-any.pkg.tar.zst");
        w.fetch.bodies.insert(url.clone(), version.into());
        let artifact = Artifact { url: Some(url), hash: Some(sri(version.as_bytes())), ..Default::default() };
        w.lock.upsert(locked("btop", "pacman:", Some(version), &[("x86_64-linux", artifact)]));
        if version == "1-1" {
            apply_scope(&Cx { runner: &machine, ..w.cx(Scope::System) }, &ALL, &upgraded()).unwrap();
        }
    }
    (w, machine)
}

pub(super) fn upgraded() -> [Desired; 2] {
    [distro_res("arch", &["linux"]), pkg("btop", json!({"kind": "pacman"}), "pinned")]
}

/// The one version every package is at, but for `sl`, which no repo has.
fn version(machine: &Behind) -> String {
    let versions = machine.installed.lock().unwrap().clone().into_iter();
    let versions: BTreeSet<String> = versions.filter(|(n, _)| n != "sl").map(|(_, v)| v).collect();
    assert_eq!(versions.len(), 1, "part of the system is behind: {:?}", machine.installed);
    versions.into_iter().next().unwrap()
}

#[test]
fn an_upgrade_cut_off_or_failed_leaves_no_package_behind_the_others() {
    let kept = |w: &World, machine: &Behind| Journal::upgraded(&w.cx(Scope::System).state_dir(), machine).unwrap();
    let places = everywhere(
        arch,
        |(_, machine)| machine,
        |(w, _), runner| drop(upgrade(w, runner, &upgraded()).unwrap()),
        |(w, machine), place| {
            // Someone takes a package away that the upgrade is not about before anything is recovered.
            machine.installed.lock().unwrap().remove("sl");
            assert_eq!(kept(w, machine).is_some(), version(machine) == "2-1", "{place}, ahead of recovery");
            recover(&Cx { runner: machine, ..w.cx(Scope::System) }, &ALL).unwrap();
            let at = version(machine);
            assert_eq!(kept(w, machine).is_some(), at == "2-1", "{place}: {at}");
        },
    );
    assert!(places >= 6, "{places}");

    let (w, machine) = arch();
    let [linux, btop] = upgraded();
    let err = format!("{:#}", upgrade(&w, &machine, &[linux, btop, broken()]).unwrap_err());
    assert!(err.contains("the disk is full"), "{err}");
    assert_eq!((version(&machine).as_str(), kept(&w, &machine).as_deref()), ("2-1", Some("c0ffee")));
    // The next apply of that commit has nothing left to install.
    machine.ran.lock().unwrap().clear();
    apply_scope(&Cx { runner: &machine, ..w.cx(Scope::System) }, &ALL, &upgraded()).unwrap();
    assert_eq!((version(&machine).as_str(), kept(&w, &machine)), ("2-1", None));
}

#[test]
fn an_upgrade_cut_off_partway_waits_for_the_rest_of_it() {
    let (w, machine) = arch();
    waits_for_the_rest(&w, machine, &upgraded(), true, ("linux", "2-1"));
}

#[test]
fn an_upgrade_that_moves_no_pin_waits_for_the_rest_of_it_too() {
    // Neither of the two is locked by file, so the lock is what it was.
    let w = World::on("arch", &["linux", "btop"]);
    let machine = Behind { root: w.paths.root.clone(), ..arch().1 };
    let want = [distro_res("arch", &["linux", "btop"])];
    apply_scope(&Cx { runner: &machine, ..w.cx(Scope::System) }, &ALL, &want).unwrap();
    waits_for_the_rest(&w, machine, &want, false, ("linux", "2-1"));
}

#[test]
fn an_upgrade_from_newer_lists_than_it_was_planned_on_waits_for_the_rest_of_it_too() {
    for app in [true, false] {
        // btop is at 3-1 by the time `-Su` runs, and it is all that got in.
        let (w, mut machine) = arch();
        machine.races = vec![("btop", "3-1")];
        waits_for_the_rest(&w, machine, &upgraded(), app, ("btop", "3-1"));
    }
}

/// Cuts an upgrade to `want` off with one package `landed`, and finishes it by hand.
fn waits_for_the_rest(w: &World, mut machine: Behind, want: &[Desired], app: bool, landed: (&str, &str)) {
    struct Partway<'a>(&'a Behind, (&'a str, &'a str));
    impl Runner for Partway<'_> {
        fn run(&self, cmd: &Cmd) -> anyhow::Result<Output> {
            if cmd.args.first().is_some_and(|a| a == "-Su") {
                self.0.installed.lock().unwrap().insert(self.1.0.into(), self.1.1.into());
                panic!("cut off within `{cmd}`");
            }
            self.0.run(cmd)
        }
    }
    let run = || upgrade_of(w, &Partway(&machine, landed), want, app);
    let cut = catch_unwind(AssertUnwindSafe(run)).unwrap_err();
    assert!(cut.downcast_ref::<String>().is_some_and(|s| s.contains("-Su")), "it got to the upgrade");
    // What the lists have now is what the upgrade ran on.
    let newer = std::mem::take(&mut machine.races);
    machine.repos.retain(|(n, _)| newer.iter().all(|(m, _)| n != m));
    machine.repos.extend(newer);

    let cx = Cx { runner: &machine, ..w.cx(Scope::System) };
    let there = || Journal::upgraded(&cx.state_dir(), &machine);
    for _ in 0..2 {
        let next = apply_scope(&cx, &ALL, want).map(drop);
        for err in [there().unwrap_err(), next.unwrap_err()] {
            assert!(format!("{err:#}").contains("`pacman -Su` finishes it"), "{err:#}");
        }
    }
    machine.run(&Cmd::new("pacman").arg("-Su")).unwrap();
    recover(&cx, &ALL).unwrap();
    assert_eq!(there().unwrap().as_deref(), app.then_some("c0ffee"));
    assert!(!cx.state_dir().join("journal.json").exists());
}

fn nest() -> (World, Flatpaks) {
    let mut w = World::linux();
    w.lock.upsert(locked("bird", "flatpak:nest:org.Bird", None, &[("any", commit("aaa"))]));
    (w, Flatpaks { refs: vec!["org.Kept".into()].into(), ..Default::default() })
}

fn bird() -> [Desired; 1] {
    let source = json!({"kind": "flatpak", "id": "org.Bird", "remote": "nest", "repo": "https://nest/x.flatpakrepo"});
    [pkg("bird", source, "pinned")]
}

#[test]
fn a_flatpak_cut_off_goes_with_its_remote_and_not_with_what_came_in_since() {
    let recovers = |other: Option<&str>, left: &[&str], remotes: &[&str]| {
        let places = everywhere(
            nest,
            |(_, flatpaks)| flatpaks,
            |(w, _), runner| {
                let cx = Cx { runner, undo_installs: true, ..w.cx(Scope::System) };
                drop(apply_scope(&cx, &[&FlatpakBackend], &bird()).unwrap());
            },
            |(w, flatpaks), place| {
                let had = flatpaks.refs.lock().unwrap().iter().any(|r| r == "org.Bird");
                if let Some(other) = other.filter(|_| had) {
                    flatpaks.refs.lock().unwrap().push(other.into());
                }
                recover(&Cx { runner: flatpaks, ..w.cx(Scope::System) }, &[&FlatpakBackend]).unwrap();
                let refs = flatpaks.refs.lock().unwrap().clone();
                let there: Vec<String> =
                    flatpaks.remotes.lock().unwrap().iter().filter(|r| *r != "flathub").cloned().collect();
                match had {
                    true => assert_eq!((refs, there), (strings(left), strings(remotes)), "{place}"),
                    false => assert_eq!((refs, there), (strings(&["org.Kept"]), vec![]), "{place}"),
                }
            },
        );
        assert!(places >= 10, "{places}");
    };
    recovers(None, &["org.Kept"], &[]);
    // Installed by someone else in between: on its own, and on the runtime that came with the bird.
    recovers(Some("org.Other"), &["org.Kept", "org.Other"], &[]);
    recovers(Some("org.Bird.Song"), &["org.Kept", "org.Bird.Runtime", "org.Bird.Song"], &["nest"]);
}

fn strings(of: &[&str]) -> Vec<String> {
    of.iter().map(ToString::to_string).collect()
}

#[test]
fn a_remote_whose_removal_cannot_be_written_down_is_not_added() {
    let (w, flatpaks) = nest();
    struct NoSpace<'a>(&'a Flatpaks, std::path::PathBuf);
    impl Runner for NoSpace<'_> {
        fn run(&self, cmd: &Cmd) -> anyhow::Result<Output> {
            if cmd.args.first().is_some_and(|a| a == "remotes") {
                fs::create_dir_all(&self.1).unwrap();
            }
            self.0.run(cmd)
        }
    }
    let tmp = w.cx(Scope::System).state_dir().join("journal.json.tmp");
    let runner = NoSpace(&flatpaks, tmp.clone());
    let cx = Cx { runner: &runner, undo_installs: true, ..w.cx(Scope::System) };
    apply_scope(&cx, &[&FlatpakBackend], &bird()).unwrap_err();
    assert_eq!(flatpaks.remotes.lock().unwrap().clone(), Vec::<String>::new());
    fs::remove_dir(tmp).unwrap();
    recover(&Cx { runner: &flatpaks, ..w.cx(Scope::System) }, &[&FlatpakBackend]).unwrap();
    assert_eq!(flatpaks.refs.lock().unwrap().clone(), ["org.Kept"]);
}
