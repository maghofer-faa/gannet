# Using gannet from scripts, shortcuts and file managers

Two commands are made for this:

- `gannet-gui --paste [FOLDER]` copies what is on the clipboard, without a window
  (Windows and Linux).
- `gannet copy … --dest FOLDER` copies the files you name, for scripts and terminals
  (everywhere).

Both hand the copy to gannet's agent, which verifies it and resumes it if it is
interrupted. The transfer shows up in gannet's window as well.

## Pasting copied files

Copy or cut files in a file manager as usual, then run:

```sh
gannet-gui --paste /mnt/archive/reels
```

- No window opens. After two seconds, an icon in the panel shows how far the copy is; a
  click on it opens gannet. GNOME only has room for such icons with an extension, as
  Ubuntu includes. Without one, a notice says that the copy has started.
- Files that are there already and differ are never replaced without asking: gannet opens
  when the rest is copied, and asks.
- Files that were cut are moved. The originals go once the copies have been read back.
- The exit code is 0 if everything arrived, and 1 if not. A script can wait for it.
- Without a folder, `gannet-gui --paste` opens gannet, or uses the window that is open, with a
  new transfer that holds the copied files, and you choose the target there.

### File managers on Windows

Explorer and Arke have [a shortcut and an entry in the context
menu](guide.md#paste-with-gannet). Other file managers often show the same entry, as it is
in the menus they take over from Windows. In one that doesn't, or for a shortcut there, add
a command of your own with its placeholder for the open folder. In Arke that is:

```text
"%LOCALAPPDATA%\Programs\gannet\gannet-gui.exe" --paste {dir}
```

Directory Opus writes the open folder as `{sourcepath}`, and Total Commander as `%P`.

### Linux

What follows is about Linux.

#### A short name for the AppImage

The AppImage takes the same options. A link gives it a name that stays the same:

```sh
mkdir -p ~/.local/bin
ln -s ~/Applications/gannet-*-linux-x86_64.AppImage ~/.local/bin/gannet-gui
```

If a menu entry below does nothing, its program probably doesn't look in `~/.local/bin`.
Write the whole path then, such as `/home/you/.local/bin/gannet-gui`.

#### A keyboard shortcut

There is no way that works on every Linux desktop to ask which folder is open. A shortcut
for the whole desktop therefore runs `gannet-gui --paste` without a folder, or with one
that you often copy to. Add it in the keyboard settings of your desktop (**Custom
Shortcuts** or similar), or for Hyprland in `hyprland.conf`:

```ini
bind = SUPER SHIFT, V, exec, gannet-gui --paste
```

A file manager that has shortcuts for its own scripts can pass the open folder, as GNOME's
does below.

#### GNOME Files (Nautilus)

Save this as `~/.local/share/nautilus/scripts/Paste with gannet` and make it executable
(`chmod +x`). Nautilus runs scripts in the folder that is open.

```sh
#!/bin/sh
exec gannet-gui --paste .
```

It is then in the context menu under **Scripts**. For a shortcut, add this line to
`~/.config/nautilus/scripts-accels` and start Nautilus again (`nautilus -q`):

```text
<Control><Shift>v Paste with gannet
```

#### Dolphin (KDE)

Save this as `~/.local/share/kio/servicemenus/gannet-paste.desktop` and make it
executable. It adds an entry to the context menu of folders and of the empty space in
them.

```ini
[Desktop Entry]
Type=Service
MimeType=inode/directory;
Actions=pasteWithGannet;

[Desktop Action pasteWithGannet]
Name=Paste with gannet
Icon=edit-paste
Exec=gannet-gui --paste %f
```

#### COSMIC Files

Needs COSMIC 1.0.10 or newer. Save this as
`~/.config/cosmic/com.system76.CosmicFiles/v1/context_actions`, or add the entry to the
list if the file exists. The entry is in the context menu of a folder, not of the empty
space in one.

```ron
[
    (
        name: "Paste with gannet",
        confirm: false,
        selection: Folders,
        steps: ["gannet-gui --paste %f"],
    ),
]
```

#### Nemo (Cinnamon)

Save this as `~/.local/share/nemo/actions/gannet-paste.nemo_action`. It adds an entry to
the context menu of the empty space in a folder.

```ini
[Nemo Action]
Name=Paste with gannet
Exec=gannet-gui --paste %P
Icon-Name=edit-paste
Selection=none
Extensions=any;
Quote=double
```

#### Thunar (Xfce)

In **Edit > Configure custom actions…**, add an action with the command
`gannet-gui --paste %f`. Under **Appearance Conditions**, tick only **Directories**.

#### Which desktops it works on

On X11, on GNOME, and on Wayland desktops that let programs without a window read the
clipboard, such as KDE, COSMIC, Hyprland and Sway. On GNOME it goes through XWayland, which
is there by default. Elsewhere, `gannet-gui --paste` says that it can't read the clipboard;
`gannet copy` works there too.

## Copying files you name

```sh
gannet copy /data/reel1 /data/notes.txt --dest /mnt/archive --on-conflict ask
```

- `--on-conflict` says what happens to files that exist at the target. By default, one
  with another size or time is replaced. `ask` leaves it alone and lists it, `skip` never
  touches existing files, and `rename` keeps the old one under another name.
- The exit code is 0 only if everything was copied and verified and nothing waits for a
  decision.
- `gannet copy --help` lists the rest, such as `--move`, `--verify`, several `--dest`, and
  filters. The [guide](guide.md#copying-from-the-command-line) explains them.

In the AppImage, this command is `./gannet-….AppImage gannet copy …`.
