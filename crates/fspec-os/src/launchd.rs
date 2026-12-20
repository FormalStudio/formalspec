//! launchd plists for `service` and `timer` resources.
//!
//! `exec` becomes `ProgramArguments` through [`argv`](crate::argv).
//! Launchd has no ordering between jobs and no description key, so `after` and `description`
//! have no effect there.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use fspec_core::apply::{Backend, Cx, Op, Phase, Records};
use fspec_core::facts::Init;
use fspec_core::journal::{Journal, Undo, remove_any};
use fspec_core::resource::{Restart, Service, Timer};
use fspec_core::runner::Cmd;
use fspec_core::state::Entry;
use fspec_core::{Resource, Scope};
use plist::{Dictionary, Value};
use serde_json::{Map, json};

use crate::cron::Schedule;
use crate::{argv, check_name, read_or_empty, reject_init_extras, write_file};
use reload::{Job, Probe, Reloaded, prop};

mod reload;

pub struct LaunchdBackend;

impl Backend for LaunchdBackend {
    fn name(&self) -> &'static str {
        "launchd"
    }

    fn handles(&self, cx: &Cx, r: &Resource) -> bool {
        cx.facts.init == Init::Launchd && matches!(r, Resource::Service(_) | Resource::Timer(_))
    }

    fn phase(&self) -> Phase {
        Phase::Services
    }

    fn check(&self, cx: &Cx, r: &Resource) -> Result<()> {
        if let Resource::Service(s) = r
            && let Some(s) = crate::distro_unit::of(s)
        {
            return crate::distro_unit::check(Init::Launchd, s);
        }
        reject_init_extras(cx.facts.init, r)?;
        render(r).map(drop)
    }

    fn drift(&self, cx: &Cx, entry: &Entry) -> Result<Vec<String>> {
        let path = plist_path(&entry.resource);
        let mut notes = match read_or_empty(&cx.resolve(&path)?) {
            None => vec![format!("{path} is missing")],
            Some(on_disk) if on_disk != render(&entry.resource)? => vec![format!("{path} was edited")],
            Some(_) => vec![],
        };
        notes.extend(stale(cx, &entry.resource)?);
        Ok(notes)
    }

    fn prepare(&self, _cx: &Cx, ops: &[Op], staging: &Path) -> Result<()> {
        for op in ops.iter().filter(|o| !o.is_removal()) {
            write_file(&staged(staging, op), &render(op.resource())?)?;
        }
        Ok(())
    }

    fn commit(&self, cx: &Cx, ops: &[Op], staging: &Path, journal: &mut Journal) -> Result<Records> {
        let mut records = Records::new();
        for op in ops {
            let r = op.resource();
            let spec_path = plist_path(r);
            let path = cx.resolve(&spec_path)?;
            let job = job(cx, r)?;
            let session = session(cx, r)?;

            if op.is_removal() {
                if session && let Some(pid) = reload::inside(cx.runner, &job)? {
                    bail!(
                        "{} was not removed, since this apply runs inside it or reaches the host through it (pid {pid}); apply from another host",
                        job.label
                    );
                }
                // Replayed after the plist comes back: the job is loaded again.
                journal.record(undo_reload(&job))?;
                journal.backup(&path)?;
                if session
                    && let Probe::Loaded(shown) = reload::probe(cx.runner, &job.target())?
                    && let Some(why) = reload::boot_out(cx.runner, live(cx), &job, &shown)?
                {
                    bail!("{why}");
                }
                remove_any(&path)?;
                continue;
            }

            let rendered = fs::read_to_string(staged(staging, op))?;
            let same = read_or_empty(&path).as_deref() == Some(rendered.as_str());
            let mut rec = Map::new();
            rec.insert("plist".into(), json!(spec_path));
            if !session {
                journal.backup(&path)?;
                write_plist(&path, &rendered)?;
                // An account nobody is logged in to has no gui domain to load an agent into.
                // launchd reads ~/Library/LaunchAgents at its next login, so the plist is enough.
                println!(
                    "{}: written to {spec_path}; {} has no login session, so it loads at the next login",
                    op.key, job.domain
                );
                records.insert(op.key.clone(), rec);
                continue;
            }
            if op.current.is_some() && same {
                // A job that drifted keeps its plist. The plan's sample may have been taken in
                // launchd's restart throttle, so the job is checked again before it is reloaded.
                if let Some(why) = stale(cx, r)? {
                    match reload_journaled(cx, journal, &job)? {
                        Reloaded::Done => println!("{}: restarted, {why}", op.key),
                        Reloaded::Skipped(why) => fspec_core::apply::pending(&mut rec, why),
                        Reloaded::Failed(why) => bail!(why),
                    }
                }
                records.insert(op.key.clone(), rec);
                continue;
            }
            if op.current.is_some() {
                // Replayed after the old plist is restored: the old job is loaded again.
                journal.record(undo_reload(&job))?;
            }
            journal.backup(&path)?;
            write_plist(&path, &rendered)?;
            if op.current.is_none() {
                journal.record(Undo::Run { cmd: Cmd::new("launchctl").args(["bootout", &job.target()]) })?;
            }
            let done = match reload::refuse(cx.runner, &job)? {
                Some(why) => Reloaded::Skipped(why),
                None => reload::cycle(cx.runner, live(cx), &job)?,
            };
            match done {
                Reloaded::Done => {}
                Reloaded::Skipped(why) => fspec_core::apply::pending(&mut rec, why),
                Reloaded::Failed(why) => bail!(why),
            }
            records.insert(op.key.clone(), rec);
        }
        Ok(records)
    }

    /// A reload that booted a job out and could not load it again fails the apply, whose
    /// rollback loads it against the restored store. One that touched nothing leaves the service
    /// pending.
    fn refresh(&self, cx: &Cx, entries: &[Entry], journal: &mut Journal) -> Result<Records> {
        let mut records = Records::new();
        for e in entries {
            let failed = match stale(cx, &e.resource) {
                Err(err) => Some(format!("{err:#}")),
                Ok(None) => None,
                Ok(Some(why)) => match reload_journaled(cx, journal, &job(cx, &e.resource)?)? {
                    Reloaded::Done => {
                        println!("{}: restarted, {why}", e.resource.key());
                        None
                    }
                    Reloaded::Skipped(why) => Some(why),
                    Reloaded::Failed(why) => bail!(why),
                },
            };
            if let Some(failed) = failed {
                let mut rec = e.record.clone();
                fspec_core::apply::pending(&mut rec, failed);
                records.insert(e.resource.key(), rec);
            }
        }
        Ok(records)
    }
}

