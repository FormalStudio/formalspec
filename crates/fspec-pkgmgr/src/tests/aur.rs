//! `aur(...)` against a pacman that keeps what it was told and a makepkg that writes files.

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use fspec_core::lock::LockedAur;
use fspec_core::runner::{Cmd, LiveRunner, Runner};
use fspec_store::aur::{File, Tree, snapshot_url};

use super::*;
use crate::AurBackend;
use fspec_core::alpm::Dep;

#[derive(Clone, Default, Debug, PartialEq)]
struct Installed {
    version: String,
    dep: bool,
    needs: Vec<String>,
    provides: Vec<String>,
    /// The package file it came from, empty for one from the repos.
    file: String,
}

#[derive(Default)]
struct Machine {
    installed: Mutex<BTreeMap<String, Installed>>,
    log: Mutex<Vec<String>>,
    /// makepkg fails.
    broken: AtomicBool,
}

/// What the distribution's repos hold, at which version, with what each needs.
const REPOS: [(&str, &str, &[&str]); 4] =
    [("base-devel", "1-1", &[]), ("cmake", "3.31-1", &["libuv>=1"]), ("libuv", "1.50-1", &[]), ("qt", "6.9-2", &[])];

fn answers(name: &str, i: &Installed, need: &str) -> bool {
    let need = Dep::parse(need);
    let provided = i.provides.iter().any(|p| {
        let p = Dep::parse(p);
        need.met_by(p.name, p.wants.map(|(_, version)| version))
    });
    need.met_by(name, Some(&i.version)) || provided
}

/// The first need of a package in `all` that no package in it answers: what pacman refuses a
/// transaction for that would leave these installed.
fn unmet(all: &BTreeMap<String, Installed>) -> Option<String> {
    let met = |need: &String| all.iter().any(|(n, i)| answers(n, i, need));
    all.iter().find_map(|(by, i)| i.needs.iter().find(|n| !met(n)).map(|n| format!("{by} needs {n}")))
}

impl Machine {
    fn names(&self) -> Vec<String> {
        self.installed.lock().unwrap().keys().cloned().collect()
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.log.lock().unwrap())
    }

    fn add(&self, name: &str, version: &str, needs: &[String]) {
        self.put(name, Installed { version: version.into(), needs: needs.to_vec(), ..Installed::default() });
    }

    fn put(&self, name: &str, new: Installed) {
        let mut all = self.installed.lock().unwrap();
        let dep = all.get(name).is_some_and(|i| i.dep);
        all.insert(name.into(), Installed { dep, ..new });
    }

    fn sync_one(&self, target: &str) {
        let dep = Dep::parse(target);
        let (name, version, needs) = REPOS
            .iter()
            .find(|(n, version, _)| dep.met_by(n, Some(version)))
            .unwrap_or_else(|| panic!("no repo has {target}"));
        for need in *needs {
            let met = self.installed.lock().unwrap().iter().any(|(n, i)| answers(n, i, need));
            if !met {
                self.sync_one(need);
            }
        }
        self.add(name, version, &needs.iter().map(ToString::to_string).collect::<Vec<_>>());
    }

    fn makepkg(&self, args: &[&str]) -> anyhow::Result<Output> {
        if self.broken.load(Relaxed) {
            return Ok(Output {
                status: 4,
                stderr: "==> ERROR: A failure occurred in build().".into(),
                ..Output::default()
            });
        }
        let at = args.iter().position(|a| *a == "-C").unwrap();
        let out = args.iter().find_map(|a| a.strip_prefix("PKGDEST=")).unwrap();
        let info = fspec_store::aur::Srcinfo::parse(&fs::read_to_string(format!("{}/.SRCINFO", args[at + 1]))?)?;
        for name in info.packages.keys() {
            let version = info.version()?;
            let lines = [
                format!("{name} {version}"),
                info.run_needs(name, "x86_64").join(" "),
                info.provides(name, "x86_64").join(" "),
            ];
            fs::write(format!("{out}/{name}-{version}-x86_64.pkg.tar.zst"), lines.join("\n"))?;
        }
        Ok(Output::default())
    }
}

