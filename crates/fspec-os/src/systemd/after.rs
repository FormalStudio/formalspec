//! Stops and restarts that would end the fspec process asking for them, such as an agent's
//! `fspec apply` on the server a unit runs. A unit of its own does them once fspec exited, so the
//! apply saves its state first and no later apply finds a journal that restarts the server again.

use std::collections::BTreeSet;
use std::fs;

use anyhow::Result;
use fspec_core::apply::Cx;
use fspec_core::runner::{Cmd, Output};

use super::ctl;

/// Where this fspec runs. `pids` is empty where there is no `/proc`.
pub struct Around {
    pids: BTreeSet<u32>,
    cgroup: String,
    /// The outermost fspec: a `sudo` child of an apply is not its end.
    fspec: u32,
}

impl Around {
    /// Climbs from this process and from the others in its cgroup, since a job an agent detached
    /// lost its parents but is still killed with the agent. A login session survives the sshd
    /// above it, so the climb ends there.
    pub fn read(cx: &Cx) -> Result<Around> {
        let read = |path: String| Ok::<_, anyhow::Error>(fs::read_to_string(cx.resolve(&path)?).unwrap_or_default());
        let parent = |pid: u32| -> Result<Option<(String, u32)>> {
            let status = read(format!("/proc/{pid}/status"))?;
            let field = |k: &str| status.lines().find_map(|l| l.strip_prefix(k)).map(str::trim);
            Ok(field("Name:").zip(field("PPid:")).and_then(|(name, p)| Some((name.to_string(), p.parse().ok()?))))
        };
        let me = std::process::id();
        // The root cgroup, all a container may see, holds every process.
        let cgroup = read(format!("/proc/{me}/cgroup"))?;
        let cgroup = cgroup.lines().find_map(|l| l.strip_prefix("0::")).filter(|c| *c != "/").unwrap_or("");

        let mut next = vec![me];
        if !cgroup.is_empty() {
            let peers = read(format!("/sys/fs/cgroup{cgroup}/cgroup.procs"))?;
            next.extend(peers.lines().filter_map(|p| p.parse::<u32>().ok()));
        }
        let mut pids = BTreeSet::new();
        while let Some(pid) = next.pop() {
            if let Some((name, up)) = parent(pid)?
                && !name.starts_with("sshd")
                && pids.insert(pid)
                && up > 1
            {
                next.push(up);
            }
        }

        let (mut fspec, mut at) = (me, me);
        if let Some((own, _)) = parent(me)? {
            while let Some((name, up)) = parent(at)?.filter(|(name, _)| *name == own || name == "sudo") {
                if name == own {
                    fspec = at;
                }
                at = up;
            }
        }
        Ok(Around { pids, cgroup: cgroup.into(), fspec })
    }

    /// Whether stopping `unit` ends this process: it runs in the unit, or in one that systemd stops
    /// along with it.
    pub fn inside(&self, cx: &Cx, user: bool, unit: &str) -> Result<bool> {
        const WITH: [&str; 5] = ["RequiredBy=", "RequisiteOf=", "BoundBy=", "ConsistsOf=", "PropagatesStopTo="];
        let (mut next, mut seen) = (vec![unit.to_string()], BTreeSet::new());
        while let Some(unit) = next.pop().filter(|_| !self.pids.is_empty()) {
            if !seen.insert(unit.clone()) {
                continue;
            }
            let mut args =
                vec!["show", "-p", "MainPID,ControlGroup,RequiredBy,RequisiteOf,BoundBy,ConsistsOf,PropagatesStopTo"];
            args.push(&unit);
            let shown = cx.runner.run(&ctl(user, &args))?.stdout;
            for l in shown.lines() {
                if let Some(pid) = l.strip_prefix("MainPID=") {
                    if pid.parse().is_ok_and(|p| self.pids.contains(&p)) {
                        return Ok(true);
                    }
                } else if let Some(cgroup) = l.strip_prefix("ControlGroup=").filter(|c| c.len() > 1) {
                    if self.cgroup.strip_prefix(cgroup).is_some_and(|rest| rest.is_empty() || rest.starts_with('/')) {
                        return Ok(true);
                    }
                } else if let Some(units) = WITH.iter().find_map(|k| l.strip_prefix(k)) {
                    next.extend(units.split_whitespace().map(String::from));
                }
            }
        }
        Ok(false)
    }

    fn waiter(&self, unit: &str, undoing: bool) -> String {
        let suffix = if unit.ends_with(".service") { "" } else { ".service" };
        format!("fspec-{}-{}-{unit}{suffix}", if undoing { "undo" } else { "after" }, self.fspec)
    }

