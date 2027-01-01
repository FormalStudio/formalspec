use std::path::Path;

use anyhow::{Result, bail};
use fspec_core::apply::{Backend, Cx, Op, Phase, Records};
use fspec_core::facts::Os;
use fspec_core::fex;
use fspec_core::journal::{Adds, Journal, Undo};
use fspec_core::resource::{Pkg, PkgMode, Resource, Source};
use fspec_core::runner::Cmd;
use fspec_core::state::Entry;
use serde_json::Map;

use crate::progress::Flatpak;
use crate::{locked, pkg, query, text};

/// Flatpak apps installed system-wide and pinned to the locked commit.
pub struct FlatpakBackend;

struct App {
    id: String,
    remote: String,
    repo: Option<String>,
}

struct Want {
    app: App,
    /// The locked commit to pin to; `None` for `self_managed`, which installs once.
    pin: Option<String>,
}

fn app(p: &Pkg) -> Result<App> {
    let Source::Flatpak { id, remote, repo } = &p.source else { bail!("pkg:{} is not a flatpak", p.name) };
    Ok(App { id: id.clone().unwrap_or_else(|| p.name.clone()), remote: remote.clone(), repo: repo.clone() })
}

/// The commit to pin. On Aurora `any` is an x86_64 host's, which the ARM ref does not have.
fn locked_commit(cx: &Cx, p: &Pkg) -> Result<Option<String>> {
    let Some(l) = locked(cx, p)? else { return Ok(None) };
    let ours = match cx.facts.is_aurora() {
        true => l.artifacts.get(fex::KEY).or_else(|| l.artifacts.get(&cx.facts.platform())),
        false => l.artifacts.get("any"),
    };
    Ok(ours.and_then(|a| a.commit.clone()))
}

/// The app as this host installs it: the x86_64 ref when the lock runs it under FEX.
fn here(cx: &Cx, p: &Pkg) -> Result<App> {
    let a = app(p)?;
    let fex = cx.facts.is_aurora() && locked(cx, p)?.is_some_and(|l| l.artifacts.contains_key(fex::KEY));
    let id = if fex && !a.id.contains('/') { format!("{}/x86_64/stable", a.id) } else { a.id };
    Ok(App { id, ..a })
}

/// The app a record is about, under the ref it was installed with.
fn installed(e: &Entry) -> Result<App> {
    let a = app(pkg(&e.resource)?)?;
    Ok(App { id: text(&e.record, "id").unwrap_or(a.id), ..a })
}

fn want(cx: &Cx, p: &Pkg) -> Result<Want> {
    let pin = match p.mode {
        PkgMode::Pinned => locked_commit(cx, p)?,
        PkgMode::SelfManaged => None,
    };
    Ok(Want { app: here(cx, p)?, pin })
}

fn install_cmd(a: &App) -> Cmd {
    Cmd::new("flatpak").args(["install", "-y", "--noninteractive", "--system"]).arg(&a.remote).arg(&a.id)
}

fn remote_add_cmd(remote: &str, repo: &str) -> Cmd {
    Cmd::new("flatpak").args(["remote-add", "--if-not-exists", "--system", remote, repo])
}

fn pin_cmd(id: &str, commit: &str) -> Cmd {
    Cmd::new("flatpak").args(["update", "-y", "--noninteractive", "--system"]).arg(format!("--commit={commit}")).arg(id)
}

fn remote_commit_cmd(a: &App) -> Cmd {
    Cmd::new("flatpak").args(["remote-info", "--system", "--show-commit"]).arg(&a.remote).arg(&a.id)
}

fn uninstall_cmd(id: &str) -> Cmd {
    Cmd::new("flatpak").args(["uninstall", "-y", "--noninteractive", "--system"]).arg(id)
}

