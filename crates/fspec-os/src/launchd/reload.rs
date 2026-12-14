//! Reloading a loaded launchd job, `launchctl bootout` and then `bootstrap`, so that the apply
//! doing it never leaves the job unloaded: nothing is booted out before launchd could load the
//! plist again or while the apply itself depends on the job, and the bootstrap waits out the old
//! registration instead of giving up on its first refusal.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Result, bail};
use fspec_core::runner::{Cmd, Output, Runner};

/// `launchctl print` of a service that is not in its domain, `bootout` of one that is not loaded,
/// and `print` of a domain that does not exist (an account with no GUI session).
const NOT_FOUND: i32 = 113;
const NOT_LOADED: i32 = 3;
pub(super) const NO_DOMAIN: i32 = 112;
/// What `bootstrap` returns while the old registration is still there (5, EIO, which macOS 27
/// gives until the job has exited) or going (36, EINPROGRESS; 37, EALREADY).
const TRANSIENT: [i32; 3] = [5, 36, 37];
/// launchd's ExitTimeOut when a job sets none.
const EXIT_TIMEOUT: u64 = 20;
const STEP: Duration = Duration::from_millis(250);

/// A launchd job and the plist it loads from.
pub struct Job {
    pub domain: String,
    pub label: String,
    pub plist: PathBuf,
    /// The uid launchd requires to own the plist; `None` skips the check (a rooted run).
    pub owner: Option<u32>,
}

impl Job {
    pub fn target(&self) -> String {
        format!("{}/{}", self.domain, self.label)
    }

    fn bootstrap(&self) -> Cmd {
        Cmd::new("launchctl").args(["bootstrap", &self.domain, &self.plist.to_string_lossy()])
    }

    fn bootout(&self) -> Cmd {
        Cmd::new("launchctl").args(["bootout", &self.target()])
    }
}

/// What `launchctl print` says about a job.
pub(super) enum Probe {
    /// The `print` text.
    Loaded(String),
    Missing,
    /// The job's domain does not exist: its account has no GUI session.
    NoDomain,
    /// Nothing answered, as in a rooted run whose runner only logs commands.
    Unknown,
}

/// Fails on anything but a job that is there or plainly is not, such as a permission error.
pub(super) fn probe(runner: &dyn Runner, target: &str) -> Result<Probe> {
    let out = runner.run(&Cmd::new("launchctl").args(["print", target]))?;
    Ok(match out.status {
        0 if out.stdout.contains(" = {") => Probe::Loaded(out.stdout),
        0 => Probe::Unknown,
        NOT_FOUND => Probe::Missing,
        NO_DOMAIN => Probe::NoDomain,
        s => bail!("`launchctl print {target}` exited {s}: {}", first_line(&out)),
    })
}

/// One of the job's own keys in `print` text. Nested sections indent deeper, so only the job's
/// own keys sit behind one tab.
pub(super) fn prop<'a>(shown: &'a str, key: &str) -> Option<&'a str> {
    shown.lines().find_map(|l| l.strip_prefix('\t')?.strip_prefix(key)?.strip_prefix(" = "))
}

pub(super) fn first_line(out: &Output) -> &str {
    out.stderr.lines().chain(out.stdout.lines()).map(str::trim).find(|l| !l.is_empty()).unwrap_or("")
}

/// How a reload ended.
#[derive(Debug, PartialEq)]
pub enum Reloaded {
    Done,
    /// Nothing was changed: the job is loaded as it was, or not at all if it was not before.
    Skipped(String),
    /// The job was booted out and is not loaded again.
    Failed(String),
}

/// Why `job` must not be booted out now: launchd would refuse its plist, or this apply runs in
/// the job's process tree (an agent on a server the job runs) or reaches the host through it (a
/// tunnel or userspace VPN in front of sshd). Booting it out would kill the apply before the
/// bootstrap, and nothing would load the job again.
pub fn refuse(runner: &dyn Runner, job: &Job) -> Result<Option<String>> {
    if let Some(why) = unloadable(job) {
        return Ok(Some(why));
    }
    let Some(pid) = inside(runner, job)? else { return Ok(None) };
    Ok(Some(format!(
        "{} was not reloaded, since this apply runs inside it or reaches the host through it (pid {pid}); \
         apply from another host, or run `launchctl bootout {}` and `launchctl bootstrap {} {}` from a shell \
         outside it",
        job.label,
        job.target(),
        job.domain,
        job.plist.display()
    )))
}

