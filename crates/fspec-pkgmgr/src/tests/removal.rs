//! Removals on machines whose package manager does what the real one does with the packages that need
//! the one that goes.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

use fspec_core::apply::Op;
use fspec_core::runner::{Cmd, Runner};

use super::*;
use crate::family::Family;
use crate::removal::{Taken, check};

/// What there is, and what each needs.
const REPO: [(&str, &[&str]); 5] =
    [("fd", &[]), ("jq", &["libjq1"]), ("libjq1", &["libonig5"]), ("libonig5", &[]), ("yq", &["jq"])];

const MOSS: Fam =
    Fam { distro: "aerynos", kind: "moss", install: "", remove: "", version: "", batch: "", printed: "", ext: "stone" };

/// Runs each of these once per package manager.
macro_rules! on_each {
    ($($test:ident)*) => { $(mod $test {
        use super::{FAMS, Fam, MOSS};

        fn on(kind: &str) {
            let fam: &'static Fam = FAMS.iter().chain([&MOSS]).find(|f| f.kind == kind).unwrap();
            super::$test(fam);
        }

        #[test]
        fn dnf() { on("dnf") }
        #[test]
        fn pacman() { on("pacman") }
        #[test]
        fn apt() { on("apt") }
        #[test]
        fn xbps() { on("xbps") }
        #[test]
        fn moss() { on("moss") }
        #[test]
        fn zypper() { on("zypper") }
    })* };
}

on_each! {
    refuses_to_remove_what_a_declared_package_needs
    a_package_another_resource_declares_counts_whatever_declares_it
    a_package_nobody_declares_goes_along_and_is_named
    a_declared_package_that_came_with_another_stays_when_that_one_goes
    a_name_that_something_else_declares_stays_installed
    a_package_manager_that_cannot_say_what_goes_removes_nothing
    a_package_that_cannot_be_looked_up_is_neither_removed_nor_taken_for_gone
    what_changed_since_the_first_answer_is_asked_again
}

struct Machine {
    w: World,
    fam: Family,
    /// Whether each package is only there for another one.
    installed: Mutex<BTreeMap<&'static str, bool>>,
    /// What came from a `repo(...)`.
    from: Mutex<BTreeSet<&'static str>>,
    /// What that repo has only an older build of than the one it installed.
    older: Mutex<BTreeSet<&'static str>>,
    /// Every command that changed something.
    ran: Mutex<Vec<String>>,
}

/// Where a file of the spec can tell apt to take along what nothing needs any more.
const APT_CONF: &str = "etc/apt/apt.conf.d/99spec";

impl Machine {
    fn new(f: &Fam) -> Machine {
        let fam = Family::of_distro(f.distro).unwrap();
        let m = Machine {
            w: f.world(),
            fam,
            installed: Mutex::default(),
            from: Mutex::default(),
            older: Mutex::default(),
            ran: Mutex::default(),
        };
        // A first Tumbleweed apply moves the repos to the snapshot.
        if fam == Family::Zypper {
            m.apply(&[distro_res(TW, &[])]).unwrap();
            disable_rolling(&m.w);
            m.ran();
        }
        m
    }

    fn apply(&self, want: &[Desired]) -> anyhow::Result<Plan> {
        self.apply_by(self, want)
    }

    fn apply_by(&self, runner: &dyn Runner, want: &[Desired]) -> anyhow::Result<Plan> {
        apply_scope(&Cx { runner, ..self.w.cx(Scope::System) }, &ALL, want)
    }

    fn by_hand(&self, name: &'static str) {
        self.install(name, false);
    }

    fn install(&self, name: &'static str, dep: bool) {
        for need in needs(name) {
            if !self.has(need) {
                self.install(need, true);
            }
        }
        let mut all = self.installed.lock().unwrap();
        // As zypper does, a package that is there already keeps the reason it came for.
        all.entry(name).or_insert(dep);
    }

    fn has(&self, name: &str) -> bool {
        self.installed.lock().unwrap().contains_key(name)
    }

