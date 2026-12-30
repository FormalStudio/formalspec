use std::fs;
use std::path::Path;

use anyhow::bail;
use fspec_core::Host;
use fspec_core::runner::{Output, RecordingRunner};
use fspec_remote::{ENGINE, Planned, Remote, apply_all, order};
use serde_json::json;

fn engine_build_key(platform: &str) -> String {
    let identity =
        fspec_build::identity(&fspec_core::engine::build_for(platform), fspec_core::engine::REPO, "abc", None).unwrap();
    fspec_build::key(&identity)
}

fn host(name: &str, platform: &str, distro: &str) -> Host {
    let system = if platform.ends_with("darwin") {
        json!(null)
    } else {
        json!({"kind": "distro", "distro": distro, "init": "systemd"})
    };
    serde_json::from_value(json!({"name": name, "platform": platform, "system": system})).unwrap()
}

fn ok(stdout: &str) -> Output {
    Output { status: 0, stdout: stdout.into(), stderr: String::new() }
}

fn probe_json(platform: &str, distro: &str) -> String {
    json!({"hostname": "g815", "platform": platform, "distro": distro, "engine": ENGINE}).to_string()
}

const PROBE: &str = "ssh -o ConnectTimeout=5 -o BatchMode=yes g815";

fn fixture(status: &str) -> (tempfile::TempDir, RecordingRunner) {
    with_untracked(status, "")
}

fn with_untracked(status: &str, untracked: &str) -> (tempfile::TempDir, RecordingRunner) {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("fspec.lock"), "").unwrap();
    fs::write(dir.path().join("spec.star"), "hosts = []\n").unwrap();
    fs::create_dir(dir.path().join("modules")).unwrap();
    fs::write(dir.path().join("modules/cli.star"), "").unwrap();
    let runner = RecordingRunner::default();
    let git = format!("git -C {}", dir.path().display());
    runner.respond(&format!("{git} rev-parse"), ok("abc123\n"));
    runner.respond(&format!("{git} status"), ok(status));
    runner.respond(&format!("{git} ls-files --others"), ok(untracked));
    runner.respond(&format!("{git} ls-files"), ok("spec.star\0modules/cli.star\0"));
    (dir, runner)
}

fn remote<'a>(dir: &Path, runner: &'a RecordingRunner, dirty: bool) -> Remote<'a> {
    Remote {
        runner,
        spec_dir: dir.to_path_buf(),
        spec_file: "spec.star".into(),
        dirty,
        loads_cache: None,
        commit: None,
        wait: true,
        undo_installs: false,
        checkout: None,
    }
}

fn apply_lines(dir: &Path, runner: &RecordingRunner) -> Vec<String> {
    let git = format!("git -C {}", dir.display());
    runner.lines().into_iter().filter(|l| !l.starts_with(&git)).collect()
}

#[test]
fn apply_probes_ships_then_runs_with_a_terminal() {
    let (dir, runner) = fixture("");
    runner.respond(
        &format!("{PROBE} 'PATH=\"/usr/local/bin:$PATH:/opt/homebrew/bin\" fspec facts --json'"),
        ok(&probe_json("x86_64-linux", "bazzite")),
    );
    let h = host("g815", "x86_64-linux", "bazzite");
    remote(dir.path(), &runner, false).apply(&h, "g815", None).unwrap();

    let lines = apply_lines(dir.path(), &runner);
    let tar = lines[1].clone();
    assert!(tar.starts_with("tar -cf ") && tar.ends_with(&format!(" -C {} -T -", dir.path().display())), "{tar}");
    let dest = "\"$HOME/.cache/fspec/spec/abc123\"";
    assert_eq!(lines[0], format!("{PROBE} 'PATH=\"/usr/local/bin:$PATH:/opt/homebrew/bin\" fspec facts --json'"));
    assert_eq!(lines[2], format!("{PROBE} 'mkdir -p {dest} && tar -xf - -C {dest}'"));
    assert_eq!(
        lines[3],
        format!(
            "ssh -t g815 'PATH=\"/usr/local/bin:$PATH:/opt/homebrew/bin\" fspec --spec {dest}/spec.star apply --local --host g815 --commit abc123'"
        )
    );
    assert_eq!(lines.len(), 4);

    let calls = runner.calls.lock().unwrap();
    let tar = calls.iter().find(|c| c.program == "tar").unwrap();
    assert_eq!(tar.stdin.as_deref(), Some("spec.star\nmodules/cli.star\nfspec.lock"));
    assert!(calls.last().unwrap().interactive);
}

