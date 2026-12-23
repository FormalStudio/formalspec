use std::fs;

use fspec_core::Scope;
use fspec_core::apply::{Backend, apply_scope, plan_scope};
use fspec_core::facts::Init;
use fspec_core::plan::Action;
use fspec_core::runner::Output;
use serde_json::json;

use super::*;
use crate::testutil::{World, desired, resource};

fn syncthing() -> Resource {
    resource(json!({
        "kind": "service", "name": "syncthing", "exec": "syncthing serve --no-browser", "user": true,
        "restart": "always", "after": ["network", "db", "graphical-session.target"],
        "env": {"A": "1", "B": "say \"hi\" 50%"}, "description": "Sync",
        "systemd": {"MemoryMax": "1G", "CPUQuota": ["50%"], "NoNewPrivileges": true,
                    "unit": {"StartLimitBurst": 5}, "install": {"WantedBy": "graphical-session.target"}}
    }))
}

#[test]
fn renders_a_user_service() {
    let units = units(&syncthing()).unwrap();
    assert_eq!(units.len(), 1);
    assert_eq!(units[0].path, "~/.config/systemd/user/fspec-syncthing.service");
    assert_eq!(
        units[0].content,
        r#"# Managed by fspec. Edits are overwritten on the next apply.

[Unit]
Description=Sync
After=network-online.target
After=fspec-db.service
After=graphical-session.target
StartLimitBurst=5

[Service]
ExecStart=/usr/bin/env syncthing serve --no-browser
Restart=always
Environment="A=1"
Environment="B=say \"hi\" 50%%"
CPUQuota=50%
MemoryMax=1G
NoNewPrivileges=yes

[Install]
WantedBy=graphical-session.target
"#
    );
}

#[test]
fn renders_a_system_service_with_absolute_exec() {
    let r = resource(json!({"kind": "service", "name": "web", "exec": "/usr/bin/web --port 80",
        "restart": "on_failure", "after": ["network"]}));
    let u = &units(&r).unwrap()[0];
    assert_eq!(u.path, "/etc/systemd/system/fspec-web.service");
    assert_eq!(
        u.content,
        "# Managed by fspec. Edits are overwritten on the next apply.\n\n[Unit]\nDescription=web\n\
         After=network-online.target\nWants=network-online.target\n\n[Service]\n\
         ExecStart=/usr/bin/web --port 80\nRestart=on-failure\n\n[Install]\nWantedBy=multi-user.target\n"
    );
}

#[test]
fn renders_a_timer_pair() {
    let r = resource(json!({"kind": "timer", "name": "backup", "exec": "/opt/backup.sh", "schedule": "30 2 * * 1-5"}));
    let us = units(&r).unwrap();
    assert_eq!(us.len(), 2);
    assert_eq!(us[0].path, "/etc/systemd/system/fspec-backup.service");
    assert_eq!(
        us[0].content,
        "# Managed by fspec. Edits are overwritten on the next apply.\n\n[Unit]\n\
         Description=backup (run by fspec-backup.timer)\n\n[Service]\nType=oneshot\nExecStart=/opt/backup.sh\n"
    );
    assert_eq!(us[1].path, "/etc/systemd/system/fspec-backup.timer");
    assert_eq!(
        us[1].content,
        "# Managed by fspec. Edits are overwritten on the next apply.\n\n[Unit]\nDescription=backup schedule\n\n\
         [Timer]\nOnCalendar=Mon..Fri *-*-* 02:30:00\nPersistent=true\n\n[Install]\nWantedBy=timers.target\n"
    );
}

#[test]
fn check_rejects_what_it_cannot_render() {
    let w = World::linux(Init::Systemd);
    let cx = w.cx(Scope::System);
    let bad_cron = resource(json!({"kind": "timer", "name": "t", "exec": "x", "schedule": "0 0 1 * 1"}));
    let err = SystemdBackend.check(&cx, &bad_cron).unwrap_err();
    assert!(format!("{err:#}").contains("both day-of-month and day-of-week"), "{err:#}");

    let bad_extra = resource(json!({"kind": "service", "name": "s", "exec": "x", "systemd": {"unit": "oops"}}));
    let err = SystemdBackend.check(&cx, &bad_extra).unwrap_err();
    assert!(format!("{err:#}").contains("`unit` must be a dict"), "{err:#}");

    let bad_name = resource(json!({"kind": "service", "name": "../x", "exec": "x"}));
    assert!(SystemdBackend.check(&cx, &bad_name).is_err());
}

#[test]
fn claims_only_systemd_hosts() {
    let r = syncthing();
    assert!(SystemdBackend.handles(&World::linux(Init::Systemd).cx(Scope::User), &r));
    assert!(!SystemdBackend.handles(&World::linux(Init::Runit).cx(Scope::User), &r));
    assert!(!SystemdBackend.handles(&World::darwin().cx(Scope::User), &r));
}

fn svc(exec: &str) -> Resource {
    resource(json!({"kind": "service", "name": "web", "exec": exec, "restart": "always"}))
}

