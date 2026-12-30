+++
title = "Packages"
description = "Pick a source for each package, pin it with fspec update, and control what gets linked onto PATH."
+++

A package is a `pkg(...)` in a host's `modules`. Its `source` says where it comes from: a
prebuilt release on GitHub, your distro's repositories, Flathub, Homebrew, npm, crates.io, a
fixed URL, or a source build. `fspec update` resolves every package to an exact version and hash
in `fspec.lock`, and `fspec apply` installs exactly that.

FormalSpec has no package collection of its own. It takes software from where upstream or your
distro already publishes it, and builds from source only when nobody ships a binary.

## Choose a source

Work down this table and stop at the first row that fits. Binaries that already exist come
first; a source build is the last resort.

| What you install | Source | Example |
| --- | --- | --- |
| A command-line tool with GitHub releases | the aqua registry (default) | `pkg("ripgrep")` |
| A tool the aqua registry lacks, or a release asset you want to pick | `github(repo)` | `pkg("fd", source = github("sharkdp/fd"))` |
| Something that belongs to the OS: drivers, daemons, shells, libraries, desktop sessions | the distro: `dnf`, `pacman`, `apt`, `xbps`, `moss`, `zypper` | `pkg("htop", source = pacman())` |
| A desktop app on Linux | `flatpak(id)` | `pkg("obsidian", source = flatpak("md.obsidian.Obsidian"))` |
| A formula or app on macOS | `brew(name)` | `pkg("wget", source = brew())` |
| A Mac app with no Linux build, on Linux through atoll | `mac(...)` | `pkg("coteditor", source = mac(github("coteditor/CotEditor", asset = "*.dmg")))` |
| A JavaScript tool | `npm(name)` | `pkg("prettier", source = npm("prettier"))` |
| A Rust crate whose GitHub releases carry binaries | `cargo(name)` | `pkg("bat", source = cargo("bat"))` |
| A file at a fixed URL: a font, an AppImage, a tarball with no releases page | `url(url)` | `pkg("bibata", source = url("https://..."))` |
| Software nobody ships a binary of | `git(url, rev)` | see [Building from source](source-builds.md) |

Some rules of thumb:

- Prefer the distro for anything that links against system libraries or plugs into the OS (a
  PAM module, a kernel module, a display manager). The distro builds it against the libraries
  the host actually has.
- Prefer the aqua registry or `github(...)` for standalone command-line tools. They are pinned
  by hash and the same bytes land on every host.
- Prefer Flatpak for GUI apps on Linux. Flathub ships one build that runs on every distro.
- One host can take a package from one source and another host from a different one. Each host
  reads its own lock entry.

```starlark
def editor(host):
    if host.platform.is_darwin:
        return pkg("zed", source = brew(cask = True))
    return pkg("zed", source = flatpak("dev.zed.Zed"))
```

## Sources

