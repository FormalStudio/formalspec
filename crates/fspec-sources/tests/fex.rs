//! Which build of a package an Aurora Silicon host locks.

use std::io::Write;
use std::sync::Mutex;

use anyhow::{Result, anyhow};
use fspec_core::facts::Facts;
use fspec_core::fetch::{Fetch, HttpError, MapFetch};
use fspec_core::fex::{ARM_KEY, KEY};
use fspec_core::lock::{Lock, LockedPkg};
use fspec_core::resource::Host;
use fspec_core::runner::RecordingRunner;
use fspec_sources::Cx;
use fspec_sources::update::{Update, update};
use serde_json::{Value, json};

const ARM: &str = "aarch64-linux";

/// The web: `down` answers 403 instead, and every GET is counted.
#[derive(Default)]
struct Web {
    map: MapFetch,
    down: Vec<String>,
    asked: Mutex<Vec<String>>,
}

impl Fetch for Web {
    fn get(&self, url: &str) -> Result<Vec<u8>> {
        if url.contains("aurora-silicon/alarm-aurora") {
            return Ok(publication(url));
        }
        self.asked.lock().unwrap().push(url.into());
        if self.down.iter().any(|d| d == url) {
            return Err(anyhow!(HttpError { url: url.into(), status: 403, rate_limited: None, anonymous: false }));
        }
        self.map.get(url)
    }
}

impl Web {
    fn with(mut self, url: &str, body: impl Into<Vec<u8>>) -> Web {
        self.map = self.map.with(url, body);
        self
    }

    /// The latest release of `repo`, also under its tag, and its assets.
    fn release(mut self, repo: &str, tag: &str, assets: &[(&str, Vec<u8>)]) -> Web {
        let url = |name: &str| format!("https://github.com/{repo}/releases/download/{tag}/{name}");
        let list: Vec<Value> = assets.iter().map(|(n, _)| json!({"name": n, "browser_download_url": url(n)})).collect();
        let body = json!({"tag_name": tag, "published_at": "2025-09-01T00:00:00Z", "assets": list}).to_string();
        for at in ["latest".to_string(), format!("tags/{tag}")] {
            self = self.with(&format!("https://api.github.com/repos/{repo}/releases/{at}"), body.clone());
        }
        assets.iter().fold(self, |w, (n, b)| w.with(&url(n), b.clone()))
    }

    fn asked_for(&self, part: &str) -> usize {
        self.asked.lock().unwrap().iter().filter(|u| u.contains(part)).count()
    }
}

/// The one publication an update pins the Aurora host to.
fn publication(url: &str) -> Vec<u8> {
    match url {
        u if u.ends_with(".db") => tgz(&[("linux-aurora-7.3-1/desc", b"", 0o644)]),
        u if u.ends_with("&page=1") => {
            json!([{"tag_name": "testing-20261221.8", "published_at": "2025-09-01T00:00:00Z"}]).to_string().into()
        }
        _ => b"[]".to_vec(),
    }
}

fn elf(machine: u16) -> Vec<u8> {
    let mut e = b"\x7fELF\x02\x01\x01".to_vec();
    e.resize(18, 0);
    e.extend(machine.to_le_bytes());
    e.resize(64, 0);
    e
}

fn x86() -> Vec<u8> {
    elf(62)
}

fn arm() -> Vec<u8> {
    elf(183)
}

fn tar(files: &[(&str, &[u8], u32)]) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    for (path, body, mode) in files {
        let mut h = tar::Header::new_gnu();
        h.set_size(body.len() as u64);
        h.set_mode(*mode);
        tar.append_data(&mut h, path, *body).unwrap();
    }
    tar.into_inner().unwrap()
}

fn tgz(files: &[(&str, &[u8], u32)]) -> Vec<u8> {
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&tar(files)).unwrap();
    gz.finish().unwrap()
}

fn host(name: &str, platform: &str, pkgs: &[Value]) -> Host {
    let resources: Vec<Value> = pkgs.iter().cloned().map(|mut p| (p["kind"] = "pkg".into(), p).1).collect();
    let mut h = json!({"name": name, "platform": platform, "resources": resources});
    if name == "mac" {
        h["system"] = json!({"kind": "distro", "distro": "arch", "init": "systemd", "hardware": "aurora-silicon"});
    }
    serde_json::from_value(h).unwrap()
}