    /// Takes back what the apply left for `unit`. Succeeds when there is nothing, since a rollback
    /// keeps retrying an undo step that fails.
    pub fn cancel(&self, user: bool, unit: &str) -> Cmd {
        self.stop_waiter(user, unit, false)
    }

    fn stop_waiter(&self, user: bool, unit: &str, undoing: bool) -> Cmd {
        let stop = ctl(user, &["stop"]);
        Cmd::new("/bin/sh").args(["-c", &format!("{stop} '{}' 2>/dev/null || :", self.waiter(unit, undoing))])
    }

    /// Has systemd run `verbs`, each a `systemctl` verb and its unit, once fspec exited. An fspec
    /// that was killed before it saved the apply leaves its journal: then nothing runs, since the
    /// next apply undoes the rest.
    pub fn queue(&self, cx: &Cx, user: bool, unit: &str, verbs: &[(&str, &str)]) -> Result<Output> {
        let has = |file: &str| {
            let path = cx.state_dir().join(file).display().to_string().replace('\'', r"'\''");
            format!("grep -qs '^  \"generation\": {}[^0-9]' '{path}'", cx.generation)
        };
        // An fspec killed between saving the state and removing the journal leaves both.
        let saved = format!("{} && ! {} && exit 0; ", has("journal.json"), has("state.json"));
        self.start_waiter(cx, user, unit, false, &saved, verbs)
    }

    /// What a rollback or a recovery stops or restarts. It holds whatever the apply after it comes
    /// to, so it has a waiter of its own that nothing but a new start of `unit` takes back.
    fn queue_undo(&self, cx: &Cx, user: bool, unit: &str, verbs: &[(&str, &str)]) -> Result<Output> {
        cx.runner.run(&self.cancel(user, unit))?;
        cx.runner.run(&self.stop_waiter(user, unit, true))?;
        self.start_waiter(cx, user, unit, true, "", verbs)
    }

    fn start_waiter(
        &self,
        cx: &Cx,
        user: bool,
        unit: &str,
        undoing: bool,
        check: &str,
        verbs: &[(&str, &str)],
    ) -> Result<Output> {
        // An exited process its parent has not reaped still has a `/proc` entry, with no cmdline.
        let mut script = format!("while grep -qs . /proc/{}/cmdline; do sleep 1; done; {check}", self.fspec);
        let verbs_run: Vec<String> = verbs.iter().map(|(verb, on)| format!("{} '{on}'", ctl(user, &[verb]))).collect();
        script.push_str(&verbs_run.join("; "));
        let name = format!("--unit={}", self.waiter(unit, undoing));
        let cmd = Cmd::new("systemd-run").args(user.then_some("--user")).args([
            "--quiet",
            "--collect",
            &name,
            "/bin/sh",
            "-c",
            &script,
        ]);
        let out = cx.runner.run(&cmd)?;
        if let Some((verb, _)) = verbs.iter().find(|(_, on)| *on == unit).filter(|_| out.status == 0) {
            println!("{unit}: systemd does the {verb} once fspec exits, since it ends the service fspec runs in");
        }
        Ok(out)
    }
}

/// Queues `cmd` when it is a `systemctl stop` or `restart` that would end this process, or the
/// start of a unit that runs around it.
pub fn run(cx: &Cx, cmd: &Cmd, undoing: bool) -> Result<Option<Output>> {
    if cmd.program != "systemctl" {
        return Ok(None);
    }
    let args: Vec<&str> = cmd.args.iter().map(String::as_str).collect();
    let (user, args) = match args.as_slice() {
        ["--user", rest @ ..] => (true, rest),
        rest => (false, rest),
    };
    let [verb @ ("start" | "stop" | "restart"), unit] = args else { return Ok(None) };
    // Starting a distro mount or socket that is already up does nothing, which a restart would not.
    if *verb == "start" && (undoing || !unit.starts_with("fspec-")) {
        return Ok(None);
    }
    let around = Around::read(cx)?;
    if !around.inside(cx, user, unit)? {
        return Ok(None);
    }
    let stop = [("stop", *unit), ("reset-failed", *unit)];
    let restart = [("restart", *unit)];
    let verbs = if *verb == "stop" { &stop[..] } else { &restart[..] };
    if undoing {
        return around.queue_undo(cx, user, unit, verbs).map(Some);
    }
    // It was added by an apply that was cut off, and the recovery left its stop for later.
    if *verb == "start" {
        cx.runner.run(&around.stop_waiter(user, unit, true))?;
    }
    around.queue(cx, user, unit, verbs).map(Some)
}