impl Runner for Machine {
    fn run(&self, cmd: &Cmd) -> anyhow::Result<Output> {
        let args: Vec<&str> = cmd.args.iter().map(String::as_str).collect();
        let names: Vec<&str> = args.iter().copied().filter(|a| !a.starts_with('-') && !a.contains('*')).collect();
        let ok = |lines: Vec<String>| {
            Ok(Output { stdout: lines.iter().map(|l| format!("{l}\n")).collect(), ..Output::default() })
        };
        let what = (cmd.program.as_str(), args.first().copied().unwrap_or_default());
        let changes = matches!(what, ("pacman", "-S" | "-U" | "-R" | "-Syu" | "-Su") | ("runuser", _));
        if changes {
            let user = args.iter().position(|a| *a == "-u").map(|i| args[i + 1]);
            let line = match user {
                Some(user) => format!("{user}: {}", args.iter().find(|a| ["makepkg", "gpg"].contains(a)).unwrap()),
                None => {
                    let short: Vec<&str> = names.iter().map(|n| n.rsplit('/').next().unwrap()).collect();
                    format!("{} {}", args[0], short.join(" "))
                }
            };
            self.log.lock().unwrap().push(line);
        }
        match what {
            ("pacman", "-Qq") => ok(self.names()),
            ("pacman", "-Q") => {
                let all = self.installed.lock().unwrap();
                let found: Vec<String> =
                    names.iter().filter_map(|n| Some(format!("{n} {}", all.get(*n)?.version))).collect();
                let status = i32::from(found.len() < names.len());
                let missing = names.iter().filter(|n| !all.contains_key(**n));
                let stderr = missing.map(|n| format!("error: package '{n}' was not found\n")).collect();
                Ok(Output { status, stderr, ..ok(found)? })
            }
            ("pacman", "-T") => {
                let all = self.installed.lock().unwrap();
                let there = |need: &&&str| all.iter().any(|(n, i)| answers(n, i, need));
                let missing: Vec<String> = names.iter().filter(|n| !there(n)).map(ToString::to_string).collect();
                Ok(Output { status: if missing.is_empty() { 0 } else { 127 }, ..ok(missing)? })
            }
            ("pacman", "-Sp") => {
                let there = self.names();
                let after = Machine { installed: self.installed.lock().unwrap().clone().into(), ..Machine::default() };
                names.iter().filter(|n| **n != "%n").for_each(|n| after.sync_one(n));
                ok(after.names().into_iter().filter(|n| !there.contains(n)).collect())
            }
            ("pacman", "-Up") => {
                let name = |file: &&str| fs::read_to_string(file).unwrap().split(' ').next().unwrap().to_string();
                ok(names.iter().filter(|n| **n != "%n").map(name).collect())
            }
            ("pacman", "-S") => {
                names.iter().for_each(|n| self.sync_one(n));
                ok(vec![])
            }
            ("pacman", "-U") => {
                let mut after = self.installed.lock().unwrap().clone();
                let mut new = vec![];
                for file in names {
                    let text = fs::read_to_string(file)?;
                    let mut lines =
                        text.split('\n').map(|l| l.split(' ').filter(|w| !w.is_empty()).map(str::to_string));
                    let own: Vec<String> = lines.next().unwrap().collect();
                    let [needs, provides] = [(); 2].map(|()| lines.next().unwrap().collect::<Vec<String>>());
                    let file = file.rsplit('/').next().unwrap().to_string();
                    let package = Installed { version: own[1].clone(), dep: false, needs, provides, file };
                    after.insert(own[0].clone(), package.clone());
                    new.push((own[0].clone(), package));
                }
                if let Some(stderr) = unmet(&after) {
                    return Ok(Output { status: 1, stderr, ..Output::default() });
                }
                new.into_iter().for_each(|(name, package)| self.put(&name, package));
                ok(vec![])
            }
            ("pacman", "-D") => {
                let mut all = self.installed.lock().unwrap();
                names.iter().for_each(|n| all.get_mut(*n).unwrap().dep = true);
                ok(vec![])
            }
            ("pacman", "-Qdttq") => {
                let all = self.installed.lock().unwrap();
                let unneeded = |n: &str, i: &Installed| {
                    !all.iter().any(|(by, o)| by != n && o.needs.iter().any(|need| answers(n, i, need)))
                };
                ok(all.iter().filter(|(n, i)| i.dep && unneeded(n, i)).map(|(n, _)| n.clone()).collect())
            }
            ("pacman", "-Rp") => {
                let gone = |n: &str| names[1..].contains(&n);
                let all = self.installed.lock().unwrap();
                let broken = all.iter().filter(|(by, _)| !gone(by)).flat_map(|(by, o)| {
                    let of = |need: &String| all.iter().find(|(n, i)| gone(n) && answers(n, i, need)).map(|(n, _)| n);
                    let line = move |n: &String| format!(":: removing {n} breaks dependency '{n}' required by {by}");
                    o.needs.iter().filter_map(of).map(line)
                });
                let broken: Vec<String> = broken.collect();
                match broken.is_empty() {
                    true => ok(names[1..].iter().map(ToString::to_string).collect()),
                    false => Ok(Output { status: 1, ..ok(broken)? }),
                }
            }
            ("pacman", "-R") => {
                let mut all = self.installed.lock().unwrap();
                let mut gone = names.clone();
                while args.contains(&"--unneeded") {
                    let mut rest = all.clone();
                    rest.retain(|n, _| !gone.contains(&n.as_str()));
                    let needed = |n: &str| rest.values().any(|o| o.needs.iter().any(|need| answers(n, &all[n], need)));
                    let Some(at) = gone.iter().position(|n| needed(n)) else { break };
                    gone.remove(at);
                }
                gone.iter().for_each(|n| drop(all.remove(*n).unwrap()));
                assert_eq!(unmet(&all), None, "pacman would refuse");
                ok(vec![])
            }
            ("runuser", _) if args.contains(&"makepkg") => self.makepkg(&args),
            ("cp" | "chmod", _) => LiveRunner.run(cmd),
            _ => ok(vec![]),
        }
    }
}

