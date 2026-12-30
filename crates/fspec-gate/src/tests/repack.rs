//! That the archive pacman gets has what fspec read in the build's, and that anything else is refused.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};

use sha2::{Digest, Sha256};
use tar::EntryType::{self, Block, Char, Continuous, Directory, Fifo, GNULongName, GNUSparse, XGlobalHeader};

use super::crafted::{Holds, INFO, packed, program, text};
use crate::repack::{Kept, Packed, check_end, fits, members, read, write};

fn foo() -> Holds {
    text(INFO, "pkgname = foo\npkgver = 1:2.0-1\n")
}

fn repacked(package: &[u8]) -> Result<Vec<u8>, String> {
    members(package, "foo", "1:2.0-1", Vec::new()).map_err(|e| format!("{e:#}"))
}

fn with(holds: Holds) -> Result<Vec<u8>, String> {
    repacked(&packed(&[foo(), holds]))
}

struct Read1 {
    kind: EntryType,
    header: tar::Header,
    to: String,
    more: BTreeMap<String, String>,
    bytes: Vec<u8>,
}

fn listed(package: &[u8]) -> BTreeMap<String, Read1> {
    let mut all = BTreeMap::new();
    for entry in tar::Archive::new(package).entries().unwrap() {
        let mut entry = entry.unwrap();
        let more = entry.pax_extensions().unwrap().into_iter().flatten().map(|e| {
            let e = e.unwrap();
            (e.key().unwrap().to_string(), e.value().unwrap().to_string())
        });
        let more = more.collect();
        let mut bytes = vec![];
        entry.read_to_end(&mut bytes).unwrap();
        let header = entry.header().clone();
        let to = String::from_utf8(entry.link_name_bytes().unwrap_or_default().into_owned()).unwrap();
        let path = String::from_utf8(entry.path_bytes().into_owned()).unwrap();
        assert!(all.insert(path, Read1 { kind: header.entry_type(), header, to, more, bytes }).is_none());
    }
    all
}

