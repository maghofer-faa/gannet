# gannet guide

The details behind the [README](../README.md): the command line, settings, trust
between PCs, and running the agent as a service.

## Copying from the command line

On the machine that has the files (the sender), export a folder:

```sh
gannet-agent --listen 0.0.0.0:7700 --export scans=D:\scans
```

On the machine that should receive them, run an agent and copy with `gannet`:

```sh
gannet-agent
gannet copy --from sender-host:7700 --src scans/reel1 --dest E:\incoming\reel1
```

`gannet` shows live progress and ends with a report (verified, skipped,
failed). Running the same copy again resumes it: committed files are
skipped, and an interrupted one continues from its last checkpoint, which gannet
makes about every 10 seconds. A committed file that was changed or deleted in the
destination since is not skipped. A changed one is treated like any other file that
is already there and differs (`--on-conflict`): replaced, unless you chose otherwise.
gannet notices a change by the file's size or time. Files only get their final name
once they are complete, verified (XXH3-128) and synced to disk.
`gannet jobs`, `gannet watch <id>` and `gannet cancel <id>` manage running jobs.
`gannet ls --from sender-host:7700 [scans/reel1]` lists the sender's exports or
a folder of one (both agents need protocol 6).

A copy on one PC uses the same engine: `gannet copy D:\scans\reel1 E:\take2.mov
--dest Y:\incoming` copies each file or folder into the destination (a folder
under its own name), all as one job, with the same resume, verify and options.
Only sources with the same name get a job of their own.
The agent reads the sources through a private sender on 127.0.0.1 that only
it can open. Copies on one PC to the same destination disk run one after
another; the others wait as queued. `gannet pause <id>` stops a job (a queued
one leaves the queue) and `gannet resume <id>` runs a paused, cancelled,
failed or interrupted job again, copying only what is not verified yet.
`gannet copy --move ...` moves instead: once the copy is done with nothing
failed, each original whose copy was verified (and that has not changed
since) is deleted, then the folders that left empty and the empty ones that
are at the destination too. Originals the job did
not copy, such as files skipped because they were already there, stay.

### Several targets

Give `--dest` more than once to copy to several targets at the same time:
`gannet copy D:\scans\reel1 --dest E:\archive --dest F:\archive`. The files are
read only once, also from another PC. Each target gets what a copy to it alone
would get: its own verification, log, report and, if asked for, checksum list, and
it is resumed by the same rules.

- Every target is a job with its own ID. `gannet pause <id>` or `gannet cancel
  <id>` stops only that one. `gannet resume <id>` continues it alone, which reads
  the source again; `gannet resume <id> <id>` continues several together.
- The slowest target sets the pace. One that is full, unplugged or takes nothing
  for 30 seconds while the others wait leaves the copy, and the others go on. The
  agent tries it again by itself (not with `--no-auto-resume`): a full one once
  there is room for the rest, one that went away once its folder is back, for
  about an hour.
- A file that can't be written at one target fails only there, and files that
  exist already are looked at, and decided, for each target.
- On one PC, the copy starts when the disks of all its targets are free. Copies
  behind it wait for it on those disks.
- The same folder twice, or a target inside a folder that is copied, is refused.
  Two folders on the same disk are possible, but the disk then writes everything
  twice.
- With `--move`, all originals stay until every target is done and has no file
  that failed, changed or waits for a decision. Then each original goes that every
  target has a verified copy of. While a target failed, is paused or has no room,
  nothing is deleted, also after a restart of the agent. Resume that target, or
  give it up with `gannet leave-out <id>`: then the originals are deleted without a
  copy there.

### Empty folders

Empty folders are copied as well, so a prepared folder structure arrives
complete; the log and the report say how many. With filters, an empty folder is
left out if it is unticked, if a pattern covers it (`--exclude 'proxy/**'`), or if
there are include patterns and none does (`--include '*.dpx'` copies no empty
folder). Frame range, size and date are about files only. A folder that has files
but none that the filters keep is not created. Between two PCs, both need protocol
10. With an older one, the files are copied without the empty folders: an older
receiver counts them as left out by the sender, and a newer one says in its log
that the sender could not tell about them.