/// `base` at the commit `rev` as the lock and the AUR have it.
fn package(w: &mut World, base: &str, rev: char, version: &str, make: &str, needs: &str) -> LockedAur {
    let list = |key: &str, of: &str| of.split_whitespace().map(|n| format!("\t{key} = {n}\n")).collect::<String>();
    let info = format!(
        "pkgbase = {base}\n\tpkgver = {version}\n\tpkgrel = 1\n\tarch = x86_64\n{}{}\npkgname = {base}\n",
        list("makedepends", make),
        list("depends", needs)
    );
    let files = [("PKGBUILD", format!("pkgname={base} # {rev}").into_bytes()), (".SRCINFO", info.into_bytes())];
    let rev = rev.to_string().repeat(40);
    let hash = publish(w, &rev, files);
    let all = [make, needs].join(" ");
    let in_repos = |n: &&str| REPOS.iter().any(|(r, version, _)| Dep::parse(n).met_by(r, Some(version)));
    let needs = all.split_whitespace().filter(in_repos).map(Into::into).collect();
    LockedAur { base: base.into(), names: vec![base.into()], version: format!("{version}-1"), rev, hash, needs }
}

/// Puts `files` in the AUR as the commit `rev`, and returns their hash.
fn publish(w: &mut World, rev: &str, files: [(&str, Vec<u8>); 2]) -> String {
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
    let mut tree = BTreeMap::new();
    for (path, bytes) in files {
        let mut h = tar::Header::new_gnu();
        h.set_size(bytes.len() as u64);
        h.set_mode(0o644);
        tar.append_data(&mut h, format!("aur-{rev}/{path}"), bytes.as_slice()).unwrap();
        tree.insert(path.to_string(), File { bytes, executable: false });
    }
    let mut gz = tar.into_inner().unwrap();
    gz.flush().unwrap();
    w.fetch.bodies.insert(snapshot_url(rev), gz.finish().unwrap());
    Tree(tree).hash()
}

fn lock(w: &mut World, name: &str, builds: Vec<LockedAur>) {
    let artifact = Artifact { aur: builds, ..Default::default() };
    w.lock.upsert(locked(name, &format!("aur:{name}"), Some("1-1"), &[("x86_64-linux", artifact)]));
}

fn from_aur(name: &str) -> Desired {
    pkg(name, json!({"kind": "aur", "name": name}), "pinned")
}

const AS_ANA: AurBackend = AurBackend { builder: || Some("ana".into()) };
const AS_NOBODY: AurBackend = AurBackend { builder: || None };

fn apply(w: &World, m: &Machine, aur: &AurBackend, want: &[Desired]) -> anyhow::Result<Plan> {
    apply_scope(&Cx { runner: m, ..w.cx(Scope::System) }, &[aur, &PacmanBackend, &DistroBackend], want)
}

