use std::fs;

use fspec_core::apply::{Backend, Cx, apply_scope, plan_scope, state_dir};
use fspec_core::facts::Facts;
use fspec_core::fetch::MapFetch;
use fspec_core::journal::Journal;
use fspec_core::lock::{Artifact, Lock, LockedAurora, LockedPkg, LockedZypper};
use fspec_core::plan::{Action, Plan};
use fspec_core::resource::{Desired, Distro, Image, Resource, Scope, System};
use fspec_core::runner::{Output, RecordingRunner};
use fspec_core::{Paths, State};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

mod aur;
#[path = "../../fspec-gate/src/tests/crafted.rs"]
#[allow(dead_code)] // The tests of the gate use the rest.
mod crafted;
mod cut;
pub(crate) mod mac;
mod removal;

use crate::{
    AptBackend, AtollBackend, AurBackend, BrewBackend, DistroBackend, DnfBackend, FlatpakBackend, MossBackend,
    PacmanBackend, XbpsBackend, ZypperBackend,
};

const ALL: [&dyn Backend; 11] = [
    &FlatpakBackend,
    &BrewBackend,
    &AtollBackend,
    &DnfBackend,
    &PacmanBackend,
    &AurBackend { builder: || None, agree: |_| Ok(()) },
    &AptBackend,
    &XbpsBackend,
    &MossBackend,
    &ZypperBackend,
    &DistroBackend,
];

struct World {
    _dir: tempfile::TempDir,
    paths: Paths,
    facts: Facts,
    lock: Lock,
    runner: RecordingRunner,
    fetch: MapFetch,
}

impl World {
    fn new(platform: &str, system: Option<System>) -> World {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().into(), dir.path().join("home/u"));
        let facts = Facts::declared("h", platform, system.as_ref()).unwrap();
        World {
            _dir: dir,
            paths,
            facts,
            lock: Lock::default(),
            runner: RecordingRunner::default(),
            fetch: MapFetch::default(),
        }
    }

    fn linux() -> World {
        World::on("fedora", &[])
    }

    fn on(distro: &str, packages: &[&str]) -> World {
        let packages = packages.iter().map(ToString::to_string).collect();
        let tumbleweed = distro == TW;
        let distro = Distro {
            distro: distro.into(),
            init: fspec_core::facts::Init::Systemd,
            packages,
            kernel_args: vec![],
            march: None,
            hardware: None,
        };
        let mut w = World::new("x86_64-linux", Some(System::Distro(distro)));
        if tumbleweed {
            w.lock.zypper.insert("h".into(), LockedZypper { snapshot: "20261018".into() });
        }
        w
    }

    fn darwin() -> World {
        World::new("aarch64-darwin", None)
    }

    fn cx(&self, scope: Scope) -> Cx<'_> {
        let generation = self.state(scope).generation + 1;
        Cx {
            paths: &self.paths,
            facts: &self.facts,
            spec_dir: &self.paths.root,
            lock: &self.lock,
            runner: &self.runner,
            fetch: &self.fetch,
            generation,
            scope,
            protect: &[],
            builders: &[],
            build_cache: None,
            checkout: None,
            upgrade: false,
            undo_installs: false,
        }
    }

    fn state(&self, scope: Scope) -> State {
        State::load(&state_dir(&self.paths, scope).join("state.json")).unwrap()
    }

    fn apply(&self, scope: Scope, want: &[Desired]) -> anyhow::Result<Plan> {
        apply_scope(&self.cx(scope), &ALL, want)
    }

    fn plan(&self, scope: Scope, want: &[Desired]) -> anyhow::Result<Plan> {
        let state = self.state(scope);
        plan_scope(&self.cx(scope), &ALL, want, &state)
    }

    /// Commands since the last call.
    fn take(&self) -> Vec<String> {
        let lines = self.runner.lines();
        self.runner.calls.lock().unwrap().clear();
        lines
    }

    fn answer(&self, prefix: &str, status: i32, stdout: &str) {
        let out = Output { status, stdout: stdout.into(), stderr: String::new() };
        self.runner.responses.lock().unwrap().insert(0, (prefix.into(), out));
    }

    fn forget_answers(&self) {
        self.runner.responses.lock().unwrap().clear();
    }
}

fn pkg(name: &str, source: Value, mode: &str) -> Desired {
    let resource = json!({"kind": "pkg", "name": name, "source": source, "mode": mode});
    Desired { resource: serde_json::from_value::<Resource>(resource).unwrap(), owner: None }
}

fn flatpak(name: &str, id: &str) -> Desired {
    pkg(name, json!({"kind": "flatpak", "id": id}), "pinned")
}

fn locked(name: &str, source: &str, version: Option<&str>, artifacts: &[(&str, Artifact)]) -> LockedPkg {
    LockedPkg {
        name: name.into(),
        source: source.into(),
        version: version.map(Into::into),
        rev: None,
        patches: None,
        parts: Default::default(),
        artifacts: artifacts.iter().map(|(k, a)| (k.to_string(), a.clone())).collect(),
    }
}

fn commit(c: &str) -> Artifact {
    Artifact { commit: Some(c.into()), ..Default::default() }
}

fn sri(bytes: &[u8]) -> String {
    use base64::Engine;
    format!("sha256-{}", base64::engine::general_purpose::STANDARD.encode(Sha256::digest(bytes)))
}

fn is_drift(plan: &Plan) -> bool {
    plan.changes.iter().any(|c| matches!(c.action, Action::Drift { .. }))
}

const INSTALL: &str = "flatpak install -y --noninteractive --system flathub";
const PIN: &str = "flatpak update -y --noninteractive --system";
const UNINSTALL: &str = "flatpak uninstall -y --noninteractive --system";
const INFO: &str = "flatpak info --system --show-commit";

#[test]
fn flatpak_install_pins_and_converges() {
    let mut w = World::linux();
    w.lock.upsert(locked("firefox", "flatpak:org.mozilla.firefox", None, &[("any", commit("aaa"))]));
    let want = [flatpak("firefox", "org.mozilla.firefox")];

    w.apply(Scope::System, &want).unwrap();
    assert_eq!(
        w.take(),
        [format!("{INSTALL} org.mozilla.firefox"), format!("{PIN} --commit=aaa org.mozilla.firefox"),]
    );
    assert_eq!(w.state(Scope::System).entries[&want[0].resource.key()].record["commit"], "aaa");

    w.answer(INFO, 0, "aaa\n");
    assert!(w.plan(Scope::System, &want).unwrap().changes.is_empty());
    w.take();

    w.forget_answers();
    w.answer(INFO, 0, "zzz\n");
    let plan = w.plan(Scope::System, &want).unwrap();
    assert!(is_drift(&plan), "{plan}");
    w.apply(Scope::System, &want).unwrap();
    assert_eq!(w.take().last().unwrap(), &format!("{PIN} --commit=aaa org.mozilla.firefox"));
}

#[test]
fn flatpak_from_a_flatpakrepo_adds_the_remote_first() {
    let mut w = World::linux();
    w.lock.upsert(locked("ladybird", "flatpak:ladybird:org.ladybird.Ladybird", None, &[("any", commit("aaa"))]));
    let source = json!({
        "kind": "flatpak",
        "id": "org.ladybird.Ladybird",
        "remote": "ladybird",
        "repo": "https://flatpak.ladybird.org/ladybird.flatpakrepo",
    });
    w.apply(Scope::System, &[pkg("ladybird", source, "pinned")]).unwrap();
    assert_eq!(
        w.take(),
        [
            "flatpak remote-add --if-not-exists --system ladybird https://flatpak.ladybird.org/ladybird.flatpakrepo",
            "flatpak install -y --noninteractive --system ladybird org.ladybird.Ladybird",
            &format!("{PIN} --commit=aaa org.ladybird.Ladybird"),
        ]
    );
}

/// What an fspec before engine 30 locked, which wrote no remote.
#[test]
fn a_flatpak_locked_before_its_remote_was_part_of_the_key_applies_as_it_did() {
    let mut w = World::linux();
    w.lock.upsert(locked("ladybird", "flatpak:org.ladybird.Ladybird", None, &[("any", commit("aaa"))]));
    let source = json!({
        "kind": "flatpak",
        "id": "org.ladybird.Ladybird",
        "remote": "ladybird",
        "repo": "https://flatpak.ladybird.org/ladybird.flatpakrepo",
    });
    let want = [pkg("ladybird", source, "pinned")];
    let host = |name: &str, r: &Resource| -> fspec_core::Host {
        serde_json::from_value(json!({"name": name, "platform": "x86_64-linux", "resources": [r]})).unwrap()
    };
    // While another host has Flathub's build, whose key this is now, it is nobody else's.
    let flathubs = flatpak("ladybird", "org.ladybird.Ladybird");
    let mut both = w.lock.clone();
    both.name_flatpak_remotes(&[host("h", &want[0].resource), host("i", &flathubs.resource)]);
    let old = std::mem::replace(&mut w.lock, both);
    let plan = w.plan(Scope::System, &want).unwrap();
    assert!(plan.unsupported[0].contains("run `fspec update`"), "{plan}");
    w.lock = old;

    w.lock.name_flatpak_remotes(&[host("h", &want[0].resource)]);
    w.take();
    w.apply(Scope::System, &want).unwrap();
    assert_eq!(
        w.take(),
        [
            "flatpak remote-add --if-not-exists --system ladybird https://flatpak.ladybird.org/ladybird.flatpakrepo",
            "flatpak install -y --noninteractive --system ladybird org.ladybird.Ladybird",
            &format!("{PIN} --commit=aaa org.ladybird.Ladybird"),
        ]
    );
}

#[test]
fn flatpak_lock_bump_repins_and_missing_commit_fails() {
    let mut w = World::linux();
    w.lock.upsert(locked("firefox", "flatpak:org.mozilla.firefox", None, &[("any", commit("aaa"))]));
    let want = [flatpak("firefox", "org.mozilla.firefox")];
    w.apply(Scope::System, &want).unwrap();
    w.take();

    w.lock.upsert(locked("firefox", "flatpak:org.mozilla.firefox", None, &[("any", commit("bbb"))]));
    w.answer(INFO, 0, "aaa\n");
    assert!(is_drift(&w.plan(Scope::System, &want).unwrap()));
    w.apply(Scope::System, &want).unwrap();
    let lines = w.take();
    assert_eq!(lines.last().unwrap(), &format!("{PIN} --commit=bbb org.mozilla.firefox"));
    assert_eq!(w.state(Scope::System).entries[&want[0].resource.key()].record["commit"], "bbb");

    let bare = World::linux();
    let plan = bare.plan(Scope::System, &want).unwrap();
    assert!(plan.unsupported[0].contains("fspec update"), "{:?}", plan.unsupported);
}

#[test]
fn flatpak_self_managed_installs_once() {
    let mut w = World::linux();
    w.lock.upsert(locked("steam", "flatpak:com.valvesoftware.Steam", None, &[("any", commit("aaa"))]));
    let want = [pkg("steam", json!({"kind": "flatpak", "id": "com.valvesoftware.Steam"}), "self_managed")];
    w.apply(Scope::System, &want).unwrap();
    assert!(!w.take().iter().any(|l| l.starts_with(PIN)));

    // The app updated itself and the lock moved on: nothing to do.
    w.lock.upsert(locked("steam", "flatpak:com.valvesoftware.Steam", None, &[("any", commit("bbb"))]));
    w.answer(INFO, 0, "ccc\n");
    assert!(w.plan(Scope::System, &want).unwrap().changes.is_empty());
}

#[test]
fn flatpak_removal_uninstalls() {
    let mut w = World::linux();
    w.lock.upsert(locked("firefox", "flatpak:org.mozilla.firefox", None, &[("any", commit("aaa"))]));
    let want = [flatpak("firefox", "org.mozilla.firefox")];
    w.apply(Scope::System, &want).unwrap();
    w.take();

    w.apply(Scope::System, &[]).unwrap();
    assert_eq!(w.take(), [format!("{INFO} org.mozilla.firefox"), format!("{UNINSTALL} org.mozilla.firefox")]);
    assert!(w.state(Scope::System).entries.is_empty());
}

#[test]
fn flatpak_failure_keeps_the_earlier_install() {
    let mut w = World::linux();
    w.lock.upsert(locked("a", "flatpak:org.a", None, &[("any", commit("aaa"))]));
    w.lock.upsert(locked("b", "flatpak:org.b", None, &[("any", commit("bbb"))]));
    w.answer(&format!("{INSTALL} org.b"), 1, "");
    let err = w.apply(Scope::System, &[flatpak("a", "org.a"), flatpak("b", "org.b")]).unwrap_err();
    assert!(format!("{err:#}").contains("rolled back"), "{err:#}");
    assert_eq!(
        w.take(),
        [format!("{INSTALL} org.a"), format!("{PIN} --commit=aaa org.a"), format!("{INSTALL} org.b"),]
    );
    assert!(w.state(Scope::System).entries.is_empty());
}

#[test]
fn flatpak_is_not_claimed_on_darwin() {
    let w = World::darwin();
    let d = flatpak("firefox", "org.mozilla.firefox");
    assert!(!FlatpakBackend.handles(&w.cx(Scope::System), &d.resource));
    assert!(!w.plan(Scope::System, &[d]).unwrap().unsupported.is_empty());
}

fn brew(name: &str, cask: bool, mode: &str) -> Desired {
    pkg(name, json!({"kind": "brew", "cask": cask}), mode)
}

#[test]
fn brew_installs_formula_and_cask_in_user_scope() {
    let mut w = World::darwin();
    w.lock.upsert(locked("ripgrep", "brew", Some("14.1.0"), &[]));
    w.answer("brew list --versions ripgrep", 0, "ripgrep 14.1.0\n");
    let want = [
        brew("ripgrep", false, "pinned"),
        brew("aerospace", true, "pinned"),
        pkg("fd-find", json!({"kind": "brew", "name": "fd"}), "pinned"),
    ];
    assert!(w.plan(Scope::System, &want).unwrap().changes.is_empty());

    w.apply(Scope::User, &want).unwrap();
    assert_eq!(
        w.take(),
        [
            "brew list --cask --versions aerospace",
            "brew install --cask aerospace",
            "brew list --cask --versions aerospace",
            "brew list --versions fd",
            "brew install fd",
            "brew list --versions fd",
            // Already installed: taken as it is.
            "brew list --versions ripgrep",
        ]
    );
    let state = w.state(Scope::User);
    assert_eq!(state.entries[&want[0].resource.key()].record["version"], "14.1.0");
    assert!(!state.entries[&want[1].resource.key()].record.contains_key("version"));
    assert!(w.plan(Scope::User, &want).unwrap().changes.is_empty());
}

#[test]
fn a_brew_prefix_runs_the_homebrew_installed_there() {
    let w = World::darwin();
    let want = [pkg("jq", json!({"kind": "brew", "user": "brew", "prefix": "/opt/fspec-brew"}), "self_managed")];
    w.apply(Scope::System, &want).unwrap();
    assert_eq!(
        w.take(),
        [
            "sudo -u brew -H /opt/fspec-brew/bin/brew list --versions jq",
            "sudo -u brew -H /opt/fspec-brew/bin/brew install jq",
            "sudo -u brew -H /opt/fspec-brew/bin/brew list --versions jq",
        ]
    );
}

#[test]
fn with_a_brew_user_homebrew_runs_as_that_account_in_the_system_scope() {
    let mut w = World::darwin();
    w.lock.upsert(locked("ripgrep", "brew", Some("14.1.0"), &[]));
    w.answer("sudo -u brew -H brew list --versions ripgrep", 0, "ripgrep 14.1.0\n");
    let shared = |name: &str, cask: bool| pkg(name, json!({"kind": "brew", "cask": cask, "user": "brew"}), "pinned");
    let want = [shared("ripgrep", false), shared("figma", true)];
    assert!(w.plan(Scope::User, &want).unwrap().changes.is_empty());

    w.apply(Scope::System, &want).unwrap();
    assert_eq!(
        w.take(),
        [
            "sudo -u brew -H brew list --cask --versions figma",
            "sudo -u brew -H brew install --cask figma",
            "sudo -u brew -H brew list --cask --versions figma",
            "sudo -u brew -H brew list --versions ripgrep",
        ]
    );
    assert!(w.plan(Scope::System, &want).unwrap().changes.is_empty());
    w.apply(Scope::System, &want[..1]).unwrap();
    assert_eq!(w.take().last().unwrap(), "sudo -u brew -H brew uninstall --cask figma");
}

#[test]
fn a_failed_cask_takes_along_what_it_brought_and_no_formula_of_its_own_name() {
    let w = World::darwin();
    let json = |cask: &str, needs: Value| json!({"casks": [{"token": cask, "depends_on": needs}]}).to_string();
    w.answer(
        "sudo -u brew -H brew info --json=v2 --cask figma",
        0,
        &json("figma", json!({"cask": ["figma-agent"], "macos": {}})),
    );
    w.answer(
        "sudo -u brew -H brew info --json=v2 --cask figma-agent",
        0,
        &json("figma-agent", json!({"formula": ["node"]})),
    );
    w.answer("sudo -u brew -H brew deps --formula --union node", 0, "icu4c\n");
    w.answer("sudo -u brew -H brew list --formula -1", 0, "figma\nicu4c\nnode\n");
    w.answer("sudo -u brew -H brew list --cask -1", 0, "figma\nfigma-agent\n");
    // Before the install. Someone installs the formula while it runs.
    for kind in ["--formula", "--cask"] {
        w.runner.respond_once(&format!("sudo -u brew -H brew list {kind} -1"), Output::default());
    }
    let figma = pkg("figma", json!({"kind": "brew", "cask": true, "user": "brew"}), "pinned");
    let want = [figma, pkg("broken", json!({"kind": "npm", "name": "broken"}), "pinned")];
    let cx = Cx { undo_installs: true, ..w.cx(Scope::System) };
    apply_scope(&cx, &[&BrewBackend, &aur::Broken], &want).unwrap_err();
    let undone: Vec<String> = w.take().into_iter().filter(|l| l.contains(" uninstall ")).collect();
    assert_eq!(
        undone,
        [
            "sudo -u brew -H brew uninstall --cask figma figma-agent",
            "sudo -u brew -H brew uninstall --formula icu4c node"
        ]
    );
}

#[test]
fn a_cask_whose_installer_needs_sudo_fails_by_name_under_a_brew_user() {
    let w = World::darwin();
    let stderr = "sudo: a terminal is required to read the password\nError: Failure while executing; `/usr/bin/sudo`";
    w.runner.respond(
        "sudo -u brew -H brew install --cask zoom",
        Output { status: 1, stderr: stderr.into(), ..Output::default() },
    );
    let zoom = pkg("zoom", json!({"kind": "brew", "cask": true, "user": "brew"}), "pinned");
    let err = format!("{:#}", w.apply(Scope::System, &[zoom]).unwrap_err());
    assert!(err.contains("cask zoom runs an installer that needs sudo, which brew (brew_user) cannot use"), "{err}");
    w.runner.respond(
        "sudo -u brew -H brew install --cask acme/tools/vpn",
        Output { status: 1, stderr: stderr.into(), ..Output::default() },
    );
    let vpn = pkg("vpn", json!({"kind": "brew", "cask": true, "user": "brew", "tap": "acme/tools"}), "pinned");
    let err = format!("{:#}", w.apply(Scope::System, &[vpn]).unwrap_err());
    assert!(err.contains("cask vpn runs an installer that needs sudo"), "{err}");
}

#[test]
fn naming_a_brew_user_hands_the_users_brew_packages_over_without_reinstalling_them() {
    let w = World::darwin();
    w.apply(Scope::User, &[brew("ripgrep", false, "pinned")]).unwrap();
    w.take();
    let moved = [pkg("ripgrep", json!({"kind": "brew", "user": "brew"}), "pinned")];
    let plan = w.plan(Scope::User, &moved).unwrap();
    assert!(matches!(plan.changes[0].action, Action::HandOver), "{plan}");
    w.apply(Scope::User, &moved).unwrap();
    assert!(!w.take().iter().any(|l| l.contains("uninstall")));
    assert!(w.state(Scope::User).entries.is_empty());
}

