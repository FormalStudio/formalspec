use std::fs;

use fspec_core::Scope;
use fspec_core::apply::{Backend, apply_scope, plan_scope};
use fspec_core::facts::Init;
use fspec_core::plan::Action;
use fspec_core::runner::Output;
use fspec_core::state::State;
use serde_json::json;

use super::*;
use crate::testutil::{World, desired, resource};

fn agent() -> Resource {
    resource(json!({
        "kind": "service", "name": "syncthing", "exec": "syncthing serve --home '/tmp/a b'", "user": true,
        "restart": "on_failure", "env": {"PATH": "/opt/homebrew/bin"}
    }))
}

#[test]
fn renders_a_service_plist() {
    assert_eq!(plist_path(&agent()), "~/Library/LaunchAgents/fspec.syncthing.plist");
    assert_eq!(
        render(&agent()).unwrap(),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>fspec.syncthing</string>
	<key>ProgramArguments</key>
	<array>
		<string>/usr/bin/env</string>
		<string>syncthing</string>
		<string>serve</string>
		<string>--home</string>
		<string>/tmp/a b</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<dict>
		<key>SuccessfulExit</key>
		<false/>
	</dict>
	<key>EnvironmentVariables</key>
	<dict>
		<key>PATH</key>
		<string>/opt/homebrew/bin</string>
	</dict>
</dict>
</plist>"#
    );
}

#[test]
fn shell_syntax_goes_through_sh() {
    let r =
        resource(json!({"kind": "service", "name": "x", "exec": "tail -f /var/log/a | logger", "restart": "always"}));
    let text = render(&r).unwrap();
    assert!(text.contains(
        "<string>/bin/sh</string>\n\t\t<string>-c</string>\n\t\t<string>tail -f /var/log/a | logger</string>"
    ));
    assert!(text.contains("<key>KeepAlive</key>\n\t<true/>"));
    assert_eq!(plist_path(&r), "/Library/LaunchDaemons/fspec.x.plist");

    let abs = resource(json!({"kind": "service", "name": "x", "exec": "/usr/bin/true"}));
    assert!(render(&abs).unwrap().contains("<array>\n\t\t<string>/usr/bin/true</string>\n\t</array>"));
}

#[test]
fn renders_a_timer_plist() {
    let r = resource(json!({"kind": "timer", "name": "backup", "exec": "/opt/backup.sh", "schedule": "0 9,17 * * 1"}));
    let text = render(&r).unwrap();
    assert!(!text.contains("RunAtLoad"));
    let expected = "<key>StartCalendarInterval</key>\n\t<array>\n\t\t<dict>\n\t\t\t<key>Minute</key>\n\t\t\t<integer>0</integer>\n\
        \t\t\t<key>Hour</key>\n\t\t\t<integer>9</integer>\n\t\t\t<key>Weekday</key>\n\t\t\t<integer>1</integer>\n\t\t</dict>\n\
        \t\t<dict>\n\t\t\t<key>Minute</key>\n\t\t\t<integer>0</integer>\n\t\t\t<key>Hour</key>\n\t\t\t<integer>17</integer>";
    assert!(text.contains(expected), "{text}");
}

#[test]
fn check_rejects_systemd_extras_and_bad_schedules() {
    let w = World::darwin();
    let cx = w.cx(Scope::System);
    let with_extras =
        resource(json!({"kind": "service", "name": "s", "exec": "x", "systemd": {"MemoryMax": "1G", "unit": {}}}));
    let err = LaunchdBackend.check(&cx, &with_extras).unwrap_err().to_string();
    assert_eq!(
        err,
        "service:s sets `systemd` (MemoryMax, unit), which only systemd supports, and this host uses launchd"
    );

    let runit = reject_init_extras(Init::Runit, &with_extras).unwrap_err().to_string();
    assert!(runit.contains("`systemd`") && runit.ends_with("this host uses runit"), "{runit}");
    assert!(reject_init_extras(Init::Runit, &agent()).is_ok());

    let range = resource(json!({"kind": "timer", "name": "t", "exec": "x", "schedule": "*/2 */2 * * *"}));
    let err = LaunchdBackend.check(&cx, &range).unwrap_err();
    assert!(format!("{err:#}").contains("calendar entries"), "{err:#}");
    let both = resource(json!({"kind": "timer", "name": "t", "exec": "x", "schedule": "0 0 1 * 1"}));
    assert!(LaunchdBackend.check(&cx, &both).is_err());
}

#[test]
fn drift_reports_an_edited_plist() {
    let w = World::darwin();
    let backends: &[&dyn Backend] = &[&LaunchdBackend];
    let want = vec![desired(resource(json!({"kind": "service", "name": "web", "exec": "/bin/web"})))];
    apply_scope(&w.cx(Scope::System), backends, &want).unwrap();
    fs::write(w.paths.root.join("Library/LaunchDaemons/fspec.web.plist"), "x").unwrap();
    let state = State::load(&w.paths.system_state_dir().join("state.json")).unwrap();
    let p = plan_scope(&w.cx(Scope::System), backends, &want, &state).unwrap();
    assert_eq!(p.counts(), (0, 1, 0));
}

