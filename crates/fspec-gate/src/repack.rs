//! The one archive there is of a package built from the AUR. The build's own can be anything libarchive reads, and
//! pacman finds more in such a file than a check of it does. So fspec takes the members out of it that it knows
//! everything about, refuses it over any other, and writes them into an archive of its own. That one is shown, hashed,
//! kept and given to pacman, and nobody looks at the build's again.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use ruzstd::decoding::{FrameDecoder, StreamingDecoder};
use ruzstd::encoding::{CompressionLevel, compress_to_vec};
use sha2::{Digest, Sha256};
use tar::{EntryType, Header};

/// What pacman reads for itself and does not install. It has no other names with a dot in front, and passes over them.
const PKGINFO: &str = ".PKGINFO";
const MTREE: &str = ".MTREE";
pub(crate) const INSTALL: &str = ".INSTALL";
const OWN: [&str; 5] = [PKGINFO, ".BUILDINFO", MTREE, INSTALL, ".CHANGELOG"];

/// More than any of [`OWN`] takes, and less than fills the memory.
const MAX_OWN: u64 = 16 << 20;
/// More than the names and attributes of a file take: Linux has 64 KiB for all of the last.
const MAX_MORE: u64 = 1 << 20;
/// What Linux takes for a path, and for a name in one. pacman cannot install what is longer.
const MAX_PATH: usize = 4095;
const MAX_NAME: usize = 255;
/// For the names of all members and the list of them. A package of half a million files stays below it.
const MAX_LISTED: usize = 512 << 20;
/// What is compressed at a time.
const CHUNK: usize = 8 << 20;
/// What fits in the 11 octal digits of a time.
const MAX_TIME: u64 = (1 << 33) - 1;
/// What fits in the 7 octal digits of a device number.
const MAX_DEVICE: u32 = (1 << 21) - 1;

/// What is being written, beside the package file it becomes.
const PART: &str = ".aur-part";

/// One member, with all that pacman takes from it.
struct Member {
    path: String,
    kind: EntryType,
    mode: u32,
    uid: u32,
    gid: u32,
    user: String,
    group: String,
    mtime: u64,
    size: u64,
    /// Where a link leads.
    to: Option<String>,
    device: (u32, u32),
    attributes: BTreeMap<String, Vec<u8>>,
}

/// Writes the members of the tar `from`, which takes `size` bytes, as the package file `to`: the package `name` at
/// `version`.
pub(crate) fn write(from: impl Read, size: u64, (name, version): (&str, &str), to: &Path) -> Result<()> {
    let dir = to.parent().context("a package file is in a directory")?;
    // With its holes filled, which is what the members are written as.
    fits(size, room(dir)?)?;
    // One name, so what a run that was killed left there is gone with the next.
    match fs::remove_file(dir.join(PART)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e).context("removing what an earlier run left"),
        _ => {}
    }
    let part = tempfile::Builder::new().prefix(PART).rand_bytes(0).tempfile_in(dir)?;
    // The account of the build can go on writing to it.
    let packed = members(from.take(size), name, version, Packed::new(part, CHUNK))?.finish();
    let part = packed.with_context(|| format!("writing {}", to.display()))?;
    part.as_file().set_permissions(fs::Permissions::from_mode(0o644))?;
    part.as_file().sync_all()?;
    part.persist(to).with_context(|| format!("writing {}", to.display()))?;
    Ok(())
}

/// Fails for a package that would leave no room on the disk.
pub(crate) fn fits(size: u64, room: u64) -> Result<()> {
    if size > room {
        bail!("it is {} MiB, and there are {} MiB left for it", size >> 20, room >> 20);
    }
    Ok(())
}

/// The bytes that are free on the disk `dir` is on.
fn room(dir: &Path) -> Result<u64> {
    let path = CString::new(dir.as_os_str().as_bytes())?;
    let mut disk = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: statvfs reads the path up to its NUL, and has written `disk` when it returns 0.
    let disk = unsafe {
        if libc::statvfs(path.as_ptr(), disk.as_mut_ptr()) != 0 {
            return Err(io::Error::last_os_error())
                .with_context(|| format!("asking for the room in {}", dir.display()));
        }
        disk.assume_init()
    };
    #[allow(clippy::unnecessary_cast)] // They are 32 bits wide on some systems.
    Ok((disk.f_bavail as u64).saturating_mul(disk.f_frsize as u64))
}

/// Compresses what is written to it into `to`, as one zstd frame after another. The encoder keeps all it makes of a frame
/// in memory, and panics when its input cannot be read or its output not be written.
pub(crate) struct Packed<W> {
    to: W,
    chunk: Vec<u8>,
    size: usize,
}