#[test]
fn every_member_is_in_the_new_archive_as_it_was() {
    let long = format!("opt/{}/é file", "x".repeat(120));
    let device = Holds { device: (8, 1), mode: 0o660, ..Holds::of("dev/a", Block) };
    let owned = Holds { ids: (3_000_000, 50), names: ("ana", "games"), mode: 0o2750, ..program("usr/bin/foo", 0) };
    let holds = [
        text(".BUILDINFO", "format = 2\n"),
        foo(),
        text(".MTREE", "#mtree\n./usr/bin/other type=file\n"),
        text(".INSTALL", "true"),
        Holds::of("usr/", Directory),
        Holds { mode: 0o700, ..Holds::of("usr/share", Directory) },
        owned.with("uid", b"3000000"),
        Holds::hard("usr/bin/bar", "usr/bin/foo"),
        Holds::link("usr/bin/link", "../a b\\c"),
        Holds::link("usr/bin/far", &"y".repeat(100)),
        text("short", "z").with("path", long.as_bytes()).with("hdrcharset", b"BINARY"),
        device,
        Holds { device: (1, 3), ..Holds::of("dev/b", Char) },
        Holds::of("run/a", Fifo),
        // As bsdtar writes each, once with a line break in it.
        text("caps", "")
            .with("SCHILY.xattr.security.capability", b"\n\0")
            .with("LIBARCHIVE.xattr.security.capability", b"CgA"),
        text("marked", "").with("SCHILY.xattr.user.a", b"b").with("SCHILY.acl.access", b"user::rwx"),
        Holds { mtime: 1_700_000_000, ..text("time", "") },
    ];
    let made = repacked(&packed(&holds)).unwrap();
    let all = listed(&made);
    let has = |path: &str| all.get(path).unwrap_or_else(|| panic!("{path}: {:?}", all.keys()));
    assert_eq!(all.len(), holds.len());
    assert_eq!((has("usr/").kind, has("usr/share/").header.mode().unwrap()), (Directory, 0o700));
    let foo = has("usr/bin/foo");
    assert_eq!(
        (foo.header.uid().unwrap(), foo.header.gid().unwrap(), foo.header.mode().unwrap()),
        (3_000_000, 50, 0o2750)
    );
    assert_eq!((foo.header.username().unwrap(), foo.header.groupname().unwrap()), (Some("ana"), Some("games")));
    assert_eq!((foo.bytes.as_slice(), foo.more.len()), (&b"\x7fELF\0"[..], 0));
    assert_eq!((has("usr/bin/bar").kind, has("usr/bin/bar").to.as_str()), (EntryType::Link, "usr/bin/foo"));
    assert_eq!((has("usr/bin/link").to.as_str(), has("usr/bin/far").to.len()), ("../a b\\c", 100));
    assert_eq!((has(&long).bytes.as_slice(), has(&long).more["hdrcharset"].as_str()), (&b"z"[..], "BINARY"));
    assert_eq!(has("dev/a").header.device_major().unwrap(), Some(8));
    assert_eq!((has("dev/b").kind, has("run/a").kind), (Char, Fifo));
    assert_eq!(has("caps").more, [("LIBARCHIVE.xattr.security.capability".to_string(), "CgA".to_string())].into());
    assert_eq!(has("marked").more, [("LIBARCHIVE.xattr.user.a".to_string(), "Yg".to_string())].into());
    assert_eq!(has("time").header.mtime().unwrap(), 1_700_000_000);

    let mut mtree = String::new();
    flate2::read::GzDecoder::new(has(".MTREE").bytes.as_slice()).read_to_string(&mut mtree).unwrap();
    let lines: Vec<&str> = mtree.lines().collect();
    assert_eq!((lines[0], lines.len()), ("#mtree", holds.len()), "{mtree}");
    assert!(!mtree.contains("other"), "the build's own list says what pacman leaves out: {mtree}");
    let elf = elf_hash();
    for line in [
        "./usr time=0.0 mode=644 uid=0 gid=0 type=dir".to_string(),
        format!("./usr/bin/foo time=0.0 mode=2750 uid=3000000 gid=50 type=file size=5 sha256digest={elf}"),
        format!("./usr/bin/bar time=0.0 mode=644 uid=0 gid=0 type=file size=5 sha256digest={elf}"),
        "./usr/bin/link time=0.0 mode=644 uid=0 gid=0 type=link link=../a\\040b\\134c".to_string(),
        "./dev/a time=0.0 mode=660 uid=0 gid=0 type=block device=native,8,1".to_string(),
    ] {
        assert!(lines.contains(&line.as_str()), "{line}\n{mtree}");
    }
    assert!(mtree.contains("/\\303\\251\\040file time"), "{mtree}");

    assert_eq!(repacked(&made).unwrap(), made, "there is one way to write each");
}

pub(super) fn elf_hash() -> String {
    Sha256::digest(b"\x7fELF\0").iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn a_file_is_read_back_and_nothing_may_follow_it() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("foo.pkg.tar.zst");
    let package = packed(&[foo(), Holds::file("usr/a", &vec![7; 300_000])]);
    // What a run that was killed left there.
    std::fs::write(dir.path().join(".aur-part"), "x").unwrap();
    write(package.as_slice(), package.len() as u64, ("foo", "1:2.0-1"), &file).unwrap();
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    assert_eq!(std::os::unix::fs::PermissionsExt::mode(&file.metadata().unwrap().permissions()) & 0o777, 0o644);
    let all = |file| {
        let mut tar = tar::Archive::new(read(file)?);
        let count = tar.entries()?.map(Result::unwrap).count();
        check_end(tar.into_inner()).map(|()| count)
    };
    assert_eq!(all(&file).unwrap(), 3);
    let mut tar = vec![];
    read(&file).unwrap().read_to_end(&mut tar).unwrap();
    assert_eq!(tar, repacked(&package).unwrap());
    let kept = std::fs::read(&file).unwrap();
    for more in [kept.as_slice(), b"x"] {
        std::fs::write(&file, [kept.as_slice(), more].concat()).unwrap();
        assert!(all(&file).unwrap_err().to_string().contains("goes on behind its end"));
    }
    std::fs::write(&file, &kept[..kept.len() - 9]).unwrap();
    assert!(read(&file).unwrap().read_to_end(&mut vec![]).is_err());
}

