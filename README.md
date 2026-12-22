# gannet

High-performance LAN file transfer for very large datasets (10 TB+, image
sequences such as DPX), directly between machines over plain TCP with
unbuffered, completion-based disk I/O. No SMB in between.

Status: early development (Milestone 1, CLI prototype).

## Workspace

| Crate | Kind | Purpose |
| --- | --- | --- |
| `gannet-core` | lib | Scan, plan, protocol, journal, file lifecycle, transfer engines. No `unsafe`. |
| `gannet-sys` | lib | All platform and `unsafe` code: aligned buffers, unbuffered I/O, IOCP / io_uring. |
| `gannet-api` | lib | Local control API (gRPC over named pipe / Unix socket). |
| `gannet-agent` | bin | Daemon / service; sender and/or receiver. |
| `gannet-cli` | bin (`gannet`) | Thin client of the local API. |
| `gannet-gui` | bin | GPUI + GPUI Kit client (Milestone 3). |
| `bench/gannet-bench` | bin | Benchmark harness, compares against robocopy over SMB. |

## Download

Builds for Windows (installer, or a zip to run without installing), Linux
(AppImage, or a tar.gz) and macOS on Apple silicon (dmg, or a tar.gz; not
signed yet, so right-click → Open the first time) are on the
[releases page](https://github.com/maghofer-faa/gannet/releases). Each has
the window (`gannet-gui`), the agent (`gannet-agent`) and the command line
(`gannet`). The window starts the agent installed beside it when none is
running; the Windows installer can also start it at logon, so copies
continue after a restart. A release is made by pushing a version tag:
`git tag v0.2.0 && git push origin v0.2.0`.

## Try it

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
skipped and interrupted ones are fetched again. Files only get their final
name once they are complete, verified (XXH3-128) and synced to disk.
`gannet jobs`, `gannet watch <id>` and `gannet cancel <id>` manage running jobs.
`gannet ls --from sender-host:7700 [scans/reel1]` lists the sender's exports or
a folder of one (both agents need protocol 6, gannet 0.1 from M3 on).

A copy on one PC uses the same engine: `gannet copy D:\scans\reel1 E:\take2.mov
--dest Y:\incoming` copies each file or folder into the destination (a folder
under its own name), one job each, with the same resume, verify and options.
The agent reads the sources through a private sender on 127.0.0.1 that only
it can open. Copies on one PC to the same destination disk run one after
another; the others wait as queued. `gannet pause <id>` stops a job (a queued
one leaves the queue) and `gannet resume <id>` runs a paused, cancelled,
failed or interrupted job again, copying only what is not verified yet.
`gannet copy --move ...` moves instead: once the copy is done with nothing
failed, each original whose copy was verified (and that has not changed
since) is deleted, then the folders that left empty. Originals the job did
not copy, such as files skipped because they were already there, stay.

`gannet-gui` shows the same jobs in a window. **New transfer** adds a draft
card with a Source and a Target tile, each either this PC or a device, and
the `gannet copy` options laid out below them. **Files & Filters** shows the
folders as a tree to tick, and leaves files out by type, frame range, size or
date (days on this PC's clock; `gannet copy` takes UTC), also when the target is
a device: the other PC is then offered only the rest. Files dragged onto a tile
go to that tile.
To try the newest work on Windows, `scripts\try-latest.ps1 [-Pr N | -Branch NAME] [-MyAgent]`
builds it from GitHub into `%USERPROFILE%\gannet-test\latest` and opens the window on a test agent
(or, with `-MyAgent`, on the agent you normally run).
`gannet-gui --api PATH` talks to an agent on another pipe or socket. Recent senders are offered as shortcuts
(kept in `%LOCALAPPDATA%\gannet\gui\recent-peers.txt`, or
`~/.local/state/gannet/gui/` elsewhere). The window's place and size and
the light or dark choice (Settings → Appearance; default: same as the
system) are kept in `prefs.txt` in the same folder.

Milestone 1 uses plain TCP without encryption; only export folders on a
trusted network.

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

In the GUI, **Settings** edits the same file through the agent: the exports
(name and folder, with a folder picker), the listen address (empty: receive
only) and `allowed_users`, and shows how the agent runs (service or console,
account, state folder, settings file, log). Save asks the agent to check and
save everything; a refused value shows its reason under its field, and a
change that needs a restart says so, with the `gannet-agent service stop` /
`start` commands when the agent is a service.

Each agent makes a key on its first start (`identity.key` in its state
directory; keep it, or the PC becomes a new device to the others). Its
fingerprint gives the PC a two-word name such as "Wise Cherry" plus a short
code, the same on every PC that sees it. `name = "Scanner room"` in
settings.toml (or Settings → This PC's name in the GUI) shows another name
instead; the two words stay underneath.

Agents find each other on the LAN with DNS-SD over mDNS (`_gannet._tcp`,
UDP 5353): an agent always looks, and announces itself while it listens.
mDNS stays within one subnet; `gannet nearby add host:port` adds a PC
elsewhere and remembers it (`devices.toml` in the state directory).
`gannet nearby` lists the PCs the agent knows.

In the GUI, the **Remote** tab shows this PC's name, the PCs nearby, and a
**Visible on the network** switch: on, the agent listens (on `listen`, or
0.0.0.0:7700) and announces itself; off, it stops listening and keeps the
address (`visible = false` in settings.toml). Both apply at once, as does a
changed listen address; copies already running carry on. Each PC nearby
has **Send…** (files or a folder), and files dropped onto a PC are sent
to it. What other PCs send waits at the top as a card with **Accept**,
**Accept to…** and **Decline**, and what this PC sent is listed below with
how it went (**Take back** while it is not copied yet). The **Local** tab
holds the job list, where a received copy shows the sending PC and what it
sent.

Two PCs can **trust** each other. `gannet trust add "Scanner room"` (a name,
two words or code from `gannet nearby`, or host:port) asks that PC; both
show the same six-digit code, made from both keys, and the other PC's user
checks it and runs `gannet trust accept`. Each keeps the other in
`trusted.toml`; `gannet trust` lists them and pending requests, and
`gannet trust remove NAME` stops trusting one at once. In the window, a
PC nearby has **Trust…**, and a request to pair shows as a card with the
code, **Accept** and **Decline**. What a trusted PC sends lands in the
receive folder without asking; `gannet trust ask NAME` (or Ask before
receiving in the PC's menu) makes this PC ask again for that one, and
`ask_receive_folder` asks for everyone. The PC's menu also has **Copy
from…**, which opens New copy browsing its exports, and Settings sets
who may see each export. Every export has an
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
Settings → Received files; default `Downloads/gannet` in the agent
account's home), in a folder named after the sending PC; with
`ask_receive_folder = true` each accept needs `--dest`. `gannet offers`
also shows what this PC sent and how it went; `gannet unsend NAME` takes
it back. Drops in flight are kept in `drops.toml`, so a copy carries on
after either PC restarts.

Since protocol 7, a connection between agents starts with both keys:
each side signs fresh nonces from both, so a sender knows which PC asks and
a receiver that picked a device knows it reached that one. Only the start
is signed; the data that follows stays unencrypted, so copies keep their
speed. Agents at protocol 6 or older still copy from each other as before,
without names or trust.

`gannet info` shows the agent's version, machine, name, settings file and exports;
`gannet report <id>` prints a finished job's report.

## Running the agent as a service

Stopping the agent (Ctrl+C, or stopping its service) stops running copies so
that nothing is lost: they write no report and show as interrupted, and the
agent continues them by itself at its next start. A copy submitted with
`gannet copy --no-auto-resume` (or with "Continue by itself if the agent
restarts" unticked in the GUI) is left for you to run again.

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
With firewalld (Fedora, RHEL, openSUSE):

```sh
sudo firewall-cmd --permanent --add-port=7700/tcp
sudo firewall-cmd --permanent --add-service=mdns
sudo firewall-cmd --reload
```

With ufw (Ubuntu, Debian, when `sudo ufw status` says active):
`sudo ufw allow 7700/tcp` and `sudo ufw allow 5353/udp`.

## Development

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

The toolchain is pinned in `rust-toolchain.toml`.

On Linux, `gannet-gui` needs a C toolchain and the window system's
libraries (the agent and the command line need only the first line's
compilers). Also install the Vulkan driver for the GPU (Intel, AMD or
NVIDIA):

```sh
# Arch, EndeavourOS
sudo pacman -S --needed base-devel clang fontconfig wayland libxkbcommon-x11 libxcb libx11 openssl zstd vulkan-icd-loader
# Fedora
sudo dnf install gcc gcc-c++ clang fontconfig-devel wayland-devel libxkbcommon-x11-devel libxcb-devel libX11-devel openssl-devel libzstd-devel vulkan-loader mesa-vulkan-drivers
# Debian, Ubuntu
sudo apt install gcc g++ clang libfontconfig-dev libwayland-dev libxkbcommon-x11-dev libx11-xcb-dev libssl-dev libzstd-dev libvulkan1 mesa-vulkan-drivers
```

To get one AppImage with the window, the agent and `gannet` (x86_64), run
`scripts/build-appimage.sh` in a checkout. It builds the latest main
(`--branch NAME`, `--pr N` or `--here` for others) and puts
`gannet-x86_64.AppImage` in `~/gannet-appimage`. Opening it starts the agent
if none is running; `./gannet-x86_64.AppImage gannet jobs` runs the command
line.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