#[test]
fn a_package_is_built_as_the_account_updated_and_removed_with_what_it_brought() {
    let (mut w, m) = (World::on("arch", &[]), Machine::default());
    m.add("base-devel", "1-1", &[]);
    let lib = package(&mut w, "foo-lib", 'a', "1.0", "cmake", "");
    let foo = package(&mut w, "foo", 'b', "2.0", "foo-lib", "foo-lib>=1 qt>=6");
    lock(&mut w, "foo", vec![lib.clone(), foo]);
    apply(&w, &m, &AS_ANA, &[from_aur("foo")]).unwrap();
    assert_eq!(m.names(), ["base-devel", "foo", "foo-lib", "qt"], "cmake and its libuv were for the build alone");
    let log = m.take();
    assert_eq!(log.iter().filter(|l| *l == "ana: makepkg").count(), 2, "{log:?}");
    let at = |what: &str| log.iter().position(|l| l.contains(what)).unwrap_or_else(|| panic!("{what}: {log:?}"));
    assert!(at("-S cmake") < at("ana: makepkg") && at("foo-lib-1.0-1") < at("foo-2.0-1"), "{log:?}");
    let explicit: Vec<String> =
        m.installed.lock().unwrap().iter().filter(|(_, i)| !i.dep).map(|(n, _)| n.clone()).collect();
    assert_eq!(explicit, ["base-devel", "foo"]);
    let entry = w.state(Scope::System).entries.into_values().next().unwrap();
    assert_eq!(entry.record["builds"][1]["rev"], "b".repeat(40));
    assert_eq!(entry.record["deps"].as_object().unwrap().keys().collect::<Vec<_>>(), ["foo-lib", "qt"]);

    apply(&w, &m, &AS_ANA, &[from_aur("foo")]).unwrap();
    assert!(m.take().is_empty(), "nothing is built twice");

    let foo = package(&mut w, "foo", 'c', "2.1", "foo-lib", "foo-lib");
    lock(&mut w, "foo", vec![lib, foo]);
    apply(&w, &m, &AS_ANA, &[from_aur("foo")]).unwrap();
    assert_eq!(m.installed.lock().unwrap()["foo"].version, "2.1-1");
    assert_eq!(m.names(), ["base-devel", "foo", "foo-lib"], "it needs no qt any more");
    let log = m.take();
    assert_eq!(log.iter().filter(|l| *l == "ana: makepkg").count(), 1, "foo-lib stayed: {log:?}");

    apply(&w, &m, &AS_ANA, &[]).unwrap();
    assert_eq!(m.names(), ["base-devel"]);
    assert!(w.state(Scope::System).entries.is_empty());
}

#[test]
fn a_locked_script_that_is_not_text_is_not_built() {
    let (mut w, m) = (World::on("arch", &[]), Machine::default());
    m.add("base-devel", "1-1", &[]);
    let mut foo = package(&mut w, "foo", 'a', "1.0", "", "");
    let info = b"pkgbase = foo\npkgver = 1.0\npkgrel = 1\narch = x86_64\npkgname = foo\n";
    foo.hash = publish(&mut w, &foo.rev, [("PKGBUILD", b"pkgname=foo\0".to_vec()), (".SRCINFO", info.to_vec())]);
    lock(&mut w, "foo", vec![foo]);
    let err = format!("{:#}", apply(&w, &m, &AS_ANA, &[from_aur("foo")]).unwrap_err());
    assert!(err.contains("aur:foo: its PKGBUILD is not text"), "{err}");
    assert!(m.take().is_empty());
}

#[test]
fn what_another_declaration_needs_stays() {
    let (mut w, m) = (World::on("arch", &[]), Machine::default());
    m.add("base-devel", "1-1", &[]);
    let lib = package(&mut w, "foo-lib", 'a', "1.0", "", "");
    let foo = package(&mut w, "foo", 'b', "2.0", "", "foo-lib");
    lock(&mut w, "foo", vec![lib.clone(), foo]);
    lock(&mut w, "foo-lib", vec![lib]);
    apply(&w, &m, &AS_ANA, &[from_aur("foo"), from_aur("foo-lib")]).unwrap();
    apply(&w, &m, &AS_ANA, &[from_aur("foo-lib")]).unwrap();
    assert_eq!(m.names(), ["base-devel", "foo-lib"]);
}

#[test]
fn a_package_from_the_repos_that_one_of_the_aur_needs_is_not_removed() {
    let (mut w, m) = (World::on("arch", &[]), Machine::default());
    m.add("base-devel", "1-1", &[]);
    let foo = package(&mut w, "foo", 'a', "1.0", "", "qt");
    lock(&mut w, "foo", vec![foo]);
    let qt = pkg("qt", json!({"kind": "pacman"}), "pinned");
    apply(&w, &m, &AS_ANA, std::slice::from_ref(&qt)).unwrap();
    apply(&w, &m, &AS_ANA, &[qt.clone(), from_aur("foo")]).unwrap();
    m.take();
    let err = format!("{:#}", apply(&w, &m, &AS_ANA, &[from_aur("foo")]).unwrap_err());
    assert_eq!(err, "foo needs qt; foo stays declared, so nothing was removed");
    assert_eq!((m.names(), m.take()), (["base-devel", "foo", "qt"].map(String::from).into(), vec![]));

    apply(&w, &m, &AS_ANA, &[qt]).unwrap();
    apply(&w, &m, &AS_ANA, &[]).unwrap();
    assert_eq!(m.names(), ["base-devel"]);
}