fn github(name: &str, repo: &str, asset: Option<&str>) -> Value {
    json!({"name": name, "source": {"kind": "github", "repo": repo, "asset": asset}})
}

fn url(name: &str, url: &str) -> Value {
    json!({"name": name, "source": {"kind": "url", "url": url}})
}

fn run(hosts: &[Host], old: &Lock, web: &Web) -> Update {
    let runner = RecordingRunner::default();
    update(hosts, old, &[], &Cx::new(web, &runner)).unwrap()
}

/// The entry a Mac on Aurora locks for `pkg`.
fn lock_one(pkg: Value, web: &Web) -> LockedPkg {
    let got = run(&[host("mac", ARM, &[pkg])], &Lock::default(), web);
    assert!(got.errors.is_empty(), "{:?}", got.errors);
    got.lock.pkg[0].clone()
}

fn fails(pkg: Value, web: &Web) -> String {
    let got = run(&[host("mac", ARM, &[pkg])], &Lock::default(), web);
    assert!(got.lock.pkg.is_empty(), "{:?}", got.lock);
    got.errors.join("\n")
}

fn keys(l: &LockedPkg) -> Vec<&str> {
    l.artifacts.keys().map(String::as_str).collect()
}

#[test]
fn a_bare_x86_64_file_whose_name_says_nothing_runs_under_fex_until_an_arm_one_is_released() {
    let nixfmt = github("nixfmt", "NixOS/nixfmt", Some("nixfmt"));
    let hosts = [host("mac", ARM, std::slice::from_ref(&nixfmt)), host("pc", "x86_64-linux", &[nixfmt])];
    let web = Web::default().release("NixOS/nixfmt", "v1.5.0", &[("nixfmt", x86())]);
    let first = run(&hosts, &Lock::default(), &web);
    let l = &first.lock.pkg[0];
    assert_eq!(keys(l), [KEY, "x86_64-linux"]);
    let ours = &l.artifacts[KEY];
    assert_eq!(ours.elf.as_deref(), Some("x86_64"));
    assert_eq!(ours.fex.as_deref(), Some("nixfmt is x86_64, and github:NixOS/nixfmt has no ARM build of it"));
    assert!(l.artifacts["x86_64-linux"].fex.is_none() && l.artifacts["x86_64-linux"].elf.is_none());
    assert_eq!(
        first.changes[1..],
        ["+ nixfmt 1.5.0, x86_64 under FEX: nixfmt is x86_64, and github:NixOS/nixfmt has no ARM build of it"]
    );
    assert_eq!(run(&hosts, &first.lock, &web).changes, Vec::<String>::new());

    let web = Web::default().release("NixOS/nixfmt", "v1.6.0", &[("nixfmt", x86()), ("nixfmt-aarch64", arm())]);
    let next = run(&hosts, &first.lock, &web);
    assert_eq!(keys(&next.lock.pkg[0]), [ARM_KEY, "x86_64-linux"]);
    assert!(next.lock.pkg[0].artifacts[ARM_KEY].url.as_deref().unwrap().ends_with("/nixfmt-aarch64"));
    assert_eq!(next.changes, ["nixfmt 1.5.0 -> 1.6.0, now its ARM build instead of x86_64 under FEX"]);
}

#[test]
fn a_file_without_an_architecture_in_its_name_can_be_the_arm_one() {
    let web = Web::default().release("o/t", "v1", &[("t", arm())]);
    let l = lock_one(github("t", "o/t", Some("t")), &web);
    assert_eq!(keys(&l), [ARM]);
    assert_eq!(l.artifacts[ARM].elf.as_deref(), Some("aarch64"));
}

