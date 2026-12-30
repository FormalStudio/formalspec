//! What of a package file is taken for something that can act before anybody starts it.

use tar::EntryType::{Block, Char, Directory, Fifo};

use super::crafted::{Holds, INFO, packed, program, text};
use crate::places::Own;
use crate::repack::members;
use crate::unseen::{Item, find, shows};
use crate::{Build, Shown};

fn found(holds: Holds) -> Result<Option<Item>, String> {
    let mut items = all(&[holds])?;
    assert!(items.len() < 2);
    Ok(items.pop())
}

/// What is found in the archive that is written of `holds`, in a package `foo` whose directories no other has.
fn all(holds: &[Holds]) -> Result<Vec<Item>, String> {
    all_of(&["foo"], &[], holds)
}

/// The same for the packages `names` of one build, on a machine where others have `theirs`.
fn all_of(names: &[&str], theirs: &[&str], holds: &[Holds]) -> Result<Vec<Item>, String> {
    let shown = [("PKGBUILD", "shown"), ("logo", "\x7fELF\0"), ("empty", ""), ("foo.sh", "/usr/bin/a /usr/bin/b\n")];
    all_shown(&shown, names, theirs, holds)
}

/// The same when someone was shown just `shown`.
fn all_shown(shown: &[(&str, &str)], names: &[&str], theirs: &[&str], holds: &[Holds]) -> Result<Vec<Item>, String> {
    let shown: Shown = shown.iter().map(|(name, text)| (name.to_string(), text.as_bytes().to_vec())).collect();
    let holds = [&[text(INFO, "pkgname = foo\npkgver = 1-1\n")], holds].concat();
    let package = members(packed(&holds).as_slice(), "foo", "1-1", Vec::new());
    let theirs = |path: &str| Ok(theirs.contains(&path));
    let names: Vec<String> = names.iter().map(ToString::to_string).collect();
    let own = Own::of(Build { base: &names[0], names: &names }, &shown, &theirs);
    let items = package.and_then(|p| find(|| Ok(p.as_slice()), &["opt/hooks".into()], &["opt/db".into()], &shown, own));
    items.map_err(|e| format!("{e:#}"))
}

/// Whether `found` is one question, about a file whose text was shown.
fn as_shown(found: Result<Option<Item>, String>) -> bool {
    found.unwrap().is_some_and(|item| item.shown && item.text.as_deref() == Some("shown"))
}

#[test]
fn only_the_bytes_of_a_text_file_were_shown() {
    let files: Shown = [("PKGBUILD", &b"a"[..]), ("sub/setup", b"b"), ("hook.bin", b"true\0"), ("empty", b"")]
        .map(|(name, bytes)| (name.to_string(), bytes.to_vec()))
        .into();
    for (bytes, shown) in [(&b"b"[..], true), (b"", true), (b"true\0", false), (b"c", false), (b"b\n", false)] {
        assert_eq!(shows(&files, bytes), shown, "{bytes:?}");
    }
}

#[test]
fn what_root_goes_by_is_found_wherever_pacman_and_systemd_look() {
    for path in [
        "usr/share/libalpm/hooks/a.hook",
        "etc/pacman.d/hooks/a.hook",
        "opt/hooks/a.hook",
        "opt/not/a/directory/of/hooks/yet/a.hook",
        "etc/pacman.conf",
        "etc/pacman.d/mirrorlist",
        "etc/ld.so.preload",
        "usr/lib/tmpfiles.d/a.conf",
        "etc/tmpfiles.d/a.conf",
        "usr/lib/sysusers.d/a.conf",
        "usr/lib/sysctl.d/a.conf",
        "usr/lib/binfmt.d/a.conf",
        "usr/lib/modules-load.d/a.conf",
        "usr/lib/modprobe.d/a.conf",
        "usr/lib/udev/rules.d/a.rules",
        "run/tmpfiles.d/a.conf",
        "run/udev/rules.d/a.rules",
        "usr/lib/systemd/system-generators/a",
        "usr/lib/systemd/system-environment-generators/a",
        "usr/lib/systemd/system-shutdown/a",
        "usr/lib/systemd/system-sleep/a",
        "etc/systemd/system.conf",
        "usr/lib/systemd/system.conf.d/a.conf",
        "run/systemd/system/sshd.service",
        "etc/systemd/system/sshd.service",
        "usr/lib/systemd/system/sshd.service.d/a.conf",
        "usr/lib/systemd/system/multi-user.target.wants/a.service",
        // The unit of a display manager starts under this name without anybody enabling it.
        "usr/lib/systemd/system/display-manager.service",
        "usr/lib/systemd/system/a.timer",
        "usr/local/lib/systemd/system/sshd.service",
        "usr/local/lib/systemd/system.conf",
        "usr/local/lib/systemd/system/sshd.service.d/a.conf",
        "usr/lib/systemd/user/a.service",
        "usr/lib/systemd/user/a.service.d/a.conf",
        "usr/share/systemd/user/a.service",
        "usr/local/share/systemd/user/a.service",
        "usr/lib/systemd/user-generators/a",
        "usr/lib/systemd/user-environment-generators/a",
        "etc/credstore/a",
        "run/credstore/a",
        "usr/local/lib/credstore/a",
        "etc/crypttab",
        "etc/veritytab",
        "etc/integritytab",
    ] {
        let item = found(text(path, "made")).unwrap().unwrap_or_else(|| panic!("{path}"));
        assert_eq!((item.text.as_deref(), item.size, item.shown), (Some("made"), 4, false), "{path}");
        assert!(as_shown(found(text(path, "shown"))), "{path}");
        // Not only asked about, as everything is that fspec knows nothing of.
        let loose = found(Holds { mode: 0o666, ..text(path, "made") }).expect_err(path);
        assert!(loose.contains("others than root can change"), "{path}: {loose}");
    }
    for path in [
        "usr/bin/a",
        "usr/share/foo/a.service",
        "usr/share/doc/a/tmpfiles.d/a.conf",
        "usr/share/foo/a.hook.md",
        "usr/lib/foo/systemd/system-generators/a",
    ] {
        assert_eq!(found(text(path, "made")), Ok(None), "{path}");
    }
}

