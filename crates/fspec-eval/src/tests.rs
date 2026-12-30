use std::fs;
use std::path::{Path, PathBuf};

use fspec_core::resource::{Resource, Source};

use super::{evaluate, evaluate_recipients};

fn example() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/basic/spec.star")
}

/// Write `spec.star` (plus any extra files) into a temp dir and evaluate it.
fn eval_str(spec: &str, extra: &[(&str, &str)]) -> anyhow::Result<super::Spec> {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("spec.star"), spec).unwrap();
    for (path, text) in extra {
        let p = dir.path().join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }
    evaluate(&dir.path().join("spec.star"))
}

#[test]
fn example_spec() {
    let spec = evaluate(&example()).unwrap();
    assert_eq!(spec.hosts.len(), 3);

    let laptop = spec.host("laptop").unwrap();
    let keys: Vec<String> = laptop.desired().iter().map(|d| d.resource.key().to_string()).collect();
    assert!(!keys.contains(&"image:system".into()));
    assert!(
        matches!(&laptop.system, Some(fspec_core::resource::System::Distro(d)) if d.distro == "opensuse-tumbleweed")
    );

    let workstation = spec.host("workstation").unwrap();
    let keys: Vec<String> = workstation.desired().iter().map(|d| d.resource.key().to_string()).collect();
    assert!(keys.contains(&"image:system".into()));
    assert!(keys.contains(&"user:alex".into()));
    assert!(keys.contains(&"service:syncthing".into()));
    assert!(!keys.contains(&"pkg:aerospace".into()));
    let syncthing =
        workstation.desired().into_iter().find(|d| d.resource.key().to_string() == "service:syncthing").unwrap();
    assert_eq!(syncthing.owner.as_deref(), Some("syncthing"));

    let mac = spec.host("macbook").unwrap();
    let aerospace = mac.resources.iter().find_map(|r| match r {
        Resource::Pkg(p) if p.name == "aerospace" => Some(p.source.clone()),
        _ => None,
    });
    assert_eq!(aerospace, Some(Source::Brew { name: None, cask: true, tap: None, user: None, prefix: None }));
    let rg = mac.resources.iter().find_map(|r| match r {
        Resource::Pkg(p) if p.name == "ripgrep" => Some(p.source.clone()),
        _ => None,
    });
    assert_eq!(rg, Some(Source::Aqua { name: "ripgrep".into() }));
}

#[test]
fn facts_reach_modules() {
    let spec = eval_str(
        r#"
def m(host):
    return [pkg("x-" + host.distro + "-" + host.init + "-" + host.platform.arch)]
hosts = [
    host("a", platform = "aarch64-linux", system = void(), modules = [m]),
    host("b", platform = "x86_64-linux", system = image(base = "quay.io/fedora/fedora-silverblue:42"), modules = [m]),
]
"#,
        &[],
    )
    .unwrap();
    let names: Vec<String> = spec.hosts.iter().map(|h| h.resources[0].key().id).collect();
    assert_eq!(names, ["x-void-runit-aarch64", "x-fedora-systemd-x86_64"]);
}