What the source has but no copy can take is left out: links, files and folders
that can't be read, and names that do not work everywhere (`gannet copy` prints
`LEFT OUT path: reason`). A new transfer in the window says so before it starts,
**Files & Filters…** lists the entries, and afterwards they are in the job's
status and log. The report file has up to 1,000 of them by name (`left_out`), and
how many there were in all (`sender_skipped`). What the filters leave out anyway,
or what is unticked, is not among them. Files whose names differ only in upper
and lower case are copied, but named as a warning, since Windows and macOS can't
keep both. Between two PCs, both need protocol 11; with an older one, there is
only the number.

Image sequences that lack frames are named in the same places, for each folder:
`WARNING scan/reel_042: 2 frames missing: 1100, 1200`. This is only a warning and
stops nothing. A sequence is ten or more image files (`.dpx`, `.exr`, `.tif` and
others) that differ only in their number and have no more gaps than frames. What
counts is the source: frames that a filter leaves out or that are unticked are not
missing. With a frame range, only the frames in it count, and files added one by
one are not looked at. Frames missing before the first or after the last one can't
be known. For what another PC sent with `gannet send`, both need protocol 12.

`gannet checksums <id>` saves a list of what a finished job copied, with the
XXH3-128 hash of each file: a text file in the format of `xxh128sum`, named after
what was copied (`reel1.xxh128`), in the target folder. `xxh128sum -c
reel1.xxh128`, run in the folder the list is in, checks the files with it. `--out
FILE` writes it somewhere else; if that is not above the files, the paths in it
start at the job's target folder. A list that is already there is never replaced.
The hashes are the ones the copy was verified with, so the files are not read
again, except those that were already there and that the job skipped: they are
read now. Each file is looked up first. One that is gone, or whose size or
modification time is no longer that of the copy, is left out, and so is
everything the job did not copy (failed files, conflicts, files kept as they
were). The command names what is left out and then ends with exit code 1. When the
same copy has run several times, the latest run has the list.

`gannet copy --save-checksums` saves this list by itself, once every file is in place
and, with `--move`, before an original is deleted. If the target folder has a list with
the same content already, that one stays and nothing is written; next to a different one,
the new list gets the next free name (`reel1 (2).xxh128`). The progress says so while files
that were already there are read for it. Files that failed are not in the list, and the
job's log names what is left out. If the list can't be written, the copy still counts as
done, with a warning. A copy that is paused or cancelled saves none; it does when it is
resumed and ends. Neither does one with conflicts that wait for a decision, until they
are resolved.

`gannet check <list>` checks files against a checksum list. Besides gannet's own
lists it takes those of `xxhsum` (XXH64, XXH3, XXH128), `md5sum`, `sha1sum` and
`sha256sum`, in both styles these tools write (`<checksum>  <file>` and with `--tag`),
from Windows or Unix. The files are looked for in the folder the list is in; `--dir
FOLDER` names another one. Each file is read from the disk, not from the system's
cache, and nothing is changed or written there. What can come out for a file:

- **OK**: it has the checksum in the list.
- **Changed**: it has another one.
- **Missing**: it is not there.
- **Unreadable**: it is there, but reading it failed.
- **Not checked**: the list has it in a way gannet can't check, such as a kind of
  checksum it doesn't know, a line it can't read, or a path that leads out of the
  folder.

Files in the folder that the list doesn't have are counted too; they say nothing
against the others. The exit code is 0 only if every file in the list is OK, 1 if not,
and 2 if the check did not get to its end. A list with no checksum in it is an error.
A list with checksums of 32 digits may be MD5 or XXH128; if it doesn't say which, by
its name or in its lines, a file may fit either.

