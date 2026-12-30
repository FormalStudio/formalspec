//! The gate as a helper calls it that is root on a machine without fspec: it gets the package files of the account that
//! asks and the files that account was shown, works in a directory of its own, and asks nobody itself.

use std::cell::RefCell;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use fspec_gate::{Answer, Build, Built, Machine, Said, Shown, Unseen, check, contents};

#[allow(dead_code)] // The tests of the gate itself use the rest.
#[path = "../src/tests/crafted.rs"]
mod crafted;

use crafted::{Holds, INFO, packed, program, text};

const UNIT: &str = "[Service]\nExecStart=/usr/bin/foo\n";

struct Helper {
    dir: tempfile::TempDir,
    names: Vec<String>,
    shown: Shown,
    ran: RefCell<Vec<String>>,
}

impl Helper {
    fn new() -> Helper {
        let dir = tempfile::tempdir().unwrap();
        for name in ["made", "root", "kept"] {
            fs::create_dir(dir.path().join(name)).unwrap();
            fs::set_permissions(dir.path().join(name), fs::Permissions::from_mode(0o755)).unwrap();
        }
        let shown = [("PKGBUILD", "pkgname=foo\n"), ("foo.service", UNIT), ("foo.install", "post_install() { :; }\n")];
        let shown = shown.map(|(name, text)| (name.to_string(), text.as_bytes().to_vec())).into();
        Helper { dir, names: vec!["foo".into()], shown, ran: RefCell::default() }
    }

    fn at(&self, path: &str) -> PathBuf {
        self.dir.path().join(path)
    }

    /// What makepkg leaves with `PKGEXT=.pkg.tar`.
    fn build(&self, holds: &[Holds]) -> PathBuf {
        let file = self.at("made/foo-1.0-1-x86_64.pkg.tar");
        fs::write(&file, packed(&[&[text(INFO, "pkgname = foo\npkgver = 1.0-1\n")], holds].concat())).unwrap();
        file
    }

    fn check(&self, file: &Path, yes: Option<&str>) -> Result<Answer, String> {
        let run = |program: &str, args: &[&str]| {
            self.ran.borrow_mut().push(format!("{program} {}", args.join(" ")));
            let stdout = match args {
                ["DBPath"] => "/var/lib/pacman/\n",
                ["CacheDir"] => "/var/cache/pacman/pkg/\n",
                ["GPGDir"] => "/etc/pacman.d/gnupg/\n",
                ["HookDir"] => "/etc/pacman.d/hooks/\n",
                _ => "",
            };
            Ok(Said { stdout: stdout.into(), ..Said::default() })
        };
        // PKEXEC_UID, in the helper.
        let owner = Some(self.dir.path().metadata().unwrap().uid());
        let built = Built { file, owner, build: Build { base: "foo", names: &self.names } };
        let machine = Machine { root: &self.at("root"), run: &run };
        check(&built, &self.shown, &self.at("kept"), &machine, yes).map_err(|e| format!("{e:#}"))
    }

    fn kept(&self) -> Vec<String> {
        let files = fs::read_dir(self.at("kept")).unwrap();
        files.map(|f| f.unwrap().file_name().into_string().unwrap()).collect()
    }
}

fn asked(answer: Result<Answer, String>) -> Unseen {
    match answer.unwrap() {
        Answer::Ask(unseen) => unseen,
        Answer::Install(file) => panic!("{} would be installed", file.display()),
    }
}

fn installed(answer: Result<Answer, String>) -> PathBuf {
    match answer.unwrap() {
        Answer::Install(file) => file,
        Answer::Ask(unseen) => panic!("asked about {unseen:?}"),
    }
}

#[test]
fn a_package_that_only_waits_goes_to_pacman_as_the_archive_that_was_judged() {
    let h = Helper::new();
    let made = h.build(&[program("usr/bin/foo", 0o755), text(".INSTALL", "post_install() { :; }\n")]);
    let file = installed(h.check(&made, None));
    assert_eq!(file, h.at("kept/packed-foo-1.0-1-x86_64.pkg.tar.zst"));
    assert_eq!(h.kept(), ["packed-foo-1.0-1-x86_64.pkg.tar.zst"]);
    let mut tar = tar::Archive::new(contents(&file).unwrap());
    let paths = tar.entries().unwrap().map(|e| String::from_utf8(e.unwrap().path_bytes().into_owned()).unwrap());
    assert_eq!(paths.collect::<Vec<_>>(), [".PKGINFO", "usr/bin/foo", ".INSTALL", ".MTREE"]);
    assert!(h.ran.borrow().iter().all(|c| c.starts_with("pacman-conf ")), "nothing is changed: {:?}", h.ran);
    let before = fspec_gate::hash(&file).unwrap();
    installed(h.check(&h.build(&[program("usr/bin/foo", 0o700)]), None));
    assert!(fspec_gate::hash(&file).unwrap() != before, "the build of now, and not the archive that was left there");
}