#[test]
fn a_tapped_brew_package_taps_then_installs_by_its_full_name() {
    let w = World::darwin();
    let want = [
        pkg("sketchybar", json!({"kind": "brew", "tap": "felixkratz/formulae"}), "pinned"),
        pkg("omniwm", json!({"kind": "brew", "cask": true, "tap": "barutsrb/tap"}), "pinned"),
    ];
    w.apply(Scope::User, &want).unwrap();
    assert_eq!(
        w.take(),
        [
            "brew list --cask --versions omniwm",
            "brew tap barutsrb/tap",
            "brew install --cask barutsrb/tap/omniwm",
            "brew list --cask --versions omniwm",
            "brew list --versions sketchybar",
            "brew tap felixkratz/formulae",
            "brew install felixkratz/formulae/sketchybar",
            "brew list --versions sketchybar",
        ]
    );
    let bad = [pkg("x", json!({"kind": "brew", "tap": "felixkratz"}), "pinned")];
    let err = w.apply(Scope::User, &bad).unwrap_err();
    assert!(format!("{err:#}").contains("must be `owner/repo`"), "{err:#}");
}

#[test]
fn brew_pinned_upgrades_on_drift_and_self_managed_never_does() {
    let mut w = World::darwin();
    w.lock.upsert(locked("ripgrep", "brew", Some("14.1.0"), &[]));
    w.lock.upsert(locked("jq", "brew", Some("1.7.0"), &[]));
    w.answer("brew list --versions ripgrep", 0, "ripgrep 14.1.0\n");
    w.answer("brew list --versions jq", 0, "jq 1.7.0\n");
    let want = [brew("ripgrep", false, "pinned"), brew("jq", false, "self_managed")];
    w.apply(Scope::User, &want).unwrap();
    w.take();

    w.lock.upsert(locked("ripgrep", "brew", Some("15.0.0"), &[]));
    w.lock.upsert(locked("jq", "brew", Some("1.8.0"), &[]));
    let plan = w.plan(Scope::User, &want).unwrap();
    assert_eq!(plan.changes.len(), 1, "{plan}");
    assert!(is_drift(&plan));

    w.apply(Scope::User, &want).unwrap();
    let lines = w.take();
    assert_eq!(lines.iter().filter(|l| l.starts_with("brew upgrade")).collect::<Vec<_>>(), ["brew upgrade ripgrep"]);
    assert_eq!(
        &lines[lines.len() - 3..],
        ["brew list --versions ripgrep", "brew upgrade ripgrep", "brew list --versions ripgrep"]
    );

    // A rebuilt formula reports 14.1.0_1 for upstream 14.1.0.
    w.lock.upsert(locked("ripgrep", "brew", Some("14.1.0"), &[]));
    w.forget_answers();
    w.answer("brew list --versions ripgrep", 0, "ripgrep 14.1.0_1\n");
    assert!(w.plan(Scope::User, &want).unwrap().changes.is_empty());
}

#[test]
fn brew_removal_and_rollback() {
    let w = World::darwin();
    let want = [brew("a", false, "pinned"), brew("b", true, "pinned")];
    w.apply(Scope::User, &want).unwrap();
    w.take();
    w.apply(Scope::User, &want[..1]).unwrap();
    assert_eq!(w.take().last().unwrap(), "brew uninstall --cask b");

    // Removed by hand since the last apply: nothing to uninstall, nothing to reinstall on rollback.
    w.apply(Scope::User, &want).unwrap();
    w.answer("brew list --cask --versions b", 1, "");
    w.apply(Scope::User, &want[..1]).unwrap();
    assert!(!w.take().iter().any(|l| l.starts_with("brew uninstall")));
    w.forget_answers();

    w.answer("brew install --cask c", 1, "");
    let err = w.apply(Scope::User, &[want[0].clone(), brew("c", true, "pinned")]).unwrap_err();
    assert!(format!("{err:#}").contains("rolled back"), "{err:#}");
    w.forget_answers();
    let lines: Vec<_> = w.take().into_iter().filter(|l| !l.starts_with("brew list")).collect();
    assert_eq!(lines, ["brew install --cask c"]);
}

#[test]
fn brew_failure_keeps_the_earlier_install() {
    let w = World::darwin();
    w.answer("brew install b", 1, "");
    let err = w.apply(Scope::User, &[brew("a", false, "pinned"), brew("b", false, "pinned")]).unwrap_err();
    assert!(format!("{err:#}").contains("rolled back"), "{err:#}");
    assert_eq!(
        w.take(),
        [
            "brew list --versions a",
            "brew install a",
            "brew list --versions a",
            "brew list --versions b",
            "brew install b"
        ]
    );
}

const DMG_URL: &str = "https://example.com/Rex-0.1.0-1925.dmg";
const REX: &str = r#"{"bundle_id": "com.superlogical.rex", "app": "/h/.local/share/atoll/Applications/Rex.app", "desktop": "/h/.local/share/applications/com.superlogical.rex.desktop"}"#;

/// A UDIF image as far as the store tells one: anything ending in a `koly` trailer.
fn dmg(tag: &str) -> Vec<u8> {
    let mut body = tag.as_bytes().to_vec();
    body.extend(b"koly");
    body.resize(tag.len() + 512, 0);
    body
}

fn mac(name: &str, mode: &str) -> Desired {
    pkg(name, json!({"kind": "mac", "appcast": "https://example.com/appcast.xml"}), mode)
}

/// A host with atoll on PATH, `rex` locked to `body` at [`DMG_URL`].
fn atoll_world(body: &[u8], version: &str) -> World {
    let mut w = World::linux();
    w.lock_mac(body, version);
    w.answer("sh -c", 0, "/opt/fspec/current/bin/atoll\n");
    w.answer("atoll install --json", 0, REX);
    w
}

impl World {
    fn lock_mac(&mut self, body: &[u8], version: &str) {
        let a = Artifact { url: Some(DMG_URL.into()), hash: Some(sri(body)), ..Default::default() };
        self.lock.upsert(locked("rex", "mac:appcast:https://example.com/appcast.xml", Some(version), &[("any", a)]));
        self.fetch = std::mem::take(&mut self.fetch).with(DMG_URL, body.to_vec());
    }
}

#[test]
fn a_mac_app_installs_through_atoll_as_the_user_and_records_its_bundle_id() {
    let body = dmg("rex-1925");
    let w = atoll_world(&body, "0.1.0+1925");
    let want = [mac("rex", "pinned")];
    assert!(w.plan(Scope::System, &want).unwrap().changes.is_empty());

    w.apply(Scope::User, &want).unwrap();
    let lines = w.take();
    assert_eq!(lines[0], "sh -c 'command -v atoll'");
    assert!(lines[1].starts_with("atoll install --json /") && lines[1].ends_with("/atoll/rex/app.dmg"), "{lines:?}");
    assert_eq!(lines.len(), 2, "{lines:?}");
    let rec = &w.state(Scope::User).entries[&want[0].resource.key()].record;
    assert_eq!(rec["bundle_id"], "com.superlogical.rex");
    assert_eq!(rec["desktop"], "/h/.local/share/applications/com.superlogical.rex.desktop");
    assert_eq!(rec["version"], "0.1.0+1925");

    w.answer("atoll list --json", 0, &format!("[{REX}]"));
    assert!(w.plan(Scope::User, &want).unwrap().changes.is_empty());
}

#[test]
fn a_zip_hands_atoll_the_app_bundle_inside_it() {
    use std::io::Write;
    let mut body = Vec::new();
    {
        let mut z = zip::ZipWriter::new(std::io::Cursor::new(&mut body));
        let opts = zip::write::SimpleFileOptions::default();
        z.start_file("CotEditor.app/Contents/Info.plist", opts).unwrap();
        z.write_all(b"<plist/>").unwrap();
        z.finish().unwrap();
    }
    let w = atoll_world(&body, "5.1.0");
    w.apply(Scope::User, &[mac("rex", "pinned")]).unwrap();
    let install = w.take().into_iter().find(|l| l.starts_with("atoll install")).unwrap();
    assert!(install.ends_with("/atoll/rex/unpacked/CotEditor.app"), "{install}");
}

#[test]
fn a_bumped_lock_or_an_app_gone_from_atoll_reinstalls_and_self_managed_changes_nothing() {
    let w0 = atoll_world(&dmg("rex-1853"), "0.1.0+1853");
    let mut w = w0;
    let want = [mac("rex", "self_managed")];
    w.apply(Scope::User, &want).unwrap();
    w.answer("atoll list --json", 0, &format!("[{REX}]"));
    w.take();

    w.lock_mac(&dmg("rex-1925"), "0.1.0+1925");
    let plan = w.plan(Scope::User, &want).unwrap();
    assert!(
        is_drift(&plan) && plan.to_string().contains("version 0.1.0+1853 is installed, 0.1.0+1925 is locked"),
        "{plan}"
    );
    w.apply(Scope::User, &want).unwrap();
    assert!(w.take().iter().any(|l| l.starts_with("atoll install --json")));
    assert!(w.plan(Scope::User, &want).unwrap().changes.is_empty());

    w.answer("atoll list --json", 0, "[]");
    let plan = w.plan(Scope::User, &want).unwrap();
    assert!(plan.to_string().contains("com.superlogical.rex is not installed"), "{plan}");
}

#[test]
fn a_removed_mac_app_is_uninstalled_by_bundle_id_unless_already_gone() {
    let w = atoll_world(&dmg("rex"), "1");
    let want = [mac("rex", "pinned")];
    w.apply(Scope::User, &want).unwrap();
    w.answer("atoll list --json", 0, &format!("[{REX}]"));
    w.take();
    w.apply(Scope::User, &[]).unwrap();
    assert_eq!(w.take(), ["atoll list --json", "atoll uninstall com.superlogical.rex"]);
    assert!(w.state(Scope::User).entries.is_empty());

    w.apply(Scope::User, &want).unwrap();
    w.answer("atoll list --json", 0, "[]");
    w.take();
    w.apply(Scope::User, &[]).unwrap();
    assert!(!w.take().iter().any(|l| l.starts_with("atoll uninstall")));
}

#[test]
fn a_mac_app_is_removed_even_when_atoll_cannot_list() {
    let w = atoll_world(&dmg("rex"), "1");
    w.answer("atoll install --json", 0, REX);
    w.apply(Scope::User, &[mac("rex", "pinned")]).unwrap();
    w.answer("atoll list --json", 127, "");
    w.take();
    w.apply(Scope::User, &[]).unwrap();
    assert!(!w.take().iter().any(|l| l.starts_with("atoll uninstall")));
    assert!(w.state(Scope::User).entries.is_empty());
}

#[test]
fn a_removed_mac_app_moves_the_data_atoll_reported_to_the_trash() {
    let w = atoll_world(&dmg("rex"), "1");
    let prefs = w.paths.home.join(".local/share/atoll/prefs/com.superlogical.rex.plist");
    fs::create_dir_all(prefs.parent().unwrap()).unwrap();
    fs::write(&prefs, "x").unwrap();
    let support = w.paths.home.join(".local/share/atoll/Library/Application Support/com.superlogical.rex");
    let rex = format!(
        r#"{{"bundle_id": "com.superlogical.rex", "data": [{:?}, {:?}]}}"#,
        prefs.display().to_string(),
        support.display().to_string()
    );
    w.answer("atoll install --json", 0, &rex);
    let want = [mac("rex", "pinned")];
    w.apply(Scope::User, &want).unwrap();
    w.answer("atoll list --json", 0, &format!("[{rex}]"));

    let plan = w.plan(Scope::User, &[]).unwrap();
    assert!(
        plan.to_string().contains("data to trash: ~/.local/share/atoll/prefs/com.superlogical.rex.plist"),
        "{plan}"
    );
    w.apply(Scope::User, &[]).unwrap();
    assert!(!prefs.exists());
}

#[test]
fn a_download_that_misses_its_hash_installs_nothing() {
    let mut w = atoll_world(&dmg("rex"), "1");
    w.fetch = MapFetch::default().with(DMG_URL, dmg("tampered"));
    let err = w.apply(Scope::User, &[mac("rex", "pinned")]).unwrap_err();
    assert!(format!("{err:#}").contains("hash mismatch"), "{err:#}");
    assert!(!w.take().iter().any(|l| l.starts_with("atoll install")));
}

#[test]
fn mac_apps_need_atoll_on_linux_and_take_no_store_fields() {
    let w = atoll_world(&dmg("rex"), "1");
    w.answer("sh -c", 1, "");
    let plan = w.plan(Scope::User, &[mac("rex", "pinned")]).unwrap();
    assert!(plan.unsupported.iter().any(|u| u.contains("atoll is not on PATH")), "{plan:?}");
    w.forget_answers();

    let mut bins = mac("rex", "pinned");
    if let Resource::Pkg(p) = &mut bins.resource {
        p.bins = vec!["rex".into()];
    }
    let plan = w.plan(Scope::User, &[bins]).unwrap();
    assert!(plan.unsupported.iter().any(|u| u.contains("bins does not apply")), "{plan:?}");

    let d = World::darwin();
    let plan = d.plan(Scope::User, &[mac("rex", "pinned")]).unwrap();
    assert!(plan.unsupported.iter().any(|u| u.contains("on macOS take the DMG")), "{plan:?}");
}

fn dnf(name: &str, names: &[&str], mode: &str) -> Desired {
    pkg(name, json!({"kind": "dnf", "names": names}), mode)
}

const QF: &str = "rpm -q --whatprovides --qf %{VERSION}-%{RELEASE}\\n";
const BATCH: &str = r"rpm -q --qf %{NAME}\t";
const ALL_AT_3_3: &str = "htop\t3.3-1.fc42\njq\t3.3-1.fc42\nripgrep\t3.3-1.fc42\n";

#[test]
fn dnf_installs_by_name_and_detects_drift() {
    let w = World::linux();
    w.answer(BATCH, 0, ALL_AT_3_3);
    let want = [dnf("htop", &[], "pinned"), dnf("tools", &["jq", "ripgrep"], "pinned")];
    w.apply(Scope::System, &want).unwrap();
    assert_eq!(
        w.take(),
        [
            "dnf install -y --setopt=max_parallel_downloads=10 htop jq ripgrep",
            r"rpm -q --qf %{NAME}\t%{VERSION}-%{RELEASE}\n htop jq ripgrep",
        ]
    );
    assert!(w.plan(Scope::System, &want).unwrap().changes.is_empty());

    w.forget_answers();
    w.answer(BATCH, 0, &ALL_AT_3_3.replace("htop\t3.3", "htop\t3.4"));
    let plan = w.plan(Scope::System, &want).unwrap();
    assert!(is_drift(&plan), "{plan}");

    w.forget_answers();
    w.answer(BATCH, 1, &ALL_AT_3_3.replace("jq\t3.3-1.fc42", "package jq is not installed"));
    w.answer(&format!("{QF} jq"), 1, "package jq is not installed");
    let plan = w.plan(Scope::System, &want).unwrap();
    assert_eq!(plan.changes.len(), 1, "{plan}");

    w.forget_answers();
    w.take();
    w.apply(Scope::System, &[]).unwrap();
    let removes: Vec<String> = w.take().into_iter().filter(|l| l.starts_with("dnf remove -y")).collect();
    assert_eq!(removes, ["dnf remove -y htop", "dnf remove -y jq ripgrep"]);
}

fn rpm_world(body: &[u8], file: &str) -> World {
    let mut w = World::linux();
    let url = format!("https://example/{file}");
    let artifact = Artifact { url: Some(url.clone()), hash: Some(sri(body)), ..Default::default() };
    w.lock.upsert(locked("htop", "dnf:", Some("3.3"), &[("x86_64-linux", artifact)]));
    w.fetch = MapFetch::default().with(&url, body);
    w
}

#[test]
fn dnf_caches_the_locked_rpm_and_installs_the_file() {
    let w = rpm_world(b"rpm one", "htop-3.3-1.fc42.x86_64.rpm");
    let want = [dnf("htop", &[], "pinned")];
    w.apply(Scope::System, &want).unwrap();
    let cached = w.paths.root.join("var/cache/fspec/pkgs/htop-3.3-1.fc42.x86_64.rpm");
    assert_eq!(fs::read(&cached).unwrap(), b"rpm one");
    assert_eq!(w.take()[0], format!("dnf install -y --setopt=max_parallel_downloads=10 {}", cached.display()));
    assert_eq!(w.state(Scope::System).entries[&want[0].resource.key()].record["file"], "htop-3.3-1.fc42.x86_64.rpm");
    assert!(w.plan(Scope::System, &want).unwrap().changes.is_empty());
}

#[test]
fn dnf_lock_bump_installs_the_new_rpm_and_journals_the_old_one() {
    let mut w = rpm_world(b"rpm one", "htop-3.3-1.fc42.x86_64.rpm");
    let want = [dnf("htop", &[], "pinned"), dnf("zzz", &[], "pinned")];
    w.apply(Scope::System, &want[..1]).unwrap();
    w.take();

    let new = Artifact {
        url: Some("https://example/htop-3.4-1.fc42.x86_64.rpm".into()),
        hash: Some(sri(b"rpm two")),
        ..Default::default()
    };
    w.lock.upsert(locked("htop", "dnf:", Some("3.4"), &[("x86_64-linux", new)]));
    w.fetch = MapFetch::default().with("https://example/htop-3.4-1.fc42.x86_64.rpm", &b"rpm two"[..]);
    let plan = w.plan(Scope::System, &want[..1]).unwrap();
    assert!(is_drift(&plan), "{plan}");

    // zzz fails after htop upgraded, so the old cached RPM goes back on.
    w.answer("dnf install -y --setopt=max_parallel_downloads=10 zzz", 1, "");
    assert!(w.apply(Scope::System, &want).is_err());
    let dir = w.paths.root.join("var/cache/fspec/pkgs");
    let lines: Vec<_> = w.take().into_iter().filter(|l| !l.starts_with("rpm -q")).collect();
    assert_eq!(
        lines,
        [
            format!(
                "dnf install -y --setopt=max_parallel_downloads=10 {}",
                dir.join("htop-3.4-1.fc42.x86_64.rpm").display()
            ),
            "dnf install -y --setopt=max_parallel_downloads=10 zzz".to_string(),
            format!(
                "dnf install -y --setopt=max_parallel_downloads=10 {}",
                dir.join("htop-3.3-1.fc42.x86_64.rpm").display()
            ),
        ]
    );
}

#[test]
fn dnf_rejects_a_bad_hash_before_touching_the_system() {
    let mut w = rpm_world(b"rpm one", "htop-3.3-1.fc42.x86_64.rpm");
    w.fetch = MapFetch::default().with("https://example/htop-3.3-1.fc42.x86_64.rpm", &b"tampered"[..]);
    let err = w.apply(Scope::System, &[dnf("htop", &[], "pinned")]).unwrap_err();
    assert!(format!("{err:#}").contains("hashes to"), "{err:#}");
    assert!(w.take().is_empty());
}

#[test]
fn dnf_failure_keeps_the_earlier_install() {
    let w = World::linux();
    w.answer("dnf install -y --setopt=max_parallel_downloads=10 b", 1, "");
    w.answer("dnf install -y --setopt=max_parallel_downloads=10 a b", 1, "");
    assert!(w.apply(Scope::System, &[dnf("a", &[], "pinned"), dnf("b", &[], "pinned")]).is_err());
    let lines = w.take();
    assert_eq!(lines.last().unwrap(), "dnf install -y --setopt=max_parallel_downloads=10 b");
    assert!(!lines.iter().any(|l| l.starts_with("dnf remove")), "{lines:#?}");
}

