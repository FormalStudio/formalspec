//! pacman on Aurora Silicon. Aurora replaces stock packages under another name (`mesa-aurora`
//! provides and conflicts with `mesa`), and `pacman -S mesa` still picks the stock one, which then
//! conflicts with what the Mac runs on. A declared stock name is Aurora's package here.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use anyhow::{Context, Result, bail};
use fspec_core::apply::Cx;
use fspec_core::aurora::{self, PACMAN_CONF, SUFFIX};
use fspec_core::resource::Distro;
use fspec_core::runner::Cmd;

use crate::family::Family;
use crate::pkgs::live_versions;

pub(crate) fn here(cx: &Cx) -> bool {
    cx.facts.is_aurora()
}

fn conf(cx: &Cx) -> Result<String> {
    let path = cx.paths.system(PACMAN_CONF);
    fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))
}

/// Refuses a `pacman.conf` an upgrade could swap Aurora's packages under. Read again right before
/// an install, since the files phase runs first and a `file` can have written it.
pub(crate) fn check_conf(cx: &Cx) -> Result<()> {
    aurora::check_conf(&conf(cx)?)
}

pub(crate) fn check(cx: &Cx, d: &Distro) -> Result<()> {
    check_conf(cx)?;
    if !d.kernel_args.is_empty() {
        bail!(
            "distro: kernel_args are not for Aurora Silicon, whose kernel command line is built into the image its \
             boot tools write to the ESP. Add the option to GRUB_CMDLINE_LINUX_DEFAULT in a file under \
             /etc/default/grub.d and run `aurora-limine-update` (Limine), or `grub-mkconfig -o /boot/grub/grub.cfg` \
             (GRUB)"
        );
    }
    d.packages.iter().try_for_each(|n| aurora::check_name(n))?;
    let negated: Vec<String> = d.packages.iter().filter_map(|n| n.strip_prefix('!')).map(str::to_string).collect();
    let installed = live_versions(cx, Family::Pacman, &negated)?;
    if installed.is_empty() {
        return Ok(());
    }
    let ours = repo_names(cx)?;
    match installed.keys().find(|n| ours.contains(*n)) {
        Some(name) => bail!("`!{name}` would remove a package of Aurora's repo, which fspec never does; leave it out"),
        None => Ok(()),
    }
}

/// `installed` without what fspec never removes here: a name that left the spec is only no longer
/// declared when Aurora ships it, since the desktop and the drivers this Mac runs on come from there.
pub(crate) fn removable(cx: &Cx, installed: Vec<String>) -> Result<Vec<String>> {
    if !here(cx) || installed.is_empty() {
        return Ok(installed);
    }
    let ours = repo_names(cx)?;
    let (kept, gone): (Vec<_>, Vec<_>) = installed.into_iter().partition(|n| aurora::protected(n) || ours.contains(n));
    for name in kept {
        match aurora::protected(&name) {
            true => eprintln!("fspec: keeping {name}: this Mac boots, updates or protects its speakers with it"),
            false => eprintln!("fspec: keeping {name}: it is from Aurora's repo; `pacman -Rs {name}` removes it"),
        }
    }
    Ok(gone)
}

/// Every package name in Aurora's repos. Without that list a stock name would replace Aurora's
/// build, so a query that fails is an error.
fn repo_names(cx: &Cx) -> Result<BTreeSet<String>> {
    let out = cx.runner.check(&Cmd::new("pacman").arg("-Slq").args(aurora::repos(&conf(cx)?)))?;
    Ok(out.stdout.split_whitespace().map(str::to_string).collect())
}

/// The names of `missing` that one of Aurora's installed packages provides, each with that
/// package's version. Another package providing a name (`tuned-ppd`) does not count.
pub(crate) fn stand_ins(cx: &Cx, missing: &[String]) -> Result<BTreeMap<String, String>> {
    let mut found = BTreeMap::new();
    let mut ours = None;
    for name in missing {
        let out = cx.runner.run(&Cmd::new("pacman").arg("-Q").arg(name))?;
        let mut words = out.stdout.split_whitespace();
        let (0, Some(by), Some(version)) = (out.status, words.next(), words.next()) else { continue };
        if by == name {
            continue;
        }
        let ours: &BTreeSet<String> = match &ours {
            Some(names) => names,
            None => ours.insert(repo_names(cx)?),
        };
        if ours.contains(by) {
            found.insert(name.clone(), version.to_string());
        }
    }
    Ok(found)
}

/// `names` as pacman should install them: without those Aurora's packages already provide, and
/// Aurora's build of a name that has one.
pub(crate) fn targets(cx: &Cx, names: &[String]) -> Result<Vec<String>> {
    let provided = stand_ins(cx, names)?;
    let names: Vec<&String> = names.iter().filter(|n| !provided.contains_key(*n)).collect();
    if names.is_empty() {
        return Ok(vec![]);
    }
    let ours = repo_names(cx)?;
    Ok(names
        .into_iter()
        .map(|n| match format!("{n}{SUFFIX}") {
            build if !ours.contains(n) && ours.contains(&build) => build,
            _ => n.clone(),
        })
        .collect())
}

/// Fails before anything changes when installing `names` would pull in another platform's kernel
/// or boot chain as a dependency. A dry run pacman itself cannot finish says nothing here: the
/// install reports that.
pub(crate) fn check_adds(cx: &Cx, names: &[String]) -> Result<()> {
    let names = targets(cx, names)?;
    if names.is_empty() {
        return Ok(());
    }
    let out = cx.runner.run(&Cmd::new("pacman").args(["-Sp", "--needed", "--print-format", "%n"]).args(&names))?;
    if out.status != 0 {
        return Ok(());
    }
    if let Some(name) = out.stdout.split_whitespace().find(|n| aurora::foreign(n)) {
        bail!("installing {} would pull in {name}, another platform's kernel or boot chain", names.join(" "));
    }
    Ok(())
}