A check is a job of the agent like a copy: it waits for others on the same disk, it
goes on when the terminal or window closes, and its result stays in the list. It can be
cancelled but not paused. If the agent stops during a check, it does the check again
from the start the next time it runs. Files on a hard disk are read one after the other,
those on an SSD or a share four at a time.

`gannet-gui` shows the same jobs in a window: a table with a row for each
transfer, and below it the selected one with its speed so far, its files and
its log. The log says when each file was in place and how long it took. The
frames of an image sequence share a line per thousand, and so do other files
after the first 30, except those that took 5 seconds or more. A finished
transfer shows how long it took in all in the table's **Time** column.
The speed graph fits the speeds of most of the copy: a short burst that was much
faster runs out of its top, and **peak** beside the scale says how fast it was.
While a copy runs, each file on its way has a bar of its own; with
**Read back** on, the bar turns green while the file is read again from the
target, and so does the row's own once everything has arrived. The buttons above the table (**Pause**, **Resume**, **Cancel**, **Open
folder**) are about the selected row. Escape closes the lower part; Enter, a
double click or Ctrl+\ opens it again.

A transfer to [several targets](#several-targets) is one row: "3 targets, 1 failed".
It says **Verified** only once all of them are, and "2 of 3 verified" until then. The
lower part lists the targets in place of the speed graph, each with how far it is, its
speed and time, the space that will be free there, and its own **Pause**, **Cancel** and
**Resume** or **Retry**; the others go on meanwhile. The files, log and options below are
those of the target selected there (a click, or Alt+Up and Alt+Down). A target that the
others wait for says that it "sets the pace". The buttons above the table are about all
targets: **Resume** continues every one that lacks something, together, and **Open
folder** opens the selected one. A failed target of a move can be left out with **Leave
out…**: after a question, the originals are deleted without a copy there.

The window says when a copy has ended, and the system does too while the window is not
in front. That goes for copies on this PC, for those from another PC and for what
another PC copied from this one, and it names that PC. Copies of one kind that run at the
same time give one notice, once the last of them has ended. There is none for a copy that
was cancelled or paused, on either PC, and none while gannet still tries to get a lost
connection back. Whether everything is in place is for the PC that receives to say, so
this one tells of a copy to an older gannet (0.7 or before) only when all was sent, not
when it failed there.

**Save checksums…**, in the menu of a finished transfer and in the lower part,
saves the same list as `gannet checksums`. It says first where the list goes
(**Change folder…** picks another place), and afterwards how many files are in it
and which are not. **Save checksums when done**, among the options of a new transfer to a
folder on this PC or a share, does it without asking, as `gannet copy --save-checksums`
does. It is off at first; Settings has it among what new transfers start with.

**Check files…** does the same as `gannet check`: choose the list, look at the folder
its files are looked for in (**Change folder…** picks another), and **Start**. The check
is a row in the table that says how many files are OK, changed or missing; the lower part
lists the files, those with a problem first. **Check again…**, in its menu and in the
lower part, starts the same check once more.

Ctrl+click selects several transfers, Shift+click all up to the one clicked,
Ctrl+A all of them. **Delete** takes the selected ones out of the list, **Clear
all** every one. Copied files stay, and so do the agent's reports; a transfer
that isn't finished is stopped, after a question. **Undo**, for a few seconds,
brings the rows back.

**New transfer** adds a draft and sets it up in the lower part: From and To side
by side, each either this PC or a device, with an arrow between them that says
what happens (gray until both are chosen) and the `gannet copy` options below.
The star beside a target makes it a favorite. **Favorites** lists those
with their free space: a click on one makes it the target, a tick adds it to the
others, a click on its star takes it out of the list. The line at the bottom of From says how much is
copied, the one at the bottom of To where it arrives and whether it fits.
**Files & Filters**, in From, shows the
folders as a tree to tick, and leaves files out by type, frame range, size or
date (days on this PC's clock; `gannet copy` takes UTC), also when the target is
a device: the other PC is then offered only the rest. Files dragged onto From or
To go there, and onto the table above, into a new transfer; dropped onto a
favorite shown while dragging, they are copied there at once.

To takes several folders, which get the same files at once (see [Several
targets](#several-targets)): each **Add…**, dropped folder, pasted path (Ctrl+V) or
tick in Favorites adds one, the cross beside a target takes it out. If one may be too
full, Start asks whether to leave it out until there is room.

**Add…** in From picks files and folders together, in To one folder;
both open gannet's own picker, as does everything else that asks for a folder.
At its left are the favorites, the user's folders and the drives with their free
space. The frames of an image sequence are one row, which the arrow beside it
takes apart. Typing filters what is shown and selects the first that fits; Enter
opens a folder or takes files, Backspace goes up, Ctrl+Enter takes what is
selected, or the open folder if nothing is. Ctrl+V goes to a copied path and
Ctrl+L lets one be typed, `\\server` for the shares of a server too. Alt+Left and
Alt+Right go back and forward, F5 reads the folder again, Ctrl+H shows hidden
files. A share that does not answer holds nothing up: another folder can be opened
meanwhile.

With a device in From, **Browse…** opens the same picker in what that PC exports.
Several files and folders of one folder can be picked there. They arrive under their
own names, as from this PC (`gannet copy --from` puts what is in the folder into the
target itself). **Add…**
lists the devices as well while nothing of this PC is in From, as a transfer copies
from one PC. A device lists about 50,000 files of a folder (5000 with gannet 0.5 and
older); one with more is copied whole.

On Windows, the installer adds **Copy with gannet…** to the context menu of files
and folders (a box in Setup, ticked at first; **Settings** turns the entry on and off,
and an update leaves it that way). It opens gannet with a new transfer that
holds everything selected, or adds one to the window that is already open; only the
target is left to choose. In Explorer on Windows 11 it is under **Show more
options** (Shift+right-click goes there directly). File managers that show the
entries of other programs have it too. Drives don't have it.

### Paste with gannet

On Windows, gannet can also paste what you copied with Ctrl+C in a file manager.
Ctrl+V stays as it is; you choose each time which of the two copies.

- **Ctrl+Shift+V**, once **Ctrl+Shift+V pastes with gannet** is on in Settings. **Change
  keys…** beside it takes other keys. It works in Explorer, on the desktop and in
  [Arke](https://github.com/Koimsurai/Arke), in the folder that is open. gannet only takes
  these keys while one of them is in front and files are on the clipboard; everywhere else
  they do what they always did. In a place that is no folder, such as This PC, gannet
  opens with a new transfer and asks for the target.
- **Paste with gannet** in the context menu of a folder, a drive, or the empty space in
  one. The installer adds it together with **Copy with gannet…**, and **Settings** turns
  it on and off by itself.
- `gannet-gui --paste FOLDER`, for a file manager's own commands. In Arke, add a command
  in Settings › Context menu with
  `"%LOCALAPPDATA%\Programs\gannet\gannet-gui.exe" --paste {dir}`.

On Linux there is no such shortcut or entry, but the same command. [Using gannet from
scripts, shortcuts and file managers](scripting.md) shows how to put it on a key or in a
file manager's menu.

No window opens. If the copy takes longer than two seconds, an icon beside the clock
shows how far it is; a click on it opens gannet, or brings the window that is open to
the front. A copy uses the options new transfers
start with, except that files that are there already and differ are never replaced
without asking: they stay as they are, and gannet opens when the rest is copied and
asks. It also opens if something failed. Files cut with Ctrl+X are moved: gannet deletes
the originals after it has read the copies back. Within one drive, Ctrl+V moves faster,
as it only renames.

There is one window: starting `gannet-gui` again brings it to the front (some Linux
desktops only highlight it in the panel). `gannet-gui --job ID` selects that transfer in
it. `gannet-gui --api PATH` talks to an agent on another pipe or socket and always opens
a window of its own, which the context menu does not reach. Recent senders are offered as shortcuts
(kept in `%LOCALAPPDATA%\gannet\gui\recent-peers.txt`, or
`~/.local/state/gannet/gui/` elsewhere). In the same folder, `favorites.txt`
keeps the favorites, one path per line, and `prefs.txt` the window's place and
size and the folders last picked in.

## Sleep

While gannet copies or checks files, or another PC copies from this one, it keeps the
PC from going to sleep by itself. The screen may still turn off. Transfers that only
wait (paused, queued, or trying again because the other PC went away) don't keep it
awake. **Settings** switches this off (`keep_awake = false` in `settings.toml`).

- **Windows:** closing the lid or choosing Sleep works as before and interrupts the
  copy, which goes on when the PC is awake again. A laptop with Modern Standby that runs on battery
  goes to sleep all the same, five minutes later than it is set to.
- **Linux:** the agent takes an inhibitor lock from systemd (`systemd-inhibit --list`
  shows it). By default, closing the lid still suspends the PC. Choosing Suspend may be
  refused, or ask first, until the copy is done. An agent that runs as a system service
  may only be allowed to hold off systemd's own idle action. How much a desktop's own
  automatic suspend respects the lock depends on the desktop.
- **macOS:** the agent uses the system's `caffeinate -i`. Closing the lid or choosing Sleep
  still works.

If the system refuses, the agent's log says so once, and copies go on without it.

## Settings and who may use the agent

The agent reads `settings.toml` from its state directory (or the file given
with `--config`). `--listen` and `--export` on the command line win over it
for that run.

```toml
listen = "0.0.0.0:7700"
allowed_users = ["DOMAIN\\operator", "S-1-5-21-...-1105"]

[exports]
scans = 'D:\scans'
```

The agent's local API (the named pipe or Unix socket that `gannet` and the
GUI use) is open only to the account the agent runs as, administrators and
the accounts in `allowed_users`:

- Windows: account names (`NAME`, `DOMAIN\NAME`, `.\NAME`) or SIDs. The pipe's
  security descriptor grants exactly these (plus SYSTEM and Administrators)
  and denies network logons, so it is never reachable from another PC.
- Linux and macOS: one group, written `group:NAME`; the socket becomes
  `0660` owned by that group (otherwise `0600`). Single users need a group.

Every connection is checked again against the same list. `allowed_users` is
resolved when the agent starts: changes take effect at the next start, and
a name that does not resolve stops the agent with an error. A refused
client says that this account is not allowed to use the agent and to ask an
administrator to add it to `allowed_users`.

In the window, **Settings** also holds what new transfers start with, the window's accent
color, whether the speed graph moves smoothly (turn it off on a slow PC) and whether it looks for new versions; these apply at once and stay on this PC. The rest of it edits the same
file through the agent: the listen
address (empty: receive only) and `allowed_users`. It also shows how the agent runs (service or console,
account, state folder, settings file, log). Save asks the agent to check and
save everything; a refused value shows its reason under its field, and a
change that needs a restart says so, with the `gannet-agent service stop` /
`start` commands when the agent is a service.

**Settings** also says what the background agent does by itself. On Windows, a switch
starts it when you log in; it is the same as the box in Setup, and an update leaves it as
it is. **Quit gannet** stops the agent and closes the window, and asks first if that
interrupts something. Copies to this PC go on when gannet starts again. An agent that runs
as a Windows service is started and stopped by Windows instead.

The window looks for a new version a few seconds after it opens, and once a day
while it stays open: one request to `api.github.com` for the newest release, with
nothing in it but the name "gannet". GitHub sees the address it comes from, as with any request. A newer
version shows as a line below the title bar with a link to its page; closed, it
stays away until there is another one. A failed look says nothing and is
repeated half an hour later. **Settings** has the switch, and **Check now**, which also says
why a look failed. `gannet` and the agent never look.

**Update**, in that line and in Settings, downloads the new version while copies
go on, checks it, and installs it:

- **Windows, installed for one account:** the new installer runs without
  questions, with the choices made before. It waits until nothing is copied in either
  direction, no other PC is connected, and no offer or request to pair waits for
  an answer. Then the window closes, and opens again as the new version.
- **AppImage:** the file is replaced where it is, under the name it has, so
  links and menu entries go on working. The window closes and opens again at
  once: copies run in the agent, which the new window replaces when nothing is
  copied any more. A new version that does not start on this system replaces nothing.
- **Anything else** gets a link to the download: the `.zip` and `.tar.gz`, macOS,
  an installation for all users, an agent that runs as a Windows service, and an
  AppImage in a folder that is read-only.

A download is used only if it has the SHA-256 checksum that the release lists for
it, and the list is signed with gannet's release key. That key is not on
GitHub, so someone who can change gannet's releases there still can't get another
program installed this way. It does not protect against a change to the source code
before a release is built.

To check a download yourself, use [minisign](https://jedisct1.github.io/minisign/) with
the key in [`release.pub`](../crates/gannet-update/release.pub):
`minisign -V -p release.pub -m SHA256SUMS.txt`, then compare the file's checksum with
the list.

Each agent makes a key on its first start (`identity.key` in its state
directory; keep it, or the PC becomes a new device to the others). Its
fingerprint gives the PC a two-word name such as "Wise Cherry" plus a short
code, the same on every PC that sees it. `name = "Scanner room"` in
settings.toml (or **Rename** in Devices & Exports) shows another name
instead; the two words stay beside it.

Agents find each other on the LAN with DNS-SD over mDNS (`_gannet._tcp`,
UDP 5353): an agent always looks, and announces itself while it listens.
mDNS stays within one subnet; `gannet nearby add host:port` adds a PC
elsewhere and remembers it (`devices.toml` in the state directory).
`gannet nearby` lists the PCs the agent knows.

Over a VPN, PCs are not found that way, but they can be reached. While the devices are
listed, the agent asks at each address added by hand who is there, and looks for
the trusted PCs that are not found at the addresses they had before (kept in
`trusted.toml`, at most eight each). One that answers is listed like the others, about
15 seconds after the VPN is up at the latest; until it is trusted, by its two words, as only pairing
tells its name. A trusted PC has to prove its key, so another PC that has its old
address is not taken for it. **Send…** also needs the other PC to
reach this one, because the receiving PC fetches the files: some VPN routers do not let it.

When a PC picked from that list has several addresses (a second network port, say),
gannet uses the fastest connection the two PCs share: for each address, the
slower of the two network cards counts. If that PC does not answer there within
a second, or something else does, the next address is tried; that also
happens when a copy that lost its connection is tried again. Only cabled
connections within one network are ranked by speed. Those through a router and
Wi-Fi come after them, VPNs and virtual switches last, whatever speed they claim.
The job's log says which connection is used, and its speed. This goes for copies
from that PC, for what it sends or is sent, and for browsing its folders. An
address you type (`gannet copy --from 192.168.1.20:7700`) is used as it is. For
this, an agent also announces the speed of each of its addresses; with one of
0.7 or older only this PC's side counts. On macOS speeds are not
known, so the addresses are tried in the order they were found.

In the window, the **Devices & Exports** tab has three parts: **This PC** (its
name, whether others see it, where received files go), **Devices** (the trusted
PCs, then the others nearby) and **Exports** (the folders it shares). The
**Visible on the network** box: on, the agent listens (on `listen`, or
0.0.0.0:7700) and announces itself; off, it stops listening and keeps the
address (`visible = false` in settings.toml). Both apply at once, as does a
changed listen address; copies already running carry on. On Linux, the window also
offers to open the firewall ([Linux](#linux)). Each PC nearby
has **Send…** (files or a folder), and files dropped onto a PC are sent
to it. What other PCs send waits in the **Transfers** tab; select it for
**Accept**, **Accept to…** and **Decline**. The same tab lists what this PC sent, with **Take back** while
it is not copied yet, and every copy; a received one shows the sending PC and what it
sent.

Two PCs can **trust** each other. `gannet trust add "Scanner room"` (a name,
two words or code from `gannet nearby`, or host:port) asks that PC; both
show the same six-digit code, made from both keys, and the other PC's user
checks it and runs `gannet trust accept`. Each keeps the other in
`trusted.toml`; `gannet trust` lists them and pending requests, and
`gannet trust remove NAME` stops trusting one at once. In the window, a
PC nearby has **Trust…**, and a request to pair shows above the PCs with the
code, **Accept** and **Decline**. What a trusted PC sends lands in the
receive folder without asking; `gannet trust ask NAME` (or **Accept from it** in the PC's row) makes this PC ask again for that one, and
`ask_receive_folder` asks for everyone. **Copy from…** opens a new
transfer browsing that PC's exports, and Devices & Exports sets who may see each
of yours. Every export has an
audience (`[audiences]` in settings.toml): exports without one are open to
anyone on the network, as before, while an export added from now on is for
trusted PCs only (`name = "trusted"`), or for chosen PCs (a list of
fingerprints). `gannet info` marks the ones that are not open.

To **send** a file or folder, `gannet send PATH --to "Scanner room"`
(repeat `--to` for more PCs; both PCs must be visible and speak protocol 8).
The sending PC makes a *drop*, a one-time export only that PC may copy,
for 24 hours, and the other PC gets an offer: `gannet offers` lists it with
the sender, the number of files and the size, `gannet accept` copies it
like any job (resumable, verified) and `gannet decline` says no. Accepted
files go to the receive folder (`receive_folder` in settings.toml, or
**Received files** in Devices & Exports; default `Downloads/gannet` in the agent
account's home), in a folder named after the sending PC; with
`ask_receive_folder = true` each accept needs `--dest`. `gannet offers`
also shows what this PC sent and how it went; `gannet unsend NAME` takes
it back. Drops in flight are kept in `drops.toml`, so a copy carries on
after either PC restarts.

Since protocol 7, a connection between agents starts with both keys:
each side signs fresh nonces from both, so a sender knows which PC asks and
a receiver that picked a device knows it reached that one. Unless the
connection is encrypted, only the start is signed. Agents at protocol 6 or
older still copy from each other as before, without names or trust.

### Encryption

**Only copy encrypted** in Devices & Exports (`encrypt = true` in
settings.toml, from the agent's next start) makes this PC use only
encrypted connections to other PCs: for copies, browsing, offers and
requests to pair. It is off by default. In the window it applies at once;
copies already running carry on as they are.

- One PC is enough: a connection is encrypted if either has it on. The
  job's log then says "The connection is encrypted".
- A PC that has it on never copies unencrypted instead. A PC whose gannet
  speaks protocol 13 or older (0.8.0 and before) can't connect to it, nor
  the other way round; the error says which one to update.
- `gannet info` shows when it is on.
- A copy on one PC is not encrypted, as it crosses no network.

Connections use TLS 1.3 with a new key for each. The signatures at the
start of a connection then also cover that very connection, so between two
PCs that trust each other nobody on the way can read, change or take over a
copy. With a PC that is not trusted, or an address you typed, encryption still
keeps out who only listens, but not someone who puts their own PC in between.
What can still be seen is which PCs copy, when, and how much, as well as the names
that PCs announce on the network.

Encryption takes about half as much processor time again per GB, on both PCs
together. In a test on a simulated 10 Gbit/s network, a copy ran at about
1,145 MB/s instead of 1,160. `cargo run --release -p gannet-bench -- pull` compares
the two on your own PCs.

`gannet info` shows the agent's version, machine, name, settings file and exports;
`gannet report <id>` prints a finished job's report.

## Running the agent as a service

Stopping the agent (Ctrl+C, or stopping its service) stops running copies so
that nothing is lost: they write no report and show as interrupted, and the
agent continues them by itself at its next start. A copy submitted with
`gannet copy --no-auto-resume` (or with "Continue by itself if the agent
restarts" unticked in the GUI) is left for you to run again.

The Windows installer and uninstaller stop the installed agent too, but ask
first while it copies in either direction, another PC is connected, or an
offer or a request to pair waits for an answer. The installer can also wait
and go on by itself once nothing would be interrupted. Run silently
(`/SILENT` or `/VERYSILENT`), they change nothing in that case and end with
exit code 7 (the uninstaller: 1); with `/STOPCOPIES` they go ahead. With
`/OPENWINDOW`, the installer opens the window at the end, as an update from the
window does.

### Windows

From an administrator prompt:

```powershell
gannet-agent service install --listen 0.0.0.0:7700        # asks for your password
gannet-agent service start
```

- The service runs as the account that installs it (Windows keeps the
  password for the service manager; the account is given the "log on as a
  service" right). Use `--user .\name` for another account,
  `--password-file PATH` instead of the prompt, or `--local-system` to run as
  SYSTEM (the installing account is then added to `allowed_users`).
- Agent options after `install` (`--listen`, `--export`, `--state-dir`,
  `--api`, …) become the service's. State, `settings.toml` and the logs
  (`logs\agent.log`, rotated at 10 MB, five kept) are in
  `%ProgramData%\gannet` unless `--state-dir` says otherwise. Errors (the
  service failing, copies failing) also go to the Application Event Log,
  source `gannet-agent`.
- It starts with Windows (delayed start) and is restarted if it crashes.
- `gannet-agent service stop | start | status | uninstall`; uninstalling
  keeps the state folder.

### Linux

`contrib/gannet-agent.service` is a systemd unit (instructions inside): it
runs the agent as a `gannet` system user with state in `/var/lib/gannet` and
the API socket at `/run/gannet/gannet-agent.sock` (clients: `gannet --api
/run/gannet/gannet-agent.sock …`; add `group:gannet` to `allowed_users` to
let members of that group in). Logs go to the journal
(`journalctl -u gannet-agent`).

Other PCs must reach the agent's port (TCP 7700 by default) and mDNS
(UDP 5353), or they can neither copy from it nor accept what it sends.

While this PC is visible, the window looks for firewalld and ufw. Where one is in the
way, **Devices & Exports** and a new transfer to another PC say so, with two buttons:

- **Open the ports…** asks for an administrator's password and adds the rules, for good.
  The desktop needs a program that asks for passwords (a polkit agent). GNOME, KDE and
  COSMIC have one; a plain window manager may not.
- **Copy the commands** puts the same commands on the clipboard, to run in a terminal.

With firewalld, the rules go into the zones that this PC's network cards are in. ufw shows
its rules only to administrators, so gannet can't see whether the ports are already open
there; close the notice if they are. On some systems firewalld doesn't answer without a
password either. gannet then goes by the zone files in `/etc/firewalld/zones`, if it may
read them. Turning **Visible on the network** off leaves the rules
in place. The agent and the `gannet` command never touch the firewall.

By hand, with firewalld (Fedora, RHEL, openSUSE):

```sh
sudo firewall-cmd --permanent --add-port=7700/tcp
sudo firewall-cmd --permanent --add-service=mdns
sudo firewall-cmd --reload
```

With ufw (Ubuntu, Debian, when `sudo ufw status` says active):
`sudo ufw allow 7700/tcp` and `sudo ufw allow 5353/udp`.
