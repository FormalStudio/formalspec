# Installing from the shell

How an app installed from FormalShell's launcher lands in a declarative spec, and how one is run
once without landing anywhere. This is fspec's half of the launcher's Install mode
(FormalShell `docs/superpowers/specs/2026-10-29-launcher.md` §8), which asks for four things:

1. a search call (id, name, source, version, icon, description, installed, per package);
2. an install and an uninstall call, each taking a package id and returning an operation id at
   once (`fspec app install --detach`, `fspec app uninstall --detach`);
3. the operation stream ([activity.md](activity.md));
4. an owner query: which fspec package, if any, put a given desktop file there (`fspec app owner`).

On top of those, `fspec run` runs a package once, the way `nix run` did. An app store that installs
through the spec (Dwerg's) uses the same calls and five more, all under [For an app
store](#for-an-app-store): who manages a package, where an install would go, what an AUR package
builds, how an operation ended, and an upgrade of the distribution.

Status: built.

## The rule this keeps

The spec is the truth. An install from the shell is a commit to the spec, then an apply of that
commit; nothing is installed behind the spec's back, so the next `fspec apply` from any machine
keeps it, and removing the line removes the app. A run once is the opposite: the spec never
hears of it, and nothing it fetched outlives `fspec gc`.

## The apps module

Two files beside the spec entry point, created by `fspec app init`:

`apps.star`, the data fspec edits. Nothing else in the repo writes it, and fspec rewrites it
whole, so comments in it are not kept. It is one assignment of a JSON-shaped literal, which is
valid Starlark and which fspec reads back without evaluating:

```python
# Written by `fspec app install` and `uninstall`, whole, so edits here are not kept. modules/apps.star turns it into packages.
APPS = {
    "e1504g": [
        {
            "name": "org.mozilla.firefox",
            "source": "flatpak",
            "ref": "org.mozilla.firefox",
            "added": "2026-10-30"
        }
    ]
}
```

`name` is the `pkg(...)` name, `source` the builtin (`flatpak`, `zypper`, `pacman`, `aur`, `apt`,
`dnf`, `aqua`, `github`, `npm`, `cargo`, and on macOS `brew` and `cask`), `ref` what that builtin
takes. A host with no entries has no key. A Flatpak from another remote than Flathub also has
`remote`, and `repo` when the install named the `.flatpakrepo` that adds it; its `ref` is
`<app id>/<arch>/<branch>` when the install named those.

`modules/apps.star`, plain Starlark written once, which the spec's author owns from then on: it
loads `APPS` and defines `apps(host)`, returning `pkg(a["name"], source = <builtin>(a["ref"]))` for
each entry of the list it is called for: the host's own, or `<host>/<user>` while a user's modules
expand (`host.user` is set). It hands a Flatpak's `remote` and `repo` on to `flatpak(...)`. A module
written before there were those, or `aur`, passes `a["ref"]` alone; an install that needs more is
refused, naming the module, because what the spec then declares is not what was asked for. Each host
that installs from the shell adds it once:

```python
load("//modules/apps.star", "apps")
host(..., modules = [..., apps])
```

`aur(...)` and the lock keys it writes are what engine 30 added.

Entries are per host: an app installed on e1504g lands on e1504g. `--host h` writes another
host's list and applies that host over ssh. An install whose package does not reach the host
once the edited spec is evaluated is refused before anything is committed (`host e1504g does not
load modules/apps.star; add apps to its modules ...`).

Every change is checked that way. The spec is evaluated before and after the edit, for all its
hosts, and the difference has to be the one package and nothing else: an install adds it, a removal
takes it away and leaves no other declaration of it, and an update is of a package that goes when
its entry does. So an entry in a list no host loads, or in the list of another account, is refused
rather than edited while the package stays installed, and so is a package two places declare.

### Lists in another file

`--file <path>` keeps the lists somewhere else in the spec, named from the spec's directory: with
`fspec app init --file hosts/g815/apps.star` the data is in that file and the module that reads it
in `modules/hosts/g815/apps.star`. Every `fspec app` command that reads or changes a list takes the
same option. The path has to end in `.star` and stay inside the spec: `..` is refused, and so is a
symlink at any step of the way to the list or its module below the spec's directory, wherever it
leads. That holds for every command that takes `--file`, `list` and `owner` among them. A spec can keep
several such files; a package in one of them counts as declared for the
others. `fspec capture` writes `apps.star`.

A file is a list by what it holds, not by its name: the assignment above, with or without the
comment line. `fspec app` and a remote apply use that one rule, on the files the apply ships.

### One list per person

On a Mac several people share, each person declared with `user(..., modules = [...])` keeps a
list of their own under the key `<host>/<user>`, and `fspec app install`, `uninstall`, `undo` and
`list` run by that account read and write it; anyone else, an undeclared account or a `user(...)`
with no modules, uses the host's list. Adding `apps` to the user's modules makes the entries
reach them. A `modules/apps.star` written before this change calls `APPS.get(host.name, [])`;
make it pick the key the way the written one does:

```python
def apps(host):
    key = host.name if host.user == None else host.name + "/" + host.user.name
    return [pkg(a["name"], source = _source(a)) for a in APPS.get(key, [])]
```

`--for machine` uses the host's list whoever runs it, `--for user` the caller's own, which is
refused where the spec gives the caller no modules.

A list with no user part reads as before, so an `apps.star` from a single-user spec needs no
change. The commit subject names the list (`feat(apps): install figma on studio/ana`), and undo
looks only at commits to the caller's list. An entry of a user's list is refused when the host or
that user already declares the package, and a machine-wide one also when another user's list has it. A package that would run as root (anything but Homebrew)
is refused in the list of a user who is not `admin = True`, with the eval error that says to ask an
admin. `--host` with a user's list requires the ssh alias to log in as that user.

**Whose list is not whose machine.** The key says whose decision an app is, `<host>` for everyone's and
`<host>/<user>` for one person's, and it holds on that host alone: `g815/ana` reaches nobody on
`studio`, and nobody but Ana on g815. It does not say where the package lands. Packages of a distro's
manager, the AUR and Flatpak are installed for the whole machine whoever's list names them, so on
g815 everyone can start what is in `g815/ana`, only an admin's list may have them, and their changes
need the system scope. A Homebrew package of a user's list is the one that is that user's alone.

Most of what a person installs on a shared Mac lands in their own account. A Homebrew package on a host with
`brew_user` is machine-wide and needs the system scope. When the caller cannot apply the system
scope (not root, `sudo -n` asks for a password, no polkit, and either no terminal or an account
outside `admin`, `wheel` and `sudo`), fspec commits and pushes the change without applying it
and says that it lands on the next system apply by an administrator. That change is not recorded
in `apps.json`, since this machine does not have it yet.

A package the host already declares is refused, matched by name and by what it installs (a
`pkg("parsec", source = flatpak("com.parsecgaming.parsec"))` blocks
`flatpak:com.parsecgaming.parsec`): `host g815 already declares parsec (...); it is installed by
the spec`. The search row reads it as installed by `spec`.

## Where the commit is made

`fspec app` edits the repo holding the spec it is given (`--spec`, a `spec.star` in the current
directory, then `$FSPEC_SPEC`, as plan and apply pick it). The shell's environment carries
`FSPEC_SPEC`. The checkout's branch needs an upstream (`origin/main`), which installs are pushed
to. A host applied only over ssh has no checkout of its own: the spec declares a clone for it and
points `FSPEC_SPEC` there: Kyan's spec clones itself to `~/.config/formalspec` with a
user oneshot and sets `FSPEC_SPEC` in `environment.d`.

Before each change fspec brings that checkout to the upstream tip it fetched (`git merge
--ff-only`), so the machine's copy is never older than what it applies. A checkout whose branch
has commits the upstream lacks is refused (`main in ~/.config/formalspec has commits origin/main
does not; push them ...`), as is one whose fast-forward an uncommitted edit blocks. A checkout on
another branch is left alone.

An install runs under the host's apply queue lock (`~/.local/state/fspec/queue/<host>.lock`), so
two installs and an apply take turns, the second showing `queued`:

1. `git fetch` of the upstream branch; the base is its tip (the last fetched tip when offline),
   or this host's unpushed commit under `refs/fspec/apps/<host>` when that is built on the tip.
2. `apps.star` read from the base commit, not the working tree; the tree of the base unpacked
   into a temp directory, `apps.star` rewritten there, and the new package alone resolved into
   that tree's `fspec.lock` (`fspec update <name>`'s code).