#[test]
fn every_new_unit_is_written_before_any_starts() {
    let w = World::linux(Init::Systemd);
    let backends: &[&dyn Backend] = &[&SystemdBackend];
    let needs = resource(json!({"kind": "service", "name": "aura", "exec": "/bin/aura",
        "systemd": {"unit": {"Requires": "fspec-daemon.service"}}}));
    let daemon = resource(json!({"kind": "service", "name": "daemon", "exec": "/bin/daemon"}));
    apply_scope(&w.cx(Scope::System), backends, &[desired(needs), desired(daemon)]).unwrap();
    assert_eq!(
        w.runner.lines(),
        [
            "systemctl daemon-reload",
            "systemctl enable fspec-aura.service",
            "systemctl start fspec-aura.service",
            "systemctl enable fspec-daemon.service",
            "systemctl start fspec-daemon.service",
        ]
    );
}

#[test]
fn add_update_remove_command_sequences() {
    let w = World::linux(Init::Systemd);
    let backends: &[&dyn Backend] = &[&SystemdBackend];
    let unit = w.paths.root.join("etc/systemd/system/fspec-web.service");
    let timer_unit = w.paths.root.join("etc/systemd/system/fspec-job.timer");

    apply_scope(&w.cx(Scope::System), backends, &[desired(svc("/bin/web"))]).unwrap();
    assert!(fs::read_to_string(&unit).unwrap().contains("ExecStart=/bin/web\n"));
    assert_eq!(
        w.runner.lines(),
        ["systemctl daemon-reload", "systemctl enable fspec-web.service", "systemctl start fspec-web.service"]
    );

    w.runner.calls.lock().unwrap().clear();
    apply_scope(&w.cx(Scope::System), backends, &[desired(svc("/bin/web2"))]).unwrap();
    assert!(fs::read_to_string(&unit).unwrap().contains("ExecStart=/bin/web2\n"));
    assert_eq!(w.runner.lines(), ["systemctl daemon-reload", "systemctl restart fspec-web.service"]);

    w.runner.calls.lock().unwrap().clear();
    let job = resource(json!({"kind": "timer", "name": "job", "exec": "/bin/job", "schedule": "@daily"}));
    apply_scope(&w.cx(Scope::System), backends, &[desired(svc("/bin/web2")), desired(job)]).unwrap();
    assert_eq!(
        w.runner.lines(),
        ["systemctl daemon-reload", "systemctl enable fspec-job.timer", "systemctl start fspec-job.timer"]
    );
    assert!(timer_unit.exists());

    w.runner.calls.lock().unwrap().clear();
    apply_scope(&w.cx(Scope::System), backends, &[]).unwrap();
    assert_eq!(
        w.runner.lines(),
        [
            "systemctl stop fspec-web.service",
            "systemctl disable fspec-web.service",
            "systemctl daemon-reload",
            "systemctl reset-failed fspec-web.service",
            "systemctl stop fspec-job.timer",
            "systemctl disable fspec-job.timer",
            "systemctl daemon-reload",
            "systemctl reset-failed fspec-job.service fspec-job.timer",
        ]
    );
    assert!(!unit.exists() && !timer_unit.exists());
    assert!(!w.paths.root.join("etc/systemd/system/fspec-job.service").exists());
}

#[test]
fn a_unit_that_refuses_manual_start_is_only_enabled_and_disabled() {
    let w = World::linux(Init::Systemd);
    let backends: &[&dyn Backend] = &[&SystemdBackend];
    let app = |exec: &str| {
        resource(json!({"kind": "service", "name": "app", "exec": exec,
            "systemd": {"unit": {"RefuseManualStart": true, "RefuseManualStop": true}}}))
    };
    apply_scope(&w.cx(Scope::System), backends, &[desired(app("/bin/app"))]).unwrap();
    assert_eq!(w.runner.lines(), ["systemctl daemon-reload", "systemctl enable fspec-app.service"]);

    w.runner.calls.lock().unwrap().clear();
    apply_scope(&w.cx(Scope::System), backends, &[desired(app("/bin/app2"))]).unwrap();
    assert_eq!(w.runner.lines(), ["systemctl daemon-reload"]);

    w.runner.calls.lock().unwrap().clear();
    apply_scope(&w.cx(Scope::System), backends, &[]).unwrap();
    assert_eq!(
        w.runner.lines(),
        ["systemctl disable fspec-app.service", "systemctl daemon-reload", "systemctl reset-failed fspec-app.service"]
    );
}

#[test]
fn user_units_use_the_user_manager() {
    let w = World::linux(Init::Systemd);
    apply_scope(&w.cx(Scope::User), &[&SystemdBackend], &[desired(syncthing())]).unwrap();
    assert!(w.paths.home.join(".config/systemd/user/fspec-syncthing.service").exists());
    assert_eq!(
        w.runner.lines(),
        [
            "systemctl --user daemon-reload",
            "systemctl --user enable fspec-syncthing.service",
            "systemctl --user start fspec-syncthing.service",
        ]
    );
}