#[test]
fn a_glob_naming_x86_64_takes_the_arm_file_beside_it() {
    let web = Web::default().release(
        "Kopuz-org/kopuz",
        "v1.2",
        &[("Kopuz_1.2_x86_64.AppImage", x86()), ("Kopuz_1.2_aarch64.AppImage", arm())],
    );
    let kopuz = github("kopuz", "Kopuz-org/kopuz", Some("Kopuz_*_x86_64.AppImage"));
    let l = lock_one(kopuz.clone(), &web);
    assert!(l.artifacts[ARM_KEY].url.as_deref().unwrap().ends_with("Kopuz_1.2_aarch64.AppImage"));

    let web = Web::default().release("Kopuz-org/kopuz", "v1.2", &[("Kopuz_1.2_x86_64.AppImage", x86())]);
    assert_eq!(keys(&lock_one(kopuz, &web)), [KEY]);
}

#[test]
fn an_arm_name_on_an_x86_64_file_does_not_count() {
    let web = Web::default().release("o/t", "v1", &[("t-linux-arm64", x86()), ("t-linux-amd64", x86())]);
    assert_eq!(keys(&lock_one(github("t", "o/t", None), &web)), [KEY]);
}

#[test]
fn an_archive_is_judged_by_the_programs_it_links() {
    let of = |files: &[(&str, &[u8], u32)]| {
        let web = Web::default().release("o/t", "v1", &[("t.tar.gz", tgz(files))]);
        let l = lock_one(github("t", "o/t", Some("t.tar.gz")), &web);
        (l.artifacts.keys().next().unwrap().clone(), l.artifacts.values().next().unwrap().elf.clone().unwrap())
    };
    let key = |k: &str, elf: &str| (k.to_string(), elf.to_string());
    let (x, a, sh) = (x86(), arm(), b"#!/bin/sh\n".to_vec());
    assert_eq!(of(&[("t-1/bin/t", &x, 0o755)]), key(KEY, "x86_64"));
    assert_eq!(of(&[("t-1/bin/t", &a, 0o755), ("t-1/lib/helper", &x, 0o755)]), key(ARM, "aarch64"));
    assert_eq!(of(&[("t-1/bin/t", &sh, 0o755), ("t-1/lib/real", &x, 0o755)]), key(KEY, "x86_64"));
    assert_eq!(of(&[("t-1/bin/t", &sh, 0o755)]), key(ARM, "none"));
    assert_eq!(of(&[("fonts/a.ttf", b"font", 0o644)]), key(ARM, "none"));
}

#[test]
fn a_url_keeps_scripts_and_fonts_shared_and_looks_for_arms_spelling() {
    let web = Web::default().with("https://e/font.ttf", "font").with("https://e/run.sh", "#!/bin/sh\n");
    for file in ["font.ttf", "run.sh"] {
        let l = lock_one(url("f", &format!("https://e/{file}")), &web);
        assert_eq!(keys(&l), ["any"], "{file}");
        assert!(l.artifacts["any"].elf.is_none() && l.artifacts["any"].fex.is_none());
    }

    let app = "https://e/builds/App-4.3-x86_64.AppImage";
    let web = Web::default().with(app, x86());
    assert_eq!(keys(&lock_one(url("app", app), &web)), [KEY]);
    let web = web.with("https://e/builds/App-4.3-arm64.AppImage", arm());
    let l = lock_one(url("app", app), &web);
    assert_eq!(l.artifacts[ARM_KEY].url.as_deref(), Some("https://e/builds/App-4.3-arm64.AppImage"));

    // Another ARM host, which declares the same url, keeps the file that url names.
    let pi = host("pi", ARM, &[url("app", app)]);
    let got = run(&[host("mac", ARM, &[url("app", app)]), pi], &Lock::default(), &web).lock.pkg[0].clone();
    let facts = |h: &Host| Facts::declared(&h.name, &h.platform, h.system.as_ref()).unwrap();
    let mac = facts(&host("mac", ARM, &[]));
    let plain = Facts { hardware: None, ..mac.clone() };
    assert!(got.artifact(&mac).unwrap().url.as_deref().unwrap().ends_with("arm64.AppImage"));
    assert_eq!(got.artifact(&plain).unwrap().url.as_deref(), Some(app));
}