/// Why a service needs reloading: its job is not loaded in a GUI session that exists, it has no
/// process although it is meant to stay up, or its program now resolves to another store package
/// than the one its process was started from, as after an apply that moved the package's
/// `current` link. Fails when launchd cannot be asked.
fn stale(cx: &Cx, r: &Resource) -> Result<Option<String>> {
    let Resource::Service(s) = r else { return Ok(None) };
    if crate::distro_unit::of(s).is_some() {
        return Ok(None);
    }
    let job = job(cx, r)?;
    let mut shown = match reload::probe(cx.runner, &job.target())? {
        Probe::NoDomain | Probe::Unknown => return Ok(None),
        Probe::Missing => {
            return Ok(session(cx, r)?.then(|| format!("{} is not loaded in {}", job.label, job.domain)));
        }
        Probe::Loaded(shown) => shown,
    };
    if prop(&shown, "pid").is_none()
        && meant_up(s, &shown)
        && let Some(now) = settle(cx, s, &job)?
    {
        shown = now;
    }
    let Some(pid) = prop(&shown, "pid") else {
        if !meant_up(s, &shown) {
            return Ok(None);
        }
        let state = prop(&shown, "state").unwrap_or("no process");
        let last = match (prop(&shown, "last terminating signal"), prop(&shown, "last exit code")) {
            (Some(signal), _) => format!("last terminating signal {signal}"),
            (None, Some(code)) => format!("last exit code {code}"),
            (None, None) => "never exited".into(),
        };
        let watched = match throttle(s) {
            t if t > SETTLE_MAX => format!(", watched {SETTLE_MAX}s of its {t}s ThrottleInterval"),
            _ => String::new(),
        };
        return Ok(Some(format!("{} is not running ({state}, {last}{watched})", job.label)));
    };
    let store = cx.paths.fspec_root().join("store");
    let Some(program) = prop(&shown, "program").filter(|_| store.is_dir()) else { return Ok(None) };
    // `ps` prints the path the process was started by, the `current` link that already points at
    // the new package. lsof lists the executable first among the text files, resolved.
    let txt = cx.runner.run(&Cmd::new("lsof").args(["-a", "-p", pid, "-d", "txt", "-Fn"]))?.stdout;
    let Some(running) = txt.lines().find_map(|l| l.strip_prefix('n')) else { return Ok(None) };
    crate::store_moved(cx, &store, &job.label, running, program)
}