/// The GL extensions Flatpak apps need to render on the loaded NVIDIA driver, when not installed.
/// Flatpak pulls them in only while it installs or updates a runtime, and the apps here are
/// pinned by commit, so a driver update would otherwise leave them on software rendering.
fn missing_driver_gl(cx: &Cx) -> Result<Vec<String>> {
    let Ok(version) = std::fs::read_to_string(cx.paths.system("/sys/module/nvidia/version")) else {
        return Ok(vec![]);
    };
    let version = version.trim().replace('.', "-");
    let mut missing = vec![];
    for arch in ["GL", "GL32"] {
        let id = format!("org.freedesktop.Platform.{arch}.nvidia-{version}");
        if cx.runner.run(&Cmd::new("flatpak").args(["info", "--system"]).arg(&id))?.status != 0 {
            missing.push(id);
        }
    }
    Ok(missing)
}

fn live_commit(cx: &Cx, id: &str) -> Result<Option<String>> {
    query(cx, &Cmd::new("flatpak").args(["info", "--system", "--show-commit"]).arg(id))
}

/// The refs a transaction adds or updates, from the table flatpak asks to confirm. It has no
/// architecture column when all the refs are native.
pub(super) fn planned(output: &str, native: &str) -> Result<Vec<String>> {
    let (mut refs, mut rows) = (vec![], 0);
    for line in output.lines() {
        let fields: Vec<_> = line.trim_start().split('\t').collect();
        let Some(n) = fields[0].strip_suffix('.').and_then(|n| n.parse::<usize>().ok()) else { continue };
        rows += 1;
        let (id, arch, branch) = match fields.as_slice() {
            [_, _, id, branch, "i" | "u", _, _] => (*id, native, *branch),
            [_, _, id, arch, branch, "i" | "u", _, _] => (*id, *arch, *branch),
            // The old name of an app that was renamed.
            [_, _, _, _, "r", ..] | [_, _, _, _, _, "r", ..] if n == rows => continue,
            _ => bail!("cannot read flatpak change: {line}"),
        };
        if n != rows || [id, arch, branch].iter().any(|s| s.is_empty() || s.contains(['…', '/'])) {
            bail!("incomplete flatpak change: {line}");
        }
        refs.push(format!("{id}/{arch}/{branch}"));
    }
    if rows == 0 {
        bail!("flatpak does not say what it would install");
    }
    Ok(refs)
}

/// What `-y` answers. Flatpak prints no progress with `--noninteractive`, and with `-y` it does not
/// wait for the plan to be journaled.
pub(super) fn answer(prompt: &str) -> Result<Option<&'static str>> {
    if prompt.starts_with("Which do you want to install ") && prompt.ends_with("]: ") {
        return Ok(Some("1"));
    }
    if prompt.ends_with("[Y/n]: ") || prompt.ends_with("[y/n]: ") {
        return Ok(Some("y"));
    }
    if prompt.ends_with("]: ") && prompt.starts_with("Which ") || matches!(prompt, "User: " | "Password: ") {
        bail!("flatpak asks what only a person can answer: {prompt}");
    }
    Ok(None)
}

fn deploy(
    cx: &Cx,
    journal: &mut Journal,
    progress: Flatpak,
    id: &str,
    cmd: Cmd,
    previous: Option<String>,
) -> Result<()> {
    let record = |journal: &mut Journal| -> Result<()> {
        if let Some(prev) = &previous {
            journal.record(Undo::Run { cmd: pin_cmd(id, prev) })?;
        }
        Ok(())
    };
    if !cx.undo_installs {
        record(journal)?;
        return cx.runner.check(&cmd).map(drop);
    }
    let (mut adding, mut read) = (vec![], 0);
    let result = progress.run(cx, cmd, &mut |output, prompt| {
        let answer = answer(prompt)?;
        if answer.is_none() || !prompt.starts_with("Proceed with these changes") {
            return Ok(answer);
        }
        // A remote's authenticator comes in a transaction of its own, ahead of the app's.
        let plan = planned(output.get(read..).unwrap_or(output), &cx.facts.arch)?;
        read = output.len();
        // Confirm this very transaction only after its undo is on disk. A separate
        // --no-deploy would fetch extra data twice and could resolve different refs.
        let list = |columns: &str| Cmd::new("flatpak").args(["list", "--system", "--all", columns]);
        let adds = Adds {
            cmd: Cmd::new("flatpak").args(["uninstall", "-y", "--noninteractive", "--system"]),
            present: list("--columns=ref"),
            users: Some(list("--columns=ref,runtime")),
        };
        adding.push(journal.adds(cx.runner, adds, plan)?);
        record(journal)?;
        Ok(answer)
    });
    if adding.is_empty() && result.is_ok() && live_commit(cx, id)?.is_none() {
        bail!("flatpak did not install {id}");
    }
    for adding in adding {
        adding.unannounced(cx.runner);
    }
    result
}