#[test]
fn failed_enable_rolls_back_files_and_replays_undo() {
    let w = World::linux(Init::Systemd);
    let backends: &[&dyn Backend] = &[&SystemdBackend];
    apply_scope(&w.cx(Scope::System), backends, &[desired(svc("/bin/web"))]).unwrap();
    w.runner.calls.lock().unwrap().clear();

    let job = resource(json!({"kind": "timer", "name": "job", "exec": "/bin/job", "schedule": "@daily"}));
    w.runner.respond("systemctl enable fspec-job.timer", Output { status: 1, ..Output::default() });
    let err = apply_scope(&w.cx(Scope::System), backends, &[desired(svc("/bin/web")), desired(job)]).unwrap_err();
    assert!(format!("{err:#}").contains("rolled back"), "{err:#}");
    assert!(!w.paths.root.join("etc/systemd/system/fspec-job.timer").exists());
    assert_eq!(
        w.runner.lines(),
        [
            "systemctl daemon-reload",
            "systemctl enable fspec-job.timer",
            "systemctl stop fspec-job.timer",
            "systemctl disable fspec-job.timer",
            "systemctl daemon-reload",
        ]
    );
    assert_eq!(State::load(&w.paths.system_state_dir().join("state.json")).unwrap().entries.len(), 1);
}

#[test]
fn a_unit_that_will_not_start_stays_owned_and_pending() {
    let w = World::linux(Init::Systemd);
    let backends: &[&dyn Backend] = &[&SystemdBackend];
    let job = resource(json!({"kind": "timer", "name": "job", "exec": "/bin/job", "schedule": "@daily"}));
    let failed = Output { status: 1, stderr: "Job for fspec-web.service failed.\n".into(), ..Output::default() };
    w.runner.respond("systemctl start fspec-web.service", failed.clone());
    let want = [desired(svc("/bin/web")), desired(job.clone())];
    apply_scope(&w.cx(Scope::System), backends, &want).unwrap();
    assert!(w.paths.root.join("etc/systemd/system/fspec-web.service").exists());
    assert!(w.runner.lines().contains(&"systemctl start fspec-job.timer".to_string()));
    assert!(w.runner.lines().contains(&"systemctl reset-failed fspec-web.service".to_string()));
    let state = || State::load(&w.paths.system_state_dir().join("state.json")).unwrap();
    assert_eq!(state().entries.len(), 2);

    // The next plan shows it, and a restart that fails again keeps it pending.
    let p = plan_scope(&w.cx(Scope::System), backends, &want, &state()).unwrap();
    assert!(matches!(&p.changes[..], [c] if c.key.id == "web"
        && matches!(&c.action, Action::Drift { notes } if notes[0].starts_with("not finished: `systemctl start"))));
    w.runner.respond("systemctl restart fspec-web.service", failed);
    apply_scope(&w.cx(Scope::System), backends, &want).unwrap();
    assert_eq!(plan_scope(&w.cx(Scope::System), backends, &want, &state()).unwrap().changes.len(), 1);

    w.runner.responses.lock().unwrap().clear();
    apply_scope(&w.cx(Scope::System), backends, &want).unwrap();
    assert!(plan_scope(&w.cx(Scope::System), backends, &want, &state()).unwrap().changes.is_empty());

    // Dropping the declaration of a pending unit removes it like any owned unit.
    w.runner.respond("systemctl start fspec-web.service", Output { status: 1, ..Output::default() });
    w.runner.respond("systemctl restart fspec-web.service", Output { status: 1, ..Output::default() });
    let edited = [desired(svc("/bin/web2")), desired(job.clone())];
    apply_scope(&w.cx(Scope::System), backends, &edited).unwrap();
    w.runner.calls.lock().unwrap().clear();
    apply_scope(&w.cx(Scope::System), backends, &[desired(job)]).unwrap();
    assert!(w.runner.lines().contains(&"systemctl disable fspec-web.service".to_string()));
    assert!(!w.paths.root.join("etc/systemd/system/fspec-web.service").exists());
}

#[test]
fn drift_reports_edited_and_missing_units() {
    let w = World::linux(Init::Systemd);
    let backends: &[&dyn Backend] = &[&SystemdBackend];
    let want = vec![desired(svc("/bin/web"))];
    apply_scope(&w.cx(Scope::System), backends, &want).unwrap();
    let state = || State::load(&w.paths.system_state_dir().join("state.json")).unwrap();
    assert!(plan_scope(&w.cx(Scope::System), backends, &want, &state()).unwrap().changes.is_empty());

    let unit = w.paths.root.join("etc/systemd/system/fspec-web.service");
    fs::write(&unit, "edited").unwrap();
    let p = plan_scope(&w.cx(Scope::System), backends, &want, &state()).unwrap();
    assert!(matches!(&p.changes[0].action, Action::Drift { notes }
        if notes == &["/etc/systemd/system/fspec-web.service was edited"]));

    fs::remove_file(&unit).unwrap();
    let p = plan_scope(&w.cx(Scope::System), backends, &want, &state()).unwrap();
    assert!(matches!(&p.changes[0].action, Action::Drift { notes } if notes[0].ends_with("is missing")));

    w.runner.calls.lock().unwrap().clear();
    apply_scope(&w.cx(Scope::System), backends, &want).unwrap();
    assert!(unit.exists());
    assert_eq!(w.runner.lines(), ["systemctl daemon-reload", "systemctl restart fspec-web.service"]);
}