#[test]
fn a_file_that_carries_rights_is_named_with_them_also_when_its_bytes_were_shown() {
    let games = Holds { ids: (0, 50), names: ("root", "games"), ..program("usr/bin/a", 0o4755) };
    let item = found(games).unwrap().unwrap();
    assert_eq!((item.path.as_str(), item.mode.as_str(), item.size), ("/usr/bin/a", "4755", 5));
    assert_eq!((item.owner.as_str(), &item.text), ("root:games (0:50)", &None));
    assert_eq!(item.sha256, super::repack::elf_hash());
    assert!(item.why.contains("its owner"));
    assert!(found(program("usr/bin/a", 0o2755)).unwrap().unwrap().why.contains("its group"));
    let can = program("usr/bin/a", 0o755).with("LIBARCHIVE.xattr.security.capability", b"AQAAAoAA");
    assert!(found(can).unwrap().unwrap().why.contains("rights of root"));
    for kind in [Block, Char] {
        assert!(found(Holds::of("opt/disk", kind)).unwrap().unwrap().why.contains("is a device"));
    }
    let both = found(Holds { mode: 0o4755, ..text("opt/a.hook", "shown") }).unwrap().unwrap();
    assert!(both.why.contains("pacman") && both.why.contains("its owner"), "{}", both.why);
    assert_eq!(found(program("usr/bin/a", 0o755)), Ok(None));
    assert_eq!(found(Holds { mode: 0o2775, ..Holds::of("usr/share/foo", Directory) }), Ok(None));
}

#[test]
fn what_nobody_can_be_shown_is_refused() {
    let hook = "usr/share/libalpm/hooks/a.hook";
    for (holds, why) in [
        (Holds::link(hook, "/usr/share/a"), "is a link"),
        (Holds::hard(hook, "usr/share/a"), "is a second name"),
        (Holds::link("usr/lib/systemd/system/sshd.service.d/a.conf", "/usr/share/a"), "is a link"),
        (Holds::link("usr/lib/systemd/system/sshd.service.d", "/usr/share/a"), "takes the place of a directory"),
        (Holds::link("usr/lib/systemd/system/a.target.wants", "/usr/share/a"), "takes the place of a directory"),
        (Holds::link("usr/local/lib/systemd/system", "/usr/share/a"), "takes the place of a directory"),
        (Holds::link("usr/lib/systemd/system", "/usr/share/a"), "takes the place of a directory"),
        (Holds::link("var/lib/fspec", "/usr/share/a"), "takes the place of a directory"),
        (text("var/lib/pacman/local/foo-1-1/install", "x"), "only pacman and fspec write"),
        (text("opt/db/local/foo-1-1/install", "x"), "only pacman and fspec write"),
        (text("var/cache/fspec/pkgs/a.passed", "x"), "only pacman and fspec write"),
        (text("var/lib/fspec/journal.json", "x"), "only pacman and fspec write"),
        (Holds { bytes: b"true\0".to_vec(), ..text(hook, "") }, "is not text"),
        (Holds { bytes: b"caf\xe9".to_vec(), ..text(hook, "") }, "is not text"),
        (text(hook, &"x".repeat((1 << 20) + 1)), "no plain file of a size to read"),
        (Holds::of(hook, Fifo), "no plain file"),
        (Holds::link("etc/pacman.d", "/tmp/a"), "takes the place of a directory"),
        (Holds::link("etc/pacman.d/hooks", "/tmp/a"), "takes the place of a directory"),
        (Holds::link("usr/lib/tmpfiles.d", "/tmp/a"), "takes the place of a directory"),
        (Holds::link("opt", "/tmp/a"), "takes the place of a directory"),
        (Holds::link("etc/fstab", "/usr/share/foo/a"), "is a link"),
        (Holds::link("usr/lib/credstore/tmpfiles.extra", "/usr/share/foo/a"), "is a link"),
        (Holds::link("var/lib/systemd/linger", "/usr/share/foo"), "takes the place of a directory"),
        (Holds::file("usr/lib/credstore/network.a", b"x\0"), "is not text"),
        (text("usr/lib/credstore.encrypted/tmpfiles.extra", "x"), "is encrypted"),
        (Holds::link("etc/credstore.encrypted", "/usr/share/foo"), "takes the place of a directory"),
        (text(".INSTALL", "x"), "not one of the text files you were shown"),
        (Holds::file(".INSTALL", b"\x7fELF\0"), "not one of the text files you were shown"),
    ] {
        let place = holds.path.clone();
        let err = found(holds).expect_err(&place);
        assert!(err.contains(why), "{place}: {err}");
    }
    assert_eq!(found(Holds::link(hook, "/dev/null")).unwrap().unwrap().link.as_deref(), Some("/dev/null"));
    let starts = found(Holds::link("usr/lib/systemd/system/multi-user.target.wants/a.service", "../a.service"));
    assert_eq!(starts.unwrap().unwrap().link.as_deref(), Some("../a.service"), "what it leads to is named");
    let generator = found(program("usr/lib/systemd/system-generators/a", 0o755)).unwrap().unwrap();
    assert_eq!(generator.text, None, "it has the bytes of the logo, which nobody was shown as text");
}

/// pacman 7.1 writes the body of a hard link into the file it leads to, one of the host included.
#[test]
fn a_second_name_is_only_for_a_plain_file_of_the_package() {
    let hook = "usr/share/libalpm/hooks/a.hook";
    let to = |first: Holds, to: &str| all(&[first, Holds::hard("opt/z", to)]);
    for (first, leads) in [
        (text(hook, "shown"), hook),
        (text("opt/a", "x"), "etc/passwd"),
        (text("opt/a", "x"), "var/lib/pacman/local/foo-1-1/install"),
        (Holds::link("opt/a", "/etc/passwd"), "opt/a"),
        (program("usr/bin/a", 0o4755), "usr/bin/a"),
        (text(".INSTALL", "shown"), ".INSTALL"),
    ] {
        let path = first.path.clone();
        let err = to(first, leads).expect_err(&path);
        assert!(err.contains("its /opt/z is a second name of"), "{path}: {err}");
    }
    let rights = [program("usr/bin/a", 0o755), Holds { mode: 0o4755, ..Holds::hard("usr/bin/b", "usr/bin/a") }];
    assert!(all(&rights).unwrap_err().contains("is a second name"));
    let git =
        [program("usr/bin/foo", 0o755), Holds::hard("usr/bin/a", "usr/bin/foo"), Holds::hard("usr/bin/b", "usr/bin/a")];
    assert_eq!(all(&git), Ok(vec![]));
}

