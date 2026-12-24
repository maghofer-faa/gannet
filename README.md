![gannet](docs/images/banner.png)

# gannet

gannet copies files, on one PC or directly between PCs on your network, and
checks every file it copies. It is made for large amounts of data: terabytes of
footage, long image sequences, very large single files.

- **Verified.** Each file is hashed at the source and again on arrival. It gets
  its real name only when both match.
- **Resumable.** After a lost connection, a crash or a restart, gannet
  carries on where it stopped.
- **Direct.** Data goes from one PC to the other over TCP. There is no server,
  no cloud and no account.
- **A window and a command line.** Both show and control the same copies, which
  run in a background agent.

![The gannet window with a running copy and two finished ones](docs/images/window.png)

## What it isn't

- **Not a sync tool.** It copies in one direction, when you ask. It does not
  watch folders or delete files that are gone at the source.
- **Not a backup program.** It keeps no versions and no history of your files.
- **Not encrypted.** PCs prove who they are, but the data itself crosses the
  network in the clear. Use it on a network you trust, or inside a VPN.
- **Not an exact clone of a disk.** File contents and modification times are
  always copied, creation times and basic attributes if you ask. Access control
  lists, symbolic links and the times of folders are not.
- **Not finished.** This is an early version. Windows and Linux are tested; the
  macOS build is not.

## Install