/// Give a job launchd is about to respawn its throttle interval and two seconds to show a process
/// that lives for a second, which a job failing at startup does not. Returns that sample. A
/// longer ThrottleInterval is watched for [`SETTLE_MAX`] seconds only, so a plan stays quick.
fn settle(cx: &Cx, s: &Service, job: &Job) -> Result<Option<String>> {
    let mut seen: Option<(String, u32)> = None;
    for _ in 0..(throttle(s).min(SETTLE_MAX) + 2) * 4 {
        let Probe::Loaded(shown) = reload::probe(cx.runner, &job.target())? else { return Ok(None) };
        seen = match (seen, prop(&shown, "pid")) {
            (Some((p, n)), Some(q)) if p == q => Some((p, n + 1)),
            (_, Some(q)) => Some((q.to_owned(), 1)),
            (_, None) => None,
        };
        if seen.as_ref().is_some_and(|(_, n)| *n >= 5) {
            return Ok(Some(shown));
        }
        if live(cx) {
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
    }
    Ok(None)
}

const SETTLE_MAX: u64 = 30;

fn throttle(s: &Service) -> u64 {
    s.launchd.get("ThrottleInterval").and_then(|v| v.as_u64()).unwrap_or(10)
}

/// Whether a job is meant to have a process: launchd keeps it alive, or restarts it on failure,
/// starts it at load and on nothing else, and its last run failed. Jobs started on demand (a
/// schedule, watched paths, sockets) and a raw `KeepAlive` dictionary are not judged.
fn meant_up(s: &Service, shown: &str) -> bool {
    const ON_DEMAND: [&str; 8] = [
        "StartInterval",
        "StartCalendarInterval",
        "WatchPaths",
        "QueueDirectories",
        "StartOnMount",
        "Sockets",
        "MachServices",
        "LaunchEvents",
    ];
    let keep = match s.launchd.get("KeepAlive") {
        Some(v) => match v.as_bool() {
            Some(true) => Restart::Always,
            _ => Restart::No,
        },
        None => s.restart,
    };
    match keep {
        Restart::Always => true,
        Restart::OnFailure => {
            s.launchd.get("RunAtLoad").and_then(|v| v.as_bool()) != Some(false)
                && !ON_DEMAND.iter().any(|k| s.launchd.contains_key(*k))
                && failed_run(shown)
        }
        Restart::No => false,
    }
}

/// The last run ended on a signal or a non-zero exit code (`78: EX_CONFIG`).
fn failed_run(shown: &str) -> bool {
    prop(shown, "last terminating signal").is_some()
        || prop(shown, "last exit code")
            .and_then(|c| c.split(':').next()?.trim().parse::<i64>().ok())
            .is_some_and(|c| c != 0)
}

/// Reload a loaded job after [`reload::refuse`] passed, with an undo that loads it again once a
/// rollback restored the store. `kickstart -k` is not enough once the program changed: on macOS
/// 13 and later Background Task Management records each agent and daemon with its executable,
/// and replaces that record under a new UUID when it rescans the plist after the executable
/// changed. A loaded job keeps the UUID it was bootstrapped with, so every respawn asks for the
/// launch constraint of a record that is gone ("Unable to get updated LWCR ... No such process")
/// and fails. A bootstrap registers the plist again and takes the current record.
fn reload_journaled(cx: &Cx, journal: &mut Journal, job: &Job) -> Result<Reloaded> {
    if let Some(why) = reload::refuse(cx.runner, job)? {
        return Ok(Reloaded::Skipped(why));
    }
    journal.record(undo_reload(job))?;
    reload::cycle(cx.runner, live(cx), job)
}

/// Replayed after every other step, so after the store's `current` link and the plist are back:
/// `fspec launchd-reload` boots the job out and loads it again with the same waits.
fn undo_reload(job: &Job) -> Undo {
    // The binary that writes the step, by its store path: a rollback may point `current` at an
    // older fspec.
    let exe = std::env::current_exe().and_then(fs::canonicalize).map_or("fspec".into(), |p| p.display().to_string());
    Undo::Late { cmd: Cmd::new(exe).args(["launchd-reload", &job.domain, &job.label, &job.plist.to_string_lossy()]) }
}

/// launchd refuses a plist its group or others can write, which a umask of 002 would give.
fn write_plist(path: &Path, text: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    write_file(path, text)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o644))
        .with_context(|| format!("setting the mode of {}", path.display()))
}