#[test]
fn what_others_than_root_can_change_is_nothing_root_goes_by() {
    let hooks = "etc/pacman.d/hooks";
    let ana = |holds: Holds| Holds { ids: (1000, 0), ..holds };
    for path in [
        "etc",
        "etc/pacman.d",
        hooks,
        "opt",
        "opt/hooks",
        "opt/hooks/sub",
        "var/cache/fspec",
        "etc/systemd/system",
        "usr/local",
        "usr/local/lib/systemd",
        "usr/lib/systemd/system/a.target.wants",
        "usr/lib/systemd/system/sshd.service.d",
        "usr/lib/systemd/system.conf.d",
    ] {
        let dir = |mode| Holds { mode, ..Holds::of(path, Directory) };
        assert!(found(dir(0o755)).unwrap().unwrap().why.ends_with("it is empty"), "{path}");
        for bad in [ana(dir(0o755)), Holds { ids: (0, 1000), ..dir(0o755) }, dir(0o775), dir(0o757), dir(0o1777)] {
            let err = found(bad).expect_err(path);
            assert!(err.contains(&format!("others than root can change its /{path} once")), "{err}");
        }
    }
    for path in ["opt/foo", "var/lib/foo", "usr/share/foo"] {
        let item = found(ana(Holds { mode: 0o777, ..Holds::of(path, Directory) })).unwrap().unwrap();
        assert!(item.path == format!("/{path}/") && item.why.contains("changed by others than root"), "{item:?}");
    }
    for bad in [ana(program("usr/bin/a", 0o755)), program("usr/bin/a", 0o757), text("usr/share/foo/a", "shown")] {
        let bad = Holds { mode: bad.mode | 0o002, ..bad };
        assert_eq!(found(bad).unwrap().unwrap().why, "can be changed by others than root");
    }
    // Its bytes were shown, and can be others tomorrow.
    for path in ["etc/pacman.d/hooks/a.hook", "usr/lib/systemd/system/a.service", "usr/lib/tmpfiles.d/a.conf"] {
        assert!(as_shown(found(text(path, "shown"))));
        for bad in [ana(text(path, "shown")), Holds { mode: 0o666, ..text(path, "shown") }] {
            assert!(found(bad).expect_err(path).contains("others than root can change its"));
        }
    }
    let start = || Holds::link("etc/systemd/system/a.service", "/opt/foo/a.service");
    for loose in [
        [Holds::of("opt/foo", Directory), ana(text("opt/foo/a.service", "x"))],
        [ana(Holds::of("opt/foo", Directory)), text("opt/foo/a.service", "x")],
    ] {
        let err = all(&[start(), loose[0].clone(), loose[1].clone()]).unwrap_err();
        assert!(err.contains("leads to /opt/foo/a.service, and others than root can change /opt/foo"), "{err}");
    }
}

#[test]
fn a_link_that_starts_a_unit_is_shown_with_what_the_unit_says() {
    let unit = "usr/lib/systemd/system/a.service";
    let wants = "usr/lib/systemd/system/multi-user.target.wants";
    let starts = |link: Holds, more: &[Holds]| {
        let items = all(&[std::slice::from_ref(&link), more].concat()).unwrap();
        items.into_iter().find(|i| i.path[1..] == link.path).unwrap().text
    };
    let says = |path: &str, says: &str| text(path, says);
    for what in ["shown", "made"] {
        let link = Holds::link(&format!("{wants}/a.service"), "../a.service");
        assert_eq!(starts(link, &[says(unit, what)]).as_deref(), Some(what));
        assert_eq!(
            starts(Holds::link("etc/systemd/system/dbus-a.service", &format!("/{unit}")), &[says(unit, what)])
                .as_deref(),
            Some(what)
        );
    }
    // systemd goes by the name in .wants, and by the first directory that has it.
    let link = || Holds::link(&format!("{wants}/a.service"), "/opt/b.service");
    let other = [says(unit, "by name"), says("opt/b.service", "elsewhere")];
    assert_eq!(starts(link(), &other).as_deref(), Some("by name"));
    let local = [says(unit, "below"), says("usr/local/lib/systemd/system/a.service", "above")];
    assert_eq!(starts(link(), &local).as_deref(), Some("above"));
    assert_eq!(starts(link(), &[says("opt/b.service", "elsewhere")]).as_deref(), Some("elsewhere"));
    let of = Holds::link(&format!("{wants}/a@tty1.service"), "../a@.service");
    assert_eq!(starts(of, &[says("usr/lib/systemd/system/a@.service", "for each")]).as_deref(), Some("for each"));
    // Through what else the package links.
    let through = [
        Holds::link("opt/dir", "real/."),
        Holds::link("opt/b.service", "dir/../real/c.service"),
        says("opt/real/c.service", "far"),
    ];
    assert_eq!(starts(link(), &through).as_deref(), Some("far"));
    let round = [Holds::link("opt/b.service", "b.service")];
    assert_eq!(starts(link(), &round), None);
    assert_eq!(starts(link(), &[]), None, "a unit of the machine's own");
    let err = all(&[link(), Holds::file("opt/b.service", b"x\0")]).unwrap_err();
    assert!(err.contains("nobody can be shown the unit that its /usr/lib"), "{err}");
}

/// The three places that the check of the list before this one found, each of which acted as root at the next boot.
#[test]
fn a_credential_a_lingering_user_and_a_mount_are_asked_about() {
    let hidden = text("usr/lib/credstore/tmpfiles.extra", "f /etc/a 0644 root root - x");
    let item = found(hidden).unwrap().unwrap();
    assert!(item.why.contains("systemd hands it to its services"), "{}", item.why);
    assert_eq!(item.text.as_deref(), Some("f /etc/a 0644 root root - x"));

    let unit = "usr/lib/systemd/user/a.service";
    let holds = [
        text("var/lib/systemd/linger/root", ""),
        text(unit, "[Service]\nExecStart=/usr/bin/foo"),
        Holds::link("usr/lib/systemd/user/default.target.wants/a.service", "../a.service"),
    ];
    let items = all(&holds).unwrap();
    let whys: Vec<(&str, &str)> = items.iter().map(|i| (&i.path[1..], &i.why[..])).collect();
    assert_eq!(whys.iter().map(|(path, _)| *path).collect::<Vec<_>>(), holds.each_ref().map(|h| &h.path[..]));
    assert!(whys[0].1.contains("at every boot") && whys[1].1.contains("for users"), "{whys:?}");
    assert_eq!(
        (items[0].text.as_deref(), items[2].text.as_deref()),
        (Some(""), Some("[Service]\nExecStart=/usr/bin/foo"))
    );

    let mount = "/opt/foo/a /etc/sudoers.d/a none bind 0 0";
    let item = found(text("etc/fstab", mount)).unwrap().unwrap();
    assert!(item.why.contains("mounts what it says at every boot"), "{}", item.why);
    assert_eq!(item.text.as_deref(), Some(mount));
}

