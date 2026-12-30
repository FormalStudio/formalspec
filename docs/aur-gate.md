# The gate for built AUR packages

`fspec-gate` is what a package built from the AUR goes through before pacman gets it. fspec uses it, and so can any
program that builds such packages and installs them as root: it needs no spec, no `fspec.lock` and no `/var/lib/fspec`,
and has no other fspec crate among its dependencies. [aur-places.md](aur-places.md) says what is asked about and why,
[design.md](design.md) how the archive is written.

It answers one question: may pacman have this package file, after somebody was shown these files? The answer is the one
archive to install, or all in it that somebody has to say yes to first. It asks nobody and prints nothing.

```rust
let build = Build { base: "foo", names: &names };
let built = Built { file: &made, owner: Some(asker), build };
match check(&built, &shown, &dir, &Machine::live(), yes.as_deref())? {
    Answer::Install(file) => { /* pacman -U -- <file> */ }
    Answer::Ask(unseen) => { /* show unseen.items, and call again with Some(&unseen.id()?) after a yes */ }
}
```

| Given | What it is |
| --- | --- |
| `Built::file` | `<name>-<version>-<rel>-<arch>.pkg.tar`, as makepkg leaves it with `PKGEXT=.pkg.tar`. Any compression is refused. It is opened once, and neither a link nor anything but a plain file is |
| `Built::owner` | The account the file has to be of. A caller with more rights than who asks gives the uid of who asks, or it would read any file for anybody |
| `Build` | The `pkgbase`, and the `pkgname` of each package the PKGBUILD makes. From the files that were shown, not from the built file |
| `Shown` | The bytes of each file that somebody was shown, as they are in the AUR's commit, by name: the PKGBUILD, the install scripts and the rest. Only files that were shown as text, and from before the build, which can change its own copy |
| `dir` | A directory of the account that calls, where nobody else can write. Every directory above it has to be such a one too, which is not looked at |
| `Machine` | The root of the system and how to run `pacman` and `pacman-conf` there. `Machine::live()` is this one, by `/usr/bin` and with an empty environment. It runs `pacman-conf DBPath`, `CacheDir`, `GPGDir` and `HookDir`, `pacman -Qqo` and `pacman -Ql`, which only read |
| `yes` | The id of the `Unseen` that somebody agreed to, or `None` |

## Who may call it, and what it writes

It has to be the account that then runs pacman, so root: what another account can write to between the answer and the
install is not what was judged. It runs none of the package's code, and changes nothing on the system. It writes one file:
`<dir>/packed-<name>-<version>-<rel>-<arch>.pkg.tar.zst` with mode 0644, first as `<dir>/.aur-part`. Two calls for one
`dir` at a time are not supported. The file stays after both answers, and the caller removes it.

An error is a refusal, and says why (`{e:#}` has all of it): a member that is not known, an install script that was not
shown, a hook or unit that nobody can be shown, a directory root goes by that others can change, more than fits on the
disk of `dir` or in the bounds of the memory. There is no yes to those.

## The yes

`Unseen` has the package, its version, the name and sha256 of the archive and every item: path, why it is asked about,
mode, owner, size, sha256, where a link leads, the text, the number of files when it stands for a directory, and whether
the text was in one of the `Shown` files. It goes through serde, so it can be sent to whoever asks.

`Unseen::id()` is a sha256 over all of it. A caller sends the items to the side that has the user, and gets the id back.
That side computes the id from the items it showed and does not pass on one it was told. With `yes`, `check` first judges
the archive that is still in `dir`, and takes it only when its id is the yes. Otherwise it writes the archive anew from
`Built::file` and judges that. Another build, another file, or a machine on which another package has come to own a
directory gives `Ask` again. So the question and the install can be in one process or in two.

## What lies in `dir`

pacman gets an archive that was made from the `Built::file` of this call, or the one whose question the yes of this call
answers. Nothing else that lies in `dir` is taken, whatever its name is. "Left" is a file there under the name of this
package's archive, from any build before:

| Left in `dir` | `yes` | What is judged | What `check` answers |
| --- | --- | --- | --- |
| Nothing | None | The build of now | `Install` of it when it asks nothing, or `Ask` |
| Nothing | Its id | The build of now | `Install` of it |
| Nothing | Another id | The build of now | `Install` of it when it asks nothing, or `Ask` |
| Anything | None | The build of now, which takes the place of what was left | As with nothing left |
| An archive that asks, with the id of the yes | Its id | What was left. `Built::file` is not opened and can be gone or another build | `Install` of what was left |
| An archive that asks, with another id | Any | What was left, then the build of now in its place | As with nothing left |
| An archive that asks nothing | Any | What was left, then the build of now in its place | As with nothing left |
| What can not be judged: half an archive, one with an install script that was not shown | Any | The same | As with nothing left |
| A link, or a file that others can write to | Any | The build of now, which takes its place | As with nothing left |

When the build of now can not be read or is refused, that is an error, also when something was left. The test for the first
eight is `what_lies_in_the_directory_is_only_taken_for_the_yes_to_it` in
[helper.rs](../crates/fspec-gate/tests/helper.rs): six kinds of what is left, four of a yes and three of a build, each with
each. The last row is at its end.

The name says nothing about the build, and it need not: the id has the sha256 of the archive in it. With a hash of the
build in the name, the archive that somebody said yes to could not be found any more once the build had changed. As every
call writes to the same name, only the last answer for a package counts, and an `Install` from before an `Ask` does not.

[helper.rs](../crates/fspec-gate/tests/helper.rs) calls it this way.

## Rules for a caller

- Give pacman the path in the last `Answer::Install` and no other file, and nothing that `Ask` was the answer to since.
- Check every package of a transaction before the first is installed. pacman takes them in one `-U`.
- Show an item's `path`, `link` and `text` with control characters spelled out. A package chooses them.
- Dependencies from the AUR are built packages as well. Each goes through `check` with the files of its own commit.