    fn names(&self) -> Vec<&'static str> {
        self.installed.lock().unwrap().keys().copied().collect()
    }

    fn ran(&self) -> Vec<String> {
        std::mem::take(&mut self.ran.lock().unwrap())
    }

    /// `names` with everything that needs one of them, and with `clean` what only those brought in.
    fn taken(&self, names: &[&'static str], clean: bool) -> Vec<&'static str> {
        let all = self.installed.lock().unwrap();
        let mut gone = names.to_vec();
        let next = |gone: &[&str]| {
            let stays = |n: &&&str| !gone.contains(*n);
            let needed = |n: &str| all.keys().filter(stays).any(|by| needs(by).contains(&n));
            let unneeded = |n: &&str| clean && all[*n] && !needed(n);
            all.keys().filter(stays).find(|n| needs(n).iter().any(|need| gone.contains(need)) || unneeded(n)).copied()
        };
        while let Some(n) = next(&gone) {
            gone.push(n);
        }
        gone.sort_unstable();
        gone
    }

    fn remove(&self, cmd: &Cmd, names: &[&'static str], dry: bool) -> Output {
        let clean = match self.fam {
            Family::Dnf => !cmd.args.iter().any(|a| a.ends_with("clean_requirements_on_remove=False")),
            Family::Zypper => cmd.args.iter().any(|a| a == "--clean-deps"),
            Family::Moss => true,
            Family::Apt => {
                self.w.paths.root.join(APT_CONF).exists()
                    && !cmd.args.iter().any(|a| a == "APT::Get::AutomaticRemove=false")
            }
            Family::Pacman | Family::Xbps => false,
        };
        let gone = self.taken(names, clean);
        let along: Vec<&str> = gone.iter().filter(|n| !names.contains(n)).copied().collect();
        let english = cmd.env.contains(&("LC_ALL".into(), "C".into()));
        if matches!(self.fam, Family::Pacman | Family::Xbps) && !along.is_empty() {
            let pairs = along.iter().flat_map(|by| needs(by).iter().map(move |what| (by, what)));
            let pairs = pairs.filter(|(_, what)| names.contains(what));
            return match self.fam {
                Family::Pacman if english => Output {
                    status: 1,
                    stdout: pairs
                        .map(|(by, what)| {
                            format!(":: removing {what} breaks dependency 'lib{what}.so' required by {by}\n")
                        })
                        .collect(),
                    stderr: "error: failed to prepare transaction (could not satisfy dependencies)\n".into(),
                },
                Family::Pacman => Output {
                    status: 1,
                    stderr: "fout: transactie kon niet worden voorbereid\n".into(),
                    ..Output::default()
                },
                _ => Output {
                    status: 19,
                    stderr: pairs
                        .map(|(by, what)| format!("{what}-3.3_1 in transaction breaks installed pkg `{by}-3.3_1'\n"))
                        .chain(["ERROR: Transaction aborted due to unresolved dependencies.\n".into()])
                        .collect(),
                    ..Output::default()
                },
            };
        }
        if !dry {
            self.installed.lock().unwrap().retain(|n, _| !gone.contains(n));
            return Output::default();
        }
        assert!(english, "`{cmd}` is read, so it has to be in English");
        let lines = |line: &dyn Fn(&str) -> String| gone.iter().map(|n| line(n)).collect::<String>();
        let stdout = match self.fam {
            Family::Dnf => {
                let row = |n: &str| format!(" {n} x86_64 0:3.3-1.fc45 fedora 766.7 KiB\n");
                let asked: String = names.iter().map(|n| row(n)).collect();
                let along: String = along.iter().map(|n| row(n)).collect();
                let head = "Package    Arch    Version         Repository      Size\nRemoving:\n";
                format!(
                    "{head}{asked}Removing dependent packages:\n{along}\nTransaction Summary:\n Removing: {} packages\n",
                    gone.len()
                )
            }
            Family::Pacman => lines(&|n| format!("{n}\n")),
            Family::Apt => format!(
                "0 upgraded, 0 newly installed, {} to remove and 0 not upgraded.\n{}",
                gone.len(),
                lines(&|n| format!("Remv {n} [3.3-1]\n"))
            ),
            Family::Xbps => lines(&|n| format!("{n}-3.3_1 remove x86_64 https://repo-default.voidlinux.org 512 200\n")),
            Family::Moss => {
                format!("The following package(s) will be removed:\n\n{}\n\n", lines(&|n| format!("{n}    3.3-1   ")))
            }
            Family::Zypper => format!(
                "Reading installed packages...\n\nThe following packages are going to be REMOVED:\n  {}\n\n{} to remove.\n",
                gone.join(" "),
                gone.len()
            ),
        };
        Output { status: i32::from(self.fam == Family::Dnf), stdout, ..Output::default() }
    }

    fn version(&self, names: &[&'static str], batch: bool, status: bool) -> Output {
        let there: Vec<&str> = names.iter().filter(|n| self.has(n)).copied().collect();
        let line = |n: &&str| match self.fam {
            Family::Pacman => format!("{n} 3.3-1\n"),
            Family::Xbps => format!("{n}-3.3_1\n"),
            _ if batch => format!("{n}\t3.3-1\n"),
            _ if status => "3.3-1\tinstalled\n".into(),
            _ => "3.3-1\n".to_string(),
        };
        let mut out = Output { stdout: there.iter().map(line).collect(), ..Output::default() };
        for n in names.iter().filter(|n| !self.has(n)) {
            out.status = if self.fam == Family::Xbps { 2 } else { 1 };
            match self.fam {
                Family::Dnf | Family::Zypper => out.stdout += &format!("no package provides {n}\n"),
                Family::Pacman => out.stderr += &format!("error: package '{n}' was not found\n"),
                Family::Apt => out.stderr += &format!("dpkg-query: no packages found matching {n}\n"),
                Family::Xbps | Family::Moss => {}
            }
        }
        out
    }
}

fn is_dry(cmd: &Cmd) -> bool {
    cmd.args.iter().any(|a| ["--assumeno", "-s", "-Rp", "-n", "--dry-run"].contains(&a.as_str()))
}

fn needs(name: &str) -> &'static [&'static str] {
    REPO.iter().find(|(n, _)| *n == name).unwrap().1
}

impl Runner for Machine {
    fn run(&self, cmd: &Cmd) -> anyhow::Result<Output> {
        let has = |a: &str| cmd.args.iter().any(|b| b == a);
        let names: Vec<&'static str> = REPO.iter().map(|(n, _)| *n).filter(|n| has(n)).collect();
        let dry = is_dry(cmd);
        let line = cmd.to_string();
        let installs = has("install") || has("-S") || cmd.program == "xbps-install";
        let removes = has("remove") || has("-R") || has("-Rp") || cmd.program == "xbps-remove";
        if (installs || removes) && !dry {
            self.ran.lock().unwrap().push(line.clone());
        }
        Ok(match cmd.program.as_str() {
            _ if installs => {
                for n in names.iter().filter(|_| !dry) {
                    // zypper leaves an installed package alone when the build of the repo is not newer.
                    if has("--from") && (!self.has(n) || has("--oldpackage")) {
                        self.from.lock().unwrap().insert(n);
                    }
                    if has("--oldpackage") && self.older.lock().unwrap().remove(n) {
                        self.ran.lock().unwrap().push(format!("{n} is older now"));
                    }
                    self.install(n, false);
                }
                Output::default()
            }
            "zypper" if has("search") => {
                let (from, older) = (self.from.lock().unwrap(), self.older.lock().unwrap());
                let row = |n: &&&str| {
                    let repo = match (from.contains(**n), older.contains(**n)) {
                        (_, true) => "(System Packages)",
                        (true, _) => "1password",
                        _ => "openSUSE-Tumbleweed-Oss",
                    };
                    format!("<solvable status=\"installed\" name=\"{n}\" repository=\"{repo}\"/>\n")
                };
                Output { stdout: names.iter().filter(|n| self.has(n)).map(|n| row(&n)).collect(), ..Output::default() }
            }
            "gpg" => Output { stdout: format!("fpr:::::::::{ONEPASSWORD_FPR}:\n"), ..Output::default() },
            "zypper" if has("addrepo") => {
                let repo = format!("[1password]\nenabled=1\nbaseurl={REPO_URL}\n");
                fs::write(self.w.paths.root.join("etc/zypp/repos.d/1password.repo"), repo)?;
                Output::default()
            }
            _ if removes => self.remove(cmd, &names, dry),
            "rpm" | "dpkg-query" | "xbps-query" => {
                let batch = line.contains("{NAME}\\t") || line.contains("${Package}\\t");
                self.version(&names, batch, line.contains("Status"))
            }
            "pacman" if has("-Q") => self.version(&names, true, false),
            "sh" if line.contains("moss list installed") => self.version(&names, false, false),
            _ => Output::default(),
        })
    }
}

/// The distro of `f` with `packages`, which a Tumbleweed host always declares here.
fn list(f: &Fam, packages: &[&str]) -> Desired {
    distro_res(f.distro, packages)
}

fn refused(m: &Machine, want: &[Desired], why: &str) {
    let err = refused_by(m, m, want, why);
    assert!(err.starts_with(why) && !err.contains("rolled back"), "{:?}: {err}", m.fam);
}

/// The error of an apply that leaves everything as it was.
fn refused_by(m: &Machine, runner: &dyn Runner, want: &[Desired], why: &str) -> String {
    let (had, state) = (m.names(), m.w.state(Scope::System));
    m.ran();
    let err = format!("{:#}", m.apply_by(runner, want).unwrap_err());
    assert!(err.contains(why) && err.contains("nothing was removed"), "{:?}: {err}", m.fam);
    assert_eq!((m.names(), m.ran()), (had, vec![]), "{:?}", m.fam);
    assert_eq!(m.w.state(Scope::System).entries.len(), state.entries.len(), "{:?}: it stays declared", m.fam);
    err
}

fn refuses_to_remove_what_a_declared_package_needs(f: &'static Fam) {
    let m = Machine::new(f);
    let (os, lib, jq) = (list(f, &[]), f.pkg("libjq1", &[]), f.pkg("jq", &[]));
    m.apply(&[os.clone(), lib.clone()]).unwrap();
    m.apply(&[os.clone(), lib, jq.clone()]).unwrap();
    refused(&m, &[os.clone(), jq], "jq needs libjq1; jq stays declared, so nothing was removed");

    // Both at once is what the spec says.
    m.apply(&[os]).unwrap();
    assert!(!m.has("jq") && !m.has("libjq1"), "{}: {:?}", f.kind, m.names());
}

fn a_package_another_resource_declares_counts_whatever_declares_it(f: &'static Fam) {
    // In the packages of the distro, and in a package of another name with several.
    let m = Machine::new(f);
    m.apply(&[list(f, &["jq"]), f.pkg("libjq1", &[])]).unwrap();
    refused(&m, &[list(f, &["jq"])], "jq needs libjq1; jq stays declared,");

    let m = Machine::new(f);
    let tools = f.pkg("tools", &["fd", "jq"]);
    m.apply(&[list(f, &[]), f.pkg("libjq1", &[]), tools.clone()]).unwrap();
    refused(&m, &[list(f, &[]), tools], "jq needs libjq1; jq stays declared (pkg:tools),");

    // A package that only gets fewer names.
    let m = Machine::new(f);
    m.apply(&[list(f, &[]), f.pkg("tools", &["jq", "libjq1", "fd"])]).unwrap();
    refused(&m, &[list(f, &[]), f.pkg("tools", &["jq", "fd"])], "jq needs libjq1; jq stays declared (pkg:tools),");
    m.apply(&[list(f, &[]), f.pkg("tools", &["jq", "libjq1"])]).unwrap();
    let ran = m.ran();
    assert!(!m.has("fd") && m.has("jq") && m.has("libjq1"), "{}: {:?}", f.kind, m.names());
    assert!(ran[0].contains("remove") || ran[0].contains("-R"), "{ran:?}");
    assert!(!ran[0].contains("jq"), "{}: what stays is not taken out for a moment: {ran:?}", f.kind);

    // The distro's own list. zypper keeps the name there, and says so.
    let m = Machine::new(f);
    m.apply(&[list(f, &["jq", "libjq1"])]).unwrap();
    if m.fam != Family::Zypper {
        refused(&m, &[list(f, &["jq"])], "jq needs libjq1; jq stays declared,");
        return;
    }
    m.apply(&[list(f, &["jq"])]).unwrap();
    assert!(m.has("jq") && m.has("libjq1"));
}

fn a_package_nobody_declares_goes_along_and_is_named(f: &'static Fam) {
    let m = Machine::new(f);
    let want = [list(f, &[]), f.pkg("fd", &[]), f.pkg("libjq1", &[])];
    m.apply(&want).unwrap();
    m.by_hand("yq");
    if matches!(m.fam, Family::Pacman | Family::Xbps) {
        let why = format!("jq needs libjq1; {} removes nothing that another package needs", m.fam.label());
        refused(&m, &want[..2], &why);
        return;
    }
    let key = want[2].resource.key();
    let current = m.w.state(Scope::System).entries.get(&key).cloned();
    let op = Op { key, desired: None, current, drift: vec![] };
    let staging = tempfile::tempdir().unwrap();
    let cx = Cx { runner: &m, ..m.w.cx(Scope::System) };
    let note = check(&cx, m.fam, &[op], &want[..2], staging.path()).unwrap().unwrap();
    let along = if m.fam == Family::Apt { "jq, yq" } else { "jq, libonig5, yq" };
    assert_eq!(note, format!("{} takes {along} along with libjq1", m.fam.label()));

    m.apply(&want[..2]).unwrap();
    assert!(!["jq", "libjq1", "yq"].iter().any(|n| m.has(n)) && m.has("fd"), "{}: {:?}", f.kind, m.names());
}

/// What comes in may answer for what goes, so pacman is not asked ahead of it.
#[test]
fn a_refusal_of_pacman_halfway_an_apply_says_what_needs_the_package() {
    let f = &FAMS[1];
    let m = Machine::new(f);
    m.apply(&[list(f, &["jq", "libjq1"])]).unwrap();
    let err = format!("{:#}", m.apply(&[list(f, &["fd", "jq"])]).unwrap_err());
    assert!(err.contains("rolled back") && err.contains("jq needs libjq1"), "{err}");
    assert!(m.has("jq") && m.has("libjq1"));
}

fn a_declared_package_that_came_with_another_stays_when_that_one_goes(f: &'static Fam) {
    if f.kind == "moss" {
        // It has no removal that leaves what nothing needs any more.
        return;
    }
    let m = Machine::new(f);
    m.apply(&[list(f, &[]), f.pkg("jq", &[])]).unwrap();
    m.apply(&[list(f, &[]), f.pkg("jq", &[]), f.pkg("libonig5", &[])]).unwrap();
    m.apply(&[list(f, &[]), f.pkg("libonig5", &[])]).unwrap();
    assert!(!m.has("jq") && m.has("libonig5"), "{}: {:?}", f.kind, m.names());
}

fn a_name_that_something_else_declares_stays_installed(f: &'static Fam) {
    let m = Machine::new(f);
    let (lib, jq) = (f.pkg("libjq1", &[]), f.pkg("jq", &[]));
    let both = [list(f, &["libjq1"]), lib.clone(), jq.clone()];
    m.apply(&both).unwrap();
    m.ran();
    m.apply(&[both[0].clone(), jq.clone()]).unwrap();
    assert_eq!((m.names(), m.ran()), (vec!["jq", "libjq1", "libonig5"], vec![]), "{}", f.kind);

    // It moves from one to the other in a single apply.
    let m = Machine::new(f);
    m.apply(&[list(f, &[]), lib, jq.clone()]).unwrap();
    m.ran();
    m.apply(&[list(f, &["libjq1"]), jq]).unwrap();
    assert_eq!(m.names(), ["jq", "libjq1", "libonig5"], "{}", f.kind);
    assert!(!m.ran().iter().any(|l| l.contains("remove") || l.contains("-R")), "{}", f.kind);
}

fn a_package_manager_that_cannot_say_what_goes_removes_nothing(f: &'static Fam) {
    struct Broken<'a>(&'a Machine, Output);
    impl Runner for Broken<'_> {
        fn run(&self, cmd: &Cmd) -> anyhow::Result<Output> {
            if is_dry(cmd) { Ok(self.1.clone()) } else { self.0.run(cmd) }
        }
    }
    let m = Machine::new(f);
    let (os, lib, jq) = (list(f, &[]), f.pkg("libjq1", &[]), f.pkg("jq", &[]));
    m.apply(&[os.clone(), lib.clone()]).unwrap();
    m.apply(&[os.clone(), lib, jq.clone()]).unwrap();
    let error = Output { status: 1, stderr: "the database is broken".into(), ..Output::default() };
    let usage = Output { stdout: "Usage: remove [OPTIONS]\n".into(), ..Output::default() };
    for (out, said) in [(error, "the database is broken"), (usage, "Usage:"), (Output::default(), "it says nothing")] {
        let err = refused_by(&m, &Broken(&m, out), &[os.clone(), jq.clone()], "does not say what would go along");
        assert!(err.contains(said), "{err}");
    }
}