#[test]
fn a_file_waits_only_in_the_places_that_nothing_goes_by() {
    for path in [
        "usr/bin/a",
        "usr/include/a.h",
        "usr/lib/cmake/a/a.cmake",
        "usr/lib/pkgconfig/a.pc",
        "usr/share/applications/a.desktop",
        "usr/share/doc/a/b",
        "usr/share/fonts/TTF/a.ttf",
        "usr/share/glib-2.0/schemas/a.gschema.xml",
        "usr/share/icons/hicolor/scalable/apps/a.svg",
        "usr/share/licenses/a/LICENSE",
        "usr/share/locale/nl/LC_MESSAGES/a.mo",
        "usr/share/man/man1/a.1.gz",
        "usr/share/mime/packages/a.xml",
        "usr/lib/foo/a.so",
        "usr/share/foo/a/b",
        "usr/lib/node_modules/a/b.js",
        "usr/lib/node_modules/@a/b/c.js",
        "usr/lib/python3.14/site-packages/a/b.py",
        "usr/lib/python3.14/site-packages/a.py",
        "usr/lib/python3.14/site-packages/__pycache__/a.cpython-314.pyc",
    ] {
        assert_eq!(found(program(path, 0o755)), Ok(None), "{path}");
        let (dir, _) = path.rsplit_once('/').unwrap();
        assert_eq!(found(Holds::link(path, "/etc/a")), Ok(None), "{path}");
        assert!(found(program(&format!("opt/{dir}/a"), 0o755)).unwrap().is_some(), "{path}");
    }
    for (path, why) in [
        ("a", "does not know"),
        ("boot/vmlinuz-linux", "starts from"),
        ("etc/a.conf", "have their settings"),
        ("etc/pam.d/sudo", "every sudo"),
        ("etc/profile.d/a.sh", "shells run it"),
        ("etc/sudoers.d/a", "who may do what"),
        ("etc/cron.d/a", "cron runs"),
        ("etc/xdg/autostart/a.desktop", "logs in on the desktop"),
        ("home/ana/.bashrc", "does not know"),
        ("lib/a.so", "does not know"),
        ("opt/bar/a", "does not know"),
        ("root/.bashrc", "does not know"),
        ("run/a", "does not know"),
        ("srv/http/a", "does not know"),
        ("usr/a", "does not know"),
        ("usr/bina/a", "does not know"),
        ("usr/includes/a.h", "does not know"),
        ("usr/lib/NetworkManager/dispatcher.d/a", "NetworkManager"),
        ("usr/lib/bar/a", "does not know"),
        ("usr/lib/dracut/modules.d/90a/module-setup.sh", "starts from"),
        ("usr/lib/environment.d/a.conf", "systemd or udev"),
        ("usr/lib/firmware/a.bin", "the kernel loads"),
        ("usr/lib/initcpio/install/a", "starts from"),
        ("usr/lib/kernel/install.d/a.install", "systemd or udev"),
        ("usr/lib/liba.so.1.2", "needs a library"),
        ("usr/lib/modules/6.18/extra/a.ko", "the kernel loads"),
        ("usr/lib/python3.14/a.py", "does not know"),
        ("usr/lib/python3.14/site-packages/a.pth", "does not know"),
        ("usr/lib/python3.14/site-packages/sitecustomize.py", "does not know"),
        ("usr/lib/python3.14/site-packages/usercustomize/__init__.py", "does not know"),
        ("usr/lib/pythonx/site-packages/a.py", "does not know"),
        ("usr/lib/security/pam_a.so", "every sudo"),
        ("usr/lib/udev/hwdb.d/a.hwdb", "systemd or udev"),
        ("usr/lib/userdb/a.user", "systemd or udev"),
        ("usr/local/bin/sudo", "stands above"),
        ("usr/share/applications/mimeapps.list", "does not know"),
        ("usr/share/dbus-1/system-services/a.service", "D-Bus starts"),
        ("usr/share/fish/vendor_completions.d/a", "completes a command"),
        ("usr/share/fish/vendor_conf.d/a.fish", "shells run it"),
        ("usr/share/glib-2.0/schemas/a.gschema.override", "does not know"),
        ("usr/share/polkit-1/rules.d/a.rules", "polkit"),
        ("usr/share/wayland-sessions/a.desktop", "logs in on the desktop"),
        ("usr/share/zsh/site-functions/add-zsh-hook", "completes a command"),
        ("usr/bin/c", "none of the files you were shown names it"),
        ("usr/bin/mount.a", "start one of this name"),
        ("usr/src/a-1/dkms.conf", "dkms"),
        ("var/lib/foo/a", "does not know"),
        ("var/spool/cron/root", "cron runs"),
    ] {
        let item = found(text(path, "made")).unwrap().unwrap_or_else(|| panic!("{path}"));
        assert!(item.why.contains(why), "{path}: {}", item.why);
        assert_eq!((item.path[1..].to_string(), item.text.as_deref()), (path.to_string(), Some("made")));
        assert!(as_shown(found(text(path, "shown"))), "{path}");
        assert!(found(Holds::link(path, "/usr/bin/a")).unwrap().is_some(), "{path}");
    }
}

#[test]
fn a_directory_is_a_package_s_own_by_its_name_and_when_no_other_has_it() {
    let asked = |names: &[&str], theirs: &[&str], path: &str| {
        !all_of(names, theirs, &[program(path, 0o755)]).unwrap().is_empty()
    };
    assert!(!asked(&["foo-git"], &[], "usr/lib/foo/a") && !asked(&["Foo-bin"], &[], "usr/share/foo/a"));
    assert!(!asked(&["foo-bin-git"], &[], "usr/lib/Foo/a") && !asked(&["x", "foo"], &[], "usr/lib/foo/a"));
    assert!(asked(&["foo-git"], &[], "usr/lib/foo-tools/a") && asked(&["foo"], &[], "usr/lib/foo"));
    assert!(
        asked(&["foo"], &["usr/lib/foo"], "usr/lib/foo/a") && !asked(&["foo"], &["usr/lib/foo"], "usr/share/foo/a")
    );
    // Whatever a package calls itself.
    for (name, path) in [
        ("systemd-git", "usr/lib/systemd/a"),
        ("credstore", "usr/lib/credstore/a.b"),
        ("NetworkManager", "usr/lib/NetworkManager/dispatcher.d/a"),
        ("environment.d", "usr/lib/environment.d/a.conf"),
        ("tmpfiles.d", "usr/lib/tmpfiles.d/a.conf"),
        ("python3.14", "usr/lib/python3.14/site.py"),
        ("fish", "usr/share/fish/vendor_conf.d/a.fish"),
        ("security", "usr/lib/security/pam_a.so"),
    ] {
        assert!(!all_of(&[name], &[], &[text(path, "made")]).unwrap().is_empty(), "{path}");
    }
    let node = "usr/lib/node_modules/@a/b";
    assert!(asked(&["foo"], &[node], &format!("{node}/c.js")) && asked(&["foo"], &[], "usr/lib/node_modules/a.js"));
    // Python takes these before `six.py`, or for what it was compiled to.
    let site = "usr/lib/python3.14/site-packages";
    let built = format!("six.cpython-314-{}-linux-gnu.so", std::env::consts::ARCH);
    for path in ["six/__init__.py", "six.abi3.so", &built, "__pycache__/six.cpython-314.pyc"] {
        for theirs in ["six.py", &built] {
            assert!(asked(&["foo"], &[&format!("{site}/{theirs}")], &format!("{site}/{path}")), "{path}, {theirs}");
        }
        assert!(!asked(&["foo"], &[&format!("{site}/sixty.py")], &format!("{site}/{path}")), "{path}");
    }
}