/// Journaled ahead of the refs and so undone after them: flatpak keeps a remote that has any.
/// Other remotes can show up with this one and stay, since flatpak sets up the distribution's own
/// the first time root changes something.
fn add_remote(cx: &Cx, journal: &mut Journal, remote: &str, repo: &str) -> Result<()> {
    if cx.undo_installs {
        let adds = Adds {
            cmd: Cmd::new("flatpak").args(["remote-delete", "--system"]),
            present: Cmd::new("flatpak").args(["remotes", "--system", "--columns=name"]),
            users: Some(Cmd::new("flatpak").args(["list", "--system", "--all", "--columns=ref,origin"])),
        };
        journal.adds(cx.runner, adds, vec![remote.to_string()])?;
    }
    cx.runner.check(&remote_add_cmd(remote, repo)).map(drop)
}

/// A failed apply keeps what it installed (see `pkgs::run_new`), unless [`Cx::undo_installs`].
fn install(cx: &Cx, journal: &mut Journal, progress: Flatpak, w: &Want) -> Result<Option<String>> {
    if let Some(repo) = &w.app.repo {
        add_remote(cx, journal, &w.app.remote, repo)?;
    }
    // The pin takes a second download only when the remote has moved on.
    let newest = match &w.pin {
        Some(_) if cx.undo_installs => query(cx, &remote_commit_cmd(&w.app))?,
        _ => None,
    };
    let [app, pin] = if w.pin.is_some() && newest != w.pin { progress.split() } else { [progress; 2] };
    deploy(cx, journal, app, &w.app.id, install_cmd(&w.app), None)?;
    let Some(c) = &w.pin else { return live_commit(cx, &w.app.id) };
    if !cx.undo_installs || live_commit(cx, &w.app.id)?.as_ref() != Some(c) {
        deploy(cx, journal, pin, &w.app.id, pin_cmd(&w.app.id, c), None)?;
    }
    Ok(Some(c.clone()))
}

/// Undo order is reverse of record order: install first, then pin back to the old commit.
fn uninstall(cx: &Cx, journal: &mut Journal, a: &App, recorded: Option<String>) -> Result<()> {
    if let Some(c) = live_commit(cx, &a.id)?.or(recorded) {
        journal.record(Undo::Run { cmd: pin_cmd(&a.id, &c) })?;
    }
    journal.record(Undo::Run { cmd: install_cmd(a) })?;
    cx.runner.check(&uninstall_cmd(&a.id))?;
    Ok(())
}

fn adjust(
    cx: &Cx,
    journal: &mut Journal,
    progress: Flatpak,
    w: &Want,
    recorded: Option<String>,
) -> Result<Option<String>> {
    let live = live_commit(cx, &w.app.id)?;
    let Some(c) = &w.pin else { return Ok(live.or(recorded)) };
    if live.as_ref() == Some(c) {
        return Ok(Some(c.clone()));
    }
    deploy(cx, journal, progress, &w.app.id, pin_cmd(&w.app.id, c), live.or(recorded))?;
    Ok(Some(c.clone()))
}