#[test]
fn launchd_keys_merge_over_the_defaults() {
    let idle = resource(json!({"kind": "service", "name": "usbflux", "exec": "/opt/x", "restart": "always",
        "launchd": {"RunAtLoad": false, "KeepAlive": false, "ThrottleInterval": 30, "WatchPaths": ["/Users/k/Vault"],
            "StandardOutPath": "/tmp/x.log", "ProcessType": "Interactive", "LimitLoadToSessionType": ["Aqua"]}}));
    let text = render(&idle).unwrap();
    assert!(text.contains("<key>RunAtLoad</key>\n\t<false/>"), "{text}");
    assert!(text.contains("<key>KeepAlive</key>\n\t<false/>"), "{text}");
    assert!(text.contains("<key>ThrottleInterval</key>\n\t<integer>30</integer>"));
    assert!(text.contains("<key>WatchPaths</key>\n\t<array>\n\t\t<string>/Users/k/Vault</string>"));
    assert!(text.contains("<key>LimitLoadToSessionType</key>\n\t<array>\n\t\t<string>Aqua</string>"));

    let err = crate::reject_init_extras(Init::Systemd, &idle).unwrap_err().to_string();
    assert!(err.contains("sets `launchd` (KeepAlive"), "{err}");
    let null = resource(json!({"kind": "service", "name": "n", "exec": "x", "launchd": {"Nice": null}}));
    assert!(render(&null).is_err());
}

#[test]
fn a_timer_carries_its_environment() {
    let r = resource(json!({"kind": "timer", "name": "scan", "exec": "/opt/scan", "schedule": "@hourly",
        "env": {"VAULT": "/Users/k/Vault"}}));
    let text = render(&r).unwrap();
    assert!(text.contains("<key>EnvironmentVariables</key>\n\t<dict>\n\t\t<key>VAULT</key>"), "{text}");
}

/// A launchd that keeps state: which jobs are registered and what `print` answers for each, how
/// long a booted-out job takes to go, and what the next bootstraps of a label return.
///
/// It follows launchd on macOS 27.2.1 (26B131), seen with a throwaway agent in a gui domain:
/// `bootout` returns 0 at once; `print` then shows the job with `state = SIGTERMed` and its old
/// pid until the process exits, or launchd kills it at its exit timeout, and only after that
/// exits 113; a `bootstrap` in that window exits 5 ("Input/output error"); a job's pgid is its
/// pid; and a `launchctl` started in its own process group outlives a SIGINT sent to the
/// reloader's group, which goes on to bootstrap the job.
#[derive(Default)]
struct Launchd {
    s: std::sync::Mutex<Fake>,
}

#[derive(Default)]
struct Fake {
    jobs: std::collections::BTreeMap<String, FakeJob>,
    /// gui domains with a session; `system` always has one.
    sessions: Vec<String>,
    /// Per label, what the next bootstraps return: 0 loads the job, anything else is the exit status.
    bootstraps: std::collections::BTreeMap<String, std::collections::VecDeque<i32>>,
    /// Probes a booted-out job stays registered for.
    teardown: u32,
    print_fails: Option<i32>,
    domain_fails: Option<i32>,
    /// The status `bootout` exits with, and whether launchd tears the job down anyway.
    bootout_fails: Option<(i32, bool)>,
    /// Signals the fake sends this process from inside `bootout`.
    bootout_signals: Vec<i32>,
    /// [`SEEN`] at each bootstrap that loaded a job.
    seen_at_load: Vec<i32>,
    /// Per `launchctl` verb, how many of its next calls die by a signal before doing anything.
    killed: std::collections::BTreeMap<&'static str, u32>,
    /// `launchctl` calls on a job that were not started in a process group of their own.
    ungrouped: Vec<String>,
    ps: String,
    /// `lsof` answers by their arguments.
    lsof: std::collections::BTreeMap<String, String>,
    /// The link whose target each bootstrap records, as the store's `current/bin/t3`.
    link: Option<std::path::PathBuf>,
    loads: Vec<String>,
    boot_outs: u32,
    next_pid: u32,
}

struct FakeJob {
    /// The `print` bodies answered in turn; the last one repeats.
    samples: std::collections::VecDeque<String>,
    leaving: Option<u32>,
}

impl Launchd {
    fn with_session() -> Launchd {
        let l = Launchd::default();
        l.s.lock().unwrap().sessions.push("gui/501".into());
        l
    }

    fn set(&self, target: &str, samples: &[String]) {
        let job = FakeJob { samples: samples.iter().cloned().collect(), leaving: None };
        self.s.lock().unwrap().jobs.insert(target.into(), job);
    }

    fn pid(&self, target: &str) -> Option<String> {
        let s = self.s.lock().unwrap();
        let j = s.jobs.get(target)?;
        prop(j.samples.back()?, "pid").map(str::to_owned)
    }

    fn registered(&self, target: &str) -> bool {
        self.s.lock().unwrap().jobs.get(target).is_some_and(|j| j.leaving.is_none())
    }
}

fn running(pid: u32) -> String {
    format!("\tstate = running\n\tprogram = /opt/fspec/current/bin/t3\n\tpid = {pid}\n\texit timeout = 5\n")
}

const DEAD: &str = "\tstate = spawn scheduled\n\tprogram = /opt/fspec/current/bin/t3\n\texit timeout = 5\n\
    \tlast exit code = 78: EX_CONFIG\n\tLWCR = {\n\t\tpid = 9\n\t}\n";

