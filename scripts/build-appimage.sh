#!/usr/bin/env bash
# Build gannet as one AppImage for Linux (x86_64): the window, the agent and
# the `gannet` command, from the latest main (or a branch or a pull request).
#
#   scripts/build-appimage.sh                 latest main
#   scripts/build-appimage.sh --branch NAME   a branch
#   scripts/build-appimage.sh --pr 62         a pull request
#   scripts/build-appimage.sh --here          this checkout as it is
#   scripts/build-appimage.sh --out DIR       where the AppImage goes (default: ~/gannet-appimage)
#
# Run it from a checkout of the repository. It builds in a separate worktree
# (target/appimage-src), so the checkout you work in is left alone, and keeps
# the build cache in this checkout's target folder.
#
# Needs: git, a Rust toolchain (rustup), the build packages from docs/development.md
# (Arch/EndeavourOS: base-devel clang fontconfig wayland libxkbcommon-x11
# libxcb libx11 openssl zstd vulkan-icd-loader), and curl the first time, to
# fetch appimagetool (skipped when appimagetool is installed).
#
# Using the AppImage:
#   ./gannet-x86_64.AppImage                  opens the window; starts the agent if none runs
#   ./gannet-x86_64.AppImage gannet jobs      the `gannet` command
#   ./gannet-x86_64.AppImage agent --help     the agent itself
#
# The AppImage uses the system's graphics, fonts and Wayland/X11 libraries
# (the same packages as above, without the -dev parts), as desktop apps do.

set -euo pipefail

branch=main
pr=""
here=0
out="$HOME/gannet-appimage"
while [ $# -gt 0 ]; do
    case "$1" in
        --branch) branch="$2"; shift 2 ;;
        --pr) pr="$2"; shift 2 ;;
        --here) here=1; shift ;;
        --out) out="$2"; shift 2 ;;
        -h|--help) sed -n '2,26p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown option: $1 (see --help)" >&2; exit 2 ;;
    esac
done

if [ "$(uname -m)" != "x86_64" ]; then
    echo "This script builds x86_64 AppImages; this machine is $(uname -m)." >&2
    exit 1
fi

repo="$(cd "$(dirname "$0")/.." && pwd)"
cd "$repo"
git rev-parse --git-dir >/dev/null

# The source: this checkout, or a worktree at the chosen commit.
if [ "$here" = 1 ]; then
    src="$repo"
    what="this checkout"
else
    src="$repo/target/appimage-src"
    if [ -n "$pr" ]; then
        git fetch --quiet origin "pull/$pr/head"
        what="pull request $pr"
    else
        git fetch --quiet origin "$branch"
        what="$branch"
    fi
    commit="$(git rev-parse FETCH_HEAD)"
    if [ -d "$src/.git" ] || [ -f "$src/.git" ]; then
        git -C "$src" checkout --quiet --detach "$commit"
    else
        rm -rf "$src"
        git worktree prune
        git worktree add --quiet --detach "$src" "$commit"
    fi
fi
sha="$(git -C "$src" rev-parse --short HEAD)"
echo "Building gannet from $what ($sha)…"

export CARGO_TARGET_DIR="$repo/target"
(cd "$src" && cargo build --release --locked -p gannet-gui -p gannet-agent -p gannet-cli)
bin="$CARGO_TARGET_DIR/release"
version="$(sed -n 's/^version = "\(.*\)"/\1/p' "$src/crates/gannet-gui/Cargo.toml" | head -n1)"
[ -n "$version" ] || version="$(sed -n 's/^version = "\(.*\)"/\1/p' "$src/Cargo.toml" | head -n1)"

# The AppDir: the three programs, the icon, the desktop entry, and AppRun.
app="$CARGO_TARGET_DIR/appimage/gannet.AppDir"
rm -rf "$app"
mkdir -p "$app/usr/bin" "$app/usr/share/applications" "$app/usr/share/icons/hicolor/256x256/apps"
for b in gannet-gui gannet-agent gannet; do
    install -m 755 "$bin/$b" "$app/usr/bin/$b"
    strip --strip-debug "$app/usr/bin/$b" 2>/dev/null || true
done
icon="$src/crates/gannet-gui/assets/icon/gannet-256.png"
install -m 644 "$icon" "$app/gannet.png"
install -m 644 "$icon" "$app/usr/share/icons/hicolor/256x256/apps/gannet.png"
ln -s gannet.png "$app/.DirIcon"

cat > "$app/gannet.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=gannet
Comment=Fast, resumable copies on this PC and across the network
Exec=gannet-gui
Icon=gannet
Categories=Utility;FileTools;
Terminal=false
StartupWMClass=gannet
X-AppImage-Version=$version-$sha
EOF
cp "$app/gannet.desktop" "$app/usr/share/applications/gannet.desktop"

cat > "$app/AppRun" <<'EOF'
#!/bin/sh
# gannet's AppImage: the window by default; `gannet …` and `agent …` run the
# command line and the agent.
HERE="$(dirname "$(readlink -f "$0")")"
case "${1:-}" in
    gannet|cli) shift; exec "$HERE/usr/bin/gannet" "$@" ;;
    agent) shift; exec "$HERE/usr/bin/gannet-agent" "$@" ;;
esac
# The window shows the agent's copies, so start the agent if none answers
# (a systemd unit's agent, for example, is used as it is). It runs from a
# copy outside the AppImage, so it keeps running after the window closes.
if ! "$HERE/usr/bin/gannet" info >/dev/null 2>&1; then
    data="${XDG_DATA_HOME:-$HOME/.local/share}/gannet"
    mkdir -p "$data"
    if ! cmp -s "$HERE/usr/bin/gannet-agent" "$data/gannet-agent"; then
        cp "$HERE/usr/bin/gannet-agent" "$data/gannet-agent.new" &&
            chmod 755 "$data/gannet-agent.new" &&
            mv -f "$data/gannet-agent.new" "$data/gannet-agent"
    fi
    nohup "$data/gannet-agent" >>"$data/agent.log" 2>&1 &
    # Give it a moment to open its socket before the window looks for it.
    i=0
    while [ $i -lt 20 ] && ! "$HERE/usr/bin/gannet" info >/dev/null 2>&1; do
        sleep 0.1
        i=$((i + 1))
    done
fi
exec "$HERE/usr/bin/gannet-gui" "$@"
EOF
chmod 755 "$app/AppRun"

# appimagetool: the installed one, else a cached download.
tool="$(command -v appimagetool || true)"
if [ -z "$tool" ]; then
    cache="${XDG_CACHE_HOME:-$HOME/.cache}/gannet-appimage"
    tool="$cache/appimagetool-x86_64.AppImage"
    if [ ! -x "$tool" ]; then
        mkdir -p "$cache"
        echo "Fetching appimagetool…"
        curl -fsSL -o "$tool.part" \
            https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-x86_64.AppImage
        chmod 755 "$tool.part"
        mv "$tool.part" "$tool"
    fi
fi

mkdir -p "$out"
target="$out/gannet-$version-$sha-x86_64.AppImage"
# Extract-and-run: works without FUSE too.
APPIMAGE_EXTRACT_AND_RUN=1 ARCH=x86_64 "$tool" --no-appstream "$app" "$target" >/dev/null
ln -sf "$(basename "$target")" "$out/gannet-x86_64.AppImage"
echo "Done: $target"
echo "      (also as $out/gannet-x86_64.AppImage)"
