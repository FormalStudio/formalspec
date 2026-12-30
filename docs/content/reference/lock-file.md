+++
title = "The lock file"
description = "What fspec.lock holds, how fspec update writes it, and how to read a change in review."
+++

`fspec.lock` is TOML, next to `spec.star` (or next to `dev.star` for a project). `fspec update`
writes it and you commit it. Never edit it by hand: the next update rewrites it, and `plan` and
`apply` trust it to be what `update` wrote.

A lock bump is an ordinary diff. A nightly CI job can run `fspec update` and open a pull request;
merging that pull request is how hosts get updates.

## Packages

One `[[pkg]]` table per package, keyed by name and source. Two hosts can take the same name from
different sources (`brew` on a Mac, `github` on Linux), and each reads its own entry.

```toml
[[pkg]]
name = "ripgrep"
source = "aqua:ripgrep"
version = "15.2.0"

[pkg.aarch64-darwin]
url = "https://github.com/BurntSushi/ripgrep/releases/download/15.2.0/ripgrep-15.2.0-aarch64-apple-darwin.tar.gz"
hash = "sha256-N1Cy6T834MaSZX2ldNcBmhAcAITaBaeQyD/TNbrZc+Q="
bins = ["ripgrep-15.2.0-aarch64-apple-darwin/rg"]
```

| Key | Meaning |
| --- | --- |
| `name` | The package name from the spec |
| `source` | The source, such as `aqua:ripgrep`, `github:sharkdp/fd`, `git:https://...`. A spec whose source no longer matches needs `fspec update` |
| `version` | The upstream version |
| `rev` | For `git(...)` and `aur(...)`: the exact commit |
| `patches` | For patched packages: a hash over the patch file names and contents, in order |
| `parts` | For `pkg(parts = ...)`: an artifact per path |
| `<platform>` | One artifact per platform a host declares, or `any` for platform-independent ones (npm tarballs, Flatpak commits, a Mac app from an appcast or a URL) |
| `aarch64-linux-fex` | The x86_64 artifact a Mac on Aurora Silicon runs under FEX, because there is no ARM one |
| `aarch64-linux-aurora` | The ARM build such a Mac installs in place of the x86_64 file the spec names. Other ARM hosts use their own artifact |

Each artifact has some of these keys:

| Key | Meaning |
| --- | --- |
| `url` | Where to download it |
| `hash` | `sha256-` or `sha512-` SRI hash, checked before anything is unpacked |
| `oci` | `registry/repo@sha256:...` for a CI-built package |
| `build` | The build key of a CI-built package: eight hex digits over its commit, patches and recipe. A host installs `oci` only when it matches its own |
| `commit` | A Flatpak commit or another exact id |
| `bins` | Executables inside the artifact, relative to its root. `<command>=<path>` names a command differently |
| `aur` | For `aur(...)`: every build the package takes, in order (below) |
| `requirements` | For `pypi(...)`: the hashed requirement lines uv compiled |
| `elf` | On Aurora Silicon: what the package's programs were built for, read from the file: `aarch64`, `x86_64`, or `none` for scripts and data |
| `elf_of` | On Aurora Silicon: which `bins`, `links` and `build` that was read for, eight hex digits |
| `fex` | On Aurora Silicon: why this artifact runs under FEX |
| `parts` | On Aurora Silicon: the ARM builds of the package's `parts` that go with this artifact, for the ones whose URL is x86_64 |

A package with patches that no longer hash to `patches` is refused with
`patches changed, run fspec update`.

### Distro packages

A `dnf`, `pacman`, `apt` or `xbps` package locks its version and the exact package file URL and
hash per platform. FormalSpec caches that file under `/var/cache/fspec/pkgs`, so the pin stays
installable after the distro's repository moves on.

The lookup needs the distro's metadata. Arch and Void metadata can be read from any machine.
Fedora and Debian pins need `fspec update` to run on a machine of that distro and architecture;
elsewhere those packages lock by name only and install the newest version. `moss` and `zypper`
packages always lock by name: AerynOS pins whole-system states, and Tumbleweed pins a snapshot
(below). So do `pacman` packages of a Mac on Aurora Silicon, which always moves as a whole.

Homebrew installs only the current version, so a `brew` entry records the version and drift
reports a mismatch, but an older version cannot be reinstalled.

### AUR packages