#[test]
fn a_package_with_x86_64_parts_is_arm_only_when_every_part_is() {
    let (app, part) = ("https://e/linux/x64/app", "https://e/linux/x64/mod");
    let (arm_app, arm_part) = ("https://e/linux/arm64/app", "https://e/linux/arm64/mod");
    let mut p = url("app", app);
    p["parts"] = json!({"mod": {"kind": "url", "url": part}, "data": {"kind": "url", "url": "https://e/data"}});
    let web = |down: &[&str]| {
        let web = Web { down: down.iter().map(|u| u.to_string()).collect(), ..Default::default() };
        web.with(app, x86()).with(part, "x").with("https://e/data", "d").with(arm_app, arm())
    };
    let l = lock_one(p.clone(), &web(&[]).with(arm_part, "arm"));
    assert_eq!(keys(&l), [ARM_KEY]);
    let parts = &l.artifacts[ARM_KEY].parts;
    assert_eq!(parts.keys().collect::<Vec<_>>(), ["mod"]);
    assert_eq!(parts["mod"].url.as_deref(), Some(arm_part));
    assert_eq!(l.parts["mod"].url.as_deref(), Some(part), "what other hosts unpack");

    let l = lock_one(p.clone(), &web(&[]));
    assert_eq!(keys(&l), [KEY], "the part is a 404");
    assert_eq!(
        l.artifacts[KEY].fex.as_deref(),
        Some("its part https://e/linux/x64/mod is x86_64, and has no ARM build")
    );
    let err = fails(p, &web(&[arm_part]));
    assert!(err.contains("part mod: cannot tell whether https://e/linux/arm64/mod exists; fex = True"), "{err}");
}

#[test]
fn the_release_already_read_names_the_arm_asset() {
    let release = |assets: &[(&str, Vec<u8>)]| {
        let mut web = Web::default().release("o/t", "v1", assets);
        web.map.bodies.remove("https://api.github.com/repos/o/t/releases/tags/v1");
        web
    };
    let web = release(&[("t_x86_64.AppImage", x86()), ("t_aarch64.AppImage", arm())]);
    assert_eq!(keys(&lock_one(github("t", "o/t", Some("t_x86_64.AppImage")), &web)), [ARM_KEY]);
    // A url(...) has no release read for it, and GitHub not finding one is no answer about ARM.
    let err = fails(url("t", "https://github.com/o/t/releases/download/v1/t_x86_64.AppImage"), &web);
    assert!(err.contains("cannot tell whether an ARM build of https://github.com/o/t/"), "{err}");
}

#[test]
fn one_download_is_judged_by_the_commands_each_package_links() {
    let (a, x) = (arm(), x86());
    let web = Web::default().release("o/t", "v1", &[("t.tgz", tgz(&[("bin/a", &a, 0o755), ("bin/x", &x, 0o755)]))]);
    let with = |name: &str, bins: Value| {
        let mut p = github(name, "o/t", Some("t.tgz"));
        p["bins"] = bins;
        p
    };
    let hosts = |bins: Value| [host("mac", ARM, &[with("first", json!(["a"])), with("other", bins)])];
    let first = run(&hosts(json!(["x"])), &Lock::default(), &web).lock;
    let of = |l: &Lock, name: &str| keys(l.named(name).next().unwrap()).join(" ");
    assert_eq!((of(&first, "first"), of(&first, "other")), (ARM.into(), KEY.into()));
    // The next update reads it anew for commands the lock has no answer for.
    let next = run(&hosts(json!(["a"])), &first, &web).lock;
    assert_eq!(of(&next, "other"), ARM);
    // One x86_64 command among ARM ones needs FEX.
    assert_eq!(of(&run(&hosts(json!([])), &first, &web).lock, "other"), KEY);
}