/// The job's pid, when booting it out would take this apply down with it.
pub fn inside(runner: &dyn Runner, job: &Job) -> Result<Option<u32>> {
    let Probe::Loaded(shown) = probe(runner, &job.target())? else { return Ok(None) };
    let Some(pid) = prop(&shown, "pid").and_then(|p| p.parse::<u32>().ok()) else { return Ok(None) };
    Ok(protected(runner, std::process::id(), ssh_port())?.covers(pid).then_some(pid))
}

/// The port sshd took this session's connection on, the last field of `SSH_CONNECTION`.
pub(super) fn ssh_port() -> u16 {
    let conn = std::env::var("SSH_CONNECTION").unwrap_or_default();
    conn.split_whitespace().nth(3).and_then(|p| p.parse().ok()).unwrap_or(22)
}

/// launchd refuses a plist that is not owned by its domain's user (or root), that the group or
/// others can write, or whose `Label` is another job's.
fn unloadable(job: &Job) -> Option<String> {
    let path = job.plist.display();
    let meta = match fs::metadata(&job.plist) {
        Ok(m) => m,
        Err(e) => return Some(format!("{path} cannot be read: {e}")),
    };
    if meta.mode() & 0o022 != 0 {
        return Some(format!(
            "{path} is writable by its group or others (mode {:o}), so launchd would refuse it",
            meta.mode() & 0o777
        ));
    }
    if let Some(uid) = job.owner
        && meta.uid() != uid
        && meta.uid() != 0
    {
        return Some(format!("{path} is owned by uid {}, not {uid}, so launchd would refuse it", meta.uid()));
    }
    let label = plist::Value::from_file(&job.plist)
        .ok()
        .and_then(|v| Some(v.as_dictionary()?.get("Label")?.as_string()?.to_owned()));
    match label {
        Some(l) if l == job.label => None,
        Some(l) => Some(format!("{path} is labelled {l}, not {}", job.label)),
        None => Some(format!("{path} is not a plist with a Label")),
    }
}

/// Processes a reload must not kill, and their process groups: launchd kills a job's whole
/// group on bootout unless it sets AbandonProcessGroup.
struct Protected {
    pids: BTreeSet<u32>,
    groups: BTreeSet<u32>,
    group_of: BTreeMap<u32, u32>,
}

impl Protected {
    fn covers(&self, job: u32) -> bool {
        self.pids.contains(&job)
            || self.groups.contains(&job)
            || self.group_of.get(&job).is_some_and(|g| self.groups.contains(g))
    }
}

/// `me` and its ancestors, and the local process on the other end of the loopback connection
/// `me` came in on through sshd (to `ssh_port`), with its ancestors: a tunnel or userspace VPN in
/// front of sshd. Forwards over that session are other sshd connections and do not count.
fn protected(runner: &dyn Runner, me: u32, ssh_port: u16) -> Result<Protected> {
    let table = runner.run(&Cmd::new("ps").args(["-axo", "pid=,ppid=,pgid=,comm="]))?.stdout;
    let procs: BTreeMap<u32, (u32, u32, &str)> = table
        .lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let pid = f.next()?.parse().ok()?;
            Some((pid, (f.next()?.parse().ok()?, f.next()?.parse().ok()?, f.next().unwrap_or(""))))
        })
        .collect();
    let lineage = |mut pid: u32| {
        let mut up = vec![pid];
        while let Some(&(parent, _, _)) = procs.get(&pid).filter(|(p, _, _)| *p != pid && *p != 0) {
            if up.contains(&parent) {
                break;
            }
            up.push(parent);
            pid = parent;
        }
        up
    };
    let mut roots = vec![me];
    for pid in lineage(me) {
        let comm = procs.get(&pid).map_or("", |(_, _, c)| c);
        if comm.rsplit('/').next().is_some_and(|c| c.starts_with("sshd")) {
            roots.extend(transport(runner, pid, ssh_port)?);
        }
    }
    let groups = roots.iter().filter_map(|r| procs.get(r).map(|(_, g, _)| *g)).filter(|g| *g > 1).collect();
    Ok(Protected {
        pids: roots.into_iter().flat_map(lineage).collect(),
        groups,
        group_of: procs.iter().map(|(pid, (_, g, _))| (*pid, *g)).collect(),
    })
}

