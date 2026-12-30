//! Pins for `aur(...)` packages: the newest commit of the package's repository in the AUR and of
//! every other one it needs from there, with a hash of their files. A PKGBUILD is a stranger's
//! script, so nothing here runs one: what a build needs is read from the `.SRCINFO` beside it.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use fspec_core::alpm::Dep;
use fspec_core::fetch::git;
use fspec_core::lock::{Artifact, CACHYOS, LockedAur, LockedPkg};
use fspec_core::resource::check_aur_name;
use fspec_core::runner::Cmd;
use fspec_store::aur::{AUR, Srcinfo, Tree, fetch};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::distro::PacmanRepos;
use crate::{Cx, distro};

/// One package base as it will be built, with its files. Hosts whose repos differ can each build a
/// base in their own way.
#[derive(Clone, Debug)]
pub struct Build {
    pub locked: LockedAur,
    pub tree: Arc<Tree>,
    /// The other bases that need it, empty for the package asked for.
    pub needed_by: Vec<String>,
    /// The hosts that build it like this, as the lock's artifact keys.
    pub on: Vec<String>,
}

impl Build {
    fn same(&self, other: &Build) -> bool {
        let of =
            |b: &Build| (b.locked.base.clone(), b.locked.rev.clone(), b.locked.hash.clone(), b.locked.needs.clone());
        of(self) == of(other)
    }

    fn merge(&mut self, other: Build) {
        let add = |all: &mut Vec<String>, more: Vec<String>| {
            all.extend(more);
            all.sort();
            all.dedup();
        };
        add(&mut self.locked.names, other.locked.names);
        add(&mut self.needed_by, other.needed_by);
        add(&mut self.on, other.on);
    }
}

pub(crate) fn resolve(
    name: &str,
    platforms: &[String],
    repos: &PacmanRepos,
    cx: &Cx,
    out: &mut LockedPkg,
) -> Result<()> {
    check_aur_name(name)?;
    for platform in platforms {
        let Some((arch, "linux")) = platform.split_once('-') else { continue };
        let key = key(platform, repos);
        let mut builds = plan(name, arch, repos, cx)?;
        builds.iter_mut().for_each(|b| b.on.push(key.clone()));
        let own = &builds.last().context("a plan ends with the package itself")?.locked;
        let base = own.base.clone();
        out.version = Some(own.version.clone());
        out.rev = Some(own.rev.clone());
        let aur = builds.iter().map(|b| b.locked.clone()).collect();
        out.artifacts.insert(key, Artifact { aur, ..Default::default() });
        let mut seen = cx.aur_builds.lock().unwrap();
        let seen = seen.entry((out.name.clone(), out.source.clone())).or_default();
        for build in builds {
            match seen.iter_mut().find(|b| b.same(&build)) {
                Some(b) => b.merge(build),
                None => seen.push(build),
            }
        }
        // The package itself stays last, also behind what only a later host needs.
        seen.sort_by_key(|b| b.locked.base == base);
    }
    if out.artifacts.is_empty() {
        bail!("no Linux host declares it");
    }
    Ok(())
}

/// Where the lock keeps the build for hosts of `platform` with these repos: what one has in its
/// repos another builds.
pub(crate) fn key(platform: &str, repos: &PacmanRepos) -> String {
    match repos {
        PacmanRepos::Cachyos { .. } => CACHYOS.to_string(),
        _ => platform.to_string(),
    }
}

/// Asks whoever runs the update about what would be built: the builds, and whether the lock holds
/// the files of every one already.
pub type Ask<'a> = &'a (dyn Fn(&[Build], bool) -> Result<()> + Sync);

/// The error for a package that [`Cx::with_aur_pins`] has no commit of.
pub const NOT_REVIEWED: &str = "it was not in the review";

/// Names what someone read before the package `name` of `source` is built: what `builds` run, to the
/// last byte, what each takes from the distribution for it, which hosts build it, and what the lock
/// had of the package `before`.
pub fn review_id(name: &str, source: &str, before: Option<&LockedPkg>, builds: &[Build]) -> Result<String> {
    let builds: Vec<_> = builds.iter().map(|b| (&b.locked, &b.on)).collect();
    let all = serde_json::to_vec(&(name, source, before, builds))?;
    let hex: String = Sha256::digest(all).iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("sha256-{hex}"))
}

