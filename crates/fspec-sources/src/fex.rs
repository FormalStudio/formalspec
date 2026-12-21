//! Which build of a package an Aurora Silicon host runs: its ARM one, else its x86_64 one under
//! FEX. Only a source that says it has no ARM build selects FEX. A failed request fails the
//! update of that package, whose old lock entry then stays.

use std::collections::BTreeMap;
use std::fmt;

use anyhow::{Context, Result, bail};
use fspec_core::fetch::is_not_found;
use fspec_core::lock::{Artifact, Lock, LockedPkg};
use fspec_core::resource::{Pkg, Source};
use fspec_core::{fex, lock};
use fspec_store::archive;
use fspec_store::fex::{Machine, classify, inputs};

use crate::github::{self, sibling};
use crate::{Cx, PacmanRepos, by_source};

const ARM: &str = "aarch64-linux";
const X86: &str = "x86_64-linux";

/// The source answered, and has nothing for this platform.
#[derive(Debug)]
pub(crate) struct NoBuild(pub String);

impl fmt::Display for NoBuild {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NoBuild {}

/// What [`classify`] judged: a download by hash, the commands its artifact names, and the package's
/// own choice among them.
pub(crate) type Read = (String, Vec<String>, Option<String>);

/// What earlier updates read from each artifact.
pub(crate) fn known(old: &Lock) -> BTreeMap<Read, Machine> {
    let artifacts = old.pkg.iter().flat_map(|p| p.artifacts.values());
    let read =
        |a: &Artifact| Some(((a.hash.clone()?, a.bins.clone(), a.elf_of.clone()), Machine::parse(a.elf.as_deref()?)?));
    artifacts.filter_map(read).collect()
}

/// Whether an Aurora host resolves `source` apart from the other hosts.
pub(crate) fn concerns(source: &Source) -> bool {
    fex::applies(source) || matches!(source, Source::Npm { .. })
}

/// `pkg` as its source has it for one platform, with the artifact taken out.
fn one(pkg: &Pkg, platform: &str, cutoff: Option<i64>, cx: &Cx, out: &LockedPkg) -> Result<(LockedPkg, Artifact)> {
    let mut l = LockedPkg { artifacts: BTreeMap::new(), ..out.clone() };
    by_source(pkg, &[platform.into()], cutoff, &PacmanRepos::Aurora, cx, &mut l)?;
    let artifact = l.artifacts.remove(platform).or_else(|| l.artifacts.remove("any"));
    Ok((l, artifact.context("the source gave no artifact")?))
}

/// [`by_source`] for an Aurora host.
pub(crate) fn resolve(pkg: &Pkg, cutoff: Option<i64>, cx: &Cx, out: &mut LockedPkg) -> Result<()> {
    if !fex::applies(&pkg.source) {
        if pkg.fex {
            bail!(
                "fex = True is for github, url, aqua, cargo and flatpak packages, whose upstream has an x86_64 build"
            );
        }
        by_source(pkg, &[ARM.into()], cutoff, &PacmanRepos::Aurora, cx, out)?;
        return match &pkg.source {
            Source::Npm { name } => npm(name, cx, out),
            _ => Ok(()),
        };
    }
    if let Source::Flatpak { id, .. } = &pkg.source {
        return flatpak(id.as_deref().unwrap_or(&pkg.name), pkg, cutoff, cx, out);
    }
    let parts = match pkg.fex {
        true => Parts::Arm(BTreeMap::new()),
        false => arm_parts(pkg, cx)?,
    };
    let mut answer = String::new();
    // The artifact a glob or url names is the same for both platforms.
    let mut named = None;
    if let (false, Parts::Arm(parts)) = (pkg.fex, &parts) {
        match one(pkg, ARM, cutoff, cx, out) {
            Ok((l, a)) if github::names_x86(file(&a)) => named = Some((l, a)),
            Ok((l, a)) => match machine(pkg, &a, cx)? {
                Machine::X86 => named = Some((l, a)),
                m => {
                    native(out, l, a, m, pkg, parts);
                    return Ok(());
                }
            },
            Err(e) => match e.downcast_ref::<NoBuild>() {
                Some(NoBuild(reason)) => answer = reason.clone(),
                None => return Err(e),
            },
        }
    }
    let (l, x86) = match named {
        Some(found) => found,
        None => one(pkg, X86, cutoff, cx, out).map_err(|e| match answer.is_empty() {
            true => e,
            false => e.context(format!("it has no ARM build ({answer}), and no x86_64 one")),
        })?,
    };
    if let (false, Parts::Arm(parts), Some(url)) = (pkg.fex, &parts, &x86.url)
        && let Some(arm) = arm_build(url, cx)?
    {
        let m = machine(pkg, &arm, cx)?;
        if m != Machine::X86 {
            out.version = l.version;
            out.artifacts.insert(fex::ARM_KEY.into(), Artifact { parts: parts.clone(), ..judged(arm, m, pkg) });
            return Ok(());
        }
    }
    let m = machine(pkg, &x86, cx)?;
    let why = match (&parts, m) {
        _ if pkg.fex && m != Machine::X86 => bail!("fex = True, but {} holds no x86_64 program", file(&x86)),
        _ if pkg.fex => ASKED.into(),
        (Parts::X86(part), Machine::Arm) => {
            bail!("{} is an ARM program, and its part {part} has only an x86_64 build", file(&x86))
        }
        (Parts::X86(part), _) => format!("its part {part} is x86_64, and has no ARM build"),
        (Parts::Arm(_), Machine::X86) => {
            format!("{} is x86_64, and {} has no ARM build of it", file(&x86), short(&pkg.source))
        }
        (Parts::Arm(parts), _) => {
            native(out, l, x86, m, pkg, parts);
            return Ok(());
        }
    };
    out.version = l.version;
    out.artifacts.insert(fex::KEY.into(), Artifact { fex: Some(why), ..judged(x86, m, pkg) });
    Ok(())
}

/// What the `parts` of a package allow: its ARM build, with the ones to swap, or only its x86_64
/// one, for a part that has no other.
enum Parts {
    Arm(BTreeMap<String, Artifact>),
    X86(String),
}

/// Looks up each part whose url names x86_64 for ARM. A program and its parts load into each other,
/// so all of them are ARM's or none is.
fn arm_parts(pkg: &Pkg, cx: &Cx) -> Result<Parts> {
    let mut found = BTreeMap::new();
    for (dest, part) in &pkg.parts {
        let Source::Url { url } = part else { continue };
        let names_x86 = arm_urls(url).next().is_some()
            || github::release_asset(url).is_some_and(|(_, _, name)| github::names_x86(name));
        if !names_x86 {
            continue;
        }
        match arm_build(url, cx).with_context(|| format!("part {dest}"))? {
            Some(arm) => found.insert(dest.clone(), arm),
            None => return Ok(Parts::X86(url.clone())),
        };
    }
    Ok(Parts::Arm(found))
}

const ASKED: &str = "the spec asks for it with fex = True";

/// A url is in the lock already, and would only repeat the file name.
fn short(source: &Source) -> String {
    match source {
        Source::Url { .. } => "its server".into(),
        s => s.to_string(),
    }
}

/// Locks the source's own artifact as the one to run here. A url's without a program is every
/// host's, as on any other platform, and one with ARM parts is this host's alone.
fn native(out: &mut LockedPkg, l: LockedPkg, a: Artifact, m: Machine, pkg: &Pkg, parts: &BTreeMap<String, Artifact>) {
    out.version = l.version;
    if !parts.is_empty() {
        out.artifacts.insert(fex::ARM_KEY.into(), Artifact { parts: parts.clone(), ..judged(a, m, pkg) });
    } else if matches!(pkg.source, Source::Url { .. }) && m == Machine::None {
        out.artifacts.insert("any".into(), a);
    } else {
        out.artifacts.insert(ARM.into(), judged(a, m, pkg));
    }
}

/// `a` with what [`machine`] read from it.
fn judged(a: Artifact, m: Machine, pkg: &Pkg) -> Artifact {
    Artifact { elf: Some(m.name().into()), elf_of: inputs(pkg), ..a }
}

fn file(a: &Artifact) -> &str {
    a.url.as_deref().and_then(|u| u.split(['?', '#']).next()?.rsplit('/').next()).unwrap_or_default()
}

/// Reads the artifact itself, once for each choice of commands from it.
fn machine(pkg: &Pkg, a: &Artifact, cx: &Cx) -> Result<Machine> {
    let (Some(url), Some(hash)) = (&a.url, &a.hash) else { bail!("the source gave no url and hash") };
    let read: Read = (hash.clone(), a.bins.clone(), inputs(pkg));
    if let Some(m) = cx.known.lock().unwrap().get(&read) {
        return Ok(*m);
    }
    let body = cx.fetch.get(url)?;
    archive::verify(&body, hash).with_context(|| format!("verifying {url}"))?;
    let scratch = lock::cache_dir().unwrap_or_else(std::env::temp_dir);
    let found = classify(&body, pkg, a, &scratch).with_context(|| format!("reading {url}"))?;
    let found = found.unwrap_or(if github::names_x86(file(a)) { Machine::X86 } else { Machine::None });
    cx.known.lock().unwrap().insert(read, found);
    Ok(found)
}

/// The same file for ARM as the x86_64 one at `url`: the asset of that GitHub release whose name
/// differs in the architecture only, or the url with the architecture spelled for ARM. None when
/// there is no such file, which a request that failed otherwise does not say.
fn arm_build(url: &str, cx: &Cx) -> Result<Option<Artifact>> {
    let unsure =
        |what: &str| format!("cannot tell whether {what} exists; fex = True takes the x86_64 build without asking");
    if let Some(release) = github::release_of(url, cx).with_context(|| unsure(&format!("an ARM build of {url}")))? {
        let name = url.rsplit('/').next().unwrap_or_default();
        return sibling(&release.assets, name).map(|a| github::artifact(a, cx)).transpose();
    }
    for candidate in arm_urls(url) {
        match cx.fetch.get(&candidate) {
            Ok(body) => {
                let hash = Some(archive::sri_sha256(&body));
                return Ok(Some(Artifact { url: Some(candidate), hash, ..Default::default() }));
            }
            Err(e) if is_not_found(&e) => {}
            Err(e) => return Err(e.context(unsure(&candidate))),
        }
    }
    Ok(None)
}

/// `url` with each spelling of x86_64 in its path replaced by one of ARM's. None when it has none.
fn arm_urls(url: &str) -> impl Iterator<Item = String> + use<> {
    let start = url.find("://").and_then(|i| Some(i + 3 + url[i + 3..].find('/')?)).unwrap_or(url.len());
    let (host, path) = url.split_at(start);
    let spelled = |arm: &dyn Fn(&str) -> &'static str| {
        let mut out = String::new();
        let mut rest = path;
        while let Some((at, x86)) = next_x86(rest) {
            out.push_str(&rest[..at]);
            out.push_str(arm(x86));
            rest = &rest[at + x86.len()..];
        }
        out + rest
    };
    let paired = spelled(&|x86| if x86.starts_with("x86") { "aarch64" } else { "arm64" });
    let mut all = vec![paired, spelled(&|_| "arm64"), spelled(&|_| "aarch64")];
    all.retain(|p| p != path);
    all.dedup();
    if all.len() == 3 && all[0] == all[2] {
        all.pop();
    }
    all.into_iter().map(|p| format!("{host}{p}")).collect::<Vec<_>>().into_iter()
}