impl fspec_core::runner::Runner for Launchd {
    fn run(&self, cmd: &Cmd) -> Result<Output> {
        let a: Vec<&str> = cmd.args.iter().map(String::as_str).collect();
        if let ["launchd-reload", domain, label, plist] = a.as_slice() {
            let job = Job { domain: (*domain).into(), label: (*label).into(), plist: plist.into(), owner: None };
            let done = reload::reload(self, false, &job)?;
            let status = if done == Reloaded::Done { 0 } else { 1 };
            return Ok(Output { status, stderr: format!("{done:?}"), ..Output::default() });
        }
        let mut s = self.s.lock().unwrap();
        let out = |status: i32, stdout: String| Ok(Output { status, stdout, ..Output::default() });
        if cmd.program == "launchctl" && a.iter().any(|x| x.contains("/fspec.")) {
            if !cmd.own_group {
                s.ungrouped.push(cmd.to_string());
            }
            if let Some(n) = s.killed.get_mut(a[0]).filter(|n| **n > 0) {
                *n -= 1;
                return out(-1, String::new());
            }
        }
        match (cmd.program.as_str(), a.as_slice()) {
            ("id", ["-u"]) => out(0, "501\n".into()),
            ("launchctl", ["print", t]) if t.contains("/fspec.") => {
                if let Some(code) = s.print_fails {
                    return out(code, String::new());
                }
                let domain = t.rsplit_once('/').unwrap().0;
                if domain != "system" && !s.sessions.iter().any(|d| d == domain) {
                    return out(112, String::new());
                }
                let Some(j) = s.jobs.get_mut(*t) else { return out(113, String::new()) };
                match j.leaving {
                    Some(0) => {
                        s.jobs.remove(*t);
                        return out(113, String::new());
                    }
                    Some(n) => j.leaving = Some(n - 1),
                    None => {}
                }
                let mut body = if j.samples.len() > 1 { j.samples.pop_front().unwrap() } else { j.samples[0].clone() };
                // As macOS 27 shows a job between SIGTERM and its exit.
                if j.leaving.is_some() {
                    body = body.replace("state = running", "state = SIGTERMed");
                }
                out(0, format!("{t} = {{\n{body}}}\n"))
            }
            ("launchctl", ["print", d]) => match s.domain_fails {
                Some(code) => out(code, String::new()),
                None if *d == "system" || s.sessions.iter().any(|x| x == d) => out(0, format!("{d} = {{\n}}\n")),
                None => out(112, String::new()),
            },
            ("launchctl", ["bootout", t]) => {
                for signal in std::mem::take(&mut s.bootout_signals) {
                    // SAFETY: the test installed a handler for it.
                    unsafe { libc::raise(signal) };
                }
                let (status, goes) = s.bootout_fails.unwrap_or((0, true));
                if !goes {
                    return out(status, String::new());
                }
                s.boot_outs += 1;
                let teardown = s.teardown;
                match s.jobs.get_mut(*t) {
                    None => out(3, String::new()),
                    Some(j) => {
                        j.leaving.get_or_insert(teardown);
                        out(status, String::new())
                    }
                }
            }
            ("launchctl", ["bootstrap", d, path]) => {
                let label = plist::Value::from_file(path)
                    .ok()
                    .and_then(|v| Some(v.as_dictionary()?.get("Label")?.as_string()?.to_owned()))
                    .unwrap_or_default();
                let next = s.bootstraps.get_mut(&label).and_then(|q| q.pop_front()).unwrap_or(0);
                if next != 0 {
                    return out(next, String::new());
                }
                let t = format!("{d}/{label}");
                if s.jobs.contains_key(&t) {
                    return out(5, String::new());
                }
                s.next_pid += 1;
                let pid = 100 + s.next_pid;
                let with = s.link.as_ref().and_then(|l| fs::read_link(l).ok());
                let with = with.map(|p| p.display().to_string()).unwrap_or_default();
                s.loads.push(format!("{t} {with}"));
                s.seen_at_load.push(SEEN.load(std::sync::atomic::Ordering::SeqCst));
                s.jobs.insert(t, FakeJob { samples: [running(pid)].into(), leaving: None });
                out(0, String::new())
            }
            ("ps", _) => out(0, s.ps.clone()),
            ("lsof", _) => out(0, s.lsof.get(&a.join(" ")).cloned().unwrap_or_default()),
            _ => out(0, String::new()),
        }
    }
}

fn cx<'a>(w: &'a World, l: &'a Launchd, scope: Scope) -> fspec_core::apply::Cx<'a> {
    let mut cx = w.cx(scope);
    cx.runner = l;
    cx
}

fn t3(restart: &str) -> Resource {
    service("t3", restart, json!({}))
}

fn service(name: &str, restart: &str, launchd: serde_json::Value) -> Resource {
    resource(json!({"kind": "service", "name": name, "exec": "/opt/fspec/current/bin/t3 serve", "user": true,
        "restart": restart, "launchd": launchd}))
}

/// The store holds `aaa-t3` and `bbb-t3`, `current` points at `bbb-t3`, and pid 42 runs `aaa-t3`.
fn store(w: &World, l: &Launchd) {
    let store = w.paths.fspec_root().join("store");
    for id in ["aaa-t3", "bbb-t3"] {
        fs::create_dir_all(store.join(id).join("bin")).unwrap();
        fs::write(store.join(id).join("bin/t3"), "").unwrap();
    }
    let bin = w.paths.fspec_root().join("current/bin");
    fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink("../../store/bbb-t3/bin/t3", bin.join("t3")).unwrap();
    let mut s = l.s.lock().unwrap();
    s.link = Some(bin.join("t3"));
    for (pid, package) in [(42, "aaa-t3"), (43, "aaa-t3")] {
        s.lsof.insert(
            format!("-a -p {pid} -d txt -Fn"),
            format!("p{pid}\nftxt\nn/opt/fspec/store/{package}/bin/t3\nftxt\nn/usr/lib/dyld\n"),
        );
    }
}