/// A rooted run only logs commands, so it does not wait between tries.
fn live(cx: &Cx) -> bool {
    cx.paths.root == Path::new("/")
}

fn job(cx: &Cx, r: &Resource) -> Result<Job> {
    let domain = domain(cx, r)?;
    let owner = live(cx).then(|| owner(&domain)).flatten();
    Ok(Job { label: label(r), plist: cx.resolve(&plist_path(r))?, owner, domain })
}

/// The uid launchd requires to own the plists of `domain`.
fn owner(domain: &str) -> Option<u32> {
    match domain {
        "system" => Some(0),
        d => d.strip_prefix("gui/")?.parse().ok(),
    }
}

/// Whether the job's domain exists: always for daemons, for an agent while its account has a GUI
/// session. An ssh login alone has no `gui/<uid>` domain.
fn session(cx: &Cx, r: &Resource) -> Result<bool> {
    if r.scope() == Scope::System {
        return Ok(true);
    }
    let domain = domain(cx, r)?;
    let out = cx.runner.run(&Cmd::new("launchctl").args(["print", &domain]))?;
    match out.status {
        0 => Ok(true),
        reload::NO_DOMAIN | reload::NO_SESSION | 113 => Ok(false),
        s => bail!("`launchctl print {domain}` exited {s}: {}", reload::first_line(&out)),
    }
}

/// `fspec launchd-reload`: the undo step [`undo_reload`] records.
pub fn launchd_reload(domain: &str, label: &str, plist: &Path) -> Result<()> {
    let job = Job { domain: domain.into(), label: label.into(), plist: plist.into(), owner: owner(domain) };
    match reload::reload(&fspec_core::runner::LiveRunner, true, &job)? {
        Reloaded::Done => Ok(()),
        Reloaded::Skipped(why) | Reloaded::Failed(why) => bail!(why),
    }
}

fn staged(staging: &Path, op: &Op) -> std::path::PathBuf {
    staging.join("launchd").join(format!("{}.plist", op.key.to_string().replace(':', "-")))
}

fn name(r: &Resource) -> &str {
    match r {
        Resource::Service(s) => &s.name,
        Resource::Timer(t) => &t.name,
        _ => unreachable!("launchd claims services and timers"),
    }
}

fn label(r: &Resource) -> String {
    format!("fspec.{}", name(r))
}

fn plist_path(r: &Resource) -> String {
    let dir = if r.scope() == Scope::User { "~/Library/LaunchAgents" } else { "/Library/LaunchDaemons" };
    format!("{dir}/{}.plist", label(r))
}

/// `system` for daemons, `gui/<uid>` for the applying user's agents.
fn domain(cx: &Cx, r: &Resource) -> Result<String> {
    if r.scope() == Scope::System {
        return Ok("system".into());
    }
    let out = cx.runner.check(&Cmd::new("id").arg("-u"))?;
    let uid = out.stdout.trim();
    // A rooted run only logs commands, so nothing answers.
    if uid.is_empty() && cx.paths.root != Path::new("/") {
        return Ok("gui/0".into());
    }
    let uid: u32 = uid.parse().with_context(|| format!("`id -u` printed `{uid}`"))?;
    Ok(format!("gui/{uid}"))
}