3. A commit written from a throwaway index (`git read-tree <base>`, `hash-object -w`,
   `update-index --cacheinfo`, `write-tree`, `commit-tree -p <base>`) under the user's own git
   identity: subject `feat(apps): install org.mozilla.firefox on e1504g`. No ref moves, and
   uncommitted edits in the checkout are never read, staged or swept in.
4. That commit applied for the host and the package's scope, as `fspec apply --rev <commit>
   --scope <scope>` would, except that a failure also takes back what it installed (below). From
   just before it until its end is known, `refs/fspec/applying/<host>` has the commit. Once it is
   applied, `refs/fspec/apps/<host>` keeps it, before anything else is tried.
5. A push of the commit to the upstream branch. A rejected push means the branch moved: steps 1
   to 3 run again on the new tip (the edit is data, so it is regenerated, never rebased) and that
   commit is pushed, up to four tries. Its message ends in `Fspec-Replaces: <commit>`, one line for each
   commit it stands for, so a host that has any of them accepts a checkout with this one. It replaces the applied one only when the machine has it too:
   when the two mean the same for this host (its evaluated resources, its part of `fspec.lock`, and
   no other file of the spec that differs), or else after it has been applied as well. When it cannot
   be made or applied, because the new tip has a conflicting edit or a package does not resolve, the
   commit that was applied stays under the ref and the change ends as `pending-push`. So does any other
   push failure. The next `fspec app` call builds on that commit and pushes it. When the upstream
   branch has moved on without it by then, that call refuses, naming the `git merge` that puts it on
   the tip (a merge, since the host records that commit), rather than build on the tip and lose the
   unpushed change.
6. The checked-out branch fast-forwarded to the commit when it is the upstream branch and has
   nothing of its own; git refuses where an uncommitted edit would be overwritten, and fspec then
   says it left the branch as it was.

When step 4 fails the journal has rolled the machine back and the commit is dropped, so the spec and
the machine both stay as they were. A plain `fspec apply` leaves what it
installed in place when it fails, for the next one to find; a change of `fspec app` removes it: the
packages it added and what came in with them, of the distribution, the AUR and Homebrew alike, and a
Flatpak with its runtime, the graphics driver flatpak needed for it and its remote. What the machine had
before the change is never removed, nor is the remote a distribution sets up by itself. Only the
upgrade of a distribution cannot be taken back (see [Upgrading the
distribution](#upgrading-the-distribution)).

What to remove is written down before the package manager starts, from the manager's own answer to what
it is about to add. So software that somebody else installs meanwhile, or between a power cut and the
repair, stays; only a package that was on that list itself and is installed by hand in that time counts
as the change's. Only atoll does not tell ahead what an install adds. It is not guessed at: when its apps
are different after a cut, the repair names what to run and stops.

A change that is cut off, by a power failure or a lost ssh connection, is looked into by the next
`fspec app install`, `uninstall`, `update`, `undo` or `upgrade` for that host, or `fspec capture`, before
anything else (`undo` picks what it takes back only after that). The commands that only answer, `upgrade
--dry-run` among them, leave it as it is. The commit under `refs/fspec/applying/<host>` is kept
and pushed when the host has it, and dropped when it has not. A host that cannot be asked then fails
that call (`refs/fspec/applying/desk is a change whose apply was cut off, and desk does not say whether
it has it`), and the ref waits.

An install applies the spec as of its commit, which is what `fspec apply` would do: changes pushed
from another machine but not yet applied here go in with it.

### Another machine must not undo it

`fspec apply --host e1504g` from the macbook converges e1504g to whatever the macbook's checkout
says, so a checkout that has not pulled would uninstall Firefox. After each apply that made a commit,
pushed yet or not, `fspec app` writes the commit to `~/.local/state/fspec/apps.json` on the host it changed (over ssh, as
`fspec app mark <commit>`, for `--host`), `fspec facts
--json` reports it as `apps`, and an apply refuses a spec that does not contain it (`git
merge-base --is-ancestor`), from another machine and from this one alike: `e1504g was last
changed by fspec app at 1a2b3c4d5e6f, which this checkout does not have; pull first`. A
`--dirty` apply is checked against its `HEAD`. A host whose fspec predates the field reports
none and is not checked.

`fspec app` itself is held to it as well, on this machine and over ssh, upgrades included: with a change
on the machine that was applied from elsewhere and never pushed, an install from a checkout that lacks
it is refused with that message before anything changes. The file also names the commit an apply is
about to bring and its scope (`{"commit":"1a2b...","applying":{"commit":"3c4d...","scope":"system"}}`);
that one counts from the moment the scope's `state.json` has it as `rev`, so an apply cut off right after
it is not lost.

`apps.json` is one account's. What the accounts of a machine share is its system, so
`/var/lib/fspec/state.json` keeps the last change of the system by `fspec app`, whoever made it, as `app`,
and a plain apply leaves that as it is. A change or an apply of the system from a checkout without that
commit is refused, for every administrator: `this machine's system was last changed by fspec app at
1a2b3c4d5e6f, which this checkout does not have; pull first`. That is read again under the lock of the
system's apply, so of two changes at once the second is refused (`another change of `fspec app` reached
this machine's system just now`) and can be run again. The administrator who made the unpushed change
pushes it with their next `fspec app` change. Where the commit is gone for good, `sudo fspec app mark none`
forgets it. `mark <commit>` is about the account alone, also as root.