#[test]
fn dnf_is_left_to_the_image_on_image_hosts() {
    let image = Image {
        base: "quay.io/fedora/fedora-silverblue:42".into(),
        packages: None,
        kernel_args: vec![],
        distro: None,
        ..Default::default()
    };
    let w = World::new("x86_64-linux", Some(System::Image(image)));
    assert_eq!(w.facts.distro, "fedora");
    let d = dnf("htop", &[], "pinned");
    assert!(!DnfBackend.handles(&w.cx(Scope::System), &d.resource));
    assert_eq!(w.plan(Scope::System, &[d]).unwrap().unsupported.len(), 1);

    let arch = World::new(
        "x86_64-linux",
        Some(System::Distro(Distro {
            distro: "arch".into(),
            init: fspec_core::facts::Init::Systemd,
            packages: vec![],
            kernel_args: vec![],
            march: None,
            hardware: None,
        })),
    );
    assert!(!DnfBackend.handles(&arch.cx(Scope::System), &dnf("htop", &[], "pinned").resource));
}

#[test]
fn flatpak_removal_trashes_the_app_data_under_var_app() {
    let mut w = World::linux();
    w.lock.upsert(locked("firefox", "flatpak:org.mozilla.firefox", None, &[("any", commit("aaa"))]));
    let want = [flatpak("firefox", "org.mozilla.firefox")];
    let data = w.paths.home.join(".var/app/org.mozilla.firefox");
    fs::create_dir_all(data.join("config")).unwrap();
    fs::write(data.join("config/prefs"), "x").unwrap();

    w.apply(Scope::System, &want).unwrap();
    let plan = w.plan(Scope::System, &[]).unwrap();
    assert!(plan.to_string().contains("data to trash: ~/.var/app/org.mozilla.firefox"), "{plan}");
    w.apply(Scope::System, &[]).unwrap();
    assert!(!data.exists());
    let trashed = w.paths.home.join(".local/state/fspec/trash/system-2/firefox/0-org.mozilla.firefox/config/prefs");
    assert!(trashed.exists());

    w.apply(Scope::System, &want).unwrap();
    assert!(data.join("config/prefs").exists());
}

const TW: &str = "opensuse-tumbleweed";

fn is_snapshot_move(line: &str) -> bool {
    let rest = line.strip_prefix("zypper --non-interactive ").unwrap_or_default();
    ["refresh", "--no-refresh dist-upgrade", "--no-refresh modifyrepo"].iter().any(|c| rest.starts_with(c))
}

/// How each distro family spells its commands.
struct Fam {
    distro: &'static str,
    kind: &'static str,
    install: &'static str,
    remove: &'static str,
    version: &'static str,
    /// The start of the query that asks for many names at once, empty when there is none.
    batch: &'static str,
    /// What the version query prints for a package at 3.3.
    printed: &'static str,
    ext: &'static str,
}

const FAMS: [Fam; 5] = [
    Fam {
        distro: "fedora",
        kind: "dnf",
        install: "dnf install -y --setopt=max_parallel_downloads=10",
        remove: "dnf remove -y",
        version: "rpm -q --whatprovides --qf %{VERSION}-%{RELEASE}\\n",
        batch: "rpm -q --qf %{NAME}\\t",
        printed: "3.3-1",
        ext: "rpm",
    },
    Fam {
        distro: "arch",
        kind: "pacman",
        install: "pacman -S --noconfirm --needed --overwrite /etc/*",
        remove: "pacman -R --noconfirm",
        version: "pacman -Q",
        batch: "pacman -Q",
        printed: "htop 3.3-1",
        ext: "pkg.tar.zst",
    },
    Fam {
        distro: "debian",
        kind: "apt",
        install: "apt-get install -y",
        remove: "apt-get remove -y",
        version: "dpkg-query -W -f=${Version}",
        batch: "dpkg-query -W -f=${Package}",
        printed: "3.3-1",
        ext: "deb",
    },
    Fam {
        distro: "void",
        kind: "xbps",
        install: "xbps-install -y",
        remove: "xbps-remove -y",
        version: "xbps-query -p pkgver",
        batch: "",
        printed: "htop-3.3_1",
        ext: "xbps",
    },
    Fam {
        distro: TW,
        kind: "zypper",
        install: "zypper --non-interactive --no-refresh install --auto-agree-with-licenses",
        remove: "zypper --non-interactive --no-refresh remove --clean-deps",
        version: "rpm -q --whatprovides --qf %{VERSION}-%{RELEASE}\\n",
        batch: "rpm -q --qf %{NAME}\\t",
        printed: "3.3-1",
        ext: "rpm",
    },
];

impl Fam {
    fn pkg(&self, name: &str, names: &[&str]) -> Desired {
        pkg(name, json!({"kind": self.kind, "names": names}), "pinned")
    }

    fn world(&self) -> World {
        World::on(self.distro, &[])
    }

    /// The commands that install the cached `file` as `names`.
    fn install_file(&self, w: &World, file: &str, names: &str) -> Vec<String> {
        let dir = w.paths.root.join("var/cache/fspec/pkgs");
        let path = dir.join(file);
        match self.kind {
            "dnf" => vec![format!("dnf install -y --setopt=max_parallel_downloads=10 {}", path.display())],
            "pacman" => vec![format!("pacman -U --noconfirm --needed --overwrite /etc/* {}", path.display())],
            "apt" => vec![format!("apt-get install -y {}", path.display())],
            "zypper" => vec![format!("{} {}", self.install, path.display())],
            _ => vec![
                format!("xbps-rindex -a {}", path.display()),
                format!("xbps-install -y -R {} {names}", dir.display()),
            ],
        }
    }

    /// Answers the version queries as if `names` were installed at 3.3.
    fn answer_installed(&self, w: &World, names: &[&str]) {
        w.answer(self.version, 0, self.printed);
        if !self.batch.is_empty() {
            let sep = if self.kind == "pacman" { " " } else { "\t" };
            let out: String = names.iter().map(|n| format!("{n}{sep}3.3-1\n")).collect();
            w.answer(self.batch, 0, &out);
        }
    }

    fn is_query(&self, line: &str) -> bool {
        line.starts_with(self.version) || (!self.batch.is_empty() && line.starts_with(self.batch))
    }

    /// Leaves out version queries and the snapshot move a first Tumbleweed apply makes.
    fn without_queries(&self, lines: Vec<String>) -> Vec<String> {
        lines.into_iter().filter(|l| !self.is_query(l) && !is_snapshot_move(l)).collect()
    }
}

fn locked_file(w: &mut World, f: &Fam, version: &str, body: &[u8]) -> String {
    let file = format!("htop-{version}.x86_64.{}", f.ext);
    let url = format!("https://example/{file}");
    let artifact = Artifact { url: Some(url.clone()), hash: Some(sri(body)), ..Default::default() };
    w.lock.upsert(locked("htop", &format!("{}:", f.kind), Some(version), &[("x86_64-linux", artifact)]));
    w.fetch.bodies.insert(url, body.to_vec());
    file
}

#[test]
fn every_family_installs_by_name_reports_drift_and_removes() {
    for f in &FAMS {
        let w = f.world();
        f.answer_installed(&w, &["htop", "jq", "ripgrep"]);
        let want = [f.pkg("htop", &[]), f.pkg("tools", &["jq", "ripgrep"])];
        w.apply(Scope::System, &want).unwrap();
        let lines = w.take();
        assert_eq!(f.without_queries(lines.clone()), [format!("{} htop jq ripgrep", f.install)]);
        // One query records every version, or one per name without a batched query.
        let queries = if f.batch.is_empty() { 3 } else { 1 };
        assert_eq!(lines.iter().filter(|l| f.is_query(l)).count(), queries, "{}", f.kind);
        assert!(w.plan(Scope::System, &want).unwrap().changes.is_empty(), "{}", f.kind);

        w.forget_answers();
        f.answer_installed(&w, &["htop", "ripgrep"]);
        w.answer(&format!("{} jq", f.version), 1, "not installed");
        let plan = w.plan(Scope::System, &want).unwrap();
        assert_eq!(plan.changes.len(), 1, "{}: {plan}", f.kind);

        w.forget_answers();
        w.take();
        // jq went with htop's dependency cleanup, or by hand: it is not removed again, and no
        // install of it is journaled for a rollback.
        let lookup = crate::family::Family::of_distro(f.distro).unwrap().lookup("jq");
        w.answer(&lookup.to_string(), 1, "not installed");
        w.apply(Scope::System, &[]).unwrap();
        let removes: Vec<String> = w.take().into_iter().filter(|l| l.starts_with(f.remove)).collect();
        assert_eq!(removes, [format!("{} htop", f.remove), format!("{} ripgrep", f.remove)], "{}", f.kind);
    }
}

#[test]
fn every_family_detects_a_version_that_moved() {
    for f in &FAMS {
        let w = f.world();
        w.answer(f.version, 0, f.printed);
        let want = [f.pkg("htop", &[])];
        w.apply(Scope::System, &want).unwrap();
        w.forget_answers();
        let moved = f.printed.replace("3.3", "3.4");
        w.answer(f.version, 0, &moved);
        assert!(is_drift(&w.plan(Scope::System, &want).unwrap()), "{}", f.kind);
    }
}

#[test]
fn every_family_caches_the_locked_file_and_installs_it() {
    for f in &FAMS {
        let mut w = f.world();
        let file = locked_file(&mut w, f, "3.3-1", b"package one");
        let want = [f.pkg("htop", &[])];
        w.apply(Scope::System, &want).unwrap();
        let cached = w.paths.root.join("var/cache/fspec/pkgs").join(&file);
        assert_eq!(fs::read(&cached).unwrap(), b"package one", "{}", f.kind);
        assert_eq!(f.without_queries(w.take()), f.install_file(&w, &file, "htop"), "{}", f.kind);
        assert_eq!(w.state(Scope::System).entries[&want[0].resource.key()].record["file"], file.as_str());
        assert!(w.plan(Scope::System, &want).unwrap().changes.is_empty(), "{}", f.kind);
    }
}

#[test]
fn every_family_rejects_a_bad_hash_before_touching_the_system() {
    for f in &FAMS {
        let mut w = f.world();
        let file = locked_file(&mut w, f, "3.3-1", b"package one");
        w.fetch.bodies.insert(format!("https://example/{file}"), b"tampered".to_vec());
        let err = w.apply(Scope::System, &[f.pkg("htop", &[])]).unwrap_err();
        assert!(format!("{err:#}").contains("hashes to"), "{}: {err:#}", f.kind);
        assert!(w.take().is_empty(), "{}", f.kind);
    }
}

#[test]
fn every_family_journals_the_old_file_on_a_lock_bump() {
    for f in &FAMS {
        let mut w = f.world();
        let old = locked_file(&mut w, f, "3.3-1", b"package one");
        let want = [f.pkg("htop", &[]), f.pkg("zzz", &[])];
        w.apply(Scope::System, &want[..1]).unwrap();
        w.take();

        let new = locked_file(&mut w, f, "3.4-1", b"package two");
        assert!(is_drift(&w.plan(Scope::System, &want[..1]).unwrap()), "{}", f.kind);

        w.answer(&format!("{} zzz", f.install), 1, "");
        assert!(w.apply(Scope::System, &want).is_err(), "{}", f.kind);
        w.forget_answers();
        let mut expect = f.install_file(&w, &new, "htop");
        expect.push(format!("{} zzz", f.install));
        expect.extend(f.install_file(&w, &old, "htop"));
        assert_eq!(f.without_queries(w.take()), expect, "{}", f.kind);
    }
}

#[test]
fn every_family_keeps_the_earlier_install_when_a_later_one_fails() {
    for f in &FAMS {
        let w = f.world();
        w.answer(&format!("{} b", f.install), 1, "");
        w.answer(&format!("{} a b", f.install), 1, "");
        assert!(w.apply(Scope::System, &[f.pkg("a", &[]), f.pkg("b", &[])]).is_err());
        let lines = w.take();
        // The failed transaction of both falls back to one per package, so `a` lands.
        assert!(lines.contains(&format!("{} a", f.install)), "{}: {lines:#?}", f.kind);
        assert_eq!(lines.last(), Some(&format!("{} b", f.install)), "{}", f.kind);
        assert!(!lines.iter().any(|l| l.starts_with(f.remove)), "{}: {lines:#?}", f.kind);
    }
}

#[test]
fn apt_runs_noninteractive() {
    let w = World::on("debian", &[]);
    w.apply(Scope::System, &[FAMS[2].pkg("htop", &[])]).unwrap();
    let calls = w.runner.calls.lock().unwrap();
    let install = calls.iter().find(|c| c.program == "apt-get").unwrap();
    assert_eq!(install.env, [("DEBIAN_FRONTEND".to_string(), "noninteractive".to_string())]);
}

#[test]
fn distro_managers_claim_only_their_own_distro_and_never_image_hosts() {
    for (i, f) in FAMS.iter().enumerate() {
        for (j, other) in FAMS.iter().enumerate() {
            let w = other.world();
            let claimed = ALL.iter().filter(|b| b.handles(&w.cx(Scope::System), &f.pkg("htop", &[]).resource)).count();
            assert_eq!(claimed, usize::from(i == j), "{} source on {}", f.kind, other.distro);
        }
    }
    let image = Image {
        base: "quay.io/fedora/fedora-silverblue:42".into(),
        packages: None,
        kernel_args: vec![],
        distro: None,
        ..Default::default()
    };
    let w = World::new("x86_64-linux", Some(System::Image(image)));
    let want = FAMS[0].pkg("htop", &[]);
    assert!(!ALL.iter().any(|b| b.handles(&w.cx(Scope::System), &want.resource)));
}

fn distro_res(distro: &str, packages: &[&str]) -> Desired {
    let packages: Vec<_> = packages.iter().map(ToString::to_string).collect();
    Desired {
        resource: Resource::Distro(Distro {
            distro: distro.into(),
            init: fspec_core::facts::Init::Systemd,
            packages,
            kernel_args: vec![],
            march: None,
            hardware: None,
        }),
        owner: None,
    }
}

#[test]
fn distro_backend_installs_the_diff_of_the_base_packages() {
    for f in &FAMS {
        let w = World::on(f.distro, &["a", "b"]);
        w.apply(Scope::System, &[distro_res(f.distro, &["a", "b"])]).unwrap();
        assert_eq!(f.without_queries(w.take()).last().unwrap(), &format!("{} a b", f.install), "{}", f.kind);

        w.apply(Scope::System, &[distro_res(f.distro, &["b", "c"])]).unwrap();
        let lines = f.without_queries(w.take());
        assert_eq!(&lines[lines.len() - 2..], [format!("{} a", f.remove), format!("{} c", f.install)], "{}", f.kind);

        let rec = &w.state(Scope::System).entries[&distro_res(f.distro, &[]).resource.key()].record;
        assert_eq!(rec["names"], json!(["b", "c"]));
        assert!(w.plan(Scope::System, &[distro_res(f.distro, &["b", "c"])]).unwrap().changes.is_empty());
    }
}

#[test]
fn distro_backend_rolls_back_a_failed_install_and_reports_drift() {
    let f = &FAMS[1];
    let w = World::on(f.distro, &["a"]);
    w.answer(f.version, 0, "a 1.0-1");
    let want = [distro_res(f.distro, &["a"])];
    w.apply(Scope::System, &want).unwrap();
    w.take();

    w.answer(&format!("{} z", f.version), 1, "");
    w.answer(&format!("{} z", f.install), 1, "");
    assert!(w.apply(Scope::System, &[distro_res(f.distro, &["a", "z"])]).is_err());
    let lines = f.without_queries(w.take());
    assert_eq!(lines.last(), Some(&format!("{} z", f.install)), "a failed install has nothing to undo");

    w.forget_answers();
    w.answer(f.version, 1, "");
    assert!(is_drift(&w.plan(Scope::System, &want).unwrap()));
}

#[test]
fn btrfs_snapshot_is_taken_before_the_commit_only_on_btrfs() {
    let want = [distro_res("arch", &["linux"])];
    let w = World::on("arch", &["linux"]);
    w.answer("findmnt -no FSTYPE", 0, "ext4\n");
    w.apply(Scope::System, &want).unwrap();
    assert!(w.take().iter().all(|l| !l.starts_with("btrfs")));

    let w = World::on("arch", &["linux"]);
    w.answer("findmnt -no FSTYPE", 0, "btrfs\n");
    w.apply(Scope::System, &want).unwrap();
    let lines = w.take();
    let root = w.paths.system("/").display().to_string();
    let snap = format!("btrfs subvolume snapshot -r {root} {}", w.paths.system("/.snapshots/fspec-1").display());
    let at = lines.iter().position(|l| *l == snap).unwrap_or_else(|| panic!("{lines:?}"));
    let install = lines.iter().position(|l| l.starts_with("pacman -S")).unwrap();
    assert!(at < install, "{lines:?}");

    // Nothing to change, nothing to snapshot.
    w.apply(Scope::System, &want).unwrap();
    assert!(w.take().iter().all(|l| !l.starts_with("btrfs")));
}

#[test]
fn a_new_snapshot_leaves_only_the_newest_three() {
    let w = World::on("arch", &[]);
    w.answer("findmnt -no FSTYPE", 0, "btrfs\n");
    let dir = w.paths.system("/.snapshots");
    for g in [2, 3, 9, 10, 11, 12] {
        fs::create_dir_all(dir.join(format!("fspec-{g}"))).unwrap();
    }
    fs::create_dir_all(dir.join("187")).unwrap();
    w.apply(Scope::System, &[distro_res("arch", &["linux"])]).unwrap();
    let deletes: Vec<String> = w.take().into_iter().filter(|l| l.starts_with("btrfs subvolume delete")).collect();
    let del = |g: u32| format!("btrfs subvolume delete {}", dir.join(format!("fspec-{g}")).display());
    assert_eq!(deletes, [del(9), del(3), del(2)]);
}

fn moss_line(args: &[&str]) -> String {
    fspec_core::moss::moss(crate::family::LOADER_CONF, args.iter().copied()).to_string()
}

#[test]
fn moss_installs_by_name_and_keeps_the_earlier_install() {
    let w = World::on("aerynos", &[]);
    fs::create_dir_all(w.paths.root.join("usr")).unwrap();
    fs::write(w.paths.root.join("usr/.stateID"), "7\n").unwrap();
    let pkg = |n: &str| pkg(n, json!({"kind": "moss", "names": []}), "pinned");
    w.answer(&moss_line(&["-y", "install", "b"]), 1, "");
    w.answer(&moss_line(&["-y", "install", "a", "b"]), 1, "");
    assert!(w.apply(Scope::System, &[pkg("a"), pkg("b")]).is_err());
    let lines = w.take();
    assert!(lines.contains(&moss_line(&["-y", "install", "a"])), "{lines:#?}");
    assert_eq!(lines.last(), Some(&moss_line(&["-y", "install", "b"])));
    assert!(!lines.iter().any(|l| l.contains("remove")), "{lines:#?}");
}

#[test]
fn moss_versions_come_from_the_installed_list() {
    let w = World::on("aerynos", &[]);
    let query = "sh -c";
    w.answer(query, 0, "3.4.1-12\n");
    w.apply(Scope::System, &[pkg("htop", json!({"kind": "moss", "names": []}), "pinned")]).unwrap();
    let state = w.state(Scope::System);
    let rec = &state.entries.values().next().unwrap().record;
    assert_eq!(rec["versions"]["htop"], "3.4.1-12");
}

const ROLLING_OSS: &str = "[repo-oss]\nname=openSUSE-Tumbleweed-Oss\nenabled=1\nautorefresh=1\nbaseurl=http://download.opensuse.org/tumbleweed/repo/oss/\n";
const OPENH264: &str =
    "[repo-openh264]\nenabled=1\nautorefresh=1\nbaseurl=http://codecs.opensuse.org/openh264/openSUSE_Tumbleweed\n";

