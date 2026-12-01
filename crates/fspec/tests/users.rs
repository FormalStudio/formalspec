use std::fs;
use std::path::Path;
use std::process::Command;

const SPEC: &str = r#"
def dev(host):
    return [pkg("ripgrep"), file("~/.config/dev/who", content = host.user.name)]

def notes(host):
    return [service("notes", exec = "/usr/bin/true", user = True)]

def base(host):
    return [file("~/.base", content = "ana")]

hosts = [host(
    "mac",
    platform = "aarch64-darwin",
    users = [user("ana", admin = True, modules = [dev, notes]), user("ben", admin = True, modules = [dev]), user("kyan")],
    modules = [base],
)]
"#;

/// The plan the account whose home is `<root>/Users/<who>` would make, as `key` or `user key`.
fn plan(root: &Path, who: &str) -> Vec<String> {
    let out = Command::new(env!("CARGO_BIN_EXE_fspec"))
        .arg("--spec")
        .arg(root.join("spec/spec.star"))
        .arg("--root")
        .arg(root)
        .arg("--home")
        .arg(root.join("Users").join(who))
        .args(["plan", "--host", "mac", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let plan: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    plan["changes"].as_array().unwrap().iter().map(|c| c["key"].as_str().unwrap().to_string()).collect()
}

#[test]
fn the_first_user_plans_the_host_level_home_and_each_account_its_own_modules() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("spec")).unwrap();
    fs::write(root.path().join("spec/spec.star"), SPEC).unwrap();

    let ana = plan(root.path(), "ana");
    for key in ["file:~/.base", "file:~/.config/dev/who", "service:notes", "pkg:ripgrep", "user:ana", "user:ben"] {
        assert!(ana.contains(&key.to_string()), "{key}: {ana:?}");
    }
    let ben = plan(root.path(), "ben");
    assert!(ben.contains(&"file:~/.config/dev/who".to_string()) && !ben.contains(&"service:notes".to_string()));
    assert!(!ben.contains(&"file:~/.base".to_string()), "{ben:?}");
    assert_eq!(ben.iter().filter(|k| *k == "pkg:ripgrep").count(), 1);
    for who in ["kyan", "eve"] {
        let got = plan(root.path(), who);
        assert!(got.contains(&"pkg:ripgrep".to_string()), "{got:?}");
        assert!(!got.iter().any(|k| k.contains('~') || k == "service:notes"), "{who}: {got:?}");
    }
}