/// The processes holding the far end of `sshd`'s own connection, the one to its listening
/// `ssh_port`, when that far end is on loopback: a proxy in front of sshd.
fn transport(runner: &dyn Runner, sshd: u32, ssh_port: u16) -> Result<Vec<u32>> {
    let pid = sshd.to_string();
    let conns = runner.run(&Cmd::new("lsof").args(["-nP", "-a", "-p", &pid, "-iTCP", "-Fn"]))?.stdout;
    let mut peers = Vec::new();
    for (local, remote) in conns.lines().filter_map(|l| l.strip_prefix('n')?.split_once("->")) {
        let port = |end: &str| end.rsplit_once(':').and_then(|(_, p)| p.parse::<u16>().ok());
        let host = remote.rsplit_once(':').map_or("", |(h, _)| h);
        if port(local) == Some(ssh_port) && (host.starts_with("127.") || host == "[::1]") {
            let owners = runner.run(&Cmd::new("lsof").args(["-nP", "-t", &format!("-iTCP@{remote}")]))?.stdout;
            peers.extend(owners.lines().filter_map(|l| l.trim().parse::<u32>().ok()).filter(|p| *p != sshd));
        }
    }
    Ok(peers)
}

fn exit_timeout(shown: &str) -> u64 {
    prop(shown, "exit timeout").and_then(|t| t.parse().ok()).unwrap_or(EXIT_TIMEOUT)
}

/// `launchctl bootout`, then wait for launchd to take the old registration away. On macOS 27
/// bootout returns at once and the job stays registered (`state = SIGTERMed`) until its process
/// exits, or is killed `exit timeout` seconds after SIGTERM; launchctl can also give up waiting
/// (36) while launchd goes on. Returns why the job is still loaded as it was, which means the
/// bootout did not take; a job being torn down is left to the caller's wait.
pub(super) fn boot_out(runner: &dyn Runner, live: bool, job: &Job, shown: &str) -> Result<Option<String>> {
    let target = job.target();
    let before = prop(shown, "pid").map(str::to_owned);
    let out = runner.run(&job.bootout())?;
    if matches!(out.status, 0 | NOT_LOADED | NOT_FOUND) {
        return Ok(None);
    }
    for _ in 0..(exit_timeout(shown) + 5) * 1000 / STEP.as_millis() as u64 {
        let Probe::Loaded(shown) = probe(runner, &target)? else { return Ok(None) };
        if prop(&shown, "state").is_some_and(|s| s.starts_with("SIG")) {
            return Ok(None);
        }
        if live {
            std::thread::sleep(STEP);
        }
    }
    match probe(runner, &target)? {
        Probe::Loaded(shown) if prop(&shown, "pid").map(str::to_owned) == before => {
            Ok(Some(format!("`{}` exited {}: {}", job.bootout(), out.status, first_line(&out))))
        }
        _ => Ok(None),
    }
}