#[test]
fn nothing_of_the_aur_is_built_as_root_or_from_other_files_than_the_lock_names() {
    let (mut w, m) = (World::on("arch", &[]), Machine::default());
    let mut foo = package(&mut w, "foo", 'a', "1.0", "", "");
    lock(&mut w, "foo", vec![foo.clone()]);
    let err = format!("{:#}", apply(&w, &m, &AS_NOBODY, &[from_aur("foo")]).unwrap_err());
    assert!(err.contains("never happens as root"), "{err}");
    foo.hash = "sha256-other".into();
    lock(&mut w, "foo", vec![foo]);
    let err = format!("{:#}", apply(&w, &m, &AS_ANA, &[from_aur("foo")]).unwrap_err());
    assert!(err.contains("the lock says sha256-other"), "{err}");
    assert!(m.take().is_empty() && m.names().is_empty(), "both stop before anything changes");
}

#[test]
fn a_build_that_fails_leaves_its_tools_nowhere() {
    let (mut w, m) = (World::on("arch", &[]), Machine::default());
    m.add("base-devel", "1-1", &[]);
    m.broken.store(true, Relaxed);
    let foo = package(&mut w, "foo", 'a', "1.0", "cmake", "");
    lock(&mut w, "foo", vec![foo]);
    let err = format!("{:#}", apply(&w, &m, &AS_ANA, &[from_aur("foo")]).unwrap_err());
    assert!(err.contains("building foo 1.0-1") && err.contains("failure occurred in build()"), "{err}");
    assert_eq!(m.names(), ["base-devel"]);
    assert!(w.state(Scope::System).entries.is_empty());
}

#[test]
fn what_someone_installs_while_a_build_gets_its_tools_stays_when_the_build_fails() {
    /// Another pacman installs `sl` as soon as the one for the build tools is done.
    struct Meanwhile<'a>(&'a Machine);
    impl Runner for Meanwhile<'_> {
        fn run(&self, cmd: &Cmd) -> anyhow::Result<Output> {
            let out = self.0.run(cmd)?;
            if cmd.args.first().is_some_and(|a| a == "-S") {
                self.0.add("sl", "5-1", &[]);
            }
            Ok(out)
        }
    }
    for undo_installs in [true, false] {
        let (mut w, m) = (World::on("arch", &[]), Machine::default());
        m.add("base-devel", "1-1", &[]);
        m.broken.store(true, Relaxed);
        let foo = package(&mut w, "foo", 'a', "1.0", "cmake", "");
        lock(&mut w, "foo", vec![foo]);
        let cx = Cx { runner: &Meanwhile(&m), undo_installs, ..w.cx(Scope::System) };
        apply_scope(&cx, &[&AS_ANA], &[from_aur("foo")]).unwrap_err();
        assert_eq!(m.names(), ["base-devel", "sl"]);
        assert!(!m.installed.lock().unwrap()["sl"].dep, "nor does the next cleanup take it");
    }
}

#[test]
fn a_failed_app_change_leaves_no_package_the_distribution_was_to_get_with_it() {
    let (w, m) = (World::on("arch", &[]), Machine::default());
    m.add("jq", "1.8-1", &[]);
    let want = [distro_res("arch", &["cmake"]), pkg("broken", json!({"kind": "npm", "name": "broken"}), "pinned")];
    let run = |undo_installs: bool| {
        let cx = Cx { runner: &m, undo_installs, ..w.cx(Scope::System) };
        apply_scope(&cx, &[&DistroBackend, &Broken], &want).unwrap_err();
        m.names()
    };
    assert_eq!(run(true), ["jq"]);
    assert_eq!(run(false), ["cmake", "jq", "libuv"]);
}

fn makepkgs(m: &Machine) -> usize {
    m.take().iter().filter(|l| *l == "ana: makepkg").count()
}

#[test]
fn a_dependency_the_lock_moves_alone_is_built_again() {
    let (mut w, m) = (World::on("arch", &[]), Machine::default());
    m.add("base-devel", "1-1", &[]);
    let lib = package(&mut w, "foo-lib", 'a', "1.0", "", "");
    let foo = package(&mut w, "foo", 'b', "2.0", "", "foo-lib");
    lock(&mut w, "foo", vec![lib, foo.clone()]);
    apply(&w, &m, &AS_ANA, &[from_aur("foo")]).unwrap();
    assert_eq!(makepkgs(&m), 2);
    // The maintainer fixed the PKGBUILD and left its version as it was.
    let lib = package(&mut w, "foo-lib", 'c', "1.0", "", "");
    lock(&mut w, "foo", vec![lib.clone(), foo]);
    let plan = apply(&w, &m, &AS_ANA, &[from_aur("foo")]).unwrap();
    assert!(is_drift(&plan) && plan.to_string().contains("foo-lib cccccccccccc"), "{plan}");
    let log = m.take();
    assert_eq!(log.iter().filter(|l| *l == "ana: makepkg").count(), 1, "{log:?}");
    let id = crate::pkgs::hash_id(&lib.hash);
    assert!(log.iter().any(|l| l.starts_with("-U") && l.contains(&id)), "the new build is what is installed: {log:?}");
    assert!(apply(&w, &m, &AS_ANA, &[from_aur("foo")]).unwrap().changes.is_empty());
}