impl<W: Write> Packed<W> {
    pub fn new(to: W, size: usize) -> Packed<W> {
        Packed { to, chunk: Vec::new(), size }
    }

    fn pack(&mut self) -> io::Result<()> {
        if !self.chunk.is_empty() {
            self.to.write_all(&compress_to_vec(self.chunk.as_slice(), CompressionLevel::Fastest))?;
            self.chunk.clear();
        }
        Ok(())
    }

    pub fn finish(mut self) -> io::Result<W> {
        self.pack()?;
        self.to.flush()?;
        Ok(self.to)
    }
}

impl<W: Write> Write for Packed<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = bytes.len().min(self.size - self.chunk.len());
        self.chunk.extend_from_slice(&bytes[..n]);
        if self.chunk.len() == self.size {
            self.pack()?;
        }
        Ok(n)
    }

    /// Only [`Packed::finish`] ends a frame early.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The content of every zstd frame of `from`, one after another.
pub(crate) struct Kept<R: Read> {
    frame: Option<StreamingDecoder<R, FrameDecoder>>,
}

impl<R: BufRead> Kept<R> {
    pub fn new(from: R) -> io::Result<Kept<R>> {
        Ok(Kept { frame: Some(StreamingDecoder::new(from).map_err(io::Error::other)?) })
    }
}

impl<R: BufRead> Read for Kept<R> {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        while let Some(frame) = &mut self.frame {
            let n = frame.read(into)?;
            if n > 0 || into.is_empty() {
                return Ok(n);
            }
            let mut rest = self.frame.take().map(StreamingDecoder::into_inner).ok_or(io::ErrorKind::UnexpectedEof)?;
            if !rest.fill_buf()?.is_empty() {
                self.frame = Some(StreamingDecoder::new(rest).map_err(io::Error::other)?);
            }
        }
        Ok(0)
    }
}

/// The tar in a file that [`write`] made.
pub(crate) fn read(file: &Path) -> Result<Kept<BufReader<File>>> {
    let from = BufReader::new(File::open(file).with_context(|| format!("reading {}", file.display()))?);
    Kept::new(from).with_context(|| format!("unpacking {}", file.display()))
}

/// Fails when a file that [`read`] has read has more than that.
pub(crate) fn check_end(package: impl Read) -> Result<()> {
    only_zeros(package).context("it goes on behind its end")
}

fn only_zeros(mut rest: impl Read) -> Result<()> {
    let mut bytes = vec![0; 1 << 16];
    loop {
        match rest.read(&mut bytes)? {
            0 => return Ok(()),
            n if bytes[..n].iter().any(|b| *b != 0) => bail!("it goes on behind its end"),
            _ => {}
        }
    }
}

/// [`write`] without the compression.
pub(crate) fn members<W: Write>(from: impl Read, name: &str, version: &str, to: W) -> Result<W> {
    let mut from = tar::Archive::new(from);
    let mut to = tar::Builder::new(to);
    let mut listed = Listed::default();
    let mut more = None;
    for entry in from.entries().context(NO_TAR)?.raw(true) {
        let mut entry = entry.context(NO_TAR)?;
        if entry.header().as_ustar().is_none() {
            bail!("it is not the kind of tar that makepkg writes");
        }
        if entry.header().entry_type().is_pax_local_extensions() {
            if more.is_some() || entry.size() > MAX_MORE {
                bail!("a file in it has attributes that cannot be read");
            }
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes)?;
            more = Some(attributes(&bytes).context("a file in it has attributes that cannot be read")?);
            continue;
        }
        let member = Member::of(entry.header(), more.take().unwrap_or_default())?;
        listed.claim(&member)?;
        if !OWN.contains(&member.path.as_str()) {
            let hash = append(&mut to, &member, &mut entry)?;
            listed.add(&member, &hash)?;
            continue;
        }
        // It says which members pacman installs, so it has to be of the ones that are here.
        if member.path == MTREE {
            continue;
        }
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes)?;
        if member.path == PKGINFO {
            check_info(&bytes, name, version)?;
        }
        let hash = append(&mut to, &member, bytes.as_slice())?;
        listed.add(&member, &hash)?;
    }
    if more.is_some() {
        bail!("it ends in the attributes of a file that is not there");
    }
    // Something behind the end is for a reader that goes on where this one stops.
    only_zeros(from.into_inner())?;
    if !listed.kinds.contains_key(PKGINFO) {
        bail!("it has no {PKGINFO}");
    }
    let list = listed.packed()?;
    append(&mut to, &Member::own(MTREE, list.len() as u64), list.as_slice())?;
    Ok(to.into_inner()?)
}