#[test]
fn a_yes_holds_for_what_was_asked_about_and_for_nothing_else() {
    let h = Helper::new();
    let holds = |unit: &str| [program("usr/bin/foo", 0o755), text("usr/lib/systemd/system/foo.service", unit)];
    let made = h.build(&holds(UNIT));
    let unseen = asked(h.check(&made, None));
    assert_eq!((unseen.package.as_str(), unseen.version.as_str(), unseen.items.len()), ("foo", "1.0-1", 1));
    assert_eq!((unseen.items[0].path.as_str(), unseen.items[0].shown), ("/usr/lib/systemd/system/foo.service", true));
    // The helper of the question can have ended, and its asker sends back what it was sent.
    let unseen: Unseen = serde_json::from_slice(&serde_json::to_vec(&unseen).unwrap()).unwrap();
    let yes = unseen.id().unwrap();
    assert_eq!(asked(h.check(&made, Some("sha256-of another"))), unseen);

    // The build is changed after the yes, and pacman gets what the yes was to.
    let other = h.build(&holds("[Service]\nExecStart=/usr/bin/other\n"));
    let file = installed(h.check(&other, Some(&yes)));
    assert_eq!(fspec_gate::hash(&file).unwrap(), unseen.hash);
    fs::remove_file(&file).unwrap();
    let again = asked(h.check(&other, Some(&yes)));
    assert!(again.id().unwrap() != yes && !again.items[0].shown);
    // Without a yes it is the build of now that is looked at.
    installed(h.check(&other, Some(&again.id().unwrap())));
    assert_eq!(asked(h.check(&h.build(&holds(UNIT)), None)), unseen);
    // Written anew it is the same file, so the directory need not outlive the question.
    fs::remove_file(&file).unwrap();
    assert_eq!(installed(h.check(&made, Some(&yes))), file);
}

#[test]
fn only_a_package_file_of_who_asks_is_read() {
    let h = Helper::new();
    let made = h.build(&[]);
    let refused = |file: &Path, why: &str| {
        let err = h.check(file, None).expect_err(why);
        assert!(err.contains(why), "{err}");
        assert!(h.kept().is_empty());
    };
    let named = |name: &str| h.at("made").join(name);
    let link = named("foo-1.0-2-x86_64.pkg.tar");
    symlink(&made, &link).unwrap();
    refused(&link, "reading ");
    let dir = named("foo-1.0-3-x86_64.pkg.tar");
    fs::create_dir(&dir).unwrap();
    refused(&dir, "is not a file");
    let pipe = named("foo-1.0-4-x86_64.pkg.tar");
    let path = std::ffi::CString::new(pipe.to_str().unwrap()).unwrap();
    // SAFETY: mkfifo reads the path up to its NUL.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    refused(&pipe, "is not a file");
    for name in ["foo-1.0-1-x86_64.pkg.tar.zst", "foo.pkg.tar", "-foo-1.0-1-any.pkg.tar", "foo-1.0-1-a ny.pkg.tar"] {
        fs::copy(&made, named(name)).unwrap();
        refused(&named(name), "is not named as makepkg names a package");
    }
    fs::copy(&made, named("bar-1.0-1-any.pkg.tar")).unwrap();
    refused(&named("bar-1.0-1-any.pkg.tar"), "bar is no package that foo makes");
    fs::copy(&made, named("foo-2.0-1-any.pkg.tar")).unwrap();
    refused(&named("foo-2.0-1-any.pkg.tar"), "and its file name 2.0-1");

    let run = |_: &str, _: &[&str]| Ok(Said::default());
    let machine = Machine { root: &h.at("root"), run: &run };
    let build = Build { base: "foo", names: &h.names };
    let owner = Some(made.metadata().unwrap().uid() + 1);
    let err = check(&Built { file: &made, owner, build }, &h.shown, &h.at("kept"), &machine, None).unwrap_err();
    assert!(err.to_string().contains("is of somebody else"), "{err}");
}

#[test]
fn a_directory_that_others_can_write_to_is_no_place_for_the_archive() {
    let h = Helper::new();
    let made = h.build(&[]);
    for mode in [0o775, 0o757, 0o1777] {
        fs::set_permissions(h.at("kept"), fs::Permissions::from_mode(mode)).unwrap();
        assert!(h.check(&made, None).unwrap_err().contains("only this account can write to"), "{mode:o}");
    }
    // Root's, and closed to others. Under root it is a place like any other, and nothing is to be written there.
    if h.dir.path().metadata().unwrap().uid() != 0 {
        let built = Built { file: &made, owner: None, build: Build { base: "foo", names: &h.names } };
        let err = check(&built, &h.shown, Path::new("/usr"), &Machine::live(), None).unwrap_err();
        assert!(err.to_string().contains("only this account can write to"), "{err}");
    }
    fs::set_permissions(h.at("kept"), fs::Permissions::from_mode(0o700)).unwrap();
    installed(h.check(&made, None));
    fs::rename(h.at("kept"), h.at("real")).unwrap();
    symlink(h.at("real"), h.at("kept")).unwrap();
    assert!(h.check(&made, None).unwrap_err().contains("only this account can write to"));
}

#[test]
fn a_pacman_that_fails_is_an_error() {
    let h = Helper::new();
    let made = h.build(&[]);
    let run = |_: &str, _: &[&str]| Ok(Said { status: 1, stderr: "no config\n".into(), ..Said::default() });
    let machine = Machine { root: &h.at("root"), run: &run };
    let built = Built { file: &made, owner: None, build: Build { base: "foo", names: &h.names } };
    let err = check(&built, &h.shown, &h.at("kept"), &machine, None).unwrap_err();
    assert!(format!("{err:#}").contains("`pacman-conf DBPath` exited 1: no config"), "{err:#}");
}