/// `want` applied, then each job's process replaced by one running the old package.
fn applied_stale(w: &World, l: &Launchd, want: &[fspec_core::Desired]) -> Vec<Entry> {
    store(w, l);
    let cx = cx(w, l, Scope::User);
    apply_scope(&cx, &[&LaunchdBackend], want).unwrap();
    for (d, pid) in want.iter().zip([42, 43]) {
        l.set(&format!("gui/501/{}", label(&d.resource)), &[running(pid)]);
    }
    let state = State::load(&cx.state_dir().join("state.json")).unwrap();
    state.entries.values().cloned().collect()
}

fn refresh(w: &World, l: &Launchd, entries: &[Entry]) -> Result<Records> {
    let cx = cx(w, l, Scope::User);
    let mut journal = fspec_core::journal::Journal::begin(&cx.state_dir(), 99).unwrap();
    let got = LaunchdBackend.refresh(&cx, entries, &mut journal);
    journal.finish().unwrap();
    got
}

#[test]
fn a_stale_agent_is_reloaded_and_comes_back_on_the_new_package() {
    let (w, l) = (World::darwin(), Launchd::with_session());
    let want = [desired(t3("always"))];
    applied_stale(&w, &l, &want);
    let cx = cx(&w, &l, Scope::User);
    let state = State::load(&cx.state_dir().join("state.json")).unwrap();
    let p = plan_scope(&cx, &[&LaunchdBackend], &want, &state).unwrap();
    assert_eq!(
        p.changes[0].action,
        Action::Drift { notes: vec!["fspec.t3 runs aaa-t3, the store now has bbb-t3".into()] }
    );
    apply_scope(&cx, &[&LaunchdBackend], &want).unwrap();
    assert!(l.registered("gui/501/fspec.t3"));
    assert_ne!(l.pid("gui/501/fspec.t3").as_deref(), Some("42"));
    assert_eq!(l.s.lock().unwrap().loads.last().unwrap(), "gui/501/fspec.t3 ../../store/bbb-t3/bin/t3");

    // A package the same apply replaced is caught by the refresh after the commit.
    let entries: Vec<Entry> = state.entries.values().cloned().collect();
    l.set("gui/501/fspec.t3", &[running(42)]);
    assert!(refresh(&w, &l, &entries).unwrap().is_empty());
    assert_ne!(l.pid("gui/501/fspec.t3").as_deref(), Some("42"));
}

#[test]
fn a_job_the_apply_runs_in_is_never_booted_out() {
    let (w, l) = (World::darwin(), Launchd::with_session());
    let entries = applied_stale(&w, &l, &[desired(t3("always"))]);
    let me = std::process::id();
    l.s.lock().unwrap().ps = format!("1 0 1 /sbin/launchd\n42 1 42 /opt/fspec/current/bin/t3\n{me} 42 {me} fspec\n");
    let records = refresh(&w, &l, &entries).unwrap();
    let why = records[&t3("always").key()]["pending"].as_str().unwrap().to_owned();
    assert!(why.contains("this apply runs inside it or reaches the host through it (pid 42)"), "{why}");
    assert!(why.contains("`launchctl bootout gui/501/fspec.t3`"), "{why}");
    assert_eq!(l.pid("gui/501/fspec.t3").as_deref(), Some("42"));
    assert_eq!(l.s.lock().unwrap().boot_outs, 0);

    // Through a proxy in front of sshd: the apply's ssh connection comes from loopback port 5555,
    // which pid 42 holds.
    {
        let mut s = l.s.lock().unwrap();
        s.ps = format!(
            "1 0 1 /sbin/launchd\n42 1 42 /opt/fspec/current/bin/t3\n300 1 300 /usr/libexec/sshd-session\n\
             {me} 300 {me} fspec\n"
        );
        let conn = format!("p300\nf5\nn127.0.0.1:{}->127.0.0.1:5555\n", reload::ssh_port());
        s.lsof.insert("-nP -a -p 300 -iTCP -Fn".into(), conn);
        s.lsof.insert("-nP -t -iTCP@127.0.0.1:5555".into(), "300\n42\n".into());
    }
    let records = refresh(&w, &l, &entries).unwrap();
    assert!(records[&t3("always").key()]["pending"].as_str().unwrap().contains("(pid 42)"));
    assert_eq!(l.pid("gui/501/fspec.t3").as_deref(), Some("42"));

    // A changed plist is written, and the job keeps running until an apply from outside it.
    let changed = service("t3", "always", json!({"ThrottleInterval": 5}));
    let cx = cx(&w, &l, Scope::User);
    apply_scope(&cx, &[&LaunchdBackend], &[desired(changed.clone())]).unwrap();
    assert!(
        fs::read_to_string(w.paths.home.join("Library/LaunchAgents/fspec.t3.plist"))
            .unwrap()
            .contains("ThrottleInterval")
    );
    assert_eq!(l.pid("gui/501/fspec.t3").as_deref(), Some("42"));
    assert_eq!(l.s.lock().unwrap().boot_outs, 0);

    // Nor is it removed from inside: the apply fails before the bootout and rolls back.
    let err = apply_scope(&cx, &[&LaunchdBackend], &[]).unwrap_err();
    assert!(format!("{err:#}").contains("fspec.t3 was not removed"), "{err:#}");
    assert!(w.paths.home.join("Library/LaunchAgents/fspec.t3.plist").exists());
    assert_eq!(l.pid("gui/501/fspec.t3").as_deref(), Some("42"));
    assert_eq!(l.s.lock().unwrap().boot_outs, 0);
}