Every source builtin and its keywords are in the [builtins reference](../reference/builtins.md#sources).
This section shows each one in use.

### aqua registry

`pkg(name)` with no `source` looks the name up in the
[aqua registry](https://github.com/aquaproj/aqua-registry), which maps tool names to their
GitHub release assets for each platform.

```starlark
pkg("ripgrep"),
pkg("jq", version = "1.7.1"),
```

`aqua(name)` names the registry entry when it differs from the package name:
`pkg("rg", source = aqua("ripgrep"))`. An entry's own name wins over another entry from the same
repository: `aqua("tamasfe/taplo")` is the plain CLI, `aqua("tamasfe/taplo/full")` the full build.
Only registry entries of type `github_release` and `http` are supported.

`pkg("python")` is the exception: without a `source`, it installs CPython from
python-build-standalone.

### GitHub releases

`github("owner/repo")` takes the newest stable release and picks the asset that matches the
host's platform. When a release has several candidates, or names its assets in a way the matcher
cannot read, `asset` is a glob over the asset names:

```starlark
pkg("fd", source = github("sharkdp/fd")),
pkg("adw-gtk3", version = "6.5", source = github("lassekongo83/adw-gtk3", asset = "adw-gtk3v*.tar.xz")),
pkg("kopuz", source = github("Kopuz-org/kopuz", asset = "Kopuz_*_aarch64.dmg"), apps = ["Kopuz.app"]),
```

The matcher skips `.dmg` assets unless `asset` names one.

`prerelease = True` takes the newest published release, prerelease or not, for a project that has no
stable one yet.

### Distro packages

The distro sources install from the host's own repositories through its package manager. With
no argument, the package's name is the distro package name. A list installs several together.

```starlark
pkg("htop", source = pacman()),
pkg("toolbox", source = dnf()),
pkg("fonts", source = dnf(["google-noto-sans-fonts", "google-noto-serif-fonts"])),
pkg("nordvpn", source = zypper(repo = "nordvpn")),
```

A package no repository has, but whose project publishes a pacman package, takes that file from
`file`, a `github(...)` release or a `url(...)`:

```starlark
pkg("desk", source = pacman(file = github("you/desk", asset = "desk-*.pkg.tar.zst"))),
```

`fspec update` finds the newest release and locks the file's URL and hash. Apply checks the file
against that hash and installs it with `pacman -U`, after a `pacman -Syu` on the distros that install
that way, so pacman resolves what the package depends on. pacman owns the package, and removing the
line removes it. Such a package is always pinned: it takes no `mode = "self_managed"`, and a plan fails
until `fspec update` has locked its file. The hash is all that is checked: pacman asks for no signature on a local file unless
its `LocalFileSigLevel` requires one.

A distro source applies only on a host of that distro. A `dnf()` package on an Arch host shows
in the plan as `? no backend applies pkg:<name> on <host> (arch, systemd)`, and `apply` refuses
while any `?` line remains. On a bootc image host, distro packages go
in `image(packages = ...)` instead. The base packages of a classic distro go in
`system = fedora(packages = [...])`; see [The system layer](system-layer.md).

`zypper(repo = ...)` ties the package to a third-party `repo(...)` on openSUSE Tumbleweed. It
installs with `zypper install --from <repo>`, so a package the distro already installed switches
to that repository's build. `plan` shows the package as drifted while its installed build is
another repository's, even at the same version.

On Tumbleweed, `apply` asks zypper's solver about the new base packages before anything
changes (`zypper --no-refresh install --dry-run`), and about the new `pkg` packages together
with them when the base list changes too. Two packages that conflict, such as `rustup` and
`rust-src`, stop the apply with zypper's problem text in seconds, not after the snapshot
upgrade. A name zypper cannot find yet, from a `repo(...)` the same apply adds, is left to the
install. When the base list also drops a name, there is no dry run: the removal commits before
the adds, and a solver run cannot see it, so the install reports any conflict that is left.
zypper removes a dropped name with `--clean-deps`, which takes the packages only it pulled in,
such as the distro Rust toolchain behind `rust-src`.

Most package managers remove everything that needs the package they remove. `apply` asks them first,
and stops before anything changes when a package you still declare would go along:

```console
$ fspec apply
Error: jq needs libjq1; jq stays declared, so nothing was removed
```

Declare `libjq1` again, or take `jq` out first. On zypper, a name dropped from the base list that
another name on it needs stays installed instead, and `apply` says so. A package you never declared does go
along, and `apply` names it. pacman and xbps refuse that as well. When the package manager cannot say what
would go along, nothing is removed either, and the error has its own words.

### The AUR

```starlark
pkg("yay-bin", source = aur("yay-bin")),
```

On Arch, CachyOS and Aurora Silicon, `aur(name)` builds a package of the
[AUR](https://aur.archlinux.org) with `makepkg` and installs it with pacman. A PKGBUILD is a script
anyone can upload, so you read it before it runs:

```console
$ fspec update yay-bin
==> yay-bin 13.1.1-1 (https://aur.archlinux.org/pkgbase/yay-bin, commit 2bd1c421...)
--> PKGBUILD
  | pkgname=yay-bin
  ...
This runs as you while it builds, and as root where a .install file says so. Build it? [y/N]
```

Your yes is the commit in `fspec.lock`, with a hash of its files and those of every AUR package it
needs. `fspec apply` builds that commit on every machine, and refuses files that differ. It asks again
only about what the build made that can act before you start it. An update shows what changed since the commit
you have. A plain `fspec update` leaves AUR packages alone; name one to move it. `release_age` does not
apply to them.

- **The PKGBUILD and install scripts must be UTF-8 without NUL bytes**, since you cannot read what they
  would run otherwise. This holds for a commit `fspec.lock` already has too: an apply that has to build
  it fails until you update to a revision that corrects the file. Any other file that is not text, such
  as an icon, is listed with its size and sha256.
- **The install script is one of the files you read**, byte for byte. When the build writes or changes the
  script pacman would run as root, the package is built and not installed, and the apply fails.
  A failed apply puts the old package back only when that one passed the same comparison. One that an
  older fspec built has no record of it: fspec says so and leaves it out, and the next `fspec apply`
  compares it and installs it again.
- **What else the build made is asked about too**, unless nothing acts on it until you start or read it.
  Programs in `/usr/bin` that carry the package's name or whose path its files name, their completions,
  libraries and data in the package's own `/usr/lib/<name>` and `/usr/share/<name>`, documentation,
  icons, fonts and menu entries install without a question. So does `/opt/<name>`, when the package has
  no install script and nothing else that acts. A service, a hook, a file in `/etc`, a library in
  `/usr/lib`, a program under another name or anything in a place fspec does not know is printed after
  the build, and fspec asks before it installs. That goes for a file you read too: the question then says
  so. Many files in one directory are one entry with a list. A package that
  has these from upstream's archive asks at every new build. Without a terminal the apply fails, and
  `fspec app review` shows what to pass to `--approve-built`. The whole list, with the source of each
  place, is in [aur-places.md](https://github.com/FormalStudio/formalspec/blob/main/docs/aur-places.md).
- **What is not shown**: what the package's programs do when they run.
- **fspec writes the package file that pacman gets**, from the files it found in the one the build made.
  A build that makes something else than a plain package fails with the file it is about: a name that is
  not UTF-8, an attribute fspec does not know, an archive that is no tar.
- **The build runs as you**, never as root, so start the apply from your own account and let fspec
  ask for root. A root shell or a root timer can install a package that was built before, but not
  build one.
- **What it needs** comes from the distro's repositories, then from the AUR. What only the build needed is
  removed after it, except `base-devel`. Removing the package removes what was installed for it and
  nothing else needs. What two packages need stays until the last of them is gone.
- **A change in what it needs from the AUR** is an update of the package too: you read it, and that part
  is built again.
- **A dependency several AUR packages provide** stops the update with their names. Declare the one you
  want as a package of its own first.

### Flatpak

```starlark
pkg("obsidian", source = flatpak("md.obsidian.Obsidian")),
pkg("mangohud", source = flatpak("org.freedesktop.Platform.VulkanLayer.MangoHud/x86_64/25.08")),
pkg("beta-app", source = flatpak("org.example.App", remote = "flathub-beta")),
pkg("ladybird", source = flatpak(
    "org.ladybird.Ladybird",
    remote = "ladybird",
    repo = "https://flatpak.ladybird.org/ladybird.flatpakrepo",
)),
```

A vendor's own remote takes `repo`, its `.flatpakrepo` URL: the apply adds the remote with
`flatpak remote-add --if-not-exists` before the install, and `fspec update` reads the repo URL
from the file to lock the commit, so the host running it needs no flatpak.

A Flatpak installs system-wide (`flatpak install --system`) and is pinned to the commit in the
lock with `flatpak update --commit=`. A runtime, such as a Vulkan layer, takes the full
`id/arch/branch` form. Flatpak is Linux only. With the NVIDIA driver loaded, fspec also installs
the Flatpak GL extensions for that driver version, so Flatpak apps keep the GPU after a driver
update.

### Homebrew

```starlark
pkg("wget", source = brew()),
pkg("ghostty", source = brew(cask = True)),
pkg("sketchybar", source = brew(tap = "felixkratz/formulae")),
```

`cask = True` installs a cask instead of a formula. `tap` taps a third-party repository first
and installs the item by its full name (`felixkratz/formulae/sketchybar`), which trusts that one
item of the tap and not the whole tap. The tap stays when you remove the package. Homebrew is
macOS only.

Homebrew refuses to run as root, so brew packages install as the account that applies, in the user
scope. On a Mac several people share, `host(brew_user = "brew")` has one account own Homebrew
instead: every brew package installs as that account (`sudo -u brew -H brew install ...`) in the
system scope. See [Several people on one Mac](users-and-macos.md#share-one-homebrew).

### Mac apps

```starlark
pkg("rex", source = mac(appcast = "https://blob.superlogical.com/public/rex-app/preview/appcast.xml",
    ed_key = "jG2oqfrStpD6pfzWIBAHHbER3yTLaZWToni8eZiBzxE=")),
pkg("coteditor", source = mac(github("coteditor/CotEditor", asset = "*.dmg"))),
pkg("tool", source = mac(url("https://example.com/Tool-2.0.zip"))),
```

`mac(...)` installs a Mac app on a Linux host through [atoll](https://github.com/FormalStudio/atoll),
which runs it there. Give it the app's Sparkle `appcast`, a `github(...)` release or a `url(...)`.
`fspec update` locks the newest release in the appcast and, with `ed_key` (the app's
`SUPublicEDKey`, from its `Info.plist`), refuses a download that does not match its
`sparkle:edSignature`. A GitHub release locks the Mac build of each Linux host's CPU.

On `fspec apply`, the download is checked against the lock and handed to `atoll install` as you,
which puts the app in `~/.local/share/atoll/Applications` with a desktop file and an icon, so it
shows in the launcher like any other app. Removing the line runs `atoll uninstall` and moves the
app's own data (its preferences, `Application Support` folder and caches) to the trash. `atoll` has to
be on `PATH`; the plan says so when it is not. `mac(...)` is Linux only: on macOS, use
`github(..., asset = "*.dmg")` or `url(...)` with [`apps`](#app-bundles-apps).

The app's own Sparkle updater finds nothing under atoll, so `fspec update` is how it updates, and
`mode = "self_managed"` changes nothing for it.

### npm

```starlark
pkg("prettier", source = npm("prettier")),
pkg("vtsls", version = "0.3.0", source = npm("@vtsls/language-server")),
```

The artifact is the registry tarball. A package without runtime `dependencies` is unpacked and
its `bin` entries are linked. A package with dependencies is installed with
`npm install --omit=dev --prefix <dir>`, so the host needs `npm` on `PATH`. A Mac with Homebrew's
`node@24` (or another `node@N`) and no `npm` on `PATH` uses the one in that keg. On a new Mac the
first apply reaches these packages before Homebrew has installed Node, so it defers them and the
second apply installs them.

CI-built `git(...)` packages need `oras`. Declared as a store package, such as
`github("oras-project/oras")`, it is installed first and the same apply pulls with it. Otherwise it
has to be on `PATH`. On a new Mac that gets `oras` from Homebrew, these packages also wait for the
second apply.

### cargo

```starlark
pkg("bat", source = cargo("bat")),
```

`cargo(name)` reads the crate's version from crates.io and its binary from the GitHub releases
of the repository the crate lists. It never compiles. A crate whose releases carry no binary for
a platform fails `fspec update` with `no prebuilt for <platform>`; use `git(...)` for it instead.

### Fixed URLs

```starlark
pkg("geist-mono", source = url("https://example.com/GeistMono.tar.xz"),
    share = {"fonts/GeistMono": "."}),
pkg("beeper", source = url("https://example.com/Beeper-4.3.73-x86_64.AppImage")),
```

`url(...)` is one file or archive at an address that does not change. `fspec update` downloads
it once and records its hash. A bare executable, such as an AppImage, becomes the command named
after the package. To move to a new version, change the URL.

A download that needs reworking before it runs takes `build`, a command that reads the unpacked
download from `$FSPEC_SRC` and installs the package into `$FSPEC_OUT`:

```starlark
pkg("beeper", source = url("https://example.com/Beeper-4.3.73-x86_64.AppImage"),
    build = ["sh", "-c", "cd $FSPEC_SRC && ./beeper --appimage-extract && cp -a squashfs-root/. $FSPEC_OUT/"]),
```

It runs on the host at every install, so keep it to unpacking and small edits; anything that
compiles belongs in a `git(...)` package. Changing the command reinstalls the package.

## Lock versions with fspec update

`fspec update` asks each source for its newest release and writes the result into `fspec.lock`
next to `spec.star`. It prints one line per change:

```console
$ fspec update
+ fd 10.5.0
+ htop 3.5.3-1
+ jq 1.7.1
+ obsidian 1.14.5
+ prettier 3.9.10
+ ripgrep 15.2.0
+ wget 1.25.0
```

A line starting with `+` is a new entry, `-` an entry no host declares any more, and
`name old -> new` a version bump. `plan` and `apply` read only the lock and never ask upstream,
so the same commit installs the same bytes on every host. Commit the lock with the spec.

To update only some packages, name them:

```sh
fspec update ripgrep fd
```

The other entries stay as they are. A name no host declares fails with
``no host declares a package named `<name>` ``.

Each entry holds an artifact for every platform the hosts that declare the package run on.
`fspec plan` lists every package it would install that the lock has no artifact for, as
`pkg <name> has no artifact for <platform> in fspec.lock, run fspec update`, and `fspec apply`
stops there with the same list. The [lock file reference](../reference/lock-file.md) describes
every field.

On a Mac with Aurora Silicon, a package without an ARM build gets its x86_64 one, run by an
emulator. See [Programs without an ARM build](system-layer.md#programs-without-an-arm-build).

### Pin a version

`version` locks an exact upstream version instead of the newest:

```starlark
pkg("jq", version = "1.7.1"),
```

`version` works for aqua, github, npm, cargo, python and pypi packages. A git package pins with
its `rev` instead, and a url package with its URL.

### Hold back new releases

`release_age` on a host resolves every package to the newest release that is at least that old.
New releases then wait a few days before they reach the host, which keeps a broken or
compromised release from landing the hour it is published:

```starlark
host(name = "server", platform = "x86_64-linux", system = debian(), release_age = "3d", ...)
```

Units are `m`, `h`, `d` and `w`. When several hosts declare the same package, the longest delay
wins. `channel = "bleeding"` on a package ignores the delay for that package, and `version`
overrides it:

```starlark
pkg("claude-code", source = npm("@anthropic-ai/claude-code"), channel = "bleeding"),
```

`release_age` does not apply to packages from the distro's repositories. On openSUSE Tumbleweed it picks the snapshot
instead (see [Distro packages and caching](#distro-packages-and-caching)).

## Modes

| Mode | Behaviour |
| --- | --- |
| `pinned` (default) | The host always has the lock's version. A bumped lock shows as drift and the next `apply` installs the new version. |
| `self_managed` | FormalSpec installs the locked version once, then leaves the package alone. Later lock changes do not touch it. |

Use `self_managed` for software that updates itself, such as Steam, browsers or Claude Code:

```starlark
pkg("steam", source = flatpak("com.valvesoftware.Steam"), mode = "self_managed"),
```

A `self_managed` Flatpak installs without a pinned commit. Removing a `self_managed` package from
the spec still removes it. A [Mac app](#mac-apps) ignores the mode, since the lock is its only
updater.

## What gets linked

Packages from FormalSpec's own sources (aqua, github, npm, cargo, url, git) unpack into the
store, `/opt/fspec/store/<hash>-<name>-<version>/`, and their commands are linked into
`/opt/fspec/current/bin`. Put that directory on your `PATH`. The [paths reference](../reference/paths.md)
lists the rest of the layout.

FormalSpec decides which executables to link in this order:

1. The `bins` the lock entry records (the aqua registry names them, for example
   `ripgrep-15.2.0-aarch64-apple-darwin/rg`).
2. For a tree laid out as an install prefix, with `bin/` at its root, inside its single
   top-level directory, or under `usr/` (a distro package such as an Arch `.pkg.tar.zst`), the
   executables in that `bin/`. Helpers under `lib/` or `libexec/` stay
   private.
3. Otherwise, every executable regular file in the top two levels of the unpacked tree.
4. For npm, the package's `bin` entries.

`bins` on the `pkg` keeps only the commands you name, by file name. Use it when an archive holds
more executables than commands:

```starlark
pkg("discord", source = url("https://example.com/discord.tar.gz"), bins = ["Discord"]),
```

`links` adds a command name that runs one of the package's executables. The key is the new name
and the value is an executable the package ships:

```starlark
pkg("helium", source = github("imputnet/helium-linux", asset = "helium-*_linux.tar.xz"),
    links = {"helium": "helium-wrapper"}),
pkg("rustup", links = {"cargo": "rustup", "rustc": "rustup"}),
```

rustup's proxies act on the name they run as, so `cargo` linked to `rustup` behaves as `cargo`.

Each package's whole tree is also linked at `/opt/fspec/current/pkgs/<name>`. That path stays
the same across versions, so other config can name a library or data file in it by absolute
path, for example `/opt/fspec/current/pkgs/pam_ssh_agent_auth/lib/pam_ssh_agent_auth.so`.

### Fonts and themes: share

A data-only package (fonts, icon, cursor and GTK themes) has no commands. `share` maps a path
under `/usr/local/share` to a path inside the package (`.` is its root):

```starlark
pkg("bibata", version = "2.0.7",
    source = github("ful1e5/Bibata_Cursor", asset = "Bibata-Modern-Classic.tar.xz"),
    share = {"icons/Bibata-Modern-Classic": "Bibata-Modern-Classic"}),
pkg("geist-mono-nerd-font", version = "3.4.0",
    source = github("ryanoasis/nerd-fonts", asset = "GeistMono.tar.xz"),
    share = {"fonts/GeistMonoNerdFont": "."}),
```

fontconfig reads `/usr/local/share/fonts`, and icon, cursor and theme lookups walk
`XDG_DATA_DIRS`, which includes `/usr/local/share` by default. X11 cursor themes also need the
directory in `XCURSOR_PATH`. Each destination is a link into the store, replaced when the package
changes, removed with it, and reported as drift when missing. A destination must name an entry
inside a directory (`icons/<theme>`, never `icons`). `share` is Linux only.

### System config: etc

`etc` links a file the package ships into `/etc`, the same way:

```starlark
pkg("asusctl", source = github("example/asusctl"), bins = ["asusd", "asusctl"],
    etc = {"dbus-1/system.d/asusd.conf": "usr/share/dbus-1/system.d/asusd.conf"}),
```

A link under `systemd/` makes the apply run `systemctl daemon-reload` before services start, so
a `service(...)` can enable a unit the package ships. A link under `dbus-1/` reloads the bus the
same way, so the service can claim the name its policy grants. `etc` is Linux only.

### App bundles: apps

On macOS, `apps` names the `.app` bundles inside the package. Each one is copied to
`/Applications`, where Spotlight, Launchpad, the Dock and `open -a` find it:

```starlark
pkg("kopuz", version = "0.22.0", source = github("Kopuz-org/kopuz", asset = "Kopuz_*_aarch64.dmg"),
    apps = ["Kopuz.app"]),
```

It is a copy, not a link, because Spotlight skips symlinks into the store. On APFS the copy is a
clone and takes no extra space. Apply refuses to replace a bundle FormalSpec did not put there.
`apps` is macOS only.

### Apps in several archives: parts

`parts` maps a path inside the package to another `url(...)` archive, unpacked there after the
main one:

```starlark
pkg("discord", source = url("https://example.com/discord/full.distro"),
    parts = {"modules/discord_desktop_core": url("https://example.com/discord_desktop_core/1/full.distro")}),
```

`fspec update` locks each part's URL and hash. A `git` package has no downloaded archive and takes
no `parts`.

## Distro packages and caching

Distro repositories usually keep only the newest version of a package. For dnf, pacman, apt and
xbps, `fspec update` records the exact package file URL and hash, and `apply` downloads that file
into `/var/cache/fspec/pkgs` and installs it from there. A pinned version stays installable after
the distro moves on.

How `fspec update` finds the exact file depends on the machine it runs on:

| Distro | Exact pin when |
| --- | --- |
| Arch (x86_64) | always: read from the `core` and `extra` databases on `geo.mirror.pkgbuild.com` |
| Void | always: read from `repo-default.voidlinux.org` |
| Fedora, Debian, Ubuntu | `fspec update` runs on that distro and architecture, which asks its own package manager |
| AerynOS (moss) | never: moss installs from a repository stream, and AerynOS rolls back through its own system states |
| openSUSE Tumbleweed (zypper) | never per package: the host is pinned to a dated snapshot instead |

Where no exact pin is possible, the lock holds the name only and the host installs the newest
version. A package that installs several names (`dnf([...])`) always installs by name.

Tumbleweed hosts are pinned to one of openSUSE's daily snapshots. `fspec update` moves each
Tumbleweed host to the newest snapshot (or, with `release_age`, the newest old enough) and prints
`snapshot <host> <old> -> <new>`. openSUSE keeps about a month of snapshots, so update at least
that often. When a new snapshot drops an installed dependency, apply retains it with a temporary
zypper lock and removes that lock after the transaction. Apply refreshes the repositories once
and a repository that is down keeps the metadata it had. A repository with no metadata at all
sits out the snapshot move; it does not roll back unrelated resources.

Homebrew can only install its current version. The lock records it, a different installed version
shows as drift, and `apply` runs `brew upgrade`. A rollback does not downgrade Homebrew packages.

## GitHub token and rate limit

Most sources read GitHub's API. Without a token, GitHub allows 60 requests an hour, which a spec
with a few dozen packages uses up in one `fspec update`. FormalSpec sends a token when it finds
one: `GITHUB_TOKEN`, else what `gh auth token` prints. Log in once with the GitHub CLI:

```sh
gh auth login
```

The token also reaches private repositories: [`gh:` loads](../concepts/hosts-and-modules.md),
`git(...)` sources (resolved and built) and `github(...)` release assets. Without it, a private
repository fails saying ``a private repository? set GITHUB_TOKEN or run `gh auth login` ``.

## How it works

- Lock entries are keyed by name and source. Changing a package's source makes a new entry on
  the next `fspec update` and drops the old one.
- An artifact is checked against its `sha256-` or `sha512-` hash before anything is unpacked.
  Archive formats are recognised by their bytes: `.tar.gz`, `.tar.xz`, `.tar.zst`, `.zip`, a
  brotli-compressed tar, an Electron `.asar`, a `.dmg` on macOS, or a bare binary.
- Store directories are never rewritten. A new version gets a new directory, and the generation
  switches by renaming one symlink, `/opt/fspec/current`. See
  [How FormalSpec works](../concepts/how-it-works.md).
- Distro packages and Flatpaks live where their package manager puts them. The state file still
  records them, so `fspec rollback` reinstalls the previous set. See
  [Removal and rollback](removal-and-rollback.md).

## Troubleshooting

| Message | Fix |
| --- | --- |
| `` `<name>` is not in the aqua registry `` | The registry has no entry by that name. Use `github("owner/repo")` |
| `no asset for <os>/<arch>; candidates: ...` | The matcher found no asset for this platform. Pick one from the listed names with `github(..., asset = "glob")` |
| `` no asset matches glob `<glob>`; assets: ... `` | The `asset` glob matches nothing in the release. Compare it with the listed names |
| `<repo> has no release tagged v<version> or <version>` | The `version` you pinned is not a release tag |
| `no prebuilt for <platform>: <crate> <version> (...)` | The crate's releases carry no binary for that platform. Build it with `git(...)` |
| `version = is supported for aqua, github, npm, cargo, python and pypi packages` | Remove `version`. Pin a git package with `rev` and a url package with its URL |
| `no stable release of <repo> is old enough for the release_age policy` | Every release is newer than the host's `release_age`. Set `channel = "bleeding"`, pin a `version`, or wait |
| ``GET <url>: GitHub API rate limit reached (resets in 42 min; set GITHUB_TOKEN or run `gh auth login` for a higher limit)`` | Run `gh auth login`, or set `GITHUB_TOKEN` |
| ``<url>: a private repository? set GITHUB_TOKEN or run `gh auth login` `` | GitHub refused an anonymous read. Run `gh auth login` with an account that can read the repository |
| ``fspec.lock has pkg:<name> from `<old>` but not from `<new>`; run `fspec update` `` | You changed the package's source. Run `fspec update` |
| `pkg <name> is not in fspec.lock, run fspec update` | You added a package and did not update the lock |
| `? no backend applies pkg:<name> on <host> (...)` | The source does not exist on this host: a distro source of another distro, `brew` on Linux, `flatpak` on macOS. Give the host another source |
| `? pkg:<name>: share links into /usr/local/share, which only Linux searches` | `share` on a macOS host. `apps` and `etc` fail the same way on the platform that lacks them |
| `` bins: `<name>` not among its executables (...) `` | A name in `bins` is not an executable the package ships. The message lists the ones it found |
| `cannot tell whether <url> exists; fex = True takes the x86_64 build without asking` | On Aurora Silicon, the server refused the request for an ARM build. Try again. A server that answers 403 for a file that does not exist always gives this error: set `fex = True` on the package |
| `pkg:<name> has fex = True, which fspec.lock does not follow yet, run fspec update` | You set `fex` and did not update the lock |
| `it has no executables to link, no share and no apps` | The package is data only. Add `share` (Linux) or `apps` (macOS) to say where it goes |