#[test]
fn a_refused_request_never_selects_fex() {
    let app = "https://e/linux/x64/app";
    let web = Web { down: vec!["https://e/linux/arm64/app".into()], ..Default::default() }.with(app, x86());
    let err = fails(url("app", app), &web);
    assert!(err.contains("cannot tell whether https://e/linux/arm64/app exists; fex = True"), "{err}");
    let mut forced = url("app", app);
    forced["fex"] = true.into();
    assert_eq!(keys(&lock_one(forced, &web)), [KEY]);

    // The entry from before stays when GitHub does not answer.
    let nixfmt = [host("mac", ARM, &[github("nixfmt", "NixOS/nixfmt", Some("nixfmt"))])];
    let web = Web::default().release("NixOS/nixfmt", "v1", &[("nixfmt", arm())]);
    let old = run(&nixfmt, &Lock::default(), &web).lock;
    let mut web = Web::default().release("NixOS/nixfmt", "v2", &[("nixfmt", x86())]);
    web.down.push("https://api.github.com/repos/NixOS/nixfmt/releases/latest".into());
    let got = run(&nixfmt, &old, &web);
    assert_eq!((got.lock, got.errors.len()), (old, 1));
}

#[test]
fn the_fex_argument_takes_the_x86_64_build() {
    let web = Web::default().release("o/t", "v1", &[("t-linux-arm64", arm()), ("t-linux-amd64", x86())]);
    let mut p = github("t", "o/t", None);
    p["fex"] = true.into();
    let l = lock_one(p, &web);
    assert!(l.artifacts[KEY].url.as_deref().unwrap().ends_with("t-linux-amd64"));
    let err = fails(json!({"name": "t", "fex": true, "source": {"kind": "pacman", "names": []}}), &web);
    assert!(err.contains("fex = True is for github, url"), "{err}");
}

#[test]
fn an_artifact_is_read_once() {
    let hosts = [host("mac", ARM, &[github("t", "o/t", Some("t"))])];
    let mut web = Web::default().release("o/t", "v1", &[("t", x86())]);
    // GitHub's digest spares the download that hashing would take.
    let digest = {
        let old = run(&hosts, &Lock::default(), &web).lock;
        let sri = old.pkg[0].artifacts[KEY].hash.clone().unwrap();
        use base64::Engine;
        let raw = base64::engine::general_purpose::STANDARD.decode(sri.trim_start_matches("sha256-")).unwrap();
        format!("sha256:{}", raw.iter().map(|b| format!("{b:02x}")).collect::<String>())
    };
    for at in ["latest", "tags/v1"] {
        let at = format!("https://api.github.com/repos/o/t/releases/{at}");
        let mut body: Value = serde_json::from_slice(&web.map.bodies[&at]).unwrap();
        body["assets"][0]["digest"] = digest.clone().into();
        web = web.with(&at, body.to_string());
    }
    web.asked.lock().unwrap().clear();
    let old = run(&hosts, &Lock::default(), &web).lock;
    assert_eq!(web.asked_for("/download/"), 1);
    assert_eq!(run(&hosts, &old, &web).lock, old);
    assert_eq!(web.asked_for("/download/"), 1);
}

#[test]
fn a_deb_is_judged_by_what_it_holds() {
    let deb = |program: &[u8]| {
        let data = tgz(&[("./usr/bin/t", program, 0o755)]);
        let member = |name: &str, body: &[u8]| {
            let mut m = format!("{name:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n", 0, 0, 0, 100644, body.len()).into_bytes();
            m.extend(body);
            m.resize(m.len() + body.len() % 2, b'\n');
            m
        };
        [b"!<arch>\n".to_vec(), member("debian-binary", b"2.0"), member("data.tar.gz", &data)].concat()
    };
    let mut p = url("t", "https://e/t.deb");
    p["build"] = json!(["sh", "-c", "true"]);
    assert_eq!(keys(&lock_one(p.clone(), &Web::default().with("https://e/t.deb", deb(&x86())))), [KEY]);
    assert_eq!(keys(&lock_one(p, &Web::default().with("https://e/t.deb", deb(&arm())))), [ARM]);
}