#[test]
fn a_package_is_compressed_a_piece_at_a_time() {
    let package = packed(&[foo(), Holds::file("usr/a", &(0..200_000u32).map(|n| (n % 251) as u8).collect::<Vec<_>>())]);
    let whole = repacked(&package).unwrap();
    let made = members(package.as_slice(), "foo", "1:2.0-1", Packed::new(vec![], 10_000)).unwrap().finish().unwrap();
    let frames = made.windows(4).filter(|w| *w == [0x28, 0xb5, 0x2f, 0xfd]).count();
    assert_eq!(frames, whole.len().div_ceil(10_000));
    let mut back = vec![];
    Kept::new(made.as_slice()).unwrap().read_to_end(&mut back).unwrap();
    assert_eq!(back, whole);
}

/// Takes so many bytes, as a disk that is full then.
struct Room(usize);

impl Write for Room {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self.0.checked_sub(bytes.len()).ok_or(io::ErrorKind::StorageFull)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_package_that_does_not_fit_is_an_error_and_leaves_nothing() {
    let package = packed(&[foo(), Holds::file("usr/a", &[7; 50_000])]);
    let into = |room| -> anyhow::Result<Room> {
        Ok(members(package.as_slice(), "foo", "1:2.0-1", Packed::new(Room(room), 10_000))?.finish()?)
    };
    assert!(into(1 << 20).is_ok());
    assert!(format!("{:#}", into(20).err().unwrap()).contains("no storage space"));