/// Fails unless every file `new` would build is in `before` or was agreed to.
pub(crate) fn approved(before: Option<&LockedPkg>, new: &LockedPkg, cx: &Cx) -> Result<()> {
    let Some(builds) = cx.aur_builds.lock().unwrap().remove(&(new.name.clone(), new.source.clone())) else {
        return Ok(());
    };
    let known = |b: &Build| {
        let mut held = before.iter().flat_map(|p| p.artifacts.values()).flat_map(|a| &a.aur);
        held.any(|l| l.base == b.locked.base && l.rev == b.locked.rev && l.hash == b.locked.hash)
    };
    let known = builds.iter().all(known);
    match cx.aur_ask {
        Some(ask) => ask(&builds, known),
        None if known => Ok(()),
        None => bail!("{} builds from the AUR, and nobody read its files; `fspec app review` shows them", new.name),
    }
}

struct Node {
    rev: String,
    tree: Arc<Tree>,
    info: Srcinfo,
    names: BTreeSet<String>,
    /// From the distribution's repos, as the PKGBUILD writes them: names with versions.
    needs: BTreeSet<String>,
    /// Other bases that have to be installed first.
    after: BTreeSet<String>,
}

impl Node {
    /// Whether its `package` is enough for the dependency `dep`.
    fn answers(&self, package: &str, dep: &str, arch: &str) -> Result<bool> {
        let wanted = Dep::parse(dep);
        let provides = self.info.provides(package, arch);
        let provided = provides.iter().map(|p| Dep::parse(p)).any(|p| wanted.met_by(p.name, p.wants.map(|(_, v)| v)));
        Ok(provided || wanted.met_by(package, Some(&self.info.version()?)))
    }
}

/// Every base `name` needs from the AUR, in build order, itself last.
fn plan(name: &str, arch: &str, repos: &PacmanRepos, cx: &Cx) -> Result<Vec<Build>> {
    let in_repos = distro::Index::of(repos, arch, cx)?;
    let mut nodes: BTreeMap<String, Node> = BTreeMap::new();
    let mut root = String::new();
    let mut queue: VecDeque<(String, Option<String>)> = VecDeque::from([(name.to_string(), None)]);
    while let Some((dep, by)) = queue.pop_front() {
        if let Some(by) = &by
            && in_repos.has(&dep, cx)?
        {
            nodes.get_mut(by).context("a need has its base")?.needs.insert(dep);
            continue;
        }
        let mut planned = None;
        for (base, n) in &nodes {
            for package in &n.names {
                if n.answers(package, &dep, arch)? {
                    planned = Some((base.clone(), package.clone()));
                }
            }
        }
        let (base, package) = match planned {
            Some(found) => found,
            None => look_up(Dep::parse(&dep).name, by.is_some(), cx).with_context(|| match &by {
                Some(by) => format!("{by} needs {dep}"),
                None => format!("looking up {dep} in the AUR"),
            })?,
        };
        if let Some(by) = &by {
            if *by != base {
                nodes.get_mut(by).context("a need has its base")?.after.insert(base.clone());
            }
        } else {
            root = base.clone();
        }
        if !nodes.contains_key(&base) {
            let node = read(&base, arch, cx).with_context(|| format!("{base} in the AUR"))?;
            queue.extend(node.info.build_needs(arch).into_iter().map(|d| (d, Some(base.clone()))));
            nodes.insert(base.clone(), node);
        }
        let node = nodes.get_mut(&base).context("just added")?;
        if !node.info.packages.contains_key(&package) {
            bail!("the AUR's {base} at {} builds no {package}", node.rev);
        }
        if let Some(by) = &by
            && !node.answers(&package, &dep, arch)?
        {
            bail!("{by} needs {dep}, and the AUR's {package} is {}", node.info.version()?);
        }
        if node.names.insert(package.clone()) {
            let needs = node.info.run_needs(&package, arch);
            queue.extend(needs.into_iter().map(|d| (d, Some(base.clone()))));
        }
    }
    let mut order = Vec::new();
    sort(&root, &nodes, &mut Vec::new(), &mut order)?;
    order
        .into_iter()
        .map(|base| {
            let n = &nodes[&base];
            let needed_by = nodes.iter().filter(|(_, o)| o.after.contains(&base)).map(|(b, _)| b.clone()).collect();
            let locked = LockedAur {
                names: n.names.iter().cloned().collect(),
                version: n.info.version()?,
                rev: n.rev.clone(),
                hash: n.tree.hash(),
                needs: n.needs.iter().cloned().collect(),
                base,
            };
            Ok(Build { locked, tree: n.tree.clone(), needed_by, on: vec![] })
        })
        .collect()
}