/// What a package manager answers when it cannot read its database, as the real ones do.
fn unreadable(fam: Family) -> Output {
    let (status, stdout, stderr) = match fam {
        Family::Dnf | Family::Zypper => {
            (1, "no package provides x\n", "error: cannot open Packages database in /usr/lib/sysimage/rpm\n")
        }
        Family::Pacman => (255, "", "error: failed to initialize alpm library:\ndatabase is incorrect version\n"),
        Family::Apt => (2, "", "dpkg-query: error: parsing file '/var/lib/dpkg/status' near line 0:\n"),
        Family::Xbps => (134, "", "ERROR: cannot access to pkgdb: Invalid argument\n"),
        Family::Moss => (2, "", "moss: the database is locked\n"),
    };
    Output { status, stdout: stdout.into(), stderr: stderr.into() }
}

fn a_package_that_cannot_be_looked_up_is_neither_removed_nor_taken_for_gone(f: &'static Fam) {
    /// Answers the lookups of this range with this.
    struct Unreadable<'a>(&'a Machine, std::ops::Range<usize>, AtomicUsize, Output);
    impl Runner for Unreadable<'_> {
        fn run(&self, cmd: &Cmd) -> anyhow::Result<Output> {
            let program = ["rpm", "dpkg-query", "xbps-query", "pacman", "sh"].contains(&cmd.program.as_str());
            let lookup = program && !is_dry(cmd) && cmd.env.contains(&("LC_ALL".into(), "C".into()));
            match lookup && self.1.contains(&self.2.fetch_add(1, SeqCst)) {
                true => Ok(self.3.clone()),
                false => self.0.run(cmd),
            }
        }
    }
    let m = Machine::new(f);
    let (os, lib, jq, fd) = (list(f, &[]), f.pkg("libjq1", &[]), f.pkg("jq", &[]), f.pkg("fd", &[]));
    m.apply(&[os.clone(), lib.clone(), fd.clone()]).unwrap();
    m.apply(&[os.clone(), lib.clone(), fd.clone(), jq.clone()]).unwrap();
    let why = |name: &str| format!("does not say whether {name} is installed, so nothing was removed");
    for out in [unreadable(m.fam), Output::default()] {
        let when = |lookups| Unreadable(&m, lookups, AtomicUsize::new(0), out.clone());
        // Only ahead of the apply, and every time. Then only right before the removal.
        let without_lib = [os.clone(), jq.clone(), fd.clone()];
        for lookups in [0..1, 0..usize::MAX] {
            refused_by(&m, &when(lookups), &without_lib, &why("libjq1"));
        }
        refused_by(&m, &when(1..usize::MAX), &[os.clone(), lib.clone(), jq.clone()], &why("fd"));
    }
    m.apply(&[os, lib, jq]).unwrap();
    assert!(!m.has("fd"));
}