#[test]
fn a_display_manager_boots_the_host_to_graphical_and_hands_the_old_default_back() {
    let w = World::linux(Init::Systemd);
    let backends: &[&dyn Backend] = &[&SystemdBackend];
    w.runner.respond("systemctl get-default", Output { stdout: "multi-user.target\n".into(), ..Default::default() });
    let greetd = resource(json!({"kind": "service", "name": "greetd", "display_manager": true}));
    apply_scope(&w.cx(Scope::System), backends, &[desired(greetd.clone())]).unwrap();
    assert_eq!(
        w.runner.lines(),
        ["systemctl enable --force greetd", "systemctl get-default", "systemctl set-default graphical.target"]
    );
    let state = State::load(&w.paths.system_state_dir().join("state.json")).unwrap();
    assert_eq!(state.entries.values().next().unwrap().record["previous_default"], "multi-user.target");

    w.runner.calls.lock().unwrap().clear();
    w.runner.responses.lock().unwrap().clear();
    w.runner.respond("systemctl get-default", Output { stdout: "graphical.target\n".into(), ..Default::default() });
    apply_scope(&w.cx(Scope::System), backends, &[]).unwrap();
    assert_eq!(
        w.runner.lines(),
        ["systemctl disable greetd", "systemctl get-default", "systemctl set-default multi-user.target"]
    );

    let user = resource(json!({"kind": "service", "name": "greetd", "display_manager": true, "user": true}));
    assert!(SystemdBackend.check(&w.cx(Scope::User), &user).is_err());
}

#[test]
fn rolling_back_a_forced_enable_puts_the_alias_it_took_back() {
    let w = World::linux(Init::Systemd);
    let lib = w.paths.root.join("usr/lib/systemd/system");
    fs::create_dir_all(&lib).unwrap();
    fs::write(lib.join("greetd.service"), "[Service]\nExecStart=greetd\n\n[Install]\nAlias=display-manager.service\n")
        .unwrap();
    let etc = w.paths.root.join("etc/systemd/system");
    fs::create_dir_all(&etc).unwrap();
    let alias = etc.join("display-manager.service");
    std::os::unix::fs::symlink("/usr/lib/systemd/system/display-manager-legacy.service", &alias).unwrap();

    let greetd = resource(json!({"kind": "service", "name": "greetd"}));
    let op = Op { key: greetd.key(), desired: Some(desired(greetd.clone())), current: None, drift: vec![] };
    let mut journal = fspec_core::journal::Journal::begin(&w.paths.system_state_dir(), 1).unwrap();
    let Resource::Service(s) = &greetd else { unreachable!() };
    crate::distro_unit::commit(&w.cx(Scope::System), Init::Systemd, &mut journal, &op, s).unwrap();
    fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink("/usr/lib/systemd/system/greetd.service", &alias).unwrap();

    w.runner.calls.lock().unwrap().clear();
    journal.rollback(&w.runner).unwrap();
    assert_eq!(w.runner.lines(), ["systemctl disable greetd", "systemctl daemon-reload"]);
    assert_eq!(fs::read_link(&alias).unwrap().to_str(), Some("/usr/lib/systemd/system/display-manager-legacy.service"));
}

#[test]
fn a_service_without_exec_enables_the_distro_unit() {
    let w = World::linux(Init::Systemd);
    let backends: &[&dyn Backend] = &[&SystemdBackend];
    let gdm = resource(json!({"kind": "service", "name": "gdm"}));
    apply_scope(&w.cx(Scope::System), backends, &[desired(gdm.clone())]).unwrap();
    assert_eq!(w.runner.lines(), ["systemctl enable --force gdm"]);
    assert!(!w.paths.root.join("etc/systemd/system/fspec-gdm.service").exists());

    w.runner.calls.lock().unwrap().clear();
    apply_scope(&w.cx(Scope::System), backends, &[]).unwrap();
    assert_eq!(w.runner.lines(), ["systemctl disable gdm"]);

    w.runner.calls.lock().unwrap().clear();
    let timer = resource(json!({"kind": "service", "name": "app.timer", "user": true}));
    apply_scope(&w.cx(Scope::User), backends, &[desired(timer)]).unwrap();
    assert_eq!(w.runner.lines(), ["systemctl --user enable --force app.timer", "systemctl --user start app.timer"]);

    let bad = resource(json!({"kind": "service", "name": "gdm", "restart": "always"}));
    let err = SystemdBackend.check(&w.cx(Scope::System), &bad).unwrap_err().to_string();
    assert!(err.contains("takes no restart"), "{err}");
}

#[test]
fn distro_units_start_after_the_reload_and_before_the_fspec_units() {
    let w = World::linux(Init::Systemd);
    let backends: &[&dyn Backend] = &[&SystemdBackend];
    // A `.path` that activates an fspec service, and a mount and a socket an fspec service uses,
    // with keys on either side of the fspec services'.
    let distro = |name: &str| desired(resource(json!({"kind": "service", "name": name})));
    let fspec = |name: &str| desired(resource(json!({"kind": "service", "name": name, "exec": "/bin/x"})));
    let want = [
        distro("fspec-uidmap-setuid.path"),
        fspec("app"),
        distro("srv-data.mount"),
        fspec("uidmap-setuid"),
        distro("zz-app.socket"),
    ];
    apply_scope(&w.cx(Scope::System), backends, &want).unwrap();
    assert_eq!(
        w.runner.lines(),
        [
            "systemctl daemon-reload",
            "systemctl enable --force fspec-uidmap-setuid.path",
            "systemctl start fspec-uidmap-setuid.path",
            "systemctl enable --force srv-data.mount",
            "systemctl start srv-data.mount",
            "systemctl enable --force zz-app.socket",
            "systemctl start zz-app.socket",
            "systemctl enable fspec-app.service",
            "systemctl start fspec-app.service",
            "systemctl enable fspec-uidmap-setuid.service",
            "systemctl start fspec-uidmap-setuid.service",
        ]
    );
}