## Search

```
fspec search <query> [--json] [--limit 30] [--offline]
```

One JSON line per package, best match first:

```json
{"id":"flatpak:org.mozilla.firefox","name":"Firefox","source":"flatpak","version":"159.0","icon":"/home/kyan/.cache/fspec/dev/flatpak/installation/appstream/flathub/x86_64/active/icons/128x128/org.mozilla.firefox.png","description":"Fast, Private & Safe Web Browser","installed":false,"owner":null,"installable":true,"run":true,"spec":"pkg(\"org.mozilla.firefox\", source = flatpak())"}
```

| Field | Meaning |
| --- | --- |
| `id` | `<source>:<ref>`, what `fspec app install`, `uninstall` and `fspec run` take |
| `name` | The catalog's display name where it has one (Flathub's AppStream), else the package name |
| `source` | `flatpak`, `zypper`, `pacman`, `apt`, `aqua`, `npm`, `cargo`, `brew` or `cask` |
| `version` | The catalog's newest version, or `null` where the catalog does not say (the distro's search, aqua) |
| `icon` | An absolute path to the catalog's 128px icon, or `null` (the launcher's `package` icon) |
| `description` | One line, or `null` |
| `installed` | Whether this machine has it, by any of the three owners below |
| `owner` | `spec` (a package in this machine's state, installed by an apply), `flatpak` (in `flatpak list`, outside the spec), `distro` (the package manager has it, outside the spec), or `null` |
| `installable` | Whether `fspec app install` can write this source for this machine: Flathub, the distro's own manager, aqua, github, npm and cargo on Linux; Homebrew, casks, aqua, github, npm and cargo on macOS |
| `run` | Whether `fspec run` starts it without installing |
| `spec` | The `pkg(...)` that declares it by hand |

`--offline` (the launcher's) leaves out crates.io and npm, the two catalogs asked over the network
per query, so a keystroke never waits on the network. The aqua registry and Flathub's id list are
fspec's own copies under `~/.cache/fspec/catalog/`, fetched again when a day old. Flathub's
AppStream catalog is flatpak's own, fetched in a process of its own by a search that finds none or
one a day old (`flatpak --user update --appstream flathub` against fspec's flatpak installation,
`~/.cache/fspec/dev/flatpak/installation`, so the user's installation is never touched); that
search answers from what it has, and the ones after it get names, summaries, versions and icons.
The newest of that copy, the user's and the system installation's is read, through an index under
`~/.cache/fspec/catalog/flathub-apps.json` read again only when the catalog changes.

`installed` costs one `flatpak list` and one `rpm -q` (`pacman -Qq`, `dpkg-query -W`) per search
for the rows shown, so it is right for distro base apps too.

## Info

```
fspec info <id> [--json]
```

One search hit's details for the launcher's Install pane, read where the catalog keeps them; a
field the catalog does not carry is `null`, never guessed:

```json
{"id":"flatpak:org.mozilla.firefox","source":"flatpak","name":"Firefox","version":"159.0","summary":"Fast, Private & Safe Web Browser","description":"When it comes to your life online ...","license":"MPL-2.0","developer":"Mozilla","download":"129.5 MB","installed":"345.2 MB","screenshot":"https://dl.flathub.org/repo/screenshots/org.mozilla.firefox-stable/752x423/...png","icon":"/home/kyan/.cache/fspec/dev/flatpak/installation/appstream/flathub/x86_64/active/icons/128x128/org.mozilla.firefox.png"}
```

A Flathub app's fields come off its own AppStream component in the same catalog search reads
(the description's paragraphs and list items as lines, the first screenshot's thumbnail closest
under 752px wide), and its two sizes off fspec's flatpak installation's cached summary
(`flatpak remote-ls --cached`), so nothing is fetched. A zypper package's come off `zypper
--no-refresh info`: name, version, summary, description and installed size; zypper has no
licence, developer, download size or screenshot to give. Any other source answers its id and
source. Reading the catalog whole costs about 1.5s, so the launcher asks once per row it shows.

## Install and uninstall

```
fspec app install <id> [--repo <url>] [--approve <review>] [--approve-built <name>]... [--host <h>] [--file <path>] [--for machine|user] [--detach]
fspec app uninstall <id> [--host <h>] [--file <path>] [--for machine|user] [--detach]
fspec app update <id> [--approve <review>] [--approve-built <name>]... [--host <h>] [--file <path>] [--for machine|user] [--detach]
```

### Ids

An id is what `fspec search`, `fspec app list` and `fspec app managed` print, and every command
takes it in that form:

| Id | Package |
| --- | --- |
| `pacman:btop` | `<source>:<ref>`, for every source |
| `flatpak:org.mozilla.firefox` | The app's stable branch on Flathub, for this machine's architecture |
| `flatpak:org.mozilla.firefox/x86_64/beta` | One arch and branch of it; both have to be there |
| `flatpak:fedora:org.gnome.Maps` | From the remote `fedora`; `flatpak:fedora:org.gnome.Maps/x86_64/stable` with a ref |
| `aur:visual-studio-code-bin` | A package of the AUR, by its package name, not its package base |

`flatpak:app/<id>/<arch>/<branch>`, flatpak's own full ref, is taken too and read as the third form.
`uninstall`, `update` and `undo` need the id the entry has: `flatpak:org.gnome.Maps` does not name
an entry from `fedora`, and the refusal gives the id that does.

The part after the source is one package's plain name, checked per source before it reaches a package
manager, since several read more in its place: a version (`foo>=2`), a glob, a group, a file, or an
order to remove (`foo-` to apt, `!foo` to zypper). Those are refused (`` `foo-` is not the name of a
package of apt ``). A name is letters, digits, `.`, `_` and `-`, starting with a letter or a digit, and

| Source | Also |
| --- | --- |
| `pacman`, `aur` | `+` and `@`, and `_`, `+` or `@` in front |
| `apt`, `zypper`, `dnf` | `+` |
| `npm` | `~`, and a scope: `@scope/name` |
| `brew`, `cask` | `+` and `@`, and a tap: `owner/repo/name` |
| `github`, `aqua` | `+`, and `/` between parts |

`--repo <url>` is the `.flatpakrepo` file that adds the remote, kept with the entry, so another
machine or a reinstall can add it. Without it the remote has to be one the machine already has.
Only a Flatpak from another remote than Flathub takes it.

### Detached

Without `--detach` they run in the foreground like `apply` and print the commit (`feat(apps):
install org.mozilla.firefox on g815 1a2b3c4d5e6f`). With it, fspec starts the same command in a
session of its own (`setsid`, stdio closed, the operation id passed down), waits until that
operation is listening on the stream, prints one line and exits:

```json
{"op":"1a1886361f4-71100","dir":"/run/user/1000/fspec/activity","socket":"/run/user/1000/fspec/activity/1a1886361f4-71100.sock"}
```

That is the launcher's "returns an operation id at once": the shell follows `<id>.sock`, and a shell
restart does not stop the install. `fspec activity --dir` prints `dir` on its own, made if it was not
there, for a caller that wants to watch it before it starts anything. The child stays in the caller's
cgroup and so in its login session, which is where polkit looks for the agent that answers a prompt.
A command that fails before it publishes fails the parent with its exit status.

On the stream an install is kind `install` (`uninstall` for an uninstall), source
`fspec:install:<id>`, title `Installing Firefox` (Flathub's name where its catalog is here, else
the package name), host the host it changes. Its phases are `resolving`, `committing` with item
`spec`, `evaluating`, the apply's own phases (`planning`, `preparing`, `committing`, per scope),
then `pushing`; the result is the apply's change count, and `outcome` says how it ended (below).
These are additions within version 1 of the protocol ([activity.md](activity.md)).

`fspec app uninstall` takes the entry out of `apps.star` the same way and applies the scope the
package was in. A package declared anywhere but `apps.star` is refused (`parsec (flatpak:...) is
declared in host g815's spec outside apps.star; take it out there`), which is what the owner
query's `removable` tells the launcher before it offers the action. Removal trashes the app's
data as any removal does; installing it again before `fspec gc` restores it. The lock entry stays
until the next `fspec update`.

A package that something else declared on this host needs is not removed: `jq needs libjq1; jq stays
declared, so nothing was removed`, with `(pkg:<name>)` after a package that is declared under another
name. It makes no difference which source, list or account declares it. The package manager is asked
before anything changes, and the entry stays in `apps.star`. dnf, apt, zypper and moss take a
package that nobody declares along, and fspec prints which (`fspec: apt takes jq along with libjq1`).
pacman and xbps refuse that too: `jq needs libjq1; pacman removes nothing that another package needs,
so nothing was removed`. A package manager that gives no usable answer, about what goes along or about
whether the package is installed at all, stops the removal too: `apt does not say whether libjq1 is
installed, so nothing was removed: ...`, with what it did say at the end.

`fspec app update` moves one listed package to its newest version: it resolves that package alone,
by its name and source, into `fspec.lock`, where every other entry stays as it was, a package of
the same name from another source on another host included. It commits that as `feat(apps): update
btop on g815`, applies the package's scope and pushes. The list does not change, so `undo` passes over
it, and an update is not something `fspec app` takes back. It is refused when the lock already has the
newest version the spec's age rule allows. An AUR package has no such rule: its review stands in for
the wait. An AUR package's update is also there when only a package it needs from the AUR moved. On the
stream it is kind `update`, source `fspec:update:<id>`, with an install's phases.

A package from the repos of a pacman distribution has no update of its own: they are built against each
other, and a newer one beside older libraries does not have to work. `fspec app update pacman:btop`
fails and names `fspec app upgrade`.

An install resolves the package the same way, alone. On a pacman distro the machine and a newer
package have to move together, so a package from a newer repo state than the machine's comes in
with `pacman`'s own rules; `fspec app upgrade` is what moves the rest. A Flatpak that `fspec.lock` has
under the key of before the remote was part of it keeps its commit, and that key gets the remote the
next time the lock is written; where the spec has the app from two remotes, `fspec update` has to
lock it again.

`fspec app list [--json]` prints the host's entries (`id`, `name`, `added`), what the sidebar's
updates and rollback rows (Plan 5.3) read. The updates row counts the upstream commits the
machine has not applied: `fspec facts --json`'s `applied` (the spec commit each scope's last
apply converged to, see design.md's State), not the checkout's `HEAD`, which an apply over ssh
from another machine never moves.

## For an app store

Everything here answers in JSON on stdout with `--json`, prints errors on stderr, and changes
nothing unless it says so. Fields may be added to any of these objects; none is taken away or
changes meaning.

### Whether this fspec is new enough

`fspec facts --json` prints `app`, one number for what `fspec app` offers a store. It is raised with
what a store has to rely on, and one number has all of the lower ones. An fspec from before the field
prints none, which is 0. It needs no spec and no root, so a store asks for it first and reads neither
`--help` nor an error to find out.

| `app` | Since then |
| --- | --- |
| `1` | `--approve-built` on `install` and `update`, `built` in `review` |

### Where an install goes

```
fspec app where [--host <h>] [--file <path>] [--for machine|user] [--json]
```

```json
{"host":"g815","account":"ana","file":"apps.star","module":"modules/apps.star","exists":true,"for":"user","list":"g815/ana","can_user":true,"loaded":true,"reason":null}
```

| Field | Meaning |
| --- | --- |
| `for` | `machine` or `user`: the list these options mean for this account, which without `--for` is the account's own where the spec gives it modules |
| `list` | That list's key |
| `can_user` | Whether `--for user` is possible: the spec has a `user(...)` with modules for `account` |
| `exists` | Whether `file` is there and is a list |
| `loaded` | Whether an entry in `list` reaches the host, tried out by evaluating the spec with one more entry in it. `null` when `exists` is false |
| `reason` | Why `exists` or `loaded` is not true, else `null` |

It reads the spec as `managed` does. A spec that does not evaluate or has no such host exits 1.

### Who manages a package

```
fspec app managed <id>... [--host <h>] [--file <path>] [--for machine|user] [--json]
```

One line per id, in their order, from one reading of the spec:

```json
{"id":"pacman:btop","state":"here","name":"btop","declared":"pacman:btop","file":"hosts/g815/apps.star","list":"g815","reason":null}
{"id":"flatpak:com.parsecgaming.parsec","state":"elsewhere","name":"parsec","declared":"flatpak:com.parsecgaming.parsec","file":"modules/media.star","list":null,"reason":null}
{"id":"pacman:vlc","state":"unmanaged","name":null,"declared":null,"file":null,"list":null,"reason":null}
{"id":"aur:yay","state":"unknown","name":null,"declared":null,"file":null,"list":null,"reason":"the spec does not evaluate: ..."}
```

| State | Meaning |
| --- | --- |
| `here` | In the list these options name, and that entry is what declares it. `fspec app uninstall` with the same options takes it out. `update` takes it too, except a package of a pacman distro's repos, which only `fspec app upgrade` moves, and one the lock already has the newest of |
| `elsewhere` | The host declares it, but not (or not only) there. `file` is the file with the `pkg(...)`, from the spec's directory, a `gh:` load by its own name, or the list file with `list` its key when it is another list. `fspec app` refuses to change it, and that refusal names the same place |
| `unmanaged` | Nothing on the host declares it, and no apply of this machine put it there, as a package or as what one of the AUR needs. Whether it is installed is the package manager's to say |
| `unknown` | It cannot be said, and `reason` tells why. Treat it as managed: do not remove it |

- The spec read is the one the next `fspec app` change builds on: this host's commit that no push has
  taken yet when there is one, else the upstream tip as last fetched. Nothing is fetched.
- `declared` is the id of what the spec has. A Flatpak is matched by its app id, so asking for
  Flathub's build finds the declaration of another remote's, with the id that names it. A name inside
  the `packages` of `arch(...)` and the like counts, with `elsewhere`; a pacman and an AUR package of
  one name are the same package to pacman, so each answers for the other.
- `unknown` is also the answer when what the spec says and what is there differ: the checkout has
  uncommitted or unpushed edits that declare the package, or take it out, and when the last apply
  of this machine installed a package that spec no longer has.
- A package an apply installed because one of the AUR needs it is `unknown` too, from the AUR and from
  the repos alike: fspec removes it with the last package that needs it.
- With `--host` for another machine, what the spec does not declare is `unknown`: only that machine
  knows what its applies left there.
- Give `uninstall` and `update` the id in `declared`. It has the remote and the branch of a Flatpak
  where the entry has them.
- It exits 0 whatever the states are.

### AUR packages

A PKGBUILD is a stranger's script, so nothing of it runs, and nothing is committed, before the
caller has said yes to the exact files.

```
fspec app review aur:<name> [--host <h>] [--file <path>] [--for machine|user] [--json]
```

```json
{
  "id": "aur:foo",
  "review": "sha256-9f2c...",
  "listed": true,
  "changed": true,
  "packages": [
    {
      "base": "foo-lib", "names": ["foo-lib"], "version": "1.2-1", "rev": "2bd1c421...", "was": null, "needed_by": ["foo"],
      "repo": ["cmake>=4"], "on": ["x86_64-linux", "cachyos"],
      "url": "https://aur.archlinux.org/pkgbase/foo-lib",
      "files": [
        {"path": "PKGBUILD", "text": "pkgname=foo-lib\n...", "size": 912, "sha256": "41c0...", "was": null, "was_sha256": null},
        {"path": "logo.png", "text": null, "size": 20480, "sha256": "9be2...", "was": null, "was_sha256": null}
      ],
      "built": []
    },
    {
      "base": "foo", "names": ["foo"], "...": "...",
      "built": [
        {
          "approve": "sha256-77d0...", "package": "foo", "version": "2.0-1", "file": "aur-packed-9f2c...-foo-2.0-1-x86_64.pkg.tar.zst", "hash": "sha256-1b3e...",
          "items": [
            {"path": "/usr/share/libalpm/hooks/foo.hook", "why": "pacman runs what it says as root, ...", "mode": "0644", "owner": "root:root (0:0)", "size": 131, "sha256": "aa10...", "link": null, "text": "[Trigger]\n...", "files": null, "shown": false},
            {"path": "/usr/bin/foo", "why": "runs with the rights of its owner, ...", "mode": "4755", "owner": "root:root (0:0)", "size": 40120, "sha256": "c2f4...", "link": null, "text": null, "files": null, "shown": false},
            {"path": "/opt/foo/", "why": "fspec does not know that nothing acts on it by itself", "mode": "0755", "owner": "root:root (0:0)", "size": 98304211, "sha256": "e71d...", "link": null, "text": "0755 root:root (0:0)   40120 /opt/foo/foo\n...", "files": 245, "shown": false}
          ]
        }
      ]
    }
  ],
  "repo": ["cmake>=4", "qt6-base"]
}
```

| Field | Meaning |
| --- | --- |
| `review` | Names what was shown: the package as declared, its files and commits, the hosts each is built for and what `fspec.lock` had before. What `--approve` takes |
| `listed` | Whether the package is in the list already, so this reviews an update |
| `changed` | Whether this is something else than `fspec.lock` has, in any of its packages. `false` for a listed package: there is no update |
| `packages` | Everything the AUR is asked for, in build order: the packages it needs from the AUR, then its own. One `base` is there more than once when two kinds of host build it differently, as Arch and CachyOS do where only one of them has a dependency in its repos |
| `on` | The kinds of host in the spec that build this package, by the keys `fspec.lock` has them under |
| `rev`, `was` | The AUR git commit, and the one `fspec.lock` has, or `null` |
| `files` | Every file of that commit, `PKGBUILD` first, then `.install` files, `.SRCINFO` last. `text` is `null` for a file that is not text (it has a NUL or is not UTF-8): show its `size` in bytes and its `sha256` in hex instead, which every file has. `was` is the text at the locked commit, for a diff, and `was_sha256` the hash there, `null` for a file that is new. A link to another file of the commit is that file's text, and the build gets a copy; one that leads anywhere else fails the review |
| `built` | What this machine built from these files that is outside [the places nothing acts on](aur-places.md), per built package. Empty before a build, for another `--host`, and once it was agreed to. `approve` is what `--approve-built` takes. An item is a text (`text`), a link (`link` is where it leads, with what the package has there in `text` when that is text), many files of one directory (`files` is how many, `path` ends in `/`, `text` is a list of them, `size` and `sha256` are over all of them), or none of these: show its `size` and `sha256`. An empty directory has a `path` that ends in `/` and no `files`. `shown` is `true` when its text is that of one of the `files`, so only its place is new. `why`, `mode` and `owner` are for the user to read |
| `repo` | What the builds need from the distribution's own repos, as the PKGBUILD writes it (below). On a package it is what that build needs, beside `packages` it is all of it |

A need in `repo` is `<name>` or `<name><op><version>`, with `=`, `==`, `>=`, `<=`, `>` or `<` for `<op>`, as
makepkg and pacman read it; `==` means `=`. `<version>` is `[epoch:]version[-release]`, compared as
`vercmp` does, and a release counts only when both sides have one. `<name>` is a package or something
one provides, a library (`libfoo.so`) included, and what provides it without a version answers only a need
without one. A need can be there more than once with different bounds, and all of them hold.

Then `fspec app install aur:<name> --approve <review>`, or `update`, does what was shown: it takes
the commits of that review, not whatever the AUR has by then, reads their files again and refuses
when anything the review names is different: the files, how the spec declares the package, which kinds
of host build it, or the entry `fspec.lock` has. The rest of the spec may have moved. A review is kept in
`~/.cache/fspec/aur/reviews`, and one that is gone or does not match fails with outcome `failed` and
`code` `review`: ask for a review again. So does an install or update without `--approve`, also of files
that `fspec.lock` has already. The approval is checked once the package is resolved, so a change that fails
before that, on the network, the declaration or the AUR's answer, has `code` `null`. In a terminal, `fspec app install aur:<name>` prints the files
and asks.

A PKGBUILD or install script that is not text fails the review, and so does a dependency or a version with
characters pacman does not allow, since what someone is shown would not be what runs. An install also fails after
the build, with nothing installed, when the package has an install script that is not one of the `files`, a file
root would go by that nobody can be shown or that others than root can change, or anything in its archive that fspec
does not know.

It fails too, with `code` `built`, when the build made something that can act before anybody starts it, also from one of the `files`: a
pacman hook, a systemd unit, a setuid program, or any file outside [the places nothing acts on](aur-places.md). The package stays in the cache.
Ask for the review again, show the `built` of every package, and after a yes repeat the install or update with
`--approve <review>` and one `--approve-built <approve>` for each. It names that one package file and everything in
it that is shown, so another build needs another yes. A caller that does not know `built` never gets such a package
installed. In a terminal fspec prints it and asks.

The files are data from a stranger: a program that prints `text`, `path` or any other field to a terminal has to take the
control characters out. The JSON itself has them as `\u` escapes.

A review reads the newest commit the AUR has. When the AUR does not answer, it exits 1 with the
reason; nothing is retried.

`fspec.lock` gets the commits and a hash of their files, so the commit to the spec holds the approval:
another machine's apply, a reinstall after `fspec app undo` or a rebuild builds those files and no
others. It asks once more when the build there made something of that kind that is not in those files, and
fails when nobody can answer. The build runs in the system scope of the apply as the account that
started it, never as root, with `makepkg`; what it needs is installed first, and what only the build
needed is removed after it. `base-devel` stays once a build needed it, since every build does. pacman
installs the result. An uninstall takes along what was installed for the package and nothing needs any
more, from the AUR or not. What two packages need goes with the last of them, in whatever order they
are removed. On Aurora Silicon what a build needs is resolved against the publication the host is
pinned to, and passes the same checks as every other package there.

### Upgrading the distribution

```
fspec app upgrade [--detach]
fspec app upgrade --dry-run [--json]
```

The one way to update the distribution's own packages while the spec manages the machine: this
machine, all of its packages together, never a few. It

1. moves the pin of this host alone in `fspec.lock` to what is newest: the publication on Aurora Silicon,
   the snapshot on Tumbleweed, and the version of every distro package it locks by file, which on a
   pacman distro is read from the repos as they are now, never from pacman's own last refresh;
2. commits that (`feat(apps): upgrade g815`), when anything moved;
3. applies the system scope, with the distribution's own full upgrade (`pacman -Syu`, `zypper dup`)
   in it, under the apply's rules: the btrfs snapshot first, and on Aurora the previous boot entry kept
   and the boot chain checked;
4. pushes, when there is a commit.

On a pacman distro step 3 fetches the package lists beside pacman's own, fails before anything changed
when they have another version of a package than `fspec.lock` (`btop is at 2-1 in the repos, fspec.lock
pins 1-1; nothing was upgraded`), and upgrades from those same lists. `fspec app upgrade` then starts
again at step 1, up to twice. A locked package that the repos do not have any more, or only one that provides
it, fails there as well (`btop is not in the repos any more, fspec.lock pins 1-1`). After the upgrade every
locked package has to be installed at its locked version, or the apply fails.

AUR packages, Flatpaks and other packages of the lists stay where the lock has them; each has
its own `update`. It is for pacman distros and Tumbleweed, whose `system` the host declares; any
other fails at once. An upgrade that fails before the packages moved commits nothing to the spec. pacman
upgrades all of its packages or none, and does not go back once it has: when a later step of the apply
fails, the new packages stay, none of them is put back on its own, and the btrfs snapshot is what holds
the old ones. The spec then keeps the commit, pushed as after any change, since its pins are what the
machine has: the outcome is `failed` with that `commit`, and the next `fspec apply` finishes what did not
work. On Tumbleweed a failure goes back: the old snapshot's repositories first, then `zypper dup` to them.
An upgrade that a power cut stopped between two packages is neither in nor out, so the next apply or change
is refused and names what finishes it (`pacman -Su`, or `zypper dist-upgrade`), and works again after that.
The same goes for an upgrade that moved nothing in the lock, and for one that ran on newer package lists than
it was planned on.
`--dry-run` changes nothing and prints what is
newer:

```json
{"pin":{"from":"testing-20261221.8","to":"testing-20261228.1"},"packages":[{"name":"linux-aurora","from":"6.19.1-1","to":"6.19.2-1"}]}
```

`pin` is `null` for a distribution without one. `packages` is pacman's own answer on the lists the upgrade
would use, so a package that comes in new has `from` `null` and one that is replaced has `to` `null`. It
is `null` where only the upgrade itself can tell: on Tumbleweed, and when pacman has no answer, which
stderr then gives the reason for. On the stream it is kind `upgrade`, source `fspec:upgrade:<host>`, title `Upgrading g815`, with
an install's phases. `result.summary` is `48 packages upgraded`, and `outcome.packages` names them, read
from the package manager before and after. When that last reading fails `packages` is `null` and the summary
`upgraded`, which does not change the outcome. `outcome.commit` is `null` when nothing moved in the lock, as
on Arch with no package locked by file. Such an upgrade pushes nothing, `pushed` is `true`, and the
commit of an earlier change that still waits for its push goes on waiting.

### How it ended

The operation carries `outcome`, `null` while it runs and for every kind but `install`, `uninstall`,
`undo`, `upgrade` and `fspec app update`:

```json
"outcome": {"state":"applied","commit":"1a2b3c4d5e6f...","pushed":true,"code":null,"packages":null}
```

| `state` | The machine | The spec |
| --- | --- | --- |
| `applied` | Has the change | Has it, pushed |
| `pending-push` | Has the change | Has it in a commit kept on this machine. The next `fspec app` change pushes it, or names the merge it needs when the branch has moved on, which can be the case at once: then the change could not be made again on the new tip, and stderr says why |
| `recorded` | **Does not have it**: this account cannot change the system | Has it; the next system apply by an administrator installs or removes it. `pushed` says whether the upstream has the commit yet |
| `failed` | With `commit` `null`: is as it was, put back by the apply's journal, what it had installed by then included, with two exceptions that `error` tells of: a step back that failed too, which the next apply tries again, and an `upgrade` that moved nothing in `fspec.lock`, whose packages can be in. With a `commit`: has the change, or for an `upgrade` its packages; what failed is something else, and `error` says what | Is as it was when `commit` is `null`, else has that commit, and `pushed` says whether the upstream does |
| `unknown` | Only from `fspec app result`: fspec was killed while it changed the machine. The next apply repairs it first | |

Only `applied` and `pending-push` mean installed (or removed). `code` is `review` when a package of
the AUR needs its files approved, `built` when what its build made needs that, else `null`; `packages` is an upgrade's list.

```
fspec app result <op> [--json]
```

prints the operation as the stream's last line has it, `{"v":1,"type":"result","op":{...}}`, or as it is
now while it runs. It is kept in `~/.local/state/fspec/apps/results` for the last 100 operations and
is written before the socket closes. An id it does not have exits 1.

### Stopping one

`cancellable` on the operation is `true` from its start until just before the machine changes: while it
evaluates, waits in the queue, resolves and writes the commit. A `SIGTERM` to the process group of `pid`
(a detached operation leads its own) then ends it with machine and spec as they were, and
`fspec app result` says `failed`. Once `cancellable` is `false` a detached operation ignores
`SIGTERM`: it finishes, or fails and puts the machine back. A build from the AUR is part of that.

## Capture

```
fspec capture [--dry-run]
```

Run on a Mac by someone who installed with Homebrew before the spec managed it: it reads `brew
info --json=v2 --installed` (formulae with `installed_on_request`, which leaves out what came in
only as a dependency, and every cask), and adds each one that no package on the host installs (matched by
Homebrew name, for any user) and whose name is free in the caller's list and its packages (with `brew_user`, among every
system-scope package on the host too; a clash is skipped and named), as `brew:<name>` or `cask:<name>`, to the caller's list (the same list `fspec app`
uses). The edit is made, resolved into `fspec.lock`, committed (`feat(apps): capture 12 apps on
studio/ana`) and pushed exactly as an install is, but nothing is applied: the packages are
already on the machine, and the next apply finds them there. `--dry-run` prints what it would
add and stops. On a Linux host it refuses, since it reads Homebrew. A formula from a tap is
written `brew:owner/repo/name`, named `name`, and the written module installs it from that tap.

## Owner query

```
fspec app owner <path or desktop id> [--json]
```

```json
{"path":"/var/lib/flatpak/exports/share/applications/org.mozilla.firefox.desktop","id":"flatpak:org.mozilla.firefox","pkg":"org.mozilla.firefox","source":"flatpak","owner":"spec","removable":true,"file":"apps.star","list":"g815"}
```

A target with no `/` is a desktop file id (`org.mozilla.firefox`, with or without `.desktop`),
looked up in `$XDG_DATA_HOME`, the user's and the system's Flatpak exports and `$XDG_DATA_DIRS`.
The package behind the file is found from where it is:

- inside a store package once its links are followed (`/usr/local/share/applications` links into
  `/opt/fspec/store/<dir>`, the user store's into `~/.local/share/fspec/store/<dir>`): the package
  whose state record keeps that `store/<dir>`, always `spec`;
- a desktop file an atoll install wrote (`$XDG_DATA_HOME/applications/<bundle id>.desktop`): the
  `mac(...)` package whose user state record names that path, always `spec`, with `source`
  `mac`;
- under a Flatpak `exports/share/applications`: the file's stem is the app id;
- anywhere else: the package manager's owner query (`rpm -qf`, `pacman -Qoq`, `dpkg -S`).

`owner` is `spec` when a package in this machine's state installs that, else `flatpak` or
`distro`; with no package behind the file every field but `path` is `null`. For a `spec` package the
rest is what `managed` says of it, asked for the machine's list in `--file` and for the caller's own:
`removable` is true when either answers `here`, `file` is where the spec has it (the list's own file, not
the module that reads it) and `list` that list's key, or `null` when it is in none. So another person's
app is not `removable`, with `list` naming whose it is, and `uninstall --file <file>` with `--for
machine` or `--for user`, by `list`, takes out what is. `id` is the entry's when a list has it.

## Privileges

- The edit, the commit, the push and the user scope run as the user. The spec is never written
  as root.
- Every source the module writes on Linux installs in the system scope (`flatpak()` installs
  `--system`), so an install changes it, as an apply does.
- The system scope runs as root through `sudo` when `sudo -n true` succeeds (no password asked)
  or stdin is a terminal (asked there, as today). With neither, which is how the shell runs it,
  fspec hands it to `pkexec` with the same arguments, so the prompt is the session's polkit
  agent's and fspec never holds a password. pkexec drops the environment, so `SSH_AUTH_SOCK`
  does not reach the system scope and a `git(...)` package with no CI build cannot use builders
  from a shell install; installs from a terminal still can.
- On a pacman distro an install brings nothing else to another version. Where it can only go in after the
  whole system is upgraded (`cachyos(...)` or a new Aurora publication that an apply has not brought in
  yet), it is refused: `the whole system has to be upgraded first, which a failed change of one app
  could not take back; run `fspec apply`, and then this again`. Tumbleweed is held to the same while the
  spec pins another snapshot than the machine has: `the whole system has to move to snapshot 20261228
  first, which is no change of one app; run `fspec apply`, and then this again`.
- A refusal fails the operation before anything in the system scope changed: pkexec's 126 reads
  `system scope apply: authorisation cancelled; nothing in the system scope changed`, its 127
  `not authorised to change system software (no polkit agent answered, or the password was
  refused)`. The user scope and the commit are not touched.
- pkexec matches a polkit action's `exec.path` after resolving links, and
  `/opt/fspec/current/bin/fspec` resolves into the store, so a spec that wants a named prompt
  declares a real file for pkexec to run, `/usr/libexec/fspec/fspec` (mode 0755, `exec
  /opt/fspec/current/bin/fspec "$@"`). fspec runs that file when it exists and
  `/opt/fspec/current` is the running binary. The action beside it, at
  `/usr/share/polkit-1/actions/dev.formalsnake.fspec.policy`, names the prompt and keeps the
  authorisation five minutes (`auth_admin_keep`) so an install and its undo prompt once:

  ```xml
  <action id="dev.formalsnake.fspec.system-scope">
    <description>Change system software</description>
    <defaults><allow_active>auth_admin_keep</allow_active></defaults>
    <annotate key="org.freedesktop.policykit.exec.path">/usr/libexec/fspec/fspec</annotate>
  </action>
  ```

  Without it pkexec asks under its generic `org.freedesktop.policykit.exec` action, every time;
  an fspec run from anywhere else (a build, `~/.cargo/bin`) is asked for under that action too.

## Rollback

- **Undo an install or removal**: `fspec app undo [<id>] [--commit <sha>] [--host <h>] [--file <path>]
  [--for machine|user] [--detach]` finds the
  newest `feat(apps): install|uninstall <name> on <host>` commit touching `apps.star` on the
  upstream branch (of `<id>`'s package when given), reads the entry as that commit listed it, and
  runs the inverse (`fspec app uninstall` or `install` of that id) through the same steps. A
  reinstall before `fspec gc` brings the app's data back from the trash, as any reinstall does.
  `--commit`, an `outcome.commit`, undoes that change instead of the newest one, and is refused when it
  is not an install or removal in this list. An update has no undo. A reinstall takes the entry
  whole, the Flatpak remote included, and builds an AUR package from the commit `fspec.lock` still has,
  which was approved; where the lock has dropped it, it needs `--approve` like an install, and undo
  then fails with `code` `review`.
- **Roll the machine back**: `fspec rollback` repoints the previous generation as it always has.
  The spec still holds the app, so `plan` reports it as drift until the spec is reverted; the
  shell offers the inverse `fspec app` call instead of `rollback` for anything `fspec app` did.
- **A failed install** needs neither: see step 4 above.

## Run once

```
fspec run <pkg> [--bin <name>] [--update] [--detach] [-- <args>]
```

Runs a package without adding it to the spec, the verb that replaces `nix run` and the
launcher's old `:nix` route.

- `<pkg>` is a store package as `dev.star` writes one: `ripgrep` (aqua), `github:sharkdp/bat`,
  `npm:cowsay`, `cargo:xh`, or a search id of those sources.
- fspec writes a one-package `dev.star` under `~/.cache/fspec/dev/once/<hash>/`, resolves its
  `fspec.lock` there the first time (`--update` resolves again), and activates it exactly as
  `fspec dev` would: the package unpacks into the user store (`~/.local/share/fspec/store`, or
  the system store's copy when it already has one), with its commands in a link farm. Nothing is
  written to the spec, the apps module or any state file, and no privilege is needed.
- The command run is `--bin`, else the package's only command, else the one named after the
  package; otherwise it fails listing them.
- In a terminal it runs in the foreground with the terminal, and fspec exits with its status;
  a command that cannot start fails the operation. `--detach` is how a GUI app is
  launched: the command starts in a session of its own with no terminal and fspec exits once it
  has started, so the shell starts `fspec run --detach <pkg>` the way it starts any app (its own
  scope, the activation token in the environment) and the app outlives fspec.
- On the stream it is kind `run`, source `fspec:run:<pkg>`, title `Running ripgrep`:
  `resolving` while it has no lock, `preparing` while it unpacks, and `succeeded` with summary
  `started` when the command starts. The operation ends at the start, not when the app exits.
- **How long it lives**: each run touches its link farm. `fspec gc --older-than <age>` drops run
  farms not used within the age, then the user-store packages no farm links into, the same rule
  `fspec dev` projects follow, and deletes the run's `dev.star` and lock with them. A package
  later installed for real is a separate system store path and is unaffected.

- **A Flathub app** (`flatpak:org.mozilla.firefox`) is installed into fspec's own flatpak
  installation, flatpak's per-user one moved by `FLATPAK_USER_DIR` to
  `~/.cache/fspec/dev/flatpak/installation` with Flathub added there, and `flatpak run` from it.
  The user's `flatpak list`, their exported desktop files and the spec never see it. Runtimes the
  system installation has are used from there; any other is downloaded beside the app. The
  download is the run's `preparing` phase, its progress in unit `percent` with the app's name as
  `item`, and a `downloading NN%` line in a terminal. Each run touches `used/<id>`; `fspec gc
  --older-than` uninstalls the apps not run within the age and the runtimes left unused, and the
  whole installation once no app remains.
- **A bare name aqua lacks** runs the one package of that exact name the catalogs offer
  (`fspec_sources::catalog::pick`): `firefox` prints `firefox: running flatpak:org.mozilla.firefox`
  and runs it. An app of the name (Flathub, Homebrew, the distro) outranks npm and crates.io,
  where short names are often squatted, and only a runnable one is picked; with none or two the
  run fails listing the candidates, runnable rows first. The choice is kept under
  `~/.cache/fspec/dev/names/` until `--update` or `fspec gc`.
- **Distro and Homebrew packages** cannot run without being installed: unprivileged zypper
  resolves no dependencies (`install --dry-run` wants root), and the packages assume their own
  paths under `/` (Firefox's launcher sets `MOZ_DIST_LIB=/usr/lib64/firefox`). `fspec run` refuses
  them naming the `fspec app install` that installs them, and search rows from those sources
  carry `run: false`.