/// Runs something once, after the first answer about a removal, as another phase of the apply or someone
/// at the machine would.
struct Meanwhile<'a>(&'a Machine, Mutex<Option<fn(&Machine)>>);

impl Runner for Meanwhile<'_> {
    fn run(&self, cmd: &Cmd) -> anyhow::Result<Output> {
        let out = self.0.run(cmd)?;
        if is_dry(cmd)
            && let Some(change) = self.1.lock().unwrap().take()
        {
            change(self.0);
        }
        Ok(out)
    }
}

fn what_changed_since_the_first_answer_is_asked_again(f: &'static Fam) {
    let m = Machine::new(f);
    let (os, lib, jq) = (list(f, &[]), f.pkg("libjq1", &[]), f.pkg("jq", &[]));
    m.apply(&[os.clone(), lib.clone()]).unwrap();
    let there = m.names();
    let meanwhile = Meanwhile(&m, Mutex::new(Some(|m: &Machine| m.by_hand("jq"))));
    let err = format!("{:#}", m.apply_by(&meanwhile, &[os.clone(), jq.clone()]).unwrap_err());
    assert!(err.contains("jq needs libjq1; jq stays declared, so nothing was removed"), "{err}");
    assert!(err.contains("rolled back") && m.has("jq") && there.iter().all(|n| m.has(n)), "{err}: {:?}", m.names());
    assert!(m.w.state(Scope::System).entries.contains_key(&lib.resource.key()), "it stays declared");
}