#[test]
fn many_files_of_one_directory_are_one_question() {
    let holds = |count: usize| -> Vec<Holds> {
        let dir = Holds { mode: 0o750, ..Holds::of("opt/bar", Directory) };
        [dir].into_iter().chain((0..count).map(|n| text(&format!("opt/bar/{n}"), "made"))).collect()
    };
    assert_eq!(all(&holds(8)).unwrap().iter().filter(|i| i.files.is_none()).count(), 8);
    let mut many = holds(9);
    many.push(text("etc/foo.conf", "made"));
    let items = all(&many).unwrap();
    assert_eq!(items.iter().map(|i| &i.path[..]).collect::<Vec<_>>(), ["/opt/bar/", "/etc/foo.conf"]);
    let dir = &items[0];
    assert_eq!((dir.files, dir.size, dir.mode.as_str()), (Some(9), 36, "0750"));
    let list: Vec<&str> = dir.text.as_deref().unwrap().lines().collect();
    assert_eq!((list.len(), list[8]), (9, "0644 root:root (0:0)          4 /opt/bar/8"));

    // Another content of the same size is another question.
    many[3].bytes = b"mada".to_vec();
    let other = &all(&many).unwrap()[0];
    assert_eq!((&other.text, other.size), (&dir.text, dir.size));
    assert_ne!(other.sha256, dir.sha256);
    // What root goes by, what has rights and a link are still seen in there.
    many[3] = program("opt/bar/2", 0o4755);
    many[4] = text("opt/bar/a.hook", "made");
    many[5] = Holds { mode: 0o666, ..text("opt/bar/4", "made") };
    many[6] = Holds::link("opt/bar/5", "/etc/shadow");
    many.extend((20..23).map(|n| text(&format!("opt/bar/{n}"), "made")));
    let items = all(&many).unwrap();
    let paths: Vec<&str> = items.iter().map(|i| &i.path[..]).collect();
    assert_eq!(paths, ["/opt/bar/", "/opt/bar/2", "/opt/bar/a.hook", "/etc/foo.conf"]);
    assert!(items[0].why.ends_with("1 of them can be changed by others than root"), "{}", items[0].why);
    assert!(items[0].text.as_deref().unwrap().contains("/opt/bar/5 -> /etc/shadow\n"));
}

#[test]
fn a_directory_that_nobody_can_be_told_the_use_of_is_asked_about_when_it_is_empty() {
    let dir = |path: &str| Holds::of(path, Directory);
    for path in [
        "usr/share/foo",
        "usr/lib/foo/a",
        "usr/share/doc",
        "usr/bin",
        "usr/share/zsh/site-functions",
        "opt/foo",
        "var/lib/foo",
        "var/cache/foo",
        "var/cache/foo/a",
    ] {
        assert_eq!(found(dir(path)), Ok(None), "{path}");
    }
    for path in
        ["var/lib/bar", "var/lib/systemd", "etc/foo", "opt/bar", "run/foo", "usr/lib/bar", "srv/foo", "var/log/foo"]
    {
        let item = found(dir(path)).unwrap().unwrap_or_else(|| panic!("{path}"));
        assert!(item.why.ends_with("it is empty"), "{path}: {}", item.why);
        let filled = all(&[dir(path), text(&format!("{path}/a"), "shown")]);
        assert_eq!(filled.unwrap().iter().map(|i| &i.path[1..]).collect::<Vec<_>>(), [format!("{path}/a")]);
    }
    let theirs = all_of(&["foo"], &["var/lib/foo"], &[dir("var/lib/foo")]).unwrap();
    assert_eq!(theirs.len(), 1, "another package keeps its state there");
}

#[test]
fn a_link_is_asked_about_with_what_the_package_has_there() {
    let link = Holds::link("etc/profile.d/foo.sh", "/usr/share/foo/a.sh");
    let says = |holds: Holds| all(&[link.clone(), holds]).unwrap().remove(0).text;
    assert_eq!(says(text("usr/share/foo/a.sh", "made")).as_deref(), Some("made"));
    assert_eq!(says(program("usr/share/foo/a.sh", 0o755)), None);
}

#[test]
fn more_than_anybody_can_be_shown_is_refused() {
    let large = "x".repeat(1 << 20);
    let holds: Vec<Holds> = (0..32).map(|n| text(&format!("etc/{n}"), &large)).collect();
    assert_eq!(all(&holds[..31]).unwrap().len(), 31);
    assert!(all(&holds).unwrap_err().contains("more than anybody can be asked about"));
    let links: Vec<Holds> = (0..32).map(|n| Holds::link(&format!("etc/{n}"), "/usr/share/foo/a")).collect();
    let err = all(&[links, vec![text("usr/share/foo/a", &large)]].concat()).unwrap_err();
    assert!(err.contains("more than anybody can be asked about"), "{err}");
    // Of the files of one directory only the list is shown.
    let holds: Vec<Holds> = (0..40).map(|n| text(&format!("opt/bar/{n}"), &large)).collect();
    assert_eq!(all(&holds).unwrap().len(), 1);
}