#[test]
fn a_flatpak_takes_its_arm_ref_and_the_x86_64_one_when_the_remote_has_no_other() {
    let at = |id: &str, arch: &str| format!("https://dl.flathub.org/repo/refs/heads/app/{id}/{arch}/stable");
    let app = |id: &str| json!({"name": "app", "source": {"kind": "flatpak", "id": id, "remote": "flathub"}});
    let web = Web::default()
        .with(&at("org.both", "aarch64"), "a".repeat(64))
        .with(&at("org.both", "x86_64"), "b".repeat(64))
        .with(&at("com.spotify.Client", "x86_64"), "c".repeat(64));
    // A PC beside it keeps the commit of its own ref.
    let hosts = [host("mac", ARM, &[app("org.both")]), host("pc", "x86_64-linux", &[app("org.both")])];
    let l = run(&hosts, &Lock::default(), &web).lock.pkg[0].clone();
    assert_eq!(l.artifacts[ARM].commit, Some("a".repeat(64)));
    assert_eq!(l.artifacts["any"].commit, Some("b".repeat(64)));
    let l = lock_one(app("com.spotify.Client"), &web);
    assert_eq!(keys(&l), [KEY]);
    assert_eq!(l.artifacts[KEY].fex.as_deref(), Some("its remote has no aarch64 ref"));
    let web = Web { down: vec![at("com.spotify.Client", "aarch64")], ..web };
    assert!(fails(app("com.spotify.Client"), &web).contains("com.spotify.Client"));
}

#[test]
fn an_npm_package_for_x64_only_is_refused() {
    let doc = |cpu: Value| {
        json!({"dist-tags": {"latest": "1.0.0"}, "versions": {"1.0.0": {"cpu": cpu,
               "dist": {"tarball": "https://r/t.tgz", "integrity": "sha512-x"}}}})
        .to_string()
    };
    let p = json!({"name": "t", "source": {"kind": "npm", "name": "t"}});
    let web = |cpu| Web::default().with("https://registry.npmjs.org/t", doc(cpu));
    for cpu in [Value::Null, json!(["x64", "arm64"]), json!(["!ia32"])] {
        assert_eq!(keys(&lock_one(p.clone(), &web(cpu))), ["any"]);
    }
    for cpu in [json!(["x64"]), json!(["!arm64"])] {
        assert!(fails(p.clone(), &web(cpu)).contains("declare the platform tarball"));
    }
}

#[test]
fn a_package_only_the_aur_has_says_what_to_declare() {
    let web_without_aur = || {
        fspec_core::aurora::REPOS.iter().fold(Web::default(), |w, (repo, dir)| {
            let desc = b"%NAME%\nother\n";
            w.with(&format!("{dir}/{repo}.db"), tgz(&[("other-1-1/desc", desc, 0o644)]))
        })
    };
    let aur = |arch: &str| format!("pkgbase = t\n\tarch = {arch}\n");
    let srcinfo = "https://aur.archlinux.org/cgit/aur.git/plain/.SRCINFO?h=t";
    let p = json!({"name": "t", "source": {"kind": "pacman", "names": []}});
    let web = web_without_aur().with(srcinfo, aur("aarch64"));
    let err = fails(p.clone(), &web);
    assert!(err.contains("builds it for ARM, which fspec does not do as root"), "{err}");
    let web = web.with(srcinfo, aur("x86_64"));
    let err = fails(p.clone(), &web);
    assert!(err.contains("The AUR has it for x86_64 only") && err.contains("github(...) or url(...)"), "{err}");
    let web = Web { down: vec![srcinfo.into()], ..web };
    assert!(fails(p.clone(), &web).contains("The AUR could not be read"));

    let arch = |name: &str| {
        ["core", "extra"].into_iter().fold(web_without_aur(), |w, repo| {
            let desc = format!(
                "%NAME%\n{name}\n\n%VERSION%\n1-1\n\n%FILENAME%\n{name}-1-1-x86_64.pkg.tar.zst\n\n%SHA256SUM%\n{}\n",
                "a".repeat(64)
            );
            let db = tgz(&[(&format!("{name}-1-1/desc"), desc.as_bytes(), 0o644)]);
            w.with(&format!("https://geo.mirror.pkgbuild.com/{repo}/os/x86_64/{repo}.db"), db)
        })
    };
    assert!(fails(p.clone(), &arch("t")).contains("Arch has it for x86_64 only"));
    assert!(fails(p, &arch("other")).contains("Neither Arch nor the AUR has a package of that name"));
}