/// The files of an apply are in place before the distro's packages change.
#[test]
fn a_file_that_has_apt_clean_up_does_not_cost_a_declared_package() {
    let f = &FAMS[2];
    let m = Machine::new(f);
    m.apply(&[list(f, &["jq"])]).unwrap();
    m.apply(&[list(f, &["jq"]), f.pkg("libjq1", &[])]).unwrap();
    m.ran();
    let conf = |m: &Machine| {
        let conf = m.w.paths.root.join(APT_CONF);
        fs::create_dir_all(conf.parent().unwrap()).unwrap();
        fs::write(conf, "APT::Get::AutomaticRemove \"true\";\n").unwrap();
    };
    let want = [list(f, &[]), f.pkg("libjq1", &[])];
    m.apply_by(&Meanwhile(&m, Mutex::new(Some(conf))), &want).unwrap();
    assert_eq!(m.names(), ["libjq1", "libonig5"]);
    assert_eq!(m.ran(), ["apt-get remove -y -o APT::Get::AutomaticRemove=false jq"]);
}

/// The key of the repo cannot be fetched, so the package from it waits, and the build that is there
/// with it.
#[test]
fn a_package_that_moves_to_a_repo_stays_until_the_repo_is_there() {
    let f = &FAMS[4];
    for had in [vec![list(f, &["jq"])], vec![list(f, &[]), f.pkg("tools", &["jq"])]] {
        let mut m = Machine::new(f);
        m.apply(&had).unwrap();
        m.ran();
        let want = [list(f, &[]), from_1password("jq"), repo_res(ONEPASSWORD_FPR)];
        m.apply(&want).unwrap();
        assert_eq!((m.names(), m.ran()), (vec!["jq", "libjq1", "libonig5"], vec![]));

        m.w.fetch.bodies.insert(KEY_URL.into(), b"armored key".to_vec());
        m.apply(&want).unwrap();
        assert!(m.from.lock().unwrap().contains("jq"), "{:?}", m.ran());
        assert!(!m.ran().iter().any(|l| l.contains(" remove ")));
    }
}

