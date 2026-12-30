//! `aur(...)` packages on Arch, CachyOS and Aurora: built from the files the lock names, by the
//! account that started the apply, and installed with pacman like any other package.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufReader, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use fspec_core::Paths;
use fspec_core::activity::{self, InnerStep};
use fspec_core::apply::{Backend, Cx, Op, Phase, Records};
use fspec_core::facts::Os;
use fspec_core::journal::{Journal, Undo, remade, remove_any};
use fspec_core::lock::LockedAur;
use fspec_core::resource::{Pkg, Resource, Source};
use fspec_core::runner::{Cmd, Output};
use fspec_core::state::{Entry, State};
use fspec_store::aur::{Tree, fetch};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::family::Family;
use crate::pkgs::{
    PUBLISHED, cache_dir, hash_id, install_cmds, install_new, live_versions, moved_on, names_drift, names_record,
    recorded_names, reinstall_cmds, remove, run_all, run_announced, stale,
};
use crate::removal::{self, Stays};
use crate::unseen::{self, Unseen};
use crate::{aurora, locked, pkg, repack, text};

/// Packages from the AUR.
pub struct AurBackend {
    /// Names the account a build runs as.
    pub builder: fn() -> Option<String>,
    /// Shows someone what of a build can act before anybody starts it, and fails unless they say yes to it.
    pub agree: fn(&Unseen) -> Result<()>,
}

/// The account that asked root to apply, through sudo or polkit.
pub fn invoker() -> Option<String> {
    let user = std::env::var("SUDO_USER").or_else(|_| std::env::var("PKEXEC_UID")).ok()?;
    (!user.is_empty() && user != "root" && user != "0").then_some(user)
}

/// Every AUR build needs it and says so nowhere, so it stays installed.
const BASE_DEVEL: &str = "base-devel";

/// In the record of a package: the builds of the lock it was made from, dependencies included.
const BUILDS: &str = "builds";
/// In the record of a package: what fspec installed for it, each with the built file it came from,
/// or null for one of the distribution's.
const DEPS: &str = "deps";

pub(crate) fn name(p: &Pkg) -> Result<&str> {
    match &p.source {
        Source::Aur { name } => Ok(name),
        _ => bail!("pkg:{} is not from the AUR", p.name),
    }
}

fn builds<'a>(cx: &'a Cx, p: &Pkg) -> Result<&'a [LockedAur]> {
    let name = name(p)?;
    let builds = locked(cx, p)?.and_then(|l| l.aur(cx.facts)).with_context(|| {
        format!("pkg:{}: fspec.lock has no build of aur:{name} for {}; run `fspec update`", p.name, cx.facts.platform())
    })?;
    let own = builds.last().is_some_and(|b| b.names.iter().any(|n| n == name));
    if !own {
        bail!("pkg:{}: the last build fspec.lock has for it is not of {name}; run `fspec update {}`", p.name, p.name);
    }
    Ok(builds)
}

/// What makepkg is told to end the name of a package with. Its tar is read once and then written anew.
const MADE: &str = ".pkg.tar";
/// What the name of one in the cache ends with.
const KEPT: &str = ".pkg.tar.zst";

/// `name`, `version` of `name-version-rel-arch`. A name may hold dashes itself.
fn parse_stem(stem: &str) -> Option<(&str, String)> {
    let mut parts = stem.rsplitn(4, '-');
    let (_arch, rel, ver) = (parts.next()?, parts.next()?, parts.next()?);
    Some((parts.next()?, format!("{ver}-{rel}")))
}

/// What the files of `build`'s packages start with in the cache: the hash of what they were built
/// from, so another commit's build never passes for this one.
fn prefix(build: &LockedAur) -> String {
    format!("{OURS}{}-", hash_id(&build.hash))
}

/// Starts the name of a package that [`repack`] wrote. Behind `aur-` alone is an archive as the build of an older fspec
/// left it. Those are not built packages any more, and are still kept from pacman.
const OURS: &str = "aur-packed-";