/// A program of root's that has done without one of these runs it from the install on.
#[test]
fn a_program_is_asked_about_under_a_name_that_root_s_look_for() {
    let named = "install -Dm755 a \"$pkgdir/usr/bin/a\"; ln -s a $pkgdir/usr/bin/mount.ntfs /usr/bin/request-key\n\
                 cp b ${pkgdir}/usr/bin/b-tool_2.x+y@z";
    let asked = |name: &str, path: &str| {
        let found = all_shown(&[("PKGBUILD", named)], &[name], &[], &[program(path, 0o755)]).unwrap();
        found.first().map(|item| item.why.clone())
    };
    // Also when it is named, or the package is called that.
    for name in [
        "mount.ntfs",
        "umount.foo",
        "fsck.foo",
        "mkfs.foo",
        "request-key",
        "key.dns_resolver",
        "cifs.idmap",
        "sendmail",
        "bridge-stp",
        "sss_cache",
        "hotplug",
    ] {
        for package in ["foo", name] {
            for link in [false, true] {
                let path = format!("usr/bin/{name}");
                let holds = if link { Holds::link(&path, "foo") } else { program(&path, 0o755) };
                let found = all_shown(&[("PKGBUILD", named)], &[package], &[], &[holds]).unwrap();
                assert!(found[0].why.contains("start one of this name"), "{package}, {name}: {found:?}");
            }
        }
    }
    let untied = "none of the files you were shown names it";
    for (package, path) in [
        ("foo", "usr/bin/git-foo"),
        ("foo", "usr/bin/foobar"),
        ("foo", "usr/bin/fo"),
        ("foo", "usr/bin/a.sh"),
        ("foo", "usr/bin/b"),
        ("foo", "usr/bin/b-tool_2"),
        ("foo", "usr/bin/core_perl/bar"),
        ("foo-tools", "usr/bin/foo"),
    ] {
        assert!(asked(package, path).is_some_and(|why| why.contains(untied)), "{package}, {path}");
    }
    for (package, path) in [
        ("foo", "usr/bin/a"),
        ("foo", "usr/bin/b-tool_2.x+y@z"),
        ("foo", "usr/bin/foo"),
        ("Foo-git", "usr/bin/foo"),
        ("foo", "usr/bin/Foo-cli"),
        ("foo", "usr/bin/foo_x"),
        ("foo", "usr/bin/foo.sh"),
        ("foo", "usr/bin/vendor_perl/foo"),
        ("git-foo", "usr/bin/git-foo"),
        // Not in the directory where they are looked for.
        ("foo", "usr/lib/foo/mount.ntfs"),
    ] {
        assert_eq!(asked(package, path), None, "{package}, {path}");
    }
    assert!(asked("foo", "usr/bin/foo/a").is_some(), "no such directory is in PATH");
    let many: Vec<Holds> = (0..9).map(|n| program(&format!("usr/bin/x{n}"), 0o755)).collect();
    let many = all(&[many, vec![program("usr/bin/fsck.x", 0o755)]].concat()).unwrap();
    assert_eq!(
        many.iter().map(|i| (&i.path[..], i.files)).collect::<Vec<_>>(),
        [("/usr/bin/", Some(9)), ("/usr/bin/fsck.x", None)]
    );
    assert!(many[0].why.contains(untied));
}

#[test]
fn a_completion_waits_only_for_a_program_of_the_same_package() {
    let asked = |path: &str, says: &str, programs: &[&str]| {
        let programs = programs.iter().map(|name| program(&format!("usr/bin/{name}"), 0o755));
        let holds: Vec<Holds> = [text(path, says)].into_iter().chain(programs).collect();
        let found = all_of(&["foo"], &[], &holds).unwrap();
        found.into_iter().any(|item| item.path[1..] == *path)
    };
    let [bash, zsh, fish] = [
        "usr/share/bash-completion/completions",
        "usr/share/zsh/site-functions",
        "usr/share/fish/vendor_completions.d",
    ];
    for (dir, before, behind, says) in [
        (bash, "", "", "x"),
        (bash, "", ".bash", "x"),
        (fish, "", ".fish", "x"),
        (zsh, "_", "", "#compdef foo\nx"),
        (zsh, "_", "", "#compdef foo foo-cli=foo _foo\nx"),
        (zsh, "_", "", "#compdef\tfoo\nx"),
    ] {
        let path = |name: &str| format!("{dir}/{before}{name}{behind}");
        assert!(!asked(&path("foo"), says, &["foo", "foo-cli"]), "{path:?}", path = path("foo"));
        assert!(asked(&path("foo"), says, &["foo-cli"]), "{}", path("foo"));
        assert!(asked(&path("sudo"), says, &["foo", "foo-cli"]), "{}", path("sudo"));
        assert!(asked(&path("a/foo"), says, &["foo", "foo-cli"]), "{}", path("a/foo"));
    }
    for path in [format!("{fish}/foo"), format!("{zsh}/foo"), format!("{bash}/foo.fish"), format!("{bash}/_foo")] {
        assert!(asked(&path, "#compdef foo", &["foo"]), "{path}");
    }
    // zsh goes by what the first line says.
    for says in [
        "#compdef foo sudo",
        "#compdef foo _sudo",
        "#compdef sudo",
        "#compdef sudo=foo",
        "#compdef\tfoo\tsudo",
        "#compdef -p foo",
        "#compdef -default-",
        "#compdef -P *",
        "#autoload +X",
        // The completion of another package can call these by name.
        "#autoload",
        "#autoload\nx",
        "#compdef",
        "# foo\n#compdef foo",
        "x",
        "",
    ] {
        assert!(asked(&format!("{zsh}/_foo"), says, &["foo"]), "{says}");
    }
    assert!(asked(&format!("{zsh}/_foo"), &format!("#compdef foo{}", " ".repeat(5000)), &["foo"]));
    // A program of the same name does not make zsh's own function the package's.
    for name in ["main_complete", "normal", "files", "gnu_generic", "sd_machines", "systemd", "webbrowser"] {
        assert!(asked(&format!("{zsh}/_{name}"), &format!("#compdef {name}"), &[name]), "{name}");
        assert!(!asked(&format!("{fish}/{name}.fish"), "x", &[name]), "{name}");
    }
    // Nor does it make a command of the shell's own that.
    for (path, says, name) in [
        (format!("{bash}/history"), "x", "history"),
        (format!("{bash}/source.bash"), "x", "source"),
        (format!("{bash}/until"), "x", "until"),
        (format!("{fish}/string.fish"), "x", "string"),
        (format!("{fish}/man.fish"), "x", "man"),
        (format!("{fish}/fish_sigtrap_handler.fish"), "x", "fish_sigtrap_handler"),
        (format!("{zsh}/_echo"), "#compdef echo", "echo"),
        // These are there once a module is loaded.
        (format!("{bash}/stat"), "x", "stat"),
        (format!("{bash}/lcut.bash"), "x", "lcut"),
        (format!("{zsh}/_chmod"), "#compdef chmod", "chmod"),
        (format!("{zsh}/_zf_rm"), "#compdef zf_rm", "zf_rm"),
        (format!("{zsh}/_foo"), "#compdef foo cd", "cd"),
        // A context of zsh, and what bash loads before there is a command.
        (format!("{zsh}/_foo"), "#compdef foo -default-", "-default-"),
        (format!("{bash}/_EmptycmD_"), "x", "_EmptycmD_"),
    ] {
        assert!(asked(&path, says, &["foo", name]), "{path}, {says}");
        assert!(asked(&path, says, &["foo"]) || path.ends_with("_foo"), "{path}");
    }
    let foo = program("usr/bin/foo", 0o755);
    let completion = text(&format!("{zsh}/_a"), "#compdef a");
    for other in [
        Holds::link(&format!("{zsh}/_foo"), "/etc/a"),
        Holds::hard(&format!("{zsh}/_foo"), &completion.path),
        // zsh splits words at a NUL as well.
        Holds::file(&format!("{zsh}/_foo"), b"#compdef foo=\0sudo\n"),
    ] {
        let found = all(&[foo.clone(), program("usr/bin/a", 0o755), completion.clone(), other]).unwrap();
        assert_eq!(found.iter().map(|i| &i.path[1..]).collect::<Vec<_>>(), [format!("{zsh}/_foo")]);
    }
}

