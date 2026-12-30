//! `fspec app upgrade`: every package of this machine's distribution, together, through the pin the
//! spec's lock has for it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result, bail};
use fspec_core::activity::{self, Kind, Moved, Phase};
use fspec_core::alpm::Dep;
use fspec_core::facts::local_hostname;
use fspec_core::fetch::LiveFetch;
use fspec_core::resource::System;
use fspec_core::runner::{Cmd, LiveRunner, Runner};
use fspec_core::{Host, Lock, Paths};
use fspec_eval::Spec;
use fspec_sources::pacman::Incoming;
use fspec_sources::update::Update;
use serde::Serialize;

use super::{Landing, Made, Repo, Tree, conclude, distro_manager, operation};
use crate::ScopeArg;

#[derive(Serialize, Debug, PartialEq)]
struct Preview {
    pin: Option<Pin>,
    /// `None` where only the upgrade itself can tell.
    packages: Option<Vec<Moved>>,
}

#[derive(Serialize, Debug, PartialEq)]
struct Pin {
    from: Option<String>,
    to: String,
}

fn manager(host: &Host) -> Result<&'static str> {
    let distro = match &host.system {
        Some(System::Distro(d)) => d.distro.as_str(),
        _ => bail!("host {} declares no distribution as its `system`, so nothing here upgrades it", host.name),
    };
    match distro_manager(distro) {
        Some("pacman") => Ok("pacman"),
        Some("zypper") => Ok("zypper"),
        _ => bail!("fspec upgrades pacman distributions and Tumbleweed; host {} runs {distro}", host.name),
    }
}

pub fn run(paths: &Paths, spec_path: &Path, op: Option<&str>) -> Result<()> {
    let host = local_hostname();
    let upgrade = operation(paths, Kind::Upgrade, &host, format!("Upgrading {host}"), &host, op);
    let op_id = upgrade.id.clone();
    conclude(paths, upgrade, || {
        let manager = manager(crate::bootstrap::evaluate(spec_path)?.host(&host)?)?;
        let landing = Landing { paths, spec_path, host: &host, op_id: &op_id, detached: op.is_some(), upgrade: true };
        let mut before = None;
        let (_, mut ending) = landing.run(&mut |repo, base, scratch| {
            if before.is_none() {
                before = Some(installed(&LiveRunner, manager)?);
            }
            let tree = Tree::unpack(repo, spec_path, base, scratch)?;
            let lock_path = tree.dir.join("fspec.lock");
            let old = Lock::load(&lock_path)?;
            let new = resolve(&tree.spec, &tree.dir, &host, &old)?;
            let moved = new != old;
            let (commit, message) = match moved {
                false => (base.to_string(), "fspec.lock has the newest already, at".to_string()),
                true => {
                    new.save_over(&old, &lock_path)?;
                    activity::phase(Phase::Committing, None);
                    activity::step(|s| s.item = Some("spec".into()));
                    let message = format!("feat(apps): upgrade {host}");
                    (repo.commit(base, &[("fspec.lock", &lock_path)], &message, scratch)?, message)
                }
            };
            Ok(Made { commit, message, scope: ScopeArg::System, key: host.clone(), new: moved })
        })?;
        // What follows only tells more of an upgrade that is applied and pushed.
        activity::ended(ending.clone());
        ending.packages = upgraded(before.as_ref(), installed(&LiveRunner, manager));
        Ok(ending)
    })
}

/// `old` with the newest of everything the distribution of `host` ships.
fn resolve(spec: &Spec, dir: &Path, host: &str, old: &Lock) -> Result<Lock> {
    let (fetch, runner) = (LiveFetch::new(), LiveRunner);
    let cx = fspec_sources::Cx::new(&fetch, &runner).with_spec_dir(dir);
    let Update { lock, errors, .. } = fspec_sources::update::host(&spec.hosts, host, old, &cx)?;
    if !errors.is_empty() {
        bail!("resolving {host}'s packages: {}", errors.join("; "));
    }
    Ok(lock)
}

