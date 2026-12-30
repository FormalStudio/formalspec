//! What a zypper distro needs besides packages: the distro repos pinned to the Tumbleweed
//! snapshot in `fspec.lock`, and third-party `repo(...)` resources with pinned signing keys.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use fspec_core::apply::Cx;
use fspec_core::journal::{Journal, Moves, Undo, remove_any};
use fspec_core::resource::Repo;
use fspec_core::runner::{Cmd, Output};

use crate::family::{attribute, solvables, zypper, zypper_refresh};

use fspec_core::zypp::{REPOS_SKIPPED, SCRIPT_FAILED, SNAPSHOT_REPOS, SNAPSHOT_VAR as VAR, pinned, snapshot_repo};

/// Rolling repos a pin disables, as paths on download.opensuse.org or cdn.opensuse.org.
/// `update` has no snapshots and would pull packages newer than the pin.
const ROLLING: [&str; 4] = ["/tumbleweed/", "/update/tumbleweed", "/debug/tumbleweed/", "/source/tumbleweed/"];

/// One section of a `/etc/zypp/repos.d/*.repo` file.
#[derive(Debug)]
pub(crate) struct RepoFile {
    pub alias: String,
    /// What `zypper search` prints as the repository. A vendor's package can rewrite its own
    /// repo file with a display name ("1Password Stable Channel"); without `name=` it is the alias.
    pub name: String,
    pub url: String,
    pub enabled: bool,
}

/// The repos zypper knows, read from its repo files so a rooted apply sees the rooted system.
pub(crate) fn repos(cx: &Cx) -> Vec<RepoFile> {
    let dir = cx.paths.system("/etc/zypp/repos.d");
    let Ok(entries) = fs::read_dir(&dir) else { return Vec::new() };
    let mut paths: Vec<PathBuf> =
        entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "repo")).collect();
    paths.sort();
    let mut out = Vec::new();
    for text in paths.iter().filter_map(|p| fs::read_to_string(p).ok()) {
        for line in text.lines().map(str::trim) {
            if let Some(alias) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                out.push(RepoFile { alias: alias.into(), name: alias.into(), url: String::new(), enabled: true });
            } else if let (Some(r), Some((k, v))) = (out.last_mut(), line.split_once('=')) {
                match k.trim() {
                    "baseurl" => r.url = v.trim().into(),
                    "name" => r.name = v.trim().into(),
                    "enabled" => r.enabled = v.trim() == "1",
                    _ => {}
                }
            }
        }
    }
    out
}

fn is_rolling(url: &str) -> bool {
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://")).unwrap_or(url);
    let Some((host, path)) = rest.split_once('/') else { return false };
    let path = format!("/{path}");
    matches!(host, "download.opensuse.org" | "cdn.opensuse.org") && ROLLING.iter().any(|p| path.starts_with(p))
}

/// The snapshot `fspec.lock` pins this host's distro repos to. None on aarch64: openSUSE keeps
/// dated snapshots of x86_64 only, so the ports repos stay rolling.
pub(crate) fn pin<'a>(cx: &'a Cx) -> Result<Option<&'a str>> {
    if !pinned(&cx.facts.arch) {
        return Ok(None);
    }
    match cx.lock.zypper.get(&cx.facts.name) {
        Some(z) => Ok(Some(&z.snapshot)),
        None => bail!("fspec.lock pins no Tumbleweed snapshot for host {}; run `fspec update`", cx.facts.name),
    }
}

fn var_path(cx: &Cx) -> PathBuf {
    cx.paths.system(format!("/etc/zypp/vars.d/{VAR}"))
}