#[test]
fn a_dependency_two_packages_of_one_apply_share_goes_with_the_last_of_them() {
    for (first, last) in [("bar", "foo"), ("foo", "bar")] {
        let (mut w, m) = (World::on("arch", &[]), Machine::default());
        m.add("base-devel", "1-1", &[]);
        let lib = package(&mut w, "shared", 'a', "1.0", "", "qt");
        let foo = package(&mut w, "foo", 'b', "1.0", "", "shared");
        let bar = package(&mut w, "bar", 'c', "1.0", "", "shared");
        lock(&mut w, "foo", vec![lib.clone(), foo]);
        lock(&mut w, "bar", vec![lib, bar]);
        apply(&w, &m, &AS_ANA, &[from_aur("foo"), from_aur("bar")]).unwrap();
        assert_eq!(m.names(), ["bar", "base-devel", "foo", "qt", "shared"]);
        apply(&w, &m, &AS_ANA, &[from_aur(last)]).unwrap();
        assert_eq!(
            m.names(),
            if last == "bar" { ["bar", "base-devel", "qt", "shared"] } else { ["base-devel", "foo", "qt", "shared"] },
            "without {first}"
        );
        apply(&w, &m, &AS_ANA, &[]).unwrap();
        assert_eq!(m.names(), ["base-devel"], "{first}, then {last}");
    }
}

#[test]
fn a_dependency_pacman_would_miss_fails_the_install() {
    let (mut w, m) = (World::on("arch", &[]), Machine::default());
    m.add("base-devel", "1-1", &[]);
    for (needs, version) in [("foo-lib", None), ("foo-lib>=2", Some("1.0"))] {
        let mut builds = vec![];
        if let Some(version) = version {
            builds.push(package(&mut w, "foo-lib", 'a', version, "", ""));
        }
        builds.push(package(&mut w, "foo", 'b', "2.0", "", needs));
        lock(&mut w, "foo", builds);
        let err = format!("{:#}", apply(&w, &m, &AS_ANA, &[from_aur("foo")]).unwrap_err());
        assert!(err.contains(&format!("foo needs {needs}")), "{err}");
    }
}

/// Fails in the phase after the packages.
pub(super) struct Broken;

impl Backend for Broken {
    fn name(&self) -> &'static str {
        "broken"
    }

    fn handles(&self, _: &Cx, r: &Resource) -> bool {
        matches!(r, Resource::Pkg(p) if p.name == "broken")
    }

    fn phase(&self) -> fspec_core::apply::Phase {
        fspec_core::apply::Phase::Store
    }

    fn drift(&self, _: &Cx, _: &fspec_core::state::Entry) -> anyhow::Result<Vec<String>> {
        Ok(vec![])
    }

    fn commit(
        &self,
        _: &Cx,
        _: &[fspec_core::apply::Op],
        _: &std::path::Path,
        _: &mut Journal,
    ) -> anyhow::Result<fspec_core::apply::Records> {
        anyhow::bail!("the disk is full")
    }
}

#[test]
fn a_failed_app_change_leaves_nothing_of_the_package_it_had_installed() {
    let (mut w, m) = (World::on("arch", &[]), Machine::default());
    m.add("jq", "1.8-1", &[]);
    let lib = package(&mut w, "foo-lib", 'a', "1.0", "cmake", "");
    let foo = package(&mut w, "foo", 'b', "2.0", "", "foo-lib qt");
    lock(&mut w, "foo", vec![lib, foo]);
    let want = [from_aur("foo"), pkg("broken", json!({"kind": "npm", "name": "broken"}), "pinned")];
    let run = |undo_installs: bool| {
        let cx = Cx { runner: &m, undo_installs, ..w.cx(Scope::System) };
        format!("{:#}", apply_scope(&cx, &[&AS_ANA, &Broken], &want).unwrap_err())
    };
    let err = run(true);
    assert!(err.contains("the disk is full") && !err.contains("undone"), "{err}");
    assert_eq!(m.names(), ["jq"], "its commit goes, so nothing would name what stayed");
    assert!(w.state(Scope::System).entries.is_empty());
    run(false);
    assert_eq!(m.names(), ["foo", "foo-lib", "jq", "qt"], "the spec of an apply still declares it");
}