/// The repo went back to an older build of jq, which is no reason to touch the one that is there.
#[test]
fn a_package_from_a_repo_is_not_downgraded_when_one_beside_it_is_repaired() {
    let f = &FAMS[4];
    let mut m = Machine::new(f);
    m.w.fetch.bodies.insert(KEY_URL.into(), b"armored key".to_vec());
    let tools = |names: &[&str]| pkg("tools", json!({"kind": "zypper", "names": names, "repo": "1password"}), "pinned");
    let want = |names: &[&str]| [list(f, &[]), tools(names), repo_res(ONEPASSWORD_FPR)];
    m.apply(&want(&["jq", "fd"])).unwrap();
    m.older.lock().unwrap().insert("jq");
    assert!(m.apply(&want(&["jq", "fd"])).unwrap().changes.is_empty());
    m.ran();

    m.installed.lock().unwrap().remove("fd");
    m.apply(&want(&["jq", "fd"])).unwrap();
    assert!(m.has("fd") && m.older.lock().unwrap().contains("jq"), "{:?}", m.ran());

    // Nor when a name is added, or another repo's build of one replaced since.
    m.ran();
    m.by_hand("yq");
    m.apply(&want(&["jq", "fd", "yq"])).unwrap();
    m.from.lock().unwrap().remove("fd");
    m.apply(&want(&["jq", "fd", "yq"])).unwrap();
    assert_eq!(m.from.lock().unwrap().iter().copied().collect::<Vec<_>>(), ["fd", "jq", "yq"]);
    assert!(m.older.lock().unwrap().contains("jq"), "{:?}", m.ran());
}