```toml
[[pkg]]
name = "yay-bin"
source = "aur:yay-bin"
version = "13.1.1-1"
rev = "2bd1c4211dc3d130721ebdd939e1f69ca921a045"

[[pkg.x86_64-linux.aur]]
base = "yay-bin"
names = ["yay-bin"]
version = "13.1.1-1"
rev = "2bd1c4211dc3d130721ebdd939e1f69ca921a045"
hash = "sha256-MCG43/f9PELvKaEzrp094EUOfrYxI7GA8If/qguGBq8="
needs = ["git", "pacman"]
```

One `aur` table per package base, the AUR packages it needs first and its own last. CachyOS hosts
have theirs under `cachyos` instead of the platform, since their repositories hold packages Arch's do not.

| Key | Meaning |
| --- | --- |
| `base` | The AUR's package base, which is its git repository |
| `names` | The packages of that base to install |
| `version` | The version its `.SRCINFO` gives. A `-git` package can build a newer one |
| `rev` | The commit |
| `hash` | A hash over every file of the commit, checked before anything is built |
| `needs` | What the build and the packages need from the distribution's repositories, with the version the PKGBUILD asks for (`cmake>=4`) |

A new `rev` here means that someone read those files and agreed to run them. In review, read them too.
An apply builds a package again when any of its tables changed, one of a package it needs included.

### Flatpaks from another remote

The `source` of a Flatpak that is not from Flathub starts with its remote:
`flatpak:fedora:org.gnome.Maps`. A lock written before the remote was part of it still applies, at the
commit it has, and gets the new key the next time FormalSpec writes it. When the spec has the app from
two remotes, that entry could be either's: run `fspec update <name>` to lock both.

## System layer

```toml
[system.desktop]
image = "ghcr.io/alex/fspec-desktop@sha256:..."

[zypper.laptop]
snapshot = "20261020"

[aurora.mbp]
snapshot = "testing-20261221.8"
sha256 = "9f2c41…"
```

| Table | Meaning |
| --- | --- |
| `[system.<host>]` | The image host's bootc image, pinned by digest. Written by `fspec update --images` |
| `[zypper.<host>]` | The Tumbleweed snapshot the host's repositories point at. Moved by a plain `fspec update` |
| `[aurora.<host>]` | The publication a Mac on Aurora Silicon installs Aurora's packages from, and the hash of its package list. A plain `fspec update` writes it for a host that has none, adds a missing `sha256`, and only `fspec update --snapshots` moves it |

openSUSE keeps about a month of snapshots, so a snapshot pin older than that stops resolving and
needs an update.

## Loads

```toml
[loads."gh:FormalStudio/formalmusic@main"]
rev = "0123456789abcdef0123456789abcdef01234567"
files = { "fspec.star" = "sha256-...", "lib.star" = "sha256-..." }
```

One table per `load("gh:...")` source: the commit the ref resolved to and the hash of each file
loaded from it. See [Hosts and modules](../concepts/hosts-and-modules.md#load-a-module-from-another-repository).

## Project environments

A `dev.star` lock also has:

```toml
[[native]]
kind = "bin"
name = "gcc"
apt = "gcc"
dnf = "/usr/bin/gcc"
moss = "binary(gcc)"
pacman = "gcc"

[image]
"debian:13" = "debian@sha256:..."
```

| Table | Meaning |
| --- | --- |
| `[[native]]` | A `lib(...)` or `bin(...)`, with the package that provides it on each package manager, and `miss` with the reason where a lookup found nothing |
| `[image]` | Each container and service image the project names, pinned by digest |

## When fspec update runs

| Command | Updates |
| --- | --- |
| `fspec update` | Every package except `aur(...)` ones the lock already has, every `gh:` load, every Tumbleweed snapshot, and a first `[aurora.<host>]` pin |
| `fspec update <pkg>...` | Only those packages. Loads stay at their commit |
| `fspec update --cache` | Only the `oci` digests and `build` keys of CI-built packages |
| `fspec update --images` | Only the `[system.<host>]` image digests |
| `fspec update --snapshots` | Only the `[zypper.<host>]` and `[aurora.<host>]` pins |
| `fspec app upgrade` | This host's `[zypper.<host>]` or `[aurora.<host>]` pin and the `pacman` packages it locks by file, and applies them with the distro's full upgrade |

Resolvers read GitHub's API with `GITHUB_TOKEN`, or with what `gh auth token` prints. Without a
token GitHub allows 60 requests an hour; a refusal for that reason is reported as the rate limit,
with when it resets.