/// `foo` with its `foo-lib` installed, and the lock ahead with another build of `foo-lib` at the same
/// version. With it what the two builds are named by, the old one first.
fn moved_alone() -> (World, Machine, [String; 2]) {
    let (mut w, m) = (World::on("arch", &[]), Machine::default());
    m.add("base-devel", "1-1", &[]);
    let old = package(&mut w, "foo-lib", 'a', "1.0", "", "");
    let foo = package(&mut w, "foo", 'b', "2.0", "", "foo-lib");
    lock(&mut w, "foo", vec![old.clone(), foo.clone()]);
    apply(&w, &m, &AS_ANA, &[from_aur("foo")]).unwrap();
    let new = package(&mut w, "foo-lib", 'c', "1.0", "", "");
    lock(&mut w, "foo", vec![new.clone(), foo]);
    (w, m, [old, new].map(|b| crate::pkgs::hash_id(&b.hash)))
}

fn uncached(w: &World) {
    for file in fs::read_dir(w.paths.system("/var/cache/fspec/pkgs")).unwrap() {
        fs::remove_file(file.unwrap().path()).unwrap();
    }
}

/// `w` with the lock of the spec from before the change.
fn old_lock(w: &mut World) {
    let old = package(w, "foo-lib", 'a', "1.0", "", "");
    let foo = package(w, "foo", 'b', "2.0", "", "foo-lib");
    lock(w, "foo", vec![old, foo]);
}

#[test]
fn a_change_cut_off_anywhere_takes_away_what_it_added_and_nothing_else() {
    let scene = || {
        let (mut w, m) = (World::on("arch", &[]), Machine::default());
        m.add("jq", "1.8-1", &[]);
        let lib = package(&mut w, "foo-lib", 'a', "1.0", "cmake", "");
        let foo = package(&mut w, "foo", 'b', "2.0", "", "foo-lib qt");
        lock(&mut w, "foo", vec![lib, foo]);
        (w, m)
    };
    let app_change = |(w, _): &(World, Machine), runner: &dyn Runner| {
        let cx = Cx { runner, undo_installs: true, ..w.cx(Scope::System) };
        drop(apply_scope(&cx, &[&AS_ANA], &[from_aur("foo")]).unwrap());
    };
    let recover = |(w, m): &(World, Machine)| {
        fspec_core::apply::recover(&Cx { runner: m, ..w.cx(Scope::System) }, &[&AS_ANA]).unwrap();
    };
    let places = cut::everywhere(
        scene,
        |(_, m)| m,
        app_change,
        |s, place| {
            // Someone installs these before anything is recovered, one of them on what came in with foo.
            s.1.add("mpv", "1-1", &[]);
            let on_qt = s.1.names().contains(&"qt".to_string());
            if on_qt {
                s.1.add("viewer", "1-1", &["qt".into()]);
            }
            recover(s);
            let expected: &[&str] = if on_qt { &["jq", "mpv", "qt", "viewer"] } else { &["jq", "mpv"] };
            assert_eq!(s.1.names(), expected, "{place}");
        },
    );
    assert!(places >= 30, "{places}");
}

#[test]
fn a_build_replaced_at_its_own_version_comes_back_with_and_without_its_file() {
    for cached in [true, false] {
        let scene = || {
            let s = moved_alone();
            if !cached {
                uncached(&s.0);
            }
            s
        };
        let app_change = |(w, ..): &(World, Machine, [String; 2]), runner: &dyn Runner| {
            let cx = Cx { runner, undo_installs: true, ..w.cx(Scope::System) };
            drop(apply_scope(&cx, &[&AS_ANA], &[from_aur("foo")]).unwrap());
        };
        let back = |s: &(World, Machine, [String; 2]), place: &str| {
            let (_, m, [old, new]) = s;
            let mut w = World::on("arch", &[]);
            w.paths = s.0.paths.clone();
            old_lock(&mut w);
            apply(&w, m, &AS_ANA, &[from_aur("foo")]).unwrap();
            let file = m.installed.lock().unwrap()["foo-lib"].file.clone();
            assert!(file.contains(old) && !file.contains(new), "{place}, cached {cached}: {file}");
            assert!(apply(&w, m, &AS_ANA, &[from_aur("foo")]).unwrap().changes.is_empty(), "{place}");
        };
        let places = cut::everywhere(scene, |(_, m, _)| m, app_change, back);
        assert!(places >= 10, "{places}");

        // The same when nothing is cut off and a later step fails.
        let s = scene();
        let want = [from_aur("foo"), pkg("broken", json!({"kind": "npm", "name": "broken"}), "pinned")];
        let cx = Cx { runner: &s.1, undo_installs: true, ..s.0.cx(Scope::System) };
        let err = format!("{:#}", apply_scope(&cx, &[&AS_ANA, &Broken], &want).unwrap_err());
        assert!(err.contains("the disk is full"), "{err}");
        back(&s, "failed");
    }
}

