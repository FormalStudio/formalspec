+++
title = "Users and macOS settings"
description = "Manage accounts, login shells and groups, and set macOS defaults, power, firewall, apps and fonts."
+++

This page covers the parts of a machine that are not packages or files: user accounts, and the
macOS settings that live in `defaults` domains or behind commands such as `pmset`. All of them are
declared in the spec, show drift in `plan`, and are put back by a failed apply.

## Declare a user

`user(...)` manages an account. List it in the host's `users`, or return it from a module:

```starlark
host(
    name = "desktop",
    platform = "x86_64-linux",
    system = fedora(),
    users = [user("alex", uid = 1000, shell = "fish", groups = ["wheel", "video", "docker"])],
    modules = [...],
)
```

| Argument | Default | Meaning |
| --- | --- | --- |
| `name` | required | The account name: letters, digits and `_ - .`, not starting with `-` |
| `uid` | none | Pin the UID, so file ownership survives a reinstall |
| `shell` | none | The login shell, by name or path |
| `groups` | `[]` | Supplementary groups. Linux only |
| `admin` | none | macOS only: `True` puts the account in the `admin` group, `False` takes it out. Unset leaves it alone |
| `full_name` | none | The display name the account is created with |

A shell name such as `"fish"` resolves to the entry in `/etc/shells` whose last component is
`fish`, and to `/usr/bin/fish` when none is listed. Give a full path for a shell elsewhere, such
as `"/opt/homebrew/bin/fish"`.

Removing a `user` stops managing it and leaves the account, its home and its groups in place.

### On Linux

- A missing account is created with `useradd -m`, with the `uid` and `shell` you set. That happens
  in the users phase, before files and secrets are written, so a [file](files.md) or a
  [secret](secrets.md) in the same apply can belong to the new account.
- For an account that exists, fspec changes its UID and shell with `usermod` after the packages are
  installed, because the shell usually comes from a package in the same apply.
- Groups are joined with `usermod -aG` at the very end of the apply, after every other phase.
  Packages create groups such as `docker` or `nordvpn` while they install, so one apply both
  installs the package and puts you in its group. fspec adds missing groups and never removes
  one.
- An account with no range in `/etc/subuid` or `/etc/subgid` gets one, the first free 65536-wide
  block at or above 100000, the same in both files, so rootless podman can pull images. fspec
  leaves an existing range alone, and does nothing on a host without those files.
- On a systemd host, a group that is still missing then gets one `systemd-sysusers` run, which
  creates groups that a package or a `file` declared in `/etc/sysusers.d`. A group that still does
  not exist is skipped with a warning and joined on a later apply:

  ```text
  fspec: user:alex: group nordvpn does not exist yet, joining it on a later apply
  ```

A new group membership applies to new logins. Log out and in again, or reboot.

`plan` reports `account alex is missing`, `uid is 1001`, `shell is /bin/bash` or
`not in group docker` as drift.

### On macOS

A missing account is created with `sysadminctl -addUser`, with the `full_name`, `uid`, `shell`
and `admin` you set, and its home in `/Users`. It gets a random password that fspec never stores
or prints and hands to `sysadminctl` on stdin, never on a command line, so nobody can log in with a password yet: the first login is by ssh key (a
`file("/Users/alex/.ssh/authorized_keys", ...)` or an `authorized_keys.d` entry), and an admin
sets the real password with `sudo passwd alex` or
`sudo sysadminctl -resetPasswordFor alex -newPassword -`.

For an account that exists, fspec sets its login shell with `chsh`, checks that its UID matches
`uid`, and with `admin` set adds it to or removes it from the `admin` group with `dseditgroup`.
It joins the `groups` the account is not in yet, and never removes one:

```starlark
users = [
    user("alex", shell = "/opt/homebrew/bin/fish", admin = True, full_name = "Alex Kim"),
    user("sam", admin = False, groups = ["com.apple.access_ssh"]),
],
```

`com.apple.access_ssh` is the group Remote Login reads when it is limited to "Only these users".
With only administrators allowed, an account that is not an admin needs it to log in over ssh.

A shell that is not installed yet is left for a later apply: Homebrew installs after the accounts
are set up, and an account whose shell is missing cannot log in over ssh or open a terminal. The
first apply of a new Mac keeps `/bin/zsh`, and the next one switches to the Homebrew shell.