fn sort(base: &str, nodes: &BTreeMap<String, Node>, path: &mut Vec<String>, order: &mut Vec<String>) -> Result<()> {
    if order.iter().any(|b| b == base) {
        return Ok(());
    }
    if path.iter().any(|b| b == base) {
        path.push(base.into());
        bail!("these AUR packages need each other, so none can be built first: {}", path.join(" -> "));
    }
    path.push(base.into());
    for first in &nodes[base].after {
        sort(first, nodes, path, order)?;
    }
    path.pop();
    order.push(base.into());
    Ok(())
}

/// The base and the package that `dep` names, or that alone provides it.
fn look_up(dep: &str, provided: bool, cx: &Cx) -> Result<(String, String)> {
    check_aur_name(dep)?;
    let word = dep.replace('+', "%2B").replace('@', "%40");
    let found = rpc(&format!("info?arg%5B%5D={word}"), cx)?;
    if let Some(p) = found.iter().find(|(_, name)| name == dep) {
        return Ok(p.clone());
    }
    if !provided {
        bail!("the AUR has no package {dep}");
    }
    match rpc(&format!("search/{word}?by=provides"), cx)?.as_slice() {
        [] => bail!("neither the distribution's repos nor the AUR has it"),
        [one] => Ok(one.clone()),
        many => {
            let names: Vec<&str> = many.iter().map(|(_, n)| n.as_str()).collect();
            bail!("several AUR packages provide it ({}); declare the one to use first", names.join(", "))
        }
    }
}

fn rpc(query: &str, cx: &Cx) -> Result<Vec<(String, String)>> {
    let url = format!("{AUR}/rpc/v5/{query}");
    let doc = cx.fetch.get_json(&url)?;
    if doc["type"] == "error" {
        bail!("{url}: {}", doc["error"].as_str().unwrap_or("an error without a reason"));
    }
    let results = doc["results"].as_array().ok_or_else(|| anyhow!("{url} has no results"))?;
    let text = |r: &Value, key: &str| r[key].as_str().map(str::to_string);
    let mut found = Vec::new();
    for r in results {
        let (Some(base), Some(name)) = (text(r, "PackageBase"), text(r, "Name")) else {
            bail!("{url} names a package without its base")
        };
        check_aur_name(&base)?;
        check_aur_name(&name)?;
        found.push((base, name));
    }
    Ok(found)
}

fn head(base: &str, cx: &Cx) -> Result<String> {
    if let Some(rev) = cx.aur_heads.lock().unwrap().get(base) {
        return Ok(rev.clone());
    }
    let url = format!("{AUR}/{base}.git");
    let out = git(cx.runner, &url, Cmd::new("git").args(["ls-remote", &url, "HEAD"]))?.stdout;
    let rev = out.split_whitespace().next().with_context(|| format!("`git ls-remote {url} HEAD` found no commit"))?;
    cx.aur_heads.lock().unwrap().insert(base.into(), rev.into());
    Ok(rev.into())
}

fn read(base: &str, arch: &str, cx: &Cx) -> Result<Node> {
    let rev = match &cx.aur_pins {
        Some(pins) => pins.get(base).cloned().context(NOT_REVIEWED)?,
        None => head(base, cx)?,
    };
    let tree = Arc::new(fetch(cx.fetch, &rev)?);
    let info = tree.srcinfo()?;
    tree.check_scripts()?;
    if info.base != base {
        bail!("its .SRCINFO is of {}", info.base);
    }
    if !info.builds_for(arch) {
        bail!("it does not build for {arch}");
    }
    Ok(Node { rev, tree, info, names: BTreeSet::new(), needs: BTreeSet::new(), after: BTreeSet::new() })
}