#[test]
fn a_reload_waits_out_the_old_registration_and_refused_bootstraps() {
    let (w, l) = (World::darwin(), Launchd::with_session());
    let entries = applied_stale(&w, &l, &[desired(t3("always"))]);
    {
        let mut s = l.s.lock().unwrap();
        s.teardown = 6;
        s.bootstraps.insert("fspec.t3".into(), [37, 5, 37].into());
    }
    assert!(refresh(&w, &l, &entries).unwrap().is_empty());
    assert!(l.registered("gui/501/fspec.t3"));
    assert_ne!(l.pid("gui/501/fspec.t3").as_deref(), Some("42"));

    // A job still unloading past its exit timeout and 30 s fails the apply, and the rollback
    // loads it once it is gone.
    l.set("gui/501/fspec.t3", &[running(42)]);
    l.s.lock().unwrap().teardown = 200;
    let cx = cx(&w, &l, Scope::User);
    let mut journal = fspec_core::journal::Journal::begin(&cx.state_dir(), 99).unwrap();
    let err = LaunchdBackend.refresh(&cx, &entries, &mut journal).unwrap_err();
    let err = format!("{err:#}");
    assert!(err.contains("gui/501/fspec.t3 is still being unloaded after 35s (SIGTERMed, pid 42)"), "{err}");
    assert!(err.contains("run `launchctl bootstrap gui/501 "), "{err}");
    assert!(!l.registered("gui/501/fspec.t3"));
    // The rollback does not boot the stopping job out again, and bootstraps it once it is gone.
    let outs = l.s.lock().unwrap().boot_outs;
    journal.rollback(&l).unwrap();
    assert!(l.registered("gui/501/fspec.t3"));
    assert_eq!(l.s.lock().unwrap().boot_outs, outs);

    // launchd never kills a job whose ExitTimeOut is 0: the wait has its own cap, and nothing is
    // bootstrapped while the old registration is there.
    l.set("gui/501/fspec.t3", &[running(42).replace("exit timeout = 5", "exit timeout = 0")]);
    l.s.lock().unwrap().teardown = 1000;
    let loads = l.s.lock().unwrap().loads.len();
    let err = format!("{:#}", refresh(&w, &l, &entries).unwrap_err());
    assert!(err.contains("still being unloaded after 150s"), "{err}");
    assert!(err.contains("its ExitTimeOut is 0, so launchd never kills it"), "{err}");
    assert_eq!(l.s.lock().unwrap().loads.len(), loads);
}

#[test]
fn a_launchctl_killed_by_a_signal_in_the_reload_window_is_run_again() {
    let (w, l) = (World::darwin(), Launchd::with_session());
    let entries = applied_stale(&w, &l, &[desired(t3("always"))]);
    {
        let mut s = l.s.lock().unwrap();
        s.teardown = 4;
        s.killed = [("print", 2), ("bootstrap", 1)].into();
        s.ungrouped.clear();
    }
    assert!(refresh(&w, &l, &entries).unwrap().is_empty());
    assert!(l.registered("gui/501/fspec.t3"));
    assert_ne!(l.pid("gui/501/fspec.t3").as_deref(), Some("42"));
    let s = l.s.lock().unwrap();
    assert_eq!(s.killed.values().sum::<u32>(), 0);
    assert!(s.ungrouped.is_empty(), "{:?}", s.ungrouped);
}

#[test]
fn an_orphan_in_the_jobs_group_is_protected_and_a_forward_to_the_job_is_not() {
    let (w, l) = (World::darwin(), Launchd::with_session());
    let entries = applied_stale(&w, &l, &[desired(t3("always"))]);
    let me = std::process::id();
    // A shell the job started and left behind, reparented to launchd, still in the job's group.
    l.s.lock().unwrap().ps =
        format!("1 0 1 /sbin/launchd\n42 1 42 /opt/fspec/current/bin/t3\n77 1 42 sh\n{me} 77 42 fspec\n");
    let records = refresh(&w, &l, &entries).unwrap();
    assert!(records[&t3("always").key()]["pending"].as_str().unwrap().contains("(pid 42)"));
    assert_eq!(l.s.lock().unwrap().boot_outs, 0);

    // An ssh session with a `-L` forward to the job: sshd's connection to it is not the one the
    // session came in on, so the job is reloaded.
    {
        let mut s = l.s.lock().unwrap();
        s.ps = format!(
            "1 0 1 /sbin/launchd\n42 1 42 /opt/fspec/current/bin/t3\n300 1 300 /usr/libexec/sshd-session\n\
             {me} 300 {me} fspec\n"
        );
        let port = reload::ssh_port();
        let conns = format!("p300\nf5\nn192.168.1.2:{port}->192.168.1.9:50000\nf9\nn127.0.0.1:50123->127.0.0.1:3774\n");
        s.lsof.insert("-nP -a -p 300 -iTCP -Fn".into(), conns);
        s.lsof.insert("-nP -t -iTCP@127.0.0.1:3774".into(), "300\n42\n".into());
    }
    assert!(refresh(&w, &l, &entries).unwrap().is_empty());
    assert!(l.registered("gui/501/fspec.t3"));
    assert_ne!(l.pid("gui/501/fspec.t3").as_deref(), Some("42"));
}

