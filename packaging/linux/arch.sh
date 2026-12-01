#!/usr/bin/env bash
# Build an Arch Linux .pkg.tar.zst from target/release/nova-player.
set -euo pipefail

version="${1:?usage: arch.sh <version> [output-dir]}"
root="$(cd "$(dirname "$0")/../.." && pwd)"
out="${2:-$root/dist}"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

install -m755 "$root/target/release/nova-player" "$work/nova-player"
install -m644 "$root/packaging/linux/nova-player.desktop" "$work/nova-player.desktop"
install -m644 "$root/packaging/linux/nova-player.png" "$work/nova-player.png"
install -m644 "$root/packaging/linux/README-linux.txt" "$work/README-linux.txt"
install -m644 "$root/LICENSE" "$work/LICENSE"

cat > "$work/PKGBUILD" <<EOF
pkgname=nova-player
pkgver=$version
pkgrel=1
pkgdesc="Native video player with magnet streaming and picture-in-picture"
arch=('x86_64')
url="https://github.com/mheci/nova-player"
license=('MIT')
depends=('ffmpeg')
optdepends=('xdg-desktop-portal: system file pickers' 'mpv: fallback backend' 'yt-dlp: URL resolver' 'rqbit: magnet streaming')
options=(!debug)
source=()
sha256sums=()

package() {
  install -Dm755 "\$startdir/nova-player" "\$pkgdir/usr/bin/nova-player"
  install -Dm644 "\$startdir/nova-player.desktop" "\$pkgdir/usr/share/applications/nova-player.desktop"
  install -Dm644 "\$startdir/nova-player.png" "\$pkgdir/usr/share/icons/hicolor/256x256/apps/nova-player.png"
  install -Dm644 "\$startdir/README-linux.txt" "\$pkgdir/usr/share/doc/nova-player/README-linux.txt"
  install -Dm644 "\$startdir/LICENSE" "\$pkgdir/usr/share/licenses/nova-player/LICENSE"
}
EOF

id builder >/dev/null 2>&1 || useradd -m builder
chown -R builder "$work"
runuser -u builder -- env HOME=/home/builder bash -lc "cd '$work' && makepkg --nodeps --noconfirm" >/dev/null
mkdir -p "$out"
archive=$(find "$work" -maxdepth 1 -type f -name 'nova-player-*.pkg.tar.zst' | head -n 1)
cp "$archive" "$out/NovaPlayer-Arch-${version}-x86_64.pkg.tar.zst"
printf '%s\n' "$out/NovaPlayer-Arch-${version}-x86_64.pkg.tar.zst"