fn render(r: &Resource) -> Result<String> {
    let (name, kind) = match r {
        Resource::Service(s) => (&s.name, "service"),
        Resource::Timer(t) => (&t.name, "timer"),
        _ => unreachable!("launchd claims services and timers"),
    };
    check_name(kind, name)?;
    let mut d = Dictionary::new();
    d.insert("Label".into(), label(r).into());
    match r {
        Resource::Service(s) => service(s, &mut d)?,
        Resource::Timer(t) => timer(t, &mut d)?,
        _ => unreachable!(),
    }
    let mut out = Vec::new();
    Value::Dictionary(d).to_writer_xml(&mut out)?;
    Ok(String::from_utf8(out)?)
}

fn service(s: &Service, d: &mut Dictionary) -> Result<()> {
    d.insert("ProgramArguments".into(), program_arguments(s.exec())?);
    d.insert("RunAtLoad".into(), true.into());
    match s.restart {
        Restart::No => {}
        Restart::Always => {
            d.insert("KeepAlive".into(), true.into());
        }
        Restart::OnFailure => {
            let mut k = Dictionary::new();
            k.insert("SuccessfulExit".into(), false.into());
            d.insert("KeepAlive".into(), Value::Dictionary(k));
        }
    }
    environment(&s.env, d);
    for (k, v) in &s.launchd {
        d.insert(k.clone(), plist_value(v).with_context(|| format!("launchd.{k}"))?);
    }
    Ok(())
}

fn environment(vars: &BTreeMap<String, String>, d: &mut Dictionary) {
    if !vars.is_empty() {
        let mut env = Dictionary::new();
        for (k, v) in vars {
            env.insert(k.clone(), v.clone().into());
        }
        d.insert("EnvironmentVariables".into(), Value::Dictionary(env));
    }
}

/// A spec value as a plist value: Starlark has no dates or data, so neither does this.
fn plist_value(v: &serde_json::Value) -> Result<Value> {
    use serde_json::Value as J;
    Ok(match v {
        J::Bool(b) => Value::Boolean(*b),
        J::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) => Value::Integer(i.into()),
            (None, Some(f)) => Value::Real(f),
            _ => anyhow::bail!("{n} is out of range"),
        },
        J::String(s) => Value::String(s.clone()),
        J::Array(items) => Value::Array(items.iter().map(plist_value).collect::<Result<_>>()?),
        J::Object(m) => {
            let mut d = Dictionary::new();
            for (k, v) in m {
                d.insert(k.clone(), plist_value(v)?);
            }
            Value::Dictionary(d)
        }
        J::Null => anyhow::bail!("null has no plist form"),
    })
}

fn timer(t: &Timer, d: &mut Dictionary) -> Result<()> {
    d.insert("ProgramArguments".into(), program_arguments(&t.exec)?);
    let schedule = Schedule::parse(&t.schedule).with_context(|| format!("timer {}", t.name))?;
    let intervals = schedule.calendar_intervals().with_context(|| format!("timer {}", t.name))?;
    let list = intervals
        .into_iter()
        .map(|i| {
            let mut e = Dictionary::new();
            for (key, v) in
                [("Minute", i.minute), ("Hour", i.hour), ("Day", i.day), ("Month", i.month), ("Weekday", i.weekday)]
            {
                if let Some(v) = v {
                    e.insert(key.into(), u64::from(v).into());
                }
            }
            Value::Dictionary(e)
        })
        .collect();
    d.insert("StartCalendarInterval".into(), Value::Array(list));
    environment(&t.env, d);
    Ok(())
}

fn program_arguments(exec: &str) -> Result<Value> {
    Ok(Value::Array(argv(exec, &BTreeMap::new())?.into_iter().map(Value::from).collect()))
}

#[cfg(test)]
mod tests;