    fits(10, 10).unwrap();
    assert!(fits(11, 10).is_err());
    let dir = tempfile::tempdir().unwrap();
    let to = dir.path().join("foo.pkg.tar.zst");
    // A file with a hole that no disk has the room for takes none on that of the build.
    let err = write(package.as_slice(), 1 << 62, ("foo", "1:2.0-1"), &to).unwrap_err().to_string();
    assert!(err.contains("MiB left for it"), "{err}");
    assert!(write(&package[..30_000], 30_000, ("foo", "1:2.0-1"), &to).is_err());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn a_name_longer_than_linux_takes_is_refused() {
    let deep = |length: usize| "a/".repeat(length / 2 + 1)[..length].to_string();
    let named = |path: String| with(text("a", "").with("path", path.as_bytes()));
    let leads = |to: String| with(Holds::link("a", "").with("linkpath", to.as_bytes()));
    named(deep(4095)).unwrap();
    named(format!("opt/{}", "x".repeat(255))).unwrap();
    leads(deep(4095)).unwrap();
    for path in [deep(4097), deep(1_000_001), format!("opt/{}", "x".repeat(256))] {
        assert!(named(path).unwrap_err().contains("longer than Linux takes"));
    }
    assert!(leads(deep(4097)).unwrap_err().contains("is a link to a name"));
    assert!(with(text("a", "").with("path", &[b'x'; 1 << 20])).unwrap_err().contains("cannot be read"));
}

/// A tar of links with names of 4000 letters that never ends.
struct Endless {
    made: u32,
    now: io::Cursor<Vec<u8>>,
}

impl Read for Endless {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        if self.now.position() == self.now.get_ref().len() as u64 {
            self.made += 1;
            let part = format!("{}/", "x".repeat(249)).repeat(16);
            let link = Holds::link("a", "b").with("path", format!("{part}{}", self.made).as_bytes());
            let mut tar = packed(&[link]);
            tar.truncate(tar.len() - 1024);
            self.now = io::Cursor::new(tar);
        }
        self.now.read(into)
    }
}

#[test]
fn more_names_than_fit_in_the_memory_are_refused() {
    let endless = Endless { made: 0, now: io::Cursor::new(vec![]) };
    let err = members(packed(&[foo()])[..1024].chain(endless), "foo", "1:2.0-1", io::sink()).unwrap_err();
    assert!(err.to_string().contains("more files than fspec can look at"), "{err}");
}

#[test]
fn a_member_that_fspec_does_not_know_all_about_is_refused() {
    let over = |path: &str, set: fn(&mut Holds)| {
        let mut holds = text(path, "x");
        set(&mut holds);
        holds
    };
    for (holds, why) in [
        // What bsdtar leaves out of a copy, and pacman installs or takes for another owner.
        (Holds { ids: (1 << 32, 0), ..text("opt/a", "") }, "is of a uid there cannot be"),
        (Holds { ids: (0, u64::from(u32::MAX)), ..text("opt/a", "") }, "is of a gid there cannot be"),
        (text("opt/a", "").with("uid", b"4294967296"), "is of a uid there cannot be"),
        (Holds { mtime: 1 << 40, ..text("opt/a", "") }, "has a mode, a time or"),
        (Holds { mode: 0o100_644, ..text("opt/a", "") }, "has a mode, a time or"),
        (Holds::of("opt/a", EntryType::new(b'Q')), "is of a kind that fspec does not know"),
        (Holds::of("opt/a", Continuous), "is of a kind that fspec does not know"),
        (Holds::of("opt/a", GNUSparse), "is of a kind that fspec does not know"),
        (Holds::of("opt/a", GNULongName), "is of a kind that fspec does not know"),
        (Holds::of("opt/a", XGlobalHeader), "is of a kind that fspec does not know"),
        (text("GNUSparseFile.0/a", "").with("GNU.sparse.name", b"a"), "has the attribute GNU.sparse.name"),
        (text("a", "").with("SCHILY.xattr.security.ima", b"a"), "has the attribute SCHILY.xattr.security.ima"),
        (text("a", "").with("SCHILY.xattr.user.a b", b"a"), "has the attribute"),
        (text("a", "").with("comment", b"a"), "has the attribute comment"),
        (text("a", "").with("LIBARCHIVE.xattr.user.a", b"?"), "has the attribute"),
        (text("a", "").with("SCHILY.xattr.user.a", b"a").with("LIBARCHIVE.xattr.user.a", b"Yg"), "user.a twice"),
        (text("a", "").with("path", b"b").with("path", b"c"), "path is there twice"),
        (text("a", "x").with("size", b"2"), "has two sizes"),
        // What pacman writes into the file a link leads to.
        (Holds::hard("opt/z", INFO).holding("x"), "is no plain file and has a content"),
        (Holds::link("opt/z", "a").holding("x"), "is no plain file and has a content"),
        (Holds::of("opt/z", Directory).holding("x"), "is no plain file and has a content"),
        (Holds::hard("opt/z", "etc/passwd"), "is a second name of /etc/passwd"),
        (Holds::hard("opt/z", INFO), "is a second name of /.PKGINFO"),
        (Holds::hard("opt/z", "./opt/a"), "is a second name of /./opt/a"),
        // Names that are not the ones pacman looks for.
        (text("./opt/a", ""), "is not the plain path"),
        (text("/opt/a", ""), "is not the plain path"),
        (text("opt//a", ""), "is not the plain path"),
        (text("opt/./a", ""), "is not the plain path"),
        (text("opt/../a", ""), "is not the plain path"),
        (text("opt/a/", ""), "is not the plain path"),
        (Holds::of("./", Directory), "is not the plain path"),
        (text("", ""), "is not the plain path"),
        (text(".a", ""), "is nothing pacman installs"),
        (text(".a/b", ""), "is nothing pacman installs"),
        (Holds::link(".INSTALL", "opt/a"), "is nothing pacman installs"),
        (text("a", "").with("path", b"opt/a\n%BACKUP%"), "whose name is not text"),
        (text("a", "").with("path", b"caf\xe9"), "whose name is not text"),
        (Holds::link("a", "").with("linkpath", b"b\x1b"), "is a link to a name that is not text"),
        (Holds::link("a", ""), "is a link to a name that is not text"),
        // The account of the build could change what pacman runs when the package goes.
        (Holds { ids: (1000, 0), ..text(".INSTALL", "true") }, "is not of root"),
        (over("opt/a", |h| h.size = Some(5000)), "ends before its size"),
    ] {
        let place = holds.path.clone();
        let err = with(holds).expect_err(&format!("{place}: {why}"));
        assert!(err.contains(why), "{place}: {err}");
    }
}

#[test]
fn members_that_are_in_each_others_way_are_refused() {
    let (a, dir) = (text("opt/a", "x"), Holds::of("opt/a", Directory));
    let link = Holds::link("opt/a", "/etc/pacman.d");
    for (holds, why) in [
        (vec![a.clone(), a.clone()], "it has /opt/a twice"),
        (vec![a.clone(), dir.clone()], "it has /opt/a twice"),
        (vec![dir.clone(), dir], "it has /opt/a twice"),
        (vec![link.clone(), text("opt/a/b", "")], "its /opt/a/b is in /opt/a, which is no directory"),
        (vec![text("opt/a/b", ""), link.clone()], "its /opt/a is a directory too"),
        (vec![text("opt/a-b", ""), text("opt/a/b", ""), text("opt/a0", ""), link], "its /opt/a is a directory too"),
        (vec![Holds::hard("opt/z", "opt/a"), a], "is a second name of /opt/a"),
        (vec![foo()], "it has /.PKGINFO twice"),
    ] {
        let err = repacked(&packed(&[vec![foo()], holds].concat())).expect_err(why);
        assert!(err.contains(why), "{err}");
    }
}

#[test]
fn only_a_whole_tar_of_this_very_package_is_taken() {
    let good = packed(&[foo(), text("a", "x")]);
    repacked(&good).unwrap();
    repacked(&[good.as_slice(), &[0; 10240]].concat()).unwrap();
    let mtree = b"#mtree\n./.PKGINFO type=file contents=/etc/passwd\n".repeat(20);
    let zst = ruzstd::encoding::compress_to_vec(good.as_slice(), ruzstd::encoding::CompressionLevel::Fastest);
    for (package, why) in [
        (mtree, "it is no tar"),
        (zst, "it is no tar"),
        (vec![], "it has no .PKGINFO"),
        ([good.as_slice(), good.as_slice()].concat(), "it goes on behind its end"),
        (packed(&[text("a", "x")]), "it has no .PKGINFO"),
        (packed(&[text(INFO, "pkgname = sudo\npkgver = 1:2.0-1\n")]), "and its file name foo"),
        (packed(&[text(INFO, "pkgname = foo\npkgver = 1:2.0-1\npkgname = sudo\n")]), "says pkgname = foo and sudo"),
        (packed(&[text(INFO, "pkgname = foo\npkgver = 3-1\n")]), "and its file name 1:2.0-1"),
        (packed(&[text(INFO, "pkgname = foo\npkgver = 1:2.0-1\n\0")]), "is not text"),
    ] {
        let err = repacked(&package).expect_err(why);
        assert!(err.contains(why), "{why}: {err}");
    }
    let mut old = packed(&[foo()]);
    let magic = 257..265;
    old[magic].fill(0);
    let sum: u32 = old[..148].iter().chain(&old[156..512]).map(|b| u32::from(*b)).sum::<u32>() + 256;
    old[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    assert!(repacked(&old).unwrap_err().contains("not the kind of tar that makepkg writes"));
}

/// The account of the build can go on writing to its file while it is read.
#[test]
fn only_as_much_is_read_as_there_was_room_for() {
    let dir = tempfile::tempdir().unwrap();
    let to = dir.path().join("foo.pkg.tar.zst");
    let mut package = packed(&[foo()]);
    let size = package.len() as u64;
    package.extend(vec![0; 1 << 20]);
    let mut left = package.as_slice();
    write(&mut left, size, ("foo", "1:2.0-1"), &to).unwrap();
    assert_eq!(left.len(), 1 << 20);
}