#[test]
fn a_distro_swap_starts_on_a_running_system_and_retries_until_it_is_active() {
    let w = World::linux(Init::Systemd);
    let backends: &[&dyn Backend] = &[&SystemdBackend];
    let swap = vec![desired(resource(json!({"kind": "service", "name": "swap-swapfile.swap"})))];
    let cx = || w.cx(Scope::System);
    let state = || State::load(&w.paths.system_state_dir().join("state.json")).unwrap();

    w.runner.respond(
        "systemctl start swap-swapfile.swap",
        Output { status: 1, stderr: "Job failed.\n".into(), ..Default::default() },
    );
    apply_scope(&cx(), backends, &swap).unwrap();
    assert_eq!(
        w.runner.lines(),
        [
            "systemctl enable --force swap-swapfile.swap",
            "systemctl start swap-swapfile.swap",
            "systemctl reset-failed swap-swapfile.swap"
        ]
    );
    assert!(
        state().entries.values().all(|e| e.record.contains_key("pending")),
        "a unit that did not start is tried again"
    );

    w.runner.calls.lock().unwrap().clear();
    w.runner.responses.lock().unwrap().clear();
    apply_scope(&cx(), backends, &swap).unwrap();
    assert!(w.runner.lines().ends_with(&[
        "systemctl enable --force swap-swapfile.swap".to_string(),
        "systemctl start swap-swapfile.swap".to_string()
    ]));
    assert!(state().entries.values().all(|e| e.record.is_empty()));

    // Enabled by an earlier engine but never started: drift, and apply starts it.
    w.runner.respond("systemctl is-enabled", Output { stdout: "enabled\n".into(), ..Default::default() });
    w.runner.respond("systemctl is-active", Output { stdout: "inactive\n".into(), ..Default::default() });
    let p = plan_scope(&cx(), backends, &swap, &state()).unwrap();
    assert_eq!(p.changes[0].action, Action::Drift { notes: vec!["swap-swapfile.swap is inactive".into()] });

    w.runner.calls.lock().unwrap().clear();
    apply_scope(&cx(), backends, &[]).unwrap();
    assert_eq!(w.runner.lines(), ["systemctl disable swap-swapfile.swap"], "removal leaves it mounted");
}

#[test]
fn a_timer_env_goes_into_its_service() {
    let r = resource(json!({"kind": "timer", "name": "scan", "exec": "/opt/scan", "schedule": "@hourly",
        "env": {"VAULT": "/v"}}));
    assert!(units(&r).unwrap()[0].content.contains("Environment=\"VAULT=/v\"\n"));
}

/// A user `shell.service` whose main process (pid 42) runs `aaa-shell` while the store's
/// `current` link now points at `bbb-shell`. Returns the `/proc/42` directory.
fn stale_shell(w: &World) -> std::path::PathBuf {
    let store = w.paths.fspec_root().join("store");
    for id in ["aaa-shell", "bbb-shell"] {
        fs::create_dir_all(store.join(id).join("bin")).unwrap();
        fs::write(store.join(id).join("bin/shell"), "").unwrap();
    }
    let bin = w.paths.fspec_root().join("current/bin");
    fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink("../../store/bbb-shell/bin/shell", bin.join("shell")).unwrap();
    let proc = w.paths.root.join("proc/42");
    fs::create_dir_all(&proc).unwrap();
    std::os::unix::fs::symlink("/opt/fspec/store/aaa-shell/bin/shell", proc.join("exe")).unwrap();
    w.runner.respond(
        "systemctl --user show -p MainPID -p ExecStart shell.service",
        Output {
            stdout: "MainPID=42\nExecStart={ path=/opt/fspec/current/bin/shell ; argv[]=/opt/fspec/current/bin/shell ; ignore_errors=no }\n".into(),
            ..Default::default()
        },
    );
    proc
}

#[test]
fn a_service_running_a_replaced_store_package_restarts() {
    let w = World::linux(Init::Systemd);
    let backends: &[&dyn Backend] = &[&SystemdBackend];
    let proc = stale_shell(&w);
    let shell = vec![desired(resource(json!({"kind": "service", "name": "shell.service", "user": true})))];
    apply_scope(&w.cx(Scope::User), backends, &shell).unwrap();
    assert_eq!(w.runner.lines(), ["systemctl --user enable --force shell.service"]);

    let cx = w.cx(Scope::User);
    let state = State::load(&cx.state_dir().join("state.json")).unwrap();
    let p = plan_scope(&cx, backends, &shell, &state).unwrap();
    assert_eq!(
        p.changes[0].action,
        Action::Drift { notes: vec!["shell.service runs aaa-shell, the store now has bbb-shell".into()] }
    );
    w.runner.calls.lock().unwrap().clear();
    apply_scope(&cx, backends, &shell).unwrap();
    assert!(w.runner.lines().contains(&"systemctl --user restart shell.service".to_string()));

    // A package the same apply replaced is caught by the refresh after the commit.
    w.runner.calls.lock().unwrap().clear();
    let state = State::load(&cx.state_dir().join("state.json")).unwrap();
    let entries: Vec<Entry> = state.entries.values().cloned().collect();
    let mut journal = fspec_core::journal::Journal::begin(&cx.state_dir(), 99).unwrap();
    SystemdBackend.refresh(&cx, &entries, &mut journal).unwrap();
    assert_eq!(
        w.runner.lines(),
        ["systemctl --user show -p MainPID -p ExecStart shell.service", "systemctl --user restart shell.service"]
    );
    journal.finish().unwrap();

    // Up to date: nothing to restart.
    fs::remove_file(proc.join("exe")).unwrap();
    std::os::unix::fs::symlink("/opt/fspec/store/bbb-shell/bin/shell (deleted)", proc.join("exe")).unwrap();
    let state = State::load(&cx.state_dir().join("state.json")).unwrap();
    assert!(plan_scope(&cx, backends, &shell, &state).unwrap().changes.is_empty());

    // A bare command in ExecStart is not a store path.
    w.runner.responses.lock().unwrap().clear();
    w.runner.respond(
        "systemctl --user show -p MainPID -p ExecStart shell.service",
        Output {
            stdout: "MainPID=42\nExecStart={ path=shell ; argv[]=shell ; ignore_errors=no }\n".into(),
            ..Default::default()
        },
    );
    let state = State::load(&cx.state_dir().join("state.json")).unwrap();
    assert!(plan_scope(&cx, backends, &shell, &state).unwrap().changes.is_empty());
}