/// The snapshot the repos point at now, from the zypp variable.
pub(crate) fn live_snapshot(cx: &Cx) -> Option<String> {
    fs::read_to_string(var_path(cx)).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn add(url: &str, alias: &str) -> Cmd {
    zypper(["addrepo", "--no-refresh"]).arg(url).arg(alias)
}

fn remove(alias: &str) -> Cmd {
    zypper(["removerepo", alias])
}

fn dist_upgrade() -> Cmd {
    zypper(["dist-upgrade", "--auto-agree-with-licenses"])
}

/// Every installed package with its version, a line each.
fn versions() -> Cmd {
    Cmd::new("rpm").args(["-qa", "--qf", r"%{NAME} %{VERSION}-%{RELEASE}.%{ARCH}\n"])
}

/// What the dist-upgrade `dup` would move, by zypper's own word. `None` where the solver stops.
fn plan(cx: &Cx, dup: &Cmd) -> Result<Option<Moves>> {
    let mut ask = dup.clone().arg("--dry-run");
    ask.args.insert(0, "--xmlout".into());
    let out = cx.runner.run(&ask)?;
    if out.status != 0 {
        return Ok(None);
    }
    let (from, to) = planned(&out.stdout);
    Ok(Some(Moves { present: versions(), finish: dup.clone(), from, to, pending: None, done: false }))
}

/// The lines [`versions`] prints of what a dry run says goes and comes.
fn planned(xml: &str) -> (Vec<String>, Vec<String>) {
    // rpm prints no epoch.
    let line = |name: &str, edition: &str, arch: &str| {
        let edition = edition.split_once(':').map_or(edition, |(_, rest)| rest);
        format!("{name} {edition}.{arch}")
    };
    let (mut from, mut to) = (vec![], vec![]);
    let kept = xml.split("<to-remove>").enumerate().filter_map(|(i, part)| match i {
        0 => Some(part),
        _ => part.split_once("</to-remove>").map(|(_, rest)| rest),
    });
    for tag in kept.flat_map(solvables) {
        let of = |key: &str| attribute(tag, key);
        let (Some(name), Some(edition), Some(arch)) = (of("name"), of("edition"), of("arch")) else { continue };
        let new = line(name, edition, arch);
        let old = of("edition-old").map(|old| line(name, old, of("arch-old").unwrap_or(arch)));
        if old.as_ref() != Some(&new) {
            to.push(new);
            from.extend(old);
        }
    }
    (from, to)
}

/// The dist-upgrade `dup`, with what it is about to move journaled ahead of it. Where the solver
/// stops, its answer is that of the dry run, which cannot start anything after all.
fn dup(cx: &Cx, dup: &Cmd, record: &mut dyn FnMut(Option<Moves>) -> Result<()>) -> Result<Output> {
    let Some(moves) = plan(cx, dup)? else {
        let out = cx.runner.run(&dup.clone().arg("--dry-run"))?;
        if out.status == 0 {
            bail!("`{dup}` did not run: zypper gave two answers to what it would do")
        }
        return Ok(out);
    };
    record(Some(moves))?;
    let out = cx.runner.run(dup)?;
    if committed(dup, &out) {
        record(None)?;
    }
    Ok(out)
}

/// [`dup`] for a move to another snapshot, which a rollback takes back.
fn reversible(cx: &Cx, journal: &mut Journal, cmd: &Cmd) -> Result<Output> {
    dup(cx, cmd, &mut |moves| match moves {
        Some(moves) => journal.reversible(moves),
        None => journal.moved(),
    })
}

/// Bring every package to what the repos have now: the snapshot stands, and `repo(...)` ones move.
/// Those repos keep no older versions, so nothing takes this back.
pub(crate) fn upgrade(cx: &Cx, journal: &mut Journal) -> Result<()> {
    let cmd = dist_upgrade();
    let out = dup(cx, &cmd, &mut |moves| match moves {
        Some(moves) => journal.upgrading(moves),
        None => journal.moved(),
    })?;
    match committed(&cmd, &out) {
        true => wait_for_dns(cx),
        false => bail!("`{cmd}` exited {}: {}\n{}", out.status, out.stderr.trim(), out.stdout.trim()),
    }
}

/// Point the distro repos at `snapshot` and move every installed package to it. A rollback
/// puts the old repos back first, then runs the same upgrade against them. A host that was not on a
/// snapshot before has none to go back to, and keeps the packages.
pub(crate) fn move_to(cx: &Cx, journal: &mut Journal, snapshot: &str, declared: &[String]) -> Result<()> {
    let known = repos(cx);
    let dup = dist_upgrade();
    let from = live_snapshot(cx);

    let var = var_path(cx);
    journal.backup(&var)?;
    if let Some(dir) = var.parent() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    fs::write(&var, format!("{snapshot}\n")).with_context(|| format!("writing {}", var.display()))?;

    for (alias, path) in SNAPSHOT_REPOS {
        let file = cx.paths.system(format!("/etc/zypp/repos.d/{alias}.repo"));
        let body = snapshot_repo(alias, path);
        if fs::read_to_string(&file).is_ok_and(|t| t == body) {
            continue;
        }
        journal.backup(&file)?;
        if let Some(dir) = file.parent() {
            fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        fs::write(&file, body).with_context(|| format!("writing {}", file.display()))?;
    }
    let rolling: Vec<&str> =
        known.iter().filter(|r| r.enabled && is_rolling(&r.url)).map(|r| r.alias.as_str()).collect();
    if !rolling.is_empty() {
        journal.record(Undo::Run { cmd: zypper(["modifyrepo", "--enable"]).args(rolling.iter().copied()) })?;
        cx.runner.check(&zypper(["modifyrepo", "--disable"]).args(rolling.iter().copied()))?;
    }
    let refresh = zypper_refresh(["--force"]).args(SNAPSHOT_REPOS.map(|(a, _)| a));
    if from.is_some() {
        let (refresh, cmd) = (refresh.clone(), dup.clone());
        journal.record(Undo::Reverse { refresh, cmd, moves: None })?;
    }
    cx.runner.check(&refresh)?;
    let mut out = reversible(cx, journal, &dup)?;
    let mut text = format!("{}\n{}", out.stdout, out.stderr);
    // dist-upgrade refuses to start while an enabled repo has no usable metadata, since it could
    // not tell that repo's packages from orphans. Such a repo sits out the move; the next apply's
    // refresh brings it back.
    let failed: Vec<&RepoFile> = match text.contains(UNREFRESHED) {
        true => known.iter().filter(|r| text.contains(&format!("[{}|", r.alias))).collect(),
        false => Vec::new(),
    };
    if !failed.is_empty() {
        for repo in &failed {
            eprintln!("fspec: repo {} has no usable metadata; leaving it out of the snapshot move", repo.alias);
            journal.record(Undo::Run { cmd: zypper(["modifyrepo", "--enable"]).arg(&repo.alias) })?;
            cx.runner.check(&zypper(["modifyrepo", "--disable"]).arg(&repo.alias))?;
        }
        out = reversible(cx, journal, &dup)?;
        text = format!("{}\n{}", out.stdout, out.stderr);
    }
    if committed(&dup, &out) {
        return wait_for_dns(cx);
    }
    if out.status != 4 {
        bail!("`{dup}` exited {}: {}\n{}", out.status, out.stderr.trim(), out.stdout.trim())
    }
    if obsolete_packages(&text).is_empty() {
        let found = problems(&text);
        let shown = if found.is_empty() { text.trim().to_string() } else { found.join("\n") };
        bail!("zypper needs a manual solver choice:\n{shown}")
    }
    keep_obsolete(cx, journal, &dup, &text, declared).and_then(|()| wait_for_dns(cx))
}

/// What zypper prints when a command needs a repo whose metadata it could not load.
const UNREFRESHED: &str = "have not been refreshed because of an error";

/// Whether the transaction is in. A failed rpm scriptlet (107) leaves every package installed,
/// so undoing the move for it would downgrade the whole system over one package's script.
fn committed(cmd: &Cmd, out: &Output) -> bool {
    if out.status == SCRIPT_FAILED {
        eprintln!("fspec: `{cmd}` installed, but an rpm scriptlet failed; see /var/log/zypp/history");
    }
    matches!(out.status, 0 | SCRIPT_FAILED)
}

/// Download the metadata of every enabled repo once, so the commands after it can run with
/// `--no-refresh`. A repo that cannot refresh keeps the metadata it had: a vendor's outage or a
/// short DNS gap then costs its newest packages for one apply, not the apply.
pub(crate) fn refresh(cx: &Cx) -> Result<()> {
    let out = cx.runner.run(&zypper_refresh([]))?;
    if out.status != 0 {
        let text = format!("{}\n{}", out.stdout, out.stderr);
        let skipped: Vec<&str> =
            text.lines().map(str::trim).filter(|l| l.starts_with("Skipping repository ")).collect();
        match skipped.is_empty() {
            true => eprintln!("fspec: `zypper refresh` exited {}; using the metadata already there", out.status),
            false => eprintln!("fspec: using the metadata already there: {}", skipped.join("; ")),
        }
    }
    Ok(())
}

/// Accept only zypper's own "keep obsolete" solutions: the new snapshot does not carry an
/// installed package another one needs, so retaining it satisfies the dependency without breaking
/// it or removing an application. Lock each such package for this transaction, never permanently.
fn keep_obsolete(cx: &Cx, journal: &mut Journal, dup: &Cmd, text: &str, declared: &[String]) -> Result<()> {
    let mut retained = Vec::new();
    let mut out = Output { status: 4, stdout: text.into(), stderr: String::new() };
    // Each retry can reveal a dependency the last one hid; one that names nothing new will not
    // resolve by retaining more.
    while out.status == 4 {
        let names: Vec<String> = obsolete_packages(&format!("{}\n{}", out.stdout, out.stderr))
            .into_iter()
            .filter(|n| !retained.contains(n))
            .collect();
        if names.is_empty() {
            break;
        }
        for name in names {
            let lock = zypper(["addlock", "--comment", "fspec snapshot transition"]).arg(&name);
            journal.record(Undo::Run { cmd: zypper(["removelock"]).arg(&name) })?;
            cx.runner.check(&lock)?;
            retained.push(name);
        }
        out = reversible(cx, journal, dup)?;
    }
    let done = committed(dup, &out);
    if !done && out.status != 4 {
        bail!(
            "`{dup}` exited {} after retaining removed packages: {}\n{}",
            out.status,
            out.stderr.trim(),
            out.stdout.trim()
        )
    }
    for name in &retained {
        let unlock = zypper(["removelock"]).arg(name);
        let cleanup = cx.runner.run(&unlock)?;
        if cleanup.status != 0 {
            eprintln!("fspec: `{unlock}` exited {}: {}", cleanup.status, cleanup.stderr.trim());
        }
    }
    if done {
        return Ok(());
    }
    resolve_retained(cx, journal, dup, &retained, declared)
}

/// Some transactions only resolve once the solver can choose all their retained versions
/// together. Force the choice for those versions, never for a dependency break or removal of
/// a declared package. Check the proposed transaction without committing it first.
fn resolve_retained(cx: &Cx, journal: &mut Journal, dup: &Cmd, retained: &[String], declared: &[String]) -> Result<()> {
    if retained.is_empty() {
        bail!("zypper needs a manual solver choice")
    }
    let forced = dup.clone().arg("--force-resolution");
    for name in retained {
        cx.runner.check(&zypper(["addlock", "--comment", "fspec snapshot transition"]).arg(name))?;
    }
    let dry = forced.clone().arg("--dry-run");
    let out = cx.runner.run(&dry)?;
    let text = format!("{}\n{}", out.stdout, out.stderr);
    if out.status != 0 {
        bail!("zypper cannot retain the installed dependencies: {text}")
    }
    if let Some(name) = declared.iter().find(|name| {
        text.lines().any(|line| {
            let line = line.trim();
            line.starts_with("deinstallation of ") && line.contains(&format!("{name}-"))
        })
    }) {
        bail!("retaining the installed dependencies would remove declared package {name}")
    }
    if text.lines().any(|l| l.trim_start().starts_with("break ") || l.contains("ignoring some of its dependencies")) {
        bail!("retaining the installed dependencies would break a dependency")
    }
    let result = reversible(cx, journal, &forced)?;
    for name in retained {
        let unlock = zypper(["removelock"]).arg(name);
        let cleanup = cx.runner.run(&unlock)?;
        if cleanup.status != 0 {
            bail!("`{unlock}` exited {}: {}\n{}", cleanup.status, cleanup.stderr.trim(), cleanup.stdout.trim())
        }
    }
    if !committed(&forced, &result) {
        bail!("`{forced}` exited {}: {}\n{}", result.status, result.stderr.trim(), result.stdout.trim())
    }
    Ok(())
}

/// The names of the packages zypper offers to keep: it prints each as
/// `name-version-release.arch`, and a lock on that whole string matches no package.
fn obsolete_packages(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines().map(str::trim) {
        let Some(rest) = line.strip_prefix("Solution ") else { continue };
        let Some(rest) = rest.split_once(": keep obsolete ").map(|(_, r)| r) else { continue };
        let Some(name) = rest.split_whitespace().next().and_then(package_name) else { continue };
        if !out.iter().any(|n| n == name) {
            out.push(name.to_string());
        }
    }
    out
}

fn package_name(nevra: &str) -> Option<&str> {
    let (rest, _arch) = nevra.rsplit_once('.')?;
    let (rest, _release) = rest.rsplit_once('-')?;
    let (name, _version) = rest.rsplit_once('-')?;
    (!name.is_empty()).then_some(name)
}

fn problems(text: &str) -> Vec<&str> {
    text.lines().filter(|l| l.trim_start().starts_with("Problem:")).take(10).collect()
}

/// A dist-upgrade that updates NetworkManager, tailscale or systemd-resolved restarts them from
/// its scripts, and names stop resolving for a few seconds. The zypper call after it would then
/// fail every repo and roll the whole apply back, so this waits for the snapshot host first.
fn wait_for_dns(cx: &Cx) -> Result<()> {
    let host = fspec_core::zypp::HISTORY.trim_start_matches("https://").split('/').next().unwrap_or_default();
    let lookup = Cmd::new("getent").args(["hosts", host]);
    for _ in 0..60 {
        if cx.runner.run(&lookup)?.status == 0 {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    bail!("{host} still does not resolve a minute after the dist-upgrade")
}

/// Where the distro phase leaves the names it will install, for the `pkg` phase's dry run.
pub(crate) fn staged_adds(staging: &Path) -> PathBuf {
    staging.join("zypper").join("distro-adds")
}

/// Ask zypper's solver whether `names` install together with what is installed, without
/// installing them, so a conflict such as rustup against rust-src fails the apply before the
/// snapshot move and thousands of packages. Only the solver's own problems fail: a name zypper
/// cannot find yet (its `repo(...)` is added in the commit) or an unreachable repo is left to
/// the install to report.
pub(crate) fn check_solvable(cx: &Cx, names: &[String]) -> Result<()> {
    if names.is_empty() {
        return Ok(());
    }
    // This reads the metadata zypper already has (the bootstrap's install left it on a new host);
    // the repos the snapshot move replaces are not worth downloading first.
    let cmd = zypper(["install", "--dry-run", "--auto-agree-with-licenses"]);
    let out = cx.runner.run(&cmd.args(names))?;
    if out.status == 0 {
        return Ok(());
    }
    let text = format!("{}\n{}", out.stdout, out.stderr);
    let mut lines = text.lines().skip_while(|l| !l.trim_start().starts_with("Problem:")).peekable();
    if lines.peek().is_none() {
        return Ok(());
    }
    let problems: Vec<&str> = lines.filter(|l| !l.trim().is_empty()).take(40).collect();
    bail!("zypper cannot install these packages together:\n{}", problems.join("\n"))
}

/// The names in `dropped` that cannot go without taking a package `declared` names, each with
/// the first one it would take. zypper removes every package requiring one it removes, so
/// dropping binutils takes gcc, and with `--clean-deps` whatever only those pulled in.
pub(crate) fn held(cx: &Cx, dropped: &[String], declared: &[String]) -> Result<Vec<(String, String)>> {
    let mut names: Vec<String> = declared.iter().filter(|n| !n.starts_with('!')).cloned().collect();
    // A capability (`pkgconfig(pam)`, a file path) is removed under its provider's name.
    let caps: Vec<String> = names.iter().filter(|n| is_capability(n)).cloned().collect();
    if !caps.is_empty() {
        names.extend(providers(cx, caps)?);
    }
    let mut out = Vec::new();
    for name in dropped {
        // The summary's header is translated, and the parse reads the English one.
        let cmd = zypper(["remove", "--dry-run", "--clean-deps"]).arg(name).env("LC_ALL", "C");
        let removed = removed_by(&cx.runner.run(&cmd)?.stdout);
        if let Some(by) = removed.iter().find(|r| names.contains(r)) {
            out.push((name.clone(), by.clone()));
        }
    }
    Ok(out)
}

pub(crate) fn is_capability(name: &str) -> bool {
    name.contains('(') || name.starts_with('/')
}

/// The installed packages that provide `capabilities`, by rpm.
pub(crate) fn providers(cx: &Cx, capabilities: Vec<String>) -> Result<Vec<String>> {
    let cmd = Cmd::new("rpm").args(["-q", "--whatprovides", "--qf", r"%{NAME}\n"]).args(capabilities);
    let out = cx.runner.run(&cmd)?.stdout;
    Ok(out.lines().map(str::trim).filter(|l| !l.is_empty() && !l.contains(' ')).map(str::to_string).collect())
}

/// The packages a `zypper remove` run lists under "going to be REMOVED".
pub(crate) fn removed_by(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .skip_while(|l| !l.contains("going to be REMOVED"))
        .skip(1)
        .take_while(|l| !l.trim().is_empty())
        .flat_map(str::split_whitespace)
        .map(str::to_string)
        .collect()
}

/// Notes for the distro repos when they are not at `snapshot`.
pub(crate) fn snapshot_drift(cx: &Cx, snapshot: &str) -> Vec<String> {
    let mut notes = Vec::new();
    match live_snapshot(cx) {
        Some(live) if live == snapshot => {}
        Some(live) => notes.push(format!("repos are at snapshot {live}, the lock says {snapshot}")),
        None => notes.push(format!("repos are not pinned, the lock says snapshot {snapshot}")),
    }
    let known = repos(cx);
    for (alias, _) in SNAPSHOT_REPOS {
        if !known.iter().any(|r| r.alias == alias && r.enabled) {
            notes.push(format!("repo {alias} is missing or disabled"));
        }
    }
    notes.extend(
        known
            .iter()
            .filter(|r| r.enabled && is_rolling(&r.url))
            .map(|r| format!("rolling repo {} is enabled", r.alias)),
    );
    notes
}

/// `repo(...)` fields zypper and rpm can use: the key and its fingerprint come together.
pub(crate) fn check_repo(r: &Repo) -> Result<()> {
    match (&r.key, &r.fingerprint) {
        (None, None) => Ok(()),
        (Some(_), Some(f)) if f.len() == 40 && f.chars().all(|c| c.is_ascii_hexdigit()) => Ok(()),
        (Some(_), Some(f)) => bail!("repo:{}: fingerprint `{f}` is not 40 hex digits", r.name),
        _ => bail!("repo:{}: key and fingerprint go together", r.name),
    }
}

fn key_path(cx: &Cx, r: &Repo) -> PathBuf {
    cx.paths.system(format!("/var/cache/fspec/keys/{}.asc", r.name))
}

/// rpm names an imported key `gpg-pubkey-<last 8 hex digits of the fingerprint>`.
fn key_package(fingerprint: &str) -> String {
    format!("gpg-pubkey-{}", fingerprint[fingerprint.len() - 8..].to_ascii_lowercase())
}

/// Download the repo's key into the cache and check its fingerprint. A rooted apply's runner
/// prints nothing, so there the check is left to the live apply. A key that cannot be fetched
/// (the host is down, or a filtering proxy intercepts TLS) leaves no key in the cache, so the
/// repo is deferred; a key with the wrong fingerprint fails the apply.
pub(crate) fn fetch_key(cx: &Cx, r: &Repo) -> Result<()> {
    let (Some(url), Some(want)) = (&r.key, &r.fingerprint) else { return Ok(()) };
    let path = key_path(cx, r);
    let bytes = match cx.fetch.get(url) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("fspec: repo:{}: fetching its key failed, deferring the repo: {e:#}", r.name);
            remove_any(&path)?;
            return Ok(());
        }
    };
    let home = cx.paths.system("/var/cache/fspec/gnupg");
    for dir in [&home, &cx.paths.system("/var/cache/fspec/keys")] {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    fs::write(&path, bytes).with_context(|| format!("writing {}", path.display()))?;
    let out = cx.runner.run(
        &Cmd::new("gpg")
            .args(["--batch", "--with-colons", "--show-keys"])
            .arg(path.display().to_string())
            .env("GNUPGHOME", home.display().to_string()),
    )?;
    let got: Vec<&str> = out
        .stdout
        .lines()
        .filter_map(|l| l.strip_prefix("fpr:"))
        .filter_map(|l| l.split(':').find(|f| !f.is_empty()))
        .collect();
    let rooted = cx.paths.root != std::path::Path::new("/");
    match got.first() {
        Some(f) if f.eq_ignore_ascii_case(want) => Ok(()),
        Some(f) => bail!("repo:{}: {url} has fingerprint {f}, the spec pins {want}", r.name),
        None if rooted && out.status == 0 && out.stdout.is_empty() => Ok(()),
        None => bail!("repo:{}: gpg found no key in {url}: {}", r.name, out.stderr.trim()),
    }
}

/// Import the key and add the repo, replacing a repo of the same alias at another URL. Returns
/// why the repo was deferred instead: its key could not be fetched, or its metadata cannot be
/// refreshed. A deferred repo is left disabled, so the distro upgrade and the other repos still
/// work, and the next apply tries it again.
pub(crate) fn add_repo(cx: &Cx, journal: &mut Journal, r: &Repo) -> Result<Option<String>> {
    if let Some(f) = &r.fingerprint {
        let key = key_path(cx, r);
        if !key.exists() {
            disable(cx, journal, r)?;
            return Ok(Some(format!("its key {} could not be fetched", r.key.as_deref().unwrap_or_default())));
        }
        let pkg = key_package(f);
        if cx.runner.run(&Cmd::new("rpm").args(["-q", &pkg]))?.status != 0 {
            journal.record(Undo::Run { cmd: Cmd::new("rpm").args(["-e", "--allmatches", &pkg]) })?;
            cx.runner.check(&Cmd::new("rpm").arg("--import").arg(key.display().to_string()))?;
        }
    }
    match repos(cx).into_iter().find(|k| k.alias == r.name) {
        Some(k) if k.url == r.url && k.enabled => return Ok(None),
        Some(k) => {
            journal.record(Undo::Run { cmd: add(&k.url, &k.alias) })?;
            cx.runner.check(&remove(&r.name))?;
        }
        None => {}
    }
    journal.record(Undo::Run { cmd: remove(&r.name) })?;
    let added = cx.runner.run(&add(&r.url, &r.name))?;
    if added.status != 0 {
        let why = added.stderr.lines().chain(added.stdout.lines()).find(|l| !l.trim().is_empty()).unwrap_or("");
        return Ok(Some(format!("adding it failed: {}", why.trim())));
    }
    let refresh = cx.runner.run(&zypper_refresh([r.name.as_str()]))?;
    if refresh.status != 0 {
        cx.runner.check(&zypper(["modifyrepo", "--disable"]).arg(&r.name))?;
        let why = refresh.stderr.lines().chain(refresh.stdout.lines()).find(|l| !l.trim().is_empty()).unwrap_or("");
        return Ok(Some(format!("refreshing it failed: {}", why.trim())));
    }
    Ok(None)
}

/// Turn off a repo fspec added before, so a deferred repo does not break the other repos.
fn disable(cx: &Cx, journal: &mut Journal, r: &Repo) -> Result<()> {
    if repos(cx).iter().any(|k| k.alias == r.name && k.enabled) {
        journal.record(Undo::Run { cmd: zypper(["modifyrepo", "--enable"]).arg(&r.name) })?;
        cx.runner.check(&zypper(["modifyrepo", "--disable"]).arg(&r.name))?;
    }
    Ok(())
}

/// Whether the repo is configured and enabled, so packages from it can install.
pub(crate) fn repo_enabled(cx: &Cx, alias: &str) -> bool {
    repos(cx).iter().any(|k| k.alias == alias && k.enabled)
}

/// Of `names`, the ones whose installed build zypper matches to a repo other than `alias`: the
/// distro's build of a package often has the same version as the third-party one (openSUSE's and
/// Packman's ffmpeg), so the version alone cannot tell them apart. A build no repo carries any
/// more, after the vendor moved on, matches only `(System Packages)` and does not count.
pub(crate) fn from_another_repo(cx: &Cx, alias: &str, names: &[String]) -> Result<Vec<String>> {
    let out = cx.runner.run(&zypper(["-x", "search", "--match-exact", "-s", "-i"]).args(names))?;
    // 104 is zypper's "no matching items found".
    if !matches!(out.status, 0 | 104 | REPOS_SKIPPED) {
        bail!("zypper search for repo:{alias} failed ({}): {}", out.status, out.stderr.trim());
    }
    let name = repos(cx).into_iter().find(|r| r.alias == alias).map_or_else(|| alias.to_string(), |r| r.name);
    let attr = |line: &str, key: &str| -> Option<String> {
        Some(line.split(&format!(r#" {key}=""#)).nth(1)?.split('"').next()?.to_string())
    };
    let installed: Vec<(String, String)> = out
        .stdout
        .lines()
        .filter(|l| l.contains("<solvable ") && l.contains(r#"status="installed""#))
        .filter_map(|l| Some((attr(l, "name")?, attr(l, "repository")?)))
        .collect();
    Ok(names
        .iter()
        .filter(|n| {
            let repos: Vec<&str> = installed.iter().filter(|(i, _)| i == *n).map(|(_, r)| r.as_str()).collect();
            !repos.contains(&name.as_str()) && repos.iter().any(|r| *r != "(System Packages)")
        })
        .cloned()
        .collect())
}

/// Remove the repo. Its key stays imported, since other repos may be signed with it.
pub(crate) fn remove_repo(cx: &Cx, journal: &mut Journal, r: &Repo) -> Result<()> {
    if !repos(cx).iter().any(|k| k.alias == r.name) {
        return Ok(());
    }
    journal.record(Undo::Run { cmd: add(&r.url, &r.name) })?;
    cx.runner.check(&remove(&r.name))?;
    Ok(())
}

pub(crate) fn repo_drift(cx: &Cx, r: &Repo) -> Vec<String> {
    match repos(cx).into_iter().find(|k| k.alias == r.name) {
        None => vec![format!("repo {} is missing", r.name)],
        Some(k) if k.url != r.url => vec![format!("repo {} points at {}", r.name, k.url)],
        Some(k) if !k.enabled => vec![format!("repo {} is disabled", r.name)],
        Some(_) => vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dry_run_says_which_versions_go_and_come() {
        let xml = r#"<stream><install-summary>
<to-upgrade>
<solvable type="package" name="gimp" edition="1:3.0-2.1" arch="x86_64" edition-old="1:2.10-1.1" arch-old="x86_64" summary="a &gt; b">
<description>x</description></solvable>
</to-upgrade>
<to-install>
<solvable type="package" name="kernel-default" edition="6.12-1.1" arch="x86_64"/>
<solvable type="pattern" name="base" edition="1-1" arch="x86_64"/>
</to-install>
<to-remove>
<solvable type="package" name="old" edition="1-1" arch="noarch"/>
</to-remove>
<to-change-vendor>
<solvable type="package" name="same" edition="1-1" arch="noarch" edition-old="1-1" arch-old="noarch"/>
</to-change-vendor>
</install-summary></stream>"#;
        let (from, to) = planned(xml);
        assert_eq!(from, ["gimp 2.10-1.1.x86_64"]);
        assert_eq!(to, ["gimp 3.0-2.1.x86_64", "kernel-default 6.12-1.1.x86_64"]);
    }

    #[test]
    fn rolling_repos_are_the_stock_tumbleweed_ones() {
        assert!(is_rolling("http://download.opensuse.org/tumbleweed/repo/oss/"));
        assert!(is_rolling("http://cdn.opensuse.org/tumbleweed/repo/non-oss/"));
        assert!(is_rolling("http://download.opensuse.org/update/tumbleweed/"));
        assert!(!is_rolling("https://download.opensuse.org/history/20261020/tumbleweed/repo/oss/"));
        assert!(!is_rolling("http://codecs.opensuse.org/openh264/openSUSE_Tumbleweed"));
        assert!(!is_rolling("https://download.opensuse.org/repositories/home:x/openSUSE_Tumbleweed/"));
    }

    #[test]
    fn key_package_is_the_short_id() {
        assert_eq!(key_package("3FEF9748469ADBE15DA7CA80AC2D62742012EA22"), "gpg-pubkey-2012ea22");
    }
}