fn tumbleweed() -> World {
    let w = World::on(TW, &["htop"]);
    let dir = w.paths.root.join("etc/zypp/repos.d");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("repo-oss.repo"), ROLLING_OSS).unwrap();
    fs::write(dir.join("repo-openh264.repo"), OPENH264).unwrap();
    w
}

fn snapshot_var(w: &World) -> String {
    fs::read_to_string(w.paths.root.join("etc/zypp/vars.d/fspec_snapshot")).unwrap()
}

/// Stands in for zypper's own write of `modifyrepo --disable repo-oss`.
fn disable_rolling(w: &World) {
    fs::write(w.paths.root.join("etc/zypp/repos.d/repo-oss.repo"), ROLLING_OSS.replace("enabled=1", "enabled=0"))
        .unwrap();
}

#[test]
fn tumbleweed_points_the_repos_at_the_locked_snapshot_then_upgrades() {
    let w = tumbleweed();
    let want = [distro_res(TW, &["htop"])];
    w.apply(Scope::System, &want).unwrap();
    let lines: Vec<String> =
        w.take().into_iter().filter(|l| !l.starts_with("rpm -q") && !l.starts_with("findmnt")).collect();
    assert_eq!(
        lines,
        [
            "zypper --non-interactive --no-refresh install --dry-run --auto-agree-with-licenses htop",
            "zypper --non-interactive refresh",
            "zypper --non-interactive --no-refresh modifyrepo --disable repo-oss",
            "zypper --non-interactive refresh --force fspec-oss fspec-non-oss",
            "zypper --xmlout --non-interactive --no-refresh dist-upgrade --auto-agree-with-licenses --dry-run",
            "zypper --non-interactive --no-refresh dist-upgrade --auto-agree-with-licenses",
            "getent hosts download.opensuse.org",
            "zypper --non-interactive --no-refresh install --auto-agree-with-licenses htop",
        ]
    );
    assert_eq!(snapshot_var(&w), "20261018\n");
    let oss = fs::read_to_string(w.paths.root.join("etc/zypp/repos.d/fspec-oss.repo")).unwrap();
    assert!(
        oss.contains("baseurl=https://download.opensuse.org/history/${fspec_snapshot}/tumbleweed/repo/oss/"),
        "{oss}"
    );
    let rec = &w.state(Scope::System).entries[&want[0].resource.key()].record;
    assert_eq!(rec["repo_snapshot"], "20261018");

    disable_rolling(&w);
    assert!(w.plan(Scope::System, &want).unwrap().changes.is_empty());

    let mut w = w;
    w.lock.zypper.insert("h".into(), LockedZypper { snapshot: "20261020".into() });
    let plan = w.plan(Scope::System, &want).unwrap();
    assert!(is_drift(&plan), "{plan}");
    assert!(plan.to_string().contains("repos are at snapshot 20261018, the lock says 20261020"), "{plan}");
    w.apply(Scope::System, &want).unwrap();
    let lines: Vec<String> = w.take().into_iter().filter(|l| l.starts_with("zypper")).collect();
    assert_eq!(
        lines,
        [
            "zypper --non-interactive refresh",
            "zypper --non-interactive refresh --force fspec-oss fspec-non-oss",
            "zypper --xmlout --non-interactive --no-refresh dist-upgrade --auto-agree-with-licenses --dry-run",
            "zypper --non-interactive --no-refresh dist-upgrade --auto-agree-with-licenses",
        ]
    );
    assert_eq!(snapshot_var(&w), "20261020\n");
}

#[test]
fn a_negative_distro_package_is_removed_even_when_every_positive_one_is_live() {
    let w = tumbleweed();
    let want = [distro_res(TW, &["htop", "!power-profiles-daemon"])];
    w.apply(Scope::System, &want).unwrap();
    assert!(w.take().iter().any(|l| l.ends_with("licenses htop !power-profiles-daemon")));
    disable_rolling(&w);
    w.answer("rpm -q --whatprovides --qf %{VERSION}-%{RELEASE}\\n power-profiles-daemon", 0, "1.0-1");
    w.apply(Scope::System, &want).unwrap();
    assert!(w.take().iter().any(|l| l.ends_with("licenses !power-profiles-daemon")));
}

#[test]
fn a_failed_app_change_puts_back_the_distro_package_it_removed() {
    let w = tumbleweed();
    w.apply(Scope::System, &[distro_res(TW, &["htop"])]).unwrap();
    disable_rolling(&w);
    w.take();
    w.answer("rpm -q --whatprovides --qf %{NAME}\\n power-profiles-daemon", 0, "power-profiles-daemon\n");
    let want = [
        distro_res(TW, &["htop", "!power-profiles-daemon"]),
        pkg("broken", json!({"kind": "npm", "name": "broken"}), "pinned"),
    ];
    let backends: Vec<&dyn Backend> = ALL.into_iter().chain([&aur::Broken as &dyn Backend]).collect();
    apply_scope(&Cx { undo_installs: true, ..w.cx(Scope::System) }, &backends, &want).unwrap_err();
    let lines = w.take();
    let back = "zypper --non-interactive --no-refresh install --auto-agree-with-licenses power-profiles-daemon";
    assert!(lines.iter().any(|l| l == back), "{lines:#?}");
}

#[test]
fn an_unmanaged_repo_failure_is_isolated_and_the_rest_of_the_apply_succeeds() {
    let w = tumbleweed();
    fs::write(
        w.paths.root.join("etc/zypp/repos.d/google-chrome.repo"),
        "[google-chrome]\nenabled=1\nbaseurl=https://dl.google.com/linux/chrome/rpm/stable/x86_64\n",
    )
    .unwrap();
    w.answer("zypper --non-interactive refresh --force", 0, "");
    w.runner.respond_once(
        "zypper --non-interactive --no-refresh dist-upgrade",
        Output {
            status: 4,
            stdout: "[google-chrome|https://dl.google.com/linux/chrome/rpm/stable/x86_64] Failed to retrieve new repository metadata.\n\
                     Warning: Skipping repository 'google-chrome' because of the above error.\n\
                     Some of the repositories have not been refreshed because of an error.\n"
                .into(),
            stderr: String::new(),
        },
    );
    fs::write(
        w.paths.root.join("etc/zypp/repos.d/google-chrome.repo"),
        "[google-chrome]\nenabled=0\nbaseurl=https://dl.google.com/linux/chrome/rpm/stable/x86_64\n",
    )
    .unwrap();
    let file = Desired {
        resource: serde_json::from_value(json!({"kind": "file", "path": "/etc/example", "content": "changed\n"}))
            .unwrap(),
        owner: None,
    };
    let want = [distro_res(TW, &["htop"]), file];
    let backends: Vec<&dyn Backend> = ALL.iter().copied().chain([&fspec_files::FileBackend as &dyn Backend]).collect();
    apply_scope(&w.cx(Scope::System), &backends, &want).unwrap();
    assert_eq!(fs::read_to_string(w.paths.root.join("etc/example")).unwrap(), "changed\n");
    let lines = w.take();
    assert_eq!(lines.iter().filter(|l| l.contains("modifyrepo --disable google-chrome")).count(), 1, "{lines:#?}");
    assert!(lines.iter().any(|l| l.contains("dist-upgrade --auto-agree-with-licenses")), "{lines:#?}");
    assert!(!lines.iter().any(|l| l.contains("modifyrepo --disable repo-openh264")), "{lines:#?}");
    assert!(w.state(Scope::System).entries.contains_key(&want[0].resource.key()));
    assert_eq!(lines.iter().filter(|l| l.starts_with("zypper --non-interactive --no-refresh dist-upgrade")).count(), 2);
}

const NOTEBOOK_PROBLEM: &str = "Problem: 1: the installed python313-notebook-7.5.6-1.3.noarch requires \
     '(python313-jupyterlab >= 4.5.1 with python313-jupyterlab < 4.6)', but this requirement cannot be provided\n \
     Solution 1: Following actions will be done:\n  deinstallation of python313-notebook-7.5.6-1.3.noarch\n \
     Solution 2: keep obsolete python313-jupyterlab-4.5.11-1.1.noarch\n \
     Solution 3: break python313-notebook-7.5.6-1.3.noarch by ignoring some of its dependencies\n";
const DUP: &str = "zypper --non-interactive --no-refresh dist-upgrade";

fn lock_of(name: &str) -> String {
    format!("zypper --non-interactive --no-refresh addlock --comment 'fspec snapshot transition' {name}")
}

/// zypper prints one problem's solutions per run, so the second kept package only shows once the
/// first is locked. The fixtures are what the 20261121 to 20261127 move printed.
#[test]
fn a_snapshot_keeps_an_installed_dependency_the_new_snapshot_dropped() {
    let w = tumbleweed();
    let second = "Problem: 1: the installed python313-jupyterlab-4.5.11-1.1.noarch requires \
                  'jupyter-jupyterlab = 4.5.11', but this requirement cannot be provided\n \
                  Solution 1: deinstallation of python313-jupyterlab-4.5.11-1.1.noarch\n \
                  Solution 2: keep obsolete jupyter-jupyterlab-4.5.11-1.1.noarch\n";
    // The one registered last answers first.
    w.runner.respond_once(DUP, Output { status: 4, stdout: second.into(), stderr: String::new() });
    w.runner.respond_once(DUP, Output { status: 4, stdout: NOTEBOOK_PROBLEM.into(), stderr: String::new() });
    w.apply(Scope::System, &[distro_res(TW, &["htop"])]).unwrap();
    let lines = w.take();
    let at = |needle: &str| lines.iter().position(|l| l == needle).unwrap_or_else(|| panic!("no {needle}: {lines:#?}"));
    assert!(at(&lock_of("python313-jupyterlab")) < at(&lock_of("jupyter-jupyterlab")), "{lines:#?}");
    for name in ["python313-jupyterlab", "jupyter-jupyterlab"] {
        at(&format!("zypper --non-interactive --no-refresh removelock {name}"));
    }
    assert_eq!(lines.iter().filter(|l| l.starts_with(DUP)).count(), 3, "{lines:#?}");
    assert!(!lines.iter().any(|l| l.contains("--force-resolution")), "{lines:#?}");
    assert!(w.state(Scope::System).entries.contains_key(&distro_res(TW, &[]).resource.key()));
}

#[test]
fn a_kept_dependency_that_still_does_not_resolve_is_forced_after_a_dry_run() {
    let w = tumbleweed();
    w.answer(DUP, 4, NOTEBOOK_PROBLEM);
    w.answer(&format!("{DUP} --auto-agree-with-licenses --force-resolution"), 0, "");
    w.apply(Scope::System, &[distro_res(TW, &["htop"])]).unwrap();
    let lines = w.take();
    let at = |needle: &str| {
        lines.iter().position(|l| l.ends_with(needle)).unwrap_or_else(|| panic!("no {needle}: {lines:#?}"))
    };
    assert_eq!(
        lines.iter().filter(|l| l.ends_with("dist-upgrade --auto-agree-with-licenses")).count(),
        2,
        "{lines:#?}"
    );
    assert!(at("--force-resolution --dry-run") < at("--force-resolution"), "{lines:#?}");
    assert!(lines.last().is_some_and(|l| !l.contains("addlock")), "{lines:#?}");
}

#[test]
fn a_snapshot_move_whose_scriptlet_failed_is_kept() {
    let w = tumbleweed();
    w.runner.respond_once(DUP, Output { status: 107, ..Default::default() });
    w.apply(Scope::System, &[distro_res(TW, &["htop"])]).unwrap();
    assert_eq!(snapshot_var(&w), "20261018\n");
}

#[test]
fn a_repo_that_cannot_load_does_not_fail_an_install_or_a_refresh() {
    let w = tumbleweed();
    w.answer(
        "zypper --non-interactive refresh",
        4,
        "Skipping repository 'google-chrome' because of the above error.\n",
    );
    w.answer("zypper --non-interactive refresh --force", 0, "");
    w.answer("zypper --non-interactive --no-refresh install --auto-agree-with-licenses", 106, "");
    w.apply(Scope::System, &[distro_res(TW, &["htop"])]).unwrap();
}

#[test]
fn a_zypper_solver_conflict_still_rolls_the_apply_back() {
    let w = tumbleweed();
    w.answer("zypper --non-interactive --no-refresh dist-upgrade", 4, "Problem: 1: ffmpeg conflicts with libavcodec\n");
    let err = w.apply(Scope::System, &[distro_res(TW, &["htop"])]).unwrap_err();
    assert!(format!("{err:#}").contains("rolled back"), "{err:#}");
    assert!(w.state(Scope::System).entries.is_empty());
    let calls = w.runner.lines();
    assert_eq!(calls.iter().filter(|l| l.starts_with("zypper --non-interactive --no-refresh dist-upgrade")).count(), 1);
}

#[test]
fn an_upgrade_that_moved_nothing_puts_the_old_snapshot_back_and_that_is_all() {
    let mut w = tumbleweed();
    let want = [distro_res(TW, &[])];
    w.apply(Scope::System, &want).unwrap();
    disable_rolling(&w);
    w.take();

    w.lock.zypper.insert("h".into(), LockedZypper { snapshot: "20261020".into() });
    w.answer("zypper --non-interactive --no-refresh dist-upgrade", 8, "");
    assert!(w.apply(Scope::System, &want).is_err());
    assert_eq!(snapshot_var(&w), "20261018\n");
    assert_eq!(w.take().iter().filter(|l| l.starts_with(DUP)).count(), 1);
}

#[test]
fn a_first_pin_that_fails_reenables_the_rolling_repos() {
    let w = tumbleweed();
    w.answer("zypper --non-interactive --no-refresh dist-upgrade", 8, "");
    assert!(w.apply(Scope::System, &[distro_res(TW, &[])]).is_err());
    let lines = w.take();
    let n = lines.len();
    assert_eq!(lines[n - 1..], ["zypper --non-interactive --no-refresh modifyrepo --enable repo-oss".to_string()]);
    assert!(!w.paths.root.join("etc/zypp/vars.d/fspec_snapshot").exists());
    assert!(!w.paths.root.join("etc/zypp/repos.d/fspec-oss.repo").exists());
}

#[test]
fn tumbleweed_without_a_pin_asks_for_fspec_update() {
    let mut w = tumbleweed();
    w.lock.zypper.clear();
    let err = w.apply(Scope::System, &[distro_res(TW, &[])]).unwrap_err();
    assert!(format!("{err:#}").contains("pins no Tumbleweed snapshot for host h"), "{err:#}");
}

#[test]
fn aarch64_tumbleweed_keeps_the_rolling_ports_repos() {
    let distro = Distro {
        distro: TW.into(),
        init: fspec_core::facts::Init::Systemd,
        packages: vec![],
        kernel_args: vec![],
        march: None,
        hardware: None,
    };
    let w = World::new("aarch64-linux", Some(System::Distro(distro)));
    w.apply(Scope::System, &[distro_res(TW, &[])]).unwrap();
    assert!(!w.take().iter().any(|l| l.contains("dist-upgrade") || l.contains("modifyrepo")));
    assert!(!w.paths.root.join("etc/zypp/vars.d/fspec_snapshot").exists());
    assert!(!w.paths.root.join("etc/zypp/repos.d/fspec-oss.repo").exists());
}

const ONEPASSWORD_FPR: &str = "3FEF9748469ADBE15DA7CA80AC2D62742012EA22";
const KEY_URL: &str = "https://downloads.1password.com/linux/keys/1password.asc";
const REPO_URL: &str = "https://downloads.1password.com/linux/rpm/stable/x86_64";

fn repo_res(fingerprint: &str) -> Desired {
    let r = json!({"kind": "repo", "name": "1password", "url": REPO_URL, "key": KEY_URL, "fingerprint": fingerprint});
    Desired { resource: serde_json::from_value(r).unwrap(), owner: None }
}

fn gpg_says(w: &World, fingerprint: &str) {
    w.answer(
        "gpg --batch --with-colons --show-keys",
        0,
        &format!("pub:-:4096:1:AC2D62742012EA22:::\nfpr:::::::::{fingerprint}:\n"),
    );
}

#[test]
fn a_repo_imports_its_pinned_key_before_zypper_adds_it_and_its_packages_install_after() {
    let mut w = tumbleweed();
    disable_rolling(&w);
    w.fetch.bodies.insert(KEY_URL.into(), b"armored key".to_vec());
    gpg_says(&w, ONEPASSWORD_FPR);
    w.answer("rpm -q gpg-pubkey-2012ea22", 1, "");
    let cli = pkg("1password-cli", json!({"kind": "zypper", "names": []}), "pinned");
    let want = [cli, repo_res(ONEPASSWORD_FPR), distro_res(TW, &[])];
    w.apply(Scope::System, &want).unwrap();
    let lines = w.take();
    let at = |prefix: &str| {
        lines.iter().position(|l| l.starts_with(prefix)).unwrap_or_else(|| panic!("{prefix}: {lines:#?}"))
    };
    let key = w.paths.root.join("var/cache/fspec/keys/1password.asc");
    assert_eq!(fs::read(&key).unwrap(), b"armored key");
    assert!(at("gpg") < at("rpm --import"));
    assert!(
        at("rpm --import")
            < at(&format!("zypper --non-interactive --no-refresh addrepo --no-refresh {REPO_URL} 1password"))
    );
    assert!(
        at("zypper --non-interactive --no-refresh addrepo") < at("zypper --non-interactive --no-refresh dist-upgrade")
    );
    assert!(
        at("zypper --non-interactive --no-refresh dist-upgrade")
            < at("zypper --non-interactive --no-refresh install --auto-agree-with-licenses 1password-cli")
    );

    w.take();
    w.apply(Scope::System, &[want[0].clone(), want[2].clone()]).unwrap();
    assert!(!w.take().iter().any(|l| l.contains("removerepo")), "removerepo only runs for a repo zypper knows");
}

#[test]
fn a_repo_key_with_another_fingerprint_stops_the_apply_before_anything_changes() {
    let mut w = tumbleweed();
    w.fetch.bodies.insert(KEY_URL.into(), b"armored key".to_vec());
    gpg_says(&w, "0000000000000000000000000000000000000000");
    let err = w.apply(Scope::System, &[repo_res(ONEPASSWORD_FPR)]).unwrap_err();
    assert!(format!("{err:#}").contains("the spec pins 3FEF9748"), "{err:#}");
    assert!(w.take().iter().all(|l| l.starts_with("gpg")));
}

#[test]
fn a_known_repo_at_another_url_is_replaced_and_a_dropped_one_removed() {
    let mut w = tumbleweed();
    disable_rolling(&w);
    let file = w.paths.root.join("etc/zypp/repos.d/1password.repo");
    fs::write(&file, "[1password]\nenabled=1\nbaseurl=https://old.example/rpm\n").unwrap();
    w.fetch.bodies.insert(KEY_URL.into(), b"armored key".to_vec());
    gpg_says(&w, ONEPASSWORD_FPR);
    let want = [repo_res(ONEPASSWORD_FPR)];
    w.apply(Scope::System, &want).unwrap();
    let lines: Vec<String> = w.take().into_iter().filter(|l| l.contains("repo ")).collect();
    assert_eq!(
        lines,
        [
            "zypper --non-interactive --no-refresh removerepo 1password".to_string(),
            format!("zypper --non-interactive --no-refresh addrepo --no-refresh {REPO_URL} 1password"),
        ]
    );

    fs::write(&file, format!("[1password]\nenabled=1\nbaseurl={REPO_URL}\n")).unwrap();
    assert!(w.plan(Scope::System, &want).unwrap().changes.is_empty());
    w.apply(Scope::System, &[]).unwrap();
    assert_eq!(w.take(), ["zypper --non-interactive --no-refresh removerepo 1password"]);
}

