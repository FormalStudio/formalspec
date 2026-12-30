//! Packages as a build could leave them.

use tar::EntryType::{self, Block, Char, Link, Regular, Symlink};

/// The file that says what a package is.
pub const INFO: &str = ".PKGINFO";

/// A file in a package, as its header has it.
#[derive(Clone)]
pub struct Holds {
    pub path: String,
    pub kind: EntryType,
    pub mode: u32,
    pub ids: (u64, u64),
    pub names: (&'static str, &'static str),
    pub mtime: u64,
    pub device: (u32, u32),
    /// `None` for that of `bytes`.
    pub size: Option<u64>,
    pub bytes: Vec<u8>,
    pub to: String,
    pub more: Vec<(&'static str, Vec<u8>)>,
}

impl Holds {
    pub fn of(path: &str, kind: EntryType) -> Holds {
        Holds {
            path: path.into(),
            kind,
            mode: 0o644,
            ids: (0, 0),
            names: ("root", "root"),
            mtime: 0,
            device: (0, 0),
            size: None,
            bytes: vec![],
            to: String::new(),
            more: vec![],
        }
    }

    pub fn file(path: &str, bytes: &[u8]) -> Holds {
        Holds::of(path, Regular).holding(bytes)
    }

    pub fn link(path: &str, to: &str) -> Holds {
        Holds { to: to.into(), ..Holds::of(path, Symlink) }
    }

    pub fn hard(path: &str, to: &str) -> Holds {
        Holds { to: to.into(), ..Holds::of(path, Link) }
    }

    pub fn holding(self, bytes: impl AsRef<[u8]>) -> Holds {
        Holds { bytes: bytes.as_ref().to_vec(), ..self }
    }

    pub fn with(mut self, key: &'static str, value: &[u8]) -> Holds {
        self.more.push((key, value.to_vec()));
        self
    }
}

pub fn text(path: &str, text: &str) -> Holds {
    Holds::file(path, text.as_bytes())
}

pub fn program(path: &str, mode: u32) -> Holds {
    Holds { mode, ..Holds::file(path, b"\x7fELF\0") }
}

/// The tar a build could leave with `holds` in it.
pub fn packed(holds: &[Holds]) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    for h in holds {
        tar.append_pax_extensions(h.more.iter().map(|(key, value)| (*key, value.as_slice()))).unwrap();
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(h.kind);
        header.set_mode(h.mode);
        header.set_size(h.size.unwrap_or(h.bytes.len() as u64));
        header.set_username(h.names.0).unwrap();
        header.set_groupname(h.names.1).unwrap();
        header.set_uid(h.ids.0);
        header.set_gid(h.ids.1);
        header.set_mtime(h.mtime);
        if matches!(h.kind, Char | Block) {
            header.set_device_major(h.device.0).unwrap();
            header.set_device_minor(h.device.1).unwrap();
        }
        // As it is: the setters refuse the paths that matter here.
        header.as_mut_bytes()[..h.path.len()].copy_from_slice(h.path.as_bytes());
        header.as_mut_bytes()[157..157 + h.to.len()].copy_from_slice(h.to.as_bytes());
        header.set_cksum();
        tar.append(&header, h.bytes.as_slice()).unwrap();
    }
    tar.into_inner().unwrap()
}