/// The first x86_64 spelling in `s` that stands on its own: not the `x64` in `linux64`.
fn next_x86(s: &str) -> Option<(usize, &'static str)> {
    let alone = |at: usize, len: usize| {
        let edge = |c: Option<char>| c.is_none_or(|c| !c.is_ascii_alphanumeric());
        edge(s[..at].chars().next_back()) && edge(s[at + len..].chars().next())
    };
    let find = |w: &'static str| s.match_indices(w).map(|(at, _)| at).find(|at| alone(*at, w.len())).map(|at| (at, w));
    ["x86_64", "x86-64", "amd64", "x64"].into_iter().filter_map(find).min()
}

/// The ARM ref of an app, or its x86_64 one when Flathub (or its own remote) has no other.
fn flatpak(id: &str, pkg: &Pkg, cutoff: Option<i64>, cx: &Cx, out: &mut LockedPkg) -> Result<()> {
    let explicit = id.split('/').nth(1);
    let mut why = match (explicit, pkg.fex) {
        (Some("x86_64"), _) => Some("the spec names its x86_64 ref".to_string()),
        (_, true) => Some(ASKED.to_string()),
        _ => None,
    };
    if why.is_none() {
        match one(pkg, ARM, cutoff, cx, out) {
            Ok((l, a)) => {
                out.version = l.version;
                out.artifacts.insert(ARM.into(), a);
                return Ok(());
            }
            Err(e) if is_not_found(&e) && explicit.is_none() => why = Some("its remote has no aarch64 ref".into()),
            Err(e) => return Err(e),
        }
    }
    let (l, a) = one(pkg, X86, cutoff, cx, out)?;
    out.version = l.version;
    out.artifacts.insert(fex::KEY.into(), Artifact { fex: why, ..a });
    Ok(())
}