fn cached(cx: &Cx, build: &LockedAur) -> Result<Option<BTreeMap<String, (String, String)>>> {
    let prefix = prefix(build);
    let dir = cache_dir(cx);
    let mut found = BTreeMap::new();
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    for entry in entries {
        let file = entry?.file_name().to_string_lossy().into_owned();
        if let Some((name, version)) =
            file.strip_prefix(&prefix).and_then(|f| f.strip_suffix(KEPT)).and_then(parse_stem)
            && build.names.iter().any(|n| n == name)
        {
            found.insert(name.to_string(), (file.clone(), version));
        }
    }
    Ok((found.len() == build.names.len()).then_some(found))
}

/// Whether `build` has to be installed for the package it is a dependency of. Its version alone
/// does not say: a maintainer can change the PKGBUILD and leave that as it is.
fn missing(cx: &Cx, build: &LockedAur, here: &Here) -> Result<bool> {
    let live = live_versions(cx, Family::Pacman, &build.names)?;
    let built = cached(cx, build)?.unwrap_or_default();
    Ok(build.names.iter().any(|n| {
        // A `pkgver()` can give the build another version than its .SRCINFO says.
        let want = built.get(n).map_or(&build.version, |(_, version)| version);
        live.get(n) != Some(want)
            || here.stale.contains(n)
            || here.files.get(n).is_some_and(|f| !f.starts_with(&prefix(build)))
    }))
}

fn staged(staging: &Path, build: &LockedAur) -> PathBuf {
    staging.join("aur").join(format!("{}-{}", build.base, build.rev))
}

/// Refuses the built package `file` when it has something that can act before anybody starts it and that nobody was
/// shown, and `agree` gets no yes to it either. It is asked of the package and not of the PKGBUILD, which is bash and can
/// write that in any way.
fn check_package(
    cx: &Cx,
    build: &LockedAur,
    (name, version): (&str, &str),
    file: &Path,
    staging: &Path,
    agree: fn(&Unseen) -> Result<()>,
) -> Result<()> {
    if cx.runner.only_logs() || passes(file)? {
        return Ok(());
    }
    let refused = || format!("{name} {version} is built and not installed");
    let items = unseen::items(cx, file, &Tree::read(&staged(staging, build))?, build).with_context(refused)?;
    if !items.is_empty() {
        let unseen = Unseen {
            package: name.into(),
            version: version.into(),
            file: file.file_name().context("a package file has a name")?.to_string_lossy().into_owned(),
            hash: hash(file)?,
            items,
        };
        fspec_core::flock::write_synced(&asked(file), &serde_json::to_vec(&unseen)?)?;
        agree(&unseen).with_context(refused)?;
    }
    fspec_core::flock::write_synced(&passed(file), passes_as(&hash(file)?).as_bytes())?;
    remove_any(&asked(file))
}

/// Beside a built package in the cache: that it passed [`check_package`], and its hash then. The files it was compared
/// with are not there any more when a rollback or a recovery puts it back.
fn passed(file: &Path) -> PathBuf {
    file.with_added_extension("passed")
}

/// Beside a built package that nobody has said yes to: the [`Unseen`] in it, for whoever asks later.
fn asked(file: &Path) -> PathBuf {
    file.with_added_extension("asked")
}

/// What [`passed`] says. The second line is what was looked at: a package that passed when that was less has only the
/// first, or another second one, and passes again only through the check of today.
fn passes_as(hash: &str) -> String {
    format!("{hash}\nwritten by fspec: asked about all but what waits for somebody to start or read it\n")
}

fn passes(file: &Path) -> Result<bool> {
    Ok(fs::read_to_string(passed(file)).ok() == Some(passes_as(&hash(file)?)))
}

/// What the packages made from `build` that this machine has in its cache wait for a yes to.
pub fn unseen(paths: &Paths, build: &LockedAur) -> Result<Vec<Unseen>> {
    let dir = paths.system("/var/cache/fspec/pkgs");
    let mut waiting = Vec::new();
    for entry in fs::read_dir(&dir).into_iter().flatten() {
        let file = dir.join(entry?.file_name());
        let ours = file.file_name().is_some_and(|f| f.to_string_lossy().starts_with(&prefix(build)));
        if ours && asked(&file).exists() {
            let text = fs::read(asked(&file)).with_context(|| format!("reading {}", asked(&file).display()))?;
            waiting.push(serde_json::from_slice(&text)?);
        }
    }
    waiting.sort_by(|a: &Unseen, b| a.file.cmp(&b.file));
    Ok(waiting)
}