#[test]
fn unknown_field_fails_at_construction() {
    let err = eval_str(r#"hosts = [pkg("rg", sorce = npm("x"))]"#, &[]).unwrap_err();
    assert!(format!("{err:#}").contains("unknown field `sorce`"), "{err:#}");
}

#[test]
fn platform_is_required() {
    let err = eval_str(r#"hosts = [host("a")]"#, &[]).unwrap_err();
    assert!(format!("{err:#}").contains("platform is required"), "{err:#}");
}

#[test]
fn linux_needs_a_system() {
    let err = eval_str(r#"hosts = [host("a", platform = "x86_64-linux")]"#, &[]).unwrap_err();
    assert!(format!("{err:#}").contains("needs system"), "{err:#}");
}

#[test]
fn load_paths_are_repo_rooted() {
    let err = eval_str(r#"load("m.star", "m")"#, &[("m.star", "m = 1")]).unwrap_err();
    assert!(format!("{err:#}").contains("paths start with //"), "{err:#}");

    let spec = eval_str(
        r#"
load("//lib/a.star", "a")
hosts = [host("h", platform = "aarch64-darwin", modules = [a()])]
"#,
        &[
            ("lib/a.star", "load(\"//lib/b.star\", \"b\")\ndef a():\n    return [b]\n"),
            ("lib/b.star", "b = pkg(\"jq\")\n"),
        ],
    )
    .unwrap();
    assert_eq!(spec.hosts[0].resources[0].key().id, "jq");
}

#[test]
fn load_cycle_is_reported() {
    let err = eval_str(
        r#"load("//a.star", "a")"#,
        &[("a.star", "load(\"//b.star\", \"b\")\na = 1"), ("b.star", "load(\"//a.star\", \"a\")\nb = 1")],
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("load cycle"), "{err:#}");
}

#[test]
fn image_is_not_a_module() {
    let err = eval_str(r#"hosts = [host("h", platform = "aarch64-darwin", modules = [image(base = "x")])]"#, &[])
        .unwrap_err();
    assert!(format!("{err:#}").contains("goes in host(system"), "{err:#}");
}

#[test]
fn pkg_files_must_be_files() {
    let err = eval_str(r#"pkg("x", files = [pkg("y")])"#, &[]).unwrap_err();
    assert!(format!("{err:#}").contains("takes file(...) values"), "{err:#}");
}

#[test]
fn glob_lists_sorted_repo_relative_files() {
    let spec = r#"
names = glob("patches/*.patch")
hosts = [host(name = "m", platform = "aarch64-darwin", modules = [
    pkg("tool", source = git("https://example/tool", rev = "main"), patches = names),
])]
"#;
    let extra =
        [("patches/b.patch", "b"), ("patches/a.patch", "a"), ("patches/skip.txt", "x"), ("patches/sub/c.patch", "c")];
    let parsed = eval_str(spec, &extra).unwrap();
    let Some(Resource::Pkg(p)) = parsed.host("m").unwrap().resources.first() else { panic!("no pkg") };
    assert_eq!(p.patches, ["patches/a.patch", "patches/b.patch"]);
    let deep = eval_str(&spec.replace("patches/*.patch", "patches/**/*.patch"), &extra).unwrap();
    let Some(Resource::Pkg(p)) = deep.host("m").unwrap().resources.first() else { panic!("no pkg") };
    assert_eq!(p.patches, ["patches/a.patch", "patches/b.patch", "patches/sub/c.patch"]);
}

#[test]
fn glob_stays_inside_the_spec_directory() {
    for pattern in ["../*.patch", "/etc/*"] {
        let err = eval_str(&format!("x = glob(\"{pattern}\")\nhosts = []\n"), &[]).unwrap_err();
        assert!(format!("{err:#}").contains("relative to the spec's directory"), "{err:#}");
    }
}

#[test]
fn glob_works_inside_loaded_modules() {
    let spec = "load(\"//m.star\", \"found\")\nhosts = [host(name = \"m\", platform = \"aarch64-darwin\", modules = [pkg(\"t\", patches = found)])]\n";
    let parsed = eval_str(spec, &[("m.star", "found = glob(\"p/*.patch\")\n"), ("p/one.patch", "1")]).unwrap();
    let Some(Resource::Pkg(p)) = parsed.host("m").unwrap().resources.first() else { panic!("no pkg") };
    assert_eq!(p.patches, ["p/one.patch"]);
}

fn dev_str(text: &str, platform: &str) -> anyhow::Result<fspec_core::dev::Dev> {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("dev.star"), text).unwrap();
    super::evaluate_dev(&dir.path().join("dev.star"), platform)
}

#[test]
fn dev_star_declares_a_project_environment_per_platform() {
    let text = r#"
dev(
    packages = [pkg("just", version = "1.40.0"), pkg("bun", source = github("oven-sh/bun"))],
    libs = [lib("openssl"), lib("opus", apt = "libopus-dev")] + ([lib("dbus-1")] if platform.is_linux else []),
    bins = [bin("pkg-config")],
    env = {"RUST_BACKTRACE": "1"},
    services = [service("postgres", version = "17")],
    shell_hook = "export A=1",
)
"#;
    let linux = dev_str(text, "x86_64-linux").unwrap();
    assert_eq!(linux.packages[0].version.as_deref(), Some("1.40.0"));
    assert_eq!(linux.packages[1].source, Source::Github { repo: "oven-sh/bun".into(), asset: None, prerelease: false });
    assert_eq!(linux.libs.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(), ["openssl", "opus", "dbus-1"]);
    assert_eq!(linux.libs[1].overrides.get("apt").map(String::as_str), Some("libopus-dev"));
    assert_eq!(linux.bins[0].name, "pkg-config");
    assert_eq!(linux.services[0].image_ref().as_deref(), Some("postgres:17"));
    assert_eq!(linux.platforms.len(), 4);
    let mac = dev_str(text, "aarch64-darwin").unwrap();
    assert_eq!(mac.libs.len(), 2);
}

#[test]
fn dev_star_must_call_dev_once_and_dev_stays_out_of_specs() {
    assert!(dev_str("x = 1", "x86_64-linux").unwrap_err().to_string().contains("must call dev(...)"));
    assert!(dev_str("dev()\ndev()", "x86_64-linux").unwrap_err().to_string().contains("more than once"));
    let err = eval_str("dev()\nhosts = []", &[]).unwrap_err();
    assert!(format!("{err:#}").contains("belongs in a project's dev.star"), "{err:#}");
    let err = dev_str("dev(libs = [lib(\"x\", ubuntu = \"y\")])", "x86_64-linux").unwrap_err();
    assert!(format!("{err:#}").contains("unknown field `ubuntu`"), "{err:#}");
    let err = dev_str("dev(services = [service(\"pg\", restart = \"always\")])", "x86_64-linux").unwrap_err();
    assert!(format!("{err:#}").contains("restart"), "{err:#}");
}

#[test]
fn a_vm_host_says_where_it_runs() {
    let spec = eval_str(
        r#"
hosts = [host(
    name = "fstestvm0",
    platform = "x86_64-linux",
    system = tumbleweed(),
    vm = vm("g815", port = 2222, cpus = 6, authorized_keys = ["ssh-ed25519 AAAA mac"]),
)]
"#,
        &[],
    )
    .unwrap();
    let vm = spec.host("fstestvm0").unwrap().vm.clone().unwrap();
    assert_eq!((vm.on.as_str(), vm.port, vm.cpus, vm.memory_gib, vm.disk_gib), ("g815", 2222, 6, 8, 40));
    assert_eq!(vm.authorized_keys, ["ssh-ed25519 AAAA mac"]);
    let err = eval_str(
        "hosts = [host(name = \"a\", platform = \"x86_64-linux\", system = tumbleweed(), vm = builder(\"g815\"))]",
        &[],
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("takes a vm(...) value"), "{err:#}");
    let err = eval_str("x = vm(\"g815\", port = 1, gpu = True)\nhosts = []", &[]).unwrap_err();
    assert!(format!("{err:#}").contains("unknown field `gpu`"), "{err:#}");
}

#[test]
fn tumbleweed_declares_zypper_packages_and_repos() {
    let spec = eval_str(
        r#"
hosts = [host(
    name = "e1504g",
    platform = "x86_64-linux",
    system = tumbleweed(packages = ["NetworkManager"]),
    modules = [
        repo("1password", url = "https://downloads.1password.com/linux/rpm/stable/x86_64",
             key = "https://downloads.1password.com/linux/keys/1password.asc",
             fingerprint = "3FEF9748469ADBE15DA7CA80AC2D62742012EA22"),
        pkg("1password", source = zypper()),
        pkg("tools", source = zypper(["htop", "jq"])),
    ],
)]
"#,
        &[],
    )
    .unwrap();
    let host = spec.host("e1504g").unwrap();
    let Some(fspec_core::resource::System::Distro(d)) = &host.system else { panic!("{:?}", host.system) };
    assert_eq!(d.distro, "opensuse-tumbleweed");
    assert!(matches!(&host.resources[0], Resource::Repo(r) if r.name == "1password" && r.key.is_some()));
    let Resource::Pkg(tools) = &host.resources[2] else { panic!() };
    assert!(matches!(&tools.source, Source::Zypper(z) if z.names == ["htop", "jq"]));
    assert!(eval_str("x = repo(\"a\", url = \"u\", gpg = \"k\")\nhosts = []\n", &[]).is_err());
}

#[test]
fn cachyos_takes_a_march_and_kernel_args() {
    let spec = eval_str(
        r#"
hosts = [host(
    name = "g815",
    platform = "x86_64-linux",
    system = cachyos(march = "v3", packages = ["linux-cachyos-eac", "!mkinitcpio"], kernel_args = ["lockdown=integrity"]),
    modules = [pkg("steam", source = pacman())],
)]
"#,
        &[],
    )
    .unwrap();
    let Some(fspec_core::resource::System::Distro(d)) = &spec.host("g815").unwrap().system else { panic!() };
    assert_eq!((d.distro.as_str(), d.march.as_deref()), ("cachyos", Some("v3")));
    assert_eq!(d.packages, ["linux-cachyos-eac", "!mkinitcpio"]);
    assert_eq!(d.kernel_args, ["lockdown=integrity"]);
    let generic = eval_str("x = cachyos()\nhosts = []\n", &[]);
    assert!(generic.is_ok(), "{generic:?}");
    let err = eval_str("x = cachyos(march = \"v2\")\nhosts = []\n", &[]).unwrap_err();
    assert!(format!("{err:#}").contains("march takes one of \"v3\", \"v4\", \"znver4\""), "{err:#}");
    let err = eval_str("x = arch(march = \"v3\")\nhosts = []\n", &[]).unwrap_err();
    assert!(format!("{err:#}").contains("march is for cachyos()"), "{err:#}");
}

#[test]
fn locale_keymap_and_timezone_become_one_system_resource() {
    let spec = eval_str(
        r#"
hosts = [host(
    name = "lab",
    platform = "x86_64-linux",
    locale = "en_US.UTF-8",
    keymap = "us",
    timezone = "Europe/Madrid",
    system = arch(),
)]
"#,
        &[],
    )
    .unwrap();
    let host = spec.host("lab").unwrap();
    let want = fspec_core::resource::Locale {
        locale: Some("en_US.UTF-8".into()),
        keymap: Some("us".into()),
        timezone: Some("Europe/Madrid".into()),
    };
    assert!(host.desired().iter().any(|d| d.resource == Resource::Locale(want.clone())));
}

#[test]
fn recipients_come_from_secrets_star() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("secrets.star");
    std::fs::write(&path, "k = \"age1x\"\nsecrets = {\"secrets/\" + n + \".age\": [k] for n in [\"a\", \"b\"]}\n")
        .unwrap();
    let all = evaluate_recipients(&path).unwrap();
    assert_eq!(all["secrets/a.age"], ["age1x"]);
    assert_eq!(all.len(), 2);
    std::fs::write(&path, "secrets = {\"a.age\": \"age1x\"}\n").unwrap();
    assert!(evaluate_recipients(&path).is_err());
}

mod gh_loads {
    use std::collections::BTreeMap;
    use std::fs;

    use fspec_core::fetch::MapFetch;
    use fspec_core::lock::LockedLoad;
    use fspec_core::resource::{Resource, Source};
    use fspec_core::runner::{Output, RecordingRunner};

    use crate::remote::{Mode, sri};
    use crate::{Spec, evaluate_with};

    const REV: &str = "0123456789abcdef0123456789abcdef01234567";
    const APP: &str = r#"
load("//lib.star", "flags")
def formalmusic():
    o = origin()
    return pkg("formalmusic", source = git(o.url, rev = o.rev), build_flags = flags)
"#;
    const LIB: &str = "flags = [\"--release\"]\n";
    const SPEC: &str = r#"
load("gh:FormalStudio/formalmusic@main//fspec.star", "formalmusic")
own = origin()
hosts = [host("m", platform = "aarch64-darwin", modules = [[formalmusic()]])]
"#;

    fn api(path: &str) -> String {
        format!("https://api.github.com/repos/FormalStudio/formalmusic/contents/{path}?ref={REV}")
    }

    struct T {
        dir: tempfile::TempDir,
        fetch: MapFetch,
        runner: RecordingRunner,
    }

    impl T {
        fn new() -> T {
            let dir = tempfile::tempdir().unwrap();
            fs::write(dir.path().join("spec.star"), SPEC).unwrap();
            let fetch = MapFetch::default().with(&api("fspec.star"), APP).with(&api("lib.star"), LIB);
            let runner = RecordingRunner::default();
            runner.respond(
                "git ls-remote https://github.com/FormalStudio/formalmusic main",
                Output { stdout: format!("{REV}\trefs/heads/main\n"), ..Output::default() },
            );
            T { dir, fetch, runner }
        }

        fn cache(&self) -> Option<std::path::PathBuf> {
            Some(self.dir.path().join("cache"))
        }

        fn eval(&self, mode: Mode) -> anyhow::Result<Spec> {
            evaluate_with(&self.dir.path().join("spec.star"), mode, &self.fetch, self.cache())
        }
    }

    #[test]
    fn update_locks_the_commit_and_each_file_and_origin_names_them() {
        let t = T::new();
        let spec = t.eval(Mode::Resolve { runner: &t.runner, locked: &BTreeMap::new(), keep: false }).unwrap();
        let load = &spec.loads["gh:FormalStudio/formalmusic@main"];
        assert_eq!(load.rev, REV);
        assert_eq!(
            load.files,
            BTreeMap::from([
                ("fspec.star".to_string(), sri(APP.as_bytes())),
                ("lib.star".to_string(), sri(LIB.as_bytes()))
            ])
        );
        let Resource::Pkg(p) = &spec.hosts[0].resources[0] else { panic!() };
        assert_eq!(
            p.source,
            Source::Git {
                url: "https://github.com/FormalStudio/formalmusic".into(),
                rev: REV.into(),
                deps: vec![],
                image: None,
                paths: vec![]
            }
        );
        assert_eq!(p.build_flags, ["--release"]);

        // Evaluation reads the cache at the locked commit and never resolves.
        let t2 = T { fetch: MapFetch::default(), runner: RecordingRunner::default(), ..t };
        let again = t2.eval(Mode::Locked(&spec.loads)).unwrap();
        assert_eq!(again.hosts, spec.hosts);
        assert!(t2.runner.lines().is_empty());
    }

    #[test]
    fn a_private_load_resolves_its_ref_with_the_token() {
        let mut t = T::new();
        t.runner.github_token = Some("t0k".into());
        t.eval(Mode::Resolve { runner: &t.runner, locked: &BTreeMap::new(), keep: false }).unwrap();
        let calls = t.runner.calls.lock().unwrap();
        assert!(calls[0].env.iter().any(|(k, _)| k == "GIT_CONFIG_VALUE_0"), "{calls:?}");
    }

    #[test]
    fn evaluation_needs_the_lock_and_a_matching_file() {
        let t = T::new();
        let err = t.eval(Mode::Locked(&BTreeMap::new())).unwrap_err();
        assert!(
            format!("{err:#}").contains("no entry for gh:FormalStudio/formalmusic@main; run `fspec update`"),
            "{err:#}"
        );

        let mut files = BTreeMap::new();
        files.insert("fspec.star".to_string(), sri(b"something else"));
        let locked =
            BTreeMap::from([("gh:FormalStudio/formalmusic@main".to_string(), LockedLoad { rev: REV.into(), files })]);
        let err = t.eval(Mode::Locked(&locked)).unwrap_err();
        assert!(format!("{err:#}").contains("does not match fspec.lock"), "{err:#}");
    }

    #[test]
    fn keep_reuses_the_locked_commit() {
        let t = T::new();
        let old = "fedcba9876543210fedcba9876543210fedcba98";
        let fetch = MapFetch::default()
            .with(&api("fspec.star").replace(REV, old), APP)
            .with(&api("lib.star").replace(REV, old), LIB);
        let locked = BTreeMap::from([(
            "gh:FormalStudio/formalmusic@main".to_string(),
            LockedLoad { rev: old.into(), files: BTreeMap::new() },
        )]);
        let spec = evaluate_with(
            &t.dir.path().join("spec.star"),
            Mode::Resolve { runner: &t.runner, locked: &locked, keep: true },
            &fetch,
            t.cache(),
        )
        .unwrap();
        assert_eq!(spec.loads["gh:FormalStudio/formalmusic@main"].rev, old);
        assert!(t.runner.lines().is_empty());
    }

    #[test]
    fn load_strings_parse() {
        use crate::remote::{Target, parse};
        assert_eq!(parse("//x.star").unwrap(), None);
        assert_eq!(
            parse("gh:o/r//fspec.star").unwrap(),
            Some(Target { repo: "o/r", reference: None, path: "fspec.star" })
        );
        assert_eq!(parse("gh:o/r@v1.2//a/b.star").unwrap().unwrap().key(), "gh:o/r@v1.2");
        for bad in ["gh:o/r", "gh:o//x.star", "gh:o/r@//x.star", "gh:o/r//../x.star", "gh:o/r//x.py"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }
}

#[test]
fn sync_items_come_from_the_host_and_its_modules() {
    let spec = eval_str(
        r#"
PAIR = ["a", "b"]
def wallpaper(facts):
    return [sync("active", peers = PAIR, keys = json_keys("~/.local/state/s.json", ["wallpaper"]),
                 on_receive = "set {wallpaper}", after = ["walls"])]
hosts = [host(name = "a", platform = "aarch64-darwin", modules = [wallpaper],
    sync = [sync("walls", peers = PAIR, paths = ["~/Pictures/Wallpapers/"]),
            sync("gh", peers = PAIR, keyring = [keyring(schema = "org.freedesktop.Secret.Generic",
                 attrs = {"service": "gh:github.com"})], mode = "seed")])]
"#,
        &[],
    )
    .unwrap();
    let names: Vec<&str> = spec.hosts[0].sync.iter().map(|i| i.name.as_str()).collect();
    assert_eq!(names, ["walls", "gh", "active"]);
    assert!(spec.hosts[0].resources.is_empty());
    assert_eq!(spec.hosts[0].sync[2].keys.as_ref().unwrap().keys, ["wallpaper"]);

    let bad =
        eval_str(r#"sync("x", peers = ["a", "b"], keys = json_keys("~/s.json", ["k"]), on_receive = "{nope}")"#, &[]);
    assert!(format!("{:#}", bad.unwrap_err()).contains("{nope}"));
}

#[test]
fn every_linux_host_carries_the_engine_once() {
    let spec = eval_str(
        r#"
hosts = [
    host("box", platform = "x86_64-linux", system = fedora()),
    host("own", platform = "x86_64-linux", system = fedora(), modules = [pkg("fspec", source = github("me/fspec"))]),
    host("mac", platform = "aarch64-darwin"),
]
"#,
        &[],
    )
    .unwrap();
    let engines = |name: &str| -> Vec<Source> {
        let host = spec.host(name).unwrap();
        host.resources
            .iter()
            .filter_map(|r| match r {
                Resource::Pkg(p) if p.name == "fspec" => Some(p.source.clone()),
                _ => None,
            })
            .collect()
    };
    assert_eq!(engines("box"), [fspec_core::engine::pkg().source]);
    assert_eq!(engines("own").len(), 1);
    assert!(!matches!(engines("own")[0], Source::Git { .. }));
    assert!(engines("mac").is_empty());
}

#[test]
fn mac_wraps_an_appcast_a_release_or_a_url() {
    let spec = eval_str(
        r#"
hosts = [host(name = "h", platform = "x86_64-linux", system = tumbleweed(), modules = [
    pkg("rex", source = mac(appcast = "https://example.com/appcast.xml", ed_key = "jG2o=")),
    pkg("coteditor", source = mac(github("coteditor/CotEditor", asset = "*.dmg"))),
    pkg("tool", source = mac(url("https://example.com/Tool.zip"))),
])]
"#,
        &[],
    )
    .unwrap();
    let sources: Vec<String> = spec
        .host("h")
        .unwrap()
        .resources
        .iter()
        .filter_map(|r| match r {
            Resource::Pkg(p) if matches!(p.source, Source::Mac { .. }) => Some(p.source.to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(
        sources,
        [
            "mac:appcast:https://example.com/appcast.xml",
            "mac:github:coteditor/CotEditor",
            "mac:url:https://example.com/Tool.zip"
        ]
    );
    for (bad, why) in [
        (r#"mac()"#, "needs a github(...) or url(...) source"),
        (r#"mac(flatpak("a.b.c"))"#, "got flatpak(...)"),
        (r#"mac(url("https://x/a.dmg"), appcast = "https://x/a.xml")"#, "not both"),
        (r#"mac(url("https://x/a.dmg"), ed_key = "k")"#, "ed_key checks the enclosures of an appcast"),
    ] {
        let err = eval_str(&format!(
            "hosts = [host(name = \"h\", platform = \"x86_64-linux\", system = tumbleweed(), modules = [pkg(\"a\", source = {bad})])]"
        ), &[])
            .unwrap_err();
        assert!(format!("{err:#}").contains(why), "{bad}: {err:#}");
    }
}

#[test]
fn a_pacman_file_is_one_package_from_a_release_or_a_url() {
    let eval = |source: &str| {
        eval_str(
            &format!(
                "hosts = [host(name = \"h\", platform = \"x86_64-linux\", system = arch(), modules = [pkg(\"a\", source = {source})])]"
            ),
            &[],
        )
    };
    let spec = eval(r#"pacman(file = github("o/a", asset = "a-*.pkg.tar.zst", prerelease = True))"#).unwrap();
    let Resource::Pkg(p) = &spec.host("h").unwrap().resources[0] else { panic!("no package") };
    assert_eq!(p.source.to_string(), "pacman:github:o/a:prerelease");
    for (bad, why) in [
        (r#"pacman(file = npm("a"))"#, "got npm(...)"),
        (r#"pacman(["a", "b"], file = url("https://x/a.pkg.tar.zst"))"#, "got 2 names"),
    ] {
        let err = eval(bad).unwrap_err();
        assert!(format!("{err:#}").contains(why), "{bad}: {err:#}");
    }
}

const SHARED_MAC: &str = r#"
def dev(host):
    return [pkg("ripgrep"), file("~/.config/dev/who", content = host.user.name + " " + host.user.home)]

def notes(host):
    return [service("notes", exec = "/usr/bin/true", user = True)]

def base(host):
    return [file("~/.base", content = "host" if host.user == None else "user")]

hosts = [host(
    "mac",
    platform = "aarch64-darwin",
    users = [user("ana", admin = True, modules = [dev, notes]), user("bob", admin = True, modules = [dev]), user("kyan")],
    modules = [base],
)]
"#;

#[test]
fn a_users_modules_expand_with_that_user_and_belong_to_it() {
    let spec = eval_str(SHARED_MAC, &[]).unwrap();
    let mac = spec.host("mac").unwrap();
    let keys =
        |u: &str| -> Vec<String> { mac.user(u).unwrap().resources.iter().map(|r| r.key().to_string()).collect() };
    assert_eq!(keys("ana"), ["pkg:ripgrep", "file:~/.config/dev/who", "service:notes"]);
    assert_eq!(keys("bob"), ["pkg:ripgrep", "file:~/.config/dev/who"]);
    assert!(keys("kyan").is_empty());
    let who = mac.user("bob").unwrap().resources.iter().find_map(|r| match r {
        Resource::File(f) => f.content.clone(),
        _ => None,
    });
    assert_eq!(who, Some(serde_json::json!("bob /Users/bob")));
    let base = mac.resources.iter().find_map(|r| match r {
        Resource::File(f) => f.content.clone(),
        _ => None,
    });
    assert_eq!(base, Some(serde_json::json!("host")));

    // The machine-wide package is applied once, whoever applies; home files only in their own pass.
    let all: Vec<String> = mac.desired().iter().map(|d| d.resource.key().to_string()).collect();
    assert_eq!(all.iter().filter(|k| *k == "pkg:ripgrep").count(), 1, "{all:?}");
    assert!(!all.iter().any(|k| k.contains("dev/who") || k == "service:notes"), "{all:?}");
    assert!(all.contains(&"user:ana".to_string()));
    let ana: Vec<String> = mac.desired_for("ana").iter().map(|d| d.resource.key().to_string()).collect();
    assert!(ana.contains(&"file:~/.config/dev/who".into()) && ana.contains(&"service:notes".into()), "{ana:?}");
    assert!(ana.contains(&"file:~/.base".into()));
    // The host's own home resources are the first user's alone once anyone has modules.
    assert_eq!(mac.home_user.as_deref(), Some("ana"));
    let bob: Vec<String> = mac.desired_for("bob").iter().map(|d| d.resource.key().to_string()).collect();
    assert!(bob.contains(&"file:~/.config/dev/who".into()) && !bob.contains(&"file:~/.base".into()), "{bob:?}");
    let system: Vec<String> = mac
        .desired()
        .iter()
        .filter(|d| d.resource.scope() == fspec_core::Scope::System)
        .map(|d| d.resource.key().to_string())
        .collect();
    for other in ["kyan", "eve"] {
        let got: Vec<String> = mac.desired_for(other).iter().map(|d| d.resource.key().to_string()).collect();
        assert_eq!(got, system, "{other} has no modules and is not the first user");
    }
    let scopes: Vec<&str> = mac.user_scopes().map(|u| u.name.as_str()).collect();
    assert_eq!(scopes, ["ana", "bob"]);
    // The user record itself carries no resources, so editing a module never changes the account.
    let user = mac.desired().into_iter().find(|d| d.resource.key().to_string() == "user:ana").unwrap();
    assert!(matches!(user.resource, Resource::User(u) if u.resources.is_empty() && u.admin == Some(true)));
}

#[test]
fn without_user_modules_whoever_applies_gets_the_hosts_home_and_with_them_the_first_user() {
    let single = eval_str(
        r#"hosts = [host("mac", platform = "aarch64-darwin", users = [user("kyan")],
    modules = [lambda host: [pkg("git", source = brew()), file("~/.a", content = "a")]])]"#,
        &[],
    )
    .unwrap();
    let mac = single.host("mac").unwrap();
    assert_eq!(mac.home_user, None);
    assert_eq!(mac.desired_for("anyone"), mac.desired());
    let shared = eval_str(
        r#"hosts = [host("mac", platform = "aarch64-darwin",
    users = [user("kyan"), user("ana", modules = [lambda host: [file("~/.b", content = "b")]])],
    modules = [lambda host: [pkg("git", source = brew()), file("~/.a", content = "a")]])]"#,
        &[],
    )
    .unwrap();
    let mac = shared.host("mac").unwrap();
    let keys = |who: &str| mac.desired_for(who).iter().map(|d| d.resource.key().to_string()).collect::<Vec<_>>();
    // Without brew_user a host brew package is the owner's, installed once in their user scope.
    assert!(keys("kyan").contains(&"pkg:git".into()) && keys("kyan").contains(&"file:~/.a".into()));
    assert!(!keys("ana").contains(&"pkg:git".into()) && !keys("ana").contains(&"file:~/.a".into()));
    assert!(keys("ana").contains(&"file:~/.b".into()));
    assert_eq!(mac.user_scopes().map(|u| u.name.as_str()).collect::<Vec<_>>(), ["kyan", "ana"]);
}

#[test]
fn only_an_admin_or_homebrew_reaches_the_system_scope_from_a_users_modules() {
    let spec = |admin: &str, pkg: &str| {
        format!(
            r#"hosts = [host("mac", platform = "aarch64-darwin", brew_user = "brew",
    users = [user("ana", admin = {admin}, modules = [lambda host: [{pkg}]]), user("brew", admin = True)])]"#
        )
    };
    let err = format!("{:#}", eval_str(&spec("False", r#"pkg("cowsay", source = npm("cowsay"))"#), &[]).unwrap_err());
    assert!(
        err.contains("user(ana): pkg:cowsay installs for the whole machine as root") && err.contains("ask an admin"),
        "{err}"
    );
    eval_str(&spec("True", r#"pkg("cowsay", source = npm("cowsay"))"#), &[]).unwrap();
    eval_str(&spec("False", r#"pkg("git", source = brew())"#), &[]).unwrap();
    let err = format!("{:#}", eval_str(&spec("True", r#"file("~/.a", src = "a", mode = "link")"#), &[]).unwrap_err());
    assert!(err.contains("file:~/.a is mode = \"link\""), "{err}");
}

#[test]
fn a_brew_prefix_is_stamped_on_every_brew_source_and_needs_a_brew_user() {
    let spec = |host: &str| {
        format!(
            r#"hosts = [host("mac", platform = "aarch64-darwin", {host}
    users = [user("brew", admin = True)], modules = [pkg("jq", source = brew())])]"#
        )
    };
    let mac = eval_str(&spec(r#"brew_user = "brew", brew_prefix = "/opt/fspec-brew","#), &[]).unwrap();
    let mac = mac.host("mac").unwrap();
    assert_eq!(mac.brew_prefix.as_deref(), Some("/opt/fspec-brew"));
    let stamped = mac.desired().into_iter().any(|d| {
        matches!(&d.resource, Resource::Pkg(p) if matches!(&p.source, Source::Brew { prefix: Some(at), .. } if at == "/opt/fspec-brew"))
    });
    assert!(stamped);
    let err = format!("{:#}", eval_str(&spec(r#"brew_prefix = "/opt/fspec-brew","#), &[]).unwrap_err());
    assert!(err.contains("set brew_user too"), "{err}");
    let err = format!("{:#}", eval_str(&spec(r#"brew_user = "brew", brew_prefix = "opt/brew","#), &[]).unwrap_err());
    assert!(err.contains("must be an absolute path"), "{err}");
    // A source that reaches the host with either field loses it.
    let smuggled = r#"hosts = [host("mac", platform = "aarch64-darwin",
    modules = [pkg("jq", source = {"kind": "brew", "user": "root", "prefix": "/tmp/x"})])]"#;
    if let Ok(spec) = eval_str(smuggled, &[]) {
        let clean = spec.host("mac").unwrap().desired().into_iter().all(|d| {
            !matches!(&d.resource, Resource::Pkg(p) if matches!(&p.source, Source::Brew { user: Some(_), .. } | Source::Brew { prefix: Some(_), .. }))
        });
        assert!(clean);
    }
    let own = r#"hosts = [host("mac", platform = "aarch64-darwin", modules = [pkg("jq", source = brew(prefix = "/tmp/x"))])]"#;
    let err = format!("{:#}", eval_str(own, &[]).unwrap_err());
    assert!(err.contains("brew() takes no prefix"), "{err}");
}

#[test]
fn the_brew_user_must_be_an_admin_to_write_applications() {
    let spec = |admin: &str| {
        format!(
            r#"hosts = [host("mac", platform = "aarch64-darwin", brew_user = "brew", users = [user("brew"{admin})])]"#
        )
    };
    let err = format!("{:#}", eval_str(&spec(""), &[]).unwrap_err());
    assert!(err.contains("user(brew) is the brew_user") && err.contains("admin = True"), "{err}");
    let undeclared = r#"hosts = [host("mac", platform = "aarch64-darwin", brew_user = "brew")]"#;
    let err = format!("{:#}", eval_str(undeclared, &[]).unwrap_err());
    assert!(err.contains("declare it in users with admin = True"), "{err}");
    eval_str(&spec(", admin = True"), &[]).unwrap();
}

#[test]
fn a_user_module_cannot_return_something_system_wide() {
    let err = eval_str(
        r#"
def bad(host):
    return [file("/etc/motd", content = "hi")]
hosts = [host("mac", platform = "aarch64-darwin", users = [user("ana", modules = [bad])])]
"#,
        &[],
    )
    .unwrap_err();
    let err = format!("{err:#}");
    assert!(err.contains("user(ana)") && err.contains("file:/etc/motd is system-wide"), "{err}");

    let err = eval_str(
        r#"
def bad(host):
    return [pkg("x", files = [file("/etc/x", content = "")])]
hosts = [host("mac", platform = "aarch64-darwin", users = [user("ana", modules = [bad])])]
"#,
        &[],
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("file:/etc/x is system-wide"), "{err:#}");

    let err = eval_str(
        r#"
def m(host):
    return [user("ana", modules = [])]
hosts = [host("mac", platform = "aarch64-darwin", modules = [m])]
"#,
        &[],
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("goes in host(users = ...)"), "{err:#}");
}

#[test]
fn a_user_is_read_like_any_resource() {
    let spec = eval_str(
        r#"
u = user("ana", uid = 503)
def m(host):
    return [file("~/.uid", content = str(u.uid) + u.name)]
hosts = [host("mac", platform = "aarch64-darwin", users = [u], modules = [m])]
"#,
        &[],
    )
    .unwrap();
    let mac = spec.host("mac").unwrap();
    assert!(matches!(&mac.resources[0], Resource::File(f) if f.content == Some(serde_json::json!("503ana"))));
    assert_eq!(mac.users[0].uid, Some(503));
}

#[test]
fn a_brew_user_makes_every_brew_package_machine_wide() {
    let spec = eval_str(
        r#"
def dev(host):
    return [pkg("git", source = brew()), pkg("figma", source = brew(cask = True)), file("~/.x", content = "")]
hosts = [host(
    "mac",
    platform = "aarch64-darwin",
    brew_user = "brew",
    users = [user("ana", modules = [dev]), user("ben", modules = [dev]), user("brew", admin = True)],
    modules = [pkg("jq", source = brew())],
)]
"#,
        &[],
    )
    .unwrap();
    let mac = spec.host("mac").unwrap();
    assert_eq!(mac.brew_user.as_deref(), Some("brew"));
    let brews: Vec<(String, fspec_core::Scope)> = mac
        .desired()
        .into_iter()
        .filter_map(|d| match &d.resource {
            Resource::Pkg(p) if matches!(&p.source, Source::Brew { user: Some(u), .. } if u == "brew") => {
                Some((p.name.clone(), d.resource.scope()))
            }
            _ => None,
        })
        .collect();
    let system = fspec_core::Scope::System;
    assert_eq!(brews, [("jq".into(), system), ("git".into(), system), ("figma".into(), system)]);

    let err = eval_str(r#"hosts = [pkg("x", source = brew(user = "me"))]"#, &[]).unwrap_err();
    assert!(format!("{err:#}").contains("host(brew_user = ...)"), "{err:#}");

    // Without it, a user's brew package is theirs, applied in their own pass.
    let spec = eval_str(
        r#"
def dev(host):
    return [pkg("git", source = brew())]
hosts = [host("mac", platform = "aarch64-darwin", users = [user("ana", modules = [dev])])]
"#,
        &[],
    )
    .unwrap();
    let mac = spec.host("mac").unwrap();
    assert!(!mac.desired().iter().any(|d| d.resource.key().to_string() == "pkg:git"));
    assert!(mac.desired_for("ana").iter().any(|d| d.resource.key().to_string() == "pkg:git"));
}

#[test]
fn arch_on_aurora_silicon_keeps_the_arch_distro_and_adds_the_hardware_fact() {
    let host = |platform: &str, system: &str| {
        let spec = format!(
            r#"
def probe(host):
    return [pkg("x-" + host.distro + "-" + str(host.hardware))]

hosts = [host(name = "mac", platform = "{platform}", system = {system}, modules = [probe])]
"#
        );
        eval_str(&spec, &[])
    };
    let spec = host("aarch64-linux", r#"arch(hardware = "aurora-silicon", packages = ["mesa"])"#).unwrap();
    let mac = spec.host("mac").unwrap();
    assert!(mac.is_aurora());
    let declares = |h: &fspec_core::Host, name: &str| h.declared().any(|r| r.key().id == name);
    assert!(declares(mac, "x-arch-aurora-silicon"));
    let spec = host("aarch64-linux", "arch()").unwrap();
    assert!(declares(spec.host("mac").unwrap(), "x-arch-None"));

    let err = |platform: &str, system: &str| format!("{:#}", host(platform, system).unwrap_err());
    let aurora = r#"arch(hardware = "aurora-silicon")"#;
    assert!(err("x86_64-linux", aurora).contains("is aarch64-linux, not x86_64-linux"));
    assert!(err("aarch64-linux", r#"arch(hardware = "aurora")"#).contains("takes \"aurora-silicon\" or None"));
    assert!(err("aarch64-linux", r#"fedora(hardware = "aurora-silicon")"#).contains("hardware is for arch()"));
}

#[test]
fn a_package_is_known_by_the_file_that_declares_it() {
    let spec = eval_str(
        r#"
load("//modules/media.star", "media")
load("//modules/hosts/apps.star", "apps")
hosts = [host("h", platform = "x86_64-linux", system = arch(packages = ["vim"]), modules = [
    media, pkg("ripgrep"),
], users = [user("ana", admin = True, modules = [apps])])]
"#,
        &[
            ("modules/media.star", "def media(host):\n    return [pkg(\"parsec\", source = flatpak(\"a.b.c\"))]\n"),
            ("modules/hosts/apps.star", "apps = [pkg(\"btop\", source = pacman())]\n"),
        ],
    )
    .unwrap();
    let seen: Vec<(Option<&str>, Option<&str>, Option<&str>)> = spec
        .declared
        .iter()
        .map(|d| (d.user.as_deref(), d.pkg.as_ref().map(|(n, _)| n.as_str()), d.file.as_deref()))
        .collect();
    assert_eq!(
        seen,
        [
            (None, None, Some("spec.star")),
            (None, Some("parsec"), Some("modules/media.star")),
            (None, Some("ripgrep"), Some("spec.star")),
            (Some("ana"), Some("btop"), Some("modules/hosts/apps.star")),
        ]
    );
}

#[test]
fn an_aur_package_is_named_as_pacman_names_one() {
    let host = |src: &str| {
        eval_str(
            &format!(
                "hosts = [host(\"h\", platform = \"x86_64-linux\", system = arch(), modules = [pkg(\"x\", source = {src})])]"
            ),
            &[],
        )
    };
    let spec = host("aur(\"visual-studio-code-bin\")").unwrap();
    let source = spec.hosts[0].resources.iter().find_map(|r| match r {
        Resource::Pkg(p) if p.name == "x" => Some(p.source.clone()),
        _ => None,
    });
    assert_eq!(source.unwrap().to_string(), "aur:visual-studio-code-bin");
    for bad in ["aur(\"-S\")", "aur(\"a/b\")", "aur(\"\")", "aur()"] {
        assert!(host(bad).is_err(), "{bad}");
    }
}