/// npm installs a package's `cpu` variants for the node that runs, which is an ARM one, and an
/// x86_64 addon does not load into it.
fn npm(name: &str, cx: &Cx, out: &LockedPkg) -> Result<()> {
    let version = out.version.as_deref().unwrap_or_default();
    let doc = cx.fetch.get_json(&format!("https://registry.npmjs.org/{name}"))?;
    let cpus: Vec<&str> = doc["versions"][version]["cpu"]
        .as_array()
        .map(|a| a.iter().filter_map(|c| c.as_str()).collect())
        .unwrap_or_default();
    let allows = cpus.iter().any(|c| matches!(*c, "arm64" | "any"));
    let only_bans = cpus.iter().all(|c| c.starts_with('!'));
    if cpus.contains(&"!arm64") || !(allows || only_bans) {
        bail!(
            "{name} {version} is for {} only; an npm package runs in this machine's ARM node, so declare the platform \
             tarball that holds the x86_64 program with url(...) instead",
            cpus.join(", ")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arm_spellings_of_a_url() {
        let urls = |u: &str| arm_urls(u).collect::<Vec<_>>();
        assert_eq!(
            urls("https://amd64.example/b/x64/tool-x86_64.tgz"),
            [
                "https://amd64.example/b/arm64/tool-aarch64.tgz",
                "https://amd64.example/b/arm64/tool-arm64.tgz",
                "https://amd64.example/b/aarch64/tool-aarch64.tgz"
            ]
        );
        assert_eq!(urls("https://e/t_amd64.deb"), ["https://e/t_arm64.deb", "https://e/t_aarch64.deb"]);
        assert_eq!(urls("https://e/t-x86_64"), ["https://e/t-aarch64", "https://e/t-arm64"]);
        assert!(urls("https://e/tool-linux64.zip").is_empty() && urls("https://e/font.zip").is_empty());
    }

    #[test]
    fn github_release_urls_split() {
        let url = "https://github.com/NixOS/nixfmt/releases/download/v1.5.0/nixfmt";
        assert_eq!(github::release_asset(url), Some(("NixOS/nixfmt", "v1.5.0", "nixfmt")));
        assert_eq!(github::release_asset("https://example/releases/download/v1/x"), None);
    }
}