/// `/usr/bin/sudo` in a PKGBUILD says nothing of a file in a directory of perl, and a shell that completes `sudo` starts
/// the other one.
#[test]
fn a_program_is_known_by_its_path_and_not_by_its_name() {
    let names = |shown: &str, theirs: &[&str], holds: &[Holds]| -> Vec<String> {
        let found = all_shown(&[("PKGBUILD", shown)], &["foo"], theirs, holds).unwrap();
        sorted(found.into_iter().map(|i| i.path[1..].to_string()))
    };
    let completions = |name: &str| {
        [
            text(&format!("usr/share/bash-completion/completions/{name}"), "x"),
            text(&format!("usr/share/zsh/site-functions/_{name}"), &format!("#compdef {name}\n")),
            text(&format!("usr/share/fish/vendor_completions.d/{name}.fish"), "x"),
        ]
    };
    let paths = |holds: &[Holds]| sorted(holds.iter().map(|h| h.path.clone()));
    for dir in ["core_perl", "site_perl", "vendor_perl"] {
        let inside = format!("usr/bin/{dir}/sudo");
        let holds = [&[program(&inside, 0o755)], &completions("sudo")[..]].concat();
        for theirs in [&["usr/bin/sudo"][..], &[]] {
            assert_eq!(names("/usr/bin/sudo -v", theirs, &holds), paths(&holds), "{dir}, {theirs:?}");
        }
        // Named itself it waits, unless there is another. It is still not the first one of its name in PATH.
        assert_eq!(names(&format!("$pkgdir/{inside}"), &[], &holds), paths(&holds[1..]));
        assert_eq!(names(&format!("$pkgdir/{inside}"), &["usr/bin/sudo"], &holds), paths(&holds));
        // The same the other way around, for the package's own name as well.
        for name in ["shasum", "foo"] {
            let holds = [&[program(&format!("usr/bin/{name}"), 0o755)], &completions(name)[..]].concat();
            assert!(names("/usr/bin/shasum", &[], &holds).is_empty());
            assert_eq!(names("/usr/bin/shasum", &[&format!("usr/bin/{dir}/{name}")], &holds), paths(&holds));
            for local in ["usr/local/bin", "usr/local/sbin"] {
                let found = names("/usr/bin/shasum", &[&format!("{local}/{name}")], &holds);
                assert_eq!(found, paths(&holds[1..]), "a shell starts the one in {local}");
            }
        }
        // What is behind a link there is in PATH from then on.
        let link = Holds::link(&format!("usr/bin/{dir}"), "/usr/lib/foo");
        assert_eq!(names(&format!("/usr/bin/{dir}"), &[], &[link]), [format!("usr/bin/{dir}")]);
    }
    // Another package at the same path, such as the variant that this one takes the place of, pacman sees for itself.
    let holds = [&[program("usr/bin/foo", 0o755)], &completions("foo")[..]].concat();
    assert!(names("", &["usr/bin/foo"], &holds).is_empty());
    let found = all_of(&["foo"], &["usr/bin/core_perl/a"], &[program("usr/bin/a", 0o755)]).unwrap();
    assert!(found[0].why.contains("another directory of PATH"), "{}", found[0].why);
    let found = found_in_path("usr/bin/vendor_perl");
    assert!(found.contains("look for programs in a directory"), "{found}");

    let named = |shown: &str| names(shown, &[], &[program("usr/bin/a", 0o755)]).is_empty();
    for shown in [
        "/usr/bin/a",
        "usr/bin/a",
        "#!/usr/bin/a\n",
        "x > \"$pkgdir/usr/bin/a\"",
        "\"$pkgdir\"/usr/bin/a;",
        "${pkgdir}//usr/bin/a",
        "Exec=/usr/bin/a %U",
        "/usr/bin/b:/usr/bin/a",
    ] {
        assert!(named(shown), "{shown}");
    }
    for shown in [
        "a",
        "/usr/bin/",
        "/usr/sbin/a",
        "/bin/a",
        "/sbin/a",
        "/opt/x/bin/a",
        "/opt/usr/bin/a",
        "$srcdir/x/usr/bin/a",
        "$x-1/usr/bin/a",
        "x$/opt/usr/bin/a",
        "../usr/bin/a",
        "/usr/local/bin/a",
        "/usr/bin/vendor_perl/a",
        "/usr/bin/a/b",
        "/usr/bin/ab",
        "/usr/bin/a$x",
        "/usr/bin/a{b,c}",
        "/usr/bin/a*",
        "/usr/bin/a\u{e9}",
    ] {
        assert!(!named(shown), "{shown}");
    }
}

fn sorted(paths: impl Iterator<Item = String>) -> Vec<String> {
    paths.collect::<std::collections::BTreeSet<_>>().into_iter().collect()
}

fn found_in_path(path: &str) -> String {
    found(Holds::link(path, "/usr/lib/foo")).unwrap().unwrap().why
}

/// A file or a word can stand for a second command, which is another program.
#[test]
fn a_completion_of_two_names_is_asked_about_when_one_is_of_somebody_else() {
    let foo = program("usr/bin/foo", 0o755);
    for (path, says, other) in [
        ("usr/share/bash-completion/completions/foo.bash", "x", "foo.bash"),
        ("usr/share/zsh/site-functions/_foo", "#compdef foo _foo", "_foo"),
    ] {
        let holds = [foo.clone(), text(path, says)];
        assert_eq!(all(&holds), Ok(vec![]), "{path}");
        for dir in ["usr/bin", "usr/bin/vendor_perl", "usr/local/bin"] {
            let found = all_of(&["foo"], &[&format!("{dir}/{other}")], &holds).unwrap();
            assert_eq!(found.iter().map(|i| &i.path[1..]).collect::<Vec<_>>(), [path], "{dir}");
        }
    }
    let sudo = [program("usr/bin/foo.bash", 0o755), text("usr/share/bash-completion/completions/foo.bash", "x")];
    assert_eq!(all(&sudo).unwrap().len(), 1, "bash loads it for foo, which the package does not have");
}