/// A file or a `pkgconfig(...)` on the list is protected by the package that has it.
#[test]
fn a_capability_whose_package_cannot_be_named_lets_nothing_be_removed() {
    struct Unnamed<'a>(&'a Machine);
    impl Runner for Unnamed<'_> {
        fn run(&self, cmd: &Cmd) -> anyhow::Result<Output> {
            match cmd.args.iter().any(|a| a == "pkgconfig(libjq)") {
                true if cmd.args.iter().any(|a| a.starts_with("%{NAME}")) => Ok(unreadable(self.0.fam)),
                true => Ok(Output { stdout: "3.3-1\n".into(), ..Output::default() }),
                false => self.0.run(cmd),
            }
        }
    }
    let f = &FAMS[0];
    let m = Machine::new(f);
    let want = [list(f, &["pkgconfig(libjq)"]), f.pkg("fd", &[])];
    m.apply_by(&Unnamed(&m), &want).unwrap();
    refused_by(&m, &Unnamed(&m), &want[..1], "dnf does not say which package pkgconfig(libjq) is from");
}

/// What the real ones answer, on the same systems. A name is taken for absent only when they say so.
#[test]
fn what_each_says_about_a_package_that_is_not_there_is_told_from_an_error() {
    let says = |fam: Family, name: &str, status: i32, stdout: &str, stderr: &str| {
        fam.looked_up(name, &Output { status, stdout: stdout.into(), stderr: stderr.into() })
    };
    for fam in [Family::Dnf, Family::Zypper] {
        assert_eq!(says(fam, "jq", 0, "1.8.2-3.1\n", ""), Some(true));
        assert_eq!(says(fam, "jq", 1, "no package provides jq\n", ""), Some(false));
        let file = "/usr/bin/jq";
        assert_eq!(says(fam, file, 1, "", "error: file /usr/bin/jq: No such file or directory\n"), Some(false));
        let broken = "error: cannot open Packages index using sqlite - No such file or directory (2)\n";
        assert_eq!(says(fam, "jq", 1, "no package provides jq\n", broken), None);
        assert_eq!(says(fam, file, 1, "", broken), None);
    }
    let warning = "warning: database file for 'core' does not exist (use '-Sy' to download)\n";
    assert_eq!(says(Family::Pacman, "sh", 0, "sh 5.3.20-1\n", warning), Some(true));
    assert_eq!(says(Family::Pacman, "sh", 0, "bash 5.3.20-1\n", warning), Some(false));
    let absent = format!("{warning}error: package 'jq' was not found\n");
    assert_eq!(says(Family::Pacman, "jq", 1, "", &absent), Some(false));
    assert_eq!(says(Family::Pacman, "jq", 1, "", "error: could not open database\n"), None);

    assert_eq!(says(Family::Apt, "jq", 0, "1.7.1-6\tinstalled\n", ""), Some(true));
    assert_eq!(says(Family::Apt, "cron", 0, "3.0pl1-197\tconfig-files\n", ""), Some(false));
    assert_eq!(says(Family::Apt, "jq", 1, "", "dpkg-query: no packages found matching jq\n"), Some(false));
    assert_eq!(says(Family::Xbps, "jq", 0, "jq-1.8.2_1\n", ""), Some(true));
    assert_eq!(says(Family::Xbps, "jq", 2, "", ""), Some(false));
    for fam in [Family::Dnf, Family::Pacman, Family::Apt, Family::Xbps, Family::Moss, Family::Zypper] {
        let out = unreadable(fam);
        assert_eq!(fam.looked_up("jq", &out), None, "{fam:?}");
        assert_eq!(says(fam, "jq", 0, "", ""), None, "{fam:?}");
        assert_eq!(says(fam, "jq", -1, "", ""), None, "{fam:?}");
    }
}

/// A table cut short, and an exit that is no answer to having been told no.
#[test]
fn a_partial_answer_of_dnf_is_none() {
    let row = |n: &str| format!(" {n} x86_64 0:3.3-1.fc45 fedora 766.7 KiB\n");
    let table = |rest: &str| format!("Package Arch Version Repository Size\nRemoving:\n{}{rest}", row("libjq1"));
    let summary = |n: usize| format!("\nTransaction Summary:\n Removing:   {n} packages\n");
    let whole = format!("Removing dependent packages:\n{}{}", row("jq"), summary(2));
    let f = &FAMS[0];
    let m = Machine::new(f);
    m.apply(&[list(f, &[]), f.pkg("libjq1", &[])]).unwrap();
    let ask = |status: i32, stdout: String| {
        struct Says<'a>(&'a Machine, Output);
        impl Runner for Says<'_> {
            fn run(&self, cmd: &Cmd) -> anyhow::Result<Output> {
                if is_dry(cmd) { Ok(self.1.clone()) } else { self.0.run(cmd) }
            }
        }
        m.apply_by(&Says(&m, Output { status, stdout, ..Output::default() }), &[list(f, &[])])
    };
    for (status, rest) in
        [(1, String::new()), (1, summary(2)), (1, format!("\n{}{}", row("jq"), summary(2))), (3, whole.clone())]
    {
        let err = format!("{:#}", ask(status, table(&rest)).unwrap_err());
        assert!(
            err.starts_with("`dnf remove --assumeno libjq1` does not say what") && m.has("libjq1"),
            "{status} {rest}: {err}"
        );
    }
    ask(1, table(&whole)).unwrap();
    assert!(!m.has("libjq1"));
}