pub fn preview(spec_path: &Path, json: bool) -> Result<()> {
    let host = local_hostname();
    let repo = Repo::find(spec_path.parent().context("spec has no parent directory")?)?;
    let scratch = tempfile::tempdir()?;
    let tree = Tree::unpack(&repo, spec_path, &repo.known(&host)?, scratch.path())?;
    let h = tree.spec.host(&host)?;
    let manager = manager(h)?;
    let old = Lock::load(&tree.dir.join("fspec.lock"))?;
    let new = resolve(&tree.spec, &tree.dir, &host, &old)?;
    let pinned = |lock: &Lock| {
        let aurora = lock.aurora.get(&host).map(|p| p.snapshot.clone());
        aurora.or_else(|| lock.zypper.get(&host).map(|p| p.snapshot.clone()))
    };
    let from = pinned(&old);
    let pin = pinned(&new).filter(|to| from.as_ref() != Some(to)).map(|to| Pin { from, to });
    let packages = match manager {
        "pacman" => {
            let (fetch, runner) = (LiveFetch::new(), LiveRunner);
            let cx = fspec_sources::Cx::new(&fetch, &runner);
            let incoming = cx.stage(h, &new).and_then(|staged| staged.upgrade(&cx));
            match incoming {
                Ok(incoming) => Some(moves(&installed(&runner, manager)?, &incoming)),
                Err(e) => {
                    eprintln!("fspec: pacman does not say what it would do: {e:#}");
                    None
                }
            }
        }
        _ => None,
    };
    let preview = Preview { pin, packages };
    if json {
        println!("{}", serde_json::to_string(&preview)?);
        return Ok(());
    }
    if let Some(Pin { from, to }) = &preview.pin {
        println!("{host}: {} -> {to}", from.as_deref().unwrap_or("no pin"));
    }
    for Moved { name, from, to } in preview.packages.iter().flatten() {
        println!("{name} {} -> {}", from.as_deref().unwrap_or("-"), to.as_deref().unwrap_or("-"));
    }
    match &preview.packages {
        Some(packages) => println!("{} packages to upgrade", packages.len()),
        None => println!("{manager} says what it upgrades once it does"),
    }
    Ok(())
}

/// Every package on the machine and its version, several of them where it keeps more than one.
fn installed(runner: &dyn Runner, manager: &str) -> Result<BTreeMap<String, String>> {
    let list = match manager {
        "pacman" => Cmd::new("pacman").arg("-Q"),
        _ => Cmd::new("rpm").args(["-qa", "--qf", "%{NAME} %{VERSION}-%{RELEASE}\\n"]),
    };
    let out = runner.check(&list)?.stdout;
    let mut all: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
    for (name, version) in out.lines().filter_map(|l| l.trim().split_once(' ')) {
        all.entry(name.into()).or_default().insert(version);
    }
    Ok(all.into_iter().map(|(name, v)| (name, v.into_iter().collect::<Vec<_>>().join(", "))).collect())
}

/// What the upgrade moved, `None` when that cannot be told.
fn upgraded(before: Option<&BTreeMap<String, String>>, after: Result<BTreeMap<String, String>>) -> Option<Vec<Moved>> {
    match after {
        Ok(after) => {
            let packages = between(before?, &after);
            println!("{} packages upgraded", packages.len());
            Some(packages)
        }
        Err(e) => {
            eprintln!("fspec: the upgrade is done, but not which packages it moved: {e:#}");
            None
        }
    }
}

/// What is at another version in `after`, or in only one of the two.
fn between(before: &BTreeMap<String, String>, after: &BTreeMap<String, String>) -> Vec<Moved> {
    let names: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    let moved = names.into_iter().filter(|n| before.get(*n) != after.get(*n));
    moved.map(|n| Moved { name: n.clone(), from: before.get(n).cloned(), to: after.get(n).cloned() }).collect()
}

/// What `incoming` does to the packages in `have`: each at its new version, and gone where another
/// one replaces it.
fn moves(have: &BTreeMap<String, String>, incoming: &[Incoming]) -> Vec<Moved> {
    let mut after = have.clone();
    for p in incoming {
        let replaces = |name: &str, version: &str| {
            let mut by = p.replaces.iter().map(|r| Dep::parse(r));
            name != p.name && by.any(|r| r.met_by(name, Some(version)))
        };
        after.retain(|name, _| have.get(name).is_none_or(|version| !replaces(name, version)));
        after.insert(p.name.clone(), p.version.clone());
    }
    between(have, &after)
}

