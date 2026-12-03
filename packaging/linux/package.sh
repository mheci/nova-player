#!/usr/bin/env bash
# Stage the Linux release tarball. Run after `cargo build --release`.
set -euo pipefail

version="${1:?usage: package.sh <version> [output-dir]}"
root="$(cd "$(dirname "$0")/../.." && pwd)"
out="${2:-$root/dist}"
stage="$out/linux"

mkdir -p "$stage"
install -m755 "$root/target/release/nova-player" "$stage/nova-player"
install -m644 "$root/packaging/linux/nova-player.desktop" "$stage/nova-player.desktop"
install -m644 "$root/packaging/linux/nova-player.png" "$stage/nova-player.png"
install -m644 "$root/packaging/linux/README-linux.txt" "$stage/README-linux.txt"

extra=()
for gpu in "$root"/target/release/nova-player-gpu "$root"/target/release/nova-gpu-player; do
  if [ -x "$gpu" ]; then
    base="$(basename "$gpu")"
    install -m755 "$gpu" "$stage/$base"
    extra+=("$base")
  fi
done

archive="$out/NovaPlayer-Linux-x86_64-$version.tar.gz"
tar -C "$stage" -czf "$archive" nova-player nova-player.desktop nova-player.png README-linux.txt "${extra[@]+"${extra[@]}"}"
printf '%s\n' "$archive"