#[test]
fn a_removal_cut_off_without_the_file_of_the_package_is_made_good_by_the_next_apply() {
    for cached in [true, false] {
        let scene = || {
            let (mut w, m, ids) = moved_alone();
            old_lock(&mut w);
            if !cached {
                uncached(&w);
            }
            (w, m, ids)
        };
        let places = cut::everywhere(
            scene,
            |(_, m, _)| m,
            |(w, ..), runner| {
                let cx = Cx { runner, undo_installs: true, ..w.cx(Scope::System) };
                drop(apply_scope(&cx, &[&AS_ANA], &[]).unwrap());
            },
            |(w, m, _), place| {
                apply(w, m, &AS_ANA, &[from_aur("foo")]).unwrap();
                assert_eq!(m.names(), ["base-devel", "foo", "foo-lib"], "{place}, cached {cached}");
                assert!(apply(w, m, &AS_ANA, &[from_aur("foo")]).unwrap().changes.is_empty(), "{place}");
            },
        );
        assert!(places >= 4, "{places}");
    }
}

#[test]
fn a_change_of_one_app_on_cachyos_moves_nothing_else() {
    let (mut w, m) = (World::on("cachyos", &[]), Machine::default());
    m.add("base-devel", "1-1", &[]);
    m.add("libuv", "1.40-1", &[]);
    let foo = package(&mut w, "foo", 'b', "2.0", "cmake", "");
    let artifact = Artifact { aur: vec![foo], ..Default::default() };
    w.lock.upsert(locked("foo", "aur:foo", Some("1-1"), &[(fspec_core::lock::CACHYOS, artifact)]));
    // The file of a version that the repos have moved on from.
    let (url, file) = ("https://m/btop-1-1-any.pkg.tar.zst", "btop 1-1\n\n");
    w.fetch.bodies.insert(url.into(), file.into());
    let artifact = Artifact { url: Some(url.into()), hash: Some(sri(file.as_bytes())), ..Default::default() };
    w.lock.upsert(locked("btop", "pacman:", Some("1-1"), &[("x86_64-linux", artifact)]));
    let btop = pkg("btop", json!({"kind": "pacman"}), "pinned");
    apply_scope(&Cx { runner: &m, ..w.cx(Scope::System) }, &[&PacmanBackend], std::slice::from_ref(&btop)).unwrap();
    m.take();
    let before = m.installed.lock().unwrap().clone();
    let want = [btop, from_aur("foo"), pkg("broken", json!({"kind": "npm", "name": "broken"}), "pinned")];
    let cx = Cx { runner: &m, undo_installs: true, ..w.cx(Scope::System) };
    let err = format!("{:#}", apply_scope(&cx, &[&AS_ANA, &PacmanBackend, &Broken], &want).unwrap_err());
    assert!(err.contains("the disk is full"), "{err}");
    let log = m.take();
    assert!(!log.iter().any(|l| l.starts_with("-Syu") || l.starts_with("-Su")), "{log:?}");
    assert_eq!(*m.installed.lock().unwrap(), before);
}

#[test]
fn an_aurora_mac_refuses_a_kernel_an_aur_package_would_bring() {
    let mut w = aurora();
    let foo = package(&mut w, "foo", 'a', "1.0", "cmake>=3", "");
    let artifact = Artifact { aur: vec![foo], ..Default::default() };
    w.lock.upsert(locked("foo", "aur:foo", Some("1-1"), &[("aarch64-linux", artifact)]));
    w.answer("pacman -T base-devel cmake>=3", 127, "cmake>=3\n");
    w.answer("pacman -Sp --needed --print-format %n cmake>=3", 0, "linux-asahi\ncmake\n");
    let err = apply_scope(&w.cx(Scope::System), &[&AS_ANA, &DistroBackend], &[aurora_res(&[]), from_aur("foo")]);
    let err = format!("{:#}", err.unwrap_err());
    assert!(err.contains("installing cmake>=3 would pull in linux-asahi"), "{err}");
    assert_eq!(pacman_changes(&w), Vec::<String>::new());
}