#[test]
fn apply_hands_the_github_token_over_stdin() {
    let (dir, mut runner) = fixture("");
    runner.github_token = Some("t0k".into());
    runner.respond(
        &format!("{PROBE} 'PATH=\"/usr/local/bin:$PATH:/opt/homebrew/bin\" fspec facts --json'"),
        ok(&probe_json("x86_64-linux", "bazzite")),
    );
    let h = host("g815", "x86_64-linux", "bazzite");
    remote(dir.path(), &runner, false).apply(&h, "g815", None).unwrap();

    let lines = apply_lines(dir.path(), &runner);
    let dest = "\"$HOME/.cache/fspec/spec/abc123\"";
    assert_eq!(lines[3], format!("{PROBE} 'umask 077 && cat > {dest}/.github-token'"));
    assert!(!lines.iter().any(|l| l.contains("t0k")), "{lines:?}");
    assert!(lines[4].starts_with(&format!("ssh -t g815 'GITHUB_TOKEN=\"$(cat {dest}/.github-token")), "{}", lines[4]);
    let calls = runner.calls.lock().unwrap();
    assert!(calls.iter().any(|c| c.stdin.as_deref() == Some("t0k")));
}

#[test]
fn sync_checks_only_the_platform() {
    let h = host("g815", "x86_64-linux", "opensuse-tumbleweed");
    let probe = |platform, distro| serde_json::from_str(&probe_json(platform, distro)).unwrap();
    fspec_remote::verify_platform(&h, &probe("x86_64-linux", "nixos")).unwrap();
    let err = fspec_remote::verify_platform(&h, &probe("aarch64-linux", "nixos")).unwrap_err();
    assert_eq!(err.to_string(), "host g815 is declared as x86_64-linux but the machine is aarch64-linux");
}

#[test]
fn probe_mismatch_fails_before_shipping() {
    let (dir, runner) = fixture("");
    runner.respond(PROBE, ok(&probe_json("aarch64-linux", "fedora")));
    let h = host("g815", "x86_64-linux", "bazzite");
    let err = remote(dir.path(), &runner, false).apply(&h, "g815", None).unwrap_err();
    assert_eq!(
        err.to_string(),
        "host g815 is declared as x86_64-linux/bazzite but the machine is aarch64-linux/fedora"
    );
    assert_eq!(runner.lines().len(), 1);
}

#[test]
fn dirty_tree_is_refused_unless_allowed() {
    let (dir, runner) = fixture(" M spec.star\n");
    runner.respond(PROBE, ok(&probe_json("x86_64-linux", "bazzite")));
    let h = host("g815", "x86_64-linux", "bazzite");
    let err = remote(dir.path(), &runner, false).apply(&h, "g815", None).unwrap_err();
    assert!(err.to_string().contains("uncommitted changes") && err.to_string().contains("--dirty"), "{err}");
    assert!(!runner.lines().iter().any(|l| l.starts_with("tar") || l.starts_with("ssh -t")));

    remote(dir.path(), &runner, true).apply(&h, "g815", None).unwrap();
    let lines = runner.lines();
    assert!(lines.iter().any(|l| l.contains("-name 'abc123-dirty*' -mmin +60 -exec rm -rf")));
}

fn upstream(dir: &Path, rev: &str, out: Output) -> RecordingRunner {
    let runner = RecordingRunner::default();
    runner.respond(&format!("git -C {} rev-list --count @{{upstream}}..{rev}", dir.display()), out);
    runner
}

#[test]
fn a_checkout_ahead_of_its_upstream_gets_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let runner = upstream(dir.path(), "HEAD", ok("2\n"));
    let warning = fspec_remote::unpushed_warning(&runner, dir.path(), None).unwrap();
    assert!(warning.starts_with("fspec: warning: HEAD has 2 commits") && warning.contains("push them"), "{warning}");
    assert!(!warning.contains('\n'), "{warning}");

    let runner = upstream(dir.path(), "abc123", ok("1\n"));
    let warning = fspec_remote::unpushed_warning(&runner, dir.path(), Some("abc123")).unwrap();
    assert!(warning.contains("abc123 has 1 commit its upstream"), "{warning}");
}

#[test]
fn a_checkout_level_with_its_upstream_is_silent() {
    let dir = tempfile::tempdir().unwrap();
    let runner = upstream(dir.path(), "HEAD", ok("0\n"));
    assert_eq!(fspec_remote::unpushed_warning(&runner, dir.path(), None), None);
}

#[test]
fn no_upstream_detached_head_or_no_repo_is_silent() {
    let dir = tempfile::tempdir().unwrap();
    let failed = Output { status: 128, stdout: String::new(), stderr: "fatal: no upstream configured".into() };
    let runner = upstream(dir.path(), "HEAD", failed);
    assert_eq!(fspec_remote::unpushed_warning(&runner, dir.path(), None), None);
    assert_eq!(fspec_remote::unpushed(&runner, dir.path(), "HEAD").unwrap(), 0);
}

#[test]
fn a_snapshot_ships_whole_under_its_commit_without_asking_git() {
    let (dir, runner) = fixture(" M spec.star\n");
    runner.respond(PROBE, ok(&probe_json("x86_64-linux", "bazzite")));
    let h = host("g815", "x86_64-linux", "bazzite");
    let r = Remote { commit: Some("def456".into()), ..remote(dir.path(), &runner, false) };
    r.apply(&h, "g815", None).unwrap();

    let lines = runner.lines();
    assert!(!lines.iter().any(|l| l.starts_with("git")), "{lines:?}");
    let dest = "\"$HOME/.cache/fspec/spec/def456\"";
    assert_eq!(lines[2], format!("{PROBE} 'mkdir -p {dest} && tar -xf - -C {dest}'"));
    let calls = runner.calls.lock().unwrap();
    assert_eq!(calls.iter().find(|c| c.program == "tar").unwrap().stdin.as_deref(), Some("."));
}