const NO_TAR: &str = "it is no tar that can be read to its end";

/// Fails unless pacman takes the package for `name` at `version`. It goes by the last line of each, and this by there
/// being one.
fn check_info(info: &[u8], name: &str, version: &str) -> Result<()> {
    let info = String::from_utf8_lossy(info);
    if info.contains(['\0', '\r']) {
        bail!("its {PKGINFO} is not text");
    }
    for (key, want) in [("pkgname = ", name), ("pkgver = ", version)] {
        let said: Vec<&str> = info.split('\n').filter_map(|l| l.strip_prefix(key)).collect();
        if said != [want] {
            bail!("its {PKGINFO} says {}{}, and its file name {want}", key, said.join(" and ").escape_debug());
        }
    }
    Ok(())
}

/// The members so far, and the list of them that pacman installs by.
#[derive(Default)]
struct Listed {
    kinds: BTreeMap<String, EntryType>,
    /// What all of this takes of [`MAX_LISTED`].
    size: usize,
    /// The size and hash of each plain file, which a second name of it has too.
    files: BTreeMap<String, (u64, String)>,
    lines: String,
}

impl Listed {
    /// Fails when `m` would take the place of another member, or be reached through one that is no directory.
    fn claim(&mut self, m: &Member) -> Result<()> {
        let shown = m.path.escape_debug();
        if self.kinds.insert(m.path.clone(), m.kind).is_some() {
            bail!("it has /{shown} twice");
        }
        // Its path here, in the list and with the hash, each byte of a name there as four.
        self.size += 400 + 6 * m.path.len() + 4 * m.to.as_ref().map_or(0, String::len);
        if self.size > MAX_LISTED {
            bail!("it has more files than fspec can look at");
        }
        let inside = format!("{}/", m.path);
        let next = self.kinds.range(inside.clone()..).next();
        if !m.kind.is_dir() && next.is_some_and(|(path, _)| path.starts_with(&inside)) {
            bail!("its /{shown} is a directory too");
        }
        for (at, _) in m.path.match_indices('/') {
            let dir = &m.path[..at];
            if self.kinds.get(dir).is_some_and(|kind| !kind.is_dir()) {
                bail!("its /{shown} is in /{}, which is no directory", dir.escape_debug());
            }
        }
        Ok(())
    }

    fn add(&mut self, m: &Member, hash: &str) -> Result<()> {
        let Member { mode, uid, gid, mtime, .. } = m;
        write!(self.lines, "./{} time={mtime}.0 mode={mode:o} uid={uid} gid={gid}", listed(&m.path))?;
        let to = m.to.as_deref().unwrap_or_default();
        match m.kind {
            EntryType::Symlink => writeln!(self.lines, " type=link link={}", listed(to))?,
            EntryType::Directory => writeln!(self.lines, " type=dir")?,
            EntryType::Fifo => writeln!(self.lines, " type=fifo")?,
            EntryType::Char => writeln!(self.lines, " type=char device=native,{},{}", m.device.0, m.device.1)?,
            EntryType::Block => writeln!(self.lines, " type=block device=native,{},{}", m.device.0, m.device.1)?,
            _ => {
                let file = match m.kind {
                    EntryType::Link => self.files.get(to).cloned().with_context(|| second_name(&m.path, to))?,
                    _ => (m.size, hash.to_string()),
                };
                writeln!(self.lines, " type=file size={} sha256digest={}", file.0, file.1)?;
                if !OWN.contains(&m.path.as_str()) {
                    self.files.insert(m.path.clone(), file);
                }
            }
        }
        Ok(())
    }

    fn packed(&self) -> Result<Vec<u8>> {
        let mut out = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        out.write_all(b"#mtree\n")?;
        out.write_all(self.lines.as_bytes())?;
        Ok(out.finish()?)
    }
}

pub(crate) fn second_name(path: &str, to: &str) -> String {
    format!(
        "its /{} is a second name of /{}, so nobody can be shown what is in there after the install",
        path.escape_debug(),
        to.escape_debug()
    )
}

/// `text` as an mtree has it, where a space ends a name.
fn listed(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'/' | b'.' | b'_' | b'-' | b'+' | b',' | b':' | b'@' => {
                out.push(char::from(b));
            }
            _ => out += &format!("\\{b:03o}"),
        }
    }
    out
}

