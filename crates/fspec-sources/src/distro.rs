//! Pins for `dnf`, `pacman`, `apt` and `xbps` packages: the exact package file per platform.
//! The machine running `fspec update` asks its own package manager when it is the right distro
//! and arch. Otherwise Arch, CachyOS and Void repo metadata is read over HTTP; Fedora and Debian
//! have no metadata simple enough to parse here, so those platforms stay name-only.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Cursor, Read};

use anyhow::{Context, Result, anyhow, bail};
use fspec_core::fetch::is_not_found;
use fspec_core::lock::{Artifact, LockedPkg};
use fspec_core::resource::{DistroPkgs, Host, Source, System};
use fspec_core::runner::Cmd;

use crate::Cx;
use crate::hash::{sri, sri_from_digest};

const ARCH_MIRROR: &str = "https://geo.mirror.pkgbuild.com";
const ARCH_REPOS: [&str; 2] = ["core", "extra"];
const VOID_MIRROR: &str = "https://repo-default.voidlinux.org/current";

/// The pacman repos a host installs from: Arch's, or CachyOS's or Aurora's ahead of them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PacmanRepos {
    #[default]
    Arch,
    Cachyos {
        march: Option<String>,
    },
    /// Arch Linux ARM's with Aurora's ahead of them.
    Aurora,
}

impl PacmanRepos {
    pub fn of(host: &Host) -> PacmanRepos {
        match &host.system {
            _ if host.is_aurora() => PacmanRepos::Aurora,
            Some(System::Distro(d)) if d.distro == "cachyos" => PacmanRepos::Cachyos { march: d.march.clone() },
            _ => PacmanRepos::Arch,
        }
    }