`plan` reports `account alex is missing`, `uid is 502`, `shell is /bin/zsh`, `not an admin`,
`is an admin` or `not in group com.apple.access_ssh` as drift. fspec never deletes a macOS account or its home, not even when a later
step of the apply that created it fails: the account stays and the next apply reconciles it.

## Several people on one Mac

One spec can describe a Mac that several people share, each with their own macOS account, home
files, launchd agents and preferences. Give each `user(...)` its own `modules`. They expand like
the host's modules, with `host.user` set to that person (`host.user.name`, `host.user.home`), and
what they return belongs to that account: `~` is their home, a `user = True` service or timer is
an agent in their `~/Library/LaunchAgents` loaded into their session, and a user `defaults` key is
their preference. Homebrew packages are theirs too, or everyone's through `brew_user` (see [Share
one Homebrew](#share-one-homebrew)); other packages need an admin (see [Who may install
what](#who-may-install-what)).

```starlark
def base(host):
    return [setting("pmset", "sleep", 0), file("~/.zshrc", src = "files/zshrc")]

def dev(host):
    return [
        pkg("ripgrep", source = brew()),
        pkg("git", source = brew()),
        file("~/.gitconfig", src = "files/gitconfig-" + host.user.name),
    ]

def design(host):
    return [
        pkg("figma", source = brew(cask = True)),
        service("sync-assets", exec = "/usr/local/bin/sync-assets", user = True),
        defaults("com.apple.dock", "autohide", True),
    ]

hosts = [host(
    "studio",
    platform = "aarch64-darwin",
    brew_user = "brew",
    users = [
        user("admin", admin = True),
        user("brew", full_name = "Homebrew", admin = True),
        user("ana", uid = 503, full_name = "Ana Ruiz", modules = [dev, design]),
        user("ben", uid = 504, full_name = "Ben Okafor", modules = [dev]),
    ],
    modules = [base],
)]
```

A function in a user's modules may return home files and secrets, `user = True` services and
timers, user `defaults` and Homebrew packages. A `mode = "link"` file is refused, since it would
point into the checkout of whoever applies, which that account cannot read; use the default mode,
which copies. Anything else system-wide, such as a file in `/etc`, a system
service or a `setting`, is an evaluation error that names the user; it belongs in the host's own
`modules`. The host's own `~` resources, agents and user `defaults` belong to the first user in
`users` (the Mac's owner, `admin` above) and to nobody else, so an existing single-user spec's
dotfiles do not spread into the new accounts. An account that is not in `users` gets nothing in
the user scope, and fspec says so. `fspec eval` names that first user as the host's `home_user`.
On a host where no user has `modules`, the host's `~` resources go to whoever applies, as always.
`fspec eval` lists what each user's modules returned under that user's `resources`.

### Who may install what

Everything a user's modules or `fspec app` list adds runs as that user, or as `brew_user`, never
as root, unless the user is declared `admin = True`:

- Homebrew packages (`brew()`, casks) are fine for anyone. Without `brew_user` they install as
  that user; with it, once for the machine as the `brew_user` account.
- Any other package (`npm`, `github`, `url`, `aqua`, `cargo`, `git()` builds, a `pkg` with build
  commands) installs for the whole machine as root, so from a user who is not an admin it is an
  evaluation error naming the user and the package, and `fspec app install` refuses it with the
  same message: ask an admin to add it to the host's modules.

The host's own modules have no such limit. Whoever can push to the spec repository is
therefore an admin of every host it describes, whatever their macOS account is; give push
access accordingly.

### Apply for everyone

An admin who can `sudo` runs one `fspec apply`:

1. The system scope, as root: accounts are created (see [On macOS](#on-macos)), and every package,
   the users' included, is installed.
2. The admin's own user scope: the host's `~` resources when the admin is the first user, and the
   admin's own `modules` when it has any.
3. Every other user with a user scope (the first user, and each user with `modules`), one after
   the other: fspec runs again as that user
   (`launchctl asuser <uid> sudo -u <name> -H fspec apply --local --scope user`), so files are
   theirs, `defaults` reach their preferences and agents load into their session. Each pass reads
   a copy of the spec made for that account alone: a 0700 directory in `/tmp` it owns, without
   `.git` and with only the `.age` files of that account's own secrets, removed when the pass ends. A pass is refused, and the
   others still run, when the spec lacks the last `fspec app` change that user made. Each user's
   state stays in their own `~/.local/state/fspec`, so nobody's apply removes another's files.
   An admin who is not root hands this step to `sudo fspec` as a whole, like the system scope,
   so a sudoers rule that allows the fspec binary alone covers a full apply.

```console
$ fspec apply
host studio
  + user:ana
  + pkg:ripgrep  brew:ripgrep
  ...
user ana
host studio
  service:sync-assets: written to ~/Library/LaunchAgents/fspec.sync-assets.plist; gui/503 has no login session, so it loads at the next login
  + file:~/.gitconfig  managed
  + service:sync-assets  /usr/local/bin/sync-assets
  ...
```

A user who is not logged in has no session to load an agent into. Its plist is written, launchd
loads it at their next login, and `plan` does not count that as drift.

`fspec plan` asks the same way and prints each user's changes under `user <name>`. Each person can
also apply their own part without the admin: `fspec apply --scope user` run as `ana` applies Ana's
modules, and needs no `sudo`. `fspec apply --host studio` from
another machine does all of this over ssh, as the account ssh logs in as.

Two people running `fspec apply` at once take turns on the system scope, whose lock is
`/var/lib/fspec/apply.lock` for every account.

### Share one Homebrew

Homebrew lives in `/opt/homebrew` and is owned by the account that installed it, and it refuses to
run as root. `brew_user = "brew"` makes one account own it for everyone: every brew package, from
the host's modules or from a user's, installs as that account in the system scope
(`sudo -u brew -H brew install ...`), once for the whole machine. Nobody else needs to own
`/opt/homebrew`, and everyone runs what it installed. Without `brew_user`, brew packages install
in the user scope: a host-level one once, as the first user, and one from a user's modules as that
user, which only works for the account that owns Homebrew.

fspec does not install Homebrew. Set the account up once:

1. Declare it, as above (`user("brew", full_name = "Homebrew", admin = True)`), and run `fspec
   apply` so fspec creates it. It must be an admin: casks copy apps into `/Applications`, which
   is `root:admin` and mode 0775, and evaluation refuses a `brew_user` that is not in the host's
   `users` with `admin = True`. Its password is random and nobody knows it, so nobody logs in as it and its `sudo`
   never succeeds.
2. Install Homebrew as an admin if the Mac has none: `/bin/bash -c "$(curl -fsSL https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh)"`.
3. Give the account the prefix: `sudo chown -R brew /opt/homebrew`.
4. Add `brew_user = "brew"` to the host and run `fspec apply`. Brew packages an earlier apply
   installed in someone's user scope move to the system scope without being reinstalled.

A cask whose installer is a `.pkg` runs `sudo installer`, which `brew` cannot do without a
password. fspec does not grant it one: that cask fails with a message naming it, and an admin
installs it by hand or leaves it out. Removing a shared package leaves everyone's data in their
homes alone, since it is not the package's to trash.

### A second Homebrew beside someone else's

On a Mac where `/opt/homebrew` belongs to a person whose setup must stay as it is, give the
`brew_user` account an installation of its own and name it with `brew_prefix`:

```starlark
host(
    "studio",
    platform = "aarch64-darwin",
    brew_user = "brew",
    brew_prefix = "/opt/fspec-brew",
    users = [user("brew", full_name = "Homebrew", admin = True), ...],
)
```

fspec runs `/opt/fspec-brew/bin/brew` as that account for every brew package and never the one in
`/opt/homebrew`. Set it up once, after the apply that creates the account:

```sh
sudo mkdir /opt/fspec-brew && sudo chown brew /opt/fspec-brew
sudo -u brew -H git clone https://github.com/Homebrew/brew /opt/fspec-brew
```

Each account that uses these packages puts `/opt/fspec-brew/bin` on its `PATH`. Outside
`/opt/homebrew` Homebrew pours only the bottles that can be relocated and compiles the other
formulae, so the Mac needs the Xcode command line tools. A cask whose app the other Homebrew
already put in `/Applications` fails to install; leave it out of the spec and use the app that is
there.

### Install apps without editing the spec

Not everyone on the Mac wants to write Starlark. Run `fspec app init` once, then give that person
the `apps` module it writes:

```starlark
load("//modules/apps.star", "apps")

user("ben", uid = 504, full_name = "Ben Okafor", modules = [dev, apps])
```

From then on Ben installs from his own account and the spec keeps up:

```console
$ fspec app install cask:slack
feat(apps): install slack on studio/ben 1a2b3c4d5e6f
```

Each person's list is their own (`studio/ben` in `apps.star`), so Ana's apps do not appear in
Ben's list, and `fspec app list`, `uninstall` and `undo` work on the caller's list only. The change
is committed, pushed and applied for Ben's account. With `--host`, the ssh alias must log in as
Ben, or fspec refuses before applying, since the apply there would change the login's account. A list
holds on its one host: what Ben installs on `studio` does not follow him to another machine. On Linux
the list still says whose choice an app is, but distro packages, AUR packages and Flatpaks install for
everyone on that machine, so only an admin's list may have them. With `brew_user` set, a Homebrew package is
machine-wide; when Ben is a standard account without `sudo`, fspec commits and pushes it and says
it lands on the next system apply, which an admin runs.

Someone who installed apps with Homebrew before the spec existed runs `fspec capture`. It adds
every formula they asked Homebrew for (`installed_on_request` in `brew info --json=v2
--installed`, which counts one asked for by name even when something else depends on it) and every
cask to their list, leaving out what any package on the host already installs (matched by Homebrew name, for anyone)
and any name already taken in their own list (with `brew_user`, any system-wide package name on the
host, since their brew packages join the system scope; fspec names each one it skips), then commits and pushes. Nothing on the Mac
changes. `fspec capture --dry-run` shows the list first.

## Set defaults

`defaults(domain, key, value)` sets one key of a macOS preferences domain, like
`defaults write`:

```starlark
DEFAULTS = {
    "com.apple.dock": {"autohide": True, "tilesize": 48, "orientation": "bottom"},
    "com.apple.finder": {"ShowPathbar": True, "FXPreferredViewStyle": "clmv"},
    "NSGlobalDomain": {"KeyRepeat": 2, "InitialKeyRepeat": 15, "AppleShowAllExtensions": True},
}

def macos_defaults(host):
    return [defaults(d, k, v) for d, keys in DEFAULTS.items() for k, v in keys.items()]
```

```console
$ fspec plan
host laptop
  + defaults:com.apple.dock autohide  true
  + defaults:com.apple.dock orientation  "bottom"
  ...
```

`domain` is a bundle id or `NSGlobalDomain`. `value` is a bool, int, float, string, list or dict,
and keeps its type: fspec writes `-bool`, `-int`, `-float` or `-string`, and a list or dict with
every element typed, so `[1, 2]` stays a list of integers. `None` is refused; remove the line to
delete the key.

A user `defaults` key is in the user scope and written as you. `system = True` writes the
machine-wide domain in `/Library/Preferences` instead, as root, in the system scope. There
`NSGlobalDomain` is `/Library/Preferences/.GlobalPreferences`, which applies to every account:

```starlark
defaults("com.apple.SoftwareUpdate", "AutomaticallyInstallMacOSUpdates", False, system = True),
```

Some keys only count per machine: macOS reads them from the user's ByHost domain
(`~/Library/Preferences/ByHost`), which `defaults -currentHost` writes. `current_host = True`
writes there, still as you in the user scope. The screen saver's idle time is one; this turns the
screen saver off, so it never starts and locks the session:

```starlark
defaults("com.apple.screensaver", "idleTime", 0, current_host = True),
```

`plan` shows such a key as `defaults:-currentHost com.apple.screensaver idleTime`. A key cannot be
both `system` and `current_host`.

fspec journals the previous value, so a failed apply restores it. Removing a `defaults` line
deletes the key only while it still holds the value fspec wrote; a key you changed since stays,
with a message. `plan` shows `value is ...` or `key is missing` as drift.

The Dock, Finder and SystemUIServer keep their preferences in memory and would write the old values
back, so fspec restarts them after changing `com.apple.dock`, `com.apple.finder` or
`com.apple.systemuiserver`. Other apps read their preferences at launch: quit and reopen one (or log
out) to see a change.

## Change power, remote login and firewall settings

Some macOS settings have a command and no `defaults` domain. `setting(tool, key, value)` covers
four of those tools. All of them run as root, in the system scope.

| `tool` | Runs | `value` |
| --- | --- | --- |
| `"pmset"` | `pmset -a <key> <value>` | A number, a bool (written `1` or `0`), or a word |
| `"systemsetup"` | `systemsetup -set<key> on` or `off` | A bool |
| `"firewall"` | `socketfilterfw --set<key> on` or `off` | A bool |
| `"mdutil"` | `mdutil -a -i on` or `off`, key `"indexing"` | A bool |
| `"mdutil"` | Key `"exclusions"`: the folders Spotlight leaves out | A list of absolute paths |

```starlark
setting("pmset", "sleep", 0),
setting("pmset", "womp", 1),
setting("systemsetup", "restartfreeze", True),
setting("systemsetup", "remotelogin", True),
setting("firewall", "globalstate", True),
setting("firewall", "stealthmode", True),
```

`pmset` keeps a value per power source (battery, AC, UPS). fspec sets all of them with `-a` and
reports drift when any source differs. A failed apply restores each source's previous value.

Removing a `setting` stops managing it and leaves the value as it is. Turning a setting back has
no safe default: switching remote login off would cut an ssh session.

`setting("mdutil", "exclusions", ["/Users/me/Developer"])` adds folders to the list under System
Settings, Spotlight, Search Privacy. It takes effect at once. A folder added by hand or by
another account stays. A folder taken out of the spec's list is taken out of Spotlight's.
Spotlight refuses a folder that does not exist, so one that is missing is left out and shows as
drift once it is there. `fspec spotlight list` prints the list, and `fspec spotlight exclude
<path>` and `include <path>` change one folder.

`systemsetup -setremotelogin` needs Full Disk Access for the terminal that runs fspec. Grant it in
System Settings, Privacy and Security, Full Disk Access.

## Install app bundles

A package that ships a `.app` bundle lists it in `apps`, and fspec copies the bundle into
`/Applications`, where Spotlight, Launchpad, the Dock and `open -a` find it:

```starlark
pkg("kopuz", source = github("Kopuz-org/kopuz", asset = "*.dmg"), apps = ["Kopuz.app"]),
```

On APFS the copy is a clone and takes no extra space. It is replaced when the package changes and
removed with it. [Packages](packages.md) covers `apps` and `.dmg` assets.

Apps that Homebrew packages as casks install with the `brew` source:

```starlark
pkg("ghostty", source = brew(cask = True)),
```

Homebrew refuses to run as root, so brew packages are in the user scope. See
[Packages](packages.md) for taps and formulae.

## Run background jobs

launchd agents and daemons are `service(...)` and `timer(...)`. A user service becomes a plist in
`~/Library/LaunchAgents`, a system service one in `/Library/LaunchDaemons`. Raw plist keys go in
`launchd = {...}`. See [Services and timers](services.md).

## Install fonts

A font is a file. Copy it into `/Library/Fonts` for every user, or `~/Library/Fonts` for you only:

```starlark
file("/Library/Fonts/Inter-Regular.otf", src = "fonts/Inter-Regular.otf"),
file("~/Library/Fonts/Inter-Bold.otf", src = "fonts/Inter-Bold.otf"),
```

Removing the line deletes the font, as long as it is still the file fspec wrote. On Linux, put
fonts from a package under `/usr/local/share/fonts` with `pkg(share = {...})`; see
[Packages](packages.md).

## Troubleshooting

| Error | Fix |
| --- | --- |
| ``sysadminctl could not create user:alex`` | Run the apply with sudo rights, and check that the `uid` is free (`dscl . -list /Users UniqueID`) |
| ``user:alex has uid 502 but the spec says 501; fspec does not change macOS accounts`` | Fix `uid` in the spec, or drop it |
| ``user:alex sets admin, which is macOS only`` | On Linux, list the admin group (`wheel`) in `groups` |
| ``user:alex has the invalid group `a,b` `` | One group per list item |
| ``defaults domain `/Library/Preferences/x` must be a bundle id or NSGlobalDomain`` | Use the bundle id, and `system = True` for `/Library/Preferences` |
| ``a defaults value cannot be null; remove the line to delete the key`` | `None` is not a value. Delete the line |
| ``setting:systemsetup remotelogin cannot be 1`` | `systemsetup` and `firewall` take `True` or `False` |
| ``setting:pmset sleep: could not read it from ...`` | `pmset -g custom` does not list that key on this Mac. Check the key name with `pmset -g custom` |
