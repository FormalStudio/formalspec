//! Pins for `dnf`, `pacman`, `apt` and `xbps` packages: the exact package file per platform.
//! The machine running `fspec update` asks its own package manager when it is the right distro
//! and arch. Otherwise Arch, CachyOS and Void repo metadata is read over HTTP; Fedora and Debian
//! have no metadata simple enough to parse here, so those platforms stay name-only.

use std::collections::BTreeMap;
use std::io::{Cursor, Read};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use fspec_core::alpm::Dep;
use fspec_core::fetch::is_not_found;
use fspec_core::lock::{Artifact, Lock, LockedPkg};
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
    /// Arch Linux ARM's with Aurora's ahead of them: those of the publication one host is pinned to,
    /// or the newest where no host is meant.
    Aurora {
        publication: Option<String>,
    },
}

impl PacmanRepos {
    pub const AURORA: PacmanRepos = PacmanRepos::Aurora { publication: None };

    /// [`PacmanRepos::of`], with the publication `lock` pins an Aurora host to.
    pub fn pinned(host: &Host, lock: &Lock) -> PacmanRepos {
        match (PacmanRepos::of(host), lock.aurora.get(&host.name)) {
            (PacmanRepos::Aurora { .. }, Some(pin)) => PacmanRepos::Aurora { publication: Some(pin.snapshot.clone()) },
            (repos, _) => repos,
        }
    }

    pub fn of(host: &Host) -> PacmanRepos {
        match &host.system {
            _ if host.is_aurora() => PacmanRepos::AURORA,
            Some(System::Distro(d)) if d.distro == "cachyos" => PacmanRepos::Cachyos { march: d.march.clone() },
            _ => PacmanRepos::Arch,
        }
    }

    pub(crate) fn runs_here(&self, cx: &Cx) -> bool {
        cx.local.1 == self.distro()
    }

