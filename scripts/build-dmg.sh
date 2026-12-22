#!/usr/bin/env bash
# Build gannet.app and a .dmg with it (macOS): the window, the agent and
# the `gannet` command in one app. Opening the app starts the agent if
# none runs.
#
#   scripts/build-dmg.sh [--version X] [--out DIR]
#
# Builds this checkout as it is (release). The app is not signed: the first
# time, right-click it and choose Open.

set -euo pipefail

version=""
out="dist"
while [ $# -gt 0 ]; do
    case "$1" in
        --version) version="$2"; shift 2 ;;
        --out) out="$2"; shift 2 ;;
        -h|--help) sed -n '2,10p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown option: $1 (see --help)" >&2; exit 2 ;;
    esac
done
if [ "$(uname -s)" != "Darwin" ]; then
    echo "This script runs on macOS." >&2
    exit 1
fi

repo="$(cd "$(dirname "$0")/.." && pwd)"
cd "$repo"
[ -n "$version" ] || version="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n1)"
arch="$(uname -m)"

cargo build --release --locked -p gannet-gui -p gannet-agent -p gannet-cli
bin="${CARGO_TARGET_DIR:-$repo/target}/release"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
app="$work/gannet.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
for b in gannet-gui gannet-agent gannet; do
    install -m 755 "$bin/$b" "$app/Contents/MacOS/$b"
done

# The icon, at every size macOS asks for.
iconset="$work/gannet.iconset"
mkdir -p "$iconset"
src="crates/gannet-gui/assets/icon/gannet-1024.png"
for s in 16 32 64 128 256 512; do
    sips -z "$s" "$s" "$src" --out "$iconset/icon_${s}x${s}.png" >/dev/null
    d=$((s * 2))
    sips -z "$d" "$d" "$src" --out "$iconset/icon_${s}x${s}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/gannet.icns"

cat > "$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>gannet</string>
    <key>CFBundleDisplayName</key><string>gannet</string>
    <key>CFBundleIdentifier</key><string>io.github.maghofer-faa.gannet</string>
    <key>CFBundleExecutable</key><string>gannet-gui</string>
    <key>CFBundleIconFile</key><string>gannet</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>${version#v}</string>
    <key>CFBundleVersion</key><string>${version#v}</string>
    <key>LSMinimumSystemVersion</key><string>12.0</string>
    <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
EOF

# The disk image: the app and a link to Applications to drag it onto.
stage="$work/dmg"
mkdir -p "$stage"
cp -R "$app" "$stage/"
ln -s /Applications "$stage/Applications"
mkdir -p "$out"
dmg="$out/gannet-${version}-macos-${arch}.dmg"
rm -f "$dmg"
hdiutil create -volname "gannet" -srcfolder "$stage" -ov -format UDZO "$dmg" >/dev/null
echo "Done: $dmg"