fn hash(file: &Path) -> Result<String> {
    let reading = || format!("reading {}", file.display());
    let mut from = fs::File::open(file).with_context(reading)?;
    let (mut hash, mut bytes) = (Sha256::new(), vec![0; 1 << 16]);
    loop {
        match from.read(&mut bytes).with_context(reading)? {
            0 => return Ok(format!("sha256-{}", STANDARD.encode(hash.finalize()))),
            n => hash.update(&bytes[..n]),
        }
    }
}

/// Whether `arg` is a file that [`prefix`] named.
fn is_built(arg: &str) -> bool {
    let file = arg.rsplit('/').next().unwrap_or(arg);
    file.strip_prefix(OURS)
        .or(file.strip_prefix("aur-"))
        .and_then(|f| f.split_once('-'))
        .is_some_and(|(id, _)| id.len() == 16)
}

/// Refuses a built package that is not, byte for byte, one that passed [`check_package`].
fn check_passed(file: &str) -> Result<()> {
    let file = Path::new(file);
    if !passes(file)? {
        bail!(
            "nothing shows that you were asked about what {} brings, so pacman does not get it; \
             `fspec apply` checks that before it installs the package again",
            file.display()
        );
    }
    Ok(())
}

/// The answer to a pacman command with a built package that did not pass. Every command of an install, a rollback and a
/// recovery comes by here, also one from the journal of an fspec that compared nothing.
pub(crate) fn refuse(cx: &Cx, cmd: &Cmd) -> Option<Result<Output>> {
    if cx.runner.only_logs() || !aurora::mutates(cmd) {
        return None;
    }
    let refused = cmd.args.iter().filter(|a| is_built(a)).find_map(|f| check_passed(f).err());
    refused.map(Err)
}

fn installed(cx: &Cx) -> Result<BTreeSet<String>> {
    let out = cx.runner.check(&Cmd::new("pacman").arg("-Qq"))?.stdout;
    Ok(out.lines().map(str::to_string).collect())
}

fn state(cx: &Cx) -> Result<State> {
    State::load(&cx.state_dir().join("state.json"))
}

pub(crate) fn deps(record: &Map<String, Value>) -> BTreeMap<String, Option<String>> {
    let deps = record.get(DEPS).and_then(Value::as_object);
    deps.into_iter().flatten().map(|(n, f)| (n.clone(), f.as_str().map(str::to_string))).collect()
}

/// What fspec has installed from the AUR and for it. One transaction works on one of these: the
/// state on disk does not know yet what the package before this one brought in.
#[derive(Default)]
struct Here {
    /// [`DEPS`] of every package.
    deps: BTreeMap<String, Option<String>>,
    /// The built file each package from the AUR is from.
    files: BTreeMap<String, String>,
    declared: BTreeSet<String>,
    /// What an apply that failed left as another build than the record says.
    stale: BTreeSet<String>,
}

impl Here {
    fn read(cx: &Cx, gone: &[&Op]) -> Result<Here> {
        let state = state(cx)?;
        let stale = remade(&stale(cx))?;
        let mut here = Here { declared: declared(&state, gone), stale, ..Here::default() };
        for e in state.entries.values().filter(|e| e.record.contains_key(BUILDS)) {
            let own = recorded_names(&e.record).unwrap_or_default().into_iter().zip(text(&e.record, "file"));
            let deps = deps(&e.record);
            here.files.extend(own.chain(deps.iter().filter_map(|(n, f)| Some((n.clone(), f.clone()?)))));
            here.deps.extend(deps);
        }
        Ok(here)
    }

    /// Journals how the packages of `made` that are there already are put back. What the package
    /// manager moved with the rest of the system stays with it, new.
    fn keep(&self, cx: &Cx, journal: &mut Journal, made: &BTreeSet<String>) -> Result<()> {
        if moved_on(cx, Family::Pacman) {
            return Ok(());
        }
        let there = installed(cx)?;
        let (ours, by_hand): (Vec<&String>, Vec<&String>) =
            made.iter().filter(|n| there.contains(*n)).partition(|n| self.files.contains_key(*n));
        if !by_hand.is_empty() {
            let names = by_hand.iter().map(|n| n.as_str()).collect::<Vec<_>>().join(", ");
            eprintln!("fspec: {names} was installed by hand; fspec's own build takes its place, also if this fails");
        }
        remake(cx, journal, ours.into_iter().map(|n| (n, &self.files[n])))
    }
}