impl Backend for FlatpakBackend {
    fn name(&self) -> &'static str {
        "flatpak"
    }

    fn handles(&self, cx: &Cx, r: &Resource) -> bool {
        cx.facts.os == Os::Linux && matches!(r, Resource::Pkg(Pkg { source: Source::Flatpak { .. }, .. }))
    }

    fn phase(&self) -> Phase {
        Phase::Packages
    }

    fn check(&self, cx: &Cx, r: &Resource) -> Result<()> {
        let p = pkg(r)?;
        if p.mode == PkgMode::Pinned && locked_commit(cx, p)?.is_none() {
            bail!("pkg:{} has no locked flatpak commit; run `fspec update`", p.name);
        }
        Ok(())
    }

    fn drift(&self, cx: &Cx, entry: &Entry) -> Result<Vec<String>> {
        let gl = missing_driver_gl(cx)?.into_iter().map(|id| format!("{id} for the NVIDIA driver is not installed"));
        let p = pkg(&entry.resource)?;
        if p.mode != PkgMode::Pinned {
            return Ok(gl.collect());
        }
        let a = installed(entry)?;
        let output = cx.runner.run(&Cmd::new("flatpak").args(["info", "--system", "--show-commit"]).arg(&a.id))?;
        if output.status != 0 {
            return Ok(vec![format!("{} is not installed", a.id)]);
        }
        let expected = locked_commit(cx, p)?.or_else(|| text(&entry.record, "commit"));
        let live = output.stdout.trim();
        Ok(match expected {
            Some(e) if !live.is_empty() && live != e => vec![format!("commit {live} is installed, {e} is locked")],
            _ => vec![],
        }
        .into_iter()
        .chain(gl)
        .collect())
    }

    fn commit(&self, cx: &Cx, ops: &[Op], _staging: &Path, journal: &mut Journal) -> Result<Records> {
        let chrooted = in_chroot();
        let driver = if chrooted { vec![] } else { missing_driver_gl(cx)? };
        let mut steps = Flatpak::steps(driver.len() + ops.len());
        // A driver newer than Flathub's extensions fails here and stays drift until they ship.
        for (id, progress) in driver.into_iter().zip(&mut steps) {
            let gl = App { id, remote: "flathub".into(), repo: None };
            if let Err(e) = deploy(cx, journal, progress, &gl.id, install_cmd(&gl), None) {
                eprintln!("fspec: {} for the NVIDIA driver: {e:#}", gl.id);
            }
        }
        let mut records = Records::new();
        for (op, progress) in ops.iter().zip(steps) {
            let had = match &op.current {
                Some(e) => Some((installed(e)?, text(&e.record, "commit"))),
                None => None,
            };
            let Some(d) = &op.desired else {
                if let Some((a, commit)) = had {
                    uninstall(cx, journal, &a, commit)?;
                }
                continue;
            };
            if chrooted {
                records.insert(op.key.clone(), fspec_core::apply::deferred("flatpak cannot sandbox in a chroot"));
                continue;
            }
            let w = want(cx, pkg(&d.resource)?)?;
            let commit = match had {
                None => install(cx, journal, progress, &w)?,
                Some((a, commit)) if a.id == w.app.id && a.remote == w.app.remote => {
                    adjust(cx, journal, progress, &w, commit)?
                }
                Some((a, commit)) => {
                    uninstall(cx, journal, &a, commit)?;
                    install(cx, journal, progress, &w)?
                }
            };
            let mut rec = Map::new();
            rec.insert("id".into(), w.app.id.into());
            if let Some(c) = commit {
                rec.insert("commit".into(), c.into());
            }
            records.insert(op.key.clone(), rec);
        }
        if cx.undo_installs && !chrooted {
            Flatpak::finish();
        }
        Ok(records)
    }
}

/// The root an apply runs in is not the one init sees, as in `fspec switch`'s first apply. The
/// kernel refuses a chrooted process new user namespaces, which bwrap needs for an app's
/// extra-data script, so its installs wait for an apply from the booted root.
fn in_chroot() -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata("/proc/1/root"), std::fs::metadata("/")) {
        (Ok(init), Ok(here)) => (init.dev(), init.ino()) != (here.dev(), here.ino()),
        _ => false,
    }
}