#[test]
fn a_bootout_that_exits_nonzero_while_launchd_unloads_the_job_still_ends_loaded_or_removed() {
    let (w, l) = (World::darwin(), Launchd::with_session());
    let entries = applied_stale(&w, &l, &[desired(t3("always"))]);
    {
        let mut s = l.s.lock().unwrap();
        s.teardown = 8;
        s.bootout_fails = Some((36, true));
    }
    assert!(refresh(&w, &l, &entries).unwrap().is_empty());
    assert!(l.registered("gui/501/fspec.t3"));
    assert_ne!(l.pid("gui/501/fspec.t3").as_deref(), Some("42"));

    let cx = cx(&w, &l, Scope::User);
    apply_scope(&cx, &[&LaunchdBackend], &[]).unwrap();
    assert!(!w.paths.home.join("Library/LaunchAgents/fspec.t3.plist").exists());
    assert!(!l.registered("gui/501/fspec.t3"));
}

static SEEN: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

extern "C" fn seen(signal: libc::c_int) {
    SEEN.fetch_or(1 << signal, std::sync::atomic::Ordering::SeqCst);
}

#[test]
fn a_signal_between_bootout_and_bootstrap_is_delivered_once_the_job_is_loaded() {
    let (w, l) = (World::darwin(), Launchd::with_session());
    let entries = applied_stale(&w, &l, &[desired(t3("always"))]);
    {
        // Under the lock, so no reload in another test puts back the handler it found.
        let _held = reload::HOLDING.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: the handler only stores to an atomic.
        unsafe {
            libc::signal(libc::SIGINT, seen as *const () as libc::sighandler_t);
            libc::signal(libc::SIGTERM, seen as *const () as libc::sighandler_t);
        }
    }
    {
        let mut s = l.s.lock().unwrap();
        (s.teardown, s.bootout_signals) = (4, vec![libc::SIGTERM, libc::SIGINT]);
        s.seen_at_load.clear();
    }
    assert!(refresh(&w, &l, &entries).unwrap().is_empty());
    assert!(l.registered("gui/501/fspec.t3"));
    assert_eq!(l.s.lock().unwrap().seen_at_load, [0]);
    assert_eq!(SEEN.load(std::sync::atomic::Ordering::SeqCst), 1 << libc::SIGINT | 1 << libc::SIGTERM);
}

#[test]
fn a_plist_launchd_would_refuse_is_never_booted_out() {
    use std::os::unix::fs::PermissionsExt;
    let (w, l) = (World::darwin(), Launchd::with_session());
    let entries = applied_stale(&w, &l, &[desired(t3("always"))]);
    let plist = w.paths.home.join("Library/LaunchAgents/fspec.t3.plist");
    fs::set_permissions(&plist, fs::Permissions::from_mode(0o666)).unwrap();
    let records = refresh(&w, &l, &entries).unwrap();
    let why = records[&t3("always").key()]["pending"].as_str().unwrap().to_owned();
    assert!(why.contains("is writable by its group or others (mode 666)"), "{why}");
    assert_eq!(l.pid("gui/501/fspec.t3").as_deref(), Some("42"));
    assert_eq!(l.s.lock().unwrap().boot_outs, 0);

    fs::set_permissions(&plist, fs::Permissions::from_mode(0o644)).unwrap();
    let uid = std::os::unix::fs::MetadataExt::uid(&fs::metadata(&plist).unwrap());
    let job = |owner, label: &str| Job { domain: "gui/501".into(), label: label.into(), plist: plist.clone(), owner };
    let other = reload::reload(&l, false, &job(Some(uid + 1), "fspec.t3")).unwrap();
    assert!(matches!(&other, Reloaded::Skipped(w) if w.contains(&format!("owned by uid {uid}"))), "{other:?}");
    let label = reload::reload(&l, false, &job(Some(uid), "fspec.other")).unwrap();
    assert!(matches!(&label, Reloaded::Skipped(w) if w.contains("is labelled fspec.t3")), "{label:?}");
    assert_eq!(l.s.lock().unwrap().boot_outs, 0);
}

#[test]
fn a_rollback_loads_jobs_again_after_the_store_is_restored() {
    let (w, l) = (World::darwin(), Launchd::with_session());
    let entries = applied_stale(&w, &l, &[desired(t3("always"))]);
    let link = w.paths.fspec_root().join("current/bin/t3");
    let cx = cx(&w, &l, Scope::User);

    // The store moved `current` from aaa-t3 to bbb-t3 earlier in the same apply.
    fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink("../../store/aaa-t3/bin/t3", &link).unwrap();
    let mut journal = fspec_core::journal::Journal::begin(&cx.state_dir(), 99).unwrap();
    journal.backup(&link).unwrap();
    fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink("../../store/bbb-t3/bin/t3", &link).unwrap();

    assert!(LaunchdBackend.refresh(&cx, &entries, &mut journal).unwrap().is_empty());
    assert_eq!(l.s.lock().unwrap().loads.last().unwrap(), "gui/501/fspec.t3 ../../store/bbb-t3/bin/t3");
    // A transient refusal during the rollback is waited out too.
    l.s.lock().unwrap().bootstraps.insert("fspec.t3".into(), [5].into());
    journal.rollback(&l).unwrap();
    assert!(l.registered("gui/501/fspec.t3"));
    assert_eq!(l.s.lock().unwrap().loads.last().unwrap(), "gui/501/fspec.t3 ../../store/aaa-t3/bin/t3");
}