/// Journals the reinstall of packages from the files they came from, or that they have to be built
/// again where the cache has those no more.
fn remake<'a>(cx: &Cx, journal: &mut Journal, of: impl Iterator<Item = (&'a String, &'a String)>) -> Result<()> {
    let of = of.map(|(name, file)| (name.clone(), cache_dir(cx).join(file)));
    let (cached, lost): (Vec<_>, Vec<_>) = of.partition(|(_, file)| file.exists());
    let stale = stale(cx);
    if !lost.is_empty() {
        let names = lost.into_iter().map(|(n, _)| n).collect();
        journal.record(Undo::Remake { cmd: None, names, stale: stale.clone() })?;
    }
    if !cached.is_empty() {
        let (names, files): (_, Vec<PathBuf>) = cached.into_iter().unzip();
        journal.record(Undo::Remake { cmd: Some(install_files(&files)), names, stale })?;
    }
    Ok(())
}

/// Runs the installs `cmds` and marks what they said they would add, besides `asked`, as a dependency.
/// Anything else that came in meanwhile is someone else's.
fn adding(cx: &Cx, journal: &mut Journal, asked: Option<&str>, cmds: &[Cmd]) -> Result<Vec<String>> {
    let mut announced = BTreeSet::new();
    let changed = run_announced(cx, journal, Family::Pacman, cmds, &mut announced);
    announced.retain(|n| Some(n.as_str()) != asked);
    if announced.is_empty() {
        return changed.map(|()| vec![]);
    }
    let new: Vec<String> = installed(cx)?.into_iter().filter(|n| announced.contains(n)).collect();
    if !new.is_empty() {
        cx.runner.check(&Cmd::new("pacman").args(["-D", "--asdeps"]).args(&new))?;
    }
    changed.map(|()| new)
}

/// Removes those of `candidates` that nothing installed needs any more, and no resource of the
/// spec names. What something would only like to have counts as unneeded: it did without before.
/// A rollback puts them back, except for the `new` ones of this apply.
fn sweep(
    cx: &Cx,
    journal: &mut Journal,
    candidates: &BTreeMap<String, Option<String>>,
    new: &BTreeSet<String>,
    declared: &BTreeSet<String>,
    stays: &Stays,
) -> Result<()> {
    loop {
        let unneeded = cx.runner.run(&Cmd::new("pacman").arg("-Qdttq"))?.stdout;
        let gone: Vec<String> = unneeded
            .lines()
            .filter(|n| candidates.contains_key(*n) && !declared.contains(*n))
            .map(str::to_string)
            .collect();
        let gone = aurora::removable(cx, gone)?;
        if gone.is_empty() {
            return Ok(());
        }
        let had: Vec<String> = gone.iter().filter(|n| !new.contains(*n)).cloned().collect();
        let (built, theirs): (Vec<&String>, Vec<&String>) = had.iter().partition(|n| candidates[*n].is_some());
        if !had.is_empty() {
            let cmd = Cmd::new("pacman").args(["-D", "--asdeps"]);
            let present = Family::Pacman.adds().present;
            journal.record(Undo::RunPresent { cmd, present, names: had.clone(), users: None })?;
        }
        if !moved_on(cx, Family::Pacman) {
            remake(cx, journal, built.into_iter().filter_map(|n| Some((n, candidates[n].as_ref()?))))?;
        }
        if !theirs.is_empty() {
            let theirs: Vec<String> = theirs.into_iter().cloned().collect();
            for cmd in reinstall_cmds(cx, Family::Pacman, &theirs).into_iter().rev() {
                journal.record(Undo::Run { cmd })?;
            }
        }
        let remove = Family::Pacman.remove(&gone);
        run_all(cx, &[removal::confirmed(cx, Family::Pacman, &gone, remove, stays)?.0])?;
    }
}

