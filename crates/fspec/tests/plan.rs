use std::fs;
use std::path::Path;
use std::process::Command;

fn fspec(root: &Path, args: &[&str]) -> std::process::Output {
    let spec = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/basic/spec.star");
    Command::new(env!("CARGO_BIN_EXE_fspec"))
        .arg("--spec")
        .arg(spec)
        .arg("--root")
        .arg(root)
        .arg("--home")
        .arg(root.join("home/u"))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn plan_against_seeded_state() {
    let root = tempfile::tempdir().unwrap();
    let out = fspec(root.path(), &["plan", "--host", "workstation", "--json"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let plan: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let changes = plan["changes"].as_array().unwrap();
    assert!(changes.iter().all(|c| c["action"]["action"] == "add"));

    // fd was applied from another source, jq is no longer in the spec.
    let seeded = r#"{
      "version": 1,
      "entries": {
        "pkg:fd": { "resource": { "kind": "pkg", "name": "fd", "source": { "kind": "aqua", "name": "fd" } } },
        "pkg:jq": { "resource": { "kind": "pkg", "name": "jq", "source": { "kind": "aqua", "name": "jq" } } }
      }
    }"#;
    let state_dir = root.path().join("var/lib/fspec");
    fs::create_dir_all(&state_dir).unwrap();
    fs::write(state_dir.join("state.json"), seeded).unwrap();

    let out = fspec(root.path(), &["plan", "--host", "workstation"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(text.contains("~ pkg:fd  github:sharkdp/fd [source]"), "{text}");
    assert!(text.contains("- pkg:jq  aqua:jq"), "{text}");
    // The example's lock does not pin the engine, so the host keeps the fspec it runs.
    assert!(!text.contains("pkg:fspec") && !text.contains("/usr/local/bin/fspec"), "{text}");
    assert!(text.contains("10 to add, 1 to change, 1 to remove"), "{text}");
}

#[test]
fn unknown_host_fails() {
    let root = tempfile::tempdir().unwrap();
    let out = fspec(root.path(), &["plan", "--host", "nope"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("no host named `nope`"));
}

#[test]
fn a_mac_on_aurora_names_what_runs_under_fex_and_adds_what_that_needs() {
    let work = tempfile::tempdir().unwrap();
    let root = work.path().join("root");
    fs::create_dir_all(root.join("etc")).unwrap();
    let conf = "[aurora]\nSigLevel = Required DatabaseRequired\nServer = https://a\n[core]\nServer = https://c\n";
    fs::write(root.join("etc/pacman.conf"), conf).unwrap();
    let plan = |modules: &str, args: &[&str]| {
        let spec = format!(
            "hosts = [host(name = \"mac\", platform = \"aarch64-linux\", modules = [{modules}],\n\
             system = arch(hardware = \"aurora-silicon\", packages = [\"git\"]))]\n"
        );
        fs::write(work.path().join("spec.star"), spec).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_fspec"))
            .arg("--spec")
            .arg(work.path().join("spec.star"))
            .arg("--root")
            .arg(&root)
            .arg("--home")
            .arg(root.join("home/u"))
            .args(args)
            .args(["--host", "mac"])
            .output()
            .unwrap();
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        (out.status.success(), text(&out.stdout), text(&out.stderr))
    };
    let lock = |key: &str| {
        let lock = format!(
            "[[pkg]]\nname = \"nixfmt\"\nsource = \"github:NixOS/nixfmt\"\nversion = \"1.5.0\"\n\n\
             [pkg.{key}]\nurl = \"https://example/nixfmt\"\nhash = \"sha256-x\"\n"
        );
        let why = if key.ends_with("fex") { "elf = \"x86_64\"\nfex = \"nixfmt is x86_64\"\n" } else { "" };
        fs::write(work.path().join("fspec.lock"), lock + why).unwrap();
    };
    let nixfmt = "pkg(\"nixfmt\", source = github(\"NixOS/nixfmt\", asset = \"nixfmt\"))";

    lock("aarch64-linux-fex");
    let (ok, out, err) = plan(nixfmt, &["plan"]);
    assert!(ok, "{err}");
    assert!(out.contains("  fex pkg:nixfmt runs its x86_64 build: nixfmt is x86_64\n"), "{out}");
    assert!(out.contains("  fex needs aurora-userpages, fex-emu, mesa-aurora-fex-guest from the distro"), "{out}");

    let system = format!("{nixfmt}, service(\"fmt\", exec = \"/opt/fspec/current/bin/nixfmt\")");
    let (_, out, _) = plan(&system, &["plan"]);
    assert!(out.contains("  ? service:fmt is a system service"), "{out}");
    let (ok, _, err) = plan(&system, &["apply"]);
    assert!(!ok && err.contains("does not run the x86_64 build of nixfmt under FEX"), "{err}");

    lock("aarch64-linux");
    let (ok, out, err) = plan(nixfmt, &["plan"]);
    assert!(ok && !out.contains("fex"), "{out}{err}");

    // Apply stops on everything the plan lists.
    let both = "pkg(\"nixfmt\", source = github(\"NixOS/nixfmt\", asset = \"nixfmt\"), fex = True), \
                pkg(\"fd\", source = github(\"sharkdp/fd\"))";
    let (_, out, _) = plan(both, &["plan"]);
    let (ok, _, err) = plan(both, &["apply"]);
    for why in ["pkg:nixfmt has fex = True, which fspec.lock does not follow", "pkg fd is not in fspec.lock"] {
        assert!(out.contains(why) && !ok && err.contains(why), "{out}{err}");
    }
}

#[test]
fn facts_say_what_fspec_app_offers_a_store() {
    let root = tempfile::tempdir().unwrap();
    let out = fspec(root.path(), &["facts", "--json"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let facts: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(facts["app"], 1, "{facts}");
}