#[test]
fn repo_is_for_zypper_distros_only() {
    let w = World::linux();
    let r = json!({"kind": "repo", "name": "x", "url": "https://example/x"});
    let want = [Desired { resource: serde_json::from_value(r).unwrap(), owner: None }];
    let err = w.apply(Scope::System, &want).unwrap_err();
    assert!(format!("{err:#}").contains("repo(...) is for zypper distros"), "{err:#}");
}

fn from_1password(name: &str) -> Desired {
    pkg(name, json!({"kind": "zypper", "names": [], "repo": "1password"}), "pinned")
}

#[test]
fn a_package_tied_to_a_repo_installs_from_it_apart_from_the_batch() {
    let w = tumbleweed();
    disable_rolling(&w);
    fs::write(
        w.paths.root.join("etc/zypp/repos.d/1password.repo"),
        format!("[1password]\nenabled=1\nbaseurl={REPO_URL}\n"),
    )
    .unwrap();
    let plain = pkg("htop", json!({"kind": "zypper", "names": []}), "pinned");
    let other = pkg("btop", json!({"kind": "zypper", "names": []}), "pinned");
    w.apply(Scope::System, &[from_1password("1password-cli"), plain, other]).unwrap();
    let installs: Vec<String> = w.take().into_iter().filter(|l| l.contains(" install ")).collect();
    assert!(
        installs.contains(
            &"zypper --non-interactive --no-refresh install --auto-agree-with-licenses --oldpackage --from 1password 1password-cli"
                .into()
        ),
        "{installs:#?}"
    );
    assert!(installs.iter().all(|l| !l.contains("--from") || !l.contains("htop")), "{installs:#?}");
}

#[test]
fn a_repo_package_the_distro_built_drifts_until_it_comes_from_the_repo() {
    let w = tumbleweed();
    disable_rolling(&w);
    fs::write(
        w.paths.root.join("etc/zypp/repos.d/1password.repo"),
        format!("[1password]\nenabled=1\nbaseurl={REPO_URL}\n"),
    )
    .unwrap();
    let search = "zypper --non-interactive --no-refresh -x search --match-exact -s -i 1password-cli";
    let want = [from_1password("1password-cli")];
    w.apply(Scope::System, &want).unwrap();
    w.take();

    let solvable = |repo: &str| format!(r#"<solvable status="installed" name="1password-cli" repository="{repo}"/>"#);
    w.answer(search, 0, &solvable("openSUSE Tumbleweed repo/oss/"));
    let changes = w.plan(Scope::System, &want).unwrap().changes;
    assert_eq!(changes.len(), 1, "{changes:?}");
    w.apply(Scope::System, &want).unwrap();
    assert!(
        w.take().contains(
            &"zypper --non-interactive --no-refresh install --auto-agree-with-licenses --oldpackage --from 1password 1password-cli"
                .into()
        )
    );

    w.answer(search, 0, &solvable("1password"));
    assert!(w.plan(Scope::System, &want).unwrap().changes.is_empty());
    fs::write(
        w.paths.root.join("etc/zypp/repos.d/1password.repo"),
        format!("[1password]\nname=1Password Stable Channel\nenabled=1\nbaseurl={REPO_URL}\n"),
    )
    .unwrap();
    w.answer(search, 0, &solvable("1Password Stable Channel"));
    assert!(w.plan(Scope::System, &want).unwrap().changes.is_empty());
    w.answer(search, 0, &solvable("(System Packages)"));
    assert!(w.plan(Scope::System, &want).unwrap().changes.is_empty());
}

#[test]
fn a_repo_whose_key_cannot_be_fetched_is_deferred_with_its_packages() {
    let w = tumbleweed();
    disable_rolling(&w);
    let want = [from_1password("1password-cli"), repo_res(ONEPASSWORD_FPR), distro_res(TW, &[])];
    w.apply(Scope::System, &want).unwrap();
    let lines = w.take();
    assert!(!lines.iter().any(|l| l.contains("addrepo") || l.contains("1password-cli")), "{lines:#?}");
    assert!(lines.iter().any(|l| l.contains("dist-upgrade")), "the rest of the apply goes on: {lines:#?}");
    let state = w.state(Scope::System);
    assert!(state.entries.keys().all(|k| k.kind == "distro"), "{:?}", state.entries.keys());
    let pending: Vec<String> =
        w.plan(Scope::System, &want).unwrap().changes.iter().map(|c| c.key.to_string()).collect();
    assert_eq!(pending, ["pkg:1password-cli", "repo:1password"]);
}

#[test]
fn a_repo_add_refresh_failure_is_deferred_not_fatal() {
    let mut w = tumbleweed();
    disable_rolling(&w);
    w.fetch.bodies.insert(KEY_URL.into(), b"armored key".to_vec());
    gpg_says(&w, ONEPASSWORD_FPR);
    w.answer("zypper --non-interactive --no-refresh addrepo", 4, "");
    let want = [from_1password("1password-cli"), repo_res(ONEPASSWORD_FPR), distro_res(TW, &[])];
    w.apply(Scope::System, &want).unwrap();
    assert!(w.state(Scope::System).entries.keys().all(|k| k.kind == "distro"));
}

#[test]
fn a_repo_that_cannot_refresh_is_disabled_and_deferred() {
    let mut w = tumbleweed();
    disable_rolling(&w);
    w.fetch.bodies.insert(KEY_URL.into(), b"armored key".to_vec());
    gpg_says(&w, ONEPASSWORD_FPR);
    w.answer("zypper --non-interactive refresh 1password", 4, "");
    let want = [from_1password("1password-cli"), repo_res(ONEPASSWORD_FPR), distro_res(TW, &[])];
    w.apply(Scope::System, &want).unwrap();
    let lines = w.take();
    let at = |prefix: &str| {
        lines.iter().position(|l| l.starts_with(prefix)).unwrap_or_else(|| panic!("{prefix}: {lines:#?}"))
    };
    assert!(
        at("zypper --non-interactive refresh 1password")
            < at("zypper --non-interactive --no-refresh modifyrepo --disable 1password")
    );
    assert!(
        at("zypper --non-interactive --no-refresh modifyrepo --disable 1password")
            < at("zypper --non-interactive --no-refresh dist-upgrade")
    );
    assert!(!lines.iter().any(|l| l.contains("install --auto-agree-with-licenses 1password-cli")), "{lines:#?}");
}

#[test]
fn repo_on_a_package_needs_a_zypper_distro() {
    let w = World::linux();
    let err =
        w.apply(Scope::System, &[pkg("x", json!({"kind": "dnf", "names": [], "repo": "r"}), "pinned")]).unwrap_err();
    assert!(format!("{err:#}").contains("not a zypper distro"), "{err:#}");
}

#[test]
fn a_failed_apply_keeps_the_distro_packages_it_installed() {
    let f = &FAMS[1];
    let w = World::on(f.distro, &[]);
    w.answer(f.version, 0, "a 1.0-1");
    w.answer(&format!("{} zzz", f.install), 1, "");
    assert!(w.apply(Scope::System, &[distro_res(f.distro, &["a", "new"]), f.pkg("zzz", &[])]).is_err());
    let lines = f.without_queries(w.take());
    assert_eq!(lines.last(), Some(&format!("{} zzz", f.install)), "{lines:#?}");
    assert!(!lines.iter().any(|l| l.starts_with(f.remove)), "{lines:#?}");
}

#[test]
fn a_bang_name_swaps_out_a_conflicting_package_and_a_failed_apply_keeps_the_swap() {
    let w = tumbleweed();
    disable_rolling(&w);
    w.answer("rpm -q --whatprovides --qf %{VERSION}-%{RELEASE}\\n power-profiles-daemon", 0, "0.30-1.6");
    w.answer("rpm -q --whatprovides --qf %{VERSION}-%{RELEASE}\\n tuned-ppd", 1, "");
    let want = [
        distro_res(TW, &["tuned-ppd", "!power-profiles-daemon"]),
        pkg("zzz", json!({"kind": "zypper", "names": []}), "pinned"),
    ];
    w.answer("zypper --non-interactive --no-refresh install --auto-agree-with-licenses zzz", 1, "");
    assert!(w.apply(Scope::System, &want).is_err());
    let lines = w.take();
    let install =
        "zypper --non-interactive --no-refresh install --auto-agree-with-licenses tuned-ppd !power-profiles-daemon";
    assert!(lines.iter().any(|l| l == install), "{lines:#?}");
    assert!(
        !lines.iter().any(|l| l.contains("remove tuned-ppd") || l.ends_with("licenses power-profiles-daemon")),
        "{lines:#?}"
    );

    let err = World::on("fedora", &[]).apply(Scope::System, &[distro_res("fedora", &["!x"])]).unwrap_err();
    assert!(format!("{err:#}").contains("for zypper and pacman distros"), "{err:#}");
}

#[test]
fn a_bang_name_on_pacman_goes_before_the_package_that_replaces_it() {
    let w = World::on("arch", &[]);
    w.answer("pacman -Q rust", 0, "rust 1:1.91.0-1");
    w.answer("pacman -Q rustup", 1, "");
    w.answer("pacman -Sp", 0, "gcc-libs|15|libgcc\nrustup|1.28.2-1|cargo rust=1.91\n");
    w.answer("pacman -Rp", 0, "rust|1:1.91.0-1|cargo rustfmt\n");
    w.answer("pacman -S --noconfirm --needed --overwrite /etc/* rustup", 1, "");
    assert!(w.apply(Scope::System, &[distro_res("arch", &["rustup", "!rust"])]).is_err());
    let changes = |w: &World| -> Vec<String> {
        w.take().into_iter().filter(|l| l.starts_with("pacman -R ") || l.starts_with("pacman -S ")).collect()
    };
    let lines = changes(&w);
    assert_eq!(
        lines,
        [
            "pacman -R --noconfirm --assume-installed cargo --assume-installed rust=1.91 rust",
            "pacman -S --noconfirm --needed --overwrite /etc/* rustup",
            "pacman -S --noconfirm --needed --overwrite /etc/* rust"
        ]
    );

    // One that does not provide it replaces nothing, so what needs rust still counts.
    let w = World::on("arch", &[]);
    w.answer("pacman -Q ", 1, "");
    w.answer("pacman -Q rust", 0, "rust 1:1.91.0-1");
    w.answer("pacman -Sp", 0, "htop|3.5.3-1|\n");
    w.answer("pacman -Rp", 0, "rust|1:1.91.0-1|cargo\n");
    w.apply(Scope::System, &[distro_res("arch", &["htop", "!rust"])]).unwrap();
    assert_eq!(changes(&w), ["pacman -R --noconfirm rust", "pacman -S --noconfirm --needed --overwrite /etc/* htop"]);

    // CachyOS upgrades with the install, so the preview does too. The upgrade of a package that goes
    // supplies nothing.
    let w = World::on("cachyos", &[]);
    w.answer("pacman -Q jack2", 0, "jack2 1.9.21-1");
    w.answer("pacman -Sp -u -d --noconfirm --needed", 0, "jack2|1.9.22-2|jack\nbtop|1.4-1|\n");
    w.answer("pacman -Rp", 0, "jack2|1.9.21-1|jack\n");
    let mut journal = Journal::begin(&state_dir(&w.paths, Scope::System), 9).unwrap();
    let one = |n: &str| [n.to_string()];
    crate::pacman::replace(&w.cx(Scope::System), &mut journal, &[], &one("jack2"), &one("btop"), &Default::default())
        .unwrap();
    let ran = w.take();
    assert!(ran.contains(&"pacman -R --noconfirm jack2".to_string()), "{ran:?}");

    // With nothing to add, the removal keeps pacman's dependency check.
    let w = World::on("arch", &["rustup"]);
    w.apply(Scope::System, &[distro_res("arch", &["rustup"])]).unwrap();
    w.answer("pacman -Q rust", 0, "rust 1:1.91.0-1");
    w.answer("pacman -Q rustup", 0, "rustup 1.28.2-1");
    w.take();
    w.apply(Scope::System, &[distro_res("arch", &["rustup", "!rust"])]).unwrap();
    assert!(w.take().contains(&"pacman -R --noconfirm rust".to_string()));

    // A name answered by the package that provides it is not installed.
    let w = World::on("arch", &["tuned-ppd"]);
    w.apply(Scope::System, &[distro_res("arch", &["tuned-ppd"])]).unwrap();
    w.answer("pacman -Q power-profiles-daemon", 0, "tuned-ppd 2.29.0-1");
    w.take();
    w.apply(Scope::System, &[distro_res("arch", &["tuned-ppd", "!power-profiles-daemon"])]).unwrap();
    assert!(!w.take().iter().any(|l| l.starts_with("pacman -R")));
    // The batched query prints tuned-ppd for both names.
    w.answer("pacman -Q power-profiles-daemon tuned-ppd", 1, "tuned-ppd 2.29.0-1\ntuned-ppd 2.29.0-1\n");
    assert!(
        w.plan(Scope::System, &[distro_res("arch", &["tuned-ppd", "!power-profiles-daemon"])])
            .unwrap()
            .changes
            .is_empty()
    );
}

fn cachyos_res(packages: &[&str], march: Option<&str>) -> Desired {
    let mut d = distro_res("cachyos", packages);
    let Resource::Distro(distro) = &mut d.resource else { unreachable!() };
    distro.march = march.map(String::from);
    d
}

/// A CachyOS host with the mirrorlists its repos include.
fn cachyos() -> World {
    let w = World::on("cachyos", &[]);
    for list in ["mirrorlist", "cachyos-mirrorlist", "cachyos-v3-mirrorlist"] {
        let path = w.paths.root.join("etc/pacman.d").join(list);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "Server = https://mirror/$repo\n").unwrap();
    }
    w
}

#[test]
fn cachyos_owns_pacman_conf_and_the_key_and_refreshes_before_it_installs() {
    let w = cachyos();
    w.answer("gpg --homedir", 2, "");
    let want = [cachyos_res(&["linux-cachyos-eac"], Some("v3"))];
    w.apply(Scope::System, &want).unwrap();
    let conf = fs::read_to_string(w.paths.root.join("etc/pacman.conf")).unwrap();
    assert_eq!(conf, fspec_core::cachyos::pacman_conf(Some("v3")));
    let at = conf.find("[cachyos-v3]").unwrap();
    assert!(at < conf.find("[cachyos]").unwrap() && conf.find("[cachyos]").unwrap() < conf.find("[core]").unwrap());
    assert!(conf.contains("Architecture = auto\n") && conf.contains("[multilib]\n"));
    let lines: Vec<String> = w.take().into_iter().filter(|l| l.starts_with("pacman")).collect();
    assert_eq!(
        lines[..3],
        [
            "pacman-key --recv-keys F3B607488DB35A47 --keyserver hkps://keyserver.ubuntu.com",
            "pacman-key --lsign-key F3B607488DB35A47",
            "pacman -Syu --noconfirm --needed --overwrite /etc/* linux-cachyos-eac cachyos-keyring cachyos-mirrorlist cachyos-v3-mirrorlist",
        ]
    );
    w.forget_answers();
    assert!(w.plan(Scope::System, &want).unwrap().changes.is_empty());

    // A pkg() installs with the same refresh.
    w.apply(Scope::System, &[want[0].clone(), FAMS[1].pkg("htop", &[])]).unwrap();
    assert!(w.take().contains(&"pacman -Syu --noconfirm --needed --overwrite /etc/* htop".to_string()));

    // An edited pacman.conf is drift, and the apply puts it back and moves the system onto it.
    fs::write(w.paths.root.join("etc/pacman.conf"), "[core]\n").unwrap();
    let plan = w.plan(Scope::System, &want).unwrap();
    assert!(plan.to_string().contains("/etc/pacman.conf is not this fspec's"), "{plan}");
    w.apply(Scope::System, &want).unwrap();
    let lines = w.take();
    assert!(lines.contains(&"pacman -Syu --noconfirm --needed --overwrite /etc/*".to_string()), "{lines:#?}");
    assert_eq!(fs::read_to_string(w.paths.root.join("etc/pacman.conf")).unwrap(), conf);
}

#[test]
fn cachyos_refuses_a_pacman_conf_whose_mirrorlist_is_missing() {
    let w = cachyos();
    let err = w.apply(Scope::System, &[cachyos_res(&[], Some("v4"))]).unwrap_err();
    assert!(format!("{err:#}").contains("`pacman -S cachyos-v4-mirrorlist` installs it"), "{err:#}");
    assert!(!w.paths.root.join("etc/pacman.conf").exists());
}

#[test]
fn cachyos_kernel_args_rewrite_the_entries_of_a_root_switch_installed() {
    let w = cachyos();
    let cmdline = w.paths.root.join("etc/kernel/cmdline");
    fs::create_dir_all(cmdline.parent().unwrap()).unwrap();
    fs::write(&cmdline, "root=UUID=u rootflags=subvol=@cachyos rw\n").unwrap();
    let eac = ["lockdown=integrity", "module.sig_enforce=1"];
    let want = [with_args(cachyos_res(&[], Some("v3")), &eac)];
    let err = w.apply(Scope::System, &want).unwrap_err();
    assert!(format!("{err:#}").contains("fspec switch --beside"), "{err:#}");

    switched(&w, fspec_switch::TUMBLEWEED_ESP_SYNC);
    w.take();
    w.apply(Scope::System, &want).unwrap();
    assert_eq!(
        fs::read_to_string(&cmdline).unwrap(),
        "root=UUID=u rootflags=subvol=@cachyos rw lockdown=integrity module.sig_enforce=1\n"
    );
    let initrds = fs::read_to_string(w.paths.root.join("etc/fspec/initrd-sync.sh")).unwrap();
    assert_eq!(initrds, fspec_switch::CACHYOS_INITRD_SYNC);
    assert!(w.take().contains(&"systemctl start fspec-esp-sync.service".to_string()));
    assert!(w.plan(Scope::System, &want).unwrap().changes.is_empty());

    let err = World::on("arch", &[]).apply(Scope::System, &[with_args(distro_res("arch", &[]), &eac)]).unwrap_err();
    assert!(format!("{err:#}").contains("kernel_args are for tumbleweed() and cachyos()"), "{err:#}");
}

#[test]
fn a_zypper_install_whose_scriptlet_failed_counts_and_reinstalls_that_package() {
    let w = tumbleweed();
    disable_rolling(&w);
    let warning = "warning: %post(op-2.41.1-1.x86_64) scriptlet failed, exit status 127\n";
    w.answer("zypper --non-interactive --no-refresh install --auto-agree-with-licenses htop op", 107, warning);
    w.apply(Scope::System, &[distro_res(TW, &["htop", "op"])]).unwrap();
    let lines = w.take();
    assert!(
        lines.contains(
            &"zypper --non-interactive --no-refresh install --force --auto-agree-with-licenses op-2.41.1-1.x86_64"
                .into()
        ),
        "{lines:#?}"
    );
    assert!(!lines.iter().any(|l| l.contains("remove")), "{lines:#?}");
}

#[test]
fn a_scriptlet_retry_keeps_the_packages_repo_and_reports_a_second_failure() {
    let w = tumbleweed();
    disable_rolling(&w);
    fs::write(
        w.paths.root.join("etc/zypp/repos.d/1password.repo"),
        format!("[1password]\nenabled=1\nbaseurl={REPO_URL}\n"),
    )
    .unwrap();
    let warning = "warning: %post(op-2.41.1-1.x86_64) scriptlet failed, exit status 127\n";
    w.answer(
        "zypper --non-interactive --no-refresh install --auto-agree-with-licenses --oldpackage --from 1password 1password-cli",
        107,
        warning,
    );
    w.answer(
        "zypper --non-interactive --no-refresh install --force --auto-agree-with-licenses --from 1password op-2.41.1-1.x86_64",
        107,
        warning,
    );
    let err = w.apply(Scope::System, &[from_1password("1password-cli")]).unwrap_err();
    assert!(format!("{err:#}").contains("scriptlet"), "{err:#}");
    assert!(!w.state(Scope::System).entries.contains_key(&from_1password("1password-cli").resource.key()));
}