#[test]
fn a_refresh_restart_that_fails_leaves_the_service_pending() {
    let w = World::linux(Init::Systemd);
    stale_shell(&w);
    let failed = Output { status: 1, stderr: "Job for shell.service failed.\n".into(), ..Output::default() };
    w.runner.respond("systemctl --user restart shell.service", failed);
    let shell = resource(json!({"kind": "service", "name": "shell.service", "user": true}));
    let entries = [Entry { resource: shell.clone(), owner: None, record: Map::new() }];
    let cx = w.cx(Scope::User);
    let mut journal = fspec_core::journal::Journal::begin(&cx.state_dir(), 1).unwrap();
    let records = SystemdBackend.refresh(&cx, &entries, &mut journal).unwrap();
    assert!(
        records[&shell.key()]["pending"]
            .as_str()
            .unwrap()
            .starts_with("`systemctl --user restart shell.service` failed")
    );
    assert!(w.runner.lines().contains(&"systemctl --user reset-failed shell.service".to_string()));
    journal.finish().unwrap();
}

#[test]
fn one_systemctl_show_finds_the_stale_service_among_many() {
    let w = World::linux(Init::Systemd);
    let backends: &[&dyn Backend] = &[&SystemdBackend];
    let store = w.paths.fspec_root().join("store");
    for id in ["aaa-shell", "bbb-shell"] {
        fs::create_dir_all(store.join(id).join("bin")).unwrap();
        fs::write(store.join(id).join("bin/shell"), "").unwrap();
    }
    let bin = w.paths.fspec_root().join("current/bin");
    fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink("../../store/bbb-shell/bin/shell", bin.join("shell")).unwrap();
    let proc = w.paths.root.join("proc/42");
    fs::create_dir_all(&proc).unwrap();
    std::os::unix::fs::symlink("/opt/fspec/store/aaa-shell/bin/shell", proc.join("exe")).unwrap();
    let exec =
        "ExecStart={ path=/opt/fspec/current/bin/shell ; argv[]=/opt/fspec/current/bin/shell ; ignore_errors=no }";
    let idle = "MainPID=0\nExecStart=\n";
    w.runner.respond(
        "systemctl --user show -p MainPID -p ExecStart a.service b.service c.service",
        Output { stdout: format!("{idle}\nMainPID=42\n{exec}\n\n{idle}"), ..Default::default() },
    );
    let svc = |n: &str| desired(resource(json!({"kind": "service", "name": format!("{n}.service"), "user": true})));
    // A timer prints an empty block, so it is not asked about.
    let timer = desired(resource(json!({"kind": "service", "name": "d.timer", "user": true})));
    let want = vec![svc("a"), svc("b"), svc("c"), timer];
    apply_scope(&w.cx(Scope::User), backends, &want).unwrap();
    w.runner.calls.lock().unwrap().clear();

    let cx = w.cx(Scope::User);
    let state = State::load(&cx.state_dir().join("state.json")).unwrap();
    let p = plan_scope(&cx, backends, &want, &state).unwrap();
    assert_eq!(p.changes.len(), 1, "{p}");
    assert_eq!(p.changes[0].key.id, "b.service");
    let shows = w.runner.lines().into_iter().filter(|l| l.contains(" show ")).count();
    assert_eq!(shows, 1, "{:#?}", w.runner.lines());
}

#[test]
fn a_pending_distro_service_is_restarted_by_the_next_apply() {
    let w = World::linux(Init::Systemd);
    let asusd = resource(json!({"kind": "service", "name": "asusd"}));
    let mut record = Map::new();
    fspec_core::apply::pending(&mut record, "`systemctl restart asusd` failed");
    let current = Entry { resource: asusd.clone(), owner: None, record };
    let op = Op { key: asusd.key(), desired: Some(desired(asusd.clone())), current: Some(current), drift: vec![] };
    let cx = w.cx(Scope::System);
    let staging = tempfile::tempdir().unwrap();
    let mut journal = fspec_core::journal::Journal::begin(&cx.state_dir(), 1).unwrap();
    let records = SystemdBackend.commit(&cx, &[op], staging.path(), &mut journal).unwrap();
    journal.finish().unwrap();
    assert!(w.runner.lines().iter().any(|l| l.starts_with("systemctl restart asusd")), "{:#?}", w.runner.lines());
    assert!(!fspec_core::apply::is_pending(&records[&asusd.key()]));
}