impl Member {
    fn own(path: &str, size: u64) -> Member {
        Member {
            path: path.into(),
            kind: EntryType::Regular,
            mode: 0o644,
            uid: 0,
            gid: 0,
            user: "root".into(),
            group: "root".into(),
            mtime: 0,
            size,
            to: None,
            device: (0, 0),
            attributes: BTreeMap::new(),
        }
    }

    /// The member `header` starts, or why pacman could take it for something else than it says.
    fn of(header: &Header, mut more: BTreeMap<String, Vec<u8>>) -> Result<Member> {
        let kind = header.entry_type();
        let path = more.remove("path").unwrap_or_else(|| header.path_bytes().into_owned());
        let path = text(path).context("it has a file whose name is not text")?;
        let named = if kind.is_dir() { path.strip_suffix('/').unwrap_or(&path) } else { path.as_str() }.to_string();
        if path.len() > MAX_PATH || named.split('/').any(|part| part.len() > MAX_NAME) {
            bail!("it has a file with a name longer than Linux takes");
        }
        let shown = path.escape_debug();
        if named.split('/').any(|part| matches!(part, "" | "." | "..")) {
            bail!("its {shown} is not the plain path of a file in it");
        }
        if named.starts_with('.') && !(OWN.contains(&named.as_str()) && kind.is_file()) {
            bail!("its {shown} is nothing pacman installs");
        }
        let known = kind.is_file()
            || kind.is_dir()
            || kind.is_symlink()
            || kind.is_hard_link()
            || kind.is_character_special()
            || kind.is_block_special()
            || kind.is_fifo();
        if !known {
            bail!("its {shown} is of a kind that fspec does not know");
        }
        let size = header.entry_size()?;
        if !kind.is_file() && size != 0 {
            // What comes with a hard link pacman writes into the file it leads to.
            bail!("its {shown} is no plain file and has a content");
        }
        if OWN.contains(&named.as_str()) && size > MAX_OWN {
            bail!("its {shown} is too large to read");
        }
        let link = more.remove("linkpath").or_else(|| header.link_name_bytes().map(|to| to.into_owned()));
        let to = match kind.is_symlink() || kind.is_hard_link() {
            true => {
                let to = text(link.unwrap_or_default()).filter(|to| !to.is_empty() && to.len() <= MAX_PATH);
                Some(to.with_context(|| format!("its {shown} is a link to a name that is not text"))?)
            }
            false => None,
        };
        let mut id = |key: &str, there: u64| -> Result<u32> {
            let id = match more.remove(key) {
                Some(id) => std::str::from_utf8(&id)?.parse()?,
                None => there,
            };
            // The last one means to leave the owner as it is.
            let id = u32::try_from(id).ok().filter(|id| *id != u32::MAX);
            id.with_context(|| format!("its {shown} is of a {key} there cannot be"))
        };
        let (uid, gid) = (id("uid", header.uid()?)?, id("gid", header.gid()?)?);
        if OWN.contains(&named.as_str()) && (uid, gid) != (0, 0) {
            // pacman keeps the install script with this owner, and runs it once more when the package goes.
            bail!("its {shown} is not of root");
        }
        let mut who = |key: &str, there: Option<&[u8]>| -> Result<String> {
            let who = more.remove(key).unwrap_or_else(|| there.unwrap_or_default().to_vec());
            let who = text(who).filter(|who| who.len() < 32 && who.is_ascii());
            who.with_context(|| format!("its {shown} is of an account whose name cannot be read"))
        };
        let (user, group) = (who("uname", header.username_bytes())?, who("gname", header.groupname_bytes())?);
        let (mode, mtime) = (header.mode()?, header.mtime()?);
        // Some leave these empty for a file that is no device.
        let device = match kind.is_character_special() || kind.is_block_special() {
            true => (header.device_major()?.unwrap_or_default(), header.device_minor()?.unwrap_or_default()),
            false => (0, 0),
        };
        if mode > 0o7777 || mtime > MAX_TIME || device.0.max(device.1) > MAX_DEVICE {
            bail!("its {shown} has a mode, a time or a device number that cannot be read");
        }
        if more.remove("size").is_some_and(|said| said != size.to_string().into_bytes()) {
            bail!("its {shown} has two sizes");
        }
        // The names are read as the bytes they are, whatever this says, and the ACL is nothing pacman sets.
        for of_no_use in ["hdrcharset", "SCHILY.acl.access", "SCHILY.acl.default"] {
            more.remove(of_no_use);
        }
        let mut attributes = BTreeMap::new();
        for (key, value) in more {
            let unknown = || format!("its {shown} has the attribute {}, which fspec does not know", key.escape_debug());
            let (name, value) = match key.strip_prefix("LIBARCHIVE.xattr.") {
                Some(name) => {
                    let end = value.iter().rposition(|b| *b != b'=').map_or(0, |at| at + 1);
                    (name, STANDARD_NO_PAD.decode(&value[..end]).with_context(unknown)?)
                }
                None => (key.strip_prefix("SCHILY.xattr.").with_context(unknown)?, value),
            };
            let plain = name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
            let harmless = name.starts_with("user.") || matches!(name, "security.capability" | "btrfs.compression");
            if !plain || !harmless {
                bail!(unknown());
            }
            // bsdtar writes each in both ways.
            if attributes.insert(name.to_string(), value.clone()).is_some_and(|other| other != value) {
                bail!("its {shown} has the attribute {name} twice");
            }
        }
        Ok(Member { path: named, kind, mode, uid, gid, user, group, mtime, size, to, device, attributes })
    }
}