#[test]
fn a_change_of_fspec_app_over_ssh_takes_a_failed_install_back_there_too() {
    let (dir, runner) = fixture("");
    runner.respond(PROBE, ok(&probe_json("x86_64-linux", "bazzite")));
    let h = host("g815", "x86_64-linux", "bazzite");
    let r = Remote { undo_installs: true, ..remote(dir.path(), &runner, false) };
    r.apply(&h, "g815", Some("system")).unwrap();
    let apply = runner.lines().pop().unwrap();
    assert!(apply.ends_with("apply --local --host g815 --scope system --commit abc123 --undo-installs'"), "{apply}");
}

/// What the archives given to `tar` hold, by the list on its stdin.
fn manifests(runner: &RecordingRunner) -> Vec<String> {
    let calls = runner.calls.lock().unwrap();
    calls.iter().filter(|c| c.program == "tar").map(|c| c.stdin.clone().unwrap_or_default()).collect()
}

const FORMAT: &str = "--format=%H%n%(trailers:key=Fspec-Replaces,valueonly)";

/// A checkout whose `git ls-files` prints `tracked`, with the app commits of its history.
fn listing(tracked: &[&str]) -> (tempfile::TempDir, RecordingRunner) {
    let dir = tempfile::tempdir().unwrap();
    let runner = RecordingRunner::default();
    let git = format!("git -C {}", dir.path().display());
    runner.respond(&format!("{git} rev-parse"), ok("abc123\n"));
    runner.respond(&format!("{git} ls-files"), ok(&tracked.iter().map(|f| format!("{f}\0")).collect::<String>()));
    runner.respond(&format!("{git} rev-list"), ok("aaa111\nbbb222\n"));
    (dir, runner)
}