#[test]
fn a_failure_after_an_earlier_reload_leaves_both_jobs_loaded() {
    let (w, l) = (World::darwin(), Launchd::with_session());
    let want = [desired(t3("always")), desired(service("web", "always", json!({})))];
    applied_stale(&w, &l, &want);
    let cx = cx(&w, &l, Scope::User);
    {
        let mut s = l.s.lock().unwrap();
        s.bootstraps.insert("fspec.t3".into(), [0, 5].into());
        s.bootstraps.insert("fspec.web".into(), [78].into());
    }
    // Both drifted, so both are reloaded in the commit; web's bootstrap fails outright.
    let err = apply_scope(&cx, &[&LaunchdBackend], &want).unwrap_err();
    assert!(format!("{err:#}").contains("rolled back"), "{err:#}");
    assert!(l.registered("gui/501/fspec.t3"));
    assert!(l.registered("gui/501/fspec.web"));
}

#[test]
fn launchd_errors_are_not_read_as_a_missing_job_or_a_logout() {
    let (w, l) = (World::darwin(), Launchd::with_session());
    let want = [desired(t3("always"))];
    let entries = applied_stale(&w, &l, &want);
    let cx = cx(&w, &l, Scope::User);
    let state = State::load(&cx.state_dir().join("state.json")).unwrap();

    l.s.lock().unwrap().print_fails = Some(1);
    let err = plan_scope(&cx, &[&LaunchdBackend], &want, &state).unwrap_err();
    assert!(format!("{err:#}").contains("`launchctl print gui/501/fspec.t3` exited 1"), "{err:#}");
    let records = refresh(&w, &l, &entries).unwrap();
    assert!(records[&t3("always").key()]["pending"].as_str().unwrap().contains("exited 1"));

    let mut s = l.s.lock().unwrap();
    (s.print_fails, s.domain_fails) = (None, Some(1));
    drop(s);
    let err = apply_scope(&cx, &[&LaunchdBackend], &[desired(service("web", "always", json!({})))]).unwrap_err();
    assert!(format!("{err:#}").contains("`launchctl print gui/501` exited 1"), "{err:#}");

    let mut s = l.s.lock().unwrap();
    (s.domain_fails, s.bootout_fails) = (None, Some((1, false)));
    drop(s);
    let records = refresh(&w, &l, &entries).unwrap();
    assert!(records[&t3("always").key()]["pending"].as_str().unwrap().contains("bootout gui/501/fspec.t3` exited 1"));
    assert_eq!(l.pid("gui/501/fspec.t3").as_deref(), Some("42"));
}

/// Whether a plan finds `r` drifted when `print` answers `samples` in turn.
fn drifts(r: Resource, samples: &[String]) -> Option<Vec<String>> {
    let (w, l) = (World::darwin(), Launchd::with_session());
    store(&w, &l);
    let cx = cx(&w, &l, Scope::User);
    let want = [desired(r)];
    apply_scope(&cx, &[&LaunchdBackend], &want).unwrap();
    l.set("gui/501/fspec.t3", samples);
    let state = State::load(&cx.state_dir().join("state.json")).unwrap();
    let p = plan_scope(&cx, &[&LaunchdBackend], &want, &state).unwrap();
    p.changes.first().map(|c| match &c.action {
        Action::Drift { notes } => notes.clone(),
        other => panic!("{other:?}"),
    })
}

#[test]
fn a_job_meant_to_stay_up_without_a_process_drifts() {
    let dead = DEAD.to_owned();
    assert_eq!(
        drifts(t3("always"), std::slice::from_ref(&dead)).unwrap(),
        ["fspec.t3 is not running (spawn scheduled, last exit code 78: EX_CONFIG)"]
    );
    // A long ThrottleInterval is watched for 30 s, not until the respawn.
    let slow: Vec<String> = (0..200).map(|_| dead.clone()).chain([running(55)]).collect();
    assert_eq!(
        drifts(service("t3", "always", json!({"ThrottleInterval": 3600})), &slow).unwrap(),
        [
            "fspec.t3 is not running (spawn scheduled, last exit code 78: EX_CONFIG, watched 30s of its 3600s ThrottleInterval)"
        ]
    );
    let killed = "\tstate = not running\n\tlast terminating signal = Killed: 9\n".to_owned();
    assert_eq!(
        drifts(t3("on_failure"), &[killed]).unwrap(),
        ["fspec.t3 is not running (not running, last terminating signal Killed: 9)"]
    );
    // Not loaded in a session that exists.
    let (w, l) = (World::darwin(), Launchd::with_session());
    let cx = cx(&w, &l, Scope::User);
    let want = [desired(t3("always"))];
    apply_scope(&cx, &[&LaunchdBackend], &want).unwrap();
    l.s.lock().unwrap().jobs.clear();
    let state = State::load(&cx.state_dir().join("state.json")).unwrap();
    let p = plan_scope(&cx, &[&LaunchdBackend], &want, &state).unwrap();
    assert_eq!(p.changes[0].action, Action::Drift { notes: vec!["fspec.t3 is not loaded in gui/501".into()] });
    apply_scope(&cx, &[&LaunchdBackend], &want).unwrap();
    assert!(l.registered("gui/501/fspec.t3"));
}