/// A root `fspec switch --beside` installed, with `script` as its ESP sync.
fn switched(w: &World, script: &str) {
    for (path, text) in [
        ("etc/systemd/system/fspec-esp-sync.service", ""),
        ("etc/systemd/system/fspec-esp-sync.path", fspec_switch::TUMBLEWEED_ESP_SYNC_PATH),
        ("etc/fspec/esp-sync.sh", script),
    ] {
        let path = w.paths.root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
    }
}

#[test]
fn apply_brings_an_older_esp_sync_script_up_to_this_fspec() {
    let w = tumbleweed();
    let want = [distro_res(TW, &[])];
    w.apply(Scope::System, &want).unwrap();
    switched(&w, "#!/bin/sh\n# an older fspec's\n");
    disable_rolling(&w);
    let plan = w.plan(Scope::System, &want).unwrap();
    assert!(plan.to_string().contains("/etc/fspec/esp-sync.sh is not this fspec's"), "{plan}");

    w.take();
    w.apply(Scope::System, &want).unwrap();
    let script = fs::read_to_string(w.paths.root.join("etc/fspec/esp-sync.sh")).unwrap();
    assert_eq!(script, fspec_switch::TUMBLEWEED_ESP_SYNC);
    assert!(w.take().contains(&"systemctl start fspec-esp-sync.service".to_string()));
    disable_rolling(&w);
    assert!(w.plan(Scope::System, &want).unwrap().changes.is_empty());
}

#[test]
fn limine_conf_on_the_esp_is_handed_to_the_esp_sync() {
    let w = tumbleweed();
    switched(&w, fspec_switch::TUMBLEWEED_ESP_SYNC);
    let file = |path: &str, text: &str| Desired {
        resource: serde_json::from_value(json!({"kind": "file", "path": path, "content": text})).unwrap(),
        owner: None,
    };
    let backends: Vec<&dyn Backend> = ALL.iter().copied().chain([&fspec_files::FileBackend as &dyn Backend]).collect();
    let esp = "/boot/efi/EFI/limine/limine.conf";
    apply_scope(&w.cx(Scope::System), &backends, &[distro_res(TW, &[]), file(esp, "timeout: 3\n")]).unwrap();
    disable_rolling(&w);

    let want = [distro_res(TW, &[]), file("/etc/fspec/limine.conf", "timeout: 3\n")];
    let plan = fspec_core::apply::plan_scope(&w.cx(Scope::System), &backends, &want, &w.state(Scope::System)).unwrap();
    assert!(plan.to_string().contains(&format!("> file:{esp}  managed handed over")), "{plan}");
    apply_scope(&w.cx(Scope::System), &backends, &want).unwrap();
    assert_eq!(fs::read_to_string(w.paths.root.join(&esp[1..])).unwrap(), "timeout: 3\n");
    let state = w.state(Scope::System);
    assert!(!state.entries.keys().any(|k| k.kind == "file" && k.id == esp), "{:?}", state.entries.keys());
}

fn with_args(mut d: Desired, args: &[&str]) -> Desired {
    let Resource::Distro(distro) = &mut d.resource else { unreachable!() };
    distro.kernel_args = args.iter().map(ToString::to_string).collect();
    d
}

#[test]
fn kernel_args_replace_their_own_and_rewrite_the_boot_entries() {
    let w = tumbleweed();
    let base = "root=UUID=u rootflags=subvol=@tumbleweed rw mitigations=auto";
    let cmdline = w.paths.root.join("etc/kernel/cmdline");
    fs::create_dir_all(cmdline.parent().unwrap()).unwrap();
    fs::write(&cmdline, format!("{base}\n")).unwrap();
    let want = [with_args(distro_res(TW, &[]), &["nvidia-drm.modeset=1", "mitigations=off"])];
    let err = w.apply(Scope::System, &want).unwrap_err();
    assert!(format!("{err:#}").contains("fspec switch --beside"), "{err:#}");

    switched(&w, fspec_switch::TUMBLEWEED_ESP_SYNC);
    disable_rolling(&w);
    w.take();
    w.apply(Scope::System, &want).unwrap();
    assert_eq!(
        fs::read_to_string(&cmdline).unwrap(),
        "root=UUID=u rootflags=subvol=@tumbleweed rw nvidia-drm.modeset=1 mitigations=off\n"
    );
    assert_eq!(w.take().iter().filter(|l| l.contains("fspec-esp-sync")).count(), 1);
    disable_rolling(&w);
    assert!(w.plan(Scope::System, &want).unwrap().changes.is_empty());

    let want = [with_args(distro_res(TW, &[]), &["acpi_backlight=native"])];
    w.apply(Scope::System, &want).unwrap();
    assert_eq!(
        fs::read_to_string(&cmdline).unwrap(),
        "root=UUID=u rootflags=subvol=@tumbleweed rw acpi_backlight=native\n"
    );

    fs::write(&cmdline, "root=UUID=u rw\n").unwrap();
    disable_rolling(&w);
    let plan = w.plan(Scope::System, &want).unwrap();
    assert!(plan.to_string().contains("not in /etc/kernel/cmdline: acpi_backlight=native"), "{plan}");
}

#[test]
fn a_cmdline_file_handed_to_kernel_args_stays_on_disk() {
    let w = tumbleweed();
    switched(&w, fspec_switch::TUMBLEWEED_ESP_SYNC);
    let base = "root=UUID=u rootflags=subvol=@tumbleweed rw quiet";
    let file = Desired {
        resource: serde_json::from_value(
            json!({"kind": "file", "path": "/etc/kernel/cmdline", "content": format!("{base}\n")}),
        )
        .unwrap(),
        owner: None,
    };
    let backends: Vec<&dyn Backend> = ALL.iter().copied().chain([&fspec_files::FileBackend as &dyn Backend]).collect();
    apply_scope(&w.cx(Scope::System), &backends, &[distro_res(TW, &[]), file]).unwrap();
    disable_rolling(&w);

    let want = [with_args(distro_res(TW, &[]), &["quiet", "mitigations=off"])];
    apply_scope(&w.cx(Scope::System), &backends, &want).unwrap();
    let cmdline = w.paths.root.join("etc/kernel/cmdline");
    assert_eq!(
        fs::read_to_string(&cmdline).unwrap(),
        "root=UUID=u rootflags=subvol=@tumbleweed rw quiet mitigations=off\n"
    );
    assert!(!w.state(Scope::System).entries.keys().any(|k| k.kind == "file"));
}

/// A first Tumbleweed apply of a desktop-sized spec, and the plan after it, in spawned commands.
#[test]
fn a_large_spec_queries_versions_in_batches() {
    let base: Vec<String> = (0..2900).map(|i| format!("p{i}")).collect();
    let extra: Vec<String> = (0..30).map(|i| format!("z{i}")).collect();
    let base_refs: Vec<&str> = base.iter().map(String::as_str).collect();
    let w = World::on(TW, &base_refs);
    let f = &FAMS[4];
    let mut want = vec![distro_res(TW, &base_refs)];
    want.extend(extra.iter().map(|n| f.pkg(n, &[])));
    let installed: Vec<&str> = base.iter().chain(&extra).map(String::as_str).collect();
    f.answer_installed(&w, &installed);

    w.apply(Scope::System, &want).unwrap();
    let applied = w.take();
    // Three queries for the base, one for the packages, and the 30 packages in one transaction.
    assert_eq!(applied.iter().filter(|l| f.is_query(l)).count(), 4, "{applied:#?}");
    assert_eq!(applied.iter().filter(|l| l.starts_with(f.install)).count(), 2, "{applied:#?}");

    assert!(w.plan(Scope::System, &want).unwrap().changes.is_empty());
    // Three queries for the base and one for every package together.
    let planned = w.take();
    assert_eq!(planned.len(), 4, "{planned:#?}");
}

const DRY_RUN: &str = "zypper --non-interactive --no-refresh install --dry-run --auto-agree-with-licenses";

#[test]
fn a_zypper_conflict_fails_in_prepare_before_the_snapshot_moves() {
    let w = tumbleweed();
    let problem = "Resolving package dependencies...\nProblem: 1: the to be installed rustup-1.28 conflicts with \
                   'rust-src' provided by the to be installed rust-src-1.90\n Solution 1: do not install rustup\n";
    w.answer(DRY_RUN, 4, problem);
    let want = [distro_res(TW, &["rust-src"]), FAMS[4].pkg("rustup", &[])];
    let err = format!("{:#}", w.apply(Scope::System, &want).unwrap_err());
    assert!(err.contains("rustup-1.28 conflicts with 'rust-src'"), "{err}");
    let lines = w.take();
    assert_eq!(lines.iter().filter(|l| l.starts_with(DRY_RUN)).count(), 1, "{lines:#?}");
    assert!(lines.iter().all(|l| !is_snapshot_move(l) && !l.starts_with(FAMS[4].install)), "{lines:#?}");
    assert_eq!(w.state(Scope::System).generation, 0);
}

#[test]
fn the_pkg_dry_run_takes_the_distro_adds_and_ignores_what_it_cannot_find() {
    let w = tumbleweed();
    // 104: a name no repo has yet, which is the install's to report, not the dry run's.
    w.answer(DRY_RUN, 104, "Package 'vendor-tool' not found.\n");
    let want = [distro_res(TW, &["htop"]), FAMS[4].pkg("rustup", &[])];
    w.apply(Scope::System, &want).unwrap();
    let runs: Vec<String> = w.take().into_iter().filter(|l| l.starts_with(DRY_RUN)).collect();
    assert_eq!(runs, [format!("{DRY_RUN} htop"), format!("{DRY_RUN} htop rustup")]);

    // Without a distro change, a new package goes straight to its install.
    disable_rolling(&w);
    let want = [distro_res(TW, &["htop"]), FAMS[4].pkg("rustup", &[]), FAMS[4].pkg("jq", &[])];
    w.apply(Scope::System, &want).unwrap();
    assert!(!w.take().iter().any(|l| l.starts_with(DRY_RUN)));
}

#[test]
fn brew_drift_lists_every_formula_and_cask_once() {
    let w = World::darwin();
    let want = [brew("fd", false, "pinned"), brew("jq", false, "pinned"), brew("ghostty", true, "pinned")];
    w.apply(Scope::User, &want).unwrap();
    w.take();
    w.answer("brew list --versions", 0, "fd 10.2.0\njq 1.7.1 1.8.0\n");
    w.answer("brew list --cask --versions", 0, "ghostty 1.2.0\n");
    assert!(w.plan(Scope::User, &want).unwrap().changes.is_empty());
    assert_eq!(w.take(), ["brew list --versions", "brew list --cask --versions"]);
}

#[test]
fn a_capability_two_rpms_provide_reads_the_first() {
    assert_eq!(crate::family::Family::Zypper.parse_version("pkgconfig(pam)", "1.7.1-1.1\n1.6.0-2.1\n"), "1.7.1-1.1");
}

#[test]
fn a_dropped_name_skips_the_dry_run_and_takes_its_deps_before_the_adds() {
    let w = tumbleweed();
    w.apply(Scope::System, &[distro_res(TW, &["rust-src"])]).unwrap();
    w.take();
    // The installed toolchain conflicts with rustup until rust-src goes, so a dry run would fail.
    w.answer(DRY_RUN, 4, "Problem: 1: rustup conflicts with 'rust+rustc'\n");
    w.apply(Scope::System, &[distro_res(TW, &["rustup"])]).unwrap();
    let lines = w.take();
    assert!(!lines.iter().any(|l| l.starts_with(DRY_RUN)), "{lines:#?}");
    let rm = lines.iter().position(|l| l == "zypper --non-interactive --no-refresh remove --clean-deps rust-src");
    let add = lines.iter().position(|l| l.starts_with(FAMS[4].install) && l.ends_with(" rustup"));
    assert!(rm.is_some() && rm < add, "{lines:#?}");
}

#[test]
fn a_dropped_name_a_declared_package_needs_stays_installed() {
    let w = tumbleweed();
    w.apply(Scope::System, &[distro_res(TW, &["gcc", "binutils", "go", "pkgconfig(x)", "liby", "libx-devel"])])
        .unwrap();
    w.take();
    let dry = "zypper --non-interactive --no-refresh remove --dry-run --clean-deps";
    w.answer("rpm -q --whatprovides --qf %{NAME}\\n pkgconfig(x)", 0, "libx-devel\n");
    w.answer(
        &format!("{dry} liby"),
        0,
        "The following 2 packages are going to be REMOVED:\n  liby libx-devel\n\n2 packages to remove.\n",
    );
    w.answer(
        &format!("{dry} libx-devel"),
        0,
        "The following package is going to be REMOVED:\n  libx-devel\n\n1 package to remove.\n",
    );
    w.answer(
        &format!("{dry} binutils"),
        0,
        "The following 3 packages are going to be REMOVED:\n  binutils gcc gcc15\n\n3 packages to remove.\n",
    );
    w.answer(
        &format!("{dry} go"),
        0,
        "The following 2 packages are going to be REMOVED:\n  go go1.25\n\n2 packages to remove.\n",
    );
    w.apply(Scope::System, &[distro_res(TW, &["gcc", "pkgconfig(x)"])]).unwrap();
    let lines = w.take();
    assert!(lines.contains(&format!("{} go", FAMS[4].remove)), "{lines:#?}");
    for kept in ["binutils", "liby", "libx-devel"] {
        assert!(!lines.iter().any(|l| l.starts_with(FAMS[4].remove) && l.contains(kept)), "{lines:#?}");
    }
    let rec = &w.state(Scope::System).entries[&distro_res(TW, &[]).resource.key()].record;
    assert_eq!(rec["names"], json!(["gcc", "pkgconfig(x)"]));
}

#[test]
fn drift_on_a_declared_distro_package_is_reinstalled() {
    let f = &FAMS[4];
    let w = tumbleweed();
    let want = [distro_res(TW, &["gcc", "rustup", "!rust-src"])];
    let gone = format!("{} rust-src", f.version);
    w.answer(&gone, 1, "");
    w.apply(Scope::System, &want).unwrap();
    disable_rolling(&w);
    w.take();
    w.answer(&format!("{} rustup", f.version), 1, "");
    assert!(is_drift(&w.plan(Scope::System, &want).unwrap()));
    w.apply(Scope::System, &want).unwrap();
    let installs: Vec<String> = w.take().into_iter().filter(|l| l.starts_with(f.install)).collect();
    // The `!name` rides along, so a conflicting rust-src goes in the same transaction.
    assert_eq!(installs, [format!("{} rustup !rust-src", f.install)]);

    w.forget_answers();
    w.answer(&gone, 1, "");
    let plan = w.plan(Scope::System, &want).unwrap();
    assert!(plan.changes.is_empty(), "{plan}");
}

#[test]
fn flatpak_installs_the_gl_extensions_for_the_loaded_nvidia_driver() {
    let mut w = World::linux();
    w.lock.upsert(locked("sober", "flatpak:org.vinegarhq.Sober", None, &[("any", commit("aaa"))]));
    let want = [flatpak("sober", "org.vinegarhq.Sober")];
    w.apply(Scope::System, &want).unwrap();
    w.take();

    let module = w.paths.system("/sys/module/nvidia");
    fs::create_dir_all(&module).unwrap();
    fs::write(module.join("version"), "595.112.07\n").unwrap();
    w.answer(INFO, 0, "aaa\n");
    w.answer("flatpak info --system org.freedesktop.Platform.GL", 1, "");
    let plan = w.plan(Scope::System, &want).unwrap();
    assert!(is_drift(&plan), "{plan}");
    w.take();
    w.apply(Scope::System, &want).unwrap();
    let lines = w.take();
    for arch in ["GL", "GL32"] {
        let install = format!("{INSTALL} org.freedesktop.Platform.{arch}.nvidia-595-112-07");
        assert!(lines.contains(&install), "{lines:?}");
    }

    w.forget_answers();
    w.answer(INFO, 0, "aaa\n");
    assert!(w.plan(Scope::System, &want).unwrap().changes.is_empty());
}

const AURORA_CONF: &str = "[options]\nSigLevel = Required DatabaseOptional\n[aurora]\nSigLevel = Required DatabaseRequired\n\
                           Server = https://github.com/aurora-silicon/alarm-aurora/releases/download/testing-20261221.8\n[asahi-alarm]\nServer = https://b/\n[core]\n[extra]\n";

fn aurora_res(packages: &[&str]) -> Desired {
    let mut d = distro_res("arch", packages);
    let Resource::Distro(distro) = &mut d.resource else { unreachable!() };
    distro.hardware = Some(fspec_core::aurora::HARDWARE.into());
    d
}