/// Boot `job` out and bootstrap it again, after [`refuse`] passed. The old registration is gone
/// only once launchd has stopped the process, which takes up to the job's exit timeout, and a
/// bootstrap before that is refused ([`TRANSIENT`]). Those are retried until the timeout and 30 s
/// more have passed. Ends once `print` shows the job registered. `live` is false for a rooted
/// run, which does not wait between tries. SIGINT, SIGTERM and SIGHUP are held until it ends.
pub fn cycle(runner: &dyn Runner, live: bool, job: &Job) -> Result<Reloaded> {
    let target = job.target();
    let _held = Held::start();
    let exit_timeout = match probe(runner, &target)? {
        Probe::NoDomain => return Ok(Reloaded::Done),
        Probe::Loaded(shown) => {
            if let Some(why) = boot_out(runner, live, job, &shown)? {
                return Ok(Reloaded::Skipped(why));
            }
            exit_timeout(&shown)
        }
        Probe::Missing | Probe::Unknown => EXIT_TIMEOUT,
    };
    let bootstrap = job.bootstrap();
    let tries = (exit_timeout + 30) * 1000 / STEP.as_millis() as u64;
    let mut why = format!("{target} was still being unloaded");
    // Once a bootstrap ran, a registered job is the new one: the loop only bootstraps after the
    // old registration is gone, and a refused bootstrap may still have registered it.
    let (mut tried, mut ok) = (false, false);
    for _ in 0..tries {
        match probe(runner, &target)? {
            Probe::Loaded(_) if tried => return Ok(Reloaded::Done),
            Probe::Unknown if ok => return Ok(Reloaded::Done),
            Probe::NoDomain => return Ok(Reloaded::Done),
            // The old registration is still going away.
            Probe::Loaded(_) => {}
            Probe::Missing | Probe::Unknown => {
                let out = runner.run(&bootstrap)?;
                (tried, ok) = (true, out.status == 0);
                if ok {
                    continue;
                }
                why = format!("`{bootstrap}` exited {}: {}", out.status, first_line(&out));
                if !TRANSIENT.contains(&out.status) {
                    return Ok(Reloaded::Failed(why));
                }
            }
        }
        if live {
            std::thread::sleep(STEP);
        }
    }
    Ok(Reloaded::Failed(format!("{target} is not loaded after {}s: {why}", exit_timeout + 30)))
}

const HELD: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];
static CAUGHT: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
/// One holder at a time, so each restores the handlers the one before it found.
pub(super) static HOLDING: std::sync::Mutex<()> = std::sync::Mutex::new(());

extern "C" fn catch(signal: libc::c_int) {
    let _ =
        CAUGHT.compare_exchange(0, signal, std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::SeqCst);
}

/// While a job is booted out, a Ctrl-C or a dropped ssh session must not end fspec before the
/// bootstrap: the handlers are swapped for one that notes the signal, and on drop the old ones
/// come back and the first signal noted is raised again. A blocked mask would not do: it is per
/// thread, and the signal would reach another one. An ignored signal stays ignored.
struct Held {
    old: Vec<(libc::c_int, libc::sigaction)>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl Held {
    fn start() -> Held {
        let lock = HOLDING.lock().unwrap_or_else(|e| e.into_inner());
        let mut old = Vec::new();
        for signal in HELD {
            // SAFETY: sigaction with zeroed structs and a handler that only stores to an atomic.
            unsafe {
                let mut was: libc::sigaction = std::mem::zeroed();
                let mut now: libc::sigaction = std::mem::zeroed();
                now.sa_sigaction = catch as *const () as libc::sighandler_t;
                libc::sigemptyset(&mut now.sa_mask);
                if libc::sigaction(signal, &now, &mut was) == 0 {
                    if was.sa_sigaction == libc::SIG_IGN {
                        libc::sigaction(signal, &was, std::ptr::null_mut());
                    } else {
                        old.push((signal, was));
                    }
                }
            }
        }
        Held { old, _lock: lock }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        for (signal, was) in &self.old {
            // SAFETY: putting back the action `start` replaced.
            unsafe { libc::sigaction(*signal, was, std::ptr::null_mut()) };
        }
        let caught = CAUGHT.swap(0, std::sync::atomic::Ordering::SeqCst);
        if caught != 0 {
            // SAFETY: raising a signal whose handler was just restored.
            unsafe { libc::raise(caught) };
        }
    }
}

/// [`refuse`], then [`cycle`]: the `fspec launchd-reload` a rollback runs once it restored the
/// plist and the store.
pub fn reload(runner: &dyn Runner, live: bool, job: &Job) -> Result<Reloaded> {
    if let Some(why) = refuse(runner, job)? {
        return Ok(Reloaded::Skipped(why));
    }
    cycle(runner, live, job)
}
