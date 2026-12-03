#!/usr/bin/env bash
# Build a Debian/Ubuntu .deb from target/release/nova-player.
set -euo pipefail

version="${1:?usage: deb.sh <version> <Ubuntu|Debian> [output-dir]}"
label="${2:?usage: deb.sh <version> <Ubuntu|Debian> [output-dir]}"
root="$(cd "$(dirname "$0")/../.." && pwd)"
out="${3:-$root/dist}"
stage="$out/deb-$label/nova-player_${version}_amd64"

rm -rf "$stage"
mkdir -p "$stage/DEBIAN"
install -Dm755 "$root/target/release/nova-player" "$stage/usr/bin/nova-player"
install -Dm644 "$root/packaging/linux/nova-player.desktop" "$stage/usr/share/applications/nova-player.desktop"
install -Dm644 "$root/packaging/linux/nova-player.png" "$stage/usr/share/icons/hicolor/256x256/apps/nova-player.png"
install -Dm644 "$root/packaging/linux/README-linux.txt" "$stage/usr/share/doc/nova-player/README-linux.txt"
install -Dm644 "$root/LICENSE" "$stage/usr/share/doc/nova-player/copyright"

cat > "$stage/DEBIAN/control" <<EOF
Package: nova-player
Version: $version
Section: video
Priority: optional
Architecture: amd64
Maintainer: Nova Player contributors <noreply@github.com>
Homepage: https://github.com/mheci/nova-player
Depends: ffmpeg, libc6, libasound2t64 | libasound2, libfontconfig1, libfreetype6, libxkbcommon0, libwayland-client0, libx11-6, libxcb1, libxcb-render0, libxcb-shape0, libxcb-xfixes0, libxcb-xkb1, libssl3t64 | libssl3
Recommends: xdg-desktop-portal, yt-dlp
Description: Native video player with a Rust engine and GPU front end
 Nova Player plays local media with a Rust engine and GPU front end; FFmpeg is
 used only for remote URLs and named gaps (speed != 1, audio disabled, or
 NOVA_ENGINE=auto). Unsupported local codecs error by default. It supports
 magnet links with per-file selection, resume prompts, a queue, subtitles and a
 separate picture-in-picture window.
EOF

mkdir -p "$out"
dpkg-deb --build --root-owner-group "$stage" "$out/NovaPlayer-$label-${version}-amd64.deb"
printf '%s\n' "$out/NovaPlayer-$label-${version}-amd64.deb"