    fn distro(&self) -> &'static str {
        match self {
            PacmanRepos::Arch => "arch",
            PacmanRepos::Cachyos { .. } => "cachyos",
            PacmanRepos::Aurora { .. } => fspec_core::aurora::OS_ID,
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

/// What pacman resolves from a set of repos (packages, what they provide, and groups), each name
/// with the versions it comes at, or `None` where it has none.
pub(crate) type Offers = BTreeMap<String, Vec<Option<String>>>;

/// What a host's pacman repos have, for telling what a package of the AUR needs from them and what
/// from the AUR.
pub(crate) struct Index {
    offers: Arc<Offers>,
    /// This machine's pacman reads those repos, and more when the user enabled some.
    local: bool,
}

impl Index {
    pub(crate) fn of(repos: &PacmanRepos, arch: &str, cx: &Cx) -> Result<Index> {
        let urls = databases(repos, arch)?;
        // On an Aurora host pacman's own list can be of another publication than the pin.
        let local = !matches!(repos, PacmanRepos::Aurora { .. })
            && cx.local.0 == format!("{arch}-linux")
            && cx.local.1 == repos.distro();
        let key = urls.join(" ");
        if let Some(offers) = cx.repos.lock().unwrap().get(&key) {
            return Ok(Index { offers: offers.clone(), local });
        }
        let mut offers = Offers::new();
        for url in &urls {
            read_offers(url, cx, &mut offers)?;
        }
        let offers = Arc::new(offers);
        cx.repos.lock().unwrap().insert(key, offers.clone());
        Ok(Index { offers, local })
    }

    /// Whether they have something for the dependency `dep`, a name with or without a version.
    pub(crate) fn has(&self, dep: &str, cx: &Cx) -> Result<bool> {
        let wanted = Dep::parse(dep);
        let offers = self.offers.get(wanted.name).into_iter().flatten();
        if offers.into_iter().any(|version| wanted.met_by(wanted.name, version.as_deref())) {
            return Ok(true);
        }
        // A PKGBUILD's words, which pacman would take as an option.
        if !self.local || dep.starts_with('-') {
            return Ok(false);
        }
        let ask = Cmd::new("pacman").args(["-Sddp", "--print-format", "%n"]).arg(dep);
        Ok(cx.runner.run(&ask)?.status == 0)
    }
}

/// Where each repo of a host has its database, in `pacman.conf`'s order.
fn databases(repos: &PacmanRepos, arch: &str) -> Result<Vec<String>> {
    let dirs: Vec<(String, String)> = match (repos, arch) {
        (PacmanRepos::Aurora { publication }, _) => {
            let tag = publication.as_deref().context(
                "fspec.lock pins no Aurora publication for a host that declares it, so which packages it has is not \
                 known; run `fspec update`",
            )?;
            let others = fspec_core::aurora::REPOS.iter().filter(|(r, _)| *r != fspec_core::aurora::REPO);
            let others = others.map(|(r, dir)| format!("{dir}/{r}.db"));
            return Ok(std::iter::once(fspec_store::aurora::database_url(tag)).chain(others).collect());
        }
        (PacmanRepos::Arch, "x86_64") => arch_repos().into_iter().map(|(dir, r)| (dir, r.to_string())).collect(),
        (PacmanRepos::Cachyos { march }, "x86_64") => cachyos_repos(arch, march.as_deref()),
        _ => bail!("fspec knows no pacman repos for {arch} on this kind of host"),
    };
    Ok(dirs.into_iter().map(|(dir, repo)| format!("{dir}/{repo}.db")).collect())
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
    if fam == Family::Pacman && matches!(repos, PacmanRepos::Aurora { .. }) {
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
                (Family::Pacman, PacmanRepos::Aurora { .. }) => None,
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
    let pacman = cx.staged.get().map_or_else(|| Cmd::new("pacman"), |staged| staged.pacman());
    let o = cx.runner.check(&pacman.args(["-Sddp", "--print-format", "%n|%v|%r|%l"]).arg(name))?;
    let [_, version, repo, url] = o
        .stdout
        .lines()
        .filter_map(|l| <[&str; 4]>::try_from(l.trim().splitn(4, '|').collect::<Vec<_>>()).ok())
        .find(|[n, ..]| *n == name)
        .ok_or_else(|| anyhow!("`pacman -Sddp {name}` printed no package line"))?;
    // pacman names its own copy of a file it has downloaded before, which no other machine has.
    let url = match url.strip_prefix("file://").and_then(|path| path.rsplit('/').next()) {
        Some(file) => {
            let servers = cx.runner.check(&Cmd::new("pacman-conf").args(["--repo", repo, "Server"]))?.stdout;
            let server = servers.lines().map(str::trim).find(|s| !s.is_empty());
            let server = server.with_context(|| format!("pacman.conf gives [{repo}] no server"))?;
            format!("{}/{file}", server.trim_end_matches('/'))
        }
        None => url.to_string(),
    };
    Ok(Found { version: version.into(), url, hash: None })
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

/// A `cachyos()` host's repos, as directory and name, in `pacman.conf`'s order.
fn cachyos_repos(arch: &str, march: Option<&str>) -> Vec<(String, String)> {
    let dir = |r: &fspec_core::cachyos::Repo| match &r.dir {
        Some(dir) => format!("{}/{dir}", fspec_core::cachyos::MIRROR),
        None => format!("{ARCH_MIRROR}/{}/os/{arch}", r.name),
    };
    fspec_core::cachyos::repos(march).iter().map(|r| (dir(r), r.name.to_string())).collect()
}

/// The package in the first of a `cachyos()` host's repos that has it, in `pacman.conf`'s order:
/// CachyOS's builds of a package win over Arch's.
fn cachyos_db(name: &str, arch: &str, march: Option<&str>, cx: &Cx) -> Result<Option<Found>> {
    if arch != "x86_64" {
        return Ok(None);
    }
    let all = cachyos_repos(arch, march);
    let repos: Vec<(String, &str)> = all.iter().map(|(dir, name)| (dir.clone(), name.as_str())).collect();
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
        let mut known = Offers::new();
        for (repo, dir) in repos {
            read_offers(&format!("{dir}/{repo}.db"), cx, &mut known).map_err(|e| format!("{e:#}"))?;
        }
        Ok(known)
    });
    let known = index.as_ref().map_err(|e| anyhow!("reading Aurora's repos: {e}"))?;
    match names.iter().find(|n| !known.contains_key(n.trim_start_matches('!'))) {
        None => Ok(()),
        Some(n) => bail!(
            "{n} is in none of the repos of an Aurora host: {}. {}",
            repos.map(|(r, _)| r).join(", "),
            elsewhere(n, cx)
        ),
    }
}

/// What to declare for a package pacman has no ARM build of. An x86_64 package of Arch's is no way
/// out, since its dependencies are in neither this system nor FEX's root image.
fn elsewhere(name: &str, cx: &Cx) -> String {
    const X86: &str = "declare its own release with github(...) or url(...), an AppImage or a self-contained archive, \
                       whose x86_64 build runs under FEX";
    let srcinfo = format!("https://aur.archlinux.org/cgit/aur.git/plain/.SRCINFO?h={name}");
    match cx.fetch.get(&srcinfo) {
        Ok(body) => {
            let text = String::from_utf8_lossy(&body);
            let arches: Vec<&str> = text.lines().filter_map(|l| l.trim().strip_prefix("arch = ")).collect();
            if arches.iter().any(|a| matches!(*a, "any" | "aarch64")) {
                format!(
                    "The AUR builds it for ARM: declare it with source = aur(\"{name}\"), which locks the commit you \
                     reviewed (`fspec app review aur:{name}`)"
                )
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

fn read_offers(url: &str, cx: &Cx, offers: &mut Offers) -> Result<()> {
    let descs = tar_files(cx.fetch.get(url)?, |p| p.ends_with("/desc")).with_context(|| format!("reading {url}"))?;
    for body in descs.values() {
        let text = String::from_utf8_lossy(body);
        let version = pacman_desc(&text).remove("VERSION");
        let mut key = "";
        for line in text.lines().map(str::trim) {
            match line.strip_prefix('%').and_then(|l| l.strip_suffix('%')) {
                Some(k) => key = k,
                None if line.is_empty() => key = "",
                None if key == "NAME" => offers.entry(line.into()).or_default().push(version.clone()),
                None if matches!(key, "PROVIDES" | "GROUPS") => {
                    let offer = Dep::parse(line);
                    offers.entry(offer.name.into()).or_default().push(offer.wants.map(|(_, v)| v.to_string()));
                }
                None => {}
            }
        }
    }
    Ok(())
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