/// Puts this process under `/proc` below `chain`, innermost first, as `(pid, name)`.
fn descend(w: &World, chain: &[(u32, &str)]) {
    let me = [(std::process::id(), "fspec")];
    let line: Vec<_> = me.iter().chain(chain).collect();
    for (i, (pid, name)) in line.iter().enumerate() {
        let parent = line.get(i + 1).map_or(1, |p| p.0);
        let dir = w.paths.root.join(format!("proc/{pid}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("status"), format!("Name:\t{name}\nPPid:\t{parent}\n")).unwrap();
    }
}

/// Puts this process in `cgroup`, along with `peer`.
fn join(w: &World, cgroup: &str, peer: u32) {
    let me = std::process::id();
    fs::write(w.paths.root.join(format!("proc/{me}/cgroup")), format!("0::{cgroup}\n")).unwrap();
    let dir = w.paths.root.join(format!("sys/fs/cgroup{cgroup}"));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("cgroup.procs"), format!("{me}\n{peer}\n")).unwrap();
}

fn shows(w: &World, unit: &str, props: &str) {
    let show =
        "systemctl --user show -p MainPID,ControlGroup,RequiredBy,RequisiteOf,BoundBy,ConsistsOf,PropagatesStopTo";
    w.runner.respond(&format!("{show} {unit}"), Output { stdout: props.into(), ..Default::default() });
}

fn service(name: &str, exec: &str) -> fspec_core::Desired {
    desired(resource(json!({"kind": "service", "name": name, "exec": exec, "user": true})))
}

/// A world where `fspec-server.service` is applied and this process then runs somewhere in it.
fn in_server(props: &str) -> World {
    let w = World::linux(Init::Systemd);
    apply(&w, &[service("server", "/bin/server 1")]).unwrap();
    descend(&w, &[(50, "claude"), (42, "server")]);
    shows(&w, "fspec-server.service", props);
    w
}

/// Applies `want` and returns the commands that start, stop, restart or queue something.
fn apply(w: &World, want: &[fspec_core::Desired]) -> anyhow::Result<Vec<String>> {
    w.runner.calls.lock().unwrap().clear();
    apply_scope(&w.cx(Scope::User), &[&SystemdBackend], want)?;
    Ok(acts(w))
}

fn acts(w: &World) -> Vec<String> {
    let act = |l: &String| [" start ", " stop ", " restart ", "systemd-run"].iter().any(|v| l.contains(v));
    w.runner.lines().into_iter().filter(act).collect()
}

fn cancelled(waiter: &str) -> String {
    format!("/bin/sh -c 'systemctl --user stop '{waiter}' 2>/dev/null || :'")
}

fn queued(waiter: &str, fspec: u32, script: &str) -> String {
    format!(
        "systemd-run --user --quiet --collect --unit={waiter} /bin/sh -c \
         'while grep -qs . /proc/{fspec}/cmdline; do sleep 1; done; {script}'"
    )
}

/// The command that leaves `then` to systemd until the process `fspec` is gone, unless that was
/// killed before it saved generation 2.
fn after(w: &World, fspec: u32, unit: &str, then: &str) -> String {
    let dir = w.cx(Scope::User).state_dir();
    let has = |file: &str| format!("grep -qs '^  \"generation\": 2[^0-9]' '{}'", dir.join(file).display());
    let saved = format!("{} && ! {} && exit 0; ", has("journal.json"), has("state.json"));
    queued(&format!("fspec-after-{fspec}-{unit}"), fspec, &format!("{saved}{then}"))
}

/// The commands with which a recovery leaves `then` to systemd.
fn undo(unit: &str, then: &str) -> [String; 3] {
    let me = std::process::id();
    let own = format!("fspec-undo-{me}-{unit}");
    [cancelled(&format!("fspec-after-{me}-{unit}")), cancelled(&own), queued(&own, me, then)]
}

const RESTART: &str = "systemctl --user restart 'fspec-server.service'";
const STOP: &str = "systemctl --user stop 'fspec-server.service'; systemctl --user reset-failed 'fspec-server.service'";

#[test]
fn a_changed_service_around_the_apply_restarts_once_fspec_exits() {
    let w = in_server("MainPID=42\n");
    let restart = after(&w, std::process::id(), "fspec-server.service", RESTART);
    assert_eq!(apply(&w, &[service("server", "/bin/server 2")]).unwrap(), [restart]);
    assert!(apply(&w, &[service("server", "/bin/server 2")]).unwrap().is_empty());
}

#[test]
fn a_restart_waits_for_the_fspec_above_a_sudo_child() {
    let w = in_server("MainPID=42\n");
    descend(&w, &[(70, "sudo"), (69, "sudo"), (60, "fspec"), (50, "claude"), (42, "server")]);
    let restart = after(&w, 60, "fspec-server.service", RESTART);
    assert_eq!(apply(&w, &[service("server", "/bin/server 2")]).unwrap(), [restart]);
}

#[test]
fn a_restart_systemd_does_not_take_leaves_the_service_pending() {
    let w = in_server("MainPID=42\n");
    w.runner.respond("systemd-run", Output { status: 1, stderr: "no bus".into(), ..Default::default() });
    let want = [service("server", "/bin/server 2")];
    apply(&w, &want).unwrap();
    let state = State::load(&w.cx(Scope::User).state_dir().join("state.json")).unwrap();
    assert!(fspec_core::apply::is_pending(&state.entries.values().next().unwrap().record));
}

#[test]
fn a_renamed_service_around_the_apply_starts_after_the_old_one_stopped() {
    let w = in_server("MainPID=42\n");
    let me = std::process::id();
    let stop = after(&w, me, "fspec-server.service", STOP);
    let then = "systemctl --user stop 'fspec-server.service'; systemctl --user start 'fspec-web.service'";
    let start = after(&w, me, "fspec-web.service", then);
    assert_eq!(apply(&w, &[service("web", "/bin/server 1")]).unwrap(), [stop, start]);
}

#[test]
fn a_failed_apply_takes_back_the_restart_of_the_service_around_it() {
    let w = in_server("MainPID=42\n");
    let refused = Output { status: 1, stderr: "no such target".into(), ..Default::default() };
    w.runner.respond("systemctl --user enable fspec-web.service", refused);
    apply(&w, &[service("server", "/bin/server 2"), service("web", "/bin/web")]).unwrap_err();
    let acts = acts(&w);
    assert_eq!(
        acts.last().unwrap(),
        &cancelled(&format!("fspec-after-{}-fspec-server.service", std::process::id())),
        "{acts:#?}"
    );
    assert!(!acts.iter().any(|l| l.starts_with("systemctl --user restart")), "{acts:#?}");
    let unit = w.paths.root.join("home/u/.config/systemd/user/fspec-server.service");
    assert!(fs::read_to_string(unit).unwrap().contains("/bin/server 1"));
}

/// The journal of an apply that was cut off with `step` to undo.
fn cut_off(w: &World, step: &[&str]) {
    let mut journal = Journal::begin(&w.cx(Scope::User).state_dir(), 99).unwrap();
    journal.record(Undo::Run { cmd: ctl(true, step) }).unwrap();
}

#[test]
fn a_recovery_inside_the_service_does_not_restart_it_either() {
    let w = in_server("MainPID=42\n");
    cut_off(&w, &["restart", "fspec-server.service"]);
    let acts = apply(&w, &[service("server", "/bin/server 1")]).unwrap();
    assert_eq!(acts, undo("fspec-server.service", RESTART));
    assert!(!w.cx(Scope::User).state_dir().join("journal.json").exists());
}

#[test]
fn a_service_added_again_around_the_apply_takes_back_its_stop() {
    let w = World::linux(Init::Systemd);
    descend(&w, &[(50, "claude"), (42, "server")]);
    shows(&w, "fspec-server.service", "MainPID=42\n");
    cut_off(&w, &["stop", "fspec-server.service"]);
    let me = std::process::id();
    let mut want = undo("fspec-server.service", STOP).to_vec();
    want.push(cancelled(&format!("fspec-undo-{me}-fspec-server.service")));
    want.push(after(&w, me, "fspec-server.service", RESTART).replace(": 2[", ": 1["));
    assert_eq!(apply(&w, &[service("server", "/bin/server 1")]).unwrap(), want);
}

#[test]
fn a_stale_service_around_the_apply_restarts_once_fspec_exits() {
    let w = World::linux(Init::Systemd);
    stale_shell(&w);
    let shell = [desired(resource(json!({"kind": "service", "name": "shell.service", "user": true})))];
    apply(&w, &shell).unwrap();
    // A detached job: its parent is gone, the agent (pid 50) in its cgroup is not.
    descend(&w, &[(50, "claude"), (42, "shell")]);
    descend(&w, &[]);
    join(&w, "/user.slice/agent.scope", 50);
    shows(&w, "shell.service", "MainPID=42\n");
    let restart = after(&w, std::process::id(), "shell.service", "systemctl --user restart 'shell.service'");
    assert_eq!(apply(&w, &shell).unwrap(), [restart]);
}

#[test]
fn a_service_is_around_the_apply_by_its_cgroup_or_by_what_stops_with_it() {
    let restarts = |w: &World| {
        let acts = apply(w, &[service("server", "/bin/server 2")]).unwrap();
        acts.contains(&"systemctl --user restart fspec-server.service".to_string())
    };
    // No main process, as a `RemainAfterExit` one that left a tmux.
    let w = in_server("MainPID=0\nControlGroup=/app.slice/server\n");
    join(&w, "/app.slice/server/tmux", 50);
    assert!(!restarts(&w));
    let w = in_server("MainPID=0\nControlGroup=/app.slice/server\n");
    join(&w, "/app.slice/server2", 50);
    assert!(restarts(&w));

    let w = in_server("MainPID=7\nRequiredBy=\nBoundBy=other.service agents.service\n");
    shows(&w, "agents.service", "MainPID=42\nRequiredBy=fspec-server.service\n");
    assert!(!restarts(&w));

    // An ssh session outlives the sshd it came through.
    let w = in_server("MainPID=42\n");
    descend(&w, &[(50, "bash"), (42, "sshd")]);
    assert!(restarts(&w));
}