fn install_files(files: &[PathBuf]) -> Cmd {
    Cmd::new("pacman")
        .args(["-U", "--noconfirm", "--overwrite", "/etc/*"])
        .args(files.iter().map(|f| f.display().to_string()))
}

/// Opens a file the building account wrote. It may put a link in the file's place, which root
/// would follow.
fn made(from: &Path) -> Result<fs::File> {
    let open = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(from);
    let file = open.with_context(|| format!("reading {}", from.display()))?;
    if !file.metadata()?.is_file() {
        bail!("{} is not a file", from.display());
    }
    Ok(file)
}

impl AurBackend {
    fn account(&self, cx: &Cx, p: &Pkg) -> Result<String> {
        let user = (self.builder)().ok_or_else(|| {
            anyhow!(
                "pkg:{} is built from the AUR, which never happens as root; apply from an account of your own, which \
                 asks for root itself",
                p.name
            )
        })?;
        match user.bytes().all(|b| b.is_ascii_digit()) {
            true => Ok(cx.runner.check(&Cmd::new("id").args(["-un", &user]))?.stdout.trim().to_string()),
            false => Ok(user),
        }
    }

    /// Builds `build` as `user` and puts its packages in the cache.
    fn build(&self, cx: &Cx, user: &str, build: &LockedAur, staging: &Path) -> Result<()> {
        let work = cx.paths.system("/var/cache/fspec/aur").join(format!("{}-{}", build.base, build.rev));
        remove_any(&work)?;
        for dir in ["home/.gnupg", "sources", "build", "made", "logs"] {
            fs::create_dir_all(work.join(dir)).with_context(|| format!("creating {}", work.join(dir).display()))?;
        }
        let files = staged(staging, build);
        let tree = work.join("package");
        let copy = Cmd::new("cp").args(["-R", "--no-dereference"]);
        cx.runner.check(&copy.args([&files, &tree].map(|p| p.display().to_string())))?;
        cx.runner.check(&Cmd::new("chmod").arg("700").arg(work.join("home/.gnupg").display().to_string()))?;
        cx.runner.check(&Cmd::new("chown").args(["-R", &format!("{user}:")]).arg(work.display().to_string()))?;

        let at = |dir: &str| work.join(dir).display().to_string();
        let as_user = |program: &str| {
            // Nothing of root's environment, or of the account's own, reaches the build.
            Cmd::new("runuser")
                .args(["-u", user, "--", "env", "-i", "-C", &at("package")])
                .args([
                    "PATH=/usr/local/bin:/usr/bin:/usr/bin/site_perl:/usr/bin/vendor_perl:/usr/bin/core_perl".into(),
                    "LANG=C.UTF-8".into(),
                    format!("HOME={}", at("home")),
                    format!("GNUPGHOME={}", at("home/.gnupg")),
                    format!("MAKEFLAGS=-j{}", std::thread::available_parallelism().map_or(1, usize::from)),
                    format!("PKGDEST={}", at("made")),
                    format!("SRCDEST={}", at("sources")),
                    format!("SRCPKGDEST={}", at("made")),
                    format!("BUILDDIR={}", at("build")),
                    format!("LOGDEST={}", at("logs")),
                    format!("PKGEXT={MADE}"),
                ])
                .arg(program)
        };
        self.keys(cx, &files, &as_user)?;
        let what = format!("building {} {}", build.base, build.version);
        let make = as_user("makepkg").args(["--noconfirm", "--nocheck", "--nocolor"]);
        let ran = cx.runner.check_watched(&make, &mut |line| {
            if let Some(step) = line.and_then(|l| l.trim().strip_prefix("==> ")) {
                activity::inner(Some(InnerStep { name: format!("{what}: {step}"), progress: None, stalled: false }));
            }
        });
        activity::inner(None);
        ran.with_context(|| what.clone())?;

        let mut packages = BTreeMap::new();
        for entry in fs::read_dir(work.join("made")).with_context(|| format!("reading {}", at("made")))? {
            let entry = entry?;
            let file = entry.file_name().to_string_lossy().into_owned();
            if let Some(stem) = file.strip_suffix(MADE)
                && let Some((name, version)) = parse_stem(stem)
                && build.names.iter().any(|n| n == name)
            {
                packages.insert(name.to_string(), (entry.path(), version, stem.to_string()));
            }
        }
        if let Some(none) = build.names.iter().find(|n| !packages.contains_key(*n)) {
            bail!("{what} made no package {none}");
        }
        let dir = cache_dir(cx);
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        for (name, (path, version, stem)) in &packages {
            let to = dir.join(format!("{}{stem}{KEPT}", prefix(build)));
            let made = made(path)?;
            let size = made.metadata()?.len();
            repack::write(BufReader::new(made), size, (name, version), &to)
                .with_context(|| format!("{name} {version} is built and not installed"))?;
        }
        remove_any(&work)
    }