fn put(dir: &Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

const WRITTEN: &str = "# Written by `fspec app install` and `uninstall`, whole, so edits here are not kept. \
                       modules/apps.star turns it into packages.\nAPPS = {}\n";
/// A list from before fspec wrote a comment line, or one whose comment somebody took out.
const HEADERLESS: &str = "APPS = {\n    \"g815\": []\n}\n";

#[test]
fn a_spec_with_a_list_of_apps_ships_the_fspec_app_commits_its_history_holds() {
    for (file, text) in [("apps.star", HEADERLESS), ("hosts/g815/apps.star", WRITTEN), (".hosts/g815.star", HEADERLESS)]
    {
        let (dir, runner) = listing(&["spec.star", file]);
        put(dir.path(), "spec.star", "hosts = []\n");
        put(dir.path(), file, text);
        remote(dir.path(), &runner, false).ship("g815").unwrap();
        let git = format!("git -C {} rev-list", dir.path().display());
        assert!(runner.lines().contains(&format!("{git} '--grep=^feat(apps): ' {FORMAT} abc123")), "{file}");
        assert_eq!(manifests(&runner), [format!("spec.star\n{file}"), ".fspec-app-commits".into()]);
        let into = runner.lines().pop().unwrap();
        assert!(into.contains("tar -xf - -C \"$HOME/.cache/fspec/spec/abc123\""), "{into}");
    }
}

#[test]
fn a_list_that_is_not_shipped_is_not_one_of_the_spec() {
    let (dir, runner) = listing(&["spec.star", "modules/apps.star"]);
    put(dir.path(), "spec.star", "hosts = []\n");
    put(dir.path(), "modules/apps.star", "load(\"//apps.star\", \"APPS\")\n");
    put(dir.path(), "target/old/apps.star", WRITTEN);
    remote(dir.path(), &runner, false).ship("g815").unwrap();
    assert_eq!(manifests(&runner), ["spec.star\nmodules/apps.star"]);
    assert!(!runner.lines().iter().any(|l| l.contains("rev-list")), "{:?}", runner.lines());
}

#[test]
fn a_snapshot_ships_whole_so_every_list_in_it_counts() {
    let (dir, runner) = listing(&[]);
    put(dir.path(), "spec.star", "hosts = []\n");
    put(dir.path(), ".hosts/g815.star", HEADERLESS);
    let checkout = tempfile::tempdir().unwrap();
    let git = format!("git -C {} rev-list", checkout.path().display());
    runner.respond(&git, ok("aaa111\n"));
    let r = Remote {
        commit: Some("def456".into()),
        checkout: Some(checkout.path().to_path_buf()),
        ..remote(dir.path(), &runner, false)
    };
    r.ship("g815").unwrap();
    assert!(runner.lines().contains(&format!("{git} '--grep=^feat(apps): ' {FORMAT} def456")), "{:?}", runner.lines());
    assert_eq!(manifests(&runner), [".", ".fspec-app-commits"]);
}

#[test]
fn a_file_that_cannot_be_read_fails_the_ship_instead_of_counting_as_no_list() {
    let (dir, runner) = listing(&["spec.star", "hosts/apps.star"]);
    put(dir.path(), "spec.star", "hosts = []\n");
    let err = format!("{:#}", remote(dir.path(), &runner, false).ship("g815").unwrap_err());
    assert!(err.contains("hosts/apps.star"), "{err}");
}

#[test]
fn a_dirty_apply_to_a_host_with_user_passes_ships_the_fspec_app_commits_without_apps_star() {
    let (dir, runner) = fixture(" M spec.star\n");
    runner.respond(PROBE, ok(&probe_json("aarch64-darwin", "macos")));
    let git = format!("git -C {} rev-list", dir.path().display());
    runner.respond(&git, ok("aaa111\n"));
    let mut h = host("g815", "aarch64-darwin", "");
    h.users = vec![serde_json::from_value(json!({"name": "ana", "modules": true})).unwrap()];
    remote(dir.path(), &runner, true).apply(&h, "g815", None).unwrap();
    let lines = runner.lines();
    assert!(lines.contains(&format!("{git} '--grep=^feat(apps): ' {FORMAT} abc123")), "{lines:?}");
}

#[test]
fn a_snapshot_resolves_the_rev_then_unpacks_its_archive_once() {
    let (dir, runner) = (tempfile::tempdir().unwrap(), RecordingRunner::default());
    let git = format!("git -C {}", dir.path().display());
    runner.respond(&format!("{git} rev-parse --verify --quiet HEAD^{{commit}}"), ok("def456\n"));
    let cache = tempfile::tempdir().unwrap();
    let snap = fspec_remote::snapshot(&runner, dir.path(), "HEAD", cache.path()).unwrap();
    assert_eq!(snap.commit, "def456");
    assert_eq!(snap.dir, cache.path().join("def456"));
    assert!(snap.dir.is_dir());
    let lines = runner.lines();
    assert!(lines[1].starts_with(&format!("{git} archive --format=tar -o ")) && lines[1].ends_with(" def456"));
    assert!(lines[2].starts_with("tar -xf "), "{lines:?}");

    fspec_remote::snapshot(&runner, dir.path(), "HEAD", cache.path()).unwrap();
    assert_eq!(runner.lines().len(), 4, "a second snapshot of the commit only resolves the rev");
}

#[test]
fn a_rev_that_names_no_commit_fails_with_git_s_reason() {
    let (dir, runner) = (tempfile::tempdir().unwrap(), RecordingRunner::default());
    let git = format!("git -C {}", dir.path().display());
    runner.respond(
        &format!("{git} rev-parse --verify"),
        Output { status: 1, stdout: String::new(), stderr: "fatal: bad revision".into() },
    );
    let cache = tempfile::tempdir().unwrap();
    let err = fspec_remote::snapshot(&runner, dir.path(), "nope", cache.path()).unwrap_err().to_string();
    assert!(err.starts_with("nope is not a commit of the repo holding") && err.contains("bad revision"), "{err}");
}

#[test]
fn a_dirty_ship_is_named_after_its_contents_and_carries_untracked_files() {
    let (dir, runner) = with_untracked(" M spec.star\n", "new.star\0");
    fs::write(dir.path().join("spec.star"), "one").unwrap();
    fs::write(dir.path().join("new.star"), "x").unwrap();
    fs::remove_file(dir.path().join("modules/cli.star")).unwrap();
    let r = remote(dir.path(), &runner, true);
    let first = r.ship("g815").unwrap();
    fs::write(dir.path().join("spec.star"), "two").unwrap();
    let second = r.ship("g815").unwrap();
    assert!(first.contains("abc123-dirty-") && first != second, "{first} {second}");
    let calls = runner.calls.lock().unwrap();
    let tar = calls.iter().find(|c| c.program == "tar").unwrap();
    // modules/cli.star is listed but deleted in the working tree, so it is not shipped.
    assert_eq!(tar.stdin.as_deref(), Some("spec.star\nnew.star\nfspec.lock"));
}

#[test]
fn an_older_fspec_on_the_remote_fails_before_shipping() {
    let (dir, runner) = fixture("");
    runner
        .respond(PROBE, ok(&json!({"hostname": "g815", "platform": "x86_64-linux", "distro": "bazzite"}).to_string()));
    let h = host("g815", "x86_64-linux", "bazzite");
    let err = remote(dir.path(), &runner, false).plan(&h, "g815").err().unwrap();
    assert!(err.to_string().starts_with("fspec on g815 is older than this one (engine 0 < "), "{err}");
    assert_eq!(runner.lines().len(), 1);
}

#[test]
fn missing_fspec_with_no_locked_engine_says_how_to_get_one() {
    let (dir, runner) = fixture("");
    runner.respond(PROBE, Output { status: 127, stdout: String::new(), stderr: "fspec: not found".into() });
    let h = host("g815", "x86_64-linux", "bazzite");
    let err = remote(dir.path(), &runner, false).apply(&h, "g815", None).unwrap_err();
    assert!(err.to_string().contains("fspec on g815 is not installed and fspec.lock pins no fspec"), "{err}");
}

#[test]
fn plan_returns_the_remote_plan() {
    let (dir, runner) = fixture("");
    runner.respond(
        &format!("{PROBE} 'PATH=\"/usr/local/bin:$PATH:/opt/homebrew/bin\" fspec facts"),
        ok(&probe_json("x86_64-linux", "bazzite")),
    );
    runner.respond(
        &format!("{PROBE} 'PATH=\"/usr/local/bin:$PATH:/opt/homebrew/bin\" fspec --spec"),
        ok(r#"{"host":"g815","changes":[]}"#),
    );
    let h = host("g815", "x86_64-linux", "bazzite");
    let Planned::Plan(plan) = remote(dir.path(), &runner, false).plan(&h, "g815").unwrap() else {
        panic!("expected a plan")
    };
    assert_eq!(plan.host, "g815");
    assert!(runner.lines().last().unwrap().ends_with("plan --json --local --host g815'"));
}

#[test]
fn unreachable_host_is_skipped_in_plan_and_fails_apply() {
    let (dir, runner) = fixture("");
    runner.respond(PROBE, Output { status: 255, stdout: String::new(), stderr: "timed out".into() });
    let h = host("g815", "x86_64-linux", "bazzite");
    let r = remote(dir.path(), &runner, false);
    assert!(matches!(r.plan(&h, "g815").unwrap(), Planned::Unreachable));
    assert_eq!(runner.lines().len(), 1);
    let err = r.apply(&h, "g815", None).unwrap_err();
    assert!(err.to_string().contains("host g815 is unreachable over ssh (g815): timed out"), "{err}");
}

fn fleet() -> Vec<Host> {
    vec![
        host("macbook", "aarch64-darwin", ""),
        host("g815", "x86_64-linux", "bazzite"),
        host("e1504g", "x86_64-linux", "bazzite"),
    ]
}

#[test]
fn all_applies_remote_hosts_first_and_this_machine_last() {
    let hosts = fleet();
    let names: Vec<_> = order(&hosts, "macbook").iter().map(|h| h.name.as_str()).collect();
    assert_eq!(names, ["g815", "e1504g", "macbook"]);

    let mut seen = Vec::new();
    apply_all(&hosts, "macbook", |h| {
        seen.push(h.name.clone());
        Ok(())
    })
    .unwrap();
    assert_eq!(seen, ["g815", "e1504g", "macbook"]);
}

#[test]
fn all_stops_at_the_first_failure_and_summarises() {
    let hosts = fleet();
    let mut seen = Vec::new();
    let err = apply_all(&hosts, "macbook", |h| {
        seen.push(h.name.clone());
        if h.name == "e1504g" { bail!("sudo failed") } else { Ok(()) }
    })
    .unwrap_err();
    assert_eq!(seen, ["g815", "e1504g"]);
    assert_eq!(err.to_string(), "host e1504g failed: sudo failed\nconverged: g815\nnot attempted: macbook");
}

#[test]
fn ship_carries_the_cached_gh_load_files() {
    let (dir, runner) = fixture("");
    fs::write(
        dir.path().join("fspec.lock"),
        "[loads.\"gh:o/app@main\"]\nrev = \"abc\"\nfiles = { \"fspec.star\" = \"sha256-x\", \"lib.star\" = \"sha256-y\" }\n",
    )
    .unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::create_dir_all(cache.path().join("o/app/abc")).unwrap();
    fs::write(cache.path().join("o/app/abc/fspec.star"), "").unwrap();
    let r = Remote { loads_cache: Some(cache.path().to_path_buf()), ..remote(dir.path(), &runner, false) };
    let dest = r.ship("g815").unwrap();

    let calls = runner.calls.lock().unwrap();
    let tars: Vec<_> = calls.iter().filter(|c| c.program == "tar").collect();
    assert_eq!(tars.len(), 2);
    assert!(tars[1].to_string().ends_with(&format!(" -C {} -T -", cache.path().display())), "{}", tars[1]);
    assert_eq!(tars[1].stdin.as_deref(), Some("o/app/abc/fspec.star"));
    let into = format!("{dest}/.fspec/loads");
    assert_eq!(calls.last().unwrap().to_string(), format!("{PROBE} 'mkdir -p {into} && tar -xf - -C {into}'"));
}

/// An older remote (one with no fspec when `missing`), then the current one once `sudo install`
/// ran; `oras` serves `body`.
#[derive(Default)]
struct Bootstrap {
    calls: std::sync::Mutex<Vec<String>>,
    body: Vec<u8>,
    installed: std::sync::atomic::AtomicBool,
    missing: bool,
    outdated_rev: bool,
}

impl fspec_core::runner::Runner for Bootstrap {
    fn run(&self, cmd: &fspec_core::runner::Cmd) -> anyhow::Result<Output> {
        use sha2::{Digest, Sha256};
        use std::sync::atomic::Ordering;
        let line = cmd.to_string();
        self.calls.lock().unwrap().push(line.clone());
        if line.contains("facts --engine-rev") {
            let rev =
                if self.installed.load(Ordering::SeqCst) { "abc" } else { "40fe69aec11cab1feffc032025df6a3932e8e8cf" };
            return Ok(ok(&format!("{rev}\n")));
        }
        if line.contains("fspec facts --json") {
            if self.missing && !self.installed.load(Ordering::SeqCst) {
                return Ok(Output { status: 127, stdout: String::new(), stderr: "fspec: not found".into() });
            }
            let engine = if self.installed.load(Ordering::SeqCst) || self.outdated_rev { ENGINE } else { 3 };
            return Ok(ok(
                &json!({"hostname": "g815", "platform": "x86_64-linux", "distro": "bazzite", "engine": engine})
                    .to_string(),
            ));
        }
        if line.starts_with("sh -c") && line.contains(".tar.zst") {
            fs::write(&cmd.args[3], &self.body)?;
        }
        if line.starts_with("oras pull") {
            fs::write(Path::new(cmd.args.last().unwrap()).join("fspec"), &self.body)?;
        }
        if line.starts_with("oras manifest fetch") {
            let digest: String = Sha256::digest(&self.body).iter().map(|b| format!("{b:02x}")).collect();
            let layer = json!({"digest": format!("sha256:{digest}"), "annotations": {"org.opencontainers.image.title": "fspec"}});
            return Ok(ok(&json!({"layers": [layer]}).to_string()));
        }
        if line.contains("sudo install") {
            self.installed.store(true, Ordering::SeqCst);
        }
        if line.starts_with("git ") && line.contains("ls-files") && !line.contains("--others") {
            return Ok(ok("spec.star\0"));
        }
        if line.contains("rev-parse") {
            return Ok(ok("abc123\n"));
        }
        if line.contains("plan --json") {
            return Ok(ok(r#"{"host":"g815","changes":[]}"#));
        }
        Ok(Output::default())
    }
}

/// A gzipped tar holding `bin/fspec`, the shape the engine's build recipe packs.
fn engine_tar() -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    let body = b"\x7fELF engine";
    let mut h = tar::Header::new_gnu();
    h.set_size(body.len() as u64);
    h.set_mode(0o755);
    h.set_cksum();
    tar.append_data(&mut h, "bin/fspec", &body[..]).unwrap();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    std::io::Write::write_all(&mut gz, &tar.into_inner().unwrap()).unwrap();
    gz.finish().unwrap()
}

#[test]
fn an_older_remote_gets_the_locked_engine_before_the_spec() {
    let dir = tempfile::tempdir().unwrap();
    let source = fspec_core::engine::pkg().source.to_string();
    let oci = "ghcr.io/o/fspec-cache/fspec@sha256:0123";
    fs::write(
        dir.path().join("fspec.lock"),
        format!(
            "[[pkg]]\nname = \"fspec\"\nsource = \"{source}\"\nrev = \"abc\"\n\n[pkg.x86_64-linux]\noci = \"{oci}\"\nbuild = \"{}\"\n",
            engine_build_key("x86_64-linux")
        ),
    )
    .unwrap();
    fs::write(dir.path().join("spec.star"), "hosts = []\n").unwrap();
    let runner = Bootstrap { body: engine_tar(), ..Default::default() };
    let h = host("g815", "x86_64-linux", "bazzite");
    let r = Remote {
        runner: &runner,
        spec_dir: dir.path().into(),
        spec_file: "spec.star".into(),
        dirty: false,
        loads_cache: None,
        commit: None,
        wait: true,
        undo_installs: false,
        checkout: None,
    };
    r.plan(&h, "g815").unwrap();

    let calls = runner.calls.lock().unwrap();
    let at = |needle: &str| {
        calls.iter().position(|c| c.contains(needle)).unwrap_or_else(|| panic!("no {needle}: {calls:#?}"))
    };
    assert!(calls[at("oras pull")].contains(oci));
    assert!(calls[at("engine.new")].contains("cat >"));
    assert!(at("sudo install") < at("tar"), "{calls:#?}");
}

#[test]
fn a_cached_engine_from_another_revision_is_not_used() {
    let mut lock = fspec_core::Lock::default();
    let source = fspec_core::engine::pkg().source.to_string();
    let rev = "abc";
    let identity =
        fspec_build::identity(&fspec_core::engine::build_for("x86_64-linux"), fspec_core::engine::REPO, rev, None)
            .unwrap();
    let mut locked = fspec_core::lock::LockedPkg {
        name: "fspec".into(),
        source,
        version: None,
        rev: Some(rev.into()),
        patches: None,
        parts: Default::default(),
        artifacts: Default::default(),
    };
    let mut artifact = fspec_core::lock::Artifact {
        oci: Some("ghcr.io/o/fspec-cache/fspec@sha256:0123".into()),
        ..Default::default()
    };
    locked.artifacts.insert("x86_64-linux".into(), artifact.clone());
    lock.upsert(locked.clone());
    assert_eq!(fspec_remote::locked_engine(&lock, "x86_64-linux"), None);
    artifact.build = Some(fspec_build::key(&identity));
    locked.artifacts.insert("x86_64-linux".into(), artifact);
    lock.upsert(locked);
    assert_eq!(fspec_remote::locked_engine(&lock, "x86_64-linux"), Some("ghcr.io/o/fspec-cache/fspec@sha256:0123"));
}

#[test]
fn a_mac_lock_selects_the_native_recipe_and_platform() {
    let mut lock = fspec_core::Lock::default();
    let pkg = fspec_core::engine::build_for("aarch64-darwin");
    let identity = fspec_build::identity(&pkg, fspec_core::engine::REPO, "abc", None).unwrap();
    let mut locked = fspec_core::lock::LockedPkg {
        name: "fspec".into(),
        source: pkg.source.to_string(),
        version: None,
        rev: Some("abc".into()),
        patches: None,
        parts: Default::default(),
        artifacts: Default::default(),
    };
    locked.artifacts.insert(
        "aarch64-darwin".into(),
        fspec_core::lock::Artifact {
            oci: Some("ghcr.io/o/fspec-cache/fspec@sha256:0123".into()),
            build: Some(fspec_build::key(&identity)),
            ..Default::default()
        },
    );
    lock.upsert(locked);
    assert_eq!(fspec_remote::locked_engine(&lock, "aarch64-darwin"), Some("ghcr.io/o/fspec-cache/fspec@sha256:0123"));
    assert_eq!(fspec_remote::locked_engine(&lock, "x86_64-linux"), None);
}

#[test]
fn an_outdated_revision_gets_the_locked_engine_before_the_spec() {
    let dir = tempfile::tempdir().unwrap();
    let source = fspec_core::engine::pkg().source.to_string();
    let oci = "ghcr.io/o/fspec-cache/fspec@sha256:0123";
    fs::write(
        dir.path().join("fspec.lock"),
        format!(
            "[[pkg]]\nname = \"fspec\"\nsource = \"{source}\"\nrev = \"abc\"\n\n[pkg.x86_64-linux]\noci = \"{oci}\"\nbuild = \"{}\"\n",
            engine_build_key("x86_64-linux")
        ),
    )
    .unwrap();
    fs::write(dir.path().join("spec.star"), "hosts = []\n").unwrap();
    let runner = Bootstrap { body: engine_tar(), outdated_rev: true, ..Default::default() };
    let h = host("g815", "x86_64-linux", "bazzite");
    let r = Remote {
        runner: &runner,
        spec_dir: dir.path().into(),
        spec_file: "spec.star".into(),
        dirty: false,
        loads_cache: None,
        commit: None,
        wait: true,
        undo_installs: false,
        checkout: None,
    };
    r.plan(&h, "g815").unwrap();
    let calls = runner.calls.lock().unwrap();
    let at = |needle: &str| {
        calls.iter().position(|c| c.contains(needle)).unwrap_or_else(|| panic!("no {needle}: {calls:#?}"))
    };
    assert!(at("facts --engine-rev") < at("oras pull"), "{calls:#?}");
    assert!(at("sudo install") < at("tar"), "{calls:#?}");
}

#[test]
fn a_remote_with_no_fspec_gets_the_locked_engine_for_its_declared_platform() {
    let dir = tempfile::tempdir().unwrap();
    let source = fspec_core::engine::pkg().source.to_string();
    let oci = "ghcr.io/o/fspec-cache/fspec@sha256:0123";
    fs::write(
        dir.path().join("fspec.lock"),
        format!(
            "[[pkg]]\nname = \"fspec\"\nsource = \"{source}\"\nrev = \"abc\"\n\n[pkg.x86_64-linux]\noci = \"{oci}\"\nbuild = \"{}\"\n",
            engine_build_key("x86_64-linux")
        ),
    )
    .unwrap();
    fs::write(dir.path().join("spec.star"), "hosts = []\n").unwrap();
    let runner = Bootstrap { body: engine_tar(), missing: true, ..Default::default() };
    let h = host("g815", "x86_64-linux", "bazzite");
    let r = Remote {
        runner: &runner,
        spec_dir: dir.path().into(),
        spec_file: "spec.star".into(),
        dirty: false,
        loads_cache: None,
        commit: None,
        wait: true,
        undo_installs: false,
        checkout: None,
    };
    r.plan(&h, "g815").unwrap();

    let calls = runner.calls.lock().unwrap();
    let at = |needle: &str| {
        calls.iter().position(|c| c.contains(needle)).unwrap_or_else(|| panic!("no {needle}: {calls:#?}"))
    };
    assert!(calls[at("oras pull")].contains(oci));
    assert!(at("sudo install") < at("tar"), "{calls:#?}");
    assert_eq!(calls.iter().filter(|c| c.contains("fspec facts --json")).count(), 2, "{calls:#?}");
}

#[test]
fn an_older_remote_with_no_locked_engine_build_says_how_to_get_one() {
    let (dir, runner) = fixture("");
    runner.respond(
        PROBE,
        ok(&json!({"hostname": "g815", "platform": "x86_64-linux", "distro": "bazzite", "engine": 3}).to_string()),
    );
    let h = host("g815", "x86_64-linux", "bazzite");
    let err = remote(dir.path(), &runner, false).plan(&h, "g815").err().unwrap();
    assert!(err.to_string().contains("fspec.lock pins no fspec; run `fspec update fspec`"), "{err}");
}

#[test]
fn an_older_remote_builds_the_locked_engine_when_ci_has_not() {
    let dir = tempfile::tempdir().unwrap();
    let source = fspec_core::engine::pkg().source.to_string();
    fs::write(
        dir.path().join("fspec.lock"),
        format!("[[pkg]]\nname = \"fspec\"\nsource = \"{source}\"\nrev = \"abc\"\n"),
    )
    .unwrap();
    fs::write(dir.path().join("spec.star"), "hosts = []\n").unwrap();
    let runner = Bootstrap { body: engine_tar(), ..Default::default() };
    let h = host("g815", "x86_64-linux", "bazzite");
    let r = Remote {
        runner: &runner,
        spec_dir: dir.path().into(),
        spec_file: "spec.star".into(),
        dirty: false,
        loads_cache: None,
        commit: None,
        wait: true,
        undo_installs: false,
        checkout: None,
    };
    r.plan(&h, "g815").unwrap();

    let calls = runner.calls.lock().unwrap();
    let at = |needle: &str| {
        calls.iter().position(|c| c.contains(needle)).unwrap_or_else(|| panic!("no {needle}: {calls:#?}"))
    };
    assert!(!calls.iter().any(|c| c.contains("oras")), "{calls:#?}");
    assert!(calls[at("job.json")].contains("cat >"));
    assert!(
        calls[at("build --job")].contains(
            "sudo env PATH=\"/usr/local/bin:$PATH:/opt/homebrew/bin\" fspec build --job job.json --platform x86_64-linux --out out &&"
        ),
        "{calls:#?}"
    );
    assert!(at("build --job") < at("fspec-x86_64-linux.tar.zst"));
    assert!(at("fspec-x86_64-linux.tar.zst") < at("rm -rf"));
    assert!(at("rm -rf") < at("engine.new"));
    assert!(at("engine.new") < at("sudo install"));
}

#[test]
fn a_host_with_builders_has_them_build_the_locked_engine() {
    let dir = tempfile::tempdir().unwrap();
    let source = fspec_core::engine::pkg().source.to_string();
    fs::write(
        dir.path().join("fspec.lock"),
        format!("[[pkg]]\nname = \"fspec\"\nsource = \"{source}\"\nrev = \"abc\"\n"),
    )
    .unwrap();
    fs::write(dir.path().join("spec.star"), "hosts = []\n").unwrap();
    let runner = Bootstrap { body: engine_tar(), ..Default::default() };
    let mut h = host("g815", "x86_64-linux", "bazzite");
    h.builders = vec![serde_json::from_value(json!({"name": "big", "routes": ["big.ts"]})).unwrap()];
    let r = Remote {
        runner: &runner,
        spec_dir: dir.path().into(),
        spec_file: "spec.star".into(),
        dirty: false,
        loads_cache: None,
        commit: None,
        wait: true,
        undo_installs: false,
        checkout: None,
    };
    r.plan(&h, "g815").unwrap();

    let calls = runner.calls.lock().unwrap();
    let jobs: Vec<&String> = calls.iter().filter(|c| c.contains("engine-build")).collect();
    assert!(!jobs.is_empty() && jobs.iter().all(|c| c.contains("big.ts")), "{calls:#?}");
    assert!(calls.iter().any(|c| c.contains("g815") && c.contains("engine.new")), "{calls:#?}");
}

#[test]
fn an_aurora_host_is_checked_against_the_macs_hardware() {
    let system = json!({"kind": "distro", "distro": "arch", "init": "systemd", "hardware": "aurora-silicon"});
    let mac: Host =
        serde_json::from_value(json!({"name": "mac", "platform": "aarch64-linux", "system": system})).unwrap();
    let probe = |distro: &str, hardware: Option<&str>, engine: u32| {
        let v = json!({"hostname": "mac", "platform": "aarch64-linux", "distro": distro, "hardware": hardware,
                       "engine": engine});
        serde_json::from_value::<fspec_remote::Probe>(v).unwrap()
    };
    let aurora = Some("aurora-silicon");
    fspec_remote::verify(&mac, &probe("archarm", aurora, ENGINE)).unwrap();
    let err = |h: &Host, p| format!("{:#}", fspec_remote::verify(h, &p).unwrap_err());
    assert!(err(&mac, probe("archarm", None, ENGINE)).contains("declared with hardware aurora-silicon"));
    assert!(err(&mac, probe("arch", aurora, ENGINE)).contains("declared as aarch64-linux/archarm"));
    // An fspec from before the field is upgraded first and asked again.
    fspec_remote::verify(&mac, &probe("archarm", None, ENGINE - 1)).unwrap();
    assert!(err(&host("mac", "aarch64-linux", "arch"), probe("archarm", aurora, ENGINE)).contains("arch but the"));
}

#[test]
fn an_fspec_from_before_the_app_number_reads_as_0() {
    let probe: fspec_remote::Probe = serde_json::from_str(&probe_json("x86_64-linux", "arch")).unwrap();
    assert_eq!(probe.app, 0);
}