    fn distro(&self) -> &'static str {
        match self {
            PacmanRepos::Arch => "arch",
            PacmanRepos::Cachyos { .. } => "cachyos",
            PacmanRepos::Aurora => fspec_core::aurora::OS_ID,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Family {
    Dnf,
    Pacman,
    Apt,
    Xbps,
}

impl Family {
    fn of(source: &Source) -> Option<(Family, &DistroPkgs)> {
        match source {
            Source::Dnf(d) => Some((Family::Dnf, d)),
            Source::Pacman(d) => Some((Family::Pacman, d)),
            Source::Apt(d) => Some((Family::Apt, d)),
            Source::Xbps(d) => Some((Family::Xbps, d)),
            _ => None,
        }
    }

    fn runs_on(self, distro: &str, repos: &PacmanRepos) -> bool {
        match self {
            Family::Dnf => distro == "fedora",
            Family::Pacman => distro == repos.distro(),
            Family::Apt => matches!(distro, "debian" | "ubuntu"),
            Family::Xbps => distro == "void",
        }
    }
}

/// One repo package: its version, file URL and hash when the source already knows it.
struct Found {
    version: String,
    url: String,
    /// `sha256-<base64>`; the file is downloaded and hashed when the source has none.
    hash: Option<String>,
}

pub fn resolve(
    source: &Source,
    name: &str,
    platforms: &[String],
    repos: &PacmanRepos,
    cx: &Cx,
    out: &mut LockedPkg,
) -> Result<()> {
    let Some((fam, d)) = Family::of(source) else { bail!("{source} is not a distro source") };
    let names = if d.names.is_empty() { vec![name.to_string()] } else { d.names.clone() };
    if (fam, repos) == (Family::Pacman, &PacmanRepos::Aurora) {
        return aurora_names(&names, cx);
    }
    // The lock holds one artifact per package, so a multi-name package installs by name.
    let [pkg] = names.as_slice() else { return Ok(()) };
    for platform in platforms {
        let Some((arch, "linux")) = platform.split_once('-') else { continue };
        let found = if cx.local.0 == *platform && fam.runs_on(&cx.local.1, repos) {
            Some(query(fam, pkg, cx)?)
        } else {
            match (fam, repos) {
                (Family::Pacman, PacmanRepos::Arch) => arch_db(pkg, arch, cx)?,
                (Family::Pacman, PacmanRepos::Cachyos { march }) => cachyos_db(pkg, arch, march.as_deref(), cx)?,
                (Family::Pacman, PacmanRepos::Aurora) => None,
                (Family::Xbps, _) => void_index(pkg, arch, cx)?,
                (Family::Dnf | Family::Apt, _) => None,
            }
        };
        let Some(f) = found else { continue };
        let hash = match f.hash {
            Some(h) => h,
            None => sri(&cx.fetch.get(&f.url)?),
        };
        out.version.get_or_insert(f.version);
        out.artifacts.insert(platform.clone(), Artifact { url: Some(f.url), hash: Some(hash), ..Default::default() });
    }
    Ok(())
}

fn query(fam: Family, name: &str, cx: &Cx) -> Result<Found> {
    match fam {
        Family::Dnf => dnf_query(name, cx),
        Family::Pacman => pacman_query(name, cx),
        Family::Apt => apt_query(name, cx),
        Family::Xbps => xbps_query(name, cx),
    }
}

fn dnf_query(name: &str, cx: &Cx) -> Result<Found> {
    let o = cx.runner.check(&Cmd::new("dnf").args(["repoquery", "--latest-limit=1", "--location"]).arg(name))?;
    let url = o
        .stdout
        .lines()
        .map(str::trim)
        .rfind(|l| l.ends_with(".rpm"))
        .ok_or_else(|| anyhow!("`dnf repoquery --location {name}` printed no .rpm URL"))?;
    let file = url.rsplit('/').next().unwrap_or(url).trim_end_matches(".rpm");
    let nevr = file.rsplit_once('.').map_or(file, |(n, _arch)| n);
    let version = nevr.strip_prefix(&format!("{name}-")).unwrap_or(nevr);
    Ok(Found { version: version.into(), url: url.into(), hash: None })
}

fn pacman_query(name: &str, cx: &Cx) -> Result<Found> {
    let o = cx.runner.check(&Cmd::new("pacman").args(["-Sddp", "--print-format", "%n|%v|%l"]).arg(name))?;
    o.stdout
        .lines()
        .filter_map(|l| l.trim().splitn(3, '|').collect::<Vec<_>>().try_into().ok())
        .find_map(|[n, v, url]: [&str; 3]| {
            (n == name).then(|| Found { version: v.into(), url: url.into(), hash: None })
        })
        .ok_or_else(|| anyhow!("`pacman -Sddp {name}` printed no package line"))
}

/// `'URI' filename size SHA256:hex`, the format of `apt-get download --print-uris`.
fn apt_query(name: &str, cx: &Cx) -> Result<Found> {
    let o = cx.runner.check(&Cmd::new("apt-get").args(["download", "--print-uris"]).arg(name))?;
    let line = o
        .stdout
        .lines()
        .find(|l| l.starts_with('\''))
        .ok_or_else(|| anyhow!("`apt-get download --print-uris {name}` printed no URI"))?;
    let mut parts = line.split_whitespace();
    let url = parts.next().unwrap_or_default().trim_matches('\'').to_string();
    let file = parts.next().unwrap_or_default();
    let hash =
        parts.find_map(|p| p.strip_prefix("SHA256:")).map(|h| sri_from_digest(&format!("sha256:{h}"))).transpose()?;
    let version =
        file.split('_').nth(1).ok_or_else(|| anyhow!("cannot read a version from {file}"))?.replace("%3a", ":");
    Ok(Found { version, url, hash })
}

/// `key: value` lines, the format of `xbps-query -R --property=a,b,c`.
fn xbps_query(name: &str, cx: &Cx) -> Result<Found> {
    let o = cx.runner.check(
        &Cmd::new("xbps-query").args(["-R", "--property=pkgver,architecture,repository,filename-sha256"]).arg(name),
    )?;
    let field =
        |key: &str| o.stdout.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix(':')).map(|v| v.trim().to_string());
    let missing = |k: &str| anyhow!("`xbps-query -R {name}` printed no {k}");
    let pkgver = field("pkgver").ok_or_else(|| missing("pkgver"))?;
    let arch = field("architecture").ok_or_else(|| missing("architecture"))?;
    let repo = field("repository").ok_or_else(|| missing("repository"))?;
    let hash = field("filename-sha256").map(|h| sri_from_digest(&format!("sha256:{h}"))).transpose()?;
    let version = pkgver.strip_prefix(&format!("{name}-")).unwrap_or(&pkgver).to_string();
    Ok(Found { url: format!("{}/{pkgver}.{arch}.xbps", repo.trim_end_matches('/')), version, hash })
}

/// Unwraps gzip or zstd; anything else is returned as is.
fn decompress(bytes: Vec<u8>) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    if bytes.starts_with(&[0x1f, 0x8b]) {
        flate2::read::GzDecoder::new(&bytes[..]).read_to_end(&mut out).context("unpacking gzip")?;
    } else if bytes.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        let mut dec =
            ruzstd::decoding::StreamingDecoder::new(&bytes[..]).map_err(|e| anyhow!("unpacking zstd: {e}"))?;
        dec.read_to_end(&mut out).context("unpacking zstd")?;
    } else {
        return Ok(bytes);
    }
    Ok(out)
}