/// The first lines are kept until the package was read once.
#[test]
fn more_first_lines_than_fit_in_the_memory_are_asked_about() {
    let line = format!("#compdef {}", "foo ".repeat(1000));
    let of = |n: usize| {
        [program(&format!("usr/bin/foo-{n}"), 0o755), text(&format!("usr/share/zsh/site-functions/_foo-{n}"), &line)]
    };
    let holds: Vec<Holds> = [program("usr/bin/foo", 0o755)].into_iter().chain((0..300).flat_map(of)).collect();
    let fit = (1 << 20) / line.len();
    let found = all(&holds).unwrap();
    assert_eq!((found.len(), found[0].files), (1, Some(300 - fit as u64)));
}

/// `systemd-logind` goes by the name of an empty file, and a unit runs whatever it was shown as.
#[test]
fn a_shown_file_is_asked_about_where_it_is_put() {
    let linger = found(text("var/lib/systemd/linger/root", "")).unwrap().unwrap();
    assert!(!linger.shown && linger.why.contains("at every boot"), "{linger:?}");
    let unit = found(text("etc/systemd/system/x.service", "shown")).unwrap().unwrap();
    assert!(unit.shown && unit.why.contains("systemd"), "{unit:?}");
    assert_eq!((unit.mode.as_str(), unit.owner.as_str()), ("0644", "root:root (0:0)"));
    assert!(as_shown(found(text("etc/sudoers.d/a", "shown"))));
    assert!(!found(text("etc/sudoers.d/a", "")).unwrap().unwrap().shown);
    assert!(!found(program("etc/a", 0o755)).unwrap().unwrap().shown, "nobody was shown the logo as text");
    assert!(!found(Holds::link("etc/a", "/usr/bin/a")).unwrap().unwrap().shown);
}

#[test]
fn a_directory_in_opt_waits_when_nothing_else_in_the_package_acts() {
    let asked = |names: &[&str], theirs: &[&str], holds: &[Holds]| -> Vec<String> {
        all_of(names, theirs, holds).unwrap().into_iter().map(|i| i.path[1..].to_string()).collect()
    };
    let inside = program("opt/foo/bin/foo", 0o755);
    let one = std::slice::from_ref(&inside);
    let link = Holds::link("usr/bin/foo", "/opt/foo/bin/foo");
    let desktop = text("usr/share/applications/foo.desktop", "Exec=/opt/foo/bin/foo");
    assert!(asked(&["foo"], &[], &[inside.clone(), link, desktop, Holds::of("opt/foo/x", Directory)]).is_empty());
    assert!(asked(&["foo-bin"], &[], one).is_empty() && asked(&["foo-git-bin"], &[], one).is_empty());
    assert!(asked(&["foo-bin"], &[], &[text("opt/foo-bin/a", "x")]).is_empty());
    // Another package has something in there, or it is somewhere else.
    assert_eq!(asked(&["foo"], &["opt/foo/"], one), ["opt/foo/bin/foo"]);
    // Whatever else acts may start it, and an install script runs as root.
    for acts in [
        text("usr/lib/systemd/system/foo.service", "[Service]\nExecStart=/opt/foo/bin/foo"),
        text("usr/lib/systemd/system/foo.service", "shown"),
        text("etc/ld.so.conf.d/foo.conf", "/opt/foo/lib"),
        text("etc/profile.d/foo.sh", "PATH=/opt/foo/bin:$PATH"),
        Holds::link("etc/xdg/autostart/foo.desktop", "/opt/foo/foo.desktop"),
        text("usr/share/libalpm/hooks/foo.hook", "Exec = /opt/foo/bin/foo"),
        text("usr/bin/bar", "exec /opt/foo/bin/foo"),
        Holds::link("usr/lib/bar/plugin.so", "/opt/foo/lib/plugin.so"),
        text("opt/bar/a", "x"),
    ] {
        for holds in [[inside.clone(), acts.clone()], [acts.clone(), inside.clone()]] {
            let found = asked(&["foo"], &[], &holds);
            assert!(found.contains(&inside.path) && found.contains(&acts.path) && found.len() == 2, "{found:?}");
        }
    }
    assert_eq!(asked(&["foo"], &[], &[text("opt/foo/a.hook", "x"), inside.clone()]).len(), 2);
    assert_eq!(asked(&["foo"], &[], &[text(".INSTALL", "shown"), inside.clone()]), ["opt/foo/bin/foo"]);
    assert!(asked(&["foo"], &[], &[text(".INSTALL", "shown"), program("usr/lib/foo/a", 0o755)]).is_empty());
    assert_eq!(asked(&["foo", "foo-daemon"], &[], one).len(), 1, "the other package can have what starts it");
    // What has rights of its own is still asked about, and nothing beside it.
    let setuid = program("opt/foo/sandbox", 0o4755);
    let can = program("opt/foo/ping", 0o755).with("LIBARCHIVE.xattr.security.capability", b"AQAAAoAA");
    let device = Holds::of("opt/foo/disk", Block);
    let loose = Holds { mode: 0o666, ..text("opt/foo/log", "x") };
    assert_eq!(
        asked(&["foo"], &[], &[inside.clone(), setuid, can, device, loose]),
        ["opt/foo/sandbox", "opt/foo/ping", "opt/foo/disk", "opt/foo/log"]
    );
    for (name, path) in [
        ("foo", "opt/Foo/a"),
        ("Foo", "opt/foo/a"),
        ("foo", "opt/foo./a"),
        ("foo", "opt/foo.d/a"),
        ("foo", "opt/foobar/a"),
        ("foo", "opt/foo"),
        ("foo-tools", "opt/foo/a"),
        ("foo", "usr/opt/foo/a"),
        ("cni", "opt/cni/bin/bridge"),
        ("containerd-bin", "opt/containerd/lib/a.so"),
        ("VirtualBox", "opt/VirtualBox/a.so"),
        ("local", "opt/local/lib/bash/a"),
        ("bin", "opt/bin/a"),
        ("systemd", "opt/systemd/a"),
        ("tmpfiles.d", "opt/tmpfiles.d/a"),
    ] {
        assert_eq!(asked(&[name], &[], &[text(path, "x")]), [path], "{name}");
    }
}