#[test]
fn a_respawn_in_the_throttle_or_a_job_started_on_demand_is_not_drift() {
    let dead = DEAD.to_owned();
    // A respawn that shows a process that stays.
    assert_eq!(drifts(t3("always"), &[dead.clone(), dead.clone(), dead.clone(), running(55)]), None);
    // A crash loop shows a new short-lived process now and then, which is not one that stays.
    let flapping: Vec<String> = (0..80).map(|i| if i % 3 == 2 { running(200 + i) } else { dead.clone() }).collect();
    assert!(drifts(t3("always"), &flapping).is_some());

    let failed = "\tstate = not running\n\tlast exit code = 1\n".to_owned();
    let done = "\tstate = not running\n\tlast exit code = 0\n".to_owned();
    assert_eq!(drifts(t3("on_failure"), &[done]), None);
    assert_eq!(drifts(t3("no"), std::slice::from_ref(&failed)), None);
    for launchd in [
        json!({"StartInterval": 300}),
        json!({"StartCalendarInterval": {"Hour": 3}}),
        json!({"WatchPaths": ["/Users/u/.claude"]}),
        json!({"RunAtLoad": false}),
        json!({"KeepAlive": {"PathState": {"/tmp/x": true}}}),
    ] {
        assert_eq!(
            drifts(service("t3", "on_failure", launchd.clone()), std::slice::from_ref(&failed)),
            None,
            "{launchd}"
        );
    }
}

#[test]
fn a_job_that_recovered_before_the_commit_is_left_alone() {
    let (w, l) = (World::darwin(), Launchd::with_session());
    store(&w, &l);
    let cx = cx(&w, &l, Scope::User);
    let want = [desired(t3("always"))];
    apply_scope(&cx, &[&LaunchdBackend], &want).unwrap();
    // Dead through the plan's whole throttle wait, then up on the current package.
    let mut samples: Vec<String> = vec![DEAD.to_owned(); 49];
    samples.push(running(101));
    l.set("gui/501/fspec.t3", &samples);
    let state = State::load(&cx.state_dir().join("state.json")).unwrap();
    let p = plan_scope(&cx, &[&LaunchdBackend], &want, &state).unwrap();
    assert_eq!(p.counts(), (0, 1, 0));
    let outs = l.s.lock().unwrap().boot_outs;
    apply_scope(&cx, &[&LaunchdBackend], &want).unwrap();
    assert_eq!(l.s.lock().unwrap().boot_outs, outs);
    assert_eq!(l.pid("gui/501/fspec.t3").as_deref(), Some("101"));
}

#[test]
fn an_agent_of_an_account_nobody_is_logged_in_to_waits_for_its_login() {
    // 112 is an unknown uid's domain; an account that exists and has no session answers 125.
    for code in [None, Some(125)] {
        let (w, l) = (World::darwin(), Launchd::default());
        (l.s.lock().unwrap().print_fails, l.s.lock().unwrap().domain_fails) = (code, code);
        let cx = cx(&w, &l, Scope::User);
        let want = [desired(agent())];
        apply_scope(&cx, &[&LaunchdBackend], &want).unwrap();
        assert!(w.paths.home.join("Library/LaunchAgents/fspec.syncthing.plist").exists());
        assert!(l.s.lock().unwrap().loads.is_empty());
        // Not loaded is not drift: the next login loads it.
        let state = State::load(&cx.state_dir().join("state.json")).unwrap();
        assert!(plan_scope(&cx, &[&LaunchdBackend], &want, &state).unwrap().changes.is_empty());
    }
}

#[test]
fn daemons_load_change_and_unload() {
    let (w, l) = (World::darwin(), Launchd::default());
    let cx = cx(&w, &l, Scope::System);
    let plist = w.paths.root.join("Library/LaunchDaemons/fspec.web.plist");
    let svc = |exec: &str| resource(json!({"kind": "service", "name": "web", "exec": exec}));

    apply_scope(&cx, &[&LaunchdBackend], &[desired(svc("/bin/web"))]).unwrap();
    assert!(l.registered("system/fspec.web"));
    let first = l.pid("system/fspec.web");

    apply_scope(&cx, &[&LaunchdBackend], &[desired(svc("/bin/web2"))]).unwrap();
    assert!(fs::read_to_string(&plist).unwrap().contains("/bin/web2"));
    assert!(l.registered("system/fspec.web"));
    assert_ne!(l.pid("system/fspec.web"), first);

    // A bootstrap launchd refuses for good rolls back to the old plist, loaded again.
    l.s.lock().unwrap().bootstraps.insert("fspec.web".into(), [78].into());
    let err = apply_scope(&cx, &[&LaunchdBackend], &[desired(svc("/bin/web3"))]).unwrap_err();
    assert!(format!("{err:#}").contains("rolled back"), "{err:#}");
    assert!(fs::read_to_string(&plist).unwrap().contains("/bin/web2"));
    assert!(l.registered("system/fspec.web"));

    apply_scope(&cx, &[&LaunchdBackend], &[]).unwrap();
    assert!(!plist.exists());
    assert!(!l.registered("system/fspec.web"));
}