    /// The keys the PKGBUILD's sources are signed with: those it ships, and by fingerprint the ones
    /// it names. makepkg refuses a signature by any other key.
    fn keys(&self, cx: &Cx, files: &Path, as_user: &dyn Fn(&str) -> Cmd) -> Result<()> {
        let info = fs::read_to_string(files.join(".SRCINFO")).context("reading its .SRCINFO")?;
        let named: Vec<&str> = info
            .lines()
            .filter_map(|l| l.trim().strip_prefix("validpgpkeys")?.trim_start().strip_prefix('='))
            .map(str::trim)
            .filter(|k| k.len() >= 40 && k.bytes().all(|b| b.is_ascii_hexdigit()))
            .collect();
        for key in named {
            let shipped = format!("keys/pgp/{key}.asc");
            let import = match files.join(&shipped).exists() {
                true => as_user("gpg").args(["--batch", "--import", &shipped]),
                false => {
                    as_user("gpg").args(["--batch", "--keyserver", "hkps://keyserver.ubuntu.com", "--recv-keys", key])
                }
            };
            // Without the key makepkg stops and says which signature it could not check.
            let out = cx.runner.run(&import)?;
            if out.status != 0 {
                eprintln!("fspec: the key {key} did not import: {}", out.stderr.trim());
            }
        }
        Ok(())
    }

    fn install(
        &self,
        cx: &Cx,
        p: &Pkg,
        here: &mut Here,
        staging: &Path,
        journal: &mut Journal,
    ) -> Result<Map<String, Value>> {
        let name = name(p)?;
        let builds = builds(cx, p)?;
        let (own, first) = builds.split_last().context("a lock entry ends with the package itself")?;
        let mut fresh: BTreeMap<String, Option<String>> = BTreeMap::new();
        let mut file = None;
        let mut todo: Vec<&LockedAur> = Vec::new();
        for build in first {
            if missing(cx, build, here)? {
                todo.push(build);
            }
        }
        todo.push(own);
        let done = (|| {
            for build in todo {
                if cached(cx, build)?.is_none() {
                    self.toolchain(cx, journal)?;
                    let needs = unmet(cx, &build.needs)?;
                    if !needs.is_empty() {
                        let cmds = install_cmds(cx, Family::Pacman, &needs, None)?;
                        let new = adding(cx, journal, None, &cmds)?;
                        fresh.extend(new.into_iter().map(|n| (n, None)));
                    }
                    self.build(cx, &self.account(cx, p)?, build, staging)?;
                }
                let made = cached(cx, build)?.with_context(|| format!("the build of {} left the cache", build.base))?;
                let files: Vec<PathBuf> = made.values().map(|(f, _)| cache_dir(cx).join(f)).collect();
                for ((name, (_, version)), file) in made.iter().zip(&files) {
                    check_package(cx, build, (name, version), file, staging, self.agree)?;
                }
                // A package from the cache still needs what it runs on.
                let needs = unmet(cx, &run_needs(cx, &staged(staging, build), build)?)?;
                if !needs.is_empty() {
                    let cmds = install_cmds(cx, Family::Pacman, &needs, None)?;
                    let new = adding(cx, journal, None, &cmds)?;
                    fresh.extend(new.into_iter().map(|n| (n, None)));
                }
                if let Some((f, _)) = made.get(name)
                    && build.base == own.base
                {
                    file = Some(f.clone());
                }
                here.keep(cx, journal, &made.keys().cloned().collect())?;
                if aurora::here(cx) {
                    aurora::check_files(cx, &files)?;
                }
                adding(cx, journal, Some(name), &[install_files(&files)])?;
                here.stale.retain(|n| !made.contains_key(n));
                fspec_core::journal::remaining(&stale(cx), &here.stale)?;
                here.files.extend(made.iter().map(|(n, (f, _))| (n.clone(), f.clone())));
                let others = made.iter().filter(|(n, _)| *n != name);
                fresh.extend(others.map(|(n, (f, _))| (n.clone(), Some(f.clone()))));
            }
            Ok(())
        })();
        here.declared.insert(name.to_string());
        let new: BTreeSet<String> = fresh.keys().cloned().collect();
        here.deps.extend(fresh);
        // Also after a failed build, which would leave its tools behind.
        let swept = sweep(cx, journal, &here.deps, &new, &here.declared, &Stays::load(staging)?);
        done.and(swept)?;

        let live = live_versions(cx, Family::Pacman, &[name.to_string()])?;
        let mut rec = names_record(&[name.to_string()], &live);
        rec.insert(BUILDS.into(), serde_json::to_value(builds)?);
        rec.insert("file".into(), file.context("the package's own build has its file")?.into());
        rec.insert(PUBLISHED.into(), true.into());
        let there = installed(cx)?;
        // Kept for the packages after this one, which may need what an earlier one brought in and
        // outlive it here.
        here.deps.retain(|n, _| there.contains(n) && !here.declared.contains(n));
        if !here.deps.is_empty() {
            let deps: Map<String, Value> = here.deps.iter().map(|(n, f)| (n.clone(), f.clone().into())).collect();
            rec.insert(DEPS.into(), deps.into());
        }
        Ok(rec)
    }