/// Files of a tarball by path, for the entries `keep` accepts.
fn tar_files(bytes: Vec<u8>, keep: impl Fn(&str) -> bool) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut files = BTreeMap::new();
    let mut archive = tar::Archive::new(Cursor::new(decompress(bytes)?));
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.to_string_lossy().trim_start_matches("./").to_string();
        if keep(&path) {
            let mut body = Vec::new();
            entry.read_to_end(&mut body)?;
            files.insert(path, body);
        }
    }
    Ok(files)
}

/// Official mirrors carry x86_64 only; Arch Linux ARM has its own mirrors and keys.
fn arch_repos() -> Vec<(String, &'static str)> {
    ARCH_REPOS.iter().map(|r| (format!("{ARCH_MIRROR}/{r}/os/x86_64"), *r)).collect()
}

/// The package in Arch's repos.
fn arch_db(name: &str, arch: &str, cx: &Cx) -> Result<Option<Found>> {
    if arch != "x86_64" {
        return Ok(None);
    }
    match pacman_db(name, &arch_repos(), cx)? {
        Some(f) => Ok(Some(f)),
        None => bail!("{name} is in neither the core nor the extra repo of {ARCH_MIRROR}"),
    }
}

/// The package in the first of a `cachyos()` host's repos that has it, in `pacman.conf`'s order:
/// CachyOS's builds of a package win over Arch's.
fn cachyos_db(name: &str, arch: &str, march: Option<&str>, cx: &Cx) -> Result<Option<Found>> {
    if arch != "x86_64" {
        return Ok(None);
    }
    let all = fspec_core::cachyos::repos(march);
    let repos: Vec<(String, &str)> = all
        .iter()
        .map(|r| match &r.dir {
            Some(dir) => (format!("{}/{dir}", fspec_core::cachyos::MIRROR), r.name.as_str()),
            None => (format!("{ARCH_MIRROR}/{}/os/{arch}", r.name), r.name.as_str()),
        })
        .collect();
    match pacman_db(name, &repos, cx)? {
        Some(f) => Ok(Some(f)),
        None => {
            let names: Vec<&str> = repos.iter().map(|(_, r)| *r).collect();
            bail!("{name} is in none of the repos of a cachyos() host: {}", names.join(", "))
        }
    }
}

/// Checks that each name is a package, a provided name or a group in one of an Aurora host's repos.
/// They lock by name only: the mirrors keep just the newest file, and installing one locked file
/// into a system the next `pacman -Syu` has moved on from is a partial upgrade.
fn aurora_names(names: &[String], cx: &Cx) -> Result<()> {
    let repos = fspec_core::aurora::REPOS;
    let index = cx.aurora.get_or_init(|| {
        let mut known = BTreeSet::new();
        for (repo, dir) in repos {
            known.extend(repo_names(&format!("{dir}/{repo}.db"), cx).map_err(|e| format!("{e:#}"))?);
        }
        Ok(known)
    });
    let known = index.as_ref().map_err(|e| anyhow!("reading Aurora's repos: {e}"))?;
    match names.iter().find(|n| !known.contains(n.trim_start_matches('!'))) {
        None => Ok(()),
        Some(n) => bail!(
            "{n} is in none of the repos of an Aurora host: {}. {}",
            repos.map(|(r, _)| r).join(", "),
            elsewhere(n, cx)
        ),
    }
}

/// What to declare for a package pacman has no ARM build of. fspec builds nothing from the AUR: a
/// PKGBUILD is a stranger's script, and makepkg installs what it built as root. An x86_64 package
/// is no way out either, since its dependencies are in neither this system nor FEX's root image.
fn elsewhere(name: &str, cx: &Cx) -> String {
    const X86: &str = "declare its own release with github(...) or url(...), an AppImage or a self-contained archive, \
                       whose x86_64 build runs under FEX";
    let srcinfo = format!("https://aur.archlinux.org/cgit/aur.git/plain/.SRCINFO?h={name}");
    match cx.fetch.get(&srcinfo) {
        Ok(body) => {
            let text = String::from_utf8_lossy(&body);
            let arches: Vec<&str> = text.lines().filter_map(|l| l.trim().strip_prefix("arch = ")).collect();
            if arches.iter().any(|a| matches!(*a, "any" | "aarch64")) {
                "The AUR builds it for ARM, which fspec does not do as root from an unreviewed PKGBUILD: declare \
                     the upstream it packages with github(...), url(...) or git(...), or build it with makepkg \
                     yourself and leave it out here"
                    .into()
            } else {
                format!("The AUR has it for {} only, against libraries FEX has no copy of: {X86}", arches.join(", "))
            }
        }
        Err(e) if is_not_found(&e) => match pacman_db(name, &arch_repos(), cx) {
            Ok(Some(_)) => format!("Arch has it for x86_64 only, against libraries FEX has no copy of: {X86}"),
            Ok(None) => "Neither Arch nor the AUR has a package of that name".into(),
            Err(e) => format!("Arch's own repos could not be read: {e:#}"),
        },
        Err(e) => format!("The AUR could not be read: {e:#}"),
    }
}