Get it from the [releases page](https://github.com/maghofer/gannet/releases):

| System | Download |
| --- | --- |
| Windows (x64) | `…-setup.exe`, or the `.zip` to run it without installing |
| Linux (x64) | `.AppImage`, or the `.tar.gz` |
| macOS (Apple silicon) | `.dmg` or `.tar.gz`, when the release has them |

The builds are not signed for Windows and macOS, so these may warn the first time
you open them. `SHA256SUMS.txt` on each release lists the checksums, and
`SHA256SUMS.txt.minisig` is its signature by gannet's own key, which **Update** checks
([how to check it yourself](docs/guide.md)).

When it opens, and once a day after that, the window asks GitHub which release is
the newest, and says so if it is newer than yours. It sends nothing about you or
your files, stays quiet when the PC is offline, and can be switched off in
**Settings**. **Update** then installs it, if gannet came with the Windows installer (for one account) or as an
AppImage. It never interrupts a copy. Any other gannet shows a link to the
download.

## Use

**In the window:** make a new transfer, choose a source and a target, and start
it. Each can be a folder on this PC or on another PC that runs gannet. To send
something to another PC, switch on **Visible on the network** on both, then
drop the files onto that PC.

On Windows, a right-click on files or folders also has **Copy with gannet…**, which
starts a new transfer with them. In Explorer on Windows 11 it is under **Show more
options**.

**On the command line:**

```sh
# Copy a folder on this PC, and read the copy back from disk to check it
gannet copy D:\scans\reel1 --dest E:\archive --verify

# Copy it to two drives at once, and read it only once
gannet copy D:\scans\reel1 --dest E:\archive --dest F:\archive

# See the PCs nearby, and send one of them a folder
gannet nearby
gannet send D:\scans\reel1 --to "Scanner room"

# Fetch a folder that another PC shares
gannet copy --from scanner:7700 --src scans/reel1 --dest E:\incoming\reel1
```

After a copy, **Save checksums…** (right-click on the finished transfer, or
`gannet checksums JOB`) writes a text file with the checksum of every copied
file. It is in the format of `xxh128sum`, so the files can be checked with it
anywhere, also without gannet. **Save checksums when done** (`--save-checksums`)
does that by itself at the end of a copy.

**Check files…** (or `gannet check LIST`) reads files again, now or in ten years,
and compares them with such a list: one that gannet saved, or one made by `xxhsum`,
`md5sum`, `sha1sum`, `sha256sum` and the like. It names every file that changed, is
missing or can't be read, and changes none.

Run the same copy again and gannet skips what is already there. The
[guide](docs/guide.md) covers filters, conflicts, moving, sharing folders,
settings and running the agent as a service.

## How a file is verified

1. **The source is hashed as it is read.** The sender computes an
   [XXH3-128](https://github.com/Cyan4973/xxHash) hash over the whole file. It
   checks size and modification time before and after reading. A file that
   changes during the copy is fetched once more as it is now; if it changes
   again, it is reported and not saved.
2. **The data goes into a temporary file**, `name.partial`. The receiver
   computes its own hash of the bytes that arrive.
3. **Size and hash are compared.** If either differs, the temporary file is
   deleted and the file is reported as failed.
4. **With read back on** (`--verify`, or **Read back** in the window), the
   finished file is read from the target again and hashed a third time. This
   bypasses this PC's file cache where the platform allows it.
5. **The file gets its real name** only after its data has been flushed to the
   target. On a network share the flush comes before the read back, on a local
   disk it can come after.

So a file with its real name is complete and matched its source. Anything
still called `.partial` is not finished.

**When to use read back.** Without it, gannet has checked what arrived, not what
the disk stored. A faulty disk, cable or controller could still damage data
after that check. Read back is there to catch this, and costs one extra read of
every file. Use it for anything you cannot replace. The window switches it on when you
choose **Move**; on the command line, add `--verify` to `--move`.

**What read back can't see.** A network share may answer from the server's
memory. Read back then proves that the server returns the right data, not that
its disks stored it. A local disk's own cache can answer in the same way.

**What the hash is for.** XXH3-128 is fast and very good at finding accidental
damage. It is not a cryptographic hash and does not protect against someone who
alters data on purpose.

## How it stays safe

**If something is interrupted.** Every step of every file is written to a
journal (SQLite) next to the agent's settings. On the next start, gannet compares
the journal with the disk and hashes files again where the journal alone can't
settle it. A file that was only partly copied continues from its last
checkpoint, which gannet makes about every 10 seconds, and the final hash still
covers the whole file. The tests cut a copy off after every single operation, both
as a crash and as a power loss, and check that no incomplete file ever has its real
name.

**While it copies, the PC stays awake.** gannet keeps it from going to sleep by itself,
on both PCs. The screen may turn off, and a closed laptop lid still sends most PCs to
sleep ([details](docs/guide.md#sleep)).

**If a file already exists.** By default, a file with the same size and
modification time is skipped, and one that differs is replaced. You can also
keep both, never touch existing files, or be asked. `--compare-hash` compares
contents instead of size and time.

**If you move instead of copy.** An original is deleted only when nothing in the
copy failed, its own copy was verified and is still there, and the original has
not changed since. Everything else stays where it is.

**Who can reach your files.** A PC is not visible until you switch that on. Other
PCs can read only the folders you share and the files you send them, and links
inside a shared folder are not followed. A folder you share in the window is
for trusted PCs unless you open it to everyone. One shared with `--export`, or
added to the settings file without an audience, is open to everyone on the
network.

**Who can send you files.** What another PC sends waits until you accept it. From
a PC you trust, it goes straight to your receive folder, unless you choose to be
asked.

**Who is on the other end.** Each PC has its own Ed25519 key. To trust each other,
both PCs show the same six-digit code and a person confirms it. After that, the
keys are checked at the start of every connection. This stops a PC that
pretends to be another one. It does not stop someone who can read or change
traffic on your network, because the data itself is neither encrypted nor
signed.

**What gets left out.** Links, unreadable files and names that Windows does not
allow are skipped, on Linux too. gannet names them with the reason: in a new
transfer before you start it, and afterwards in its log and report. Look at that
list before you delete a source. Image sequences with missing frames are named in
the same places.

## Build it yourself

gannet is written in Rust. With the pinned toolchain from `rust-toolchain.toml`:

```sh
cargo build --release -p gannet-gui -p gannet-agent -p gannet-cli
```

[docs/development.md](docs/development.md) lists the Linux packages you need,
the crates and the release steps.

## License

[Apache 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.