/// The pacman database of `packages` (`linux-aurora-7.3-86`), each with its `desc`.
fn aurora_db_with(packages: &[(&str, &str)]) -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(gz);
    for (dir, desc) in packages {
        let mut h = tar::Header::new_gnu();
        h.set_size(desc.len() as u64);
        tar.append_data(&mut h, format!("{dir}/desc"), desc.as_bytes()).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

fn aurora_db(packages: &[&str]) -> Vec<u8> {
    aurora_db_with(&packages.iter().map(|p| (*p, "")).collect::<Vec<_>>())
}

/// A Mac on Aurora Silicon that GRUB starts, with Aurora's Mesa, on the `pacman.conf` Aurora ships.
fn aurora() -> World {
    let Resource::Distro(d) = aurora_res(&[]).resource else { unreachable!() };
    let mut w = World::new("aarch64-linux", Some(System::Distro(d)));
    let files = [
        ("/etc/pacman.conf", AURORA_CONF),
        ("/etc/fstab", ""),
        ("/boot/grub/grub.cfg", ""),
        ("/boot/efi/EFI/BOOT/BOOTAA64.EFI", ""),
    ];
    for (path, body) in files {
        let path = w.paths.system(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }
    let url = format!("{}/aurora.db", fspec_core::aurora::snapshot_url("testing-20261221.8"));
    let packages = ["aura-1-1", "firefox-1-1", "linux-aurora-7.3-85", "mesa-aurora-1:27.0-1", "upower-aurora-1.91-8"];
    let db = aurora_db(&packages);
    let sha256 = fspec_store::aurora::digest(&db);
    w.fetch = std::mem::take(&mut w.fetch).with(&url, db).with(&format!("{url}.sig"), "");
    w.lock.aurora.insert("h".into(), LockedAurora { snapshot: "testing-20261221.8".into(), sha256 });
    w.answer("pacman -Q", 1, "");
    w.answer("pacman -Q mesa", 0, "mesa-aurora 1:27.0-1\n");
    w.answer("pacman -Q --color never", 0, "");
    w.answer("findmnt -no FSTYPE --mountpoint", 0, "vfat\n");
    w
}

fn pacman_changes(w: &World) -> Vec<String> {
    let changes = ["pacman -S --", "pacman -Syu", "pacman -Su ", "pacman -R ", "pacman -U "];
    w.take().into_iter().filter(|l| changes.iter().any(|c| l.starts_with(c))).collect()
}

#[test]
fn aurora_upgrades_with_every_install_and_keeps_its_builds_of_stock_packages() {
    let w = aurora();
    let want = [aurora_res(&["mesa", "upower", "htop"])];
    w.apply(Scope::System, &want).unwrap();
    // mesa-aurora already provides mesa, and upower exists as Aurora's build.
    assert_eq!(pacman_changes(&w), ["pacman -Syu --noconfirm --needed --overwrite /etc/* upower-aurora htop"]);

    w.answer("pacman -Q htop", 0, "htop 3.4.1-1\n");
    w.answer("pacman -Q upower", 0, "upower-aurora 1.91-8\n");
    w.answer("pacman -Q htop mesa upower", 0, "htop 3.4.1-1\nmesa-aurora 1:27.0-1\nupower-aurora 1.91-8\n");
    let plan = w.plan(Scope::System, &want).unwrap();
    assert!(plan.changes.is_empty(), "{plan}");

    // Dropping the stock name leaves Aurora's package, which was never installed for it.
    w.apply(Scope::System, &[aurora_res(&["htop"])]).unwrap();
    assert_eq!(pacman_changes(&w), Vec::<String>::new());
}

#[test]
fn aurora_never_installs_a_locked_file_beside_a_newer_system() {
    let mut w = aurora();
    let file =
        Artifact { url: Some("https://m/htop-1.pkg.tar.zst".into()), hash: Some(sri(b"x")), ..Default::default() };
    w.lock.upsert(locked("htop", "pacman:", Some("1"), &[("aarch64-linux", file)]));
    w.apply(Scope::System, &[aurora_res(&[]), pkg("htop", json!({"kind": "pacman"}), "pinned")]).unwrap();
    assert_eq!(pacman_changes(&w), ["pacman -Syu --noconfirm --needed --overwrite /etc/* htop"]);
}

/// Aurora with `desk` declared from its project's releases, every one under the same file name.
fn published() -> (World, [Desired; 2]) {
    let source = json!({"kind": "pacman", "file": {"kind": "github", "repo": "o/desk", "prerelease": true}});
    (aurora(), [aurora_res(&[]), pkg("desk", source, "pinned")])
}

/// Locks `body` as the newest release, and returns where it is cached.
fn publish(w: &mut World, body: &str) -> String {
    let url = format!("https://m/{body}/desk.pkg.tar.zst");
    let hash = sri(body.as_bytes());
    let id: String = hash["sha256-".len()..].chars().filter(char::is_ascii_alphanumeric).take(16).collect();
    let artifact = Artifact { url: Some(url.clone()), hash: Some(hash), ..Default::default() };
    w.lock.upsert(locked("desk", "pacman:github:o/desk:prerelease", Some(body), &[("aarch64-linux", artifact)]));
    w.fetch = std::mem::take(&mut w.fetch).with(&url, body.as_bytes());
    w.paths.system(format!("/var/cache/fspec/pkgs/{id}-desk.pkg.tar.zst")).display().to_string()
}

const SYNC: &str = "pacman -Syu --noconfirm --needed --overwrite /etc/*";

fn put(file: &str) -> String {
    format!("pacman -U --noconfirm --overwrite /etc/* {file}")
}

#[test]
fn a_published_pacman_file_is_installed_upgraded_and_removed() {
    let (mut w, want) = published();
    let first = publish(&mut w, "one");
    w.apply(Scope::System, &want).unwrap();
    assert_eq!(pacman_changes(&w), [SYNC.to_string(), put(&first)]);

    w.answer("pacman -Q desk", 0, "desk 1-1\n");
    let plan = w.plan(Scope::System, &want).unwrap();
    assert!(plan.changes.is_empty(), "{plan}");

    // The same version under the same name, built again. A later failure puts the first one back.
    let second = publish(&mut w, "two");
    let plan = w.plan(Scope::System, &want).unwrap();
    assert!(is_drift(&plan), "{plan}");
    w.answer(&put(&second), 1, "");
    assert!(w.apply(Scope::System, &want).is_err());
    assert_eq!(pacman_changes(&w), [SYNC.to_string(), put(&second), put(&first)]);
    w.answer(&put(&second), 0, "");
    w.apply(Scope::System, &want).unwrap();
    assert_eq!(pacman_changes(&w), [SYNC.to_string(), put(&second)]);

    w.apply(Scope::System, &want[..1]).unwrap();
    assert_eq!(pacman_changes(&w), ["pacman -R --noconfirm desk"]);
}

#[test]
fn a_published_package_that_left_the_cache_is_not_looked_for_in_a_repo() {
    let (mut w, want) = published();
    let file = publish(&mut w, "one");
    w.apply(Scope::System, &want).unwrap();
    w.answer("pacman -Q desk", 0, "desk 1-1\n");
    fs::remove_file(file).unwrap();
    w.take();
    w.answer("pacman -R --noconfirm desk", 1, "");
    assert!(w.apply(Scope::System, &want[..1]).is_err());
    assert_eq!(pacman_changes(&w), ["pacman -R --noconfirm desk"]);
}

#[test]
fn a_published_package_without_its_file_in_the_lock_fails_the_plan() {
    let (mut w, mut want) = published();
    let err = w.apply(Scope::System, &want).unwrap_err();
    assert!(format!("{err:#}").contains("run `fspec update`"), "{err:#}");
    publish(&mut w, "one");
    let Resource::Pkg(p) = &mut want[1].resource else { unreachable!() };
    p.mode = fspec_core::resource::PkgMode::SelfManaged;
    let err = w.apply(Scope::System, &want).unwrap_err();
    assert!(format!("{err:#}").contains("always pinned"), "{err:#}");
    assert!(pacman_changes(&w).is_empty());
}

#[test]
fn a_published_package_brings_no_foreign_kernel() {
    let (mut w, want) = published();
    let file = publish(&mut w, "one");
    w.answer(&format!("pacman -Up --print-format %n {file}"), 0, "linux-asahi\ndesk\n");
    let err = w.apply(Scope::System, &want).unwrap_err();
    assert!(format!("{err:#}").contains("would pull in linux-asahi"), "{err:#}");
    assert!(pacman_changes(&w).is_empty());
}

#[test]
fn aurora_keeps_its_boot_chain() {
    let w = aurora();
    let unsupported = |names: &[&str]| w.plan(Scope::System, &[aurora_res(names)]).unwrap().unsupported.join("\n");
    assert!(unsupported(&["!linux-aurora"]).contains("would remove part of what this Mac boots"));
    assert!(unsupported(&["linux-asahi"]).contains("another platform's kernel"));
    let plan = w.plan(Scope::System, &[pkg("k", json!({"kind": "pacman", "names": ["m1n1"]}), "pinned")]).unwrap();
    assert!(plan.unsupported[0].contains("another platform's kernel"), "{plan}");
    let plan = w.plan(Scope::System, &[with_args(aurora_res(&[]), &["quiet"])]).unwrap();
    assert!(plan.unsupported[0].contains("aurora-limine-update"), "{plan}");

    // Declared once and dropped: it stays installed.
    w.answer("pacman -Q linux-aurora", 0, "linux-aurora 7.3-1\n");
    w.apply(Scope::System, &[aurora_res(&["linux-aurora"])]).unwrap();
    w.take();
    w.apply(Scope::System, &[aurora_res(&[])]).unwrap();
    assert_eq!(pacman_changes(&w), Vec::<String>::new());
}

#[test]
fn aurora_refuses_a_kernel_pulled_in_as_a_dependency_before_it_changes_anything() {
    let w = aurora();
    w.answer("pacman -Sp", 0, "linux-asahi\nsome-module\n");
    let err = w.apply(Scope::System, &[aurora_res(&["some-module"])]).unwrap_err();
    assert!(format!("{err:#}").contains("would pull in linux-asahi"), "{err:#}");
    assert_eq!(pacman_changes(&w), Vec::<String>::new());
}

#[test]
fn aurora_installs_nothing_through_a_pacman_conf_that_ranks_or_trusts_its_repo_less() {
    let w = aurora();
    let conf = w.paths.root.join("etc/pacman.conf");
    fs::write(&conf, format!("[extra]\n{AURORA_CONF}")).unwrap();
    let plan = w.plan(Scope::System, &[aurora_res(&["htop"])]).unwrap();
    assert!(plan.unsupported[0].contains("lists [extra] before [aurora]"), "{plan}");
    fs::write(&conf, AURORA_CONF.replace("Required DatabaseRequired", "Optional")).unwrap();
    // A pkg() on its own checks too, before it installs.
    let err = w.apply(Scope::System, &[pkg("htop", json!({"kind": "pacman"}), "pinned")]).unwrap_err();
    assert!(format!("{err:#}").contains("needs `SigLevel"), "{err:#}");
    assert_eq!(pacman_changes(&w), Vec::<String>::new());
}

#[test]
fn aurora_installs_the_x86_64_ref_of_a_flatpak_under_fex_and_moves_to_the_arm_one() {
    let mut w = aurora();
    let want = [aurora_res(&[]), flatpak("spotify", "com.spotify.Client")];
    let lock = |key: &str, id: &str| locked("spotify", "flatpak:com.spotify.Client", None, &[(key, commit(id))]);
    // A PC's commit is no use here.
    w.lock.upsert(lock("any", "pc"));
    assert!(w.plan(Scope::System, &want).unwrap().unsupported[0].contains("run `fspec update`"));

    w.lock.upsert(lock(fspec_core::fex::KEY, "x86"));
    w.apply(Scope::System, &want).unwrap();
    let id = "com.spotify.Client/x86_64/stable";
    let flatpaks = |w: &World| {
        w.take().into_iter().filter(|l| l.starts_with("flatpak") && !l.starts_with(INFO)).collect::<Vec<_>>()
    };
    assert_eq!(flatpaks(&w), [format!("{INSTALL} {id}"), format!("{PIN} --commit=x86 {id}")]);

    w.lock.upsert(lock("aarch64-linux", "arm"));
    w.answer(INFO, 0, "x86\n");
    assert!(is_drift(&w.plan(Scope::System, &want).unwrap()));
    w.take();
    w.apply(Scope::System, &want).unwrap();
    assert_eq!(
        flatpaks(&w),
        [
            format!("{UNINSTALL} {id}"),
            format!("{INSTALL} com.spotify.Client"),
            format!("{PIN} --commit=arm com.spotify.Client")
        ]
    );
}

#[test]
fn aurora_never_removes_a_package_of_its_repo() {
    let w = aurora();
    w.apply(Scope::System, &[aurora_res(&["mesa-aurora", "upower-aurora", "htop"])]).unwrap();
    w.take();
    w.answer("pacman -Q", 0, "mesa-aurora 1:27.0-1\nupower-aurora 1.91-8\nhtop 3.4.1-1\n");
    w.answer("pacman -Q mesa-aurora", 0, "mesa-aurora 1:27.0-1\n");
    w.answer("pacman -Q upower-aurora", 0, "upower-aurora 1.91-8\n");
    w.answer("pacman -Q htop", 0, "htop 3.4.1-1\n");
    w.apply(Scope::System, &[aurora_res(&[])]).unwrap();
    assert_eq!(pacman_changes(&w), ["pacman -R --noconfirm htop"]);

    // Negated: refused by the plan, and kept by the removal ahead of a conflicting install.
    let plan = w.plan(Scope::System, &[aurora_res(&["!mesa-aurora", "mesa-git"])]).unwrap();
    assert!(plan.unsupported[0].contains("`!mesa-aurora` would remove a package of Aurora's repo"), "{plan}");
    w.take();
    let mut journal = Journal::begin(&state_dir(&w.paths, Scope::System), 9).unwrap();
    let names = |n: &[&str]| n.iter().map(ToString::to_string).collect::<Vec<_>>();
    for adds in [&["mesa-git"][..], &[]] {
        let gone = names(&["mesa-aurora", "htop"]);
        crate::pacman::replace(&w.cx(Scope::System), &mut journal, &[], &gone, &names(adds), &Default::default())
            .unwrap();
        let removed = pacman_changes(&w).remove(0);
        assert!(removed.starts_with("pacman -R") && removed.ends_with("--noconfirm htop"), "{removed}");
    }
}

#[test]
fn aurora_installs_no_stock_name_without_its_publication() {
    let mut w = aurora();
    w.fetch = MapFetch::default();
    let err = w.apply(Scope::System, &[aurora_res(&["mesa"])]).unwrap_err();
    assert!(format!("{err:#}").contains("testing-20261221.8/aurora.db"), "{err:#}");
    assert_eq!(pacman_changes(&w), Vec::<String>::new());
}

const NEXT: &str = "testing-20261221.10";

const UPGRADE: &str = "pacman -Syu --noconfirm --needed --overwrite /etc/*";

#[test]
fn an_aurora_host_without_a_pin_fails_the_plan() {
    let mut w = aurora();
    w.lock.aurora.clear();
    let plan = w.plan(Scope::System, &[aurora_res(&[])]).unwrap();
    assert!(plan.unsupported[0].contains("pins no Aurora publication for host h; run `fspec update`"), "{plan}");
}

#[test]
fn an_upgrade_takes_the_whole_distribution_along_before_any_name() {
    let upgrade = |w: &World, want: &[Desired]| {
        let plan = apply_scope(&Cx { upgrade: true, ..w.cx(Scope::System) }, &ALL, want).unwrap();
        assert!(plan.to_string().contains("its packages are upgraded"), "{plan}");
    };
    let syu = "pacman -Syu --noconfirm --needed --overwrite /etc/*";
    let su = "pacman -Su --noconfirm --needed --overwrite /etc/*";

    let w = World::on("arch", &[]);
    let want = [distro_res("arch", &["htop"])];
    w.apply(Scope::System, &want).unwrap();
    pacman_changes(&w);
    w.apply(Scope::System, &want).unwrap();
    assert_eq!(pacman_changes(&w), Vec::<String>::new(), "an apply alone upgrades nothing");
    upgrade(&w, &want);
    assert_eq!(pacman_changes(&w).first().map(String::as_str), Some(su));

    // On Aurora against the publication the lock pins, as every install is.
    let w = aurora();
    let want = [aurora_res(&["mesa"])];
    w.apply(Scope::System, &want).unwrap();
    pacman_changes(&w);
    w.answer("pacman -Q", 0, "mesa-aurora 1:27.0-1\n");
    upgrade(&w, &want);
    assert_eq!(pacman_changes(&w), [syu]);

    let w = tumbleweed();
    let want = [distro_res(TW, &["htop"])];
    w.apply(Scope::System, &want).unwrap();
    disable_rolling(&w);
    w.take();
    upgrade(&w, &want);
    let dups = w.take().into_iter().filter(|l| l.starts_with(DUP)).count();
    assert_eq!(dups, 1, "also where the pin did not move: `repo(...)`s have no pin");
}

/// pacman on a machine that last refreshed some time ago, with what its repos have now.
struct Behind {
    root: std::path::PathBuf,
    installed: std::sync::Mutex<std::collections::BTreeMap<String, String>>,
    repos: Vec<(&'static str, &'static str)>,
    /// Another pacman refreshes in between, and this is what the upgrade then finds.
    races: Vec<(&'static str, &'static str)>,
    ran: std::sync::Mutex<Vec<String>>,
}

impl fspec_core::runner::Runner for Behind {
    fn run(&self, cmd: &fspec_core::runner::Cmd) -> anyhow::Result<Output> {
        let args: Vec<&str> = cmd.args.iter().map(String::as_str).collect();
        let mut have = self.installed.lock().unwrap();
        let mut out = Output::default();
        let staged = self.root.join("var/cache/fspec/pacman");
        match (cmd.program.as_str(), args.as_slice()) {
            ("pacman", ["--dbpath", dir, "-Sy", ..]) => {
                fs::create_dir_all(std::path::Path::new(dir).join("sync")).unwrap();
                fs::write(staged.join("sync/extra.db"), "new").unwrap();
            }
            ("pacman", ["--dbpath", _, "-Sddp", _, "%n %v", names @ ..]) => {
                // `x-next` provides `x`.
                let answers = |r: &str, n: &str| r == n || r.strip_suffix("-next") == Some(n);
                let found = |n: &&str| self.repos.iter().find(|(r, _)| answers(r, n));
                match names.iter().find(|n| found(n).is_none()) {
                    Some(n) => (out.status, out.stderr) = (1, format!("error: target not found: {n}\n")),
                    None => out.stdout = names.iter().filter_map(found).map(|(n, v)| format!("{n} {v}\n")).collect(),
                }
            }
            ("pacman", ["-Sup", "--noconfirm", "--print-format", "%n %v"]) => {
                let new = self.repos.iter().filter(|(n, v)| have.get(*n).is_none_or(|had| had != v));
                out.stdout = new.map(|(n, v)| format!("{n} {v}\n")).collect();
            }
            ("pacman", ["-Su", ..]) => {
                let list = fs::read_to_string(self.root.join("var/lib/pacman/sync/extra.db")).unwrap();
                assert_eq!(list, "new", "the upgrade is made from the lists that were checked");
                have.extend(self.repos.iter().chain(&self.races).map(|(n, v)| (n.to_string(), v.to_string())));
                self.ran.lock().unwrap().push("-Su".into());
            }
            ("pacman", ["-U", .., file]) => {
                let file = file.rsplit('/').next().unwrap();
                let (name, version) = file.trim_end_matches("-any.pkg.tar.zst").split_once('-').unwrap();
                have.insert(name.into(), version.into());
                self.ran.lock().unwrap().push(format!("-U {file}"));
            }
            ("pacman", ["-Q"]) => out.stdout = have.iter().map(|(n, v)| format!("{n} {v}\n")).collect(),
            ("pacman", ["-Q", names @ ..]) => {
                let line = |n: &&str| have.get(*n).map(|v| format!("{n} {v}\n"));
                out.stdout = names.iter().filter_map(line).collect();
                out.status = i32::from(out.stdout.is_empty());
                let missing = names.iter().filter(|n| !have.contains_key(**n));
                out.stderr = missing.map(|n| format!("error: package '{n}' was not found\n")).collect();
            }
            ("pacman", ["-S" | "-D", ..]) => {}
            ("pacman", other) => panic!("pacman {other:?}"),
            _ => {}
        }
        Ok(out)
    }
}

#[test]
fn an_upgrade_leaves_every_locked_file_at_the_version_the_lock_has() {
    let mut w = World::on("arch", &["linux"]);
    let btop = |version: &str| {
        let url = format!("https://m/btop-{version}-any.pkg.tar.zst");
        let artifact = Artifact { url: Some(url), hash: Some(sri(version.as_bytes())), ..Default::default() };
        locked("btop", "pacman:", Some(version), &[("x86_64-linux", artifact)])
    };
    for version in ["1-1", "2-1"] {
        w.fetch.bodies.insert(format!("https://m/btop-{version}-any.pkg.tar.zst"), version.into());
    }
    let want = [
        distro_res("arch", &["linux"]),
        pkg("btop", json!({"kind": "pacman"}), "pinned"),
        pkg("tools", json!({"kind": "pacman", "names": ["jq", "fd"]}), "pinned"),
    ];
    let versions = |v: &str| ["linux", "btop", "jq", "fd"].map(|n| (n.to_string(), v.to_string())).into();
    let mut machine = Behind {
        root: w.paths.root.clone(),
        installed: std::sync::Mutex::new(versions("1-1")),
        repos: vec![("linux", "2-1"), ("btop", "2-1"), ("jq", "2-1"), ("fd", "2-1")],
        races: vec![],
        ran: Default::default(),
    };
    let apply = |w: &World, machine: &Behind, upgrade: bool| {
        apply_scope(&Cx { upgrade, runner: machine, ..w.cx(Scope::System) }, &ALL, &want)
    };
    let ran = |machine: &Behind| std::mem::take(&mut *machine.ran.lock().unwrap());
    w.lock.upsert(btop("1-1"));
    apply(&w, &machine, false).unwrap();
    ran(&machine);

    // The lock was resolved before the repos moved on, and btop is one that no change is about.
    let err = format!("{:#}", apply(&w, &machine, true).unwrap_err());
    assert!(err.contains("btop is at 2-1 in the repos, fspec.lock pins 1-1"), "{err}");
    assert_eq!(ran(&machine), Vec::<String>::new(), "nothing changed yet");

    w.lock.upsert(btop("2-1"));
    apply(&w, &machine, true).unwrap();
    assert_eq!(ran(&machine), ["-Su", "-U btop-2-1-any.pkg.tar.zst"]);
    let plan = plan_scope(&Cx { runner: &machine, ..w.cx(Scope::System) }, &ALL, &want, &w.state(Scope::System));
    let plan = plan.unwrap();
    assert!(plan.changes.is_empty(), "the next apply finds what the upgrade left, jq and fd too: {plan}");

    machine.races = vec![("btop", "3-1")];
    let err = format!("{:#}", apply(&w, &machine, true).unwrap_err());
    assert!(err.contains("the upgrade left btop at 3-1, and fspec.lock pins 2-1"), "{err}");

    // A package that is pinned and that the repos dropped, also when the upgrade itself takes it out.
    machine.races = vec![];
    machine.repos.retain(|(n, _)| *n != "btop");
    ran(&machine);
    let err = format!("{:#}", apply(&w, &machine, true).unwrap_err());
    assert!(err.contains("target not found: btop") && err.contains("nothing was upgraded"), "{err}");
    machine.repos.push(("btop-next", "3-1"));
    let err = format!("{:#}", apply(&w, &machine, true).unwrap_err());
    assert!(err.contains("btop is not in the repos any more, fspec.lock pins 2-1"), "{err}");
    assert_eq!(ran(&machine), Vec::<String>::new());
}

#[test]
fn an_upgrade_that_takes_a_pinned_package_out_fails() {
    let (w, machine) = cut::arch();
    let err = format!("{:#}", cut::upgrade(&w, &Replaces(&machine), &cut::upgraded()).unwrap_err());
    assert!(err.contains("btop"), "{err}");

    /// The upgrade puts another package in btop's place.
    struct Replaces<'a>(&'a Behind);
    impl fspec_core::runner::Runner for Replaces<'_> {
        fn run(&self, cmd: &fspec_core::runner::Cmd) -> anyhow::Result<Output> {
            let out = self.0.run(cmd)?;
            if cmd.args.first().is_some_and(|a| a == "-Su" || a == "-U") {
                self.0.installed.lock().unwrap().remove("btop");
            }
            Ok(out)
        }
    }
}