#[cfg(test)]
mod tests {
    use fspec_core::runner::{Output, RecordingRunner};

    use super::*;

    fn versions(of: &[(&str, &str)]) -> BTreeMap<String, String> {
        of.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect()
    }

    #[test]
    fn what_moved_is_read_from_the_package_manager() {
        let runner = RecordingRunner::default();
        let said = |s: &str| Output { stdout: s.into(), ..Output::default() };
        runner.respond("pacman -Q", said("linux 6.1-1\nbtop 1.4-1\n"));
        runner.respond("rpm -qa", said("kernel-default 6.2-1.1\nkernel-default 6.1-1.1\n"));
        let before = installed(&runner, "pacman").unwrap();
        let after = versions(&[("linux", "6.2-1"), ("btop", "1.4-1"), ("jq", "1-1")]);
        let moved = |name: &str, from: Option<&str>, to: &str| Moved {
            name: name.into(),
            from: from.map(Into::into),
            to: Some(to.into()),
        };
        assert_eq!(between(&before, &after), [moved("jq", None, "1-1"), moved("linux", Some("6.1-1"), "6.2-1")]);
        assert_eq!(installed(&runner, "zypper").unwrap()["kernel-default"], "6.1-1.1, 6.2-1.1");
    }

    #[test]
    fn an_upgrade_that_is_done_stays_done_when_nothing_lists_what_it_moved() {
        let before = versions(&[("btop", "1.4-1")]);
        assert_eq!(upgraded(Some(&before), Err(anyhow::anyhow!("the database is locked"))), None);
        assert_eq!(upgraded(Some(&before), Ok(versions(&[("btop", "1.5-1")]))).unwrap().len(), 1);
    }

    #[test]
    fn a_preview_has_what_comes_in_new_and_what_is_replaced() {
        let have = versions(&[("jack2", "1.9-1"), ("btop", "1.4-1"), ("yay", "12-1"), ("nano", "8-1")]);
        let of = |name: &str, version: &str, replaces: &[&str]| Incoming {
            name: name.into(),
            version: version.into(),
            replaces: replaces.iter().map(ToString::to_string).collect(),
        };
        let incoming = [
            of("btop", "1.5-1", &[]),
            of("fmt", "11-1", &[]),
            // nano is newer than what this takes the place of, and nobody has gone.
            of("pipewire-jack", "1-1", &["jack2", "nano<8", "gone"]),
        ];
        let found = moves(&have, &incoming);
        let found: Vec<_> = found.iter().map(|m| (m.name.as_str(), m.from.as_deref(), m.to.as_deref())).collect();
        assert_eq!(
            found,
            [
                ("btop", Some("1.4-1"), Some("1.5-1")),
                ("fmt", None, Some("11-1")),
                ("jack2", Some("1.9-1"), None),
                ("pipewire-jack", None, Some("1-1")),
            ]
        );
    }

    #[test]
    fn only_a_distribution_fspec_upgrades_whole_is_taken() {
        let dir = tempfile::tempdir().unwrap();
        let spec = dir.path().join("spec.star");
        std::fs::write(
            &spec,
            "hosts = [host(\"a\", platform = \"x86_64-linux\", system = arch()), host(\"t\", platform = \
             \"x86_64-linux\", system = tumbleweed()), host(\"d\", platform = \"x86_64-linux\", system = debian()), \
             host(\"n\", platform = \"x86_64-linux\", system = image(\"ghcr.io/ublue-os/bazzite:stable\"))]\n",
        )
        .unwrap();
        let spec = fspec_eval::evaluate(&spec).unwrap();
        let of = |h: &str| manager(spec.host(h).unwrap());
        assert_eq!((of("a").unwrap(), of("t").unwrap()), ("pacman", "zypper"));
        assert!(of("d").unwrap_err().to_string().contains("runs debian"));
        assert!(of("n").is_err());
    }
}