/// `None` for what is not UTF-8, and for what has a control character: pacman keeps names in a file with one a line.
fn text(bytes: Vec<u8>) -> Option<String> {
    String::from_utf8(bytes).ok().filter(|text| !text.contains(char::is_control))
}

/// The records of a pax header: a length that counts itself, a space, `key=value` and a line break.
fn attributes(mut bytes: &[u8]) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut found = BTreeMap::new();
    while !bytes.is_empty() {
        let space = bytes.iter().position(|b| *b == b' ').context("one has no length")?;
        let length: usize = std::str::from_utf8(&bytes[..space])?.parse()?;
        let record = bytes.get(space + 1..length).and_then(|r| r.strip_suffix(b"\n")).context("one has no end")?;
        let equals = record.iter().position(|b| *b == b'=').context("one has no value")?;
        let key = std::str::from_utf8(&record[..equals])?.to_string();
        if found.insert(key.clone(), record[equals + 1..].to_vec()).is_some() {
            bail!("{} is there twice", key.escape_debug());
        }
        bytes = &bytes[length..];
    }
    Ok(found)
}

/// Writes `m` in the one way there is for each, and returns the hash of its content.
fn append<W: Write>(to: &mut tar::Builder<W>, m: &Member, content: impl Read) -> Result<String> {
    let mut header = Header::new_ustar();
    header.set_entry_type(m.kind);
    header.set_mode(m.mode);
    header.set_uid(m.uid.into());
    header.set_gid(m.gid.into());
    header.set_username(&m.user)?;
    header.set_groupname(&m.group)?;
    header.set_mtime(m.mtime);
    header.set_size(m.size);
    header.set_device_major(m.device.0)?;
    header.set_device_minor(m.device.1)?;
    let mut more: Vec<(String, Vec<u8>)> = Vec::new();
    let mut put = |key: &str, slot: &mut [u8], name: &str| match name.len() < slot.len() && name.is_ascii() {
        true => slot[..name.len()].copy_from_slice(name.as_bytes()),
        false => {
            slot[0] = b'@';
            more.push((key.into(), name.into()));
        }
    };
    let own = header.as_ustar_mut().context("the header is of this kind")?;
    // pacman knows a directory by the slash.
    put("path", &mut own.name, &format!("{}{}", m.path, if m.kind.is_dir() { "/" } else { "" }));
    if let Some(to) = &m.to {
        put("linkpath", &mut own.linkname, to);
    }
    if !more.is_empty() {
        // Without it libarchive translates the name into the character set of whoever runs pacman, or loses it.
        more.insert(0, ("hdrcharset".into(), b"BINARY".to_vec()));
    }
    let xattr = |(name, value): (&String, &Vec<u8>)| {
        (format!("LIBARCHIVE.xattr.{name}"), STANDARD.encode(value).trim_end_matches('=').into())
    };
    more.extend(m.attributes.iter().map(xattr));
    to.append_pax_extensions(more.iter().map(|(key, value)| (key.as_str(), value.as_slice())))?;
    header.set_cksum();
    let mut content = Hashed { from: content, hash: Sha256::new(), read: 0 };
    to.append(&header, &mut content)?;
    if content.read != m.size {
        bail!("its /{} ends before its size", m.path.escape_debug());
    }
    Ok(content.hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

struct Hashed<R> {
    from: R,
    hash: Sha256,
    read: u64,
}

impl<R: Read> Read for Hashed<R> {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        let n = self.from.read(into)?;
        self.hash.update(&into[..n]);
        self.read += n as u64;
        Ok(n)
    }
}