#[derive(Default)]
struct Flatpaks {
    downloads: std::sync::Mutex<Vec<String>>,
    refs: std::sync::Mutex<Vec<String>>,
    pin: std::sync::Mutex<String>,
    cancel_before_app: bool,
    authenticator: bool,
    remotes: std::sync::Mutex<Vec<String>>,
}

impl Flatpaks {
    fn plan(&self, cmd: &fspec_core::runner::Cmd) -> Vec<String> {
        let id = cmd.args.last().unwrap();
        let runtime = if cmd.args.iter().any(|a| a == "--commit=aaa") { "Pinned" } else { "Runtime" };
        let refs = self.refs.lock().unwrap();
        let mut plan = vec![format!("{id}.{runtime}.Locale"), format!("{id}.{runtime}")];
        plan.retain(|name| !refs.contains(name));
        plan.push(id.clone());
        plan
    }
}

impl fspec_core::runner::Runner for Flatpaks {
    fn check_confirmed(
        &self,
        cmd: &fspec_core::runner::Cmd,
        watch: &mut dyn FnMut(Option<&str>),
        confirm: &mut fspec_core::runner::Confirm<'_>,
    ) -> anyhow::Result<()> {
        assert!(!cmd.args.iter().any(|a| a == "-y" || a == "--noninteractive"));
        confirm("", "Do you want to install it? [Y/n]: ")?;
        let mut table = String::new();
        if self.authenticator {
            table.push_str(" 1.\t   \torg.Login\tstable\ti\tnest\t< 1 MB\n");
            confirm(&table, "Proceed with these changes to the system installation? [Y/n]: ")?;
            self.refs.lock().unwrap().push("org.Login".into());
        }
        for (i, id) in self.plan(cmd).iter().enumerate() {
            let op = if self.refs.lock().unwrap().contains(id) { "u" } else { "i" };
            table.push_str(&format!(" {}.\t   \t{id}\tstable\t{op}\tnest\t< 1 MB\n", i + 1));
        }
        confirm(&table, "Proceed with these changes to the system installation? [Y/n]: ")?;
        watch(Some("Installing 1/3… 30%"));
        self.check(cmd)?;
        watch(Some("Installing 3/3… 100%"));
        Ok(())
    }

    fn run(&self, cmd: &fspec_core::runner::Cmd) -> anyhow::Result<Output> {
        let args: Vec<&str> = cmd.args.iter().map(String::as_str).collect();
        let mut remotes = self.remotes.lock().unwrap();
        let (mut stdout, mut status) = (String::new(), 0);
        if matches!(args[0], "remote-add" | "install") && !remotes.contains(&"flathub".into()) {
            remotes.push("flathub".into());
        }
        match args.as_slice() {
            ["info", _, id] => status = i32::from(!self.refs.lock().unwrap().iter().any(|r| r == id)),
            ["info", _, "--show-commit", _] => stdout = self.pin.lock().unwrap().clone(),
            ["remotes", ..] => stdout = remotes.join("\n"),
            ["list", .., columns] => {
                let refs = self.refs.lock().unwrap();
                for r in refs.iter() {
                    let more = match *columns {
                        "--columns=ref,runtime" if r == "org.Bird" && *self.pin.lock().unwrap() == "aaa" => {
                            "\torg.Bird.Pinned/x86_64/stable"
                        }
                        "--columns=ref,runtime" if r == "org.Bird.Song" || r == "org.Bird" => {
                            "\torg.Bird.Runtime/x86_64/stable"
                        }
                        "--columns=ref,origin" if r.starts_with("org.Bird") => "\tnest",
                        _ => "",
                    };
                    stdout.push_str(&format!("{r}/x86_64/stable{more}\n"));
                }
            }
            ["remote-add", .., name, _] => remotes.push(name.to_string()),
            ["remote-delete", _, name] => {
                let refs = self.refs.lock().unwrap();
                assert!(!refs.iter().any(|r| r.starts_with("org.Bird")), "flatpak keeps a remote in use: {refs:?}");
                remotes.retain(|r| r != name);
            }
            ["install" | "update", ..] => {
                if !args.contains(&"--no-pull") {
                    self.downloads.lock().unwrap().push(cmd.to_string());
                }
                let plan = self.plan(cmd);
                let mut refs = self.refs.lock().unwrap();
                for name in plan {
                    if self.cancel_before_app && name == *cmd.args.last().unwrap() {
                        status = 1;
                        break;
                    }
                    if !refs.contains(&name) {
                        refs.push(name);
                    }
                }
                if status == 0 {
                    let pin = args.iter().find_map(|a| a.strip_prefix("--commit=")).unwrap_or("bbb");
                    *self.pin.lock().unwrap() = pin.to_string();
                }
            }
            ["uninstall", _, _, _, gone @ ..] => {
                self.refs.lock().unwrap().retain(|r| !gone.contains(&format!("{r}/x86_64/stable").as_str()));
            }
            _ => {}
        }
        Ok(Output { stdout, status, ..Output::default() })
    }
}

#[test]
fn flatpak_journals_full_native_and_foreign_refs_and_refuses_incomplete_tables() {
    use crate::flatpak::planned;

    let driver = " 1.\t   \torg.freedesktop.Platform.GL.nvidia-620-85-02\t1.4\ti\tflathub\t< 391.2 MB";
    let app = " 2.\t   \tcom.spotify.Client\tstable\tu\tflathub\t< 160.6 MB";
    let table = format!("Looking for updates…\n{driver}\n{app}\n");
    assert_eq!(
        planned(&table, "x86_64").unwrap(),
        ["org.freedesktop.Platform.GL.nvidia-620-85-02/x86_64/1.4", "com.spotify.Client/x86_64/stable"]
    );
    let foreign = " 1.\t   \tcom.github.huluti.Curtail.Locale\tx86_64\tstable\ti\tflathub\t< 163.2 kB";
    assert_eq!(planned(foreign, "aarch64").unwrap(), ["com.github.huluti.Curtail.Locale/x86_64/stable"]);
    assert!(planned(app, "x86_64").is_err());
    assert!(planned(&table.replace("620-85-02", "…"), "x86_64").is_err());
    assert!(planned(&table.replace("stable\t", ""), "x86_64").is_err());
    assert!(planned("", "x86_64").is_err());

    let renamed = " 1.\t   \torg.New\tstable\ti\tflathub\t< 1 MB\n 2.\t   \torg.Old\tstable\tr\t\t\n";
    assert_eq!(planned(renamed, "x86_64").unwrap(), ["org.New/x86_64/stable"]);
    assert_eq!(planned(" 1.\t   \torg.Old\tx86_64\tstable\tr", "aarch64").unwrap(), Vec::<String>::new());
}

#[test]
fn flatpak_questions_get_the_answers_of_its_yes_option() {
    use crate::flatpak::answer;

    for yes in [
        "Do you want to install it? [Y/n]: ",
        "Should the remote be kept for future installations? [Y/n]: ",
        "Replace? [Y/n]: ",
        "Proceed with these changes to the system installation? [Y/n]: ",
    ] {
        assert_eq!(answer(yes).unwrap(), Some("y"), "{yes}");
    }
    assert_eq!(answer("Which do you want to install (0 to abort)? [0-2]: ").unwrap(), Some("1"));
    assert_eq!(answer("    [1] file access [1]: ").unwrap(), None);
    for person in ["Which do you want to use (0 to abort)? [0-2]: ", "User: ", "Password: "] {
        assert!(answer(person).is_err(), "{person}");
    }
}

#[test]
fn flatpak_journals_the_plan_of_an_authenticator_and_of_the_app_after_it() {
    let w = World::linux();
    let flatpaks = Flatpaks { authenticator: true, ..Default::default() };
    let cx = Cx { runner: &flatpaks, undo_installs: true, ..w.cx(Scope::System) };
    let want = [
        pkg("bird", json!({"kind": "flatpak", "id": "org.Bird"}), "self_managed"),
        pkg("broken", json!({"kind": "npm", "name": "broken"}), "pinned"),
    ];
    let err = apply_scope(&cx, &[&FlatpakBackend, &aur::Broken], &want).unwrap_err();
    assert!(format!("{err:#}").contains("the disk is full"), "{err:#}");
    assert!(flatpaks.refs.lock().unwrap().is_empty());
}

#[test]
fn flatpak_downloads_extra_data_at_most_twice() {
    let w = World::linux();
    let flatpaks = Flatpaks::default();
    let cx = Cx { runner: &flatpaks, undo_installs: true, ..w.cx(Scope::System) };
    let want = [pkg("bird", json!({"kind": "flatpak", "id": "org.Bird"}), "self_managed")];
    apply_scope(&cx, &[&FlatpakBackend], &want).unwrap();
    let downloads = flatpaks.downloads.lock().unwrap();
    assert!(downloads.len() <= 2, "{downloads:?}");
}

#[test]
fn a_failed_flatpak_update_restores_the_old_pin_and_removes_only_the_new_runtime_and_extensions() {
    let mut w = World::linux();
    let flatpaks = Flatpaks::default();
    let bird = flatpak("bird", "org.Bird");
    let lock = |pin| locked("bird", "flatpak:org.Bird", None, &[("any", commit(pin))]);
    w.lock.upsert(lock("bbb"));
    let cx = Cx { runner: &flatpaks, undo_installs: true, ..w.cx(Scope::System) };
    apply_scope(&cx, &[&FlatpakBackend], std::slice::from_ref(&bird)).unwrap();
    flatpaks.downloads.lock().unwrap().clear();
    assert_eq!(*flatpaks.pin.lock().unwrap(), "bbb");
    let before = flatpaks.refs.lock().unwrap().clone();

    w.lock.upsert(lock("aaa"));
    let cx = Cx { runner: &flatpaks, undo_installs: true, ..w.cx(Scope::System) };
    let want = [bird, pkg("broken", json!({"kind": "npm", "name": "broken"}), "pinned")];
    let err = apply_scope(&cx, &[&FlatpakBackend, &aur::Broken], &want).unwrap_err();
    assert!(format!("{err:#}").contains("the disk is full"), "{err:#}");
    assert_eq!(*flatpaks.pin.lock().unwrap(), "bbb");
    assert_eq!(*flatpaks.refs.lock().unwrap(), before);
    let transactions = flatpaks.downloads.lock().unwrap();
    assert_eq!(transactions.len(), 2);
    assert!(transactions[0].contains("--commit=aaa"));
    assert!(transactions[1].contains("--commit=bbb"));
}

#[test]
fn an_app_install_deploys_flatpak_extensions_without_a_pin() {
    let w = World::linux();
    let flatpaks = Flatpaks::default();
    let cx = Cx { runner: &flatpaks, undo_installs: true, ..w.cx(Scope::System) };
    let want = [pkg("bird", json!({"kind": "flatpak", "id": "org.Bird"}), "self_managed")];
    apply_scope(&cx, &[&FlatpakBackend], &want).unwrap();
    assert_eq!(*flatpaks.refs.lock().unwrap(), ["org.Bird.Runtime.Locale", "org.Bird.Runtime", "org.Bird"]);
}

#[test]
fn cancelling_before_flatpak_deploys_the_app_undoes_the_partial_install() {
    let w = World::linux();
    let flatpaks = Flatpaks { cancel_before_app: true, ..Default::default() };
    let cx = Cx { runner: &flatpaks, undo_installs: true, ..w.cx(Scope::System) };
    let want = [pkg("bird", json!({"kind": "flatpak", "id": "org.Bird"}), "self_managed")];
    let err = apply_scope(&cx, &[&FlatpakBackend], &want).unwrap_err();
    assert!(format!("{err:#}").contains("exited 1"), "{err:#}");
    assert!(flatpaks.refs.lock().unwrap().is_empty());
}

#[test]
fn a_failed_app_change_takes_a_flatpak_its_runtime_and_its_remote_away_again() {
    let mut w = World::linux();
    w.lock.upsert(locked("bird", "flatpak:nest:org.Bird", None, &[("any", commit("aaa"))]));
    let source = json!({"kind": "flatpak", "id": "org.Bird", "remote": "nest", "repo": "https://nest/x.flatpakrepo"});
    let want = [pkg("bird", source, "pinned"), pkg("broken", json!({"kind": "npm", "name": "broken"}), "pinned")];
    let module = w.paths.system("/sys/module/nvidia");
    fs::create_dir_all(&module).unwrap();
    fs::write(module.join("version"), "620.85.02\n").unwrap();
    let flatpaks = Flatpaks { refs: vec!["org.Kept".into()].into(), ..Default::default() };
    let run = |undo_installs: bool| {
        let cx = Cx { runner: &flatpaks, undo_installs, ..w.cx(Scope::System) };
        let err = format!("{:#}", apply_scope(&cx, &[&FlatpakBackend, &aur::Broken], &want).unwrap_err());
        assert!(err.contains("the disk is full"), "{err}");
        (flatpaks.refs.lock().unwrap().clone(), flatpaks.remotes.lock().unwrap().clone())
    };
    assert_eq!(run(true), (vec!["org.Kept".into()], vec!["flathub".into()]));
    let kept = run(false).0;
    assert!(kept.contains(&"org.Bird.Runtime".into()), "an apply of the spec keeps it: {kept:?}");
}

/// What each manager prints for an install it is only asked about, as the real ones do.
const PLANS: [(&str, &str); 5] = [
    (
        "dnf install --assumeno",
        "Updating and loading repositories:\nPackage          Arch   Version      Repository      Size\nInstalling:\n \
         jq              x86_64 1.8.1-2.fc43 fedora     438.9 KiB\nInstalling dependencies:\n oniguruma       x86_64 \
         6.9.10-3.fc43 fedora 755.2 KiB\nUpgrading:\n bash            x86_64 5.3.9-1.fc43 updates 8.4 MiB\n   replacing \
         bash  x86_64 5.3.0-2.fc43 anaconda 8.4 MiB\n\nTransaction Summary:\n Installing:         2 packages\n",
    ),
    (
        "apt-get install -s",
        "NOTE: This is only a simulation!\nInst oniguruma (6.9.9-1+b1 Debian:13.2/stable [amd64])\nInst bash [5.2-1] \
         (5.2-2 Debian:13.2/stable [amd64])\nInst jq (1.7.1-6 Debian:13.2/stable [amd64])\nConf jq (1.7.1-6)\n",
    ),
    ("pacman -Sp --print-format %n", "oniguruma\njq\n"),
    (
        "xbps-install -n",
        "oniguruma-6.9.10_1 install x86_64 https://repo-default.voidlinux.org/current 512 200\njq-1.8.2_1 install \
         x86_64 https://repo-default.voidlinux.org/current 512 200\nbash-5.3_2 update x86_64 https://r 1 1\n",
    ),
    (
        "zypper --xmlout",
        "<?xml version='1.0'?>\n<stream>\n<install-summary download-size=\"1\">\n<to-upgrade>\n<solvable type=\"package\" \
         name=\"bash\" edition=\"5.3\" arch=\"x86_64\" edition-old=\"5.2\"/>\n</to-upgrade>\n<to-install>\n<solvable \
         type=\"package\" name=\"jq\" edition=\"1.8\" arch=\"x86_64\" summary=\"a &gt; b\"/>\n<solvable type=\"package\" \
         name=\"oniguruma\" edition=\"6\" arch=\"x86_64\"/>\n</to-install>\n</install-summary>\n</stream>\n",
    ),
];

#[test]
fn every_package_manager_takes_back_what_a_failed_app_change_added() {
    for (distro, manager, query, suffix, remove) in [
        ("fedora", "dnf", "rpm -qa", ".x86_64", "rpm -e"),
        ("debian", "apt", "sh -c 'arch=", "", "dpkg --remove"),
        ("arch", "pacman", "pacman -Qq", "", "pacman -R --unneeded --noconfirm"),
        ("void", "xbps", "sh -c 'xbps-query -l", "", "xbps-remove -y"),
        (TW, "zypper", "rpm -qa", ".x86_64", "rpm -e"),
    ] {
        let w = World::on(distro, &[]);
        PLANS.iter().for_each(|(command, plan)| w.answer(command, 0, plan));
        let want = [
            pkg("jq", json!({"kind": manager, "names": ["jq"]}), "pinned"),
            pkg("broken", json!({"kind": "npm", "name": "broken"}), "pinned"),
        ];
        // The answer to the query changes once the install ran.
        let runner = After { inner: &w.runner, query, suffix, ran: Default::default() };
        let cx = Cx { runner: &runner, undo_installs: true, ..w.cx(Scope::System) };
        let backends: Vec<&dyn Backend> = ALL.into_iter().chain([&aur::Broken as &dyn Backend]).collect();
        let err = format!("{:#}", apply_scope(&cx, &backends, &want).unwrap_err());
        assert!(err.contains("the disk is full"), "{distro}: {err}");
        let lines = w.take();
        assert!(lines.contains(&format!("{remove} jq{suffix} oniguruma{suffix}")), "{distro}: {lines:?}");
    }
}

struct After<'a> {
    inner: &'a RecordingRunner,
    query: &'a str,
    suffix: &'a str,
    ran: std::sync::atomic::AtomicBool,
}

impl fspec_core::runner::Runner for After<'_> {
    fn run(&self, cmd: &fspec_core::runner::Cmd) -> anyhow::Result<Output> {
        use std::sync::atomic::Ordering::SeqCst;
        let line = cmd.to_string();
        if line.starts_with(self.query) {
            let new: &[&str] = if self.ran.load(SeqCst) { &["jq", "oniguruma", "stranger"] } else { &[] };
            let all = ["bash"].iter().chain(new).map(|n| format!("{n}{}\n", self.suffix));
            return Ok(Output { stdout: all.collect(), ..Output::default() });
        }
        let asks = ["--assumeno", " -s ", "-Sp", " -n ", "--dry-run"].iter().any(|a| line.contains(a));
        if !asks && (line.contains("install") || line.starts_with("pacman -S")) {
            self.ran.store(true, SeqCst);
        }
        self.inner.run(cmd)
    }
}