/// Every name pacman resolves from the sync database at `url`: packages, what they provide, and
/// groups.
fn repo_names(url: &str, cx: &Cx) -> Result<BTreeSet<String>> {
    let descs = tar_files(cx.fetch.get(url)?, |p| p.ends_with("/desc")).with_context(|| format!("reading {url}"))?;
    let mut names = BTreeSet::new();
    for body in descs.values() {
        let text = String::from_utf8_lossy(body);
        let mut key = "";
        for line in text.lines().map(str::trim) {
            match line.strip_prefix('%').and_then(|l| l.strip_suffix('%')) {
                Some(k) => key = k,
                None if line.is_empty() => key = "",
                None if matches!(key, "NAME" | "PROVIDES" | "GROUPS") => {
                    names.insert(line.split(['=', '<', '>']).next().unwrap_or(line).to_string());
                }
                None => {}
            }
        }
    }
    Ok(names)
}

/// The package in the first of `repos` (directory, repo name) whose sync database lists it: one
/// `<name>-<version>/desc` per package.
fn pacman_db(name: &str, repos: &[(String, &str)], cx: &Cx) -> Result<Option<Found>> {
    for (dir, repo) in repos {
        let url = format!("{dir}/{repo}.db");
        let descs =
            tar_files(cx.fetch.get(&url)?, |p| p.ends_with("/desc")).with_context(|| format!("reading {url}"))?;
        for body in descs.values() {
            let desc = pacman_desc(&String::from_utf8_lossy(body));
            let get = |k: &str| desc.get(k).map(String::as_str);
            if get("NAME") != Some(name) {
                continue;
            }
            let (Some(version), Some(file), Some(sha)) = (get("VERSION"), get("FILENAME"), get("SHA256SUM")) else {
                bail!("{url} lists {name} without a version, file name or checksum");
            };
            let hash = Some(sri_from_digest(&format!("sha256:{sha}"))?);
            return Ok(Some(Found { version: version.into(), url: format!("{dir}/{file}"), hash }));
        }
    }
    Ok(None)
}

/// `%KEY%` headers followed by their first value line.
fn pacman_desc(text: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let mut lines = text.lines();
    while let Some(l) = lines.next() {
        if let Some(key) = l.strip_prefix('%').and_then(|l| l.strip_suffix('%'))
            && let Some(v) = lines.next()
        {
            map.insert(key.into(), v.trim().into());
        }
    }
    map
}

/// `<arch>-repodata`: a tarball whose `index.plist` maps package names to `pkgver` and
/// `filename-sha256`.
fn void_index(name: &str, arch: &str, cx: &Cx) -> Result<Option<Found>> {
    let dir = if arch == "x86_64" { VOID_MIRROR.to_string() } else { format!("{VOID_MIRROR}/{arch}") };
    let url = format!("{dir}/{arch}-repodata");
    let mut files = tar_files(cx.fetch.get(&url)?, |p| p == "index.plist").with_context(|| format!("reading {url}"))?;
    let index = files.remove("index.plist").ok_or_else(|| anyhow!("{url} holds no index.plist"))?;
    let index = plist::Value::from_reader(Cursor::new(index)).with_context(|| format!("parsing {url}"))?;
    let entry = index
        .as_dictionary()
        .and_then(|d| d.get(name))
        .and_then(plist::Value::as_dictionary)
        .ok_or_else(|| anyhow!("{name} is not in {url}"))?;
    let text = |k: &str| entry.get(k).and_then(plist::Value::as_string);
    let (Some(pkgver), Some(sha)) = (text("pkgver"), text("filename-sha256")) else {
        bail!("{url} lists {name} without pkgver or filename-sha256");
    };
    let pkg_arch = text("architecture").unwrap_or(arch);
    let version = pkgver.strip_prefix(&format!("{name}-")).unwrap_or(pkgver);
    let hash = Some(sri_from_digest(&format!("sha256:{sha}"))?);
    Ok(Some(Found { version: version.into(), url: format!("{dir}/{pkgver}.{pkg_arch}.xbps"), hash }))
}