    fn toolchain(&self, cx: &Cx, journal: &mut Journal) -> Result<()> {
        match unmet(cx, &[BASE_DEVEL.to_string()])? {
            none if none.is_empty() => Ok(()),
            base => install_new(cx, journal, Family::Pacman, &base),
        }
    }
}

/// The names the resources of the state install, except for `without`.
fn declared(state: &State, without: &[&Op]) -> BTreeSet<String> {
    let others = state.entries.iter().filter(|(key, _)| !without.iter().any(|op| op.key == **key));
    others.flat_map(|(_, e)| recorded_names(&e.record).unwrap_or_default()).collect()
}

/// Those of `needs` no installed package answers for. `pacman -T` exits 127 when it prints any.
fn unmet(cx: &Cx, needs: &[String]) -> Result<Vec<String>> {
    if needs.is_empty() {
        return Ok(vec![]);
    }
    let cmd = Cmd::new("pacman").arg("-T").args(needs);
    Ok(cx.runner.check_ok(&cmd, &[0, 127])?.stdout.lines().map(str::to_string).collect())
}

/// What the packages of `build` need from the distribution to run.
fn run_needs(cx: &Cx, files: &Path, build: &LockedAur) -> Result<Vec<String>> {
    let text = fs::read_to_string(files.join(".SRCINFO")).context("reading its .SRCINFO")?;
    let info = fspec_store::aur::Srcinfo::parse(&text)?;
    let arch = &cx.facts.arch;
    let needs = build.names.iter().flat_map(|n| info.run_needs(n, arch));
    Ok(needs.filter(|n| build.needs.contains(n)).collect())
}