/// What the real ones print, on Debian 13, Fedora 45, AlmaLinux 9, Tumbleweed, Void and Arch Linux ARM.
/// moss as its source has it.
#[test]
fn what_each_says_about_a_removal_is_read() {
    let taken = |fam: Family, status: i32, stdout: &str, stderr: &str| {
        fam.previewed_removal(&Output { status, stdout: stdout.into(), stderr: stderr.into() })
    };
    let gone = |names: &[&str]| Taken { gone: names.iter().map(ToString::to_string).collect(), needed: vec![] };
    let needed = |pairs: &[(&str, &str)]| Taken {
        gone: vec![],
        needed: pairs.iter().map(|(by, what)| (by.to_string(), what.to_string())).collect(),
    };

    let apt = "Reading package lists...\nThe following packages will be REMOVED:\n  jq libjq1\n0 upgraded, 0 newly \
               installed, 2 to remove and 0 not upgraded.\nRemv jq [1.7.1-6+deb13u1]\nRemv libjq1 [1.7.1-6+deb13u1]\n";
    assert_eq!(taken(Family::Apt, 0, apt, ""), gone(&["jq", "libjq1"]));
    let short = apt.split_once("Remv libjq1").unwrap().0;
    assert_eq!(taken(Family::Apt, 0, short, ""), Taken::default(), "cut short");

    let dnf5 = "Package    Arch    Version         Repository      Size\nRemoving:\n oniguruma aarch64 0:6.9.10-5.fc45 \
                fedora     766.7 KiB\nRemoving dependent packages:\n jq        aarch64 0:1.8.2-5.fc45  fedora     547.6 \
                KiB\n\nTransaction Summary:\n Removing:           2 packages\n\n";
    assert_eq!(taken(Family::Dnf, 1, dnf5, "Operation aborted by the user.\n"), gone(&["oniguruma", "jq"]));
    let dnf4 = "Dependencies resolved.\n================\n Package           Architecture    Version\n================\n\
                Removing:\n oniguruma         aarch64         6.9.6-1.el9.6          @baseos         765 k\nRemoving \
                dependent packages:\n a-name-too-long-for-its-column\n                   aarch64         1.6-21.el9_9    \
                       @baseos         440 k\n\nTransaction Summary\n================\nRemove  2 Packages\n";
    assert_eq!(taken(Family::Dnf, 1, dnf4, ""), gone(&["oniguruma", "a-name-too-long-for-its-column"]));

    let zypper = "Reading installed packages...\nResolving package dependencies...\n\nThe following 3 packages are going \
                  to be REMOVED:\n  jq libjq1 libonig5\n\n3 packages to remove.\n\nPackage install size change:\n";
    assert_eq!(taken(Family::Zypper, 0, zypper, ""), gone(&["jq", "libjq1", "libonig5"]));

    let xbps = "oniguruma-6.9.10_1 remove aarch64 https://repo-default.voidlinux.org/current/aarch64 684924 198062\n\
                jq-1.8.2_1 remove aarch64 https://repo-default.voidlinux.org/current/aarch64 595037 218399\n";
    assert_eq!(taken(Family::Xbps, 0, xbps, ""), gone(&["oniguruma", "jq"]));
    let xbps = "oniguruma-6.9.10_1 in transaction breaks installed pkg `jq-1.8.2_1'\nERROR: Transaction aborted due to \
                unresolved dependencies.\n";
    assert_eq!(taken(Family::Xbps, 19, "", xbps), needed(&[("jq", "oniguruma")]));

    let pacman = ":: removing pacman breaks dependency 'pacman' required by archlinux-keyring\n:: removing pacman breaks \
                  dependency 'pacman>6' required by base\n:: removing pacman breaks dependency 'libalpm.so=15-64' required \
                  by base\n";
    let err = "error: failed to prepare transaction (could not satisfy dependencies)\n";
    let all = needed(&[("archlinux-keyring", "pacman"), ("base", "pacman")]);
    assert_eq!(taken(Family::Pacman, 1, pacman, err), all);
    assert_eq!(taken(Family::Pacman, 0, "jq\noniguruma\n", ""), gone(&["jq", "oniguruma"]));

    let moss =
        "The following package(s) will be removed:\n\njq      1.8.1-5   libjq   1.8.1-5   \noniguruma 6.9.10-2   \n\n";
    assert_eq!(taken(Family::Moss, 0, moss, ""), gone(&["jq", "libjq", "oniguruma"]));
}
