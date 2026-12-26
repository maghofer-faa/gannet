# Developing gannet

## Workspace

| Crate | Kind | Purpose |
| --- | --- | --- |
| `gannet-core` | lib | Scan, plan, protocol, journal, file lifecycle, transfer engines. No `unsafe`. |
| `gannet-sys` | lib | All platform and `unsafe` code: aligned buffers, unbuffered I/O, IOCP / io_uring. |
| `gannet-api` | lib | Local control API (gRPC over named pipe / Unix socket). |
| `gannet-update` | lib | Finds newer releases on GitHub, checks and installs them. No `unsafe`. |
| `gannet-sign` | bin | Signs releases, on the maintainer's computer. Not part of the downloads. |
| `gannet-agent` | bin | Daemon / service; sender and/or receiver. |
| `gannet-cli` | bin (`gannet`) | Thin client of the local API. |
| `gannet-gui` | bin | GPUI + GPUI Kit client. |
| `bench/gannet-bench` | bin | Benchmark harness, compares against robocopy over SMB. |

## Build and test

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
line. The agent keeps running when the window closes. After an update, the
new window replaces an older agent that an AppImage started, once nothing is
copied to or from this PC; an agent started any other way is left alone, and
the window says that it is older.

To try the newest work on Windows, `scripts\try-latest.ps1 [-Pr N | -Branch NAME] [-MyAgent]`
builds it from GitHub into `%USERPROFILE%\gannet-test\latest` and opens the window on a test agent
(or, with `-MyAgent`, on the agent you normally run).

## Updates

The window asks GitHub's API for the newest release (`gannet-update`). To try it
without publishing one, build the window with `GANNET_RELEASES_URL` set to
another address, such as `http://127.0.0.1:8000/latest.json`, and serve a file
there that looks like GitHub's answer; `{"tag_name": "v99.0.0"}` is enough for the
notice. The address is fixed when building, so an installed gannet can't be pointed
elsewhere.

For **Update** to work, the answer also needs `assets`, each with `name`, `size` and
`browser_download_url`: the installer or AppImage, named as the release workflow
names it, `SHA256SUMS.txt`, and its signature `SHA256SUMS.txt.minisig`. Sign with a
key made for the test: set `GANNET_SIGN_KEY` to a new file, run
`cargo run -p gannet-sign -- key`, build the window, and run
`cargo run -p gannet-sign -- folder DIR` on the folder with the files. `key`
writes `crates/gannet-update/release.pub`; don't commit that one. The window then has to run from an
installation or an AppImage. To keep a test away from an installed gannet, change
the `AppId` in both `installer/windows/gannet.iss` and
`crates/gannet-update/src/setup.rs`, the agent's default pipe in
`crates/gannet-api/src/transport.rs`, and the context menu's `MenuClass` (also in
`crates/gannet-gui/src/explorer_menu.rs`) and `MenuKey`.

The file names and the `AppId` are what installed versions look for. If they
change, those versions can no longer update themselves.

A build of the window run without `--api` only brings an installed gannet to the front
if that is open. Close it first, or give the build an agent of its own.

## Release

Set `version` in `Cargo.toml`, merge, then push a version tag from main:
`git tag v0.3.0 && git push origin v0.3.0`. The Release workflow builds the
downloads and leaves them as a draft. Then sign and publish it, on your own
computer with [`gh`](https://cli.github.com) signed in:

    cargo run -p gannet-sign -- release v0.3.0

It fetches the draft, compares its files with the checksums, asks for the key's
password, and adds the signature. If the workflow runs again for a
release that is out, that release becomes a draft again and has to be signed again.

`scripts/build-dmg.sh` builds the macOS disk image on a Mac.

### The release key

Installed versions only take releases signed with the key that belongs to
`crates/gannet-update/release.pub`. It is made once, with
`cargo run -p gannet-sign -- key`, and is in `.gannet-release.key` in the
maintainer's home folder, protected by a password. It must never be in the
repository or in GitHub's secrets. Keep a copy of the file and the password
somewhere else: if either is lost, or the key gets into other hands, a new key
needs a release that everyone installs by hand.

## Icon

The icon files are in `crates/gannet-gui/assets/icon`: `gannet.ico` for the
Windows program, window and installer, `gannet-64.png` for the title bar,
`gannet-256.png` for the AppImage and `gannet-1024.png` for the macOS app.

They are drawn from two sources there. `gannet.svg` is the icon, and
`gannet-small.svg` is a simpler drawing, without pupils, for where the icon is
24 pixels or less: the 16, 20 and 24 pixel images in `gannet.ico`, and
`gannet-64.png`, which the title bar shows at 16. The banner in the README is
`docs/images/banner.png`, drawn from `banner.svg` beside it.