impl Backend for AurBackend {
    fn name(&self) -> &'static str {
        "aur"
    }

    fn handles(&self, cx: &Cx, r: &Resource) -> bool {
        cx.facts.os == Os::Linux
            && !cx.facts.image
            && Family::of_distro(&cx.facts.distro) == Some(Family::Pacman)
            && matches!(r, Resource::Pkg(Pkg { source: Source::Aur { .. }, .. }))
    }

    fn phase(&self) -> Phase {
        Phase::Packages
    }

    fn check(&self, cx: &Cx, r: &Resource) -> Result<()> {
        let p = pkg(r)?;
        let builds = builds(cx, p)?;
        if aurora::here(cx) {
            builds.iter().flat_map(|b| &b.names).try_for_each(|n| fspec_core::aurora::check_name(n))?;
        }
        Ok(())
    }

    fn drift(&self, cx: &Cx, entry: &Entry) -> Result<Vec<String>> {
        let p = pkg(&entry.resource)?;
        let names = [name(p)?.to_string()];
        let mut notes = names_drift(&names, &entry.record, &live_versions(cx, Family::Pacman, &names)?);
        let locked = builds(cx, p)?;
        let applied = entry.record.get(BUILDS).cloned().unwrap_or_default();
        let applied: Vec<LockedAur> = serde_json::from_value(applied).unwrap_or_default();
        let moved = locked.iter().filter(|b| !applied.contains(b));
        notes.extend(moved.map(|b| format!("lock moved to {} {}", b.base, b.rev.get(..12).unwrap_or(&b.rev))));
        let dropped = applied.iter().filter(|a| !locked.iter().any(|b| b.base == a.base));
        notes.extend(dropped.map(|a| format!("the lock builds it without {}", a.base)));
        let deps = deps(&entry.record);
        let left = remade(&stale(cx))?;
        let left = left.iter().filter(|n| names.contains(n) || deps.contains_key(*n));
        notes.extend(left.map(|n| format!("{n} is what a change that failed left")));
        Ok(notes)
    }

    /// Fetches the files of every build and checks them against the lock, and that there is an
    /// account to build as, before anything changes.
    fn prepare(&self, cx: &Cx, ops: &[Op], staging: &Path) -> Result<()> {
        for d in ops.iter().filter_map(|op| op.desired.as_ref()) {
            let p = pkg(&d.resource)?;
            for build in builds(cx, p)? {
                if cached(cx, build)?.is_none() {
                    self.account(cx, p)?;
                }
                let dir = staged(staging, build);
                if dir.exists() {
                    continue;
                }
                let tree: Tree = fetch(cx.fetch, &build.rev).with_context(|| format!("aur:{}", build.base))?;
                let got = tree.hash();
                if got != build.hash {
                    bail!("aur:{} at {} hashes to {got}, the lock says {}", build.base, build.rev, build.hash);
                }
                tree.check_scripts().with_context(|| format!("aur:{}", build.base))?;
                fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
                tree.write(&dir)?;
            }
        }
        if aurora::here(cx) {
            aurora::prepare(cx, staging)?;
        }
        Ok(())
    }

    fn open(&self, cx: &Cx, ops: &[Op], journal: &mut Journal) -> Result<()> {
        if !aurora::here(cx) {
            return Ok(());
        }
        let (mut needs, mut files) = (Vec::new(), Vec::new());
        for d in ops.iter().filter_map(|op| op.desired.as_ref()) {
            for build in builds(cx, pkg(&d.resource)?)? {
                needs.extend(build.needs.iter().cloned());
                match cached(cx, build)? {
                    Some(made) => files.extend(made.values().map(|(f, _)| cache_dir(cx).join(f))),
                    None => needs.push(BASE_DEVEL.to_string()),
                }
            }
        }
        needs.sort();
        needs.dedup();
        aurora::open(cx, journal, &unmet(cx, &needs)?, &files)
    }

    fn commit(&self, cx: &Cx, ops: &[Op], staging: &Path, journal: &mut Journal) -> Result<Records> {
        let mut records = Records::new();
        let gone: Vec<&Op> = ops.iter().filter(|op| op.is_removal()).collect();
        if !gone.is_empty() {
            let here = Here::read(cx, &gone)?;
            let stays = Stays::load(staging)?;
            let mut left = BTreeMap::new();
            for e in gone.iter().filter_map(|op| op.current.as_ref()) {
                let names = recorded_names(&e.record).unwrap_or_default();
                let names: Vec<String> = names.into_iter().filter(|n| !here.declared.contains(n)).collect();
                remove(cx, journal, Family::Pacman, &names, &e.record, &stays)?;
                left.extend(deps(&e.record));
            }
            sweep(cx, journal, &left, &BTreeSet::new(), &here.declared, &stays)?;
        }
        if gone.len() == ops.len() {
            return Ok(records);
        }
        let mut here = Here::read(cx, &gone)?;
        for op in ops {
            let Some(d) = &op.desired else { continue };
            let p = pkg(&d.resource)?;
            let record = self.install(cx, p, &mut here, staging, journal).with_context(|| format!("pkg:{}", p.name))?;
            records.insert(op.key.clone(), record);
        }
        Ok(records)
    }
}
